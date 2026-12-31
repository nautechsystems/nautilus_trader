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

//! Integration tests for `DeriveDataClient` against local REST and WS mocks.

use std::{
    collections::{HashMap, HashSet},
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
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use futures_util::{SinkExt, StreamExt};
use jiff::Timestamp;
use nautilus_common::{
    clients::DataClient,
    live::runner::{replace_data_event_sender, replace_system_event_sender},
    messages::{
        DataEvent, SystemEvent,
        data::{
            DataResponse, RequestBars, RequestFundingRates, RequestInstrument, RequestInstruments,
            RequestOptionChainReferencePrice, RequestQuotes, RequestTrades, SubscribeBookDeltas,
            SubscribeBookDepth, SubscribeIndexPrices, SubscribeMarkPrices, SubscribeQuotes,
            SubscribeTrades, UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeQuotes,
            UnsubscribeTrades,
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::{
    SocketReconnectRegistry, SocketReconnectRequestOutcome, book::conformance::BookStreamChecker,
};
use nautilus_model::{
    data::{BarType, Data},
    enums::{AggressorSide, BookType},
    identifiers::{ClientId, InstrumentId, OptionSeriesId, TradeId},
    instruments::{Instrument, InstrumentAny},
    types::{Price, Quantity},
};
use nautilus_network::{http::HttpClient, websocket::TransportBackend};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use ustr::Ustr;

use crate::{
    common::{
        consts::{DERIVE_CLIENT_ID, DERIVE_TRADES_PAGE_SIZE, DERIVE_VENUE},
        enums::DeriveEnvironment,
        parse::parse_derive_instrument_any,
    },
    config::DeriveDataClientConfig,
    data::{ChannelOwner, DeriveDataClient},
    http::DeriveHttpError,
    websocket::{
        WsSubscriptionPayload, parse_orderbook_deltas, parse_orderbook_depth, parse_orderbook_msg,
    },
};

#[derive(Clone, Default)]
struct RestRequest {
    body: Value,
}

#[derive(Clone, Default)]
struct RestState {
    requests: Arc<tokio::sync::Mutex<Vec<RestRequest>>>,
    trade_history_pages: Arc<tokio::sync::Mutex<Vec<Value>>>,
    trade_history_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    funding_rate_history_response: Arc<tokio::sync::Mutex<Value>>,
    funding_rate_history_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    candles_response: Arc<tokio::sync::Mutex<Value>>,
    candles_pages: Arc<tokio::sync::Mutex<HashMap<i64, Value>>>,
    candles_generated_per_call: Arc<tokio::sync::Mutex<Option<usize>>>,
    candles_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    ticker_response: Arc<tokio::sync::Mutex<Value>>,
    ticker_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    instruments_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    fail_instrument_product: Option<&'static str>,
    instruments_gate: Arc<tokio::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
    instrument_response: Arc<tokio::sync::Mutex<Value>>,
    instrument_calls: Arc<tokio::sync::Mutex<Vec<Value>>>,
    venue_bounds: bool,
}

impl RestState {
    async fn requests(&self) -> Vec<RestRequest> {
        self.requests.lock().await.clone()
    }

    async fn trade_history_calls(&self) -> Vec<Value> {
        self.trade_history_calls.lock().await.clone()
    }

    async fn funding_rate_history_calls(&self) -> Vec<Value> {
        self.funding_rate_history_calls.lock().await.clone()
    }

    async fn candles_calls(&self) -> Vec<Value> {
        self.candles_calls.lock().await.clone()
    }

    async fn ticker_calls(&self) -> Vec<Value> {
        self.ticker_calls.lock().await.clone()
    }

    async fn instrument_calls(&self) -> Vec<Value> {
        self.instrument_calls.lock().await.clone()
    }
}

type WsSender = Arc<tokio::sync::Mutex<futures_util::stream::SplitSink<WebSocket, Message>>>;

#[derive(Clone)]
struct WsState {
    connection_count: Arc<AtomicUsize>,
    book_snapshots_missing: Arc<AtomicUsize>,
    book_timestamp_step: Arc<AtomicUsize>,
    subscribe_frames: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unsubscribe_frames: Arc<tokio::sync::Mutex<Vec<Value>>>,
    subscribe_failures: Arc<AtomicUsize>,
    subscribe_result: Arc<tokio::sync::Mutex<Option<Value>>>,
    unsubscribe_failures: Arc<AtomicUsize>,
    unsubscribe_reply_gate: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    deferred_subscribe_responses: Arc<AtomicUsize>,
    subscribe_response_gate: Arc<tokio::sync::Semaphore>,
    subscribe_response_count: Arc<AtomicUsize>,
    unsubscribe_before_subscribe_response: Arc<AtomicBool>,
    subscription_notifications: Arc<tokio::sync::Mutex<HashMap<String, Vec<Value>>>>,
    active_channels: Arc<tokio::sync::Mutex<HashSet<String>>>,
    sender: Arc<tokio::sync::Mutex<Option<WsSender>>>,
}

impl Default for WsState {
    fn default() -> Self {
        Self {
            connection_count: Arc::new(AtomicUsize::new(0)),
            book_snapshots_missing: Arc::new(AtomicUsize::new(0)),
            book_timestamp_step: Arc::new(AtomicUsize::new(0)),
            subscribe_frames: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            unsubscribe_frames: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            subscribe_failures: Arc::new(AtomicUsize::new(0)),
            subscribe_result: Arc::default(),
            unsubscribe_failures: Arc::new(AtomicUsize::new(0)),
            unsubscribe_reply_gate: Arc::default(),
            deferred_subscribe_responses: Arc::new(AtomicUsize::new(0)),
            subscribe_response_gate: Arc::new(tokio::sync::Semaphore::new(0)),
            subscribe_response_count: Arc::new(AtomicUsize::new(0)),
            unsubscribe_before_subscribe_response: Arc::new(AtomicBool::new(false)),
            subscription_notifications: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            active_channels: Arc::default(),
            sender: Arc::default(),
        }
    }
}

impl WsState {
    async fn subscribes(&self) -> Vec<Value> {
        self.subscribe_frames.lock().await.clone()
    }

    async fn unsubscribes(&self) -> Vec<Value> {
        self.unsubscribe_frames.lock().await.clone()
    }

    async fn publish(&self, channel: &str, notification: Value) {
        assert!(
            self.active_channels.lock().await.contains(channel),
            "venue channel `{channel}` must stay subscribed",
        );
        let sender = self.sender.lock().await.clone().unwrap();
        assert!(send_ws_message(&sender, notification).await);
    }
}

async fn handle_get_instruments(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed_body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let response = state
        .instruments_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| load_json("common/http_get_instruments_eth_all.json"));
    let gate = state.instruments_gate.lock().await.clone();
    state.requests.lock().await.push(RestRequest {
        body: parsed_body.clone(),
    });

    if let Some(gate) = gate {
        let _permit = gate.acquire().await.unwrap();
    }

    if state.fail_instrument_product.is_some()
        && parsed_body["instrument_type"].as_str() == state.fail_instrument_product
    {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            Json(json!({
                "error": {
                    "code": 9002,
                    "message": "DERIVE_MESSAGE_SENTINEL",
                    "data": {"detail": "DERIVE_DATA_SENTINEL"},
                },
            })),
        )
            .into_response();
    }

    let mut response = response;
    if let Some(rows) = response["result"].as_array() {
        response["result"] = json!({
            "instruments": rows,
            "pagination": {"count": rows.len(), "num_pages": 1},
        });
    }

    if let Some(rows) = response["result"]["instruments"].as_array_mut() {
        rows.retain(|row| row["instrument_type"] == parsed_body["instrument_type"]);
    }

    (StatusCode::OK, Json(response)).into_response()
}

async fn handle_get_trade_history(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let page = parsed.get("page").and_then(Value::as_u64).unwrap_or(1) as usize;
    state.trade_history_calls.lock().await.push(parsed);

    let pages = state.trade_history_pages.lock().await;
    let result = pages
        .get(page.saturating_sub(1))
        .cloned()
        .unwrap_or_else(|| json!({"trades": [], "pagination": {"count": 0, "num_pages": 0}}));

    (StatusCode::OK, Json(json!({"id": 1, "result": result}))).into_response()
}

async fn handle_get_funding_rate_history(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let end_ms = parsed.get("end_timestamp").and_then(Value::as_i64);
    state.funding_rate_history_calls.lock().await.push(parsed);

    let mut result = state.funding_rate_history_response.lock().await.clone();

    // Derive leaves out a sample unless `end_timestamp` is a second past it
    if state.venue_bounds
        && let Some(end_ms) = end_ms
    {
        result["funding_rate_history"]
            .as_array_mut()
            .unwrap()
            .retain(|row| row["timestamp"].as_i64().unwrap() / 1_000 < end_ms / 1_000);
    }
    (StatusCode::OK, Json(json!({"id": 1, "result": result}))).into_response()
}

async fn handle_get_tradingview_chart_data(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let start_ts = parsed.get("start_timestamp").and_then(Value::as_i64);
    let end_ts = parsed.get("end_timestamp").and_then(Value::as_i64);
    let period = parsed.get("period").and_then(Value::as_i64);
    state.candles_calls.lock().await.push(parsed);

    // Derive selects on the bucket start, including `start_timestamp` and excluding
    // `end_timestamp`, and returns the forming bucket
    if state.venue_bounds
        && let (Some(start_ts), Some(end_ts), Some(period)) = (start_ts, end_ts, period)
    {
        let first = (start_ts + period - 1) / period * period;
        let last = Timestamp::now().as_second().min(end_ts - 1);
        let result: Vec<_> = (first..=last)
            .step_by(usize::try_from(period).unwrap())
            .map(candle_json)
            .collect();
        return (StatusCode::OK, Json(json!({"id": 1, "result": result}))).into_response();
    }

    if let Some(per_call) = *state.candles_generated_per_call.lock().await
        && let (Some(end_ts), Some(period)) = (end_ts, period)
    {
        let result = synth_candles_page(end_ts, period, per_call);
        return (StatusCode::OK, Json(json!({"id": 1, "result": result}))).into_response();
    }

    {
        let pages = state.candles_pages.lock().await;
        if !pages.is_empty() {
            let result = end_ts
                .and_then(|ts| pages.get(&ts).cloned())
                .unwrap_or_else(|| json!([]));
            return (StatusCode::OK, Json(json!({"id": 1, "result": result}))).into_response();
        }
    }

    let response_value = state.candles_response.lock().await.clone();

    // A configured `error` envelope is returned verbatim so tests can drive
    // the REST-error path; any other value is wrapped as a `result` envelope.
    let body = if response_value.get("error").is_some() {
        response_value
    } else {
        json!({"id": 1, "result": response_value})
    };

    (StatusCode::OK, Json(body)).into_response()
}

fn synth_candles_page(end_ts: i64, period: i64, per_call: usize) -> Value {
    let mut bars = Vec::with_capacity(per_call);
    for i in 0..per_call {
        let bucket = end_ts - period * (i as i64 + 1);

        bars.push(json!({
            "open_price": "100.0",
            "high_price": "101.0",
            "low_price": "99.0",
            "close_price": "100.5",
            "volume_usd": "0",
            "volume_contracts": "1.0",
            "timestamp": bucket,
            "timestamp_bucket": bucket,
        }));
    }

    Value::Array(bars)
}

fn candle_json(bucket: i64) -> Value {
    json!({
        "open_price": "100.0",
        "high_price": "101.0",
        "low_price": "99.0",
        "close_price": "100.5",
        "volume_usd": "0",
        "volume_contracts": "1.0",
        "timestamp": bucket,
        "timestamp_bucket": bucket,
    })
}

fn datetime_from_secs(secs: i64) -> Timestamp {
    Timestamp::from_second(secs).unwrap()
}

async fn handle_get_ticker(State(state): State<RestState>, body: axum::body::Bytes) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.ticker_calls.lock().await.push(parsed);

    let response_value = state.ticker_response.lock().await.clone();

    // A configured `error` envelope is returned verbatim so tests can drive
    // the REST-error path; any other value is wrapped as a `result` envelope.
    let body = if response_value.get("error").is_some() {
        response_value
    } else {
        json!({"id": 1, "result": response_value})
    };

    (StatusCode::OK, Json(body)).into_response()
}

async fn handle_get_instrument(
    State(state): State<RestState>,
    body: axum::body::Bytes,
) -> Response {
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    state.instrument_calls.lock().await.push(parsed);

    let response_value = state.instrument_response.lock().await.clone();
    let body = if response_value.get("error").is_some() {
        response_value
    } else {
        json!({"id": 1, "result": response_value})
    };

    (StatusCode::OK, Json(body)).into_response()
}

async fn handle_rest_health() -> impl IntoResponse {
    StatusCode::OK
}

async fn wait_for_http_health(addr: SocketAddr) {
    let health_url = format!("http://{addr}/health");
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

async fn start_rest_server(state: RestState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/public/get_all_instruments", post(handle_get_instruments))
        .route("/public/get_instrument", post(handle_get_instrument))
        .route("/public/get_trade_history", post(handle_get_trade_history))
        .route(
            "/public/get_funding_rate_history",
            post(handle_get_funding_rate_history),
        )
        .route(
            "/public/get_tradingview_chart_data",
            post(handle_get_tradingview_chart_data),
        )
        .route("/public/get_ticker", post(handle_get_ticker))
        .route("/health", get(handle_rest_health))
        .with_state(state);

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_http_health(addr).await;

    addr
}

async fn handle_ws_upgrade(ws: WebSocketUpgrade, State(state): State<WsState>) -> Response {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(socket: WebSocket, state: WsState) {
    state.connection_count.fetch_add(1, Ordering::SeqCst);
    let (sender, mut receiver) = socket.split();
    let sender = Arc::new(tokio::sync::Mutex::new(sender));
    state.active_channels.lock().await.clear();
    *state.sender.lock().await = Some(Arc::clone(&sender));

    while let Some(frame) = receiver.next().await {
        let Ok(frame) = frame else { break };
        match frame {
            Message::Text(text) => {
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                let id = payload.get("id").and_then(Value::as_u64).unwrap_or(0);
                let method = payload.get("method").and_then(Value::as_str).unwrap_or("");
                match method {
                    "subscribe" => {
                        state.subscribe_frames.lock().await.push(payload.clone());
                        let channels = payload
                            .get("params")
                            .and_then(|p| p.get("channels"))
                            .and_then(Value::as_array)
                            .cloned()
                            .unwrap_or_default();

                        let (reply, accepted) = subscribe_reply(&state, &channels, id).await;
                        let mut notifications = Vec::new();

                        if accepted {
                            let mut configured = state.subscription_notifications.lock().await;
                            for channel in channels.iter().filter_map(Value::as_str) {
                                let notification = configured
                                    .get_mut(channel)
                                    .and_then(|values| {
                                        (!values.is_empty()).then(|| values.remove(0))
                                    })
                                    .or_else(|| subscription_notification(channel));

                                if let Some(notification) =
                                    book_notification(channel, notification, &state).await
                                {
                                    notifications.push(notification);
                                }
                            }
                        }

                        let deferred = state
                            .deferred_subscribe_responses
                            .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                                remaining.checked_sub(1)
                            })
                            .is_ok();

                        if deferred {
                            let sender = Arc::clone(&sender);
                            let gate = Arc::clone(&state.subscribe_response_gate);
                            let response_count = Arc::clone(&state.subscribe_response_count);

                            tokio::spawn(async move {
                                let permit = gate.acquire().await.expect("gate must remain open");
                                permit.forget();

                                if send_ws_message(&sender, reply).await {
                                    response_count.fetch_add(1, Ordering::SeqCst);

                                    for notification in notifications {
                                        if !send_ws_message(&sender, notification).await {
                                            break;
                                        }
                                    }
                                }
                            });
                        } else {
                            if !send_ws_message(&sender, reply).await {
                                break;
                            }

                            state
                                .subscribe_response_count
                                .fetch_add(1, Ordering::SeqCst);

                            for notification in notifications {
                                if !send_ws_message(&sender, notification).await {
                                    break;
                                }
                            }
                        }
                    }
                    "unsubscribe" => {
                        let reply = unsubscribe_reply(&state, &payload, id).await;
                        if !send_ws_message(&sender, reply).await {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    state.connection_count.fetch_sub(1, Ordering::SeqCst);
}

async fn subscribe_reply(state: &WsState, channels: &[Value], id: u64) -> (Value, bool) {
    let reject = state
        .subscribe_failures
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok();

    if reject {
        let error = json!({"code": -32603, "message": "subscribe denied"});
        return (json!({"id": id, "error": error}), false);
    }

    if let Some(result) = state.subscribe_result.lock().await.take() {
        return (json!({"id": id, "result": result}), false);
    }

    let mut active = state.active_channels.lock().await;
    let status: serde_json::Map<String, Value> = channels
        .iter()
        .filter_map(Value::as_str)
        .map(|channel| {
            let status = if active.insert(channel.to_string()) {
                "ok"
            } else {
                "already subscribed"
            };

            (channel.to_string(), json!(status))
        })
        .collect();

    let result = json!({"current_subscriptions": *active, "status": status});
    (json!({"id": id, "result": result}), true)
}

async fn unsubscribe_reply(state: &WsState, payload: &Value, id: u64) -> Value {
    state.unsubscribe_frames.lock().await.push(payload.clone());
    let gate = state.unsubscribe_reply_gate.lock().await.take();
    if let Some(gate) = gate {
        let _ = gate.await;
    }

    if state.subscribe_response_count.load(Ordering::SeqCst) == 0 {
        state
            .unsubscribe_before_subscribe_response
            .store(true, Ordering::SeqCst);
    }

    let reject = state
        .unsubscribe_failures
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok();

    if reject {
        json!({"id": id, "error": {"code": -32603, "message": "unsubscribe denied"}})
    } else {
        let mut active = state.active_channels.lock().await;

        let status: serde_json::Map<String, Value> = payload["params"]["channels"]
            .as_array()
            .unwrap()
            .iter()
            .map(|channel| {
                let channel = channel.as_str().unwrap();
                active.remove(channel);
                (channel.to_string(), json!("ok"))
            })
            .collect();

        json!({"id": id, "result": {"status": status, "remaining_subscriptions": *active}})
    }
}

async fn send_ws_message(sender: &WsSender, value: Value) -> bool {
    let messages = match value {
        Value::Array(messages) => messages,
        message => vec![message],
    };

    let mut sender = sender.lock().await;
    for message in messages {
        if sender
            .send(Message::Text(message.to_string().into()))
            .await
            .is_err()
        {
            return false;
        }
    }

    true
}

async fn start_ws_server(state: WsState) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let router = Router::new()
        .route("/ws", get(handle_ws_upgrade))
        .route("/health", get(handle_rest_health))
        .with_state(state);

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_for_http_health(addr).await;

    addr
}

fn rest_url(addr: SocketAddr) -> String {
    format!("http://{addr}")
}

fn ws_url(addr: SocketAddr) -> String {
    format!("ws://{addr}/ws")
}

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

fn subscription_notification(channel: &str) -> Option<Value> {
    let data = if channel.starts_with("ticker_slim.") {
        load_json("perps/ws_ticker_slim_eth.json")
    } else if channel.starts_with("ticker.") {
        json!({
            "timestamp": 1_700_000_000_010_i64,
            "instrument_ticker": load_json("perps/ws_ticker_eth.json"),
        })
    } else if channel.starts_with("orderbook.") {
        load_json("perps/ws_orderbook_eth.json")
    } else if channel == "trades.option.ETH" {
        json!([load_json("options/ws_trade_eth.json")])
    } else if channel == "trades.perp.ETH" {
        json!([load_json("perps/ws_trade_eth.json")])
    } else {
        return None;
    };

    Some(json!({
        "jsonrpc": "2.0",
        "method": "subscription",
        "params": {
            "channel": channel,
            "data": data,
        }
    }))
}

async fn book_notification(
    channel: &str,
    notification: Option<Value>,
    state: &WsState,
) -> Option<Value> {
    let mut notification = notification?;
    if !channel.starts_with("orderbook.") {
        return Some(notification);
    }

    if state
        .book_snapshots_missing
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        return None;
    }

    let step = state.book_timestamp_step.load(Ordering::SeqCst);
    if step > 0 {
        let timestamp = notification["params"]["data"]["timestamp"]
            .as_i64()
            .unwrap();
        let count = state.subscribe_frames.lock().await.len();
        notification["params"]["data"]["timestamp"] = json!(timestamp + (count * step) as i64);
    }

    Some(notification)
}

fn config(rest_addr: SocketAddr, ws_addr: SocketAddr) -> DeriveDataClientConfig {
    DeriveDataClientConfig {
        base_url_rest: Some(rest_url(rest_addr).into()),
        base_url_ws: Some(ws_url(ws_addr).into()),
        proxy_url: None,
        environment: DeriveEnvironment::Mainnet,
        http_timeout_secs: 5,
        ws_timeout_secs: Some(5),
        book_snapshot_timeout_secs: 10,
        book_stale_threshold_secs: 120,
        update_instruments_interval_mins: 60,
        currencies: Vec::new(),
        include_expired: false,
        auto_load_missing_instruments: true,
        transport_backend: TransportBackend::default(),
        ..Default::default()
    }
}

fn params(values: &[(&str, Value)]) -> Params {
    Params::new(
        values
            .iter()
            .map(|(key, value)| ((*key).to_string(), value.clone()))
            .collect(),
    )
}

fn subscribe_quotes(instrument_id: InstrumentId, params: Option<Params>) -> SubscribeQuotes {
    SubscribeQuotes::new(
        instrument_id,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        params,
    )
}

fn unsubscribe_quotes(instrument_id: InstrumentId, params: Option<Params>) -> UnsubscribeQuotes {
    UnsubscribeQuotes::new(
        instrument_id,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        params,
    )
}

fn subscribe_book_deltas(
    instrument_id: InstrumentId,
    depth: Option<usize>,
    params: Option<Params>,
) -> SubscribeBookDeltas {
    SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        depth.and_then(NonZeroUsize::new),
        false,
        None,
        params,
    )
}

fn subscribe_book_depth(instrument_id: InstrumentId, params: Option<Params>) -> SubscribeBookDepth {
    SubscribeBookDepth::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(10),
        false,
        None,
        params,
    )
}

fn unsubscribe_book_deltas(
    instrument_id: InstrumentId,
    params: Option<Params>,
) -> UnsubscribeBookDeltas {
    UnsubscribeBookDeltas::new(
        instrument_id,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        params,
    )
}

fn unsubscribe_book_depth(instrument_id: InstrumentId) -> UnsubscribeBookDepth {
    UnsubscribeBookDepth::new(
        instrument_id,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn subscribe_trades(instrument_id: InstrumentId) -> SubscribeTrades {
    SubscribeTrades::new(
        instrument_id,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn unsubscribe_trades(instrument_id: InstrumentId) -> UnsubscribeTrades {
    UnsubscribeTrades::new(
        instrument_id,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

async fn wait_for_subscribe(state: &WsState, channel: &str) {
    wait_until_async(
        || {
            let state = state.clone();
            let channel = channel.to_string();

            async move {
                state.subscribes().await.iter().any(|frame| {
                    frame["params"]["channels"]
                        .as_array()
                        .is_some_and(|channels| channels.iter().any(|c| c == &channel))
                })
            }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn wait_for_subscribe_count(state: &WsState, channel: &str, expected: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            let channel = channel.to_string();

            async move {
                state
                    .subscribes()
                    .await
                    .iter()
                    .filter(|frame| {
                        frame["params"]["channels"]
                            .as_array()
                            .is_some_and(|channels| channels.iter().any(|value| value == &channel))
                    })
                    .count()
                    >= expected
            }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn wait_for_unsubscribe(state: &WsState, channel: &str) {
    wait_until_async(
        || {
            let state = state.clone();
            let channel = channel.to_string();

            async move {
                state.unsubscribes().await.iter().any(|frame| {
                    frame["params"]["channels"]
                        .as_array()
                        .is_some_and(|channels| channels.iter().any(|c| c == &channel))
                })
            }
        },
        Duration::from_secs(5),
    )
    .await;
}

async fn recv_data(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> Data {
    match tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for data event")
        .expect("data event channel closed")
    {
        DataEvent::Data(data) => data,
        other => panic!("expected data event, was {other:?}"),
    }
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribes_dispatches_and_unsubscribes_exact_channels() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let option_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");
    client
        .subscribe_quotes(subscribe_quotes(
            instrument_id,
            Some(params(&[("interval", json!("100"))])),
        ))
        .unwrap();
    wait_for_subscribe(&ws_state, "ticker_slim.ETH-PERP.100").await;
    assert_lazy_loaded_eth_instruments(&mut rx).await;
    match recv_data(&mut rx).await {
        Data::Quote(quote) => {
            assert_eq!(quote.instrument_id, instrument_id);
            assert_eq!(quote.bid_price, Price::from("1992.36"));
            assert_eq!(quote.ask_price, Price::from("1992.37"));
            assert_eq!(quote.bid_size, Quantity::from("1.505"));
            assert_eq!(quote.ask_size, Quantity::from("1.505"));
        }
        other => panic!("expected quote data, was {other:?}"),
    }

    client
        .unsubscribe_quotes(&unsubscribe_quotes(instrument_id, None))
        .unwrap();
    wait_for_unsubscribe(&ws_state, "ticker_slim.ETH-PERP.100").await;

    client
        .subscribe_book_deltas(subscribe_book_deltas(instrument_id, Some(20), None))
        .unwrap();
    wait_for_subscribe(&ws_state, "orderbook.ETH-PERP.1.20").await;

    match recv_data(&mut rx).await {
        Data::BookDeltas(deltas) => {
            assert_eq!(deltas.instrument_id, instrument_id);
            assert_eq!(deltas.deltas.len(), 3);
            assert_eq!(deltas.deltas[1].order.price, Price::from("3500.00"));
        }
        other => panic!("expected deltas data, was {other:?}"),
    }

    client
        .unsubscribe_book_deltas(&unsubscribe_book_deltas(instrument_id, None))
        .unwrap();
    wait_for_unsubscribe(&ws_state, "orderbook.ETH-PERP.1.20").await;

    client
        .subscribe_trades(subscribe_trades(option_id))
        .unwrap();
    wait_for_subscribe(&ws_state, "trades.option.ETH").await;

    match recv_data(&mut rx).await {
        Data::Trade(trade) => {
            assert_eq!(trade.instrument_id, option_id);
            assert_eq!(trade.trade_id.to_string(), "option-trade-1");
        }
        other => panic!("expected trade data, was {other:?}"),
    }

    client
        .unsubscribe_trades(&unsubscribe_trades(option_id))
        .unwrap();
    wait_for_unsubscribe(&ws_state, "trades.option.ETH").await;

    let requests = rest_state.requests().await;
    assert_eq!(requests.len(), 3);
    let bodies: HashSet<String> = requests.iter().map(|r| r.body.to_string()).collect();
    assert!(bodies.contains(
        &json!({"currency": "ETH", "instrument_type": "perp", "expired": false, "page": 1, "page_size": 1000}).to_string()
    ));
    assert!(bodies.contains(
        &json!({"currency": "ETH", "instrument_type": "option", "expired": false, "page": 1, "page_size": 1000}).to_string()
    ));
    assert!(bodies.contains(
        &json!({"currency": "ETH", "instrument_type": "erc20", "expired": false, "page": 1, "page_size": 1000}).to_string()
    ));

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::cached("ETH-PERP.DERIVE", "trades.perp.ETH", 3)]
#[case::missing("ETH-20260627-3500-C.DERIVE", "trades.option.ETH", 6)]
#[tokio::test]
async fn test_queued_subscription_uses_lazy_loaded_instrument(
    #[case] trade_instrument: &str,
    #[case] trade_channel: &str,
    #[case] expected_requests: usize,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    client.connect().await.unwrap();

    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *rest_state.instruments_gate.lock().await = Some(gate.clone());
    *rest_state.instruments_response.lock().await =
        Some(json!({"result": [load_json("perps/instrument_eth.json")]}));
    let perp_id = InstrumentId::from("ETH-PERP.DERIVE");
    client
        .subscribe_quotes(subscribe_quotes(perp_id, None))
        .unwrap();
    wait_until_async(
        || async { rest_state.requests().await.len() == 3 },
        Duration::from_secs(5),
    )
    .await;

    let trade_id = InstrumentId::from(trade_instrument);
    client.subscribe_trades(subscribe_trades(trade_id)).unwrap();
    *rest_state.instruments_response.lock().await = (trade_id == perp_id)
        .then(|| json!({"error": {"code": 13000, "message": "catalog unavailable"}}));
    gate.add_permits(3);

    wait_for_subscribe(&ws_state, "ticker_slim.ETH-PERP.1000").await;
    wait_for_subscribe(&ws_state, trade_channel).await;
    assert_eq!(rest_state.requests().await.len(), expected_requests);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_lazy_load_rechecks_cache_after_waiting_for_refresh() {
    let rest_state = RestState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let config = DeriveDataClientConfig {
        base_url_rest: Some(rest_url(rest_addr).into()),
        ..Default::default()
    };

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();
    let definition = serde_json::from_value(load_json("perps/instrument_eth.json")).unwrap();
    let instrument = parse_derive_instrument_any(&definition, UnixNanos::default())
        .unwrap()
        .unwrap();
    let id = instrument.id();

    let guard = client.instrument_refresh_lock.lock().await;
    let mut load = std::pin::pin!(DeriveDataClient::lazy_load_instrument(
        client.http_client.clone(),
        Arc::clone(&client.instruments),
        id,
        false,
        &client.instrument_refresh_lock,
        (
            &client.data_sender,
            &client.cancellation_token,
            &client.subscription_lock
        ),
    ));
    assert!(futures_util::poll!(&mut load).is_pending());
    client.instruments.insert(id, instrument);
    drop(guard);

    load.await.unwrap();
    assert!(rest_state.requests().await.is_empty());
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_depth_emits_depth_snapshot() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    client
        .subscribe_book_depth(subscribe_book_depth(instrument_id, None))
        .unwrap();
    wait_for_subscribe(&ws_state, "orderbook.ETH-PERP.1.10").await;
    assert_lazy_loaded_eth_instruments(&mut rx).await;
    match recv_data(&mut rx).await {
        Data::BookDepth(depth) => {
            assert_eq!(depth.instrument_id, instrument_id);
            assert_eq!(depth.bids[0].price, Price::from("3500.00"));
            assert_eq!(depth.bids[0].size, Quantity::from("1.000"));
            assert_eq!(depth.asks[0].price, Price::from("3501.00"));
            assert_eq!(depth.asks[0].size, Quantity::from("2.000"));
            assert_eq!(depth.bid_counts[0], 1);
            assert_eq!(depth.ask_counts[0], 1);
        }
        other => panic!("expected depth data, was {other:?}"),
    }

    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err(),
        "book depth subscription must not emit extra data",
    );

    client.disconnect().await.unwrap();
}

async fn assert_lazy_loaded_eth_instruments(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let mut ids = HashSet::with_capacity(2);
    for _ in 0..2 {
        ids.insert(recv_instrument(rx, Duration::from_secs(5)).await.id());
    }

    assert_eq!(
        ids,
        HashSet::from([
            InstrumentId::from("ETH-20260627-3500-C.DERIVE"),
            InstrumentId::from("ETH-PERP.DERIVE"),
        ]),
    );
}

#[rstest]
#[tokio::test]
async fn test_shared_orderbook_channel_unsubscribes_after_last_owner() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let channel = "orderbook.ETH-PERP.1.10";

    client
        .subscribe_book_deltas(subscribe_book_deltas(instrument_id, Some(10), None))
        .unwrap();
    client
        .subscribe_book_depth(subscribe_book_depth(instrument_id, None))
        .unwrap();
    wait_for_subscribe(&ws_state, channel).await;

    client
        .unsubscribe_book_deltas(&unsubscribe_book_deltas(instrument_id, None))
        .unwrap();
    assert!(ws_state.unsubscribes().await.is_empty());

    client
        .unsubscribe_book_depth(&unsubscribe_book_depth(instrument_id))
        .unwrap();
    wait_for_unsubscribe(&ws_state, channel).await;
    let subscribe_count = ws_state
        .subscribes()
        .await
        .iter()
        .filter(|frame| frame["params"]["channels"][0] == channel)
        .count();
    assert_eq!(subscribe_count, 1);
    assert_eq!(ws_state.unsubscribes().await.len(), 1);

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::batch_pending_channels(false, false)]
#[case::retain_reattached_channel(true, false)]
#[case::release_while_subscribing(false, true)]
#[tokio::test]
async fn test_pending_channel_unsubscribes_are_batched(
    #[case] reattach_ticker: bool,
    #[case] pending_ticker: bool,
) {
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let book = "orderbook.ETH-PERP.1.10";
    let ticker = "ticker_slim.ETH-PERP.1000";
    let trades = "trades.perp.ETH";

    client
        .subscribe_book_deltas(subscribe_book_deltas(instrument_id, Some(10), None))
        .unwrap();
    client
        .subscribe_trades(subscribe_trades(instrument_id))
        .unwrap();

    for channel in [book, trades] {
        wait_for_subscribe(&ws_state, channel).await;
    }

    if pending_ticker {
        ws_state
            .deferred_subscribe_responses
            .store(1, Ordering::SeqCst);
    }

    client
        .subscribe_quotes(subscribe_quotes(instrument_id, None))
        .unwrap();
    wait_for_subscribe(&ws_state, ticker).await;

    let (release_reply, gate) = tokio::sync::oneshot::channel();
    *ws_state.unsubscribe_reply_gate.lock().await = Some(gate);
    client
        .unsubscribe_book_deltas(&unsubscribe_book_deltas(instrument_id, None))
        .unwrap();

    if pending_ticker {
        let book_transition = client.channel_subscriptions.transition(book);
        wait_until_async(
            || async { book_transition.try_lock().is_err() },
            Duration::from_secs(3),
        )
        .await;
    } else {
        wait_for_unsubscribe(&ws_state, book).await;
    }

    let trades_transition = client.channel_subscriptions.transition(trades);
    let trades_guard = if reattach_ticker {
        Some(trades_transition.lock().await)
    } else {
        None
    };

    client
        .unsubscribe_quotes(&unsubscribe_quotes(instrument_id, None))
        .unwrap();
    client
        .unsubscribe_trades(&unsubscribe_trades(instrument_id))
        .unwrap();

    if pending_ticker {
        ws_state.subscribe_response_gate.add_permits(1);
        wait_for_unsubscribe(&ws_state, book).await;
    }

    release_reply.send(()).unwrap();

    if reattach_ticker {
        let ticker_transition = client.channel_subscriptions.transition(ticker);
        wait_until_async(
            || async { ticker_transition.try_lock().is_err() },
            Duration::from_secs(3),
        )
        .await;
        client
            .subscribe_quotes(subscribe_quotes(instrument_id, None))
            .unwrap();
    }

    drop(trades_guard);
    wait_for_unsubscribe(&ws_state, trades).await;
    let frames = ws_state.unsubscribes().await;
    assert_eq!(frames.len(), 2);
    assert_eq!(frames[0]["params"]["channels"], json!([book]));

    let expected = if reattach_ticker {
        json!([trades])
    } else {
        json!([ticker, trades])
    };

    assert_eq!(frames[1]["params"]["channels"], expected);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_last_book_owner_can_resubscribe_before_unsubscribe_runs() {
    let ws_state = WsState::default();
    ws_state.book_timestamp_step.store(1, Ordering::SeqCst);
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let channel = "orderbook.ETH-PERP.1.10";
    client
        .subscribe_book_deltas(subscribe_book_deltas(instrument_id, Some(10), None))
        .unwrap();
    let first = recv_data(&mut rx).await;

    let transition = client.channel_subscriptions.transition(channel);
    let guard = transition.lock().await;
    client
        .unsubscribe_book_deltas(&unsubscribe_book_deltas(instrument_id, None))
        .unwrap();
    client
        .subscribe_book_deltas(subscribe_book_deltas(instrument_id, Some(10), None))
        .unwrap();
    drop(guard);
    wait_for_subscribe_count(&ws_state, channel, 2).await;
    let second = recv_data(&mut rx).await;
    let subscribe_count = ws_state
        .subscribes()
        .await
        .iter()
        .filter(|frame| frame["params"]["channels"][0] == channel)
        .count();
    let connections = ws_state.connection_count.load(Ordering::SeqCst);
    client.disconnect().await.unwrap();

    let Data::BookDeltas(first) = first else {
        panic!("expected initial book deltas");
    };

    let Data::BookDeltas(second) = second else {
        panic!("expected resubscribed book deltas");
    };

    assert_eq!(first.instrument_id, instrument_id);
    assert_eq!(second.instrument_id, instrument_id);
    assert_eq!(second.sequence, first.sequence + 1);
    assert_eq!(subscribe_count, 2);
    assert_eq!(ws_state.unsubscribes().await.len(), 0);
    assert_eq!(connections, 1);
}

#[rstest]
#[case::missing(true)]
#[case::stale(false)]
#[tokio::test]
async fn test_book_recovery_keeps_shared_channel_and_active_socket(#[case] missing: bool) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    ws_state
        .book_snapshots_missing
        .store(usize::from(missing), Ordering::SeqCst);
    ws_state.book_timestamp_step.store(1, Ordering::SeqCst);
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = config(rest_addr, ws_addr);
    config.book_snapshot_timeout_secs = 1;
    config.book_stale_threshold_secs = 1;
    config.currencies = vec!["ETH".to_owned()];
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let id = InstrumentId::from("ETH-PERP.DERIVE");
    let channel = "orderbook.ETH-PERP.1.10";
    client
        .subscribe_book_deltas(subscribe_book_deltas(id, Some(10), None))
        .unwrap();
    client
        .subscribe_book_depth(subscribe_book_depth(id, None))
        .unwrap();
    let mut checker = BookStreamChecker::new(BookType::L2_MBP, true);
    checker.open(id);
    let first = recv_data(&mut rx).await;

    let Data::BookDeltas(first) = first else {
        panic!("expected snapshot deltas");
    };

    checker.apply(&first).unwrap();

    let Data::BookDepth(first_depth) = recv_data(&mut rx).await else {
        panic!("expected shared depth snapshot");
    };

    assert_eq!(first.sequence, first_depth.sequence);

    if !missing {
        let Data::BookDeltas(recovered) = recv_data(&mut rx).await else {
            panic!("expected recovered deltas");
        };

        checker.apply(&recovered).unwrap();

        let Data::BookDepth(depth) = recv_data(&mut rx).await else {
            panic!("expected recovered shared depth");
        };

        assert_eq!(recovered.sequence, first.sequence + 1);
        assert_eq!(depth.sequence, recovered.sequence);
        assert_eq!(recovered.deltas[1].order, first.deltas[1].order);
        assert_eq!(recovered.deltas[2].order, first.deltas[2].order);
    }

    assert_eq!(ws_state.connection_count.load(Ordering::SeqCst), 1);
    assert_eq!(ws_state.subscribes().await.len(), 2);
    assert_eq!(ws_state.unsubscribes().await.len(), 1);
    client
        .unsubscribe_book_deltas(&unsubscribe_book_deltas(id, None))
        .unwrap();
    assert_eq!(ws_state.unsubscribes().await.len(), 1);
    client
        .unsubscribe_book_depth(&unsubscribe_book_depth(id))
        .unwrap();
    wait_until_async(
        || async { ws_state.unsubscribes().await.len() == 2 },
        Duration::from_secs(3),
    )
    .await;
    let subscribed = ws_state.subscribes().await.len();
    assert!(
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                () = wait_for_subscribe_count(&ws_state, channel, subscribed + 1) => {},
                _ = rx.recv() => {},
            }
        })
        .await
        .is_err(),
        "unsubscribed book must not recover or publish data",
    );
    assert_eq!(ws_state.subscribes().await.len(), subscribed);
    assert!(rx.try_recv().is_err());
    assert_eq!(
        ws_state.unsubscribes().await.last().unwrap()["params"]["channels"],
        json!([channel])
    );
    client.disconnect().await.unwrap();
    assert_eq!(ws_state.connection_count.load(Ordering::SeqCst), 0);
}

#[rstest]
#[case::null_price(0, Value::Null)]
#[case::empty_price(0, json!(""))]
#[case::null_amount(1, Value::Null)]
#[case::empty_amount(1, json!(""))]
#[tokio::test]
async fn test_missing_numeric_book_values_retry_until_valid_snapshot(
    #[case] field: usize,
    #[case] value: Value,
    #[values(false, true)] empty: bool,
) {
    let ws_state = WsState::default();
    let channel = "orderbook.ETH-PERP.1.10";
    let mut valid = subscription_notification(channel).unwrap();
    let timestamp = valid["params"]["data"]["timestamp"].as_i64().unwrap();
    let mut malformed = valid.clone();
    malformed["params"]["data"]["timestamp"] = json!(timestamp + 2);
    malformed["params"]["data"]["bids"][0][field] = value;

    if empty {
        valid["params"]["data"]["bids"] = json!([]);
        valid["params"]["data"]["asks"] = json!([]);
    }

    let payload: WsSubscriptionPayload =
        serde_json::from_str(&valid["params"].to_string()).unwrap();
    let expected_msg = parse_orderbook_msg(&payload).unwrap();
    ws_state.subscription_notifications.lock().await.insert(
        channel.to_string(),
        vec![malformed.clone(), malformed, valid],
    );
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = config(rest_addr, ws_addr);
    config.currencies = vec!["ETH".to_owned()];
    config.book_snapshot_timeout_secs = 0;
    config.book_stale_threshold_secs = 0;
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let id = InstrumentId::from("ETH-PERP.DERIVE");
    client
        .subscribe_book_deltas(subscribe_book_deltas(id, Some(10), None))
        .unwrap();
    client
        .subscribe_book_depth(subscribe_book_depth(id, None))
        .unwrap();

    let Data::BookDeltas(deltas) = recv_data(&mut rx).await else {
        panic!("expected recovered snapshot deltas");
    };

    let Data::BookDepth(depth) = recv_data(&mut rx).await else {
        panic!("expected recovered shared depth snapshot");
    };

    let expected_deltas = parse_orderbook_deltas(&expected_msg, 2, 3, deltas.ts_init).unwrap();
    let expected_depth = parse_orderbook_depth(&expected_msg, 2, 3, depth.ts_init).unwrap();
    assert_eq!(*deltas, expected_deltas);
    assert_eq!(*depth, expected_depth);
    assert_eq!(ws_state.subscribes().await.len(), 3);
    assert_eq!(ws_state.unsubscribes().await.len(), 2);
    assert_eq!(ws_state.connection_count.load(Ordering::SeqCst), 1);
    assert!(rx.try_recv().is_err());
    client
        .unsubscribe_book_deltas(&unsubscribe_book_deltas(id, None))
        .unwrap();
    client
        .unsubscribe_book_depth(&unsubscribe_book_depth(id))
        .unwrap();
    wait_until_async(
        || async { ws_state.unsubscribes().await.len() == 3 },
        Duration::from_secs(3),
    )
    .await;
    tokio::time::timeout(Duration::from_secs(5), client.disconnect())
        .await
        .expect("book recovery shutdown exceeds five seconds")
        .unwrap();
    assert_eq!(ws_state.connection_count.load(Ordering::SeqCst), 0);
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_cancels_inflight_book_recovery() {
    let ws_state = WsState::default();
    ws_state.book_snapshots_missing.store(1, Ordering::SeqCst);
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = config(rest_addr, ws_addr);
    config.currencies = vec!["ETH".to_owned()];
    config.book_snapshot_timeout_secs = 1;
    config.book_stale_threshold_secs = 0;
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}
    let id = InstrumentId::from("ETH-PERP.DERIVE");
    let channel = "orderbook.ETH-PERP.1.10";
    client
        .subscribe_book_deltas(subscribe_book_deltas(id, Some(10), None))
        .unwrap();
    wait_until_async(
        || async { ws_state.subscribe_response_count.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(3),
    )
    .await;
    ws_state
        .deferred_subscribe_responses
        .store(1, Ordering::SeqCst);
    wait_for_subscribe_count(&ws_state, channel, 2).await;

    client
        .unsubscribe_book_deltas(&unsubscribe_book_deltas(id, None))
        .unwrap();
    wait_until_async(
        || async { ws_state.unsubscribes().await.len() == 2 },
        Duration::from_secs(3),
    )
    .await;
    ws_state.subscribe_response_gate.add_permits(1);
    wait_until_async(
        || async { ws_state.subscribe_response_count.load(Ordering::SeqCst) == 2 },
        Duration::from_secs(3),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::select! {
                () = wait_for_subscribe_count(&ws_state, channel, 3) => {},
                _ = rx.recv() => {},
            }
        })
        .await
        .is_err(),
        "cancelled recovery must not resubscribe or publish data",
    );

    assert_eq!(ws_state.subscribes().await.len(), 2);
    assert_eq!(ws_state.unsubscribes().await.len(), 2);
    assert_eq!(ws_state.connection_count.load(Ordering::SeqCst), 1);
    assert!(rx.try_recv().is_err());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_shared_trade_channel_survives_creator_subscribe_failure() {
    let rest_state = RestState::default();
    let mut response = load_json("common/http_get_instruments_eth_all.json");
    let instruments = response["result"].as_array_mut().unwrap();
    let mut second_option = instruments[1].clone();
    second_option["instrument_name"] = json!("ETH-20260627-3600-C");
    second_option["base_asset_sub_id"] = json!("43");
    second_option["option_details"]["strike"] = json!("3600");
    instruments.push(second_option);
    *rest_state.instruments_response.lock().await = Some(response);

    let ws_state = WsState::default();
    ws_state.subscribe_failures.store(1, Ordering::SeqCst);
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let first_option = InstrumentId::from("ETH-20260627-3500-C.DERIVE");
    let second_option = InstrumentId::from("ETH-20260627-3600-C.DERIVE");
    let channel = "trades.option.ETH";

    client
        .subscribe_trades(subscribe_trades(first_option))
        .unwrap();
    client
        .subscribe_trades(subscribe_trades(second_option))
        .unwrap();
    wait_for_subscribe_count(&ws_state, channel, 2).await;
    assert_eq!(ws_state.unsubscribes().await.len(), 1);

    let subscribe_count = ws_state
        .subscribes()
        .await
        .iter()
        .filter(|frame| frame["params"]["channels"][0] == channel)
        .count();
    assert_eq!(subscribe_count, 2);

    client
        .unsubscribe_trades(&unsubscribe_trades(first_option))
        .unwrap();
    client
        .unsubscribe_trades(&unsubscribe_trades(second_option))
        .unwrap();
    wait_until_async(
        || {
            let state = ws_state.clone();
            async move { state.unsubscribes().await.len() == 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(ws_state.unsubscribes().await.len(), 2);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_waits_for_inflight_subscribe_before_venue_cleanup() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    ws_state
        .deferred_subscribe_responses
        .store(1, Ordering::SeqCst);
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let channel = "ticker_slim.ETH-PERP.1000";

    client
        .subscribe_quotes(subscribe_quotes(instrument_id, None))
        .unwrap();
    wait_for_subscribe(&ws_state, channel).await;
    client
        .unsubscribe_quotes(&unsubscribe_quotes(instrument_id, None))
        .unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            wait_for_unsubscribe(&ws_state, channel),
        )
        .await
        .is_err(),
        "venue cleanup must wait for the subscribe response",
    );
    assert!(ws_state.unsubscribes().await.is_empty());

    ws_state.subscribe_response_gate.add_permits(1);
    wait_for_unsubscribe(&ws_state, channel).await;

    assert_eq!(ws_state.subscribe_response_count.load(Ordering::SeqCst), 1);
    assert!(
        !ws_state
            .unsubscribe_before_subscribe_response
            .load(Ordering::SeqCst)
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::quotes("ticker_slim.ETH-PERP.1000")]
#[case::trades("trades.perp.ETH")]
#[case::book("orderbook.ETH-PERP.1.10")]
#[tokio::test]
async fn test_failed_unsubscribe_allows_fresh_subscription(#[case] channel: &str) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    ws_state.unsubscribe_failures.store(1, Ordering::SeqCst);
    ws_state.subscription_notifications.lock().await.insert(
        channel.to_string(),
        vec![subscription_notification(channel).unwrap(), json!([])],
    );
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let id = InstrumentId::from("ETH-PERP.DERIVE");
    let (feed, _) = channel.split_once('.').unwrap();

    let subscribe = |client: &mut DeriveDataClient| {
        match feed {
            "trades" => client.subscribe_trades(subscribe_trades(id)),
            "orderbook" => client.subscribe_book_deltas(subscribe_book_deltas(id, None, None)),
            _ => client.subscribe_quotes(subscribe_quotes(id, None)),
        }
        .unwrap();
    };

    while rx.try_recv().is_ok() {}

    subscribe(&mut client);
    recv_data(&mut rx).await;

    match feed {
        "trades" => client.unsubscribe_trades(&unsubscribe_trades(id)),
        "orderbook" => client.unsubscribe_book_deltas(&unsubscribe_book_deltas(id, None)),
        _ => client.unsubscribe_quotes(&unsubscribe_quotes(id, None)),
    }
    .unwrap();

    wait_for_unsubscribe(&ws_state, channel).await;

    subscribe(&mut client);
    wait_until_async(
        || async { ws_state.subscribe_response_count.load(Ordering::SeqCst) == 2 },
        Duration::from_secs(5),
    )
    .await;
    let transition = client.channel_subscriptions.transition(channel);
    drop(transition.lock().await);

    for size in 1..=3 {
        let millis = 1_900_000_000_000 + size;
        let mut notification = subscription_notification(channel).unwrap();
        let data = &mut notification["params"]["data"];
        match feed {
            "trades" => data[0]["trade_id"] = json!(millis.to_string()),
            "orderbook" => data["timestamp"] = json!(millis),
            _ => data["instrument_ticker"]["B"] = json!(size.to_string()),
        }

        ws_state.publish(channel, notification).await;

        match recv_data(&mut rx).await {
            Data::Trade(trade) => assert_eq!(trade.trade_id.to_string(), millis.to_string()),
            Data::BookDeltas(deltas) => {
                assert_eq!(deltas.ts_event, UnixNanos::from_millis(millis));
            }
            Data::Quote(quote) => assert_eq!(quote.bid_size.as_decimal(), Decimal::from(size)),
            other => panic!("unexpected data {other:?}"),
        }
    }

    assert_eq!(ws_state.subscribes().await.len(), 2);
    assert_eq!(ws_state.unsubscribes().await.len(), 1);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::refused(json!({
    "current_subscriptions": ["ticker_slim.ETH-PERP.1000"],
    "status": {"ticker_slim.ETH-PERP.1000": "Internal error"},
}))]
#[case::missing_status(json!({
    "current_subscriptions": ["ticker_slim.ETH-PERP.1000"],
    "status": {},
}))]
#[case::already_subscribed_not_listed(json!({
    "current_subscriptions": [],
    "status": {"ticker_slim.ETH-PERP.1000": "already subscribed"},
}))]
#[tokio::test]
async fn test_refused_subscribe_cleans_up_and_allows_fresh_subscription(#[case] result: Value) {
    let ws_state = WsState::default();
    *ws_state.subscribe_result.lock().await = Some(result);
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let channel = "ticker_slim.ETH-PERP.1000";

    while rx.try_recv().is_ok() {}

    client
        .subscribe_quotes(subscribe_quotes(instrument_id, None))
        .unwrap();
    wait_for_unsubscribe(&ws_state, channel).await;
    assert!(rx.try_recv().is_err());

    client
        .subscribe_quotes(subscribe_quotes(instrument_id, None))
        .unwrap();
    wait_for_subscribe_count(&ws_state, channel, 2).await;

    match recv_data(&mut rx).await {
        Data::Quote(quote) => assert_eq!(quote.instrument_id, instrument_id),
        other => panic!("expected quote data, was {other:?}"),
    }

    assert_eq!(ws_state.unsubscribes().await.len(), 1);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscribe_book_deltas_rolls_back_after_lazy_load_failure() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    client.connect().await.unwrap();

    *rest_state.instruments_response.lock().await =
        Some(json!({"error": {"code": 13000, "message": "catalog unavailable"}}));
    let perp_id = InstrumentId::from("ETH-PERP.DERIVE");
    client
        .subscribe_book_deltas(subscribe_book_deltas(perp_id, None, None))
        .unwrap();
    wait_until_async(
        || async { !rest_state.requests().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;
    wait_until_async(
        || {
            let lifecycle = client.subscription_lifecycle();
            async move { !lifecycle.is_active(ChannelOwner::BookDeltas(perp_id)) }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(ws_state.subscribes().await.is_empty());

    *rest_state.instruments_response.lock().await =
        Some(json!({"result": [load_json("perps/instrument_eth.json")]}));
    client
        .subscribe_book_deltas(subscribe_book_deltas(perp_id, None, None))
        .unwrap();
    wait_for_subscribe(&ws_state, "orderbook.ETH-PERP.1.10").await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_quote_resubscribe_does_not_merge_pre_unsubscribe_cache() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let channel = "ticker_slim.ETH-PERP.1000";
    let full = subscription_notification(channel).unwrap();
    let mut partial = full.clone();
    partial["params"]["data"]["instrument_ticker"]["a"] = json!("0");
    partial["params"]["data"]["instrument_ticker"]["A"] = json!("0");
    ws_state
        .subscription_notifications
        .lock()
        .await
        .insert(channel.to_string(), vec![full, partial]);
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;

    while rx.try_recv().is_ok() {}
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    client
        .subscribe_quotes(subscribe_quotes(instrument_id, None))
        .unwrap();
    wait_for_subscribe(&ws_state, channel).await;

    match recv_data(&mut rx).await {
        Data::Quote(quote) => assert_eq!(quote.ask_price, Price::from("1992.37")),
        other => panic!("expected quote data, was {other:?}"),
    }

    client
        .unsubscribe_quotes(&unsubscribe_quotes(instrument_id, None))
        .unwrap();
    wait_for_unsubscribe(&ws_state, channel).await;

    while rx.try_recv().is_ok() {}

    client
        .subscribe_quotes(subscribe_quotes(instrument_id, None))
        .unwrap();
    wait_for_subscribe_count(&ws_state, channel, 2).await;

    let event = tokio::time::timeout(Duration::from_millis(200), rx.recv()).await;
    assert!(
        event.is_err(),
        "partial quote must not use cache from the prior subscription: {event:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_constructor_rejects_blank_only_currencies() {
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let mut cfg = config(rest_addr, ws_addr);
    cfg.currencies = vec![" ".to_string()];
    let error = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap_err();

    assert_eq!(
        error.root_cause().to_string(),
        "invalid currencies: entries must not be blank",
    );
}

#[rstest]
#[case::disabled(0, 1)]
#[case::enabled(1, 2)]
#[tokio::test]
async fn test_data_config_applies_retry_count(#[case] retries: u32, #[case] attempts: usize) {
    let rest_state = RestState {
        fail_instrument_product: Some("perp"),
        ..Default::default()
    };

    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let cfg = DeriveDataClientConfig {
        currencies: vec!["ETH".to_string()],
        max_retries: retries,
        retry_delay_initial_ms: 1,
        retry_delay_max_ms: 1,
        ..config(rest_addr, ws_addr)
    };

    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();

    let error = client.connect().await.unwrap_err();
    let requests = rest_state.requests().await;
    let perp_requests = requests
        .iter()
        .filter(|request| request.body["instrument_type"] == "perp");

    assert_eq!(error.to_string(), "failed to load Derive instruments");
    assert_eq!(perp_requests.count(), attempts);
}

#[tokio::test]
async fn test_data_config_bounds_websocket_handshake() {
    let rest_addr = start_rest_server(RestState::default()).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let cfg = DeriveDataClientConfig {
        ws_connect_timeout_secs: 1,
        ..config(rest_addr, ws_addr)
    };

    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();

    let connect = async {
        let (result, _) = tokio::join!(client.connect(), listener.accept());
        result.unwrap_err()
    };

    let error = tokio::time::timeout(Duration::from_secs(5), connect)
        .await
        .expect("configured WebSocket dial timeout must expire");

    assert!(
        format!("{error:#}").contains("connection timed out after 1s"),
        "{error:#}"
    );
}

#[rstest]
#[case::sockudo(TransportBackend::Sockudo)]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[tokio::test]
async fn test_websocket_override_accepts_uppercase_scheme(#[case] backend: TransportBackend) {
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_state = WsState::default();
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let cfg = DeriveDataClientConfig {
        base_url_ws: Some(format!("WS://{ws_addr}/ws").into()),
        transport_backend: backend,
        ..config(rest_addr, ws_addr)
    };

    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    client.connect().await.unwrap();
    wait_until_async(
        || async { ws_state.connection_count.load(Ordering::SeqCst) == 1 },
        Duration::from_secs(3),
    )
    .await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_without_currencies_discovers_all_products() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let cfg = config(rest_addr, ws_addr);
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    client.connect().await.unwrap();
    assert!(rest_state.requests().await.is_empty());

    let request = RequestInstruments::new(
        None,
        None,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let request_id = request.request_id;
    client.request_instruments(request).unwrap();

    let DataResponse::Instruments(response) = recv_response(&mut rx).await else {
        panic!("expected instruments response");
    };

    let ids: Vec<_> = response
        .data
        .iter()
        .map(|instrument| instrument.id())
        .collect();
    let requests = rest_state.requests().await;

    let mut products: Vec<_> = requests
        .iter()
        .map(|request| {
            assert!(request.body.get("currency").is_none());
            request.body["instrument_type"].as_str().unwrap()
        })
        .collect();

    products.sort_unstable();

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(
        ids,
        [
            InstrumentId::from("ETH-PERP.DERIVE"),
            InstrumentId::from("ETH-20260627-3500-C.DERIVE")
        ]
    );
    assert_eq!(products, ["erc20", "option", "perp"]);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_without_currencies_reports_retry_exhaustion() {
    let rest_state = RestState {
        fail_instrument_product: Some("perp"),
        ..Default::default()
    };

    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let cfg = DeriveDataClientConfig {
        max_retries: 1,
        retry_delay_initial_ms: 1,
        retry_delay_max_ms: 1,
        ..config(rest_addr, ws_addr)
    };

    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    client.connect().await.unwrap();

    let request = RequestInstruments::new(
        None,
        None,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let request_id = request.request_id;
    client.request_instruments(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("instruments request did not complete")
        .expect("data event channel closed");

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected instruments request failure, received {event:?}");
    };

    client.disconnect().await.unwrap();

    let requests = rest_state.requests().await;
    let perp = requests
        .iter()
        .filter(|request| request.body["instrument_type"] == "perp");

    assert_eq!(failure.request_id, request_id);
    assert_eq!(
        failure.reason,
        "Failed to fetch Derive instruments for all currencies: JSON-RPC error 9002"
    );
    assert!(failure.response.is_none());
    assert_eq!(perp.count(), 2);
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_redacts_configured_currency_failure() {
    let _capture = crate::client_logging::capture_logs().await;

    let rest_state = RestState {
        fail_instrument_product: Some("perp"),
        ..Default::default()
    };

    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let cfg = DeriveDataClientConfig {
        currencies: vec!["ETH".to_string()],
        max_retries: 1,
        retry_delay_initial_ms: 1,
        retry_delay_max_ms: 1,
        ..config(rest_addr, ws_addr)
    };

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();

    let request = RequestInstruments::new(
        None,
        None,
        Some(*DERIVE_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let request_id = request.request_id;
    client.request_instruments(request).unwrap();

    let DataResponse::Instruments(response) = recv_response(&mut rx).await else {
        panic!("expected instruments response");
    };

    let messages = crate::client_logging::messages();
    assert_eq!(response.correlation_id, request_id);
    assert!(response.data.is_empty());
    assert!(messages.iter().all(|(_, message)| {
        !message.contains("DERIVE_MESSAGE_SENTINEL") && !message.contains("DERIVE_DATA_SENTINEL")
    }));
    assert!(messages.iter().any(|(level, message)| {
        *level == log::Level::Trace
            && message.starts_with(
                "Operation 'public/get_all_instruments' attempt 1 failed, retrying in ",
            )
            && message.ends_with(": JSON-RPC error 9002")
    }));
    assert!(messages.iter().any(|(level, message)| {
        *level == log::Level::Trace
            && message
                == "Operation 'public/get_all_instruments' retries exhausted after 2 attempts: JSON-RPC error 9002"
    }));
    assert!(messages.iter().any(|(level, message)| {
        *level == log::Level::Error
            && message == "Failed to fetch Derive instruments for ETH: JSON-RPC error 9002"
    }));
}

fn request_trades(instrument_id: InstrumentId, limit: Option<usize>) -> RequestTrades {
    RequestTrades::new(
        instrument_id,
        None,
        None,
        limit.and_then(NonZeroUsize::new),
        Some(*DERIVE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn request_funding_rates(instrument_id: InstrumentId, limit: Option<usize>) -> RequestFundingRates {
    RequestFundingRates::new(
        instrument_id,
        None,
        None,
        limit.and_then(NonZeroUsize::new),
        Some(*DERIVE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn request_bars(bar_type: BarType, limit: Option<usize>) -> RequestBars {
    RequestBars::new(
        bar_type,
        None,
        None,
        limit.and_then(NonZeroUsize::new),
        Some(*DERIVE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn request_bars_window(
    bar_type: BarType,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    limit: Option<usize>,
) -> RequestBars {
    RequestBars::new(
        bar_type,
        start,
        end,
        limit.and_then(NonZeroUsize::new),
        Some(*DERIVE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn request_option_chain_reference_price(
    instrument_id: InstrumentId,
) -> RequestOptionChainReferencePrice {
    RequestOptionChainReferencePrice::new(
        OptionSeriesId::new_derived(
            *DERIVE_VENUE,
            Ustr::from("ETH"),
            Ustr::from("USDC"),
            UnixNanos::from(1),
        ),
        instrument_id,
        Some(*DERIVE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

async fn recv_response(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> DataResponse {
    recv_response_within(rx, Duration::from_secs(5)).await
}

async fn recv_response_within(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    within: Duration,
) -> DataResponse {
    let deadline = tokio::time::Instant::now() + within;
    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("timeout waiting for response event")
            .expect("data event channel closed");

        if let DataEvent::Response(response) = event {
            return response;
        }
    }
}

fn page_trade(trade_id: &str) -> Value {
    page_trade_at(trade_id, 1_700_000_000_000)
}

fn page_trade_at(trade_id: &str, timestamp: i64) -> Value {
    json!({
        "direction": "buy",
        "index_price": "3500",
        "instrument_name": "ETH-PERP",
        "liquidity_role": "taker",
        "mark_price": "3500",
        "realized_pnl": "0",
        "subaccount_id": 1,
        "timestamp": timestamp,
        "trade_amount": "0.25",
        "trade_fee": "0.01",
        "trade_id": trade_id,
        "trade_price": "3500",
        "tx_hash": "0xhash",
        "batch_status": "Settled",
        "wallet": "0xwallet"
    })
}

fn trade_page(num_pages: usize, count: usize, id_prefix: &str) -> Value {
    let trades: Vec<Value> = (0..count)
        .map(|i| page_trade(&format!("{id_prefix}-{i}")))
        .collect();
    json!({
        "trades": trades,
        "pagination": {"count": (num_pages * count) as i64, "num_pages": num_pages as i64},
    })
}

async fn connect_with_eth_currency(rest_addr: SocketAddr, ws_addr: SocketAddr) -> DeriveDataClient {
    let mut cfg = config(rest_addr, ws_addr);
    cfg.currencies = vec!["ETH".to_string()];
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    client.connect().await.unwrap();
    client
}

#[rstest]
#[tokio::test]
async fn test_ws_trades_emit_direction_as_aggressor_side() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let channel = "trades.perp.ETH";
    let mut notification = subscription_notification(channel).unwrap();
    let row = notification["params"]["data"][0].clone();
    let mut buy = row.clone();
    buy["direction"] = json!("buy");
    buy["trade_id"] = json!("perp-trade-buy");
    let mut sell = row;
    sell["direction"] = json!("sell");
    sell["trade_id"] = json!("perp-trade-sell");
    notification["params"]["data"] = json!([buy, sell]);
    ws_state
        .subscription_notifications
        .lock()
        .await
        .insert(channel.to_string(), vec![notification]);
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    while rx.try_recv().is_ok() {}

    client
        .subscribe_trades(subscribe_trades(instrument_id))
        .unwrap();
    wait_for_subscribe(&ws_state, channel).await;

    match recv_data(&mut rx).await {
        Data::Trade(trade) => {
            assert_eq!(trade.instrument_id, instrument_id);
            assert_eq!(trade.aggressor_side, AggressorSide::Buy);
            assert_eq!(trade.trade_id, TradeId::from("perp-trade-buy"));
            assert_eq!(trade.price, Price::from("3500.00"));
            assert_eq!(trade.size, Quantity::from("1.000"));
        }
        other => panic!("expected trade data, was {other:?}"),
    }

    match recv_data(&mut rx).await {
        Data::Trade(trade) => {
            assert_eq!(trade.instrument_id, instrument_id);
            assert_eq!(trade.aggressor_side, AggressorSide::Sell);
            assert_eq!(trade.trade_id, TradeId::from("perp-trade-sell"));
        }
        other => panic!("expected trade data, was {other:?}"),
    }

    client
        .unsubscribe_trades(&unsubscribe_trades(instrument_id))
        .unwrap();
    wait_for_unsubscribe(&ws_state, channel).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::buy("buy")]
#[case::sell("sell")]
#[tokio::test]
async fn test_ws_trades_preserve_unknown_aggressor(#[case] direction: &str) {
    let ws_state = WsState::default();
    let channel = "trades.perp.ETH";
    let mut notification = subscription_notification(channel).unwrap();
    let mut row = load_json("perps/http_public_trade_eth_unknown_role.json");
    row["direction"] = json!(direction);
    notification["params"]["data"] = json!([row]);
    ws_state
        .subscription_notifications
        .lock()
        .await
        .insert(channel.to_string(), vec![notification]);
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    while rx.try_recv().is_ok() {}

    let before = get_atomic_clock_realtime().get_time_ns();

    client
        .subscribe_trades(subscribe_trades(instrument_id))
        .unwrap();

    let Data::Trade(tick) = recv_data(&mut rx).await else {
        panic!("expected trade data");
    };

    let after = get_atomic_clock_realtime().get_time_ns();
    client.disconnect().await.unwrap();

    assert_eq!(tick.instrument_id, instrument_id);
    assert_eq!(tick.price, Price::from("3499.00"));
    assert_eq!(tick.size, Quantity::from("0.500"));
    assert_eq!(tick.aggressor_side, AggressorSide::NoAggressor);
    assert_eq!(tick.trade_id, TradeId::from("trade-1"));
    assert_eq!(tick.ts_event, UnixNanos::from(1_700_000_000_000_000_000));
    assert!((before..=after).contains(&tick.ts_init));
}

#[rstest]
#[case::buy("buy")]
#[case::sell("sell")]
#[tokio::test]
async fn test_request_trades_preserves_unknown_aggressor(#[case] direction: &str) {
    let rest_state = RestState::default();
    let mut row = load_json("perps/http_public_trade_eth_unknown_role.json");
    row["direction"] = json!(direction);
    *rest_state.trade_history_pages.lock().await = vec![json!({
        "trades": [row],
        "pagination": {"count": 1, "num_pages": 1},
    })];
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    client
        .request_trades(request_trades(instrument_id, None))
        .unwrap();

    let DataResponse::Trades(trades) = recv_response(&mut rx).await else {
        panic!("expected trades response");
    };

    client.disconnect().await.unwrap();

    assert_eq!(trades.data.len(), 1);
    let tick = &trades.data[0];
    assert_eq!(tick.instrument_id, instrument_id);
    assert_eq!(tick.price, Price::from("3499.00"));
    assert_eq!(tick.size, Quantity::from("0.500"));
    assert_eq!(tick.aggressor_side, AggressorSide::NoAggressor);
    assert_eq!(tick.trade_id, TradeId::from("trade-1"));
    assert_eq!(tick.ts_event, UnixNanos::from(1_700_000_000_000_000_000));
    assert_eq!(tick.ts_init, tick.ts_event);
}

#[rstest]
#[tokio::test]
#[ignore = "requires Derive public testnet network access"]
async fn test_request_trades_testnet() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let cfg = DeriveDataClientConfig {
        environment: DeriveEnvironment::Testnet,
        currencies: vec!["ETH".to_string()],
        ..Default::default()
    };

    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    let validation = async {
        client.connect().await.unwrap();
        let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
        let instrument = client.instruments.get_cloned(&instrument_id).unwrap();
        let request = request_trades(instrument_id, Some(10));
        let request_id = request.request_id;
        let before = get_atomic_clock_realtime().get_time_ns();
        client.request_trades(request).unwrap();

        let DataResponse::Trades(response) =
            recv_response_within(&mut rx, Duration::from_secs(30)).await
        else {
            panic!("expected testnet trades response");
        };

        let after = get_atomic_clock_realtime().get_time_ns();

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.client_id, *DERIVE_CLIENT_ID);
        assert_eq!(response.instrument_ids, vec![instrument_id]);
        assert!(!response.data.is_empty());
        assert!(response.data.len() <= 10);
        assert!((before..=after).contains(&response.ts_init));
        let mut ids = HashSet::new();

        for tick in response.data.iter() {
            assert_eq!(tick.instrument_id, instrument_id);
            assert_eq!(tick.price.precision, instrument.price_precision());
            assert_eq!(tick.size.precision, instrument.size_precision());
            assert_eq!(tick.ts_init, tick.ts_event);
            assert!(ids.insert(tick.trade_id));
        }

        assert!(
            response
                .data
                .windows(2)
                .all(|pair| pair[0].ts_event <= pair[1].ts_event)
        );
        println!(
            "Derive testnet: validated {} historical ETH-PERP trades through the data client",
            response.data.len()
        );
    };

    let result = tokio::time::timeout(Duration::from_secs(90), validation).await;
    client.disconnect().await.unwrap();
    result.expect("testnet trade validation exceeds 90 seconds");
}

#[rstest]
#[case::foreign_only(false)]
#[case::mixed_paginated(true)]
#[tokio::test]
async fn test_request_trades_rejects_foreign_instrument_and_recovers(#[case] mixed: bool) {
    let rest_state = RestState::default();
    let mut definitions = load_json("perps/http_get_instruments_eth.json");
    let mut foreign_definition = definitions["result"][0].clone();
    foreign_definition["instrument_name"] = json!("BTC-PERP");
    foreign_definition["base_currency"] = json!("BTC");
    foreign_definition["tick_size"] = json!("0.1");
    foreign_definition["amount_step"] = json!("0.0001");
    definitions["result"]
        .as_array_mut()
        .unwrap()
        .push(foreign_definition);
    *rest_state.instruments_response.lock().await = Some(definitions);

    let mut foreign = page_trade("foreign");
    foreign["instrument_name"] = json!("BTC-PERP");
    foreign["trade_price"] = json!("65000.1");
    foreign["trade_amount"] = json!("0.1234");

    *rest_state.trade_history_pages.lock().await = if mixed {
        vec![
            json!({
                "trades": [page_trade("first")],
                "pagination": {"count": 3, "num_pages": 2},
            }),
            json!({
                "trades": [page_trade("second"), foreign],
                "pagination": {"count": 3, "num_pages": 2},
            }),
        ]
    } else {
        vec![json!({
            "trades": [foreign],
            "pagination": {"count": 1, "num_pages": 1},
        })]
    };

    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let requested = client.instruments.get_cloned(&instrument_id).unwrap();
    let foreign = client
        .instruments
        .get_cloned(&InstrumentId::from("BTC-PERP.DERIVE"))
        .unwrap();
    assert_eq!(
        (requested.price_precision(), requested.size_precision()),
        (2, 3)
    );
    assert_eq!(
        (foreign.price_precision(), foreign.size_precision()),
        (1, 4)
    );

    client
        .request_trades(request_trades(instrument_id, None))
        .unwrap();
    wait_until_async(
        || async { client.pending_tasks.all_finished() },
        Duration::from_secs(5),
    )
    .await;

    while let Ok(event) = rx.try_recv() {
        assert!(!matches!(
            event,
            DataEvent::Response(DataResponse::Trades(_))
        ));
    }

    let calls = rest_state.trade_history_calls().await;
    assert_eq!(calls.len(), if mixed { 2 } else { 1 });

    let error = client
        .http_client
        .get_trade_history("ETH-PERP", None, None, if mixed { 2 } else { 1 }, 10)
        .await
        .unwrap_err();

    let DeriveHttpError::Decode(message) = error else {
        panic!("expected trade history identity decode error");
    };

    assert_eq!(
        message,
        "trade history response identity mismatch: requested ETH-PERP, received BTC-PERP"
    );

    let mut newest = page_trade_at("newest", 1_700_000_000_300);
    newest["direction"] = json!("sell");
    newest["trade_price"] = json!("3501.23");
    newest["trade_amount"] = json!("0.456");
    *rest_state.trade_history_pages.lock().await = vec![
        json!({
            "trades": [newest, page_trade_at("duplicate", 1_700_000_000_200)],
            "pagination": {"count": 5, "num_pages": 2},
        }),
        json!({
            "trades": [
                page_trade_at("duplicate", 1_700_000_000_200),
                page_trade_at("older", 1_700_000_000_100),
                page_trade("oldest"),
            ],
            "pagination": {"count": 5, "num_pages": 2},
        }),
    ];
    let mut request = request_trades(instrument_id, Some(3));
    request.client_id = Some(ClientId::from("RECOVERY"));
    request.params = Some(params(&[
        ("source", json!("recovered")),
        ("sequence", json!(17)),
    ]));
    let request_id = request.request_id;
    let request_params = request.params.clone();
    let before = get_atomic_clock_realtime().get_time_ns();
    client.request_trades(request).unwrap();

    let DataResponse::Trades(response) = recv_response(&mut rx).await else {
        panic!("expected recovered trades response");
    };

    let after = get_atomic_clock_realtime().get_time_ns();
    client.disconnect().await.unwrap();

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, ClientId::from("RECOVERY"));
    assert_eq!(response.instrument_ids, vec![instrument_id]);
    assert_eq!(response.start, None);
    assert_eq!(response.end, None);
    assert_eq!(response.params, request_params);
    assert!((before..=after).contains(&response.ts_init));
    assert_eq!(response.data.len(), 3);

    for (tick, id, timestamp, price, size, side) in [
        (
            &response.data[0],
            "older",
            1_700_000_000_100_000_000,
            "3500.00",
            "0.250",
            AggressorSide::Buy,
        ),
        (
            &response.data[1],
            "duplicate",
            1_700_000_000_200_000_000,
            "3500.00",
            "0.250",
            AggressorSide::Buy,
        ),
        (
            &response.data[2],
            "newest",
            1_700_000_000_300_000_000,
            "3501.23",
            "0.456",
            AggressorSide::Sell,
        ),
    ] {
        assert_eq!(tick.instrument_id, instrument_id);
        assert_eq!(tick.trade_id, TradeId::from(id));
        assert_eq!(tick.price, Price::from(price));
        assert_eq!(tick.price.precision, 2);
        assert_eq!(tick.size, Quantity::from(size));
        assert_eq!(tick.size.precision, 3);
        assert_eq!(tick.aggressor_side, side);
        assert_eq!(tick.ts_event, UnixNanos::from(timestamp));
        assert_eq!(tick.ts_init, tick.ts_event);
    }
}

#[rstest]
#[tokio::test]
async fn test_request_trades_continues_after_invalid_id_across_pages() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_pages.lock().await = vec![
        json!({
            "trades": [
                page_trade("1234567890123456789012345678901234567"),
                page_trade_at("valid-first", 1_700_000_000_001),
            ],
            "pagination": {"count": 3, "num_pages": 2},
        }),
        json!({
            "trades": [page_trade_at("valid-next", 1_700_000_000_002)],
            "pagination": {"count": 3, "num_pages": 2},
        }),
    ];
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client
        .request_trades(request_trades(InstrumentId::from("ETH-PERP.DERIVE"), None))
        .unwrap();

    let DataResponse::Trades(response) = recv_response(&mut rx).await else {
        panic!("expected trades response");
    };

    assert_eq!(response.data.len(), 2);

    for (trade, id, timestamp) in [
        (&response.data[0], "valid-first", 1_700_000_000_001_000_000),
        (&response.data[1], "valid-next", 1_700_000_000_002_000_000),
    ] {
        assert_eq!(trade.instrument_id, InstrumentId::from("ETH-PERP.DERIVE"));
        assert_eq!(trade.trade_id.to_string(), id);
        assert_eq!(trade.price, Price::from("3500.00"));
        assert_eq!(trade.size, Quantity::from("0.250"));
        assert_eq!(trade.aggressor_side, AggressorSide::Buy);
        assert_eq!(trade.ts_event, UnixNanos::from(timestamp));
    }

    let calls = rest_state.trade_history_calls().await;
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0]["page"], json!(1));
    assert_eq!(calls[1]["page"], json!(2));
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::inclusive(Some(1_000_000), Some(3_000_000), None, &[1, 2, 3])]
#[case::submillisecond_start(Some(500_000), Some(3_000_000), None, &[1, 2, 3])]
#[case::submillisecond_end(Some(1_000_000), Some(2_500_000), None, &[1, 2])]
#[case::start_only(Some(1_500_000), None, None, &[2, 3, 4])]
#[case::end_only(None, Some(2_500_000), None, &[0, 1, 2])]
#[case::empty(Some(1_100_000), Some(1_900_000), None, &[])]
#[case::limited(Some(500_000), Some(2_500_000), Some(2), &[1, 2])]
#[case::limited_overflow(Some(500_000), Some(3_500_000), Some(2), &[2, 3])]
#[tokio::test]
async fn test_request_trades_filters_original_time_bounds(
    #[case] start_offset: Option<i64>,
    #[case] end_offset: Option<i64>,
    #[case] limit: Option<usize>,
    #[case] expected_offsets: &[i64],
) {
    let base_ms = 1_700_000_000_000;
    let base_ns = base_ms * 1_000_000;
    let start = start_offset
        .map(|offset| Timestamp::from_nanosecond(i128::from(base_ns + offset)).unwrap());
    let end =
        end_offset.map(|offset| Timestamp::from_nanosecond(i128::from(base_ns + offset)).unwrap());
    let rest_state = RestState::default();
    *rest_state.trade_history_pages.lock().await = vec![
        json!({
            "trades": [page_trade_at("trade-4", base_ms + 4), page_trade_at("trade-3", base_ms + 3)],
            "pagination": {"count": 6, "num_pages": 3},
        }),
        json!({
            "trades": [
                page_trade_at("trade-2", base_ms + 2),
                page_trade_at("trade-2", base_ms + 2),
                page_trade_at("trade-1", base_ms + 1),
            ],
            "pagination": {"count": 6, "num_pages": 3},
        }),
        json!({
            "trades": [page_trade_at("trade-0", base_ms)],
            "pagination": {"count": 6, "num_pages": 3},
        }),
    ];
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_id = ClientId::from("HISTORY");
    let request_id = UUID4::new();
    let params = params(&[("source", json!("history-window")), ("sequence", json!(17))]);
    let before = get_atomic_clock_realtime().get_time_ns();

    let request = RequestTrades::new(
        instrument_id,
        start,
        end,
        limit.and_then(NonZeroUsize::new),
        Some(client_id),
        request_id,
        before,
        Some(params.clone()),
    );

    client.request_trades(request).unwrap();

    let DataResponse::Trades(response) = recv_response(&mut rx).await else {
        panic!("expected trades response");
    };

    let after = get_atomic_clock_realtime().get_time_ns();
    let calls = rest_state.trade_history_calls().await;

    let next = request_trades(instrument_id, Some(1));
    let next_id = next.request_id;
    client.request_trades(next).unwrap();

    let DataResponse::Trades(next_response) = recv_response(&mut rx).await else {
        panic!("expected subsequent trades response");
    };

    client.disconnect().await.unwrap();

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_ids, vec![instrument_id]);
    assert_eq!(
        response.start,
        start_offset.map(|offset| UnixNanos::from((base_ns + offset) as u64))
    );
    assert_eq!(
        response.end,
        end_offset.map(|offset| UnixNanos::from((base_ns + offset) as u64))
    );
    assert_eq!(response.params, Some(params));
    assert!((before..=after).contains(&response.ts_init));
    assert_eq!(response.data.len(), expected_offsets.len());

    for (event, &offset) in response.data.iter().zip(expected_offsets) {
        assert_eq!(event.instrument_id, instrument_id);
        assert_eq!(
            event.trade_id,
            TradeId::from(format!("trade-{offset}").as_str())
        );
        assert_eq!(event.price, Price::from("3500.00"));
        assert_eq!(event.size, Quantity::from("0.250"));
        assert_eq!(event.aggressor_side, AggressorSide::Buy);
        assert_eq!(
            event.ts_event,
            UnixNanos::from((base_ns + offset * 1_000_000) as u64)
        );
        assert_eq!(event.ts_init, event.ts_event);
    }

    let expected_pages = if limit.is_some() { 2 } else { 3 };
    assert_eq!(calls.len(), expected_pages);

    for (index, call) in calls.iter().enumerate() {
        assert_eq!(call["instrument_name"], "ETH-PERP");
        assert_eq!(
            call["from_timestamp"],
            json!(start.map(|dt| dt.as_millisecond()))
        );
        assert_eq!(call["to_timestamp"], calls[0]["to_timestamp"]);

        if let Some(end) = end {
            assert_eq!(call["to_timestamp"], json!(end.as_millisecond()));
        }

        assert_eq!(call["page"], json!(index + 1));
        assert_eq!(
            call["page_size"],
            json!(limit.unwrap_or(DERIVE_TRADES_PAGE_SIZE as usize))
        );
    }

    assert_eq!(next_response.correlation_id, next_id);
    assert_eq!(next_response.client_id, *DERIVE_CLIENT_ID);
    assert_eq!(next_response.start, None);
    assert_eq!(next_response.end, None);
    assert_eq!(next_response.params, None);
    assert_eq!(next_response.data.len(), 1);
    assert_eq!(
        next_response.data[0].ts_event,
        UnixNanos::from((base_ns + 4_000_000) as u64)
    );

    // Rows carry their own time, so the data engine's trim keeps them
    let mut trimmed = DataResponse::Trades(response);
    trimmed.trim_to_bounds();
    assert_eq!(trimmed.record_count(), Some(expected_offsets.len()));
}

#[rstest]
#[tokio::test]
async fn test_request_trades_paginates_with_constant_page_size() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_pages.lock().await = vec![
        trade_page(3, 10, "p1"),
        trade_page(3, 10, "p2"),
        trade_page(3, 10, "p3"),
    ];
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client
        .request_trades(request_trades(
            InstrumentId::from("ETH-PERP.DERIVE"),
            Some(25),
        ))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Trades(trades) = response else {
        panic!("expected trades response");
    };

    assert_eq!(trades.data.len(), 25);

    let calls = rest_state.trade_history_calls().await;
    assert_eq!(calls.len(), 3, "must walk all three pages to reach 25");

    let pages: Vec<u64> = calls
        .iter()
        .map(|body| body.get("page").and_then(Value::as_u64).unwrap())
        .collect();
    assert_eq!(pages, vec![1, 2, 3]);

    let page_sizes: Vec<u64> = calls
        .iter()
        .map(|body| body.get("page_size").and_then(Value::as_u64).unwrap())
        .collect();
    assert!(
        page_sizes.windows(2).all(|w| w[0] == w[1]),
        "page_size must be constant across paginated calls, was {page_sizes:?}",
    );
    assert_eq!(page_sizes[0], 25, "page_size should equal capped limit");
}

#[rstest]
#[case::short_history(2, 5)]
#[case::long_history(2_000, 6_000)]
#[tokio::test]
async fn test_request_trades_returns_newest_unique_records_in_chronological_order(
    #[case] num_pages: u32,
    #[case] count: i64,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_pages.lock().await = vec![
        json!({
            "trades": [
                page_trade_at("newest", 1_700_000_000_300),
                page_trade_at("duplicate", 1_700_000_000_200),
                page_trade_at("duplicate", 1_700_000_000_200),
            ],
            "pagination": {"count": count, "num_pages": num_pages},
        }),
        json!({
            "trades": [
                page_trade_at("duplicate", 1_700_000_000_200),
                page_trade_at("older", 1_700_000_000_100),
                page_trade_at("oldest", 1_700_000_000_000),
            ],
            "pagination": {"count": count + 1, "num_pages": num_pages},
        }),
    ];
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client
        .request_trades(request_trades(
            InstrumentId::from("ETH-PERP.DERIVE"),
            Some(3),
        ))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Trades(trades) = response else {
        panic!("expected trades response");
    };

    let trade_ids: Vec<&str> = trades
        .data
        .iter()
        .map(|trade| trade.trade_id.as_str())
        .collect();
    let calls = rest_state.trade_history_calls().await;
    let to_timestamps: Vec<i64> = calls
        .iter()
        .map(|body| body["to_timestamp"].as_i64().expect("to_timestamp"))
        .collect();

    assert_eq!(trade_ids, vec!["older", "duplicate", "newest"]);
    assert_eq!(calls.len(), 2, "duplicates must not count toward the limit");
    assert!(
        to_timestamps
            .windows(2)
            .all(|window| window[0] == window[1]),
        "pagination must use one fixed end bound: {to_timestamps:?}",
    );
}

#[rstest]
#[tokio::test]
async fn test_request_trades_normalizes_paired_maker_first_rows_to_single_taker_tick() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_pages.lock().await = vec![load_json(
        "perps/http_public_trades_result_eth_paired_maker_first.json",
    )];
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client
        .request_trades(request_trades(InstrumentId::from("ETH-PERP.DERIVE"), None))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Trades(trades) = response else {
        panic!("expected trades response");
    };

    assert_eq!(trades.data.len(), 1, "paired rows must emit one tick");
    let tick = &trades.data[0];
    assert_eq!(tick.aggressor_side, AggressorSide::Buy);
    assert_eq!(tick.trade_id, TradeId::from("pub-pair-1"));
    assert_eq!(tick.price, Price::from("3500.00"));
    assert_eq!(tick.size, Quantity::from("0.250"));
    assert_eq!(tick.ts_event, UnixNanos::from(1_700_000_000_000_000_000));
}

#[rstest]
#[tokio::test]
async fn test_request_trades_normalizes_paired_taker_first_rows_to_identical_tick() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_pages.lock().await = vec![load_json(
        "perps/http_public_trades_result_eth_paired_taker_first.json",
    )];
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client
        .request_trades(request_trades(InstrumentId::from("ETH-PERP.DERIVE"), None))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Trades(trades) = response else {
        panic!("expected trades response");
    };

    assert_eq!(trades.data.len(), 1, "paired rows must emit one tick");
    let tick = &trades.data[0];
    assert_eq!(tick.aggressor_side, AggressorSide::Buy);
    assert_eq!(tick.trade_id, TradeId::from("pub-pair-1"));
    assert_eq!(tick.price, Price::from("3500.00"));
    assert_eq!(tick.size, Quantity::from("0.250"));
    assert_eq!(tick.ts_event, UnixNanos::from(1_700_000_000_000_000_000));
}

#[rstest]
#[tokio::test]
async fn test_request_trades_terminates_on_num_pages() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_pages.lock().await = vec![trade_page(1, 5, "single")];
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client
        .request_trades(request_trades(InstrumentId::from("ETH-PERP.DERIVE"), None))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Trades(trades) = response else {
        panic!("expected trades response");
    };

    assert_eq!(trades.data.len(), 5);
    assert_eq!(rest_state.trade_history_calls().await.len(), 1);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_terminates_on_empty_page() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    // Declare 5 pages but page 2 returns empty. Loop must break without panicking
    // and emit the page-1 trades.
    *rest_state.trade_history_pages.lock().await = vec![
        trade_page(5, 4, "p1"),
        json!({"trades": [], "pagination": {"count": 4, "num_pages": 5}}),
    ];
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client
        .request_trades(request_trades(InstrumentId::from("ETH-PERP.DERIVE"), None))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Trades(trades) = response else {
        panic!("expected trades response");
    };

    assert_eq!(trades.data.len(), 4);
    assert_eq!(rest_state.trade_history_calls().await.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_request_trades_returns_err_for_missing_instrument() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();

    let err = client
        .request_trades(request_trades(InstrumentId::from("ETH-PERP.DERIVE"), None))
        .expect_err("must reject missing instrument");
    assert!(err.to_string().contains("not found in cache"), "{err}",);
}

#[rstest]
#[case::mark("M")]
#[case::index("I")]
#[tokio::test]
async fn test_required_ticker_decimals_reject_and_recover(
    #[case] field: &str,
    #[values(Value::Null, json!(""))] invalid: Value,
    #[values(false, true)] full: bool,
) {
    let ws_state = WsState::default();
    let channel = "ticker_slim.ETH-PERP.1000";
    let mut valid = subscription_notification(channel).unwrap();
    if full {
        valid["params"]["data"]["instrument_ticker"] = load_json("perps/ws_ticker_eth.json");
    }

    valid["params"]["data"]["timestamp"] = json!(1_700_000_000_123_i64);
    let ticker = &mut valid["params"]["data"]["instrument_ticker"];
    ticker[if full { "mark_price" } else { "M" }] = json!("3500.12");
    ticker[if full { "index_price" } else { "I" }] = json!("3499.34");
    let mut malformed = valid.clone();

    let key = match (full, field) {
        (true, "M") => "mark_price",
        (true, _) => "index_price",
        (false, field) => field,
    };

    malformed["params"]["data"]["instrument_ticker"][key] = invalid;
    ws_state
        .subscription_notifications
        .lock()
        .await
        .insert(channel.to_string(), vec![json!([malformed, valid])]);
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;

    while rx.try_recv().is_ok() {}
    let id = InstrumentId::from("ETH-PERP.DERIVE");
    let before = get_atomic_clock_realtime().get_time_ns();
    client
        .subscribe_mark_prices(SubscribeMarkPrices::new(
            id,
            Some(*DERIVE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_index_prices(SubscribeIndexPrices::new(
            id,
            Some(*DERIVE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    let first = recv_data(&mut rx).await;
    let second = recv_data(&mut rx).await;
    let after = get_atomic_clock_realtime().get_time_ns();
    client.disconnect().await.unwrap();

    let (mark, index) = match (first, second) {
        (Data::MarkPrice(mark), Data::IndexPrice(index)) => (mark, index),
        (Data::IndexPrice(index), Data::MarkPrice(mark)) => (mark, index),
        other => panic!("expected mark and index updates, was {other:?}"),
    };

    assert_eq!(mark.instrument_id, id);
    assert_eq!(index.instrument_id, id);
    assert_eq!(mark.value, Price::from("3500.12"));
    assert_eq!(index.value, Price::from("3499.34"));
    assert_eq!(mark.value.precision, 2);
    assert_eq!(index.value.precision, 2);
    assert_eq!(mark.ts_event, UnixNanos::from(1_700_000_000_123_000_000));
    assert_eq!(index.ts_event, mark.ts_event);
    assert_eq!(index.ts_init, mark.ts_init);
    assert!((before..=after).contains(&mark.ts_init));
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[case("open_price")]
#[case("high_price")]
#[case("low_price")]
#[case("close_price")]
#[case("volume_usd")]
#[case("volume_contracts")]
#[tokio::test]
async fn test_required_candle_decimals_reject_and_recover(
    #[case] field: &str,
    #[values(Value::Null, json!(""))] invalid: Value,
) {
    let rest_state = RestState::default();
    let valid = load_json("perps/http_public_candles_eth.json");
    let mut malformed = valid.clone();
    malformed[0][field] = invalid;
    *rest_state.candles_response.lock().await = malformed;
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;

    while rx.try_recv().is_ok() {}
    let bar_type = BarType::from("ETH-PERP.DERIVE-15-MINUTE-LAST-EXTERNAL");
    client.request_bars(request_bars(bar_type, None)).unwrap();
    wait_until_async(
        || async { rest_state.candles_calls.lock().await.len() == 1 },
        Duration::from_secs(5),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err()
    );
    *rest_state.candles_response.lock().await = valid;
    let request = request_bars(bar_type, None);
    let request_id = request.request_id;
    client.request_bars(request).unwrap();

    let DataResponse::Bars(response) = recv_response(&mut rx).await else {
        panic!("expected recovered bars");
    };

    client.disconnect().await.unwrap();

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *DERIVE_CLIENT_ID);
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(response.data.len(), 3);
    let bar = &response.data[0];
    assert_eq!(bar.bar_type, bar_type);
    assert_eq!(bar.open, Price::from("3500.00"));
    assert_eq!(bar.high, Price::from("3501.50"));
    assert_eq!(bar.low, Price::from("3499.00"));
    assert_eq!(bar.close, Price::from("3501.00"));
    assert_eq!(bar.volume, Quantity::from("3.527"));
    assert_eq!(
        [
            bar.open.precision,
            bar.high.precision,
            bar.low.precision,
            bar.close.precision
        ],
        [2; 4]
    );
    assert_eq!(bar.volume.precision, 3);
    assert_eq!(bar.ts_event, UnixNanos::from(1_700_000_900_000_000_000));
    assert_eq!(bar.ts_init, bar.ts_event);
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_required_funding_decimal_rejects_and_recovers(
    #[values(Value::Null, json!(""))] invalid: Value,
) {
    let rest_state = RestState::default();
    let valid = load_json("perps/http_public_funding_rate_history_eth.json");
    let mut malformed = valid.clone();
    malformed["funding_rate_history"][0]["funding_rate"] = invalid;
    *rest_state.funding_rate_history_response.lock().await = malformed;
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;

    while rx.try_recv().is_ok() {}
    let id = InstrumentId::from("ETH-PERP.DERIVE");
    client
        .request_funding_rates(request_funding_rates(id, None))
        .unwrap();
    wait_until_async(
        || async { rest_state.funding_rate_history_calls.lock().await.len() == 1 },
        Duration::from_secs(5),
    )
    .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), rx.recv())
            .await
            .is_err()
    );
    *rest_state.funding_rate_history_response.lock().await = valid;
    let request = request_funding_rates(id, None);
    let request_id = request.request_id;
    client.request_funding_rates(request).unwrap();

    let DataResponse::FundingRates(response) = recv_response(&mut rx).await else {
        panic!("expected recovered funding rates");
    };

    client.disconnect().await.unwrap();

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *DERIVE_CLIENT_ID);
    assert_eq!(response.instrument_id, id);
    assert_eq!(response.data.len(), 3);
    let rate = &response.data[0];
    assert_eq!(rate.instrument_id, id);
    assert_eq!(rate.rate, rust_decimal_macros::dec!(0.00012));
    assert_eq!(rate.interval, None);
    assert_eq!(rate.next_funding_ns, None);
    assert_eq!(rate.ts_event, UnixNanos::from(1_700_000_000_000_000_000));
    assert_eq!(rate.ts_init, rate.ts_event);
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_emits_response_with_records() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.funding_rate_history_response.lock().await =
        load_json("perps/http_public_funding_rate_history_eth.json");
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client
        .request_funding_rates(request_funding_rates(
            InstrumentId::from("ETH-PERP.DERIVE"),
            None,
        ))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::FundingRates(rates) = response else {
        panic!("expected funding rates response");
    };

    assert_eq!(rates.data.len(), 3);
    assert_eq!(rates.data[0].rate.to_string(), "0.00012");
    assert_eq!(
        rates.data[0].ts_event,
        UnixNanos::from(1_700_000_000_000_000_000)
    );
    assert_eq!(rates.data[2].rate.to_string(), "0.00011");
    assert_eq!(
        rates.data[2].ts_event,
        UnixNanos::from(1_700_007_200_000_000_000)
    );

    let calls = rest_state.funding_rate_history_calls().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["instrument_name"], "ETH-PERP");
}

#[rstest]
#[case::inclusive(Some(1_000_000), Some(3_000_000), None, &[1, 2, 3])]
#[case::submillisecond_start(Some(500_000), Some(3_000_000), None, &[1, 2, 3])]
#[case::submillisecond_end(Some(1_000_000), Some(2_500_000), None, &[1, 2])]
#[case::start_only(Some(1_500_000), None, None, &[2, 3, 4])]
#[case::end_only(None, Some(2_500_000), None, &[0, 1, 2])]
#[case::empty(Some(1_100_000), Some(1_900_000), None, &[])]
#[case::limited(Some(500_000), Some(2_500_000), Some(2), &[1, 2])]
#[case::limited_overflow(Some(500_000), Some(3_500_000), Some(2), &[2, 3])]
#[tokio::test]
async fn test_request_funding_rates_filters_original_time_bounds(
    #[case] start_offset: Option<i64>,
    #[case] end_offset: Option<i64>,
    #[case] limit: Option<usize>,
    #[case] expected_offsets: &[i64],
) {
    let base_ms = 1_700_000_000_000;
    let base_ns = base_ms * 1_000_000;
    let start = start_offset
        .map(|offset| Timestamp::from_nanosecond(i128::from(base_ns + offset)).unwrap());
    let end =
        end_offset.map(|offset| Timestamp::from_nanosecond(i128::from(base_ns + offset)).unwrap());
    let rest_state = RestState::default();

    let rows: Vec<Value> = (0..5)
        .rev()
        .map(|offset| {
            json!({
                "timestamp": base_ms + offset,
                "funding_rate": format!("0.0000{}", offset + 1),
            })
        })
        .collect();

    *rest_state.funding_rate_history_response.lock().await = json!({"funding_rate_history": rows});
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let client_id = ClientId::from("HISTORY");
    let request_id = UUID4::new();
    let params = params(&[("source", json!("history-window")), ("sequence", json!(17))]);
    let before = get_atomic_clock_realtime().get_time_ns();

    let request = RequestFundingRates::new(
        instrument_id,
        start,
        end,
        limit.and_then(NonZeroUsize::new),
        Some(client_id),
        request_id,
        before,
        Some(params.clone()),
    );

    client.request_funding_rates(request).unwrap();

    let DataResponse::FundingRates(response) = recv_response(&mut rx).await else {
        panic!("expected funding_rates response");
    };

    let after = get_atomic_clock_realtime().get_time_ns();
    let calls = rest_state.funding_rate_history_calls().await;

    let next = request_funding_rates(instrument_id, Some(1));
    let next_id = next.request_id;
    client.request_funding_rates(next).unwrap();

    let DataResponse::FundingRates(next_response) = recv_response(&mut rx).await else {
        panic!("expected subsequent funding_rates response");
    };

    client.disconnect().await.unwrap();

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(
        response.start,
        start_offset.map(|offset| UnixNanos::from((base_ns + offset) as u64))
    );
    assert_eq!(
        response.end,
        end_offset.map(|offset| UnixNanos::from((base_ns + offset) as u64))
    );
    assert_eq!(response.params, Some(params));
    assert!((before..=after).contains(&response.ts_init));
    assert_eq!(response.data.len(), expected_offsets.len());

    for (event, &offset) in response.data.iter().zip(expected_offsets) {
        assert_eq!(event.instrument_id, instrument_id);
        assert_eq!(event.rate, rust_decimal::Decimal::new(offset + 1, 5));
        assert_eq!(event.interval, None);
        assert_eq!(event.next_funding_ns, None);
        assert_eq!(
            event.ts_event,
            UnixNanos::from((base_ns + offset * 1_000_000) as u64)
        );
        assert_eq!(event.ts_init, event.ts_event);
    }

    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["instrument_name"], "ETH-PERP");
    assert_eq!(
        calls[0]["start_timestamp"],
        json!(start.map(|dt| dt.as_millisecond()))
    );
    assert_eq!(
        calls[0]["end_timestamp"],
        json!(end.map(|dt| dt.as_millisecond() + 1_000))
    );
    assert_eq!(next_response.correlation_id, next_id);
    assert_eq!(next_response.client_id, *DERIVE_CLIENT_ID);
    assert_eq!(next_response.start, None);
    assert_eq!(next_response.end, None);
    assert_eq!(next_response.params, None);
    assert_eq!(next_response.data.len(), 1);
    assert_eq!(
        next_response.data[0].ts_event,
        UnixNanos::from((base_ns + 4_000_000) as u64)
    );

    // Rows carry their own time, so the data engine's trim keeps them
    let mut trimmed = DataResponse::FundingRates(response);
    trimmed.trim_to_bounds();
    assert_eq!(trimmed.record_count(), Some(expected_offsets.len()));
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_returns_newest_limit_in_chronological_order() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut response = load_json("perps/http_public_funding_rate_history_eth.json");
    response["funding_rate_history"]
        .as_array_mut()
        .unwrap()
        .reverse();
    response["funding_rate_history"]
        .as_array_mut()
        .unwrap()
        .insert(
            0,
            json!({
                "funding_rate": "0.00013",
                "timestamp": -1,
            }),
        );
    *rest_state.funding_rate_history_response.lock().await = response;
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client
        .request_funding_rates(request_funding_rates(
            InstrumentId::from("ETH-PERP.DERIVE"),
            Some(2),
        ))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::FundingRates(rates) = response else {
        panic!("expected funding rates response");
    };

    let timestamps: Vec<UnixNanos> = rates.data.iter().map(|rate| rate.ts_event).collect();

    assert_eq!(
        timestamps,
        vec![
            UnixNanos::from(1_700_003_600_000_000_000),
            UnixNanos::from(1_700_007_200_000_000_000),
        ],
    );
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_returns_err_for_non_perp() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    let err = client
        .request_funding_rates(request_funding_rates(
            InstrumentId::from("ETH-20260627-3500-C.DERIVE"),
            None,
        ))
        .expect_err("must reject non-perp instrument");
    assert!(
        err.to_string()
            .contains("only available for Derive perpetual"),
        "{err}",
    );
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_returns_err_for_missing_instrument() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();

    let err = client
        .request_funding_rates(request_funding_rates(
            InstrumentId::from("ETH-PERP.DERIVE"),
            None,
        ))
        .expect_err("must reject missing instrument");
    assert!(err.to_string().contains("not found in cache"), "{err}",);
}

#[rstest]
#[tokio::test]
async fn test_request_bars_emits_response_with_records() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.candles_response.lock().await = load_json("perps/http_public_candles_eth.json");
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-15-MINUTE-LAST-EXTERNAL");

    client.request_bars(request_bars(bar_type, None)).unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Bars(bars) = response else {
        panic!("expected bars response");
    };

    assert_eq!(bars.bar_type, bar_type);
    assert_eq!(bars.data.len(), 3);
    assert_eq!(bars.data[0].open, Price::from("3500.00"));
    assert_eq!(bars.data[0].high, Price::from("3501.50"));
    assert_eq!(bars.data[0].low, Price::from("3499.00"));
    assert_eq!(bars.data[0].close, Price::from("3501.00"));
    // Volume must match `volume_contracts` (3.527), not `volume_usd` (12345.6)
    assert_eq!(bars.data[0].volume, Quantity::from("3.527"));
    assert_eq!(
        bars.data[0].ts_event,
        UnixNanos::from(1_700_000_900_000_000_000),
    );
    assert_eq!(
        bars.data[2].ts_event,
        UnixNanos::from(1_700_002_700_000_000_000),
    );

    let calls = rest_state.candles_calls().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["instrument_name"], "ETH-PERP");
    // Derive's `period` enum is bucket size in seconds: 15 MINUTE -> 900
    assert_eq!(calls[0]["period"], 900);

    // Default window when start/end are None: end_ts = now, start_ts =
    // end_ts - period * DERIVE_CANDLES_DEFAULT_LIMIT. Pin the span so any
    // mutation of the default_span math is caught.
    let start_ts = calls[0]["start_timestamp"].as_i64().unwrap();
    let end_ts = calls[0]["end_timestamp"].as_i64().unwrap();
    assert!(start_ts < end_ts, "start_ts={start_ts} end_ts={end_ts}");
    assert_eq!(end_ts - start_ts, 900 * 1000);
}

#[rstest]
#[case::implicit_pre_epoch(None, 5_000, 0)]
#[case::implicit_span_overflow(None, usize::MAX / 2, 0)]
#[case::implicit_limit_overflow(None, usize::MAX, 0)]
#[case::explicit_span_overflow(Some(1_698_537_600), usize::MAX / 2, 1_697_932_800)]
#[tokio::test]
async fn test_request_bars_bounds_weekly_lookback(
    #[case] start_secs: Option<i64>,
    #[case] limit: usize,
    #[case] expected_start_secs: i64,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let end_secs = 1_798_329_600;
    rest_state.candles_pages.lock().await.insert(
        end_secs,
        Value::Array(vec![candle_json(1_700_352_000), candle_json(1_700_956_800)]),
    );
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-WEEK-LAST-EXTERNAL");
    let start = start_secs.map(datetime_from_secs);
    let end = datetime_from_secs(end_secs);
    let request = request_bars_window(bar_type, start, Some(end), Some(limit));
    let request_id = request.request_id;
    client.request_bars(request).unwrap();

    let DataResponse::Bars(bars) = recv_response(&mut rx).await else {
        panic!("expected bars response");
    };

    let calls = rest_state.candles_calls().await;
    let timestamps: Vec<_> = bars.data.iter().map(|bar| bar.ts_event).collect();
    assert_eq!(
        calls[0],
        json!({
            "instrument_name": "ETH-PERP",
            "start_timestamp": expected_start_secs,
            "end_timestamp": end_secs,
            "period": 604_800,
        }),
    );
    assert_eq!(bars.correlation_id, request_id);
    assert_eq!(bars.bar_type, bar_type);
    assert_eq!(
        timestamps,
        [
            UnixNanos::from(1_700_956_800_000_000_000),
            UnixNanos::from(1_701_561_600_000_000_000),
        ],
    );
}

#[rstest]
#[tokio::test]
#[ignore = "requires Derive public testnet network access"]
async fn test_request_bars_testnet() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = DeriveDataClientConfig {
        environment: DeriveEnvironment::Testnet,
        currencies: vec![" ETH ".to_string()],
        ..Default::default()
    };

    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();
    let validation = async {
        client.connect().await.unwrap();
        let bar_type = BarType::from("ETH-PERP.DERIVE-1-HOUR-LAST-EXTERNAL");
        let end = Timestamp::now().as_second();
        let request = request_bars_window(
            bar_type,
            Some(datetime_from_secs(end - 86_400)),
            Some(datetime_from_secs(end)),
            Some(2),
        );
        let request_id = request.request_id;
        client.request_bars(request).unwrap();

        let DataResponse::Bars(response) =
            recv_response_within(&mut rx, Duration::from_secs(30)).await
        else {
            panic!("expected testnet bars response");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.client_id, *DERIVE_CLIENT_ID);
        assert_eq!(response.bar_type, bar_type);

        let [earlier, later] = &response.data[..] else {
            panic!("expected two closed testnet bars");
        };

        assert!(earlier.ts_event < later.ts_event);
        assert!(later.ts_event <= response.ts_init);
    };

    let result = tokio::time::timeout(Duration::from_secs(45), validation).await;
    client.disconnect().await.unwrap();
    result.expect("testnet bar validation exceeds 45 seconds");
}

#[rstest]
#[tokio::test]
async fn test_request_bars_excludes_forming_bucket() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let period = 60;
    let now_secs = Timestamp::now().as_second();
    *rest_state.candles_response.lock().await =
        Value::Array(vec![candle_json(now_secs - period), candle_json(now_secs)]);
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-LAST-EXTERNAL");

    client.request_bars(request_bars(bar_type, None)).unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Bars(bars) = response else {
        panic!("expected bars response");
    };

    assert_eq!(bars.data.len(), 1);
    assert_eq!(
        bars.data[0].ts_event,
        UnixNanos::from((now_secs as u64) * 1_000_000_000),
    );
}

async fn request_trimmed_bar_rows(request: RequestBars) -> Vec<(u64, u64)> {
    let rest_state = RestState {
        venue_bounds: true,
        ..Default::default()
    };
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let client = connect_with_eth_currency(rest_addr, ws_addr).await;

    client.request_bars(request).unwrap();

    let mut response = recv_response(&mut rx).await;
    response.trim_to_bounds();

    let DataResponse::Bars(bars) = response else {
        panic!("expected bars response");
    };
    bars.data
        .iter()
        .map(|bar| (bar.ts_event.as_u64(), bar.ts_init.as_u64()))
        .collect()
}

fn close_rows(closes: &[i64]) -> Vec<(u64, u64)> {
    closes
        .iter()
        .map(|secs| *secs as u64 * 1_000_000_000)
        .map(|close| (close, close))
        .collect()
}

#[rstest]
#[case::start_and_end(Some(120), Some(240), None, &[120, 180, 240])]
#[case::start_with_limit(Some(120), Some(240), Some(3), &[120, 180, 240])]
#[case::end_inside_a_bar(None, Some(210), Some(2), &[120, 180])]
#[tokio::test]
async fn test_request_bars_selects_by_close_before_the_limit(
    #[case] start: Option<i64>,
    #[case] end: Option<i64>,
    #[case] limit: Option<usize>,
    #[case] expected: &[i64],
) {
    // A minute boundary, which the cases offset from
    const BASE: i64 = 1_700_000_040;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-LAST-EXTERNAL");
    let request = request_bars_window(
        bar_type,
        start.map(|secs| datetime_from_secs(BASE + secs)),
        end.map(|secs| datetime_from_secs(BASE + secs)),
        limit,
    );

    let rows = request_trimmed_bar_rows(request).await;

    let expected: Vec<i64> = expected.iter().map(|secs| BASE + secs).collect();
    assert_eq!(rows, close_rows(&expected));
}

#[rstest]
#[tokio::test]
async fn test_request_bars_count_only_returns_limit_closed_bars() {
    const DAY: i64 = 86_400;
    let today = Timestamp::now().as_second() / DAY * DAY;
    let rest_state = RestState::default();
    // The bucket of tomorrow stands for the forming one, also when midnight passes during the test
    let buckets = [today - 3 * DAY, today - 2 * DAY, today - DAY, today + DAY];
    *rest_state.candles_response.lock().await =
        Value::Array(buckets.into_iter().map(candle_json).collect());
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-DAY-LAST-EXTERNAL");

    client
        .request_bars(request_bars(bar_type, Some(2)))
        .unwrap();

    let mut response = recv_response(&mut rx).await;
    response.trim_to_bounds();

    let DataResponse::Bars(bars) = response else {
        panic!("expected bars response");
    };
    let rows: Vec<_> = bars
        .data
        .iter()
        .map(|bar| (bar.ts_event.as_u64(), bar.ts_init.as_u64()))
        .collect();
    let calls = rest_state.candles_calls().await;
    assert_eq!(rows, close_rows(&[today - DAY, today]));

    // The window holds more than `limit`, so that a missing candle does not cost an older one
    assert_eq!(calls.len(), 1);
    assert_eq!(
        calls[0]["end_timestamp"].as_i64().unwrap() - calls[0]["start_timestamp"].as_i64().unwrap(),
        1_000 * DAY
    );
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_includes_the_sample_at_end() {
    const HOUR_MS: i64 = 3_600_000;
    let base_ms = 1_700_000_000_000;
    let rest_state = RestState {
        venue_bounds: true,
        ..Default::default()
    };
    let rows: Vec<_> = (0..3)
        .map(|i| json!({"funding_rate": "0.00013", "timestamp": base_ms + i * HOUR_MS}))
        .collect();
    *rest_state.funding_rate_history_response.lock().await = json!({"funding_rate_history": rows});
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let request = RequestFundingRates::new(
        InstrumentId::from("ETH-PERP.DERIVE"),
        Some(Timestamp::from_millisecond(base_ms).unwrap()),
        Some(Timestamp::from_millisecond(base_ms + HOUR_MS).unwrap()),
        None,
        Some(*DERIVE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    client.request_funding_rates(request).unwrap();

    let mut response = recv_response(&mut rx).await;
    response.trim_to_bounds();
    let DataResponse::FundingRates(rates) = response else {
        panic!("expected funding rates response");
    };
    let times: Vec<u64> = rates
        .data
        .iter()
        .map(|rate| rate.ts_init.as_u64())
        .collect();
    assert_eq!(
        times,
        [base_ms, base_ms + HOUR_MS].map(|ms| ms as u64 * 1_000_000)
    );
}

#[rstest]
#[tokio::test]
async fn test_request_bars_honors_limit() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.candles_response.lock().await = load_json("perps/http_public_candles_eth.json");
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-15-MINUTE-LAST-EXTERNAL");

    let end = datetime_from_secs(1_700_002_700);
    client
        .request_bars(request_bars_window(bar_type, None, Some(end), Some(2)))
        .unwrap();

    let mut response = recv_response(&mut rx).await;
    response.trim_to_bounds();

    let DataResponse::Bars(bars) = response else {
        panic!("expected bars response");
    };

    assert_eq!(bars.data.len(), 2);
    assert!(bars.data.iter().all(|bar| bar.ts_init == bar.ts_event));
}

#[rstest]
#[tokio::test]
async fn test_request_bars_returns_err_for_missing_instrument() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-LAST-EXTERNAL");

    let err = client
        .request_bars(request_bars(bar_type, None))
        .expect_err("must reject missing instrument");
    assert!(err.to_string().contains("not found in cache"), "{err}",);
}

#[rstest]
#[tokio::test]
async fn test_request_bars_returns_err_for_non_external_source() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-LAST-INTERNAL");

    let err = client
        .request_bars(request_bars(bar_type, None))
        .expect_err("must reject INTERNAL aggregation source");
    assert!(
        err.to_string().contains("EXTERNAL aggregation source"),
        "{err}",
    );
}

#[rstest]
#[tokio::test]
async fn test_request_bars_returns_err_for_non_last_price_type() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-MID-EXTERNAL");

    let err = client
        .request_bars(request_bars(bar_type, None))
        .expect_err("must reject non-LAST price type");
    assert!(err.to_string().contains("PriceType::Last"), "{err}",);
}

#[rstest]
#[tokio::test]
async fn test_request_bars_returns_err_for_unsupported_spec() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    // Derive's enum tops out at WEEK1; SECOND-aggregated bars are unsupported
    let bar_type = BarType::from("ETH-PERP.DERIVE-30-SECOND-LAST-EXTERNAL");

    let err = client
        .request_bars(request_bars(bar_type, None))
        .expect_err("must reject unsupported bar spec");
    assert!(
        err.to_string().contains("unsupported Derive bar spec"),
        "{err}",
    );
}

#[rstest]
#[tokio::test]
async fn test_request_bars_drops_response_on_rest_error() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    // Configure the mock so `get_candles` returns an Err. The production
    // contract under test is "any REST error must drop the BarsResponse",
    // independent of which DeriveHttpError variant the handler surfaced.
    *rest_state.candles_response.lock().await = json!({
        "id": 1,
        "error": {"code": -32602, "message": "boom"},
    });
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-15-MINUTE-LAST-EXTERNAL");

    client.request_bars(request_bars(bar_type, None)).unwrap();

    // Wait until the REST call lands on the mock so the test is robust
    // against scheduling delays between runtimes.
    {
        let state = rest_state.clone();
        wait_until_async(
            move || {
                let state = state.clone();
                async move { !state.candles_calls.lock().await.is_empty() }
            },
            Duration::from_secs(5),
        )
        .await;
    }

    // After the failed REST call, the handler logs and returns without
    // emitting a BarsResponse. Verify nothing arrives within a window
    // generous enough to survive scheduling delays on slow CI runners.
    let received = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await;
    if let Ok(Some(DataEvent::Response(DataResponse::Bars(_)))) = received {
        panic!("BarsResponse must be dropped when get_candles fails");
    }
}

#[rstest]
#[case::all_valid(false)]
#[case::invalid_earliest(true)]
#[tokio::test]
async fn test_request_bars_walks_multiple_pages_to_start(#[case] invalid_earliest: bool) {
    // Three pages of three 1-minute bars; the mock keys responses by the
    // request's `end_timestamp` so the test fails fast if the backwards-walk
    // math changes (next end_ts must equal earliest_bucket - 1).
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let period: i64 = 60;
    let start_secs: i64 = 1_700_000_000;
    let end_secs: i64 = start_secs + period * 9;
    let mut earliest = candle_json(start_secs + period * 6);
    if invalid_earliest {
        earliest["volume_contracts"] = json!("-1.0");
    }

    {
        let mut pages = rest_state.candles_pages.lock().await;
        pages.insert(
            end_secs,
            Value::Array(vec![
                candle_json(start_secs + period * 8),
                earliest,
                candle_json(start_secs + period * 7),
            ]),
        );
        pages.insert(
            start_secs + period * 6 - 1,
            Value::Array(vec![
                candle_json(start_secs + period * 3),
                candle_json(start_secs + period * 4),
                candle_json(start_secs + period * 5),
            ]),
        );
        pages.insert(
            start_secs + period * 3 - 1,
            Value::Array(vec![
                candle_json(start_secs),
                candle_json(start_secs + period),
                candle_json(start_secs + period * 2),
            ]),
        );
    }

    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-LAST-EXTERNAL");

    client
        .request_bars(request_bars_window(
            bar_type,
            Some(datetime_from_secs(start_secs + period)),
            Some(datetime_from_secs(end_secs)),
            None,
        ))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Bars(bars) = response else {
        panic!("expected bars response");
    };

    let expected_timestamps: Vec<_> = (1..=9)
        .filter(|i| !invalid_earliest || *i != 7)
        .map(|i| UnixNanos::from(((start_secs + period * i) as u64) * 1_000_000_000))
        .collect();
    let timestamps: Vec<_> = bars.data.iter().map(|bar| bar.ts_event).collect();
    assert_eq!(timestamps, expected_timestamps);

    let calls = rest_state.candles_calls().await;
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["end_timestamp"], end_secs);
    assert_eq!(calls[1]["end_timestamp"], start_secs + period * 6 - 1);
    assert_eq!(calls[2]["end_timestamp"], start_secs + period * 3 - 1);
    assert!(
        calls.iter().all(|c| c["start_timestamp"] == start_secs),
        "start_timestamp must remain pinned across pages",
    );
}

#[rstest]
#[tokio::test]
async fn test_request_bars_honors_limit_across_pages() {
    // limit=5 must cap the walk: page 1 yields 3, page 2 yields 3, total
    // 6 >= 5 triggers loop exit, then the leading bar is dropped so only
    // the 5 most recent survive.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let period: i64 = 60;
    let start_secs: i64 = 1_700_000_000;
    let end_secs: i64 = start_secs + period * 9;

    {
        let mut pages = rest_state.candles_pages.lock().await;
        pages.insert(
            end_secs,
            Value::Array(vec![
                candle_json(start_secs + period * 6),
                candle_json(start_secs + period * 7),
                candle_json(start_secs + period * 8),
            ]),
        );
        pages.insert(
            start_secs + period * 6 - 1,
            Value::Array(vec![
                candle_json(start_secs + period * 3),
                candle_json(start_secs + period * 4),
                candle_json(start_secs + period * 5),
            ]),
        );
        pages.insert(
            start_secs + period * 3 - 1,
            Value::Array(vec![
                candle_json(start_secs),
                candle_json(start_secs + period),
                candle_json(start_secs + period * 2),
            ]),
        );
    }

    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-LAST-EXTERNAL");

    client
        .request_bars(request_bars_window(
            bar_type,
            Some(datetime_from_secs(start_secs + period)),
            Some(datetime_from_secs(end_secs)),
            Some(5),
        ))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Bars(bars) = response else {
        panic!("expected bars response");
    };

    assert_eq!(bars.data.len(), 5);
    // Most recent 5 bars survive after dropping the oldest from page 2.
    assert_eq!(
        bars.data[0].ts_event,
        UnixNanos::from(((start_secs + period * 5) as u64) * 1_000_000_000),
    );
    assert_eq!(
        bars.data[4].ts_event,
        UnixNanos::from(((start_secs + period * 9) as u64) * 1_000_000_000),
    );

    let calls = rest_state.candles_calls().await;
    assert_eq!(calls.len(), 2);
}

#[rstest]
#[tokio::test]
async fn test_request_bars_dedups_overlapping_pages() {
    // The venue is contractually expected to return non-overlapping windows,
    // but the dedup AHashSet defends against any future regression. Page 2
    // deliberately repeats page 1's earliest bucket.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let period: i64 = 60;
    let start_secs: i64 = 1_700_000_000;
    let end_secs: i64 = start_secs + period * 6;

    {
        let mut pages = rest_state.candles_pages.lock().await;
        pages.insert(
            end_secs,
            Value::Array(vec![
                candle_json(start_secs + period * 3),
                candle_json(start_secs + period * 4),
                candle_json(start_secs + period * 5),
            ]),
        );
        pages.insert(
            start_secs + period * 3 - 1,
            Value::Array(vec![
                candle_json(start_secs),
                candle_json(start_secs + period),
                candle_json(start_secs + period * 2),
                // Overlap with page 1's earliest bucket; must be deduped.
                candle_json(start_secs + period * 3),
            ]),
        );
    }

    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-LAST-EXTERNAL");

    client
        .request_bars(request_bars_window(
            bar_type,
            Some(datetime_from_secs(start_secs)),
            Some(datetime_from_secs(end_secs)),
            None,
        ))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::Bars(bars) = response else {
        panic!("expected bars response");
    };

    assert_eq!(bars.data.len(), 6, "dedup must drop the repeated bucket");

    let mut seen: HashSet<UnixNanos> = HashSet::new();

    for bar in bars.data.iter() {
        assert!(
            seen.insert(bar.ts_event),
            "duplicate ts_event {:?}",
            bar.ts_event
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_request_bars_exits_early_when_page_contains_only_seen_timestamps() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let period: i64 = 60;
    let start_secs: i64 = 1_700_000_000;
    let end_secs: i64 = start_secs + period * 5;

    {
        let mut pages = rest_state.candles_pages.lock().await;
        pages.insert(
            end_secs,
            Value::Array(vec![
                candle_json(start_secs + period * 3),
                candle_json(start_secs + period * 4),
            ]),
        );
        // Page 2 repeats only timestamps already seen on page 1; pagination must exit immediately.
        pages.insert(
            start_secs + period * 3 - 1,
            Value::Array(vec![candle_json(start_secs + period * 3)]),
        );
    }

    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-LAST-EXTERNAL");

    client
        .request_bars(request_bars_window(
            bar_type,
            Some(datetime_from_secs(start_secs)),
            Some(datetime_from_secs(end_secs)),
            None,
        ))
        .unwrap();

    let DataResponse::Bars(bars) = recv_response(&mut rx).await else {
        panic!("expected bars response");
    };

    assert_eq!(bars.data.len(), 2);
    assert_eq!(
        rest_state.candles_calls().await.len(),
        2,
        "all-seen page must stop pagination without spinning to the safety cap"
    );
}

#[rstest]
#[tokio::test]
async fn test_request_bars_terminates_at_safety_cap() {
    // The synthetic mock returns one bar per call with timestamp = end_ts,
    // so each iteration advances `current_end` by exactly `period`. With
    // start_ts far enough in the past, the walk would run forever without
    // the safety cap; assert it stops at 100 pages.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let period: i64 = 60;
    let end_secs: i64 = 1_700_000_000 + period * 200;
    let start_secs: i64 = 1_700_000_000;
    *rest_state.candles_generated_per_call.lock().await = Some(1);

    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let bar_type = BarType::from("ETH-PERP.DERIVE-1-MINUTE-LAST-EXTERNAL");

    client
        .request_bars(request_bars_window(
            bar_type,
            Some(datetime_from_secs(start_secs)),
            Some(datetime_from_secs(end_secs)),
            None,
        ))
        .unwrap();

    // V3 public requests share five-second windows; discovery consumes part
    // of the first window, so the 100-page walk takes about 20s.
    let response = recv_response_within(&mut rx, Duration::from_secs(30)).await;

    let DataResponse::Bars(bars) = response else {
        panic!("expected bars response");
    };

    assert_eq!(bars.data.len(), 100);
    let calls = rest_state.candles_calls().await;
    assert_eq!(calls.len(), 100);
}

#[rstest]
#[tokio::test]
async fn test_option_chain_reference_price_emits_price() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.ticker_response.lock().await = load_json("options/http_ticker_eth_snapshot.json");
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");

    let clock = get_atomic_clock_realtime();
    let before_ns = clock.get_time_ns();
    client
        .request_option_chain_reference_price(request_option_chain_reference_price(instrument_id))
        .unwrap();

    let response = recv_response(&mut rx).await;
    let after_ns = clock.get_time_ns();

    let DataResponse::OptionChainReferencePrice(reference) = response else {
        panic!("expected option-chain reference price response");
    };

    assert_eq!(reference.series_id.venue, *DERIVE_VENUE);
    assert_eq!(reference.series_id.underlying, Ustr::from("ETH"));
    assert_eq!(reference.series_id.settlement_currency, Ustr::from("USDC"));
    assert_eq!(reference.price, Some(Price::from("3505")));
    assert!(
        reference.ts_init >= before_ns && reference.ts_init <= after_ns,
        "ts_init must come from the local realtime clock"
    );

    let calls = rest_state.ticker_calls().await;
    assert_eq!(
        calls,
        vec![json!({"instrument_name": "ETH-20260627-3500-C"})]
    );
}

#[rstest]
#[tokio::test]
async fn test_option_chain_reference_price_rejects_non_option() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let perp_id = InstrumentId::from("ETH-PERP.DERIVE");

    let err = client
        .request_option_chain_reference_price(request_option_chain_reference_price(perp_id))
        .expect_err("must reject non-option instrument");
    assert!(
        err.to_string().contains("require an option instrument"),
        "{err}",
    );
}

#[rstest]
#[tokio::test]
async fn test_option_chain_reference_price_is_none_on_rest_error() {
    // The engine waits for this response before creating the OptionChainManager.
    // On REST failure we must still emit an (empty) OptionChainReferencePriceResponse so the
    // engine can fall back to live-tick bootstrap.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.ticker_response.lock().await = json!({
        "id": 1,
        "error": {"code": -32602, "message": "boom"},
    });
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");

    client
        .request_option_chain_reference_price(request_option_chain_reference_price(instrument_id))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::OptionChainReferencePrice(reference) = response else {
        panic!("expected option-chain reference price response");
    };

    assert_eq!(reference.series_id.venue, *DERIVE_VENUE);
    assert_eq!(reference.price, None);
}

#[rstest]
#[tokio::test]
async fn test_option_chain_reference_price_is_none_without_option_pricing() {
    // Non-option ticker (perp snapshot fixture) has no option_pricing. The
    // engine must still get a response to unblock the OptionChainManager.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.ticker_response.lock().await = load_json("perps/http_ticker_eth_snapshot.json");
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");

    client
        .request_option_chain_reference_price(request_option_chain_reference_price(instrument_id))
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::OptionChainReferencePrice(reference) = response else {
        panic!("expected option-chain reference price response");
    };

    assert_eq!(reference.price, None);
}

#[rstest]
#[case::zero("0")]
#[case::negative("-1")]
#[case::overflow("79228162514264337593543950335")]
#[tokio::test]
async fn test_option_chain_reference_price_rejects_invalid_value(#[case] value: &str) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut ticker = load_json("options/http_ticker_eth_snapshot.json");
    ticker["option_pricing"]["forward_price"] = json!(value);
    *rest_state.ticker_response.lock().await = ticker;
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");
    let request = request_option_chain_reference_price(instrument_id);
    let request_id = request.request_id;
    let series_id = request.series_id;

    client
        .request_option_chain_reference_price(request)
        .unwrap();

    let response = recv_response(&mut rx).await;

    let DataResponse::OptionChainReferencePrice(reference) = response else {
        panic!("expected option-chain reference price response");
    };

    assert_eq!(reference.correlation_id, request_id);
    assert_eq!(reference.series_id, series_id);
    assert_eq!(reference.price, None);
}

#[rstest]
#[tokio::test]
async fn test_option_chain_reference_price_rejects_missing_instrument() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    let instrument_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");

    let err = client
        .request_option_chain_reference_price(request_option_chain_reference_price(instrument_id))
        .expect_err("must reject missing instrument");
    assert!(err.to_string().contains("not found in cache"), "{err}",);
}

#[rstest]
#[tokio::test]
async fn test_data_client_connect_disconnect() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);

    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)))
        .unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("derive-data-streams");
    let handle = registry.handle(*DERIVE_CLIENT_ID, endpoint).unwrap();

    assert!(client.is_connected());
    assert_eq!(change.client_id, *DERIVE_CLIENT_ID);
    assert_eq!(change.venue, Some(*DERIVE_VENUE));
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
    assert!(registry.handle(*DERIVE_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_reconnect_after_disconnect_resumes_stream() {
    // After disconnect() cancels the token, a fresh connect() must refresh
    // it. Otherwise the new WS consumption loop spawns onto a cancelled
    // token and exits immediately: outbound subscribe frames still go out
    // (they bypass the consumption loop), but no inbound data reaches the
    // data_sender. This test pins both halves of the lifecycle by waiting
    // for a Data::Trade event on the reconnected session, which only
    // arrives if the consumption loop is alive.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    assert!(client.is_connected());
    client.disconnect().await.unwrap();
    assert!(!client.is_connected());

    while rx.try_recv().is_ok() {}

    client.connect().await.unwrap();
    assert!(client.is_connected());

    while rx.try_recv().is_ok() {}

    let option_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");
    client
        .subscribe_trades(subscribe_trades(option_id))
        .unwrap();
    wait_for_subscribe(&ws_state, "trades.option.ETH").await;

    // The mock pushes a synthetic trade notification on every subscribe.
    // If the consumption loop is dead (regressed token-refresh fix), the
    // notification is silently dropped and recv_data times out.
    match recv_data(&mut rx).await {
        Data::Trade(trade) => assert_eq!(trade.instrument_id, option_id),
        other => panic!("expected trade data, was {other:?}"),
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_disconnect_stops_event_flow() {
    // disconnect() must abort tracked request tasks so no late responses
    // arrive after the call returns. Use request_trades because it pages
    // and would otherwise keep firing after the WS is torn down.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.trade_history_pages.lock().await = vec![trade_page(3, 10, "p1")];
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    client
        .request_trades(request_trades(instrument_id, None))
        .unwrap();

    // Tear down before the request can possibly drain all 3 pages
    let mut client = client;
    let disconnect_deadline = Duration::from_secs(5);
    tokio::time::timeout(disconnect_deadline, client.disconnect())
        .await
        .expect("disconnect must complete promptly even with in-flight requests")
        .unwrap();
    assert!(!client.is_connected());

    while rx.try_recv().is_ok() {}

    let quiet_window = Duration::from_millis(500);
    let maybe_event = tokio::time::timeout(quiet_window, rx.recv()).await;
    assert!(
        maybe_event.is_err(),
        "no data events should arrive after disconnect, was: {maybe_event:?}",
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_reset_after_subscribe_clears_state() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    ws_state
        .deferred_subscribe_responses
        .store(1, Ordering::SeqCst);
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let option_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");
    client
        .subscribe_trades(subscribe_trades(option_id))
        .unwrap();

    wait_for_subscribe(&ws_state, "trades.option.ETH").await;
    assert_eq!(ws_state.subscribe_response_count.load(Ordering::SeqCst), 0);

    client.reset().unwrap();
    assert!(!client.is_connected());

    while rx.try_recv().is_ok() {}

    client.connect().await.unwrap();
    assert!(client.is_connected());

    while rx.try_recv().is_ok() {}

    client
        .subscribe_trades(subscribe_trades(option_id))
        .unwrap();
    wait_for_subscribe(&ws_state, "trades.option.ETH").await;

    match recv_data(&mut rx).await {
        Data::Trade(trade) => {
            assert_eq!(trade.instrument_id, option_id);
            assert_eq!(trade.trade_id, TradeId::from("option-trade-1"));
        }
        other => panic!("expected trade data, was {other:?}"),
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[case(true)]
#[case(false)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_reset_or_disconnect_clears_trade_state(#[case] reset: bool) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let option_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");

    while rx.try_recv().is_ok() {}

    client
        .subscribe_trades(subscribe_trades(option_id))
        .unwrap();

    let first = match recv_data(&mut rx).await {
        Data::Trade(trade) => trade,
        other => panic!("expected first trade data, was {other:?}"),
    };

    assert_eq!(first.trade_id, TradeId::from("option-trade-1"));

    if reset {
        client.reset().unwrap();
    } else {
        client.disconnect().await.unwrap();
    }

    assert!(!client.is_connected());

    while rx.try_recv().is_ok() {}

    client.connect().await.unwrap();
    assert!(client.is_connected());

    while rx.try_recv().is_ok() {}

    client
        .subscribe_trades(subscribe_trades(option_id))
        .unwrap();
    wait_for_subscribe(&ws_state, "trades.option.ETH").await;

    match recv_data(&mut rx).await {
        Data::Trade(trade) => {
            assert_eq!(trade.instrument_id, option_id);
            assert_eq!(trade.trade_id, first.trade_id);
            assert_eq!(trade.price, first.price);
            assert_eq!(trade.size, first.size);
            assert_eq!(trade.aggressor_side, first.aggressor_side);
            assert_eq!(trade.ts_event, first.ts_event);
        }
        other => panic!("expected trade data, was {other:?}"),
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_stop_then_connect_clears_stale_subscriptions() {
    // Regression: stop() cancels the token without clearing local sub state,
    // so a follow-up connect() must clear the active_* maps when it tears
    // down the WS client. Otherwise a resubscribe hits the early-return on
    // the stale entry and no new WS frame is sent on the fresh socket.
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let option_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");

    while rx.try_recv().is_ok() {}

    client
        .subscribe_trades(subscribe_trades(option_id))
        .unwrap();
    wait_for_subscribe(&ws_state, "trades.option.ETH").await;

    let first = match recv_data(&mut rx).await {
        Data::Trade(trade) => trade,
        other => panic!("expected first trade data, was {other:?}"),
    };

    assert_eq!(first.trade_id, TradeId::from("option-trade-1"));

    client.stop().unwrap();
    assert!(!client.is_connected());

    while rx.try_recv().is_ok() {}
    ws_state.subscribe_frames.lock().await.clear();

    client.connect().await.unwrap();
    assert!(client.is_connected());

    while rx.try_recv().is_ok() {}

    // A fresh subscribe must reach the WS server, proving the active_*
    // entry from before stop() did not silently suppress the new call.
    client
        .subscribe_trades(subscribe_trades(option_id))
        .unwrap();
    wait_for_subscribe(&ws_state, "trades.option.ETH").await;

    match recv_data(&mut rx).await {
        Data::Trade(trade) => {
            assert_eq!(trade.instrument_id, option_id);
            assert_eq!(trade.trade_id, first.trade_id);
            assert_eq!(trade.price, first.price);
            assert_eq!(trade.size, first.size);
            assert_eq!(trade.aggressor_side, first.aggressor_side);
            assert_eq!(trade.ts_event, first.ts_event);
        }
        other => panic!("expected trade data, was {other:?}"),
    }

    client.disconnect().await.unwrap();
}

fn request_instrument(instrument_id: InstrumentId) -> RequestInstrument {
    RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(*DERIVE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn request_quotes(instrument_id: InstrumentId) -> RequestQuotes {
    RequestQuotes::new(
        instrument_id,
        None,
        None,
        None,
        Some(*DERIVE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

fn request_quotes_window(
    instrument_id: InstrumentId,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
) -> RequestQuotes {
    RequestQuotes::new(
        instrument_id,
        start,
        end,
        None,
        Some(*DERIVE_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
}

#[rstest]
#[tokio::test]
async fn test_request_instrument_emits_response_and_caches() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let snapshot = load_json("perps/http_get_instrument_eth.json");
    let payload = snapshot
        .get("result")
        .cloned()
        .expect("fixture missing `result`");
    *rest_state.instrument_response.lock().await = payload;
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    client
        .request_instrument(request_instrument(instrument_id))
        .unwrap();

    let Some(DataEvent::Data(Data::Instrument(published))) =
        tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .unwrap()
    else {
        panic!("expected instrument update before the response");
    };

    let response = recv_response(&mut rx).await;

    let DataResponse::Instrument(boxed) = response else {
        panic!("expected instrument response");
    };

    assert_eq!(boxed.instrument_id, instrument_id);
    assert_eq!(boxed.data.id(), instrument_id);
    assert_eq!(boxed.data.price_precision(), 2);
    assert_eq!(boxed.data.size_precision(), 3);
    assert_eq!(boxed.data.price_increment(), Price::from("0.01"));
    assert_eq!(boxed.data.size_increment(), Quantity::from("0.001"));
    assert_eq!(published.id(), instrument_id);
    assert_eq!(published.ts_init(), boxed.data.ts_init());
    assert_eq!(published.price_increment(), Price::from("0.01"));
    assert_eq!(published.size_increment(), Quantity::from("0.001"));

    let calls = rest_state.instrument_calls().await;
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0]["instrument_name"], "ETH-PERP");

    // request_quotes returns Err when the instrument is not in the cache, so
    // accepting the call proves the handler populated `self.instruments`.
    client
        .request_quotes(request_quotes(instrument_id))
        .expect("instrument must be cached after request_instrument success");
}

#[rstest]
#[tokio::test]
async fn test_request_instrument_drops_response_on_rest_error() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.instrument_response.lock().await = json!({
        "id": 1,
        "error": {"code": -32602, "message": "boom"},
    });
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    client
        .request_instrument(request_instrument(instrument_id))
        .unwrap();

    {
        let state = rest_state.clone();
        wait_until_async(
            move || {
                let state = state.clone();
                async move { !state.instrument_calls.lock().await.is_empty() }
            },
            Duration::from_secs(5),
        )
        .await;
    }

    let received = tokio::time::timeout(Duration::from_secs(1), rx.recv()).await;
    if let Ok(Some(DataEvent::Response(DataResponse::Instrument(_)))) = received {
        panic!("InstrumentResponse must be dropped when get_instrument fails");
    }
}

#[rstest]
#[tokio::test]
async fn test_request_instrument_returns_err_for_non_derive_venue() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    let foreign_id = InstrumentId::from("ETH-PERP.OTHER");

    let err = client
        .request_instrument(request_instrument(foreign_id))
        .expect_err("must reject non-Derive venue");
    assert!(err.to_string().contains("not for venue"), "{err}");
}

async fn assert_quote_failure(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    request_id: UUID4,
    reason: &str,
) {
    let event = recv_quote_completion(rx).await;

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected quote request failure, received {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(failure.reason, reason);
    assert!(failure.response.is_none());
}

async fn recv_quote_completion(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> DataEvent {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("quote request did not complete")
        .expect("data event channel closed")
}

const TICKER_DECODE_FAILURE: &str =
    "Failed to fetch Derive ticker for ETH-PERP.DERIVE: JSON decode error";

#[rstest]
#[case::null_mark_price("mark_price", Value::Null, TICKER_DECODE_FAILURE)]
#[case::empty_mark_price("mark_price", json!(""), TICKER_DECODE_FAILURE)]
#[case::null_index_price("index_price", Value::Null, TICKER_DECODE_FAILURE)]
#[case::empty_index_price("index_price", json!(""), TICKER_DECODE_FAILURE)]
#[case::negative_timestamp("timestamp", json!(-1_i64), concat!(
    "Failed to parse Derive ticker for ETH-PERP.DERIVE: negative Derive ticker timestamp: ",
    "number too small to fit in target type"
))]
#[tokio::test]
async fn test_request_quotes_malformed_ticker_then_recovery(
    #[case] field: &str,
    #[case] invalid: Value,
    #[case] failure_reason: &str,
) {
    let rest_state = RestState::default();
    let valid = load_json("perps/http_ticker_eth_snapshot.json");
    let mut malformed = valid.clone();
    malformed[field] = invalid;
    *rest_state.ticker_response.lock().await = malformed;
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    while rx.try_recv().is_ok() {}

    let request = request_quotes(instrument_id);
    let failed_request_id = request.request_id;
    client.request_quotes(request).unwrap();
    assert_quote_failure(&mut rx, failed_request_id, failure_reason).await;

    *rest_state.ticker_response.lock().await = valid;
    let client_id = ClientId::from("RECOVERY");
    let request_id = UUID4::new();
    let request_params = params(&[("source", json!("recovered")), ("sequence", json!(17))]);
    let before = get_atomic_clock_realtime().get_time_ns();
    client
        .request_quotes(RequestQuotes::new(
            instrument_id,
            Some(datetime_from_secs(1_699_999_999)),
            Some(datetime_from_secs(1_700_000_001)),
            None,
            Some(client_id),
            request_id,
            UnixNanos::from(17),
            Some(request_params.clone()),
        ))
        .unwrap();

    let event = recv_quote_completion(&mut rx).await;

    let DataEvent::Response(DataResponse::Quotes(response)) = event else {
        panic!("expected recovered quotes response, received {event:?}");
    };

    let after = get_atomic_clock_realtime().get_time_ns();
    client.disconnect().await.unwrap();

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_ids, vec![instrument_id]);
    assert_eq!(
        response.start,
        Some(UnixNanos::from(1_699_999_999_000_000_000))
    );
    assert_eq!(
        response.end,
        Some(UnixNanos::from(1_700_000_001_000_000_000))
    );
    assert_eq!(response.params, Some(request_params));
    assert_eq!(response.data.len(), 1);
    let quote = &response.data[0];
    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.bid_price, Price::from("3499.50"));
    assert_eq!(quote.ask_price, Price::from("3501.00"));
    assert_eq!(quote.bid_size, Quantity::from("0.800"));
    assert_eq!(quote.ask_size, Quantity::from("1.200"));
    assert_eq!(
        [quote.bid_price.precision, quote.ask_price.precision],
        [2; 2]
    );
    assert_eq!([quote.bid_size.precision, quote.ask_size.precision], [3; 2]);
    assert_eq!(quote.ts_event, UnixNanos::from(1_700_000_000_000_000_000));
    assert!((before..=response.ts_init).contains(&quote.ts_init));
    assert!((quote.ts_init..=after).contains(&response.ts_init));
    assert_eq!(
        rest_state.ticker_calls().await,
        vec![json!({"instrument_name": "ETH-PERP"}); 2]
    );
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[tokio::test]
async fn test_request_quotes_completes_on_rest_error() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.ticker_response.lock().await = json!({
        "id": 1,
        "error": {"code": -32602, "message": "boom"},
    });
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;

    while rx.try_recv().is_ok() {}

    let request = request_quotes(InstrumentId::from("ETH-PERP.DERIVE"));
    let request_id = request.request_id;
    client.request_quotes(request).unwrap();
    assert_quote_failure(
        &mut rx,
        request_id,
        "Failed to fetch Derive ticker for ETH-PERP.DERIVE: JSON-RPC error -32602",
    )
    .await;
    client.disconnect().await.unwrap();

    assert_eq!(
        rest_state.ticker_calls().await,
        vec![json!({"instrument_name": "ETH-PERP"})]
    );
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[tokio::test]
async fn test_request_quotes_cancels_pending_and_refuses_new_work_after_stop() {
    let rest_state = RestState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;

    while rx.try_recv().is_ok() {}

    let mut ticker_response = rest_state.ticker_response.lock().await;
    *ticker_response = load_json("perps/http_ticker_eth_snapshot.json");
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");
    let request = request_quotes(instrument_id);
    let request_id = request.request_id;
    client.request_quotes(request).unwrap();
    wait_until_async(
        || async { !rest_state.ticker_calls.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    client.stop().unwrap();
    let admission_error = client
        .request_quotes(request_quotes(instrument_id))
        .expect_err("must refuse quotes after shutdown begins");
    client.disconnect().await.unwrap();
    drop(ticker_response);

    assert_eq!(
        admission_error.to_string(),
        "task group admission is closed"
    );
    assert_quote_failure(
        &mut rx,
        request_id,
        "Derive quote request for ETH-PERP.DERIVE cancelled",
    )
    .await;
    assert_eq!(
        rest_state.ticker_calls().await,
        vec![json!({"instrument_name": "ETH-PERP"})]
    );
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[case::unbounded(None, None, 1)]
#[case::straddle(Some(1_699_999_999), Some(1_700_000_001), 1)]
#[case::inclusive_lower(Some(1_700_000_000), None, 1)]
#[case::inclusive_upper(None, Some(1_700_000_000), 1)]
#[case::start_after(Some(1_700_000_001), None, 0)]
#[case::end_before(None, Some(1_699_999_999), 0)]
#[case::both_in_past(Some(1_699_000_000), Some(1_699_999_999), 0)]
#[case::both_in_future(Some(1_700_000_001), Some(1_700_001_000), 0)]
#[tokio::test]
async fn test_request_quotes_window_filter(
    #[case] start_secs: Option<i64>,
    #[case] end_secs: Option<i64>,
    #[case] expected_count: usize,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    *rest_state.ticker_response.lock().await = load_json("perps/http_ticker_eth_snapshot.json");
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let mut client = connect_with_eth_currency(rest_addr, ws_addr).await;
    let instrument_id = InstrumentId::from("ETH-PERP.DERIVE");

    while rx.try_recv().is_ok() {}

    let request = request_quotes_window(
        instrument_id,
        start_secs.map(datetime_from_secs),
        end_secs.map(datetime_from_secs),
    );
    let request_id = request.request_id;
    client.request_quotes(request).unwrap();

    let event = recv_quote_completion(&mut rx).await;
    client.disconnect().await.unwrap();

    let DataEvent::Response(DataResponse::Quotes(quotes)) = event else {
        panic!("expected quotes response, received {event:?}");
    };

    assert_eq!(quotes.correlation_id, request_id);
    assert_eq!(quotes.data.len(), expected_count);
    assert!(matches!(
        rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[tokio::test]
async fn test_request_quotes_returns_err_for_missing_instrument() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();

    let err = client
        .request_quotes(request_quotes(InstrumentId::from("ETH-PERP.DERIVE")))
        .expect_err("must reject missing instrument");
    assert!(err.to_string().contains("not found in cache"), "{err}");
}

#[rstest]
#[case::initial("initial")]
#[case::reconnected("disconnect")]
#[case::recovery_failed("recovery_failed")]
#[tokio::test]
async fn test_scheduled_instrument_refresh_publishes_and_caches_definitions(
    #[case] reconnect: &str,
) {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut row = load_json("perps/instrument_eth.json");
    *rest_state.instruments_response.lock().await = Some(json!({"result": [row.clone()]}));
    *rest_state.ticker_response.lock().await = load_json("perps/http_ticker_eth_snapshot.json");
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state.clone()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut cfg = config(rest_addr, ws_addr);
    cfg.currencies = vec![" ETH ".to_string()];
    cfg.update_instruments_interval_mins = 1;
    cfg.include_expired = reconnect == "disconnect";
    let calls_per_refresh = if cfg.include_expired { 4 } else { 3 };
    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg))
        .unwrap();
    connect_with_refresh(&mut client).await;
    let mut started = tokio::time::Instant::now();
    let initial = recv_instrument(&mut rx, Duration::from_secs(5)).await;
    assert_definition(&initial, &row);

    if reconnect != "initial" {
        if reconnect == "recovery_failed" {
            client
                .subscribe_quotes(subscribe_quotes(
                    InstrumentId::from("ETH-PERP.DERIVE"),
                    None,
                ))
                .unwrap();
            let _quote = recv_data(&mut rx).await;
            ws_state.subscribe_failures.store(3, Ordering::SeqCst);
            let handle = registry
                .handle(*DERIVE_CLIENT_ID, Ustr::from("derive-data-streams"))
                .unwrap();
            assert_eq!(
                handle.request_reconnect(),
                SocketReconnectRequestOutcome::Accepted
            );
            wait_until_async(|| async { !client.is_connected() }, Duration::from_secs(5)).await;

            while rx.try_recv().is_ok() {}
        } else {
            client.disconnect().await.unwrap();
        }

        connect_with_refresh(&mut client).await;
        started = tokio::time::Instant::now();
        let initial = recv_instrument(&mut rx, Duration::from_secs(5)).await;
        assert_definition(&initial, &row);
    }

    connect_with_refresh(&mut client).await;
    let initial_calls = rest_state.requests().await.len();
    assert_eq!(
        initial_calls,
        calls_per_refresh * if reconnect == "initial" { 1 } else { 2 }
    );
    assert_eq!(ws_state.connection_count.load(Ordering::SeqCst), 1);

    let option = load_json("common/http_get_instruments_eth_all.json")["result"][1].clone();
    let option_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");
    assert!(client.request_quotes(request_quotes(option_id)).is_err());
    row["amount_step"] = json!("0.007");
    row["tick_size"] = json!("0.0001");
    *rest_state.instruments_response.lock().await =
        Some(json!({"result": [row.clone(), option.clone()]}));
    let duplicate_window = started.elapsed() + Duration::from_secs(1);
    advance_refresh_clock(Duration::from_secs(59).saturating_sub(started.elapsed())).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );
    assert_eq!(rest_state.requests().await.len(), initial_calls);
    advance_refresh_clock(Duration::from_secs(60).saturating_sub(started.elapsed())).await;
    let refreshed_option = recv_instrument(&mut rx, Duration::from_secs(5)).await;
    let refreshed_perp = recv_instrument(&mut rx, Duration::from_secs(5)).await;
    assert_definition(&refreshed_option, &option);
    assert_definition(&refreshed_perp, &row);
    let requests = rest_state.requests().await;
    assert_eq!(requests.len(), initial_calls + calls_per_refresh);
    assert_eq!(
        requests
            .iter()
            .filter(|request| request.body["expired"] == true)
            .count(),
        if reconnect == "disconnect" { 3 } else { 0 },
    );
    assert!(
        rest_state
            .requests()
            .await
            .iter()
            .all(|request| request.body["currency"] == "ETH")
    );

    client
        .request_quotes(request_quotes(InstrumentId::from("ETH-PERP.DERIVE")))
        .unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    let DataEvent::Response(DataResponse::Quotes(response)) = event else {
        panic!("expected quotes response");
    };

    assert_eq!(response.data.len(), 1);
    assert_eq!(response.data[0].bid_price.precision, 4);
    assert!(
        tokio::time::timeout(duplicate_window, rx.recv())
            .await
            .is_err()
    );
    client.request_quotes(request_quotes(option_id)).unwrap();
    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_scheduled_instrument_refresh_recovers_after_failure() {
    let _capture = crate::client_logging::capture_logs().await;
    let rest_state = RestState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut cfg = config(rest_addr, ws_addr);
    cfg.currencies = vec!["ETH".to_string()];
    cfg.update_instruments_interval_mins = 1;
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    connect_with_refresh(&mut client).await;

    while rx.try_recv().is_ok() {}
    *rest_state.instruments_response.lock().await =
        Some(json!({"error": {"code": -32602, "message": "temporary refresh failure"}}));

    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *rest_state.instruments_gate.lock().await = Some(Arc::clone(&gate));
    advance_refresh_clock(Duration::from_secs(60)).await;
    wait_until_async(
        || {
            let state = rest_state.clone();
            async move { state.requests().await.len() == 6 }
        },
        Duration::from_secs(15),
    )
    .await;

    assert!(rx.try_recv().is_err());
    *rest_state.instruments_gate.lock().await = None;
    gate.add_permits(3);
    wait_until_async(
        || async {
            crate::client_logging::messages()
                .iter()
                .any(|(level, message)| {
                    *level == log::Level::Warn
                        && message.starts_with("Failed to refresh Derive instruments for ETH:")
                })
        },
        Duration::from_secs(5),
    )
    .await;

    let retry_started = tokio::time::Instant::now();
    let mut row = load_json("perps/instrument_eth.json");
    row["amount_step"] = json!("0.009");
    *rest_state.instruments_response.lock().await = Some(json!({"result": [row.clone()]}));
    advance_refresh_clock(Duration::from_secs(59).saturating_sub(retry_started.elapsed())).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(100), rx.recv())
            .await
            .is_err()
    );
    assert_eq!(rest_state.requests().await.len(), 6);
    advance_refresh_clock(Duration::from_secs(60).saturating_sub(retry_started.elapsed())).await;
    let refreshed = recv_instrument(&mut rx, Duration::from_secs(5)).await;
    assert_definition(&refreshed, &row);
    assert_eq!(rest_state.requests().await.len(), 9);
    assert!(client.is_connected());
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::disconnect("disconnect", false)]
#[case::in_flight("disconnect", true)]
#[case::stop("stop", false)]
#[case::reset("reset", false)]
#[case::dispose("dispose", false)]
#[tokio::test]
async fn test_scheduled_instrument_refresh_shutdown(
    #[case] shutdown: &str,
    #[case] in_flight: bool,
) {
    let rest_state = RestState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut cfg = config(rest_addr, ws_addr);
    cfg.currencies = vec!["ETH".to_string()];
    cfg.update_instruments_interval_mins = 1;
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    connect_with_refresh(&mut client).await;

    while rx.try_recv().is_ok() {}
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    if in_flight {
        *rest_state.instruments_gate.lock().await = Some(Arc::clone(&gate));
        advance_refresh_clock(Duration::from_secs(60)).await;
        wait_until_async(
            || {
                let state = rest_state.clone();
                async move { state.requests().await.len() == 6 }
            },
            Duration::from_secs(15),
        )
        .await;
    }

    match shutdown {
        "stop" => client.stop().unwrap(),
        "reset" => client.reset().unwrap(),
        "dispose" => client.dispose().unwrap(),
        "disconnect" => tokio::time::timeout(Duration::from_secs(2), client.disconnect())
            .await
            .unwrap()
            .unwrap(),
        _ => unreachable!(),
    }

    wait_until_async(
        || async { client.session_tasks.all_finished() },
        Duration::from_secs(5),
    )
    .await;
    gate.add_permits(3);
    let calls = rest_state.requests().await.len();
    assert!(!client.is_connected());
    advance_refresh_clock(Duration::from_secs(61)).await;
    assert!(rx.try_recv().is_err());
    assert_eq!(rest_state.requests().await.len(), calls);
    assert_eq!(calls, if in_flight { 6 } else { 3 });
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::zero_interval(0, vec!["ETH".to_string()], 3)]
#[case::lazy_loading(1, Vec::new(), 0)]
#[tokio::test]
async fn test_scheduled_instrument_refresh_disabled(
    #[case] minutes: u64,
    #[case] currencies: Vec<String>,
    #[case] expected_calls: usize,
) {
    let rest_state = RestState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut cfg = config(rest_addr, ws_addr);
    cfg.currencies = currencies;
    cfg.update_instruments_interval_mins = minutes;
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    connect_with_refresh(&mut client).await;

    while rx.try_recv().is_ok() {}

    advance_refresh_clock(Duration::from_secs(61)).await;
    assert!(rx.try_recv().is_err());
    assert_eq!(rest_state.requests().await.len(), expected_calls);
    client.disconnect().await.unwrap();
}

async fn recv_instrument(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    within: Duration,
) -> InstrumentAny {
    let event = tokio::time::timeout(within, rx.recv())
        .await
        .unwrap()
        .unwrap();

    let DataEvent::Data(Data::Instrument(instrument)) = event else {
        panic!("expected instrument event, was {event:?}");
    };

    *instrument
}

#[tokio::test]
#[ignore = "requires Derive mainnet public network access"]
async fn test_scheduled_instrument_refresh_mainnet() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let cfg = DeriveDataClientConfig {
        environment: DeriveEnvironment::Mainnet,
        currencies: vec!["ETH".to_string()],
        update_instruments_interval_mins: 1,
        ..Default::default()
    };

    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(45), client.connect())
        .await
        .unwrap()
        .unwrap();
    let mut initial = Vec::new();

    while let Ok(event) = rx.try_recv() {
        let DataEvent::Data(Data::Instrument(instrument)) = event else {
            panic!("expected startup instrument, was {event:?}");
        };

        initial.push(instrument);
    }

    let perp_id = InstrumentId::from("ETH-PERP.DERIVE");
    let initial_perp = initial
        .iter()
        .find(|instrument| instrument.id() == perp_id)
        .unwrap();
    let refreshed = recv_instrument(&mut rx, Duration::from_secs(90)).await;
    tokio::time::timeout(Duration::from_secs(5), client.disconnect())
        .await
        .unwrap()
        .unwrap();

    assert!(started.elapsed() >= Duration::from_secs(60));
    assert!(refreshed.ts_init() > initial_perp.ts_init());
    assert_eq!(refreshed.id().venue, *DERIVE_VENUE);
    assert_eq!(
        refreshed.info().unwrap().get_str("base_currency"),
        Some("ETH")
    );
    assert!(!client.is_connected());
    println!(
        "Derive mainnet: {} startup instruments; scheduled REST refresh published a fresh definition; disconnected",
        initial.len()
    );
}

fn assert_definition(instrument: &InstrumentAny, row: &Value) {
    let definition = serde_json::from_value(row.clone()).unwrap();
    let expected = parse_derive_instrument_any(&definition, instrument.ts_init())
        .unwrap()
        .unwrap();
    assert_eq!(instrument, &expected);
    assert_eq!(
        serde_json::to_value(instrument.info().unwrap()).unwrap(),
        *row
    );
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_refreshes_v3_metadata() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut cfg = config(rest_addr, ws_addr);
    cfg.currencies = vec![" ETH ".to_string()];
    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, cfg).unwrap();
    let mut row = load_json("perps/instrument_eth.json");
    row["perp_details"]
        .as_object_mut()
        .unwrap()
        .remove("static_interest_rate");

    for amount in ["0.003", "0.007"] {
        row["amount_step"] = json!(amount);
        *rest_state.instruments_response.lock().await = Some(json!({"result": {
            "instruments": [row.clone()], "pagination": {"count": 1, "num_pages": 1},
        }}));

        let request = RequestInstruments::new(
            None,
            None,
            Some(*DERIVE_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        );

        let request_id = request.request_id;
        client.request_instruments(request).unwrap();

        let DataResponse::Instruments(response) = recv_response(&mut rx).await else {
            panic!("expected instruments response");
        };

        let instrument = &response.data[0];
        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.data.len(), 1);
        assert_eq!(instrument.size_increment(), Quantity::from(amount));
        assert_eq!(
            serde_json::to_value(instrument.info().unwrap()).unwrap(),
            row
        );
    }

    let requests = rest_state.requests().await;
    assert_eq!(requests.len(), 6);
    assert!(
        requests
            .iter()
            .all(|request| request.body["currency"] == "ETH")
    );
}

#[rstest]
#[tokio::test]
async fn test_request_delisted_option_by_name_without_bulk_discovery() {
    let rest_state = RestState::default();
    let ws_state = WsState::default();
    let mut row = load_json("common/http_get_instruments_eth_all.json")["result"][1].clone();
    row["is_active"] = json!(false);
    row["option_details"]["settlement_price"] = Value::Null;
    *rest_state.instrument_response.lock().await = row.clone();
    let rest_addr = start_rest_server(rest_state.clone()).await;
    let ws_addr = start_ws_server(ws_state).await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config(rest_addr, ws_addr)).unwrap();
    let instrument_id = InstrumentId::from("ETH-20260627-3500-C.DERIVE");

    client
        .request_instrument(request_instrument(instrument_id))
        .unwrap();

    let DataResponse::Instrument(response) = recv_response(&mut rx).await else {
        panic!("expected instrument response");
    };

    assert_eq!(response.data.id(), instrument_id);
    assert_eq!(
        serde_json::to_value(response.data.info().unwrap()).unwrap(),
        row
    );
    assert!(rest_state.requests().await.is_empty());
    assert_eq!(
        rest_state.instrument_calls.lock().await.as_slice(),
        &[json!({"instrument_name": "ETH-20260627-3500-C"})]
    );
}

#[rstest]
#[case::disabled(0)]
#[case::enabled(1)]
#[tokio::test]
async fn test_connect_registers_one_instrument_refresh(#[case] minutes: u64) {
    let rest_addr = start_rest_server(RestState::default()).await;
    let ws_addr = start_ws_server(WsState::default()).await;
    let mut config = config(rest_addr, ws_addr);
    config.currencies = vec!["ETH".to_string()];
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    config.update_instruments_interval_mins = minutes;
    let mut client = DeriveDataClient::new(*DERIVE_CLIENT_ID, config).unwrap();

    client.connect().await.unwrap();
    client.connect().await.unwrap();

    assert_eq!(client.session_tasks.len(), 2 + usize::from(minutes != 0));
    client.disconnect().await.unwrap();
    assert!(client.session_tasks.is_empty());
}

async fn connect_with_refresh(client: &mut DeriveDataClient) {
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
