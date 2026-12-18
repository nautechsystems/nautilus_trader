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

//! Integration tests for the [`LighterDataClient`].
//!
//! These tests stand up a unified Axum mock that serves both the Lighter REST
//! endpoints and the WebSocket `/stream` socket, instantiate a
//! [`LighterDataClient`] against it, and drive the public [`DataClient`] trait
//! surface end to end. They assert on the [`DataEvent`] stream observed on
//! the data event channel and on the venue-side subscription/unsubscription
//! frames recorded by the mock.
//!
//! Lower-level WebSocket framing, retry, and HTTP fixture coverage lives in
//! `tests/integration/websocket.rs` and `tests/integration/http.rs`. These tests focus on the
//! end-to-end flow through bootstrap, the WS consumption task, and the
//! request-response paths.

use std::{
    net::SocketAddr,
    num::NonZeroUsize,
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
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use jiff::Timestamp;
use nautilus_common::{
    clients::DataClient,
    live::runner::{replace_data_event_sender, replace_system_event_sender},
    messages::{
        DataEvent, SystemEvent,
        data::{
            DataResponse, RequestBars, RequestBookDepth, RequestBookSnapshot, RequestFundingRates,
            RequestInstrument, RequestInstruments, RequestQuotes, RequestTrades, SubscribeBars,
            SubscribeBookDeltas, SubscribeBookDepth, SubscribeFundingRates, SubscribeIndexPrices,
            SubscribeInstrument, SubscribeMarkPrices, SubscribeQuotes, SubscribeTrades,
            UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeIndexPrices,
            UnsubscribeInstrument, UnsubscribeMarkPrices, UnsubscribeQuotes, UnsubscribeTrades,
        },
        system::{SocketState, SocketStateChange},
    },
    testing::wait_until_async,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_lighter::{
    common::{
        consts::LIGHTER_VENUE,
        enums::{LighterDeployment, LighterFundingResolution},
    },
    config::{LighterBinaryOptionsConfig, LighterDataClientConfig},
    data::LighterDataClient,
    http::{
        client::LIGHTER_FUNDINGS_MAX_LIMIT,
        query::{LighterEventKind, LighterFundingsQuery},
    },
};
use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::{BarSpecification, BarType, Data, OrderBookDeltas},
    enums::{AggregationSource, BarAggregation, BookAction, BookType, PriceType, RecordFlag},
    identifiers::{ClientId, InstrumentId, Venue},
    instruments::{Instrument, InstrumentAny},
    orderbook::{OrderBook, analysis::book_check_integrity},
    types::Price,
};
use rstest::rstest;
use serde_json::{Value, json};
use ustr::Ustr;
const ETH_PERP_SYMBOL: &str = "ETH-PERP";
const HISTORY_REQUEST_PAGE_CAP: usize = 500;
const PRIVATE_KEY_HEX: &str =
    "0b8e0f63c24d8baacd9d29ad4e9a4b73c4a8d2bb8b16dc4fa9d7c2e1d3a8b1f0e8d3a4c5b6e7f001";

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

fn sequential_book_update() -> Value {
    let mut frame = load_json("ws_order_book_update.json");
    frame["last_updated_at"] = json!(1_778_138_389_656_150_u64);
    frame["offset"] = json!(2_165);
    frame["timestamp"] = json!(1_778_138_583_602_u64);
    frame["order_book"]["offset"] = json!(2_165);
    frame["order_book"]["nonce"] = json!(904_846);
    frame["order_book"]["last_updated_at"] = json!(1_778_138_389_656_150_u64);
    frame["order_book"]["begin_nonce"] = json!(904_845);
    frame["order_book"]["bids"] = json!([
        {"price": "2000.00", "size": "0.0500"},
        {"price": "1999.00", "size": "0.0100"}
    ]);
    frame
}

fn eth_perp_id() -> InstrumentId {
    InstrumentId::from(format!("{ETH_PERP_SYMBOL}.LIGHTER").as_str())
}

fn client_id() -> ClientId {
    ClientId::new("LIGHTER")
}

// Queued test frames are sent one per subscribe acknowledgement in FIFO order
#[derive(Clone, Default)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    subscribes: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unsubscribes: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unsubscribe_received: Arc<tokio::sync::Notify>,
    subscribe_errors: Arc<tokio::sync::Mutex<Vec<u64>>>,
    push_after_subscribe: Arc<tokio::sync::Mutex<Vec<String>>>,
    drop_after_next_subscribe: Arc<AtomicBool>,
    funding_cap: Arc<AtomicBool>,
    funding_calls: Arc<AtomicUsize>,
    events_calls: Arc<AtomicUsize>,
    events_queries: Arc<tokio::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
    events_responses: Arc<tokio::sync::Mutex<std::collections::VecDeque<Value>>>,
    events_default_response: Arc<tokio::sync::Mutex<Option<Value>>>,
}

impl TestServerState {
    async fn subscribes(&self) -> Vec<Value> {
        self.subscribes.lock().await.clone()
    }

    async fn unsubscribes(&self) -> Vec<Value> {
        self.unsubscribes.lock().await.clone()
    }

    async fn assert_no_unsubscribes(&self) {
        let received = self.unsubscribe_received.notified();
        tokio::pin!(received);
        received.as_mut().enable();
        assert!(self.unsubscribes().await.is_empty());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), received)
                .await
                .is_err(),
            "unexpected venue unsubscribe",
        );
        assert!(self.unsubscribes().await.is_empty());
    }

    async fn enqueue_push(&self, frame: Value) {
        self.push_after_subscribe
            .lock()
            .await
            .push(frame.to_string());
    }

    async fn enqueue_subscribe_error(&self, code: u64) {
        self.subscribe_errors.lock().await.push(code);
    }

    async fn pop_subscribe_error(&self) -> Option<u64> {
        let mut errors = self.subscribe_errors.lock().await;
        if errors.is_empty() {
            None
        } else {
            Some(errors.remove(0))
        }
    }

    async fn pop_push(&self) -> Option<String> {
        let mut q = self.push_after_subscribe.lock().await;
        if q.is_empty() {
            None
        } else {
            Some(q.remove(0))
        }
    }
}

async fn order_book_details() -> Response {
    (
        StatusCode::OK,
        std::fs::read_to_string(data_path().join("http_order_book_details.json")).unwrap(),
    )
        .into_response()
}

async fn order_book_orders() -> Response {
    (
        StatusCode::OK,
        std::fs::read_to_string(data_path().join("http_order_book_orders.json")).unwrap(),
    )
        .into_response()
}

async fn recent_trades() -> Response {
    (
        StatusCode::OK,
        std::fs::read_to_string(data_path().join("http_recent_trades.json")).unwrap(),
    )
        .into_response()
}

async fn fundings(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<LighterFundingsQuery>,
) -> Response {
    if state.funding_cap.load(Ordering::SeqCst) {
        assert_eq!(query.resolution, LighterFundingResolution::OneHour,);
        assert_eq!(query.count_back, i64::from(LIGHTER_FUNDINGS_MAX_LIMIT));
        state.funding_calls.fetch_add(1, Ordering::SeqCst);
        return (
            StatusCode::OK,
            json!({"code": 200, "resolution": "1h", "fundings": []}).to_string(),
        )
            .into_response();
    }

    (
        StatusCode::OK,
        std::fs::read_to_string(data_path().join("http_fundings.json")).unwrap(),
    )
        .into_response()
}

async fn candles() -> Response {
    (
        StatusCode::OK,
        std::fs::read_to_string(data_path().join("http_candles.json")).unwrap(),
    )
        .into_response()
}

async fn events(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    state.events_calls.fetch_add(1, Ordering::SeqCst);
    state.events_queries.lock().await.push(query);

    let queued = state.events_responses.lock().await.pop_front();
    let body = if let Some(body) = queued {
        body
    } else if let Some(default_body) = state.events_default_response.lock().await.clone() {
        default_body
    } else {
        json!({"code": 200, "next_cursor": 0, "events": []})
    };

    (StatusCode::OK, body.to_string()).into_response()
}

async fn handle_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<TestServerState>>,
) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: Arc<TestServerState>) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    let (mut sink, mut stream) = socket.split();
    let _ = sink
        .send(Message::Text(
            json!({"type":"connected"}).to_string().into(),
        ))
        .await;

    while let Some(message) = stream.next().await {
        let Ok(message) = message else { break };
        match message {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "subscribe" => {
                        state.subscribes.lock().await.push(value.clone());
                        if let Some(code) = state.pop_subscribe_error().await {
                            let error = json!({
                                "type": "error",
                                "code": code,
                                "message": "injected subscribe failure",
                            });

                            if sink
                                .send(Message::Text(error.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }

                            continue;
                        }

                        let channel = value
                            .get("channel")
                            .and_then(Value::as_str)
                            .map_or_default(|s| s.replace('/', ":"));

                        let ack = json!({"type":"subscribed", "channel": channel});

                        if sink
                            .send(Message::Text(ack.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        if let Some(payload) = state.pop_push().await
                            && sink.send(Message::Text(payload.into())).await.is_err()
                        {
                            break;
                        }

                        if state
                            .drop_after_next_subscribe
                            .swap(false, Ordering::Relaxed)
                        {
                            let _ = sink.send(Message::Close(None)).await;
                            break;
                        }
                    }
                    "unsubscribe" => {
                        state.unsubscribes.lock().await.push(value.clone());
                        state.unsubscribe_received.notify_waiters();

                        let channel = value
                            .get("channel")
                            .and_then(Value::as_str)
                            .map_or_default(|s| s.replace('/', ":"));

                        let ack = json!({"type":"unsubscribed", "channel": channel});

                        if sink
                            .send(Message::Text(ack.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Message::Ping(payload) if sink.send(Message::Pong(payload.clone())).await.is_err() => {
                break;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

fn build_router(state: Arc<TestServerState>) -> Router {
    Router::new()
        .route("/api/v1/orderBookDetails", get(order_book_details))
        .route("/api/v1/orderBookOrders", get(order_book_orders))
        .route("/api/v1/recentTrades", get(recent_trades))
        .route("/api/v1/fundings", get(fundings))
        .route("/api/v1/candles", get(candles))
        .route("/api/v1/events", get(events))
        .route("/stream", get(handle_ws_upgrade))
        .with_state(state)
}

async fn start_server() -> (SocketAddr, Arc<TestServerState>) {
    let state = Arc::new(TestServerState::default());
    let router = build_router(Arc::clone(&state));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind listener");
    let addr = listener.local_addr().expect("local addr");
    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("serve");
    });

    wait_until_async(
        || async { tokio::net::TcpStream::connect(addr).await.is_ok() },
        Duration::from_secs(2),
    )
    .await;
    (addr, state)
}

fn build_config(addr: SocketAddr) -> LighterDataClientConfig {
    LighterDataClientConfig {
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws: Some(format!("ws://{addr}/stream")),
        account_index: Some(12_345),
        api_key_index: Some(5),
        private_key: Some(PRIVATE_KEY_HEX.into()),
        // Disable the periodic refresh loop; tests drive bootstrap directly
        // via `connect()` and request_instruments(). A nonzero interval would
        // leak a background task across the entire crate's test run.
        update_instruments_interval_mins: 0,
        ..LighterDataClientConfig::default()
    }
}

/// Installs a fresh data event sender and returns `(client, receiver)`.
///
/// The runner sender lives in a thread-local and is cloned into the client
/// during `LighterDataClient::new`. Installing a fresh sender per test keeps
/// events from prior tests out of the channel.
fn build_client(
    config: LighterDataClientConfig,
) -> (
    LighterDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);
    let client = LighterDataClient::new(client_id(), config).expect("construct data client");
    (client, receiver)
}

/// Installs a fresh system event sender before building the client, so the data
/// client captures it and attaches a socket state sink to its WebSocket client.
fn build_client_with_system_events(
    config: LighterDataClientConfig,
) -> (
    LighterDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    tokio::sync::mpsc::UnboundedReceiver<SystemEvent>,
) {
    let (system_sender, system_receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_sender);
    let (client, receiver) = build_client(config);
    (client, receiver, system_receiver)
}

/// Awaits the next socket state change emitted on the system event channel.
async fn next_socket_state(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<SystemEvent>,
) -> SocketStateChange {
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timed out waiting for a socket state change")
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;

    change
}

/// Pulls every event currently sitting in the receiver, returning the count.
///
/// Tests use this to consume the instrument events emitted on `connect()`
/// before asserting on subscription-driven events.
fn drain_pending(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> usize {
    let mut drained = 0;
    while rx.try_recv().is_ok() {
        drained += 1;
    }

    drained
}

/// Pulls events until one matches the predicate, returning it.
///
/// Used when the consumer loop emits intermediate `Instrument` / `Raw`
/// frames before the target event under the same drain.
async fn next_event_matching<F>(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    timeout: Duration,
    mut predicate: F,
) -> Option<DataEvent>
where
    F: FnMut(&DataEvent) -> bool,
{
    let started = std::time::Instant::now();
    loop {
        let remaining = timeout.checked_sub(started.elapsed())?;
        match tokio::time::timeout(remaining, rx.recv()).await {
            Ok(Some(event)) => {
                if predicate(&event) {
                    return Some(event);
                }
            }
            Ok(None) | Err(_) => return None,
        }
    }
}

async fn await_subscribe_count(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscribes.lock().await.len() >= target }
        },
        Duration::from_secs(2),
    )
    .await;
}

async fn await_connection_count(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.connection_count.lock().await == target }
        },
        Duration::from_secs(2),
    )
    .await;
}

async fn await_unsubscribe_count(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.unsubscribes.lock().await.len() >= target }
        },
        Duration::from_secs(2),
    )
    .await;
}

async fn collect_managed_book_batches(
    client: &mut LighterDataClient,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    state: &TestServerState,
) -> (OrderBookDeltas, OrderBookDeltas) {
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let instrument_id = eth_perp_id();
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            NonZeroUsize::new(10),
            true,
            None,
            None,
        ))
        .expect("subscribe managed book deltas");

    await_subscribe_count(state, 1).await;

    let snapshot = next_event_matching(rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::BookDeltas(_)))
    })
    .await
    .expect("expected snapshot deltas");

    let DataEvent::Data(Data::BookDeltas(snapshot)) = snapshot else {
        unreachable!("event predicate requires deltas")
    };

    state.enqueue_push(sequential_book_update()).await;
    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("trigger incremental book push");

    await_subscribe_count(state, 2).await;

    let incremental = next_event_matching(rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::BookDeltas(_)))
    })
    .await
    .expect("expected incremental deltas");

    let DataEvent::Data(Data::BookDeltas(incremental)) = incremental else {
        unreachable!("event predicate requires deltas")
    };

    (*snapshot, *incremental)
}

#[rstest]
#[tokio::test]
async fn test_connect_disconnect_lifecycle() {
    let (addr, state) = start_server().await;
    let (mut client, _rx) = build_client(build_config(addr));

    assert!(!client.is_connected());

    client.connect().await.expect("connect");
    assert!(client.is_connected());

    await_connection_count(&state, 1).await;

    client.disconnect().await.expect("disconnect");
    assert!(!client.is_connected());

    await_connection_count(&state, 0).await;
}

#[rstest]
#[case::private_key(12_345, 5, "not-hex")]
#[case::api_key_index(12_345, 255, PRIVATE_KEY_HEX)]
#[case::account_index(u64::MAX, 5, PRIVATE_KEY_HEX)]
#[tokio::test]
async fn test_connect_ignores_unused_invalid_credentials(
    #[case] account_index: u64,
    #[case] api_key_index: u8,
    #[case] private_key: &str,
) {
    let (addr, state) = start_server().await;

    let config = LighterDataClientConfig {
        account_index: Some(account_index),
        api_key_index: Some(api_key_index),
        private_key: Some(private_key.into()),
        ..build_config(addr)
    };

    let (mut client, mut rx) = build_client(config);

    client.connect().await.expect("public data must connect");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::Instrument(_)))
    })
    .await
    .expect("public instrument metadata must arrive");

    assert!(client.is_connected());
    assert!(client.has_credentials());

    let DataEvent::Data(Data::Instrument(instrument)) = event else {
        unreachable!("event predicate requires an instrument")
    };

    assert_eq!(instrument.id(), eth_perp_id());
    await_connection_count(&state, 1).await;

    client.disconnect().await.expect("disconnect");
    await_connection_count(&state, 0).await;
}

#[rstest]
#[tokio::test]
async fn test_stop_disconnects_websocket_client() {
    let (addr, state) = start_server().await;
    let (mut client, _rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    await_connection_count(&state, 1).await;

    client.stop().expect("stop");

    assert!(!client.is_connected());
    await_connection_count(&state, 0).await;

    client.connect().await.expect("reconnect");
    assert!(client.is_connected());
    await_connection_count(&state, 1).await;

    client.disconnect().await.expect("disconnect");
    await_connection_count(&state, 0).await;
}

#[rstest]
#[tokio::test]
async fn test_reset_disconnects_websocket_client_and_allows_reconnect() {
    let (addr, state) = start_server().await;
    let (mut client, _rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    await_connection_count(&state, 1).await;

    client.reset().expect("reset");

    assert!(!client.is_connected());
    await_connection_count(&state, 0).await;

    client.connect().await.expect("reconnect");
    assert!(client.is_connected());
    await_connection_count(&state, 1).await;

    client.disconnect().await.expect("disconnect");
    await_connection_count(&state, 0).await;
}

#[rstest]
#[tokio::test]
async fn test_dispose_disconnects_websocket_client() {
    let (addr, state) = start_server().await;
    let (mut client, _rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    await_connection_count(&state, 1).await;

    client.dispose().expect("dispose");

    assert!(!client.is_connected());
    await_connection_count(&state, 0).await;
}

#[rstest]
#[tokio::test]
async fn test_connect_emits_instrument_event() {
    let (addr, _state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");

    // The orderBookDetails fixture carries one perp (ETH); `connect()` fans it
    // out through the data event channel as a single `DataEvent::Data(Data::Instrument(...))`.
    let event = tokio::time::timeout(Duration::from_secs(2), rx.recv())
        .await
        .expect("timeout waiting for instrument event")
        .expect("channel closed");

    match event {
        DataEvent::Data(Data::Instrument(instrument)) => {
            assert_eq!(instrument.id(), eth_perp_id());
        }
        other => panic!("expected Instrument event, was {other:?}"),
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_instrument_replays_cached_instrument() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    client
        .subscribe_instrument(SubscribeInstrument::new(
            eth_perp_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::Instrument(_)))
    })
    .await
    .expect("expected cached instrument replay");

    let DataEvent::Data(Data::Instrument(instrument)) = event else {
        unreachable!("event predicate requires instrument")
    };

    assert_eq!(instrument.id(), eth_perp_id());
    assert_eq!(instrument.price_precision(), 2);
    assert_eq!(instrument.size_precision(), 4);
    assert!(!instrument.size_increment().is_zero());
    assert!(state.subscribes().await.is_empty());

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_instrument_is_cache_replay_noop() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    client
        .unsubscribe_instrument(&UnsubscribeInstrument::new(
            eth_perp_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_instrument");

    state.assert_no_unsubscribes().await;

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_emits_deltas() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let instrument_id = eth_perp_id();
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_deltas");

    await_subscribe_count(&state, 1).await;
    let subs = state.subscribes().await;
    assert_eq!(subs[0]["channel"], "order_book/0");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Data(Data::BookDeltas(_)))
    })
    .await
    .expect("expected Deltas event");

    match event {
        DataEvent::Data(Data::BookDeltas(deltas)) => {
            assert_eq!(deltas.instrument_id, instrument_id);
            assert!(!deltas.deltas.is_empty());
        }
        other => panic!("expected Deltas event, was {other:?}"),
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_interval_snapshot_managed_feed_emits_snapshot_then_incremental_deltas() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let (snapshot, incremental) = collect_managed_book_batches(&mut client, &mut rx, &state).await;

    assert_eq!(snapshot.instrument_id, eth_perp_id());
    assert_eq!(snapshot.sequence, 904_845);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert!(
        snapshot
            .deltas
            .iter()
            .any(|delta| delta.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
    );
    assert_eq!(incremental.instrument_id, eth_perp_id());
    assert_eq!(incremental.sequence, 904_846);
    assert!(
        incremental
            .deltas
            .iter()
            .all(|delta| delta.flags & RecordFlag::F_SNAPSHOT as u8 == 0),
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_managed_book_applies_snapshot_and_incremental_with_integrity() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let (snapshot, incremental) = collect_managed_book_batches(&mut client, &mut rx, &state).await;
    let mut book = OrderBook::new(eth_perp_id(), BookType::L2_MBP);

    book.apply_deltas(&snapshot)
        .expect("apply initial book snapshot");
    let updates_after_snapshot = book.update_count;

    assert_eq!(book.best_bid_price(), Some(Price::from("2000.00")));
    assert_eq!(book.best_ask_price(), Some(Price::from("2325.00")));
    assert!(book.bids(None).next().is_some());
    assert!(book.asks(None).next().is_some());
    assert_eq!(book_check_integrity(&book), Ok(()));

    book.apply_deltas(&incremental)
        .expect("apply incremental book update");
    let bid_prices: Vec<_> = book.bids(None).map(|level| level.price.value).collect();
    let ask_prices: Vec<_> = book.asks(None).map(|level| level.price.value).collect();

    assert!(book.update_count > updates_after_snapshot);
    assert_eq!(book.sequence, 904_846);
    assert_eq!(book.best_ask_price(), Some(Price::from("2064.54")));
    assert_eq!(
        bid_prices,
        vec![Price::from("2000.00"), Price::from("1999.00")],
    );
    assert_eq!(
        ask_prices,
        vec![
            Price::from("2064.54"),
            Price::from("2325.00"),
            Price::from("2341.25"),
        ],
    );
    assert_eq!(book_check_integrity(&book), Ok(()));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_rejects_wrong_book_type() {
    let (addr, _state) = start_server().await;
    let (mut client, _rx) = build_client(build_config(addr));

    let err = client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            eth_perp_id(),
            BookType::L1_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap_err();

    assert!(err.to_string().contains("L2_MBP"));
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_depth_emits_depth_only() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let instrument_id = eth_perp_id();
    client
        .subscribe_book_depth(SubscribeBookDepth::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_depth");

    await_subscribe_count(&state, 1).await;
    assert_eq!(state.subscribes().await[0]["channel"], "order_book/0");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Data(Data::BookDepth(_)))
    })
    .await
    .expect("expected Depth event");

    match event {
        DataEvent::Data(Data::BookDepth(depth)) => {
            assert_eq!(depth.instrument_id, instrument_id);
        }
        other => panic!("expected Depth event, was {other:?}"),
    }

    assert!(
        next_event_matching(&mut rx, Duration::from_millis(100), |event| {
            matches!(event, DataEvent::Data(Data::BookDeltas(_)))
        })
        .await
        .is_none(),
        "depth-only subscription must not emit book deltas",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_quotes_emits_quote() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    state.enqueue_push(load_json("ws_ticker_update.json")).await;

    let instrument_id = eth_perp_id();
    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_quotes");

    await_subscribe_count(&state, 1).await;
    assert_eq!(state.subscribes().await[0]["channel"], "ticker/0");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Data(Data::Quote(_)))
    })
    .await
    .expect("expected Quote event");

    if let DataEvent::Data(Data::Quote(quote)) = event {
        assert_eq!(quote.instrument_id, instrument_id);
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_trades_emits_trade() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    state.enqueue_push(load_json("ws_trade_update.json")).await;

    let instrument_id = eth_perp_id();
    client
        .subscribe_trades(SubscribeTrades::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_trades");

    await_subscribe_count(&state, 1).await;
    assert_eq!(state.subscribes().await[0]["channel"], "trade/0");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Data(Data::Trade(_)))
    })
    .await
    .expect("expected Trade event");

    if let DataEvent::Data(Data::Trade(tick)) = event {
        assert_eq!(tick.instrument_id, instrument_id);
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_mark_index_funding_share_one_ws_subscription() {
    // Mark price, index price, and funding rate are all served by the same
    // venue `market_stats` channel. The data client must coalesce them into a
    // single WS subscribe; otherwise three concurrent subscribes would surface
    // duplicate events on every fan-out frame.
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    state
        .enqueue_push(load_json("ws_market_stats_update_single.json"))
        .await;

    let instrument_id = eth_perp_id();
    client
        .subscribe_mark_prices(SubscribeMarkPrices::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_mark_prices");
    client
        .subscribe_index_prices(SubscribeIndexPrices::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_index_prices");
    client
        .subscribe_funding_rates(SubscribeFundingRates::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_funding_rates");

    await_subscribe_count(&state, 1).await;
    let subs = state.subscribes().await;
    assert_eq!(subs.len(), 1, "market_stats must subscribe exactly once");
    assert_eq!(subs[0]["channel"], "market_stats/0");

    let mut saw_mark = false;
    let mut saw_index = false;
    let mut saw_funding = false;

    for _ in 0..6 {
        let Some(event) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .ok()
            .flatten()
        else {
            break;
        };

        match event {
            DataEvent::Data(Data::MarkPrice(update)) => {
                saw_mark = true;
                assert_eq!(update.instrument_id, instrument_id);
            }
            DataEvent::Data(Data::IndexPrice(update)) => {
                saw_index = true;
                assert_eq!(update.instrument_id, instrument_id);
            }
            DataEvent::Data(Data::FundingRate(update)) => {
                saw_funding = true;
                assert_eq!(update.instrument_id, instrument_id);
            }
            _ => {}
        }

        if saw_mark && saw_index && saw_funding {
            break;
        }
    }

    assert!(saw_mark, "expected mark price event");
    assert!(saw_index, "expected index price event");
    assert!(saw_funding, "expected funding rate event");

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_market_stats_retry_preserves_kinds_piggybacked_on_failed_attempt() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    state.enqueue_subscribe_error(30_009).await;
    state
        .enqueue_push(load_json("ws_market_stats_update_single.json"))
        .await;

    let instrument_id = eth_perp_id();
    client
        .subscribe_mark_prices(SubscribeMarkPrices::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_mark_prices");
    client
        .subscribe_index_prices(SubscribeIndexPrices::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_index_prices");

    await_subscribe_count(&state, 2).await;
    let subscribes = state.subscribes().await;
    assert_eq!(subscribes.len(), 2);
    assert_eq!(subscribes[0]["channel"], "market_stats/0");
    assert_eq!(subscribes[1]["channel"], "market_stats/0");

    let mut saw_mark = false;
    let mut saw_index = false;

    for _ in 0..4 {
        let Some(event) = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .ok()
            .flatten()
        else {
            break;
        };

        match event {
            DataEvent::Data(Data::MarkPrice(update)) => {
                saw_mark = true;
                assert_eq!(update.instrument_id, instrument_id);
            }
            DataEvent::Data(Data::IndexPrice(update)) => {
                saw_index = true;
                assert_eq!(update.instrument_id, instrument_id);
            }
            _ => {}
        }

        if saw_mark && saw_index {
            break;
        }
    }

    assert!(
        saw_mark,
        "mark-price request must survive the failed attempt"
    );
    assert!(
        saw_index,
        "piggybacked index-price request must survive the retry"
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_market_stats_drops_last_share_triggers_unsubscribe() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let instrument_id = eth_perp_id();
    client
        .subscribe_mark_prices(SubscribeMarkPrices::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_mark_prices");
    client
        .subscribe_index_prices(SubscribeIndexPrices::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_index_prices");

    await_subscribe_count(&state, 1).await;

    // First unsubscribe leaves index price active; no venue unsubscribe yet.
    client
        .unsubscribe_mark_prices(&UnsubscribeMarkPrices::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_mark_prices");

    state.assert_no_unsubscribes().await;

    // Dropping the last share unsubscribes from the shared channel.
    client
        .unsubscribe_index_prices(&UnsubscribeIndexPrices::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_index_prices");

    await_unsubscribe_count(&state, 1).await;
    let unsubs = state.unsubscribes().await;
    assert_eq!(unsubs[0]["channel"], "market_stats/0");

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_book_deltas_sends_venue_unsubscribe() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let instrument_id = eth_perp_id();
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_deltas");
    await_subscribe_count(&state, 1).await;

    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_book_deltas");

    await_unsubscribe_count(&state, 1).await;
    assert_eq!(state.unsubscribes().await[0]["channel"], "order_book/0");

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_quotes_and_trades_send_venue_frames() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let instrument_id = eth_perp_id();
    client
        .subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_quotes");
    client
        .subscribe_trades(SubscribeTrades::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_trades");

    await_subscribe_count(&state, 2).await;

    client
        .unsubscribe_quotes(&UnsubscribeQuotes::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_quotes");
    client
        .unsubscribe_trades(&UnsubscribeTrades::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_trades");

    await_unsubscribe_count(&state, 2).await;
    let unsubs = state.unsubscribes().await;
    let channels: Vec<&str> = unsubs
        .iter()
        .map(|v| v["channel"].as_str().unwrap_or(""))
        .collect();
    assert!(channels.contains(&"ticker/0"));
    assert!(channels.contains(&"trade/0"));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_book_depth_without_deltas_sends_venue_unsubscribe() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let instrument_id = eth_perp_id();
    client
        .subscribe_book_depth(SubscribeBookDepth::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_depth");
    await_subscribe_count(&state, 1).await;
    assert_eq!(state.subscribes().await[0]["channel"], "order_book/0");

    client
        .unsubscribe_book_depth(&UnsubscribeBookDepth::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_book_depth");

    await_unsubscribe_count(&state, 1).await;
    assert_eq!(state.unsubscribes().await[0]["channel"], "order_book/0");

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_book_deltas_and_depth_share_order_book_stream() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let instrument_id = eth_perp_id();
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_deltas");
    await_subscribe_count(&state, 1).await;

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Data(Data::BookDeltas(_)))
    })
    .await
    .expect("expected initial Deltas event");

    match event {
        DataEvent::Data(Data::BookDeltas(deltas)) => {
            assert_eq!(deltas.instrument_id, instrument_id);
        }
        other => panic!("expected Deltas event, was {other:?}"),
    }

    client
        .subscribe_book_depth(SubscribeBookDepth::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_depth");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Data(Data::BookDepth(_)))
    })
    .await
    .expect("expected cached Depth event");

    match event {
        DataEvent::Data(Data::BookDepth(depth)) => {
            assert_eq!(depth.instrument_id, instrument_id);
        }
        other => panic!("expected Depth event, was {other:?}"),
    }

    let next = next_event_matching(&mut rx, Duration::from_millis(200), |event| {
        matches!(event, DataEvent::Data(Data::BookDeltas(_)))
    })
    .await;

    assert!(
        next.is_none(),
        "late depth subscriber must not re-emit deltas",
    );

    let subs = state.subscribes().await;
    assert_eq!(
        subs.len(),
        1,
        "late local subscriber must reuse the venue order_book stream"
    );
    assert_eq!(subs[0]["channel"], "order_book/0");

    client
        .unsubscribe_book_depth(&UnsubscribeBookDepth::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_book_depth");

    state.assert_no_unsubscribes().await;
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_book_deltas");

    await_unsubscribe_count(&state, 1).await;
    assert_eq!(state.unsubscribes().await[0]["channel"], "order_book/0");

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_book_depth_and_deltas_share_order_book_stream() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let instrument_id = eth_perp_id();
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    client
        .subscribe_book_depth(SubscribeBookDepth::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_depth");
    await_subscribe_count(&state, 1).await;

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Data(Data::BookDepth(_)))
    })
    .await
    .expect("expected initial Depth event");

    match event {
        DataEvent::Data(Data::BookDepth(depth)) => {
            assert_eq!(depth.instrument_id, instrument_id);
        }
        other => panic!("expected Depth event, was {other:?}"),
    }

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_deltas");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Data(Data::BookDeltas(_)))
    })
    .await
    .expect("expected cached Deltas event");

    match event {
        DataEvent::Data(Data::BookDeltas(deltas)) => {
            assert_eq!(deltas.instrument_id, instrument_id);
        }
        other => panic!("expected Deltas event, was {other:?}"),
    }

    let next = next_event_matching(&mut rx, Duration::from_millis(200), |event| {
        matches!(event, DataEvent::Data(Data::BookDepth(_)))
    })
    .await;

    assert!(
        next.is_none(),
        "late deltas subscriber must not re-emit depth",
    );

    let subs = state.subscribes().await;
    assert_eq!(
        subs.len(),
        1,
        "late local subscriber must reuse the venue order_book stream"
    );
    assert_eq!(subs[0]["channel"], "order_book/0");

    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_book_deltas");

    state.assert_no_unsubscribes().await;
    client
        .unsubscribe_book_depth(&UnsubscribeBookDepth::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_book_depth");

    await_unsubscribe_count(&state, 1).await;
    assert_eq!(state.unsubscribes().await[0]["channel"], "order_book/0");

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_bars_accepts_ws_streamable_resolution() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let bar_type = BarType::new(
        eth_perp_id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    );

    client
        .subscribe_bars(SubscribeBars::new(
            bar_type,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_bars");

    await_subscribe_count(&state, 1).await;
    let subs = state.subscribes().await;
    assert_eq!(subs[0]["channel"], "candle/0/1m");

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_publishes_before_response() {
    let (addr, _state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(client_id()),
            Some(*LIGHTER_VENUE),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_instruments");

    let Some(DataEvent::Data(Data::Instrument(published))) =
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
    else {
        panic!("expected instrument update before the response");
    };

    let Some(DataEvent::Response(DataResponse::Instruments(response))) =
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
    else {
        panic!("expected the Instruments response");
    };

    let [instrument] = response.data.as_slice() else {
        panic!("expected one instrument, was {:?}", response.data);
    };

    assert_eq!(instrument.id(), eth_perp_id());
    assert_eq!(published.id(), eth_perp_id());
    assert_eq!(published.ts_init(), instrument.ts_init());
    assert_eq!(published.price_increment(), instrument.price_increment());
    assert_eq!(published.size_increment(), instrument.size_increment());

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::live(false)]
#[case::pre_epoch_bound(true)]
#[tokio::test]
async fn test_request_instrument_publishes_only_for_live_requests(#[case] bounded: bool) {
    let (addr, _state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    client
        .request_instrument(RequestInstrument::new(
            eth_perp_id(),
            bounded.then(|| "1969-12-31T23:59:59Z".parse().unwrap()),
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_instrument");

    let published = if bounded {
        None
    } else {
        let Some(DataEvent::Data(Data::Instrument(published))) =
            tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .unwrap()
        else {
            panic!("expected instrument update before the response");
        };

        Some(published)
    };

    let Some(DataEvent::Response(DataResponse::Instrument(response))) =
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
    else {
        panic!("expected the Instrument response");
    };

    assert_eq!(response.instrument_id, eth_perp_id());
    let instrument = &response.data;
    assert_eq!(instrument.id(), eth_perp_id());

    if let Some(published) = published {
        assert_eq!(published.id(), eth_perp_id());
        assert_eq!(published.ts_init(), instrument.ts_init());
        assert_eq!(published.price_increment(), instrument.price_increment());
        assert_eq!(published.size_increment(), instrument.size_increment());
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_request_book_snapshot_emits_response() {
    let (addr, _state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    client
        .request_book_snapshot(RequestBookSnapshot::new(
            eth_perp_id(),
            NonZeroUsize::new(25),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_book_snapshot");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Response(DataResponse::Book(_)))
    })
    .await
    .expect("expected Book response");

    if let DataEvent::Response(DataResponse::Book(response)) = event {
        assert_eq!(response.instrument_id, eth_perp_id());
        let book = &response.data;
        assert!(book.best_bid_price().is_some(), "expected at least one bid");
        assert!(book.best_ask_price().is_some(), "expected at least one ask");
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_request_bars_emits_response() {
    let (addr, _state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let bar_type = BarType::new(
        eth_perp_id(),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    );

    let start = Timestamp::from_millisecond(1_700_000_000_000).unwrap();
    let end = Timestamp::from_millisecond(1_700_000_120_000).unwrap();

    client
        .request_bars(RequestBars::new(
            bar_type,
            Some(start),
            Some(end),
            NonZeroUsize::new(2),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_bars");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Response(DataResponse::Bars(_)))
    })
    .await
    .expect("expected Bars response");

    if let DataEvent::Response(DataResponse::Bars(response)) = event {
        assert_eq!(response.bar_type, bar_type);
        assert_eq!(response.data.len(), 2);
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_emits_response() {
    let (addr, _state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let start = Timestamp::from_millisecond(1_778_702_400_000).unwrap();
    let end = Timestamp::from_millisecond(1_778_706_000_000).unwrap();

    client
        .request_funding_rates(RequestFundingRates::new(
            eth_perp_id(),
            Some(start),
            Some(end),
            NonZeroUsize::new(2),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_funding_rates");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Response(DataResponse::FundingRates(_)))
    })
    .await
    .expect("expected FundingRates response");

    if let DataEvent::Response(DataResponse::FundingRates(response)) = event {
        assert_eq!(response.instrument_id, eth_perp_id());
        assert_eq!(response.data.len(), 2);
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_does_not_emit_partial_response_at_page_cap() {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.rest_quota_per_min = Some(600_000);
    let (mut client, mut rx) = build_client(config);

    client.connect().await.expect("connect");
    drain_pending(&mut rx);
    state.funding_cap.store(true, Ordering::SeqCst);

    let start = Timestamp::from_millisecond(0).unwrap();
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();
    let page_span_ms = i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    let end_ms = i64::try_from(HISTORY_REQUEST_PAGE_CAP + 1).unwrap() * page_span_ms;
    let end = Timestamp::from_millisecond(end_ms).unwrap();

    client
        .request_funding_rates(RequestFundingRates::new(
            eth_perp_id(),
            Some(start),
            Some(end),
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_funding_rates");

    wait_until_async(
        || {
            let state = Arc::clone(&state);
            async move { state.funding_calls.load(Ordering::SeqCst) == HISTORY_REQUEST_PAGE_CAP }
        },
        Duration::from_secs(2),
    )
    .await;

    let response = next_event_matching(&mut rx, Duration::from_millis(100), |e| {
        matches!(e, DataEvent::Response(DataResponse::FundingRates(_)))
    })
    .await;

    assert_eq!(
        state.funding_calls.load(Ordering::SeqCst),
        HISTORY_REQUEST_PAGE_CAP,
    );
    assert!(response.is_none());

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_request_trades_emits_response() {
    let (addr, _state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    client
        .request_trades(RequestTrades::new(
            eth_perp_id(),
            None,
            None,
            NonZeroUsize::new(50),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_trades");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |e| {
        matches!(e, DataEvent::Response(DataResponse::Trades(_)))
    })
    .await
    .expect("expected Trades response");

    if let DataEvent::Response(DataResponse::Trades(response)) = event {
        assert_eq!(response.instrument_ids, vec![eth_perp_id()]);
        assert_eq!(response.data.len(), 1);
    }

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_request_quotes_unsupported_bails() {
    let (addr, _state) = start_server().await;
    let (client, _rx) = build_client(build_config(addr));

    let err = client
        .request_quotes(RequestQuotes::new(
            eth_perp_id(),
            None,
            None,
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("does not support historical quote requests"),
    );
}

#[rstest]
#[tokio::test]
async fn test_request_book_depth_unsupported_bails() {
    let (addr, _state) = start_server().await;
    let (client, _rx) = build_client(build_config(addr));

    let err = client
        .request_book_depth(RequestBookDepth::new(
            eth_perp_id(),
            None,
            None,
            None,
            NonZeroUsize::new(10),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("does not support historical order book depth requests"),
    );
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_bars_is_noop_for_unsupported_resolution() {
    let (addr, _state) = start_server().await;
    let (mut client, _rx) = build_client(build_config(addr));

    // A bar type that does not map to a Lighter resolution must be swallowed
    // by `unsubscribe_bars` rather than bubbled up; the engine routinely
    // tears down stale subscriptions on shutdown without knowing the venue's
    // supported set.
    let bar_type = BarType::new(
        eth_perp_id(),
        BarSpecification::new(3, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    );

    client
        .unsubscribe_bars(&UnsubscribeBars::new(
            bar_type,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_bars must not error on unsupported resolution");
}

#[rstest]
#[tokio::test]
async fn test_socket_state_events_use_configured_venue() {
    let (addr, state) = start_server().await;
    let venue = Venue::new("LIGHTER_CUSTOM");
    let mut config = build_config(addr);
    config.venue = Some(venue);
    let (mut client, _rx, mut system_rx) = build_client_with_system_events(config);

    client.connect().await.expect("connect");
    await_connection_count(&state, 1).await;

    let change = next_socket_state(&mut system_rx).await;
    let endpoint = Ustr::from("lighter-data-streams");

    assert_eq!(DataClient::client_id(&client), client_id());
    assert_eq!(DataClient::venue(&client), Some(venue));
    assert_eq!(change.client_id, client_id());
    assert_eq!(change.venue, Some(venue));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);

    client.disconnect().await.expect("disconnect");
    await_connection_count(&state, 0).await;
}

#[rstest]
#[tokio::test]
async fn test_socket_state_events_survive_websocket_client_replacement() {
    let (addr, state) = start_server().await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx, mut system_rx) =
        registry.scope(|| build_client_with_system_events(build_config(addr)));

    client.connect().await.expect("connect");
    await_connection_count(&state, 1).await;

    let change = next_socket_state(&mut system_rx).await;

    // `stop()` swaps in a freshly built WebSocket client. The replacement must
    // carry the sink, or socket state reporting dies after the first cycle.
    client.stop().expect("stop");
    await_connection_count(&state, 0).await;

    client.connect().await.expect("reconnect");
    await_connection_count(&state, 1).await;

    let replacement = next_socket_state(&mut system_rx).await;
    let endpoint = Ustr::from("lighter-data-streams");
    let handle = registry.handle(client_id(), endpoint).unwrap();

    assert_eq!(change.client_id, client_id());
    assert_eq!(change.venue, Some(*LIGHTER_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(replacement.client_id, client_id());
    assert_eq!(replacement.venue, Some(*LIGHTER_VENUE));
    assert_eq!(replacement.endpoint, endpoint);
    assert_eq!(replacement.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    let reconnect = next_socket_state(&mut system_rx).await;
    assert_eq!(reconnect.client_id, client_id());
    assert_eq!(reconnect.venue, Some(*LIGHTER_VENUE));
    assert_eq!(reconnect.endpoint, endpoint);
    assert_eq!(reconnect.state, SocketState::Disconnected);

    client.disconnect().await.expect("disconnect");
    assert!(registry.handle(client_id(), endpoint).is_none());
}

#[rstest]
#[tokio::test]
async fn test_socket_state_events_report_connection_loss_and_recovery() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx, mut system_rx) = build_client_with_system_events(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);
    assert_eq!(
        next_socket_state(&mut system_rx).await.state,
        SocketState::Connected
    );

    // The server acks this subscribe and then closes, so the client observes a
    // connection loss rather than a deliberate disconnect.
    state
        .drop_after_next_subscribe
        .store(true, Ordering::Relaxed);
    client
        .subscribe_trades(SubscribeTrades::new(
            eth_perp_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_trades");
    await_subscribe_count(&state, 1).await;

    let lost = next_socket_state(&mut system_rx).await;
    let recovered = next_socket_state(&mut system_rx).await;

    assert_eq!(lost.endpoint, "lighter-data-streams");
    assert_eq!(lost.state, SocketState::Disconnected);
    assert_eq!(recovered.endpoint, "lighter-data-streams");
    assert_eq!(recovered.state, SocketState::Connected);
}

#[rstest]
#[tokio::test]
async fn test_reconnect_replays_active_subscriptions() {
    // Trigger a server-initiated close after the second subscribe ack and
    // confirm the WS layer reconnects and replays both topics. This pins the
    // reconnect contract through the full DataClient surface (the websocket
    // crate has the same test against the raw client).
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let instrument_id = eth_perp_id();
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_deltas");
    await_subscribe_count(&state, 1).await;

    state
        .drop_after_next_subscribe
        .store(true, Ordering::Relaxed);

    client
        .subscribe_trades(SubscribeTrades::new(
            instrument_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_trades");
    await_subscribe_count(&state, 2).await;

    // After reconnect the WS layer replays both topics from subscription_args.
    // Total subscribes: original 2 + replay 2 = 4. The replay window is
    // RECONNECT_BASE_BACKOFF (250 ms) + jitter, so a generous timeout is fine.
    wait_until_async(
        || {
            let state = Arc::clone(&state);
            async move { state.subscribes.lock().await.len() >= 4 }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscribes().await;
    let book_count = subs
        .iter()
        .filter(|s| s["channel"] == "order_book/0")
        .count();
    let trade_count = subs.iter().filter(|s| s["channel"] == "trade/0").count();
    assert_eq!(book_count, 2, "book subscribe must replay");
    assert_eq!(trade_count, 2, "trade subscribe must replay");

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_disabled_discovery_and_robinhood_make_no_binary_endpoint_requests() {
    let (addr, state) = start_server().await;

    // Disabled discovery on Lighter Core must not call /api/v1/events.
    let (mut core_client, mut rx) = build_client(build_config(addr));
    core_client.connect().await.expect("connect core");
    drain_pending(&mut rx);

    core_client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(client_id()),
            Some(*LIGHTER_VENUE),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_instruments");

    let _ = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Instruments(_)))
    })
    .await
    .expect("instruments response");

    // Requesting a binary option ID when disabled must also make no /events call.
    core_client
        .request_instrument(RequestInstrument::new(
            InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER"),
            None,
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_instrument");
    core_client.disconnect().await.expect("disconnect core");

    // Robinhood Chain rejects opt-in binary options and makes no /events requests when disabled.
    let mut rh_opt_in = build_config(addr);
    rh_opt_in.deployment = LighterDeployment::Robinhood;
    rh_opt_in.binary_options = Some(LighterBinaryOptionsConfig::default());
    let err = LighterDataClient::new(client_id(), rh_opt_in).unwrap_err();
    assert!(err.to_string().contains("Lighter Core deployment"));

    let mut rh_config = build_config(addr);
    rh_config.deployment = LighterDeployment::Robinhood;
    let (mut rh_client, mut rh_rx) = build_client(rh_config);
    rh_client.connect().await.expect("connect robinhood");
    drain_pending(&mut rh_rx);
    rh_client.disconnect().await.expect("disconnect robinhood");

    assert_eq!(state.events_calls.load(Ordering::SeqCst), 0);
}

#[rstest]
#[tokio::test]
async fn test_binary_options_discovery_rolling_windows_and_recovery_after_expiry() {
    let (addr, state) = start_server().await;
    let fixture = load_json("http_binary_option_events.json");

    // Window 1 active on bootstrap.
    let mut window1 = fixture["events"][1].clone();
    window1["event_id"] = json!(20_001);
    window1["tag"] = json!("eth-updown-15m");
    window1["order_books"][0]["market_id"] = json!(41_001);
    window1["order_books"][0]["symbol"] = json!("ETH-UPDOWN-15M-1797489900");
    window1["order_books"][0]["status"] = json!("active");

    // Window 2 rolled in on refresh.
    let mut window2 = window1.clone();
    window2["event_id"] = json!(20_002);
    window2["start_at"] = json!(1_797_490_800_000_i64);
    window2["end_at"] = json!(1_797_491_700_000_i64);
    window2["order_books"][0]["market_id"] = json!(41_002);
    window2["order_books"][0]["symbol"] = json!("ETH-UPDOWN-15M-1797490800");
    window2["order_books"][0]["start_timestamp"] = json!(1_797_483_600_000_i64);
    window2["order_books"][0]["end_timestamp"] = json!(1_797_491_700_000_i64);

    // Settled expired market recovered by single-market lookup.
    let settled_event = fixture["events"][0].clone();

    {
        let mut queue = state.events_responses.lock().await;
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [window1]}));
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [window2.clone()]}));
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event.clone()]}));
        // Second filtered refresh after recovery must preserve 4331 in the WebSocket parser cache.
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [window2]}));
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event.clone()]}));
        queue.push_back(json!({"code": 200, "next_cursor": 92, "events": [settled_event]}));
    }

    let mut config = build_config(addr);
    config.binary_options = Some(
        LighterBinaryOptionsConfig::builder()
            .tag("eth-updown-15m".to_string())
            .event_kind(LighterEventKind::Recurrent)
            .build(),
    );

    let (mut client, mut rx) = build_client(config);
    client.connect().await.expect("connect");

    let mut bootstrapped_ids = Vec::new();

    while let Ok(event) = rx.try_recv() {
        if let DataEvent::Data(Data::Instrument(instrument)) = event {
            bootstrapped_ids.push(instrument.id());
        }
    }

    let w1_id = InstrumentId::from("ETH-UPDOWN-15M-1797489900-41001-BO.LIGHTER");
    assert!(bootstrapped_ids.contains(&w1_id));

    // Refresh via request_instruments discovers the rolled window 2.
    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(client_id()),
            Some(*LIGHTER_VENUE),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_instruments");

    let w2_id = InstrumentId::from("ETH-UPDOWN-15M-1797490800-41002-BO.LIGHTER");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Instruments(_)))
    })
    .await
    .expect("instruments response");

    let DataEvent::Response(DataResponse::Instruments(instruments_resp)) = event else {
        panic!("expected InstrumentsResponse, was {event:?}");
    };

    assert!(instruments_resp.data.iter().any(|i| i.id() == w2_id));

    // Recover an expired/settled binary option by single-market lookup.
    let settled_id = InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER");
    client
        .request_instrument(RequestInstrument::new(
            settled_id,
            None,
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_instrument settled");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Instrument(_)))
    })
    .await
    .expect("instrument response");

    let DataEvent::Response(DataResponse::Instrument(inst_resp)) = event else {
        panic!("expected InstrumentResponse, was {event:?}");
    };

    let InstrumentAny::BinaryOption(recovered) = inst_resp.data else {
        panic!("expected BinaryOption");
    };

    assert_eq!(recovered.id, settled_id);
    assert_eq!(recovered.raw_symbol.as_str(), "EXAMPLE-A");
    assert_eq!(recovered.price_precision, 3);
    assert_eq!(
        recovered.info.as_ref().unwrap().get_str("status"),
        Some("settled")
    );

    // Filtered refresh after recovery must preserve recovered market 4331 in the WebSocket cache.
    drain_pending(&mut rx);
    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(client_id()),
            Some(*LIGHTER_VENUE),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_instruments after recovery");
    next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Instruments(_)))
    })
    .await
    .expect("post-recovery instruments response");

    let mut bo_book_frame = load_json("ws_order_book_subscribed.json");
    bo_book_frame["channel"] = json!("order_book:4331");
    bo_book_frame["order_book"]["bids"] = json!([{"price": "0.450", "size": "10.000"}]);
    bo_book_frame["order_book"]["asks"] = json!([{"price": "0.550", "size": "10.000"}]);
    state.enqueue_push(bo_book_frame).await;

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            settled_id,
            BookType::L2_MBP,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .expect("subscribe_book_deltas recovered");

    let bo_delta_event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::BookDeltas(_)))
    })
    .await
    .expect("recovered instrument must remain in WebSocket parser cache across filtered refresh");

    let DataEvent::Data(Data::BookDeltas(bo_deltas)) = bo_delta_event else {
        panic!("expected BookDeltas, was {bo_delta_event:?}");
    };

    assert_eq!(bo_deltas.instrument_id, settled_id);

    // Non-publishing bounded lookup returns settled market 4332 without emitting Data::Instrument.
    drain_pending(&mut rx);
    let bounded_id = InstrumentId::from("EXAMPLE-B-4332-BO.LIGHTER");
    client
        .request_instrument(RequestInstrument::new(
            bounded_id,
            Some("1969-12-31T23:59:59Z".parse().unwrap()),
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_instrument bounded");

    let mut emitted_bounded = false;

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        if let DataEvent::Data(Data::Instrument(inst)) = event
            && inst.id() == bounded_id
        {
            emitted_bounded = true;
        }

        matches!(event, DataEvent::Response(DataResponse::Instrument(_)))
    })
    .await
    .expect("bounded instrument response");

    assert!(!emitted_bounded);

    let DataEvent::Response(DataResponse::Instrument(bounded_resp)) = event else {
        panic!("expected InstrumentResponse, was {event:?}");
    };

    assert_eq!(bounded_resp.data.id(), bounded_id);

    // Mismatched symbol or venue must emit correlated DataRequestFailed without polluting cache.
    drain_pending(&mut rx);
    let wrong_venue = InstrumentId::from("EXAMPLE-B-4332-BO.OTHER_VENUE");
    let wrong_venue_req_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            wrong_venue,
            None,
            None,
            Some(client_id()),
            wrong_venue_req_id,
            UnixNanos::default(),
            None,
        ))
        .expect("request_instrument wrong venue");

    let wrong_venue_failed = next_event_matching(
        &mut rx,
        Duration::from_secs(2),
        |event| matches!(event, DataEvent::RequestFailed(f) if f.request_id == wrong_venue_req_id),
    )
    .await
    .expect("wrong venue request must emit RequestFailed");
    assert!(matches!(wrong_venue_failed, DataEvent::RequestFailed(_)));

    let wrong_symbol = InstrumentId::from("WRONG-4332-BO.LIGHTER");
    let wrong_symbol_req_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            wrong_symbol,
            None,
            None,
            Some(client_id()),
            wrong_symbol_req_id,
            UnixNanos::default(),
            None,
        ))
        .expect("request_instrument wrong symbol");

    let wrong_symbol_failed = next_event_matching(
        &mut rx,
        Duration::from_secs(2),
        |event| matches!(event, DataEvent::RequestFailed(f) if f.request_id == wrong_symbol_req_id),
    )
    .await
    .expect("wrong symbol request must emit RequestFailed");
    assert!(matches!(wrong_symbol_failed, DataEvent::RequestFailed(_)));

    let queries = state.events_queries.lock().await;
    assert_eq!(queries.len(), 6);
    assert_eq!(
        queries[0].get("tag").map(String::as_str),
        Some("eth-updown-15m")
    );
    assert_eq!(queries[0].get("active").map(String::as_str), Some("true"));
    assert_eq!(
        queries[2].get("market_ids").map(String::as_str),
        Some("4331")
    );
    assert_eq!(queries[2].get("active"), None);
    assert_eq!(
        queries[4].get("market_ids").map(String::as_str),
        Some("4332")
    );
    assert_eq!(queries[4].get("active"), None);
    assert_eq!(
        queries[5].get("market_ids").map(String::as_str),
        Some("4332")
    );

    client.disconnect().await.expect("disconnect");
}
