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
    collections::HashMap,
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
        Query, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use jiff::Timestamp;
use nautilus_common::{
    cache::Cache,
    clients::{DataClient, ExecutionClient},
    live::runner::{
        replace_data_event_sender, replace_exec_event_sender, replace_system_event_sender,
    },
    messages::{
        DataEvent, SystemEvent,
        data::{
            DataRequestFailed, DataResponse, RequestBars, RequestBookDepth, RequestBookSnapshot,
            RequestFundingRates, RequestInstrument, RequestInstruments, RequestQuotes,
            RequestTrades, SubscribeBars, SubscribeBookDeltas, SubscribeBookDepth,
            SubscribeFundingRates, SubscribeIndexPrices, SubscribeInstrument,
            SubscribeInstrumentClose, SubscribeInstrumentStatus, SubscribeMarkPrices,
            SubscribeQuotes, SubscribeTrades, UnsubscribeBars, UnsubscribeBookDeltas,
            UnsubscribeBookDepth, UnsubscribeIndexPrices, UnsubscribeInstrument,
            UnsubscribeInstrumentClose, UnsubscribeInstrumentStatus, UnsubscribeMarkPrices,
            UnsubscribeQuotes, UnsubscribeTrades,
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
    config::{LighterBinaryOptionsConfig, LighterDataClientConfig, LighterExecutionClientConfig},
    data::LighterDataClient,
    execution::LighterExecutionClient,
    http::{
        client::LIGHTER_FUNDINGS_MAX_LIMIT,
        query::{LighterCandlesQuery, LighterEventKind, LighterFundingsQuery},
    },
};
use nautilus_live::{ExecutionClientCore, SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, Data, OrderBookDeltas, TradeTick},
    enums::{
        AccountType, AggregationSource, AggressorSide, BarAggregation, BookAction, BookType,
        InstrumentCloseType, MarketStatusAction, OmsType, PriceType, RecordFlag,
    },
    identifiers::{AccountId, ClientId, InstrumentId, TradeId, TraderId, Venue},
    instruments::{Instrument, InstrumentAny},
    orderbook::{OrderBook, analysis::book_check_integrity},
    types::{Price, Quantity},
};
use rstest::rstest;
use rust_decimal_macros::dec;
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
#[derive(Clone)]
pub(super) struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    subscribes: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unsubscribes: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unsubscribe_received: Arc<tokio::sync::Notify>,
    subscribe_errors: Arc<tokio::sync::Mutex<Vec<u64>>>,
    subscribe_error_gate: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    push_after_subscribe: Arc<tokio::sync::Mutex<Vec<String>>>,
    live_ws_tx: tokio::sync::broadcast::Sender<Option<String>>,
    drop_after_next_subscribe: Arc<AtomicBool>,
    funding_cap: Arc<AtomicBool>,
    funding_calls: Arc<AtomicUsize>,
    funding_queries: Arc<tokio::sync::Mutex<Vec<LighterFundingsQuery>>>,
    events_calls: Arc<AtomicUsize>,
    events_queries: Arc<tokio::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
    events_responses: Arc<tokio::sync::Mutex<std::collections::VecDeque<Value>>>,
    events_default_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    trades_queries: Arc<tokio::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
    trades_responses: Arc<tokio::sync::Mutex<std::collections::VecDeque<Value>>>,
    recent_trades_calls: Arc<AtomicUsize>,
    recent_trades_queries: Arc<tokio::sync::Mutex<Vec<std::collections::HashMap<String, String>>>>,
    recent_trades_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    order_book_details_calls: Arc<AtomicUsize>,
    order_book_orders_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    history_from_query: Arc<AtomicBool>,
    pub(super) rest_paths: Arc<tokio::sync::Mutex<Vec<String>>>,
    rest_calls_allowed: Arc<tokio::sync::Mutex<Option<usize>>>,
    pub(super) rest_calls_ungated: tokio::sync::watch::Sender<usize>,
}

impl Default for TestServerState {
    fn default() -> Self {
        let (live_ws_tx, _) = tokio::sync::broadcast::channel(128);

        Self {
            connection_count: Arc::default(),
            subscribes: Arc::default(),
            unsubscribes: Arc::default(),
            unsubscribe_received: Arc::default(),
            subscribe_errors: Arc::default(),
            subscribe_error_gate: Arc::default(),
            push_after_subscribe: Arc::default(),
            live_ws_tx,
            drop_after_next_subscribe: Arc::default(),
            funding_cap: Arc::default(),
            funding_calls: Arc::default(),
            funding_queries: Arc::default(),
            events_calls: Arc::default(),
            events_queries: Arc::default(),
            events_responses: Arc::default(),
            events_default_response: Arc::default(),
            trades_queries: Arc::default(),
            trades_responses: Arc::default(),
            recent_trades_calls: Arc::default(),
            recent_trades_queries: Arc::default(),
            recent_trades_response: Arc::default(),
            order_book_details_calls: Arc::default(),
            order_book_orders_response: Arc::default(),
            history_from_query: Arc::default(),
            rest_paths: Arc::default(),
            rest_calls_allowed: Arc::default(),
            rest_calls_ungated: tokio::sync::watch::Sender::new(usize::MAX),
        }
    }
}

impl TestServerState {
    fn send_live_frame(&self, frame: &Value) {
        let _ = self.live_ws_tx.send(Some(frame.to_string()));
    }

    fn force_close_sockets(&self) {
        let _ = self.live_ws_tx.send(None);
    }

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

async fn intercept_rest(
    State(state): State<Arc<TestServerState>>,
    request: Request,
    next: Next,
) -> Response {
    let path = request.uri().path().to_string();
    if path == "/stream" {
        return next.run(request).await;
    }

    let call = {
        let mut paths = state.rest_paths.lock().await;
        paths.push(path);
        paths.len()
    };

    let mut ungated = state.rest_calls_ungated.subscribe();
    ungated
        .wait_for(|ungated| call <= *ungated)
        .await
        .expect("gate sender");

    if let Some(allowed) = state.rest_calls_allowed.lock().await.as_mut() {
        if *allowed == 0 {
            let body = load_json("http_error_invalid_param.json").to_string();
            return (StatusCode::BAD_REQUEST, body).into_response();
        }

        *allowed -= 1;
    }

    next.run(request).await
}

async fn order_book_details(State(state): State<Arc<TestServerState>>) -> Response {
    state
        .order_book_details_calls
        .fetch_add(1, Ordering::SeqCst);
    (
        StatusCode::OK,
        std::fs::read_to_string(data_path().join("http_order_book_details.json")).unwrap(),
    )
        .into_response()
}

async fn order_book_orders(State(state): State<Arc<TestServerState>>) -> Response {
    if let Some(custom) = state.order_book_orders_response.lock().await.clone() {
        return (StatusCode::OK, custom.to_string()).into_response();
    }

    (
        StatusCode::OK,
        std::fs::read_to_string(data_path().join("http_order_book_orders.json")).unwrap(),
    )
        .into_response()
}

async fn recent_trades(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    state.recent_trades_calls.fetch_add(1, Ordering::SeqCst);
    state.recent_trades_queries.lock().await.push(query);

    if let Some(custom) = state.recent_trades_response.lock().await.clone() {
        return (StatusCode::OK, custom.to_string()).into_response();
    }

    (
        StatusCode::OK,
        std::fs::read_to_string(data_path().join("http_recent_trades.json")).unwrap(),
    )
        .into_response()
}

async fn trades(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<std::collections::HashMap<String, String>>,
) -> Response {
    state.trades_queries.lock().await.push(query);
    let body = state
        .trades_responses
        .lock()
        .await
        .pop_front()
        .unwrap_or_else(|| json!({"code": 200, "trades": []}));
    (StatusCode::OK, body.to_string()).into_response()
}

async fn fundings(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<LighterFundingsQuery>,
) -> Response {
    state.funding_queries.lock().await.push(query.clone());

    if state.funding_cap.load(Ordering::SeqCst) {
        assert_eq!(query.resolution, LighterFundingResolution::OneHour,);
        assert_eq!(query.count_back, i64::from(LIGHTER_FUNDINGS_MAX_LIMIT));
        state.funding_calls.fetch_add(1, Ordering::SeqCst);
    }

    if state.history_from_query.load(Ordering::SeqCst) {
        let interval_ms = query.resolution.interval_millis();
        let first = query.start_timestamp.div_euclid(interval_ms)
            + i64::from(query.start_timestamp % interval_ms != 0);
        let rows: Vec<Value> = (first..)
            .map(|index| index * interval_ms)
            .take_while(|ts| *ts < query.end_timestamp)
            .map(|ts| {
                json!({
                    "timestamp": ts / 1_000,
                    "value": "0.01",
                    "rate": "0.0012",
                    "direction": "long",
                })
            })
            .collect();
        let body = json!({"code": 200, "resolution": "1h", "fundings": rows});
        return (StatusCode::OK, body.to_string()).into_response();
    }

    if state.funding_cap.load(Ordering::SeqCst) {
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

async fn candles(
    State(state): State<Arc<TestServerState>>,
    Query(query): Query<LighterCandlesQuery>,
) -> Response {
    if state.history_from_query.load(Ordering::SeqCst) {
        let first = query.start_timestamp.div_euclid(60_000)
            + i64::from(query.start_timestamp % 60_000 != 0);
        let rows: Vec<Value> = (first..)
            .map(|index| index * 60_000)
            .take_while(|ts| *ts < query.end_timestamp)
            .map(|ts| {
                json!({
                    "t": ts,
                    "o": 2361.11,
                    "h": 2362.22,
                    "l": 2360.00,
                    "c": 2361.31,
                    "v": 1.2345,
                    "V": 2914.872195,
                    "i": ts / 60_000,
                })
            })
            .collect();
        let body = json!({"code": 200, "r": "1m", "c": rows});
        return (StatusCode::OK, body.to_string()).into_response();
    }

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
    let mut live_ws_rx = state.live_ws_tx.subscribe();
    let _ = sink
        .send(Message::Text(
            json!({"type":"connected"}).to_string().into(),
        ))
        .await;

    loop {
        let message = tokio::select! {
            live = live_ws_rx.recv() => {
                match live {
                    Ok(Some(payload)) => {
                        if sink.send(Message::Text(payload.into())).await.is_err() {
                            break;
                        }
                        continue;
                    }
                    Ok(None) => {
                        let _ = sink.send(Message::Close(None)).await;
                        break;
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
                }
            }
            next = stream.next() => {
                match next {
                    Some(Ok(msg)) => msg,
                    _ => break,
                }
            }
        };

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
                            let gate = state.subscribe_error_gate.lock().await.take();
                            if let Some(rx) = gate {
                                let _ = rx.await;
                            }

                            let mut error = json!({
                                "type": "error",
                                "code": code,
                                "message": "injected subscribe failure",
                            });

                            if code == 30_012
                                && let Some(ch) = value.get("channel").and_then(Value::as_str)
                            {
                                error["channel"] = json!(ch);
                            }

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
        .route("/api/v1/trades", get(trades))
        .route("/api/v1/fundings", get(fundings))
        .route("/api/v1/candles", get(candles))
        .route("/api/v1/events", get(events))
        .route("/stream", get(handle_ws_upgrade))
        .layer(from_fn_with_state(Arc::clone(&state), intercept_rest))
        .with_state(state)
}

pub(super) async fn start_server() -> (SocketAddr, Arc<TestServerState>) {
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

pub(super) fn build_config(addr: SocketAddr) -> LighterDataClientConfig {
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

    let start = Timestamp::from_millisecond(1_700_000_060_000).unwrap();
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

    let DataEvent::Response(mut response) = event else {
        panic!("expected bars response");
    };

    response.trim_to_bounds();

    let DataResponse::Bars(response) = response else {
        panic!("expected bars response");
    };

    let start_ns = UnixNanos::from_millis(1_700_000_060_000);
    let end_ns = UnixNanos::from_millis(1_700_000_120_000);

    let expected = [
        Bar::new(
            bar_type,
            Price::from("2361.11"),
            Price::from("2362.22"),
            Price::from("2360.00"),
            Price::from("2361.31"),
            Quantity::from("1.2345"),
            UnixNanos::from_millis(1_700_000_000_000),
            start_ns,
        ),
        Bar::new(
            bar_type,
            Price::from("2361.31"),
            Price::from("2363.00"),
            Price::from("2361.10"),
            Price::from("2362.50"),
            Quantity::from("0.5000"),
            start_ns,
            end_ns,
        ),
    ];

    assert_eq!(response.bar_type, bar_type);
    assert_eq!(response.start, Some(start_ns));
    assert_eq!(response.end, Some(end_ns));
    assert!(response.ts_init > end_ns);
    assert_eq!(&response.data[..], &expected);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_emits_response() {
    let (addr, state) = start_server().await;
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

    let DataEvent::Response(mut response) = event else {
        panic!("expected FundingRates response");
    };

    response.trim_to_bounds();

    let DataResponse::FundingRates(response) = response else {
        panic!("expected FundingRates response");
    };

    let start_ns = UnixNanos::from_millis(1_778_702_400_000);
    let end_ns = UnixNanos::from_millis(1_778_706_000_000);
    assert_eq!(response.instrument_id, eth_perp_id());
    assert_eq!(response.start, Some(start_ns));
    assert_eq!(response.end, Some(end_ns));
    assert!(response.ts_init > end_ns);
    assert_eq!(response.data.len(), 2);

    for (update, (ts, rate)) in response
        .data
        .iter()
        .zip([(start_ns, dec!(0.000012)), (end_ns, dec!(-0.000002))])
    {
        assert_eq!(update.instrument_id, eth_perp_id());
        assert_eq!(update.rate, rate);
        assert_eq!(update.interval, Some(60));
        assert_eq!(update.next_funding_ns, None);
        assert_eq!(update.ts_event, ts);
        assert_eq!(update.ts_init, ts);
    }

    let queries = state.funding_queries.lock().await;
    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].market_id, 0);
    assert_eq!(queries[0].resolution, LighterFundingResolution::OneHour);
    assert_eq!(queries[0].start_timestamp, 1_778_702_400_000);
    assert_eq!(queries[0].end_timestamp, 1_778_706_001_000);
    assert_eq!(queries[0].count_back, 100);
    drop(queries);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::without_rows(false)]
#[case::with_rows(true)]
#[tokio::test]
async fn test_request_funding_rates_fails_at_page_cap(#[case] with_rows: bool) {
    let (addr, state) = start_server().await;
    let mut config = build_config(addr);
    config.rest_quota_per_min = Some(600_000);
    let (mut client, mut rx) = build_client(config);

    client.connect().await.expect("connect");
    drain_pending(&mut rx);
    state.funding_cap.store(true, Ordering::SeqCst);
    state.history_from_query.store(with_rows, Ordering::SeqCst);

    let start = Timestamp::from_millisecond(0).unwrap();
    let interval_ms = LighterFundingResolution::OneHour.interval_millis();
    let page_rows = usize::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1);
    let page_span_ms = i64::from(LIGHTER_FUNDINGS_MAX_LIMIT - 1) * interval_ms;
    let end_ms = i64::try_from(HISTORY_REQUEST_PAGE_CAP + 1).unwrap() * page_span_ms;
    let end = Timestamp::from_millisecond(end_ms).unwrap();
    let request_id = UUID4::new();

    client
        .request_funding_rates(RequestFundingRates::new(
            eth_perp_id(),
            Some(start),
            Some(end),
            None,
            Some(client_id()),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("request_funding_rates");

    let failure = next_request_failure(&mut rx).await;

    client.disconnect().await.expect("disconnect");

    assert_eq!(
        state.funding_calls.load(Ordering::SeqCst),
        HISTORY_REQUEST_PAGE_CAP,
    );
    assert_eq!(failure.request_id, request_id);
    assert!(
        failure
            .reason
            .starts_with("failed to request Lighter funding rates for ETH-PERP.LIGHTER: "),
        "was: {}",
        failure.reason,
    );
    assert!(
        failure.reason.contains("500 pages"),
        "was: {}",
        failure.reason
    );
    assert_eq!(
        failure
            .response
            .as_ref()
            .and_then(DataResponse::record_count),
        with_rows.then_some(HISTORY_REQUEST_PAGE_CAP * page_rows),
    );

    if let Some(DataResponse::FundingRates(partial)) = &failure.response {
        let missing_ms = i64::try_from(HISTORY_REQUEST_PAGE_CAP).unwrap() * page_span_ms;
        let last_ms = u64::try_from(missing_ms - interval_ms).unwrap();
        assert_eq!(partial.data[0].ts_event, UnixNanos::default());
        assert_eq!(
            partial.data.last().unwrap().ts_event,
            UnixNanos::from_millis(last_ms),
        );
    }

    assert!(rx.try_recv().is_err());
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
        let tick = &response.data[0];
        assert_eq!(tick.instrument_id, eth_perp_id());
        assert_eq!(tick.price, Price::from("2361.31"));
        assert_eq!(tick.size, Quantity::from("0.0005"));
        assert_eq!(tick.aggressor_side, AggressorSide::Sell);
        assert_eq!(tick.trade_id.to_string(), "19211490282");
    }

    client.disconnect().await.expect("disconnect");
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RequestFamily {
    Instruments,
    Instrument,
    BookSnapshot,
    Trades,
    Bars,
    FundingRates,
}

impl RequestFamily {
    const ALL: [Self; 6] = [
        Self::Instruments,
        Self::Instrument,
        Self::BookSnapshot,
        Self::Trades,
        Self::Bars,
        Self::FundingRates,
    ];

    const fn description(self) -> &'static str {
        match self {
            Self::Instruments => "instruments request",
            Self::Instrument => "instrument request",
            Self::BookSnapshot => "book snapshot request",
            Self::Trades => "trades request",
            Self::Bars => "bars request",
            Self::FundingRates => "funding rates request",
        }
    }

    const fn response_kind(self) -> &'static str {
        match self {
            Self::Instruments => "Instruments",
            Self::Instrument => "Instrument",
            Self::BookSnapshot => "Book",
            Self::Trades => "Trades",
            Self::Bars => "Bars",
            Self::FundingRates => "FundingRates",
        }
    }

    fn submit(
        self,
        client: &LighterDataClient,
        range_ms: Option<(i64, i64)>,
    ) -> (UUID4, anyhow::Result<()>) {
        let id = UUID4::new();
        let ts = UnixNanos::default();
        let start = range_ms.map(|(start, _)| Timestamp::from_millisecond(start).unwrap());
        let end = range_ms.map(|(_, end)| Timestamp::from_millisecond(end).unwrap());
        let client_id = Some(client_id());
        let instrument_id = eth_perp_id();

        let result = match self {
            Self::Instruments => {
                let venue = Some(*LIGHTER_VENUE);
                let request = RequestInstruments::new(start, end, client_id, venue, id, ts, None);
                client.request_instruments(request)
            }
            Self::Instrument => {
                let request =
                    RequestInstrument::new(instrument_id, start, end, client_id, id, ts, None);
                client.request_instrument(request)
            }
            Self::BookSnapshot => {
                let request =
                    RequestBookSnapshot::new(instrument_id, None, client_id, id, ts, None);
                client.request_book_snapshot(request)
            }
            Self::Trades => {
                let request =
                    RequestTrades::new(instrument_id, start, end, None, client_id, id, ts, None);
                client.request_trades(request)
            }
            Self::Bars => {
                let bar_type = BarType::from("ETH-PERP.LIGHTER-1-MINUTE-LAST-EXTERNAL");
                let request = RequestBars::new(bar_type, start, end, None, client_id, id, ts, None);
                client.request_bars(request)
            }
            Self::FundingRates => {
                let request = RequestFundingRates::new(
                    instrument_id,
                    start,
                    end,
                    None,
                    client_id,
                    id,
                    ts,
                    None,
                );
                client.request_funding_rates(request)
            }
        };

        (id, result)
    }
}

/// Returns the next event, which must be a request failure.
async fn next_request_failure(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> DataRequestFailed {
    let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("request must complete");
    let Some(DataEvent::RequestFailed(failure)) = event else {
        panic!("expected a request failure, was {event:?}");
    };

    failure
}

#[rstest]
#[case::instruments(RequestFamily::Instruments, "failed to request Lighter instruments: ")]
#[case::instrument(
    RequestFamily::Instrument,
    "failed to request Lighter instrument ETH-PERP.LIGHTER: "
)]
#[case::book_snapshot(
    RequestFamily::BookSnapshot,
    "failed to request Lighter book snapshot for ETH-PERP.LIGHTER: "
)]
#[case::trades(
    RequestFamily::Trades,
    "failed to request Lighter trades for ETH-PERP.LIGHTER, no trades delivered: "
)]
#[case::bars(
    RequestFamily::Bars,
    "failed to request Lighter bars for ETH-PERP.LIGHTER-1-MINUTE-LAST-EXTERNAL: "
)]
#[case::funding_rates(
    RequestFamily::FundingRates,
    "failed to request Lighter funding rates for ETH-PERP.LIGHTER: "
)]
#[tokio::test]
async fn test_refused_request_fails_once_and_next_request_succeeds(
    #[case] family: RequestFamily,
    #[case] reason: &str,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    *state.rest_calls_allowed.lock().await = Some(0);
    let (failed_id, result) = family.submit(&client, None);
    result.expect("venue refusal happens after admission");
    let failure = next_request_failure(&mut rx).await;

    *state.rest_calls_allowed.lock().await = None;
    let (id, result) = family.submit(&client, None);
    result.expect("request");
    let event = next_event_matching(&mut rx, Duration::from_secs(10), |event| {
        !matches!(event, DataEvent::Data(Data::Instrument(_)))
    })
    .await;

    client.disconnect().await.expect("disconnect");

    assert_eq!(failure.request_id, failed_id);
    assert!(
        failure.reason.starts_with(reason),
        "was: {}",
        failure.reason
    );
    assert!(
        failure.reason.contains("invalid param"),
        "was: {}",
        failure.reason
    );
    assert!(failure.response.is_none());

    let Some(DataEvent::Response(response)) = event else {
        panic!("expected a response, was {event:?}");
    };

    assert_eq!(response.correlation_id(), &id);
    assert_eq!(response.kind(), family.response_kind());
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::trades(RequestFamily::Trades)]
#[case::bars(RequestFamily::Bars)]
#[case::funding_rates(RequestFamily::FundingRates)]
#[tokio::test]
async fn test_request_without_rows_in_range_succeeds_empty(#[case] family: RequestFamily) {
    let (addr, _state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let (id, result) = family.submit(&client, Some((1_000_000_000_000, 1_000_000_060_000)));
    result.expect("request");
    let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("empty request must complete");

    client.disconnect().await.expect("disconnect");

    let Some(DataEvent::Response(response)) = event else {
        panic!("expected a response, was {event:?}");
    };

    assert_eq!(response.correlation_id(), &id);
    assert_eq!(response.kind(), family.response_kind());
    assert_eq!(response.record_count(), Some(0));
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::bars(RequestFamily::Bars, 60_000, 500)]
#[case::funding_rates(RequestFamily::FundingRates, 3_600_000, 99)]
#[tokio::test]
async fn test_history_failure_keeps_rows_from_completed_pages(
    #[case] family: RequestFamily,
    #[case] interval_ms: i64,
    #[case] page_rows: usize,
) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    state.history_from_query.store(true, Ordering::SeqCst);
    *state.rest_calls_allowed.lock().await = Some(2);

    let rows = 2 * page_rows + 5;
    let start_ms = 1_699_999_200_000;
    let end_ms = start_ms + i64::try_from(rows - 1).unwrap() * interval_ms;
    let (failed_id, result) = family.submit(&client, Some((start_ms, end_ms)));
    result.expect("request");
    let failure = next_request_failure(&mut rx).await;

    let partial_times = history_times(failure.response.as_ref().expect("completed pages"));
    let next_ms = i64::try_from(partial_times.last().unwrap().1.as_millis()).unwrap() + 1;

    *state.rest_calls_allowed.lock().await = None;
    let (next_id, result) = family.submit(&client, Some((next_ms, end_ms)));
    result.expect("request");
    let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
        .await
        .expect("request must complete");

    client.disconnect().await.expect("disconnect");

    let Some(DataEvent::Response(rest)) = event else {
        panic!("expected a response, was {event:?}");
    };

    // The requested bounds apply to `ts_init`, which is the close for bars
    let event_offset_ms = if family == RequestFamily::Bars {
        interval_ms
    } else {
        0
    };
    let expected: Vec<_> = (0..rows)
        .map(|row| {
            let ts_ms = start_ms + i64::try_from(row).unwrap() * interval_ms;
            let ts_event = UnixNanos::from_millis(u64::try_from(ts_ms - event_offset_ms).unwrap());
            let ts_init = UnixNanos::from_millis(u64::try_from(ts_ms).unwrap());
            (ts_event, ts_init)
        })
        .collect();

    assert_eq!(failure.request_id, failed_id);
    assert!(
        failure.reason.contains("invalid param"),
        "was: {}",
        failure.reason
    );
    assert_eq!(
        failure.response.as_ref().map(DataResponse::correlation_id),
        Some(&failed_id),
    );
    assert_eq!(partial_times, expected[..2 * page_rows]);
    assert_eq!(rest.correlation_id(), &next_id);
    assert_eq!(history_times(&rest), expected[2 * page_rows..]);
    assert!(rx.try_recv().is_err());
}

fn history_times(response: &DataResponse) -> Vec<(UnixNanos, UnixNanos)> {
    match response {
        DataResponse::Bars(response) => response
            .data
            .iter()
            .map(|bar| (bar.ts_event, bar.ts_init))
            .collect(),
        DataResponse::FundingRates(response) => response
            .data
            .iter()
            .map(|update| (update.ts_event, update.ts_init))
            .collect(),
        other => panic!("expected bars or funding rates, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_history_failure_keeps_latest_rows_within_limit() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    state.history_from_query.store(true, Ordering::SeqCst);
    *state.rest_calls_allowed.lock().await = Some(2);

    // The lookback is one interval longer than the limit, so three pages cover 1,200 bars
    let limit = 1_200;
    let end_ms = 1_699_999_200_000;
    let request_id = UUID4::new();
    client
        .request_bars(RequestBars::new(
            BarType::from("ETH-PERP.LIGHTER-1-MINUTE-LAST-EXTERNAL"),
            None,
            Some(Timestamp::from_millisecond(end_ms).unwrap()),
            NonZeroUsize::new(limit),
            Some(client_id()),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("request_bars");
    let failure = next_request_failure(&mut rx).await;

    client.disconnect().await.expect("disconnect");

    let start_ms = end_ms - i64::try_from(limit).unwrap() * 60_000;
    let expected: Vec<_> = (0..1_000)
        .map(|row| UnixNanos::from_millis(u64::try_from(start_ms + row * 60_000).unwrap()))
        .collect();
    let closes: Vec<_> = history_times(failure.response.as_ref().expect("completed pages"))
        .into_iter()
        .map(|(_, ts_init)| ts_init)
        .collect();
    assert_eq!(failure.request_id, request_id);
    assert_eq!(closes, expected);
}

#[rstest]
#[tokio::test]
async fn test_shutdown_discards_rows_from_completed_history_pages() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    state.history_from_query.store(true, Ordering::SeqCst);
    state.rest_paths.lock().await.clear();
    state.rest_calls_ungated.send_replace(2);

    let range_ms = Some((1_699_999_200_000, 1_700_119_200_000));
    let (id, result) = RequestFamily::Bars.submit(&client, range_ms);
    result.expect("request");
    wait_until_async(
        || async { state.rest_paths.lock().await.len() == 3 },
        Duration::from_secs(10),
    )
    .await;

    client.stop().expect("stop");
    let failure = next_request_failure(&mut rx).await;

    state.rest_calls_ungated.send_replace(usize::MAX);
    client.disconnect().await.expect("disconnect");

    assert_eq!(failure.request_id, id);
    assert_eq!(failure.reason, "Lighter bars request cancelled");
    assert!(failure.response.is_none());
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_request_missing_instrument_fails() {
    let (addr, _state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            InstrumentId::from("MISSING-PERP.LIGHTER"),
            None,
            None,
            Some(client_id()),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("request_instrument");
    let failure = next_request_failure(&mut rx).await;

    client.disconnect().await.expect("disconnect");

    assert_eq!(failure.request_id, request_id);
    assert!(
        failure.reason.contains("MISSING-PERP.LIGHTER"),
        "was: {}",
        failure.reason,
    );
    assert!(failure.response.is_none());
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_publishes_nothing_when_binary_option_discovery_fails() {
    let (addr, state) = start_server().await;
    *state.events_default_response.lock().await = Some(load_json("http_binary_option_events.json"));
    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx) = build_client(config);
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    // The order book details succeed before the events call fails
    *state.rest_calls_allowed.lock().await = Some(1);
    let (id, result) = RequestFamily::Instruments.submit(&client, None);
    result.expect("request");
    let failure = next_request_failure(&mut rx).await;

    client.disconnect().await.expect("disconnect");

    assert_eq!(
        state.rest_paths.lock().await.last().unwrap(),
        "/api/v1/events"
    );
    assert_eq!(failure.request_id, id);
    assert!(failure.response.is_none());
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case::stop("stop")]
#[case::reset("reset")]
#[case::dispose("dispose")]
#[case::disconnect("disconnect")]
#[tokio::test]
async fn test_shutdown_completes_pending_requests(#[case] boundary: &str) {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));
    client.connect().await.expect("connect");
    drain_pending(&mut rx);
    state.rest_paths.lock().await.clear();
    state.rest_calls_ungated.send_replace(0);

    let mut pending: HashMap<_, _> = RequestFamily::ALL
        .into_iter()
        .map(|family| {
            let (id, result) = family.submit(&client, None);
            result.expect("request before shutdown");
            (id, family)
        })
        .collect();

    // The refresh lock lets one of the two instrument requests reach the venue at a time
    wait_until_async(
        || async { state.rest_paths.lock().await.len() == RequestFamily::ALL.len() - 1 },
        Duration::from_secs(10),
    )
    .await;

    match boundary {
        "stop" => client.stop().expect("stop"),
        "reset" => client.reset().expect("reset"),
        "dispose" => client.dispose().expect("dispose"),
        _ => client.disconnect().await.expect("disconnect"),
    }

    for family in RequestFamily::ALL {
        assert!(
            family.submit(&client, None).1.is_err(),
            "{family:?} after {boundary}"
        );
    }

    for _ in RequestFamily::ALL {
        let failure = next_request_failure(&mut rx).await;
        let family = pending
            .remove(&failure.request_id)
            .expect("one outcome per request");
        assert_eq!(
            failure.reason,
            format!("Lighter {} cancelled", family.description()),
        );
        assert!(failure.response.is_none());
    }

    // Venue responses after shutdown must not publish late data
    state.rest_calls_ungated.send_replace(usize::MAX);
    client.disconnect().await.expect("disconnect");
    assert!(rx.try_recv().is_err());

    client.connect().await.expect("reconnect");
    drain_pending(&mut rx);
    let mut pending: HashMap<_, _> = RequestFamily::ALL
        .into_iter()
        .map(|family| {
            let (id, result) = family.submit(&client, None);
            result.expect("request after reconnect");
            (id, family)
        })
        .collect();

    for _ in RequestFamily::ALL {
        let event = next_event_matching(&mut rx, Duration::from_secs(10), |event| {
            !matches!(event, DataEvent::Data(Data::Instrument(_)))
        })
        .await;
        let Some(DataEvent::Response(response)) = event else {
            panic!("expected a response after reconnect, was {event:?}");
        };
        let family = pending
            .remove(response.correlation_id())
            .expect("one outcome per request");
        assert_eq!(response.kind(), family.response_kind());
    }

    client.disconnect().await.expect("disconnect");
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_dropped_client_completes_pending_request() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));
    client.connect().await.expect("connect");
    drain_pending(&mut rx);
    state.rest_paths.lock().await.clear();
    state.rest_calls_ungated.send_replace(0);

    let (id, result) = RequestFamily::FundingRates.submit(&client, None);
    result.expect("request");
    wait_until_async(
        || async { state.rest_paths.lock().await.len() == 1 },
        Duration::from_secs(10),
    )
    .await;

    drop(client);
    let failure = next_request_failure(&mut rx).await;

    assert_eq!(failure.request_id, id);
    assert_eq!(failure.reason, "Lighter funding rates request cancelled");
    assert!(failure.response.is_none());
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
    let request_id = UUID4::new();
    core_client
        .request_instrument(RequestInstrument::new(
            InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER"),
            None,
            None,
            Some(client_id()),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("request_instrument");

    let failure = next_request_failure(&mut rx).await;
    assert_eq!(failure.request_id, request_id);
    assert!(failure.reason.contains("discovery is disabled"));
    assert!(failure.response.is_none());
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

struct BoEventWindow<'a> {
    event_id: i64,
    market_id: i64,
    symbol: &'a str,
    start_ms: i64,
    end_ms: i64,
    is_frozen: bool,
    status: &'a str,
    settlement_price: Option<i32>,
    outcome: i32,
}

fn active_bo_event_window(spec: &BoEventWindow<'_>) -> Value {
    let fixture = load_json("http_binary_option_events.json");
    let mut event = fixture["events"][1].clone();
    event["event_id"] = json!(spec.event_id);
    event["tag"] = json!("eth-updown-15m");
    event["start_at"] = json!(spec.start_ms);
    event["end_at"] = json!(spec.end_ms);
    event["order_books"][0]["market_id"] = json!(spec.market_id);
    event["order_books"][0]["symbol"] = json!(spec.symbol);
    event["order_books"][0]["status"] = json!(spec.status);
    event["order_books"][0]["is_frozen"] = json!(spec.is_frozen);
    event["order_books"][0]["start_timestamp"] = json!(spec.start_ms);
    event["order_books"][0]["end_timestamp"] = json!(spec.end_ms);
    event["order_books"][0]["price_decimals"] = json!(3);
    event["order_books"][0]["supported_price_decimals"] = json!(3);
    event["order_books"][0]["settlement_cap"] = json!(1000);
    event["order_books"][0]["default_price"] = json!(500);
    event["order_books"][0]["outcome"] = json!(spec.outcome);

    if let Some(price) = spec.settlement_price {
        event["order_books"][0]["settlement_price"] = json!(price);
    }

    event["order_books"][0]["stats"]["market_id"] = json!(spec.market_id);
    event["order_books"][0]["stats"]["symbol"] = json!(spec.symbol);
    event["order_books"][0]["stats"]["status"] = json!(spec.status);
    event["order_books"][0]["stats"]["outcome"] = json!(spec.outcome);
    event
}

fn bo_market_stats_frame(
    kind: &str,
    market_id: i64,
    symbol: &str,
    status: &str,
    outcome: i32,
    timestamp_ms: u64,
) -> Value {
    json!({
        "type": kind,
        "channel": format!("bo_market_stats:{market_id}"),
        "bo_market_stats": {
            "symbol": symbol,
            "market_id": market_id,
            "mid_price": "",
            "best_ask_price": "",
            "best_bid_price": "",
            "last_trade_price": "0.00",
            "daily_base_token_volume": 0,
            "daily_quote_token_volume": 0,
            "daily_price_low": 0,
            "daily_price_high": 0,
            "daily_price_change": 0,
            "lifetime_quote_token_volume": 0,
            "open_interest": "0.0000",
            "status": status,
            "outcome": outcome
        },
        "timestamp": timestamp_ms
    })
}

#[rstest]
#[tokio::test]
async fn test_binary_option_book_recovery_quotes_trades_and_bar_rejection() {
    let (addr, state) = start_server().await;
    let now_ms = Timestamp::now().as_millisecond();
    let market_id = 42_001;
    let symbol = "ETH-UPDOWN-15M-ACTIVE";

    let event = active_bo_event_window(&BoEventWindow {
        event_id: 30_001,
        market_id,
        symbol,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 600_000,
        is_frozen: false,
        status: "active",
        settlement_price: None,
        outcome: 0,
    });

    state
        .events_responses
        .lock()
        .await
        .push_back(json!({"code": 200, "next_cursor": 0, "events": [event]}));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx) = build_client(config);
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-ACTIVE-42001-BO.LIGHTER");

    // 1. Order book snapshot, sequential delta, depth, and nonce-gap book recovery.
    let mut snapshot = load_json("ws_order_book_subscribed.json");
    snapshot["channel"] = json!("order_book:42001");
    snapshot["order_book"]["nonce"] = json!(100);
    snapshot["order_book"]["begin_nonce"] = json!(100);
    snapshot["order_book"]["bids"] = json!([{"price": "0.480", "size": "10.000"}]);
    snapshot["order_book"]["asks"] = json!([{"price": "0.520", "size": "12.000"}]);
    state.enqueue_push(snapshot.clone()).await;

    let mut recovery_snapshot = snapshot.clone();
    recovery_snapshot["order_book"]["nonce"] = json!(110);
    recovery_snapshot["order_book"]["begin_nonce"] = json!(110);
    recovery_snapshot["order_book"]["bids"] = json!([{"price": "0.490", "size": "25.000"}]);
    state.enqueue_push(recovery_snapshot).await;

    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            bo_id,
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
    client
        .subscribe_book_depth(SubscribeBookDepth::new(
            bo_id,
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

    let initial_deltas = next_event_matching(
        &mut rx,
        Duration::from_secs(2),
        |event| matches!(event, DataEvent::Data(Data::BookDeltas(d)) if d.instrument_id == bo_id),
    )
    .await
    .expect("initial BO book deltas");

    let DataEvent::Data(Data::BookDeltas(deltas)) = initial_deltas else {
        panic!("expected BookDeltas");
    };

    let mut book = OrderBook::new(bo_id, BookType::L2_MBP);
    book.apply_deltas(&deltas).unwrap();
    assert_eq!(book.best_bid_price(), Some(Price::from("0.480")));
    assert_eq!(book.best_ask_price(), Some(Price::from("0.520")));

    // Wait for depth snapshot from cache/stream.
    next_event_matching(
        &mut rx,
        Duration::from_secs(2),
        |event| matches!(event, DataEvent::Data(Data::BookDepth(d)) if d.instrument_id == bo_id),
    )
    .await
    .expect("initial BO depth");

    // Inject a nonce gap (begin_nonce=105 != expected 100) to trigger automatic book recovery.
    let mut gap_update = load_json("ws_order_book_update.json");
    gap_update["channel"] = json!("order_book:42001");
    gap_update["order_book"]["begin_nonce"] = json!(105);
    gap_update["order_book"]["nonce"] = json!(106);
    gap_update["order_book"]["bids"] = json!([{"price": "0.485", "size": "1.000"}]);
    state.send_live_frame(&gap_update);

    let recovered = next_event_matching(&mut rx, Duration::from_secs(3), |event| {
        matches!(
            event,
            DataEvent::Data(Data::BookDeltas(d))
                if d.instrument_id == bo_id
                    && d.deltas.iter().any(|delta| delta.sequence == 110)
        )
    })
    .await
    .expect("recovered BO snapshot after nonce gap");

    let DataEvent::Data(Data::BookDeltas(recovered_deltas)) = recovered else {
        panic!("expected recovered BookDeltas");
    };

    book.apply_deltas(&recovered_deltas).unwrap();
    assert_eq!(book.best_bid_price(), Some(Price::from("0.490")));
    book_check_integrity(&book).expect("book integrity");

    // 2. Quotes: empty/one-sided unavailable quotes emit no synthetic zero QuoteTick,
    // while two-sided quotes emit exact prices and sizes.
    let mut empty_ticker = load_json("ws_ticker_subscribed_empty.json");
    empty_ticker["channel"] = json!("ticker:42001");
    empty_ticker["ticker"]["s"] = json!(symbol);
    state.enqueue_push(empty_ticker).await;

    client
        .subscribe_quotes(SubscribeQuotes::new(
            bo_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_quotes");

    wait_until_async(
        || async {
            state
                .subscribes()
                .await
                .iter()
                .any(|s| s["channel"] == "ticker/42001")
        },
        Duration::from_secs(2),
    )
    .await;

    // One-sided ticker (unavailable ask "") and explicit zero-price ticker must both be skipped.
    state.send_live_frame(&json!({
        "type": "update/ticker",
        "channel": "ticker:42001",
        "last_updated_at": 1_797_643_200_000_u64,
        "nonce": 2,
        "timestamp": 1_797_643_200_100_u64,
        "ticker": {
            "s": symbol,
            "a": {"price": "", "size": ""},
            "b": {"price": "0.490", "size": "15.000"},
            "last_updated_at": 1_797_643_200_000_u64
        }
    }));
    state.send_live_frame(&json!({
        "type": "update/ticker",
        "channel": "ticker:42001",
        "last_updated_at": 1_797_643_200_150_u64,
        "nonce": 3,
        "timestamp": 1_797_643_200_160_u64,
        "ticker": {
            "s": symbol,
            "a": {"price": "0.000", "size": "1.000"},
            "b": {"price": "0.000", "size": "1.000"},
            "last_updated_at": 1_797_643_200_150_u64
        }
    }));
    state.send_live_frame(&json!({
        "type": "update/ticker",
        "channel": "ticker:42001",
        "last_updated_at": 1_797_643_200_200_u64,
        "nonce": 4,
        "timestamp": 1_797_643_200_300_u64,
        "ticker": {
            "s": symbol,
            "a": {"price": "0.510", "size": "8.000"},
            "b": {"price": "0.490", "size": "15.000"},
            "last_updated_at": 1_797_643_200_200_u64
        }
    }));

    let quote_event = next_event_matching(
        &mut rx,
        Duration::from_secs(2),
        |event| matches!(event, DataEvent::Data(Data::Quote(q)) if q.instrument_id == bo_id),
    )
    .await
    .expect("two-sided BO quote");

    let DataEvent::Data(Data::Quote(quote)) = quote_event else {
        panic!("expected QuoteTick");
    };

    assert_eq!(quote.bid_price.as_decimal(), dec!(0.490));
    assert_eq!(quote.ask_price.as_decimal(), dec!(0.510));
    assert_eq!(quote.bid_size.as_decimal(), dec!(15.000));
    assert_eq!(quote.ask_size.as_decimal(), dec!(8.000));

    // 3. Live trades: mixed execution + market-settlement rows emit only executions.
    state
        .enqueue_push(json!({
            "type": "subscribed/trade",
            "channel": "trade:42001",
            "nonce": 1,
            "trades": [
                {
                    "trade_id": 5001,
                    "tx_hash": "0xaa",
                    "type": "market-settlement",
                    "market_id": 42001,
                    "size": "5.000",
                    "price": "1.000",
                    "usd_amount": "0.000",
                    "ask_id": 0,
                    "bid_id": 0,
                    "ask_client_id": 0,
                    "bid_client_id": 0,
                    "ask_account_id": 1,
                    "bid_account_id": 2,
                    "is_maker_ask": false,
                    "block_height": 100,
                    "timestamp": 1_797_643_205_000_i64,
                    "transaction_time": 1_797_643_205_000_000_i64
                },
                {
                    "trade_id": 5002,
                    "tx_hash": "0xbb",
                    "type": "trade",
                    "market_id": 42001,
                    "size": "3.250",
                    "price": "0.510",
                    "usd_amount": "1.6575",
                    "ask_id": 10,
                    "bid_id": 11,
                    "ask_client_id": 0,
                    "bid_client_id": 0,
                    "ask_account_id": 1,
                    "bid_account_id": 2,
                    "is_maker_ask": true,
                    "block_height": 101,
                    "timestamp": 1_797_643_206_000_i64,
                    "transaction_time": 1_797_643_206_000_000_i64
                }
            ],
            "liquidation_trades": []
        }))
        .await;

    client
        .subscribe_trades(SubscribeTrades::new(
            bo_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_trades");

    let trade_event = next_event_matching(
        &mut rx,
        Duration::from_secs(2),
        |event| matches!(event, DataEvent::Data(Data::Trade(t)) if t.instrument_id == bo_id),
    )
    .await
    .expect("BO execution trade");

    let DataEvent::Data(Data::Trade(trade)) = trade_event else {
        panic!("expected TradeTick");
    };

    assert_eq!(trade.trade_id.as_str(), "5002");
    assert_eq!(trade.price.as_decimal(), dec!(0.510));
    assert_eq!(trade.size.as_decimal(), dec!(3.250));

    // 4. Contract bars, mark/index prices, and funding rates reject binary options.
    let bo_bar_type = BarType::new(
        bo_id,
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::External,
    );

    let sub_bars_err = client
        .subscribe_bars(SubscribeBars::new(
            bo_bar_type,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap_err();
    assert!(
        sub_bars_err.to_string().contains("binary option"),
        "expected binary option error, was: {sub_bars_err}",
    );

    let req_bars_err = client
        .request_bars(RequestBars::new(
            bo_bar_type,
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
        req_bars_err.to_string().contains("binary option"),
        "expected binary option error, was: {req_bars_err}",
    );

    let mark_err = client
        .subscribe_mark_prices(SubscribeMarkPrices::new(
            bo_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap_err();
    assert!(
        mark_err.to_string().contains("perpetual"),
        "expected perpetual-only error, was: {mark_err}",
    );

    let index_err = client
        .subscribe_index_prices(SubscribeIndexPrices::new(
            bo_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap_err();
    assert!(
        index_err.to_string().contains("perpetual or spot"),
        "expected perpetual-or-spot error, was: {index_err}",
    );

    let sub_funding_err = client
        .subscribe_funding_rates(SubscribeFundingRates::new(
            bo_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap_err();
    assert!(
        sub_funding_err.to_string().contains("perpetual"),
        "expected perpetual-only error, was: {sub_funding_err}",
    );

    let req_funding_err = client
        .request_funding_rates(RequestFundingRates::new(
            bo_id,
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
        req_funding_err.to_string().contains("perpetual"),
        "expected perpetual-only error, was: {req_funding_err}",
    );

    let non_bo_close_err = client
        .subscribe_instrument_close(SubscribeInstrumentClose::new(
            eth_perp_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap_err();
    assert!(
        non_bo_close_err.to_string().contains("binary option"),
        "expected binary option error, was: {non_bo_close_err}",
    );

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_binary_option_lifecycle_freeze_reconnect_rollover_and_settlement() {
    let (addr, state) = start_server().await;
    let now_ms = Timestamp::now().as_millisecond();
    let market1_id = 43_001;
    let symbol1 = "ETH-UPDOWN-15M-W1";
    let market2_id = 43_002;
    let symbol2 = "ETH-UPDOWN-15M-W2";

    let w1_active = active_bo_event_window(&BoEventWindow {
        event_id: 31_001,
        market_id: market1_id,
        symbol: symbol1,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 600_000,
        is_frozen: false,
        status: "active",
        settlement_price: None,
        outcome: 0,
    });

    let w1_frozen = active_bo_event_window(&BoEventWindow {
        event_id: 31_001,
        market_id: market1_id,
        symbol: symbol1,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 600_000,
        is_frozen: true,
        status: "active",
        settlement_price: None,
        outcome: 0,
    });

    let w2_rolled = active_bo_event_window(&BoEventWindow {
        event_id: 31_002,
        market_id: market2_id,
        symbol: symbol2,
        start_ms: now_ms - 10_000,
        end_ms: now_ms + 900_000,
        is_frozen: false,
        status: "active",
        settlement_price: None,
        outcome: 0,
    });

    let w1_unfrozen = w1_active.clone();

    let w1_settled = active_bo_event_window(&BoEventWindow {
        event_id: 31_001,
        market_id: market1_id,
        symbol: symbol1,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 600_000,
        is_frozen: false,
        status: "settled",
        settlement_price: Some(393),
        outcome: 0,
    });

    {
        let mut queue = state.events_responses.lock().await;
        // 1. Bootstrap -> W1 active.
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [w1_active]}));
        // 2. Reconnect primary refresh -> rolled W2 active (W1 dropped from active listing).
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [w2_rolled.clone()]}));
        // 3. Reconnect recovery batch for subscribed W1 -> W1 frozen!
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [w1_frozen]}));
        // 4. Explicit request_instruments -> W2 active, then recovery batch for W1 -> unfrozen!
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [w2_rolled]}));
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [w1_unfrozen]}));
        // 5. Settlement confirmation single-market refresh triggered by WS `settled` -> settlement_price=393!
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [w1_settled]}));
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
    drain_pending(&mut rx);

    let w1_id = InstrumentId::from("ETH-UPDOWN-15M-W1-43001-BO.LIGHTER");
    let w2_id = InstrumentId::from("ETH-UPDOWN-15M-W2-43002-BO.LIGHTER");

    // Subscribe to both status and close -> shares one bo_market_stats/43001 WS subscription.
    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            w1_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_status");
    client
        .subscribe_instrument_close(SubscribeInstrumentClose::new(
            w1_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_close");

    let initial_status = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::InstrumentStatus(s)) if s.instrument_id == w1_id)
    })
    .await
    .expect("initial Trading status");

    let DataEvent::Data(Data::InstrumentStatus(s0)) = initial_status else {
        panic!("expected InstrumentStatus");
    };

    assert_eq!(s0.action, MarketStatusAction::Trading);
    assert_eq!(s0.is_trading, Some(true));

    wait_until_async(
        || async {
            state
                .subscribes()
                .await
                .iter()
                .filter(|s| s["channel"] == "bo_market_stats/43001")
                .count()
                == 1
        },
        Duration::from_secs(2),
    )
    .await;

    // Force WebSocket disconnect -> reconnect replays bo_market_stats/43001, discovers rolled W2,
    // and recovers W1's missed freeze via batched recovery query.
    state.force_close_sockets();

    let mut saw_w2_rollover = false;

    let frozen_status = next_event_matching(&mut rx, Duration::from_secs(5), |event| {
        if let DataEvent::Data(Data::Instrument(inst)) = event
            && inst.id() == w2_id
        {
            saw_w2_rollover = true;
        }

        matches!(
            event,
            DataEvent::Data(Data::InstrumentStatus(s))
                if s.instrument_id == w1_id && s.action == MarketStatusAction::Pause
        )
    })
    .await
    .expect("missed freeze recovered on reconnect");

    let DataEvent::Data(Data::InstrumentStatus(s_frozen)) = frozen_status else {
        panic!("expected Pause status");
    };

    assert_eq!(s_frozen.reason, Some(Ustr::from("frozen")));
    assert_eq!(s_frozen.is_trading, Some(false));

    if !saw_w2_rollover {
        next_event_matching(
            &mut rx,
            Duration::from_secs(2),
            |event| matches!(event, DataEvent::Data(Data::Instrument(inst)) if inst.id() == w2_id),
        )
        .await
        .expect("rolled W2 discovered on reconnect");
    }

    // Wait for reconnect subscription replay.
    wait_until_async(
        || async {
            state
                .subscribes()
                .await
                .iter()
                .filter(|s| s["channel"] == "bo_market_stats/43001")
                .count()
                >= 2
        },
        Duration::from_secs(3),
    )
    .await;

    // Unfreeze via refresh -> resumes Trading.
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
        .expect("request_instruments unfreeze");

    let unfrozen_status = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(
            event,
            DataEvent::Data(Data::InstrumentStatus(s))
                if s.instrument_id == w1_id && s.action == MarketStatusAction::Trading
        )
    })
    .await
    .expect("unfrozen Trading status");

    let DataEvent::Data(Data::InstrumentStatus(s_unfrozen)) = unfrozen_status else {
        panic!("expected resumed Trading status");
    };

    assert_eq!(s_unfrozen.is_trading, Some(true));

    // Provisional outcome alone while waiting-for-settlement and in-settlement must NOT emit InstrumentClose.
    state.send_live_frame(&bo_market_stats_frame(
        "update/bo_market_stats",
        market1_id,
        symbol1,
        "waiting-for-settlement",
        1,
        (now_ms + 1_000) as u64,
    ));

    let waiting = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(
            event,
            DataEvent::Data(Data::InstrumentStatus(s))
                if s.instrument_id == w1_id && s.action == MarketStatusAction::Close
        )
    })
    .await
    .expect("waiting-for-settlement status");

    let DataEvent::Data(Data::InstrumentStatus(s_waiting)) = waiting else {
        panic!("expected Close status");
    };

    assert_eq!(s_waiting.reason, Some(Ustr::from("waiting-for-settlement")));

    state.send_live_frame(&bo_market_stats_frame(
        "update/bo_market_stats",
        market1_id,
        symbol1,
        "in-settlement",
        1,
        (now_ms + 2_000) as u64,
    ));

    let in_settlement = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(
            event,
            DataEvent::Data(Data::InstrumentStatus(s))
                if s.instrument_id == w1_id && s.action == MarketStatusAction::PostClose
        )
    })
    .await
    .expect("in-settlement status");

    let DataEvent::Data(Data::InstrumentStatus(s_in_settlement)) = in_settlement else {
        panic!("expected PostClose status");
    };

    assert_eq!(s_in_settlement.reason, Some(Ustr::from("in-settlement")));

    // Verify no premature InstrumentClose arrived during pending settlement.
    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(event, DataEvent::Data(Data::InstrumentClose(_))),
            "unexpected premature InstrumentClose: {event:?}",
        );
    }

    // WS `settled` triggers single-market REST confirmation and emits final status + continuous InstrumentClose(0.393).
    state.send_live_frame(&bo_market_stats_frame(
        "update/bo_market_stats",
        market1_id,
        symbol1,
        "settled",
        0,
        (now_ms + 3_000) as u64,
    ));

    let mut saw_settled_status = false;

    let close_event = next_event_matching(&mut rx, Duration::from_secs(3), |event| {
        if let DataEvent::Data(Data::InstrumentStatus(s)) = event
            && s.instrument_id == w1_id
            && s.action == MarketStatusAction::NotAvailableForTrading
            && s.reason == Some(Ustr::from("settled"))
        {
            saw_settled_status = true;
        }

        matches!(event, DataEvent::Data(Data::InstrumentClose(c)) if c.instrument_id == w1_id)
    })
    .await
    .expect("confirmed InstrumentClose after REST refresh");

    assert!(saw_settled_status);

    let DataEvent::Data(Data::InstrumentClose(close)) = close_event else {
        panic!("expected InstrumentClose");
    };

    assert_eq!(close.close_price.as_decimal(), dec!(0.393));
    assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);

    // Unsubscribing status alone keeps bo_market_stats/43001 active until close also unsubscribes.
    client
        .unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
            w1_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_instrument_status");
    state.assert_no_unsubscribes().await;

    client
        .unsubscribe_instrument_close(&UnsubscribeInstrumentClose::new(
            w1_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("unsubscribe_instrument_close");
    wait_until_async(
        || async {
            state
                .unsubscribes()
                .await
                .iter()
                .any(|u| u["channel"] == "bo_market_stats/43001")
        },
        Duration::from_secs(2),
    )
    .await;

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_binary_option_closed_book_queryable_and_mixed_history_replay() {
    let (addr, state) = start_server().await;
    let fixture = load_json("http_binary_option_events.json");
    let settled_event = fixture["events"][0].clone();

    {
        let mut queue = state.events_responses.lock().await;
        // Bootstrap returns empty active set; single-market recovery fetches settled market 4331.
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": []}));
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [settled_event]}));
    }

    // Closed book: recentTrades is empty and orderBookOrders returns an empty book.
    *state.recent_trades_response.lock().await = Some(json!({"code": 200, "trades": []}));
    *state.order_book_orders_response.lock().await = Some(json!({
        "code": 200,
        "total_asks": 0,
        "asks": [],
        "total_bids": 0,
        "bids": []
    }));

    // Paginated `/api/v1/trades` mixing execution rows and `market-settlement` rows.
    {
        let mut trades_q = state.trades_responses.lock().await;
        trades_q.push_back(json!({
            "code": 200,
            "next_cursor": "cursor-page-2",
            "trades": [
                {
                    "trade_id": 9003,
                    "tx_hash": "0x03",
                    "type": "market-settlement",
                    "market_id": 4331,
                    "size": "4.000",
                    "price": "0.393",
                    "usd_amount": "0.000",
                    "ask_id": 0,
                    "bid_id": 0,
                    "ask_client_id": 0,
                    "bid_client_id": 0,
                    "ask_account_id": 1,
                    "bid_account_id": 2,
                    "is_maker_ask": false,
                    "block_height": 202,
                    "timestamp": 1_797_503_500_000_i64,
                    "transaction_time": 1_797_503_500_000_000_i64
                },
                {
                    "trade_id": 9002,
                    "tx_hash": "0x02",
                    "type": "trade",
                    "market_id": 4331,
                    "size": "1.924",
                    "price": "0.520",
                    "usd_amount": "1.00048",
                    "ask_id": 20,
                    "bid_id": 21,
                    "ask_client_id": 0,
                    "bid_client_id": 0,
                    "ask_account_id": 1,
                    "bid_account_id": 2,
                    "is_maker_ask": true,
                    "block_height": 201,
                    "timestamp": 1_797_502_000_000_i64,
                    "transaction_time": 1_797_502_000_000_000_i64
                }
            ]
        }));
        trades_q.push_back(json!({
            "code": 200,
            "trades": [
                {
                    "trade_id": 9001,
                    "tx_hash": "0x01",
                    "type": "trade",
                    "market_id": 4331,
                    "size": "2.000",
                    "price": "0.480",
                    "usd_amount": "0.960",
                    "ask_id": 18,
                    "bid_id": 19,
                    "ask_client_id": 0,
                    "bid_client_id": 0,
                    "ask_account_id": 1,
                    "bid_account_id": 2,
                    "is_maker_ask": false,
                    "block_height": 200,
                    "timestamp": 1_797_501_000_000_i64,
                    "transaction_time": 1_797_501_000_000_000_i64
                }
            ]
        }));
    }

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx) = build_client(config);
    client.connect().await.expect("connect");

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
        .expect("recover settled BO");
    next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Instrument(_)))
    })
    .await
    .expect("settled BO recovered");

    // 1. Historical trades use `/api/v1/trades`, paginate, exclude `market-settlement`, and sort ascending.
    client
        .request_trades(RequestTrades::new(
            settled_id,
            None,
            None,
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_trades on settled BO");

    let trades_resp = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Trades(_)))
    })
    .await
    .expect("trades response");

    let DataEvent::Response(DataResponse::Trades(resp)) = trades_resp else {
        panic!("expected TradesResponse");
    };

    assert_eq!(resp.data.len(), 2);
    assert_eq!(resp.data[0].trade_id.as_str(), "9001");
    assert_eq!(resp.data[0].price.as_decimal(), dec!(0.480));
    assert_eq!(resp.data[1].trade_id.as_str(), "9002");
    assert_eq!(resp.data[1].price.as_decimal(), dec!(0.520));
    assert_eq!(state.recent_trades_calls.load(Ordering::SeqCst), 0);

    let queries = state.trades_queries.lock().await;
    assert_eq!(queries.len(), 2);
    assert_eq!(
        queries[0].get("market_id").map(String::as_str),
        Some("4331")
    );
    assert_eq!(queries[0].get("type").map(String::as_str), Some("trade"));
    assert_eq!(
        queries[1].get("cursor").map(String::as_str),
        Some("cursor-page-2"),
    );

    // 2. Closed book snapshot remains queryable even when empty.
    client
        .request_book_snapshot(RequestBookSnapshot::new(
            settled_id,
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_book_snapshot on closed BO");

    let book_resp = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Book(_)))
    })
    .await
    .expect("book snapshot response");

    let DataEvent::Response(DataResponse::Book(book)) = book_resp else {
        panic!("expected BookResponse");
    };

    assert_eq!(book.instrument_id, settled_id);
    assert_eq!(book.data.best_bid_price(), None);
    assert_eq!(book.data.best_ask_price(), None);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_binary_option_close_held_when_execution_client_registered_on_same_channel() {
    let (addr, state) = start_server().await;
    let fixture = load_json("http_binary_option_events.json");
    let mut settled_event = fixture["events"][0].clone();
    settled_event["order_books"][0]["status"] = json!("settled");
    settled_event["order_books"][0]["settlement_price"] = json!(1000);
    state
        .events_responses
        .lock()
        .await
        .push_back(json!({"code": 200, "next_cursor": 0, "events": [settled_event]}));

    let (exec_tx, _exec_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_exec_event_sender(exec_tx);

    let mut data_cfg = build_config(addr);
    data_cfg.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut data_client, mut data_rx) = build_client(data_cfg);

    let exec_cfg = LighterExecutionClientConfig::builder()
        .account_id(AccountId::from("LIGHTER-001"))
        .base_url_http(format!("http://{addr}"))
        .base_url_ws(format!("ws://{addr}/stream"))
        .binary_options(LighterBinaryOptionsConfig::default())
        .build();

    let core = ExecutionClientCore::new(
        TraderId::from("TRADER-001"),
        ClientId::from("LIGHTER-EXEC"),
        *LIGHTER_VENUE,
        OmsType::Netting,
        AccountId::from("LIGHTER-001"),
        AccountType::Margin,
        None,
        std::rc::Rc::new(std::cell::RefCell::new(Cache::default())),
    );

    let mut exec_client = LighterExecutionClient::new(core, exec_cfg).expect("exec client");
    exec_client.start().expect("start registers close barrier");

    data_client.connect().await.expect("connect");
    drain_pending(&mut data_rx);

    let settled_id = InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER");
    data_client
        .subscribe_instrument_close(SubscribeInstrumentClose::new(
            settled_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_close");

    // Because execution client registered its close barrier on the shared DataEvent channel,
    // confirmed settlement must NOT be published until execution reconciliation authorizes it.
    // Subscribe to status immediately after so receiving InstrumentStatus proves the channel was
    // drained with zero preceding InstrumentClose events (no fixed sleep required).
    data_client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            settled_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_status");

    let mut saw_close = false;

    let status_event = next_event_matching(&mut data_rx, Duration::from_secs(2), |event| {
        if matches!(event, DataEvent::Data(Data::InstrumentClose(_))) {
            saw_close = true;
        }

        matches!(event, DataEvent::Data(Data::InstrumentStatus(s)) if s.instrument_id == settled_id)
    })
    .await
    .expect("settled status arrived");

    let DataEvent::Data(Data::InstrumentStatus(status)) = status_event else {
        panic!("expected InstrumentStatus");
    };

    assert_eq!(status.action, MarketStatusAction::NotAvailableForTrading);
    assert!(
        !saw_close,
        "InstrumentClose must wait for execution barrier"
    );

    exec_client.stop().expect("stop exec client");
    data_client
        .disconnect()
        .await
        .expect("disconnect data client");
}

#[rstest]
#[tokio::test]
async fn test_binary_option_uncached_status_subscription_fetches_and_wires_stats_stream() {
    let (addr, state) = start_server().await;
    let now_ms = Timestamp::now().as_millisecond();
    let market_id = 44_001;
    let symbol = "ETH-UPDOWN-15M-UNCACHED";

    let uncached_event = active_bo_event_window(&BoEventWindow {
        event_id: 32_001,
        market_id,
        symbol,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 600_000,
        is_frozen: false,
        status: "active",
        settlement_price: None,
        outcome: 0,
    });

    {
        let mut queue = state.events_responses.lock().await;
        // Bootstrap returns empty active set; uncached subscribe fetches market 44001 on demand.
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": []}));
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [uncached_event]}));
    }

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx) = build_client(config);
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    let bo_id = InstrumentId::from("ETH-UPDOWN-15M-UNCACHED-44001-BO.LIGHTER");
    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            bo_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_status uncached");

    let initial = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::InstrumentStatus(s)) if s.instrument_id == bo_id)
    })
    .await
    .expect("initial status after uncached fetch");

    let DataEvent::Data(Data::InstrumentStatus(s0)) = initial else {
        panic!("expected InstrumentStatus");
    };

    assert_eq!(s0.action, MarketStatusAction::Trading);

    // Must subscribe to bo_market_stats/44001 after the on-demand REST fetch succeeds.
    wait_until_async(
        || async {
            state
                .subscribes()
                .await
                .iter()
                .any(|s| s["channel"] == "bo_market_stats/44001")
        },
        Duration::from_secs(2),
    )
    .await;

    // Subsequent live WS bo_market_stats update flows through to the subscriber.
    state.send_live_frame(&bo_market_stats_frame(
        "update/bo_market_stats",
        market_id,
        symbol,
        "in-settlement",
        0,
        (now_ms + 1_000) as u64,
    ));

    let next = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(
            event,
            DataEvent::Data(Data::InstrumentStatus(s))
                if s.instrument_id == bo_id && s.action == MarketStatusAction::PostClose
        )
    })
    .await
    .expect("live bo_market_stats update after uncached subscribe");

    let DataEvent::Data(Data::InstrumentStatus(s1)) = next else {
        panic!("expected PostClose status");
    };

    assert_eq!(s1.reason, Some(Ustr::from("in-settlement")));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_binary_option_settlement_retries_after_stale_rest_without_second_ws_frame() {
    let (addr, state) = start_server().await;
    let now_ms = Timestamp::now().as_millisecond();
    let market_id = 45_001_i64;
    let symbol = "BTC-RETRY-SETTLE";
    let bo_id = InstrumentId::from("BTC-RETRY-SETTLE-45001-BO.LIGHTER");

    let active_event = active_bo_event_window(&BoEventWindow {
        event_id: 9501,
        market_id,
        symbol,
        status: "active",
        is_frozen: false,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 300_000,
        settlement_price: None,
        outcome: 0,
    });

    let stale_in_settlement = active_bo_event_window(&BoEventWindow {
        event_id: 9501,
        market_id,
        symbol,
        status: "in-settlement",
        is_frozen: false,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 300_000,
        settlement_price: None,
        outcome: 0,
    });

    let confirmed_settled = active_bo_event_window(&BoEventWindow {
        event_id: 9501,
        market_id,
        symbol,
        status: "settled",
        is_frozen: false,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 300_000,
        settlement_price: Some(1_000),
        outcome: 1,
    });

    {
        let mut queue = state.events_responses.lock().await;
        // 1. Bootstrap -> active.
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [active_event]}));
        // 2. First settlement refresh attempt -> still in-settlement (stale REST replica).
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [stale_in_settlement]}));
        // 3. Retry attempt -> authoritative settled price 1.000.
        queue.push_back(json!({"code": 200, "next_cursor": 0, "events": [confirmed_settled]}));
    }

    let mut config = build_config(addr);
    config.update_instruments_interval_mins = 0;
    config.binary_options = Some(LighterBinaryOptionsConfig::default());

    let (mut client, mut rx) = build_client(config);
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    client
        .subscribe_instrument_close(SubscribeInstrumentClose::new(
            bo_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_close");

    wait_until_async(
        || async {
            state
                .subscribes()
                .await
                .iter()
                .any(|s| s["channel"] == "bo_market_stats/45001")
        },
        Duration::from_secs(2),
    )
    .await;

    // Emit ONE single WS `settled` update with periodic refresh disabled; bounded retry
    // must recover the confirmed close after the stale first REST response.
    state.send_live_frame(&bo_market_stats_frame(
        "update/bo_market_stats",
        market_id,
        symbol,
        "settled",
        1,
        (now_ms + 1_000) as u64,
    ));

    let close_event = next_event_matching(&mut rx, Duration::from_secs(3), |event| {
        matches!(event, DataEvent::Data(Data::InstrumentClose(c)) if c.instrument_id == bo_id)
    })
    .await
    .expect("InstrumentClose confirmed via bounded settlement retry");

    let DataEvent::Data(Data::InstrumentClose(close)) = close_event else {
        panic!("expected InstrumentClose");
    };

    assert_eq!(close.close_price.as_decimal(), dec!(1.000));
    assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_binary_option_rejected_replay_recovers_on_same_connection() {
    let (addr, state) = start_server().await;
    let now_ms = Timestamp::now().as_millisecond();
    let market_id = 45_002_i64;
    let symbol = "BTC-REPLAY-RECOVER";
    let bo_id = InstrumentId::from("BTC-REPLAY-RECOVER-45002-BO.LIGHTER");

    let active_event = active_bo_event_window(&BoEventWindow {
        event_id: 9502,
        market_id,
        symbol,
        status: "active",
        is_frozen: false,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 300_000,
        settlement_price: None,
        outcome: 0,
    });

    *state.events_default_response.lock().await =
        Some(json!({"code": 200, "next_cursor": 0, "events": [active_event]}));

    let mut config = build_config(addr);
    config.update_instruments_interval_mins = 0;
    config.binary_options = Some(LighterBinaryOptionsConfig::default());

    let (mut client, mut rx, mut system_rx) = build_client_with_system_events(config);
    client.connect().await.expect("connect");
    drain_pending(&mut rx);
    let _ = next_socket_state(&mut system_rx).await;

    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            bo_id,
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_status");

    wait_until_async(
        || async {
            state
                .subscribes()
                .await
                .iter()
                .filter(|s| s["channel"] == "bo_market_stats/45002")
                .count()
                >= 1
        },
        Duration::from_secs(2),
    )
    .await;

    drain_pending(&mut rx);

    // Hold the 30012 replay rejection until after reconnect refresh runs, then release it
    // without calling request_instruments or triggering another reconnect.
    let events_before_reconnect = state.events_calls.load(Ordering::SeqCst);
    let (release_error_tx, release_error_rx) = tokio::sync::oneshot::channel();
    *state.subscribe_error_gate.lock().await = Some(release_error_rx);
    state.enqueue_subscribe_error(30_012).await;
    state.force_close_sockets();

    // Wait for reconnect replay (2nd subscribe) AND reconnect REST refresh to run while
    // the replay subscribe is still pending on the client.
    wait_until_async(
        || async {
            *state.connection_count.lock().await == 1
                && state.events_calls.load(Ordering::SeqCst) > events_before_reconnect
                && state
                    .subscribes()
                    .await
                    .iter()
                    .filter(|s| s["channel"] == "bo_market_stats/45002")
                    .count()
                    >= 2
        },
        Duration::from_secs(5),
    )
    .await;

    // Drain reconnect socket-state transitions so we can verify no second reconnect happens.
    while system_rx.try_recv().is_ok() {}

    // Release the delayed 30012 rejection now that reconnect refresh has already run.
    // Recovery must occur automatically on the same connection without any explicit refresh.
    release_error_tx.send(()).expect("release subscribe error");

    wait_until_async(
        || async {
            state
                .subscribes()
                .await
                .iter()
                .filter(|s| s["channel"] == "bo_market_stats/45002")
                .count()
                >= 3
        },
        Duration::from_secs(3),
    )
    .await;

    assert_eq!(*state.connection_count.lock().await, 1);
    assert!(
        system_rx.try_recv().is_err(),
        "recovery must occur on the same connection without another reconnect",
    );

    // Live bo_market_stats update must now reach the subscriber on the same connection.
    state.send_live_frame(&bo_market_stats_frame(
        "update/bo_market_stats",
        market_id,
        symbol,
        "in-settlement",
        0,
        (now_ms + 2_000) as u64,
    ));

    let recovered = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(
            event,
            DataEvent::Data(Data::InstrumentStatus(s))
                if s.instrument_id == bo_id && s.action == MarketStatusAction::PostClose
        )
    })
    .await
    .expect("live status after same-connection replay recovery");

    let DataEvent::Data(Data::InstrumentStatus(status)) = recovered else {
        panic!("expected PostClose status");
    };

    assert_eq!(status.reason, Some(Ustr::from("in-settlement")));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_binary_option_settlement_retry_does_not_block_unrelated_market_recovery() {
    let (addr, state) = start_server().await;
    let now_ms = Timestamp::now().as_millisecond();
    let market_a = 45_003_i64;
    let market_b = 45_004_i64;
    let symbol_a = "BTC-RETRY-NONBLOCK-A";
    let symbol_b = "BTC-RETRY-NONBLOCK-B";
    let bo_a = InstrumentId::from("BTC-RETRY-NONBLOCK-A-45003-BO.LIGHTER");
    let bo_b = InstrumentId::from("BTC-RETRY-NONBLOCK-B-45004-BO.LIGHTER");

    let active_a = active_bo_event_window(&BoEventWindow {
        event_id: 9503,
        market_id: market_a,
        symbol: symbol_a,
        status: "active",
        is_frozen: false,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 300_000,
        settlement_price: None,
        outcome: 0,
    });

    let active_b = active_bo_event_window(&BoEventWindow {
        event_id: 9504,
        market_id: market_b,
        symbol: symbol_b,
        status: "active",
        is_frozen: false,
        start_ms: now_ms - 60_000,
        end_ms: now_ms + 300_000,
        settlement_price: None,
        outcome: 0,
    });

    let settled_a = active_bo_event_window(&BoEventWindow {
        event_id: 9503,
        market_id: market_a,
        symbol: symbol_a,
        status: "settled",
        is_frozen: false,
        start_ms: now_ms - 60_000,
        end_ms: now_ms - 1_000,
        settlement_price: Some(1_000),
        outcome: 1,
    });

    let settled_b = active_bo_event_window(&BoEventWindow {
        event_id: 9504,
        market_id: market_b,
        symbol: symbol_b,
        status: "settled",
        is_frozen: false,
        start_ms: now_ms - 60_000,
        end_ms: now_ms - 1_000,
        settlement_price: Some(0),
        outcome: 2,
    });

    *state.events_default_response.lock().await = Some(json!({
        "code": 200,
        "next_cursor": 0,
        "events": [active_a.clone(), active_b.clone()],
    }));

    let mut config = build_config(addr);
    config.update_instruments_interval_mins = 0;
    config.binary_options = Some(LighterBinaryOptionsConfig::default());

    let (mut client, mut rx) = build_client(config);
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    for instrument_id in [bo_a, bo_b] {
        client
            .subscribe_instrument_close(SubscribeInstrumentClose::new(
                instrument_id,
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .expect("subscribe_instrument_close");
    }

    wait_until_async(
        || async {
            let subs = state.subscribes().await;
            subs.iter().any(|s| s["channel"] == "bo_market_stats/45003")
                && subs.iter().any(|s| s["channel"] == "bo_market_stats/45004")
        },
        Duration::from_secs(2),
    )
    .await;

    drain_pending(&mut rx);

    // 1st REST call (Market A attempt 0): stale active -> schedules Market A delayed retry.
    // 2nd REST call (Market B attempt 0): settled immediately while Market A is in backoff.
    // 3rd REST call (Market A retry 1): settled.
    {
        let mut responses = state.events_responses.lock().await;
        responses.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_a.clone(), active_b.clone()],
        }));
        responses.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [active_a.clone(), settled_b.clone()],
        }));
        responses.push_back(json!({
            "code": 200,
            "next_cursor": 0,
            "events": [settled_a.clone(), settled_b.clone()],
        }));
    }

    let events_before = state.events_calls.load(Ordering::SeqCst);

    // Trigger Market A settlement first; its initial REST read returns stale active.
    state.send_live_frame(&bo_market_stats_frame(
        "update/bo_market_stats",
        market_a,
        symbol_a,
        "settled",
        1,
        (now_ms + 1_000) as u64,
    ));

    wait_until_async(
        || async { state.events_calls.load(Ordering::SeqCst) > events_before },
        Duration::from_secs(2),
    )
    .await;

    // While Market A is waiting in retry backoff, trigger Market B settlement.
    state.send_live_frame(&bo_market_stats_frame(
        "update/bo_market_stats",
        market_b,
        symbol_b,
        "settled",
        2,
        (now_ms + 1_500) as u64,
    ));

    // Market B must emit InstrumentClose FIRST (before Market A's retry fires).
    let first_close = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::InstrumentClose(_)))
    })
    .await
    .expect("first instrument close");

    let DataEvent::Data(Data::InstrumentClose(close_b)) = first_close else {
        panic!("expected InstrumentClose");
    };

    assert_eq!(close_b.instrument_id, bo_b);
    assert_eq!(close_b.close_price, Price::from("0.000"));

    // Market A must then settle on its scheduled retry.
    let second_close = next_event_matching(&mut rx, Duration::from_secs(3), |event| {
        matches!(event, DataEvent::Data(Data::InstrumentClose(_)))
    })
    .await
    .expect("second instrument close");

    let DataEvent::Data(Data::InstrumentClose(close_a)) = second_close else {
        panic!("expected InstrumentClose");
    };

    assert_eq!(close_a.instrument_id, bo_a);
    assert_eq!(close_a.close_price, Price::from("1.000"));

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_instrument_status_fetches_when_uncached() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));

    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            eth_perp_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("subscribe_instrument_status");

    let event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::InstrumentStatus(_)))
    })
    .await
    .expect("expected InstrumentStatus event");

    let DataEvent::Data(Data::InstrumentStatus(status)) = event else {
        panic!("expected InstrumentStatus");
    };

    assert_eq!(status.instrument_id, eth_perp_id());
    assert_eq!(status.action, MarketStatusAction::Trading);
    assert_eq!(status.is_trading, Some(true));
    assert_eq!(state.order_book_details_calls.load(Ordering::SeqCst), 1);

    // Second subscribe replays from the populated status cache without refetching /orderBookDetails
    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            eth_perp_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .expect("cached subscribe_instrument_status");

    let replay = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Data(Data::InstrumentStatus(_)))
    })
    .await
    .expect("expected cached InstrumentStatus replay");

    assert!(matches!(
        replay,
        DataEvent::Data(Data::InstrumentStatus(s))
            if s.instrument_id == eth_perp_id() && s.action == MarketStatusAction::Trading
    ));

    // A follow-up trade request without connect() proves the instrument cache was populated too
    client
        .request_trades(RequestTrades::new(
            eth_perp_id(),
            None,
            None,
            NonZeroUsize::new(10),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_trades using cached instrument");

    let trades_event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Trades(_)))
    })
    .await
    .expect("expected TradesResponse from cached instrument");

    assert!(matches!(
        trades_event,
        DataEvent::Response(DataResponse::Trades(resp)) if resp.instrument_ids == vec![eth_perp_id()]
    ));
    assert_eq!(state.order_book_details_calls.load(Ordering::SeqCst), 1);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_clamps_limit_handles_null_and_sorts_range() {
    let (addr, state) = start_server().await;
    let (mut client, mut rx) = build_client(build_config(addr));
    client.connect().await.expect("connect");
    drain_pending(&mut rx);

    // 1. Requested limit above venue cap clamps to 100 and null trades emit empty response
    *state.recent_trades_response.lock().await = Some(load_json("http_recent_trades_null.json"));
    client
        .request_trades(RequestTrades::new(
            eth_perp_id(),
            None,
            None,
            NonZeroUsize::new(101),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_trades null");

    let null_event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Trades(_)))
    })
    .await
    .expect("null trades response");

    let DataEvent::Response(DataResponse::Trades(null_resp)) = null_event else {
        panic!("expected TradesResponse");
    };

    assert_eq!(null_resp.instrument_ids, vec![eth_perp_id()]);
    assert!(null_resp.data.is_empty());

    let queries = state.recent_trades_queries.lock().await;
    assert_eq!(queries[0].get("market_id").map(String::as_str), Some("0"));
    assert_eq!(queries[0].get("limit").map(String::as_str), Some("100"));
    drop(queries);

    // 2. Unordered recent trades are filtered to the requested range and sorted ascending
    *state.recent_trades_response.lock().await =
        Some(load_json("http_recent_trades_unordered.json"));
    let start = Timestamp::from_millisecond(1_777_945_103_092).unwrap();
    let end = Timestamp::from_millisecond(1_777_945_103_094).unwrap();
    client
        .request_trades(RequestTrades::new(
            eth_perp_id(),
            Some(start),
            Some(end),
            NonZeroUsize::new(50),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_trades unordered");

    let sorted_event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Trades(_)))
    })
    .await
    .expect("sorted trades response");

    let DataEvent::Response(mut response) = sorted_event else {
        panic!("expected TradesResponse");
    };

    response.trim_to_bounds();

    let DataResponse::Trades(sorted_resp) = response else {
        panic!("expected TradesResponse");
    };

    let start_ns = UnixNanos::from_millis(1_777_945_103_092);
    let end_ns = UnixNanos::from_millis(1_777_945_103_094);

    let expected = [
        (
            "19211490282",
            "2361.31",
            "0.0005",
            AggressorSide::Sell,
            start_ns,
        ),
        (
            "19211490283",
            "2361.32",
            "0.0006",
            AggressorSide::Buy,
            UnixNanos::from_millis(1_777_945_103_093),
        ),
        (
            "19211490284",
            "2361.33",
            "0.0007",
            AggressorSide::Sell,
            end_ns,
        ),
    ]
    .map(|(id, price, size, side, ts)| {
        TradeTick::new(
            eth_perp_id(),
            Price::from(price),
            Quantity::from(size),
            side,
            TradeId::new(id),
            ts,
            ts,
        )
    });

    assert_eq!(sorted_resp.start, Some(start_ns));
    assert_eq!(sorted_resp.end, Some(end_ns));
    assert!(sorted_resp.ts_init > end_ns);
    assert_eq!(&sorted_resp.data[..], &expected);

    let queries = state.recent_trades_queries.lock().await;
    assert_eq!(queries[1].get("market_id").map(String::as_str), Some("0"));
    assert_eq!(queries[1].get("limit").map(String::as_str), Some("50"));
    drop(queries);

    // 3. Upper-bound (end-only) requests exclude trades after end
    let partial_end = Timestamp::from_millisecond(1_777_945_103_093).unwrap();
    client
        .request_trades(RequestTrades::new(
            eth_perp_id(),
            None,
            Some(partial_end),
            NonZeroUsize::new(50),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_trades end-filtered");

    let partial_event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Trades(_)))
    })
    .await
    .expect("end-filtered trades response");

    let DataEvent::Response(DataResponse::Trades(partial_resp)) = partial_event else {
        panic!("expected TradesResponse");
    };

    assert_eq!(
        partial_resp
            .data
            .iter()
            .map(|trade| trade.trade_id.to_string())
            .collect::<Vec<_>>(),
        vec!["19211490282", "19211490283"],
    );

    let before_all = Timestamp::from_millisecond(1_777_945_103_091).unwrap();
    client
        .request_trades(RequestTrades::new(
            eth_perp_id(),
            None,
            Some(before_all),
            NonZeroUsize::new(50),
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("request_trades before-all end");

    let empty_end_event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Trades(_)))
    })
    .await
    .expect("empty end-filtered trades response");

    let DataEvent::Response(DataResponse::Trades(empty_end_resp)) = empty_end_event else {
        panic!("expected TradesResponse");
    };

    assert!(empty_end_resp.data.is_empty());

    client.disconnect().await.expect("disconnect");
}

#[rstest]
#[tokio::test]
async fn test_request_binary_option_trades_pagination_trim_and_cursor_checks() {
    let (addr, state) = start_server().await;
    *state.events_default_response.lock().await = Some(load_json("http_binary_option_events.json"));

    let mut config = build_config(addr);
    config.binary_options = Some(LighterBinaryOptionsConfig::default());
    let (mut client, mut rx) = build_client(config);
    client.connect().await.expect("connect");

    let bo_id = InstrumentId::from("EXAMPLE-A-4331-BO.LIGHTER");
    client
        .request_instrument(RequestInstrument::new(
            bo_id,
            None,
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("recover BO instrument");
    next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Instrument(_)))
    })
    .await
    .expect("BO instrument response");

    // 1. Two-page bounded historical trades preserve ts_init == ts_event and survive trim_to_bounds
    {
        let mut trades_q = state.trades_responses.lock().await;
        trades_q.push_back(json!({
            "code": 200,
            "next_cursor": "cursor-older",
            "trades": [{
                "trade_id": 302,
                "tx_hash": "0x02",
                "type": "trade",
                "market_id": 4331,
                "size": "2.000",
                "price": "0.620",
                "usd_amount": "1.240",
                "ask_id": 10,
                "bid_id": 11,
                "ask_client_id": 0,
                "bid_client_id": 0,
                "ask_account_id": 1,
                "bid_account_id": 2,
                "is_maker_ask": false,
                "block_height": 102,
                "timestamp": 4_000,
                "transaction_time": 4_000_000
            }]
        }));
        trades_q.push_back(json!({
            "code": 200,
            "next_cursor": "",
            "trades": [{
                "trade_id": 301,
                "tx_hash": "0x01",
                "type": "trade",
                "market_id": 4331,
                "size": "1.000",
                "price": "0.510",
                "usd_amount": "0.510",
                "ask_id": 10,
                "bid_id": 11,
                "ask_client_id": 0,
                "bid_client_id": 0,
                "ask_account_id": 1,
                "bid_account_id": 2,
                "is_maker_ask": true,
                "block_height": 101,
                "timestamp": 2_000,
                "transaction_time": 2_000_000
            }]
        }));
    }

    let start = Timestamp::from_millisecond(1_500).unwrap();
    let end = Timestamp::from_millisecond(4_500).unwrap();
    client
        .request_trades(RequestTrades::new(
            bo_id,
            Some(start),
            Some(end),
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("bounded BO trades");

    let bounded_event = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Trades(_)))
    })
    .await
    .expect("bounded BO trades response");

    let DataEvent::Response(mut response) = bounded_event else {
        panic!("expected DataResponse::Trades");
    };

    response.trim_to_bounds();

    let DataResponse::Trades(trimmed) = response else {
        unreachable!()
    };

    assert_eq!(trimmed.data.len(), 2);
    assert_eq!(trimmed.data[0].trade_id.as_str(), "301");
    assert_eq!(trimmed.data[1].trade_id.as_str(), "302");
    assert_eq!(trimmed.data[0].ts_event, UnixNanos::from_millis(2_000));
    assert_eq!(trimmed.data[1].ts_event, UnixNanos::from_millis(4_000));
    assert!(trimmed.data[0].ts_event < trimmed.data[1].ts_event);
    assert_eq!(trimmed.data[0].ts_init, trimmed.data[0].ts_event);
    assert_eq!(trimmed.data[1].ts_init, trimmed.data[1].ts_event);

    // 2. Empty page with a new cursor continues to the next page
    {
        let mut trades_q = state.trades_responses.lock().await;
        trades_q.push_back(json!({
            "code": 200,
            "next_cursor": "cursor-page-2",
            "trades": []
        }));
        trades_q.push_back(json!({
            "code": 200,
            "next_cursor": "",
            "trades": [{
                "trade_id": 201,
                "tx_hash": "0x02",
                "type": "trade",
                "market_id": 4331,
                "size": "2.000",
                "price": "0.610",
                "usd_amount": "1.220",
                "ask_id": 10,
                "bid_id": 11,
                "ask_client_id": 0,
                "bid_client_id": 0,
                "ask_account_id": 1,
                "bid_account_id": 2,
                "is_maker_ask": false,
                "block_height": 101,
                "timestamp": 4_000,
                "transaction_time": 4_000_000
            }]
        }));
    }

    client
        .request_trades(RequestTrades::new(
            bo_id,
            None,
            None,
            None,
            Some(client_id()),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .expect("empty-page-then-trades");

    let empty_then_trade = next_event_matching(&mut rx, Duration::from_secs(2), |event| {
        matches!(event, DataEvent::Response(DataResponse::Trades(_)))
    })
    .await
    .expect("empty page followed by trade response");

    let DataEvent::Response(DataResponse::Trades(resp)) = empty_then_trade else {
        panic!("expected TradesResponse");
    };

    assert_eq!(resp.data.len(), 1);
    assert_eq!(resp.data[0].trade_id.as_str(), "201");

    // 3. Repeated non-empty cursor (on non-empty and empty pages) emits RequestFailed
    for (cursor, trades) in [
        (
            "cursor-stuck",
            json!([{
                "trade_id": 103,
                "tx_hash": "0x01",
                "type": "trade",
                "market_id": 4331,
                "size": "1.000",
                "price": "0.530",
                "usd_amount": "0.530",
                "ask_id": 10,
                "bid_id": 11,
                "ask_client_id": 0,
                "bid_client_id": 0,
                "ask_account_id": 1,
                "bid_account_id": 2,
                "is_maker_ask": true,
                "block_height": 100,
                "timestamp": 3_500,
                "transaction_time": 3_500_000
            }]),
        ),
        ("cursor-empty-loop", json!([])),
    ] {
        {
            let mut trades_q = state.trades_responses.lock().await;
            for _ in 0..2 {
                trades_q.push_back(json!({
                    "code": 200,
                    "next_cursor": cursor,
                    "trades": trades,
                }));
            }
        }

        let request_id = UUID4::new();
        client
            .request_trades(RequestTrades::new(
                bo_id,
                None,
                None,
                None,
                Some(client_id()),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .expect("repeated cursor request");

        let failed = next_event_matching(
            &mut rx,
            Duration::from_secs(2),
            |event| matches!(event, DataEvent::RequestFailed(f) if f.request_id == request_id),
        )
        .await
        .expect("expected RequestFailed on repeated cursor");

        let DataEvent::RequestFailed(failure) = failed else {
            panic!("expected RequestFailed");
        };

        assert!(
            failure
                .reason
                .contains(&format!("repeated cursor `{cursor}`")),
            "expected repeated cursor reason, was: {}",
            failure.reason,
        );
        assert!(failure.reason.contains("no trades delivered"));
        assert!(failure.response.is_none());
    }

    client.disconnect().await.expect("disconnect");
}
