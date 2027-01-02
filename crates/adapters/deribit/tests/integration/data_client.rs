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

//! Integration tests for `DeribitDataClient`.
//!
//! These tests verify the full data flow from WebSocket messages through
//! parsing to event emission via the data event channel.

use std::{
    borrow::Cow,
    cell::RefCell,
    collections::VecDeque,
    future::Future,
    net::SocketAddr,
    num::NonZeroUsize,
    path::PathBuf,
    pin::pin,
    process::Command,
    rc::Rc,
    sync::{
        Arc, OnceLock, Weak,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    task::{Context, Poll, Wake, Waker},
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::{IntoResponse, Json, Response},
    routing::{get, post},
};
use futures_util::future::OptionFuture;
use log::{Level, LevelFilter, Log, Metadata, Record};
use nautilus_common::{
    actor::{DataActor, DataActorConfig, DataActorCore, registry::get_actor_unchecked},
    cache::CacheView,
    clients::DataClient,
    clock::Clock,
    enums::Environment,
    factories::{ClientConfig, DataClientFactory},
    live::{
        runner::{replace_data_event_sender, replace_system_event_sender, set_data_event_sender},
        set_runtime,
    },
    messages::{
        DataEvent, DataResponse, SystemEvent,
        data::{
            InstrumentResponse, RequestBars, RequestBookSnapshot, RequestCustomData,
            RequestFundingRates, RequestInstrument, RequestInstruments,
            RequestOptionChainReferencePrice, RequestTrades, SubscribeBars, SubscribeBookDeltas,
            SubscribeBookDepth, SubscribeCommand, SubscribeFundingRates, SubscribeIndexPrices,
            SubscribeMarkPrices, SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades,
            SubscriptionError, UnsubscribeBookDeltas, UnsubscribeBookDepth, UnsubscribeCommand,
            UnsubscribeTrades,
        },
        system::SocketState,
    },
    nautilus_actor,
    runner::{SyncDataCommandSender, drain_data_cmd_queue, replace_data_cmd_sender},
    testing::wait_until_async,
};
use nautilus_core::{
    Params, UUID4, UnixNanos, datetime::NANOSECONDS_IN_MINUTE, nanos::DurationNanos,
    time::get_atomic_clock_realtime,
};
use nautilus_live::{
    SocketReconnectRegistry, SocketReconnectRequestOutcome,
    node::{LiveNode, LiveNodeHandle},
};
use nautilus_model::{
    data::{Bar, BarType, CustomData, Data, DataType, FundingRateUpdate, TradeTick},
    enums::{AggressorSide, BookType},
    identifiers::{ActorId, ClientId, InstrumentId, OptionSeriesId, TradeId, TraderId},
    instruments::{Instrument, InstrumentAny},
    types::{Price, Quantity},
};
use nautilus_network::{http::HttpClient, websocket::TransportBackend};
use parking_lot::Mutex;
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use ustr::Ustr;

use crate::{
    common::{
        consts::{DERIBIT, DERIBIT_CLIENT_ID, DERIBIT_VENUE},
        enums::DeribitEnvironment,
    },
    config::DeribitDataClientConfig,
    data::DeribitDataClient,
    data_types::DeribitBookSummary,
    factories::DeribitDataClientFactory,
    http::{models::DeribitProductType, query::GetTradingViewChartDataParams},
    websocket::{client::DeribitWebSocketClient, error::DeribitWsError},
};

const TEST_TIMEOUT: Duration = Duration::from_secs(15);

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

fn sorted_strings(values: &[&str]) -> Vec<String> {
    let mut values = values
        .iter()
        .map(|value| (*value).to_string())
        .collect::<Vec<_>>();
    values.sort();
    values
}

fn trade_symbol_from_channel(channel: &str) -> Option<&str> {
    channel
        .strip_prefix("trades.")
        .and_then(|suffix| suffix.rsplit_once('.'))
        .map(|(symbol, _)| symbol)
}

async fn subscription_event_trade_symbols(
    state: &TestServerState,
    is_subscribe: bool,
) -> Vec<String> {
    let mut symbols = state
        .subscription_events
        .lock()
        .await
        .iter()
        .filter(|(_, event_is_subscribe)| *event_is_subscribe == is_subscribe)
        .filter_map(|(channel, _)| trade_symbol_from_channel(channel).map(str::to_string))
        .collect::<Vec<_>>();
    symbols.sort();
    symbols
}

async fn collect_trades(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    expected_count: usize,
) -> Vec<TradeTick> {
    let mut trades = Vec::new();
    while trades.len() < expected_count {
        let event = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
            .await
            .expect("timeout waiting for trade")
            .expect("channel closed");

        if let DataEvent::Data(Data::Trade(trade)) = event {
            trades.push(trade);
        }
    }

    trades
}

fn instrument_response(events: &[DataEvent]) -> Option<&InstrumentResponse> {
    events.iter().find_map(|event| match event {
        DataEvent::Response(DataResponse::Instrument(response)) => Some(response.as_ref()),
        _ => None,
    })
}

fn book_payload_for_channel(raw_snapshot: &Value, channel: &str) -> Value {
    let mut payload = if channel.split('.').count() == 5 {
        load_json("ws_book_grouped_snapshot.json")
    } else {
        raw_snapshot.clone()
    };

    payload["params"]["channel"] = json!(channel);
    payload
}

fn trade_payload_for_channel(base_payload: &Value, channel: &str, has_combo_parent: bool) -> Value {
    let symbol = trade_symbol_from_channel(channel)
        .expect("trade channel must use trades.{instrument}.{interval} format");
    let mut payload = base_payload.clone();
    let mut trade = payload["params"]["data"][0].clone();

    payload["params"]["channel"] = json!(channel);
    trade["instrument_name"] = json!(symbol);

    let trade_id = match symbol {
        "BTC-COMBO-1" => "900001",
        "BTC-PERPETUAL" => "900002",
        "BTC-27DEC24" => "900003",
        _ => "900099",
    };

    trade["trade_id"] = json!(trade_id);

    let trade_obj = trade
        .as_object_mut()
        .expect("trade payload must be a JSON object");

    if has_combo_parent && matches!(symbol, "BTC-PERPETUAL" | "BTC-27DEC24") {
        trade_obj.insert("combo_id".to_string(), json!("BTC-COMBO-1"));
        trade_obj.insert("combo_trade_id".to_string(), json!("900001"));
    } else {
        trade_obj.remove("combo_id");
        trade_obj.remove("combo_trade_id");
    }

    payload["params"]["data"] = json!([trade]);
    payload
}

#[derive(Clone, Default)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    subscription_events: Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
    auth_request_count: Arc<AtomicUsize>,
    auth_response_gate: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    heartbeat_refusal: Arc<Mutex<Option<HeartbeatRefusal>>>,
    disconnect_trigger: Arc<AtomicBool>,
    // When true, public/get_instrument responds with a JSON-RPC error,
    // exercising the lazy-load HTTP-failure path.
    fail_get_instrument: Arc<AtomicBool>,
    get_instrument_request_count: Arc<AtomicUsize>,
    instrument_response_gate: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    chart_request: Arc<Mutex<Option<GetTradingViewChartDataParams>>>,
    chart_ticks: Arc<Mutex<Option<Vec<u64>>>>,
    trade_history_requests: Arc<Mutex<Vec<Value>>>,
    trade_history_responses: Arc<Mutex<VecDeque<TradeHistoryResponse>>>,
    funding_history_requests: Arc<Mutex<Vec<Value>>>,
    funding_history_responses: Arc<Mutex<VecDeque<FundingHistoryResponse>>>,
    response_overrides: Arc<Mutex<AHashMap<&'static str, Value>>>,
    ticker_requests: Arc<tokio::sync::Mutex<Vec<String>>>,
    ticker_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    // When set, public/get_instruments responds with this body instead of the fixture.
    instruments_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    fail_get_instruments_kind: Arc<Mutex<Option<&'static str>>>,
    // When set, public/get_instruments waits for a permit after counting the request.
    instruments_gate: Arc<tokio::sync::Mutex<Option<Arc<tokio::sync::Semaphore>>>>,
    get_instruments_request_count: Arc<AtomicUsize>,
    // When true, public/get_combos responds with a JSON-RPC error.
    fail_get_combos: Arc<AtomicBool>,
    // When true, WebSocket upgrades are refused, holding the client in reconnect.
    reject_ws_upgrades: Arc<AtomicBool>,
    rejected_ws_upgrades: Arc<AtomicUsize>,
    // When true, a started upgrade waits until the flag clears.
    hold_ws_upgrades: Arc<AtomicBool>,
    ws_upgrade_attempts: Arc<AtomicUsize>,
    fail_auth: Arc<AtomicBool>,
}

struct HeartbeatRefusal {
    request_tx: tokio::sync::oneshot::Sender<Value>,
    response_rx: tokio::sync::oneshot::Receiver<Value>,
}

#[derive(Clone)]
enum TradeHistoryResponse {
    Ready(Value),
    Held,
}

enum FundingHistoryResponse {
    Ready(Cow<'static, str>),
    Held {
        body: &'static str,
        started: tokio::sync::oneshot::Sender<()>,
        release: tokio::sync::oneshot::Receiver<()>,
    },
}

#[derive(Default)]
struct CapturingDebugLogger {
    messages: Mutex<Vec<String>>,
}

impl CapturingDebugLogger {
    fn clear(&self) {
        self.messages.lock().clear();
    }

    fn contains(&self, needle: &str) -> bool {
        self.messages
            .lock()
            .iter()
            .any(|message| message.contains(needle))
    }
}

impl Log for CapturingDebugLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= Level::Debug
    }

    fn log(&self, record: &Record<'_>) {
        if self.enabled(record.metadata()) {
            self.messages.lock().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

static CAPTURING_DEBUG_LOGGER: OnceLock<CapturingDebugLogger> = OnceLock::new();
static LOG_CAPTURE_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

async fn lock_log_capture() -> tokio::sync::MutexGuard<'static, ()> {
    LOG_CAPTURE_LOCK
        .get_or_init(|| tokio::sync::Mutex::new(()))
        .lock()
        .await
}

fn install_capturing_debug_logger() -> &'static CapturingDebugLogger {
    let logger = CAPTURING_DEBUG_LOGGER.get_or_init(CapturingDebugLogger::default);
    let _ = log::set_logger(logger);
    log::set_max_level(LevelFilter::Debug);
    logger.clear();
    logger
}

async fn handle_jsonrpc_request(
    State(state): State<TestServerState>,
    Json(request): Json<Value>,
) -> impl IntoResponse {
    let method = request.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = request.get("id").and_then(|i| i.as_u64()).unwrap_or(0);
    let params = request.get("params").cloned();

    if method == "public/get_instrument" {
        state
            .get_instrument_request_count
            .fetch_add(1, Ordering::Relaxed);
    }

    if let Some(mut response) = state.response_overrides.lock().get(method).cloned() {
        response["id"] = json!(id);
        return Json(response).into_response();
    }

    match method {
        "public/get_instruments" => handle_get_instruments(&state, id, params).await,
        "public/get_combos" => handle_get_combos(&state, id).await,
        "public/get_last_trades_by_instrument_and_time" => {
            handle_get_last_trades(&state, id, params).await
        }
        "public/get_funding_rate_history" => {
            state.funding_history_requests.lock().push(params.unwrap());
            let response = state
                .funding_history_responses
                .lock()
                .pop_front()
                .expect("funding history response must be configured");

            let body = match response {
                FundingHistoryResponse::Ready(body) => body,
                FundingHistoryResponse::Held {
                    body,
                    started,
                    release,
                } => {
                    let _ = started.send(());
                    let _ = release.await;
                    body.into()
                }
            };

            ([("content-type", "application/json")], body).into_response()
        }
        "public/get_tradingview_chart_data" => handle_chart_data(&state, id, params),
        "public/get_order_book" => {
            let mut data = load_json("http_get_order_book.json");
            data["id"] = json!(id);
            Json(data).into_response()
        }
        "public/get_book_summary_by_currency" => {
            let mut data = load_json("http_get_book_summary_by_currency.json");
            data["id"] = json!(id);
            Json(data).into_response()
        }
        "public/ticker" => {
            let instrument_name = params
                .as_ref()
                .and_then(|params| params.get("instrument_name"))
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string();
            state.ticker_requests.lock().await.push(instrument_name);
            let mut response = state
                .ticker_response
                .lock()
                .await
                .clone()
                .expect("ticker response must be configured");
            response["id"] = json!(id);
            Json(response).into_response()
        }
        "public/get_instrument" => {
            let gate = state.instrument_response_gate.lock().await.take();
            let _ = OptionFuture::from(gate).await;

            if state.fail_get_instrument.load(Ordering::Relaxed) {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "error": {
                        "code": 13020,
                        "message": "Instrument is not available"
                    },
                    "testnet": true
                }))
                .into_response();
            }

            let instrument_name = params
                .as_ref()
                .and_then(|p| p.get("instrument_name"))
                .and_then(|n| n.as_str())
                .unwrap_or("");

            // Route by requested instrument so lazy-load tests get the matching
            // payload rather than always receiving the BTC-PERPETUAL fixture
            if instrument_name == "BTC-COMBO-1" {
                return handle_get_combo_instrument(id).await;
            }

            if instrument_name == "BTC_USDC" {
                return Json(json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": load_json("http_get_instrument_routed_spot.json"),
                    "usOut": 1_787_011_200_000_000_u64,
                }))
                .into_response();
            }

            let fixture =
                if instrument_name.contains('-') && instrument_name.matches('-').count() >= 3 {
                    "http_get_instrument_option.json"
                } else {
                    "http_get_instrument.json"
                };

            let mut data = load_json(fixture);
            data["id"] = json!(id);
            Json(data).into_response()
        }
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {
                "code": -32601,
                "message": "Method not found"
            },
            "testnet": true
        }))
        .into_response(),
    }
}

async fn handle_get_last_trades(
    state: &TestServerState,
    id: u64,
    params: Option<Value>,
) -> Response {
    state.trade_history_requests.lock().push(params.unwrap());

    let response = state.trade_history_responses.lock().pop_front();
    let mut data = match response {
        Some(TradeHistoryResponse::Ready(data)) => data,
        Some(TradeHistoryResponse::Held) => std::future::pending().await,
        None => load_json("http_get_last_trades_perpetual_with_combo_tags.json"),
    };

    data["id"] = json!(id);
    Json(data).into_response()
}

fn handle_chart_data(state: &TestServerState, id: u64, params: Option<Value>) -> Response {
    *state.chart_request.lock() = Some(serde_json::from_value(params.unwrap()).unwrap());
    let mut data = load_json("http_get_tradingview_chart_data.json");
    data["id"] = json!(id);

    let minute_ms = 60_000;
    let now = jiff::Timestamp::now().as_millisecond();
    let open = now - now.rem_euclid(minute_ms);
    let result = &mut data["result"];
    if let Some(ticks) = state.chart_ticks.lock().as_ref() {
        result["ticks"] = json!(ticks);
    }

    result["ticks"].as_array_mut().unwrap().push(json!(open));
    for field in ["open", "high", "low", "close", "volume", "cost"] {
        let values = result[field].as_array_mut().unwrap();
        values.push(values.last().unwrap().clone());
    }

    Json(data).into_response()
}

async fn handle_get_combo_instrument(id: u64) -> Response {
    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": {
            "kind": "future_combo",
            "instrument_name": "BTC-COMBO-1",
            "max_leverage": 1,
            "maker_commission": 0.0,
            "taker_commission": 0.0,
            "instrument_type": "reversed",
            "creation_timestamp": 1_719_561_600_000_i64,
            "is_active": true,
            "tick_size": 0.01,
            "contract_size": 1.0,
            "instrument_id": 456_789,
            "min_trade_amount": 1.0,
            "settlement_currency": "BTC",
            "base_currency": "BTC",
            "counter_currency": "USD",
            "quote_currency": "USD",
            "expiration_timestamp": 1_767_225_600_000_i64,
            "tick_size_steps": []
        },
        "usIn": 1_765_308_000_000_000_u64,
        "usOut": 1_765_308_000_000_500_u64,
        "usDiff": 500,
        "testnet": true
    }))
    .into_response()
}

async fn handle_get_combos(state: &TestServerState, id: u64) -> Response {
    if state.fail_get_combos.load(Ordering::Relaxed) {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": 10000, "message": "temporary combos failure"},
            "testnet": true
        }))
        .into_response();
    }

    Json(json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": [
            {
                "id": "BTC-COMBO-1",
                "state": "active",
                "legs": [
                    {
                        "amount": -1,
                        "instrument_name": "BTC-PERPETUAL"
                    },
                    {
                        "amount": 1,
                        "instrument_name": "BTC-27DEC24"
                    }
                ],
                "creation_timestamp": 1_719_561_600_000_i64,
                "instrument_id": 456_789,
                "state_timestamp": 1_719_561_600_000_i64
            }
        ],
        "usIn": 1_765_308_000_000_000_u64,
        "usOut": 1_765_308_000_000_500_u64,
        "usDiff": 500,
        "testnet": true
    }))
    .into_response()
}

async fn handle_get_instruments(
    state: &TestServerState,
    id: u64,
    params: Option<Value>,
) -> Response {
    let response = state.instruments_response.lock().await.clone();
    let gate = state.instruments_gate.lock().await.clone();
    state
        .get_instruments_request_count
        .fetch_add(1, Ordering::SeqCst);

    if let Some(gate) = gate {
        let _permit = gate.acquire().await.unwrap();
    }

    let kind = params
        .as_ref()
        .and_then(|p| p.get("kind"))
        .and_then(Value::as_str);

    if kind.is_some() && kind == *state.fail_get_instruments_kind.lock() {
        return Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": 13020, "message": "Instrument is not available"}
        }))
        .into_response();
    }

    let response = match (response, kind) {
        (None, Some("spot")) => {
            let routed = load_json("http_get_instrument_routed_spot.json");
            let mut invalid = routed.clone();
            invalid["instrument_name"] = json!("HBAR_USDC");
            invalid["base_currency"] = json!("HBAR");
            invalid["tick_size"] = json!("-0.5999");
            Some(json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": [invalid, routed],
                "usOut": 1_787_011_200_000_000_u64,
            }))
        }
        (response, _) => response,
    };

    let currency = params
        .as_ref()
        .and_then(|p| p.get("currency"))
        .and_then(|c| c.as_str());

    match currency {
        Some("any" | "BTC") | None => {
            let mut data = response.unwrap_or_else(|| load_json("http_get_instruments.json"));
            data["id"] = json!(id);

            if let Some(instruments) = data.get_mut("result").and_then(Value::as_array_mut) {
                prepare_instrument_rows(instruments, kind);
            }

            Json(data).into_response()
        }
        _ => Json(json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": [],
            "testnet": true
        }))
        .into_response(),
    }
}

fn prepare_instrument_rows(instruments: &mut Vec<Value>, kind: Option<&str>) {
    if let Some(kind) = kind {
        instruments
            .retain(|instrument| instrument.get("kind").and_then(Value::as_str) == Some(kind));
    }

    for instrument in instruments {
        if instrument.get("kind").and_then(Value::as_str) == Some("future_combo")
            && instrument.get("expiration_timestamp").is_none()
        {
            instrument["expiration_timestamp"] = json!(1_767_225_600_000_i64);
        }
    }
}

async fn handle_ws_upgrade(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    state.ws_upgrade_attempts.fetch_add(1, Ordering::SeqCst);
    if state.reject_ws_upgrades.load(Ordering::Relaxed) {
        state.rejected_ws_upgrades.fetch_add(1, Ordering::SeqCst);
        return axum::http::StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    if state.hold_ws_upgrades.load(Ordering::SeqCst) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(20);

        while state.hold_ws_upgrades.load(Ordering::SeqCst)
            && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: TestServerState) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    let trades_payload = load_json("ws_trades.json");
    let book_snapshot_payload = load_json("ws_book_snapshot.json");
    let quote_payload = load_json("ws_quote.json");
    let ticker_payload = load_json("ws_ticker.json");
    let mut pending_heartbeat_reply: Option<tokio::sync::oneshot::Receiver<Value>> = None;

    loop {
        if state.disconnect_trigger.load(Ordering::Relaxed) {
            let _ = socket.send(Message::Close(None)).await;
            break;
        }

        let received = tokio::select! {
            received = tokio::time::timeout(Duration::from_millis(50), socket.recv()) => received,
            Some(response) = OptionFuture::from(pending_heartbeat_reply.as_mut()) => {
                pending_heartbeat_reply = None;
                let Ok(response) = response else { break };
                if socket.send(Message::Text(response.to_string().into())).await.is_err() {
                    break;
                }
                continue;
            }
        };

        let message = match received {
            Ok(Some(Ok(message))) => message,
            Ok(Some(Err(_)) | None) => break,
            Err(_) => continue,
        };

        if state.disconnect_trigger.load(Ordering::Relaxed) {
            let _ = socket.send(Message::Close(None)).await;
            break;
        }

        match message {
            Message::Text(text) => {
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                let method = payload.get("method").and_then(|m| m.as_str());
                let id = payload.get("id").and_then(|i| i.as_u64());

                match method {
                    Some("public/subscribe" | "private/subscribe") => {
                        if let Some(params) = payload.get("params")
                            && let Some(channels) =
                                params.get("channels").and_then(|c| c.as_array())
                        {
                            let mut subscribed_channels = Vec::new();

                            for channel in channels {
                                if let Some(channel_str) = channel.as_str() {
                                    state
                                        .subscription_events
                                        .lock()
                                        .await
                                        .push((channel_str.to_string(), true));
                                    state
                                        .subscriptions
                                        .lock()
                                        .await
                                        .push(channel_str.to_string());
                                    subscribed_channels.push(channel_str.to_string());
                                }
                            }

                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": subscribed_channels,
                                "testnet": true,
                                "usIn": 1_699_999_999_000_000_u64,
                                "usOut": 1_699_999_999_001_000_u64,
                                "usDiff": 1000
                            });

                            if socket
                                .send(Message::Text(response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }

                            for channel in &subscribed_channels {
                                let payload_owned: Option<Value> = if channel.starts_with("trades.")
                                {
                                    let has_combo_parent =
                                        state.subscriptions.lock().await.iter().any(|channel| {
                                            trade_symbol_from_channel(channel)
                                                == Some("BTC-COMBO-1")
                                        });

                                    Some(trade_payload_for_channel(
                                        &trades_payload,
                                        channel,
                                        has_combo_parent,
                                    ))
                                } else if channel.starts_with("book.") {
                                    Some(book_payload_for_channel(&book_snapshot_payload, channel))
                                } else if let Some(symbol) = channel.strip_prefix("quote.") {
                                    let mut p = quote_payload.clone();
                                    p["params"]["channel"] = json!(channel);
                                    p["params"]["data"]["instrument_name"] = json!(symbol);
                                    Some(p)
                                } else if channel.starts_with("ticker.") {
                                    Some(ticker_payload.clone())
                                } else {
                                    None
                                };

                                if let Some(payload) = payload_owned
                                    && socket
                                        .send(Message::Text(payload.to_string().into()))
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Some("public/unsubscribe" | "private/unsubscribe") => {
                        if let Some(params) = payload.get("params")
                            && let Some(channels) =
                                params.get("channels").and_then(|c| c.as_array())
                        {
                            let mut unsubscribed = Vec::new();

                            for channel in channels {
                                if let Some(channel_str) = channel.as_str() {
                                    state
                                        .subscription_events
                                        .lock()
                                        .await
                                        .push((channel_str.to_string(), false));
                                    unsubscribed.push(channel_str.to_string());
                                }
                            }

                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": unsubscribed,
                                "testnet": true
                            });

                            if socket
                                .send(Message::Text(response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Some("public/set_heartbeat") => {
                        if send_heartbeat_response(
                            &state,
                            &mut socket,
                            payload,
                            &mut pending_heartbeat_reply,
                        )
                        .await
                        .is_err()
                        {
                            break;
                        }
                    }
                    Some("public/auth") => {
                        state.auth_request_count.fetch_add(1, Ordering::Relaxed);
                        let gate = state.auth_response_gate.lock().await.take();
                        let _ = OptionFuture::from(gate).await;

                        if state.fail_auth.load(Ordering::SeqCst) {
                            let auth_error = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {"code": 13004, "message": "invalid_credentials"},
                                "usIn": 1_699_999_999_000_000_u64,
                                "usOut": 1_699_999_999_001_000_u64,
                                "usDiff": 1000,
                                "testnet": true
                            });

                            if socket
                                .send(Message::Text(auth_error.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }

                            continue;
                        }

                        let scope = payload
                            .get("params")
                            .and_then(|p| p.get("scope"))
                            .and_then(|s| s.as_str())
                            .unwrap_or("connection")
                            .to_string();

                        let auth_response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "access_token": "mock_access_token_12345",
                                "refresh_token": "mock_refresh_token_67890",
                                "expires_in": 900,
                                "scope": scope,
                                "token_type": "bearer",
                                "enabled_features": []
                            },
                            "testnet": true,
                            "usIn": 1_699_999_999_000_000_u64,
                            "usOut": 1_699_999_999_001_000_u64,
                            "usDiff": 1000
                        });

                        if socket
                            .send(Message::Text(auth_response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("public/test") => {
                        let response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "version": "1.2.26"
                            },
                            "testnet": true
                        });

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Message::Ping(_) if socket.send(Message::Pong(vec![].into())).await.is_err() => {
                break;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

async fn send_heartbeat_response(
    state: &TestServerState,
    socket: &mut WebSocket,
    request: Value,
    pending_reply: &mut Option<tokio::sync::oneshot::Receiver<Value>>,
) -> Result<(), axum::Error> {
    let refusal = state.heartbeat_refusal.lock().take();
    if let Some(refusal) = refusal {
        refusal.request_tx.send(request).unwrap();
        *pending_reply = Some(refusal.response_rx);
        return Ok(());
    }

    let id = request["id"].as_u64();
    let response = json!({"jsonrpc": "2.0", "id": id, "result": "ok", "testnet": true});
    socket
        .send(Message::Text(response.to_string().into()))
        .await
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/api/v2", post(handle_jsonrpc_request))
        .route("/ws/api/v2", get(handle_ws_upgrade))
        .route("/health", get(|| async { "OK" }))
        .with_state(state)
}

async fn start_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let state = TestServerState::default();
    let router = create_test_router(state.clone());
    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let health_url = format!("http://{addr}/health");
    let http_client = HttpClient::builder().build().unwrap();
    wait_until_async(
        || {
            let url = health_url.clone();
            let client = http_client.clone();
            async move { client.get(url, None, None, Some(1), None).await.is_ok() }
        },
        TEST_TIMEOUT,
    )
    .await;

    Ok((addr, state))
}

fn create_test_config(addr: SocketAddr) -> DeribitDataClientConfig {
    DeribitDataClientConfig {
        api_key: None,
        api_secret: None,
        product_types: vec![DeribitProductType::Future],
        base_url_http: Some(format!("http://{addr}/api/v2")),
        base_url_ws: Some(format!("ws://{addr}/ws/api/v2")),
        environment: DeribitEnvironment::Testnet,
        http_timeout_secs: 10,
        max_retries: 1,
        retry_delay_initial_ms: 100,
        retry_delay_max_ms: 1000,
        heartbeat_interval_secs: 30,
        update_instruments_interval_mins: 60,
        auto_load_missing_instruments: false,
        proxy_url: None,
        transport_backend: TransportBackend::default(),
        ..Default::default()
    }
}

#[tokio::test]
async fn test_heartbeat_refusal_is_logged_while_data_client_stays_ready() {
    let _capture_guard = lock_log_capture().await;
    let logger = install_capturing_debug_logger();
    let (addr, state) = start_test_server().await.unwrap();
    let (request_tx, request_rx) = tokio::sync::oneshot::channel();
    let (response_tx, response_rx) = tokio::sync::oneshot::channel();
    *state.heartbeat_refusal.lock() = Some(HeartbeatRefusal {
        request_tx,
        response_rx,
    });

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.api_key = Some("test-key".into());
    config.api_secret = Some("test-secret".into());
    config.heartbeat_interval_secs = 37;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();

    tokio::time::timeout(TEST_TIMEOUT, client.connect())
        .await
        .expect("data client must connect before the heartbeat reply")
        .unwrap();
    let request = tokio::time::timeout(TEST_TIMEOUT, request_rx)
        .await
        .unwrap()
        .unwrap();

    assert!(client.is_connected());
    assert_eq!(state.auth_request_count.load(Ordering::Relaxed), 1);
    assert_eq!(
        request,
        json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "public/set_heartbeat",
            "params": {"interval": 37}
        }),
    );

    response_tx
        .send(json!({
            "jsonrpc": "2.0",
            "id": request["id"],
            "error": {"code": -32602, "message": "invalid_params"},
            "testnet": true
        }))
        .unwrap();
    wait_until_async(
        || async {
            logger
                .contains("Set heartbeat failed: code=-32602, message=invalid_params, request_id=1")
        },
        TEST_TIMEOUT,
    )
    .await;

    assert!(client.is_connected());
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::valid(Some("50123.45"), Some("50123.45"), false)]
#[case::missing(None, None, false)]
#[case::zero(Some("0"), None, false)]
#[case::negative(Some("-1"), None, false)]
#[case::venue_error(None, None, true)]
#[tokio::test]
async fn test_option_chain_reference_price_response(
    #[case] value: Option<&str>,
    #[case] expected: Option<&str>,
    #[case] venue_error: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.ticker_response.lock().await = Some(if venue_error {
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "error": {
                "code": 13020,
                "message": "Instrument is not available"
            },
            "testnet": true
        })
    } else {
        json!({
            "jsonrpc": "2.0",
            "id": 0,
            "result": {
                "instrument_name": "BTC-28MAR25-90000-C",
                "underlying_price": value,
                "underlying_index": "SYN.BTC-28MAR25"
            },
            "testnet": true
        })
    });

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let series_id = OptionSeriesId::new_derived(
        *DERIBIT_VENUE,
        Ustr::from("BTC"),
        Ustr::from("BTC"),
        UnixNanos::from(1_743_120_000_000_000_000),
    );
    let instrument_id = InstrumentId::from("BTC-28MAR25-90000-C.DERIBIT");
    let params = Params::new([("venue-error".to_string(), json!(venue_error))].into());

    let request = RequestOptionChainReferencePrice::new(
        series_id,
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::from(42),
        Some(params.clone()),
    );

    let request_id = request.request_id;
    let clock = get_atomic_clock_realtime();
    let before_ns = clock.get_time_ns();

    client
        .request_option_chain_reference_price(request)
        .expect("request option-chain reference price");
    let event = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
        .await
        .expect("timeout waiting for option-chain reference price")
        .expect("data event channel closed");
    let after_ns = clock.get_time_ns();

    let DataEvent::Response(DataResponse::OptionChainReferencePrice(response)) = event else {
        panic!("expected option-chain reference price response, received {event:?}");
    };

    let ticker_requests = state.ticker_requests.lock().await;

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *DERIBIT_CLIENT_ID);
    assert_eq!(response.series_id, series_id);
    assert_eq!(response.price, expected.map(Price::from));
    assert!(response.ts_init >= before_ns && response.ts_init <= after_ns);
    assert_eq!(response.params, Some(params));
    assert_eq!(ticker_requests.as_slice(), ["BTC-28MAR25-90000-C"]);
}

#[rstest]
#[case::success(None, false, None, None, 1)]
#[case::empty(None, true, None, None, 0)]
#[case::failure(Some("future"), false, None, None, 0)]
#[case::partial(Some("option"), false, None, None, 1)]
#[case::start_bound(None, false, Some(1_766_483_460_000), None, 1)]
#[case::end_bound(None, false, None, Some(1_766_483_700_000), 1)]
#[tokio::test]
async fn test_data_client_request_instruments_completion(
    #[case] failing_kind: Option<&'static str>,
    #[case] empty: bool,
    #[case] start: Option<i64>,
    #[case] end: Option<i64>,
    #[case] expected_rows: usize,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);

    let mut config = create_test_config(addr);
    if failing_kind == Some("option") {
        config.product_types = vec![DeribitProductType::Option, DeribitProductType::Future];
    }

    *state.fail_get_instruments_kind.lock() = failing_kind;

    let mut rows = instrument_rows();
    rows.retain(|row| !empty && row["instrument_name"] == "BTC-PERPETUAL");
    *state.instruments_response.lock().await = Some(instruments_body(&rows));
    let client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    let request_id = UUID4::new();
    let start = start.map(|ms| jiff::Timestamp::from_millisecond(ms).unwrap());
    let end = end.map(|ms| jiff::Timestamp::from_millisecond(ms).unwrap());

    let request = RequestInstruments::new(
        start,
        end,
        None,
        Some(*DERIBIT_VENUE),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_instruments(request).unwrap();
    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;

    let expected_publications = if start.is_some() || end.is_some() {
        0
    } else {
        expected_rows
    };

    let mut events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    assert_eq!(events.len(), expected_publications + 1);
    let event = events.pop().unwrap();
    let response = match (event, failing_kind) {
        (DataEvent::Response(response), None) => Some(response),
        (DataEvent::RequestFailed(failure), Some(kind)) => {
            let kind = if kind == "option" { "Option" } else { "Future" };
            assert_eq!(failure.request_id, request_id);
            assert_eq!(
                failure.reason,
                format!(
                    "failed to request Deribit instruments: ANY/{kind}: Deribit error 13020: Instrument is not available"
                ),
            );
            failure.response
        }
        (event, _) => panic!("unexpected instrument completion: {event:?}"),
    };

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    assert_eq!(
        state.get_instruments_request_count.load(Ordering::SeqCst),
        if failing_kind == Some("option") { 2 } else { 1 },
    );
    assert_eq!(
        client.instruments.contains_key(&instrument_id),
        expected_publications == 1
    );

    if failing_kind == Some("future") {
        assert!(response.is_none());
        return;
    }

    let Some(DataResponse::Instruments(response)) = response else {
        panic!("expected instruments payload, was {response:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *DERIBIT_CLIENT_ID);
    assert_eq!(response.venue, *DERIBIT_VENUE);
    assert_eq!(response.start, start.map(UnixNanos::from));
    assert_eq!(response.end, end.map(UnixNanos::from));
    assert_eq!(response.params, None);
    assert_eq!(
        response.data.iter().map(Instrument::id).collect::<Vec<_>>(),
        vec![instrument_id; expected_rows],
    );

    if expected_publications == 1 {
        let [DataEvent::Data(Data::Instrument(published))] = events.as_slice() else {
            panic!("expected one instrument publication, was {events:?}");
        };

        assert_eq!(published.id(), instrument_id);
        assert_eq!(published.ts_init(), response.data[0].ts_init());
        assert_eq!(
            published.price_increment(),
            response.data[0].price_increment()
        );
    }
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_instruments_shutdown_and_refusal() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    *state.instruments_gate.lock().await = Some(Arc::clone(&gate));
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let request_id = UUID4::new();

    let request = RequestInstruments::new(
        None,
        None,
        None,
        Some(*DERIBIT_VENUE),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_instruments(request.clone()).unwrap();
    wait_until_async(
        || async { state.get_instruments_request_count.load(Ordering::SeqCst) == 1 },
        TEST_TIMEOUT,
    )
    .await;

    client.stop().unwrap();
    let refused_id = UUID4::new();

    let refused = RequestInstruments {
        request_id: refused_id,
        ..request
    };

    let refusal = client.request_instruments(refused);
    client.disconnect().await.unwrap();
    gate.add_permits(1);

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let [DataEvent::RequestFailed(failure)] = events.as_slice() else {
        panic!("expected only the accepted request failure, was {events:?}");
    };

    assert_eq!(
        refusal.unwrap_err().to_string(),
        "task group admission is closed"
    );
    assert_eq!(failure.request_id, request_id);
    assert_eq!(failure.reason, "Deribit instruments request cancelled");
    assert!(failure.response.is_none());
    assert!(client.instruments.load().is_empty());
    assert_eq!(
        state.get_instruments_request_count.load(Ordering::SeqCst),
        1
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_instrument_refetches_when_cached() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_test_config(addr);
    let client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    let first_request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*DERIBIT_CLIENT_ID),
            first_request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("first request_instrument");

    wait_until_async(
        || async {
            state.get_instrument_request_count.load(Ordering::Relaxed) == 1
                && client.command_tasks.all_finished()
        },
        TEST_TIMEOUT,
    )
    .await;

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let [
        DataEvent::Data(Data::Instrument(published)),
        DataEvent::Response(_),
    ] = events.as_slice()
    else {
        panic!("expected instrument update followed by the requested response, was {events:?}");
    };

    let response = instrument_response(&events).expect("instrument response");
    assert_eq!(response.correlation_id, first_request_id);
    assert_eq!(response.client_id, *DERIBIT_CLIENT_ID);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(published.id(), instrument_id);
    assert_eq!(published.ts_init(), response.data.ts_init());
    assert_eq!(published.price_increment(), response.data.price_increment());
    assert_eq!(published.size_increment(), response.data.size_increment());

    state.fail_get_instrument.store(true, Ordering::Relaxed);

    let second_request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*DERIBIT_CLIENT_ID),
            second_request_id,
            UnixNanos::default(),
            None,
        ))
        .expect("second request_instrument");

    wait_until_async(
        || async {
            state.get_instrument_request_count.load(Ordering::Relaxed) == 2
                && client.command_tasks.all_finished()
        },
        TEST_TIMEOUT,
    )
    .await;

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let [DataEvent::RequestFailed(failure)] = events.as_slice() else {
        panic!("expected one failed refetch, was {events:?}");
    };

    assert_eq!(failure.request_id, second_request_id);
    assert_eq!(
        failure.reason,
        "failed to request Deribit instrument BTC-PERPETUAL.DERIBIT: Deribit error 13020: Instrument is not available",
    );
    assert!(failure.response.is_none());
}

struct InstrumentEventWake {
    receiver: Weak<Mutex<tokio::sync::mpsc::UnboundedReceiver<DataEvent>>>,
    instruments_lock: Arc<Mutex<()>>,
    observations: tokio::sync::mpsc::UnboundedSender<(DataEvent, bool)>,
}

impl Wake for InstrumentEventWake {
    fn wake(self: Arc<Self>) {
        let Some(receiver) = self.receiver.upgrade() else {
            return;
        };

        // The channel wakes inline during enqueue, before the publishing task can release its lock
        let waker = Waker::from(Arc::clone(&self));
        let mut receiver = receiver.lock();
        let mut cx = Context::from_waker(&waker);

        // Drain inline so a cooperative yield cannot wake this observer while it holds its lock
        let drain = std::future::poll_fn(|cx| {
            while let Poll::Ready(Some(event)) = receiver.poll_recv(cx) {
                let publication_locked = self.instruments_lock.try_lock().is_none();
                let _ = self.observations.send((event, publication_locked));
            }

            Poll::Ready(())
        });

        let _ = pin!(tokio::task::unconstrained(drain)).poll(&mut cx);
    }
}

#[rstest]
#[case::single(false)]
#[case::bulk(true)]
#[tokio::test]
async fn test_data_client_request_instrument_completion_preserves_publication_order(
    #[case] bulk: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let mut rows = instrument_rows();
    rows.retain(|row| row["instrument_name"] == "BTC-PERPETUAL");
    *state.instruments_response.lock().await = Some(instruments_body(&rows));

    let receiver = Arc::new(Mutex::new(rx));
    let (observation_tx, mut observation_rx) = tokio::sync::mpsc::unbounded_channel();

    let wake = Arc::new(InstrumentEventWake {
        receiver: Arc::downgrade(&receiver),
        instruments_lock: Arc::clone(&client.instruments_lock),
        observations: observation_tx,
    });

    let waker = Waker::from(wake);
    assert!(
        receiver
            .lock()
            .poll_recv(&mut Context::from_waker(&waker))
            .is_pending()
    );

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let request_id = UUID4::new();

    if bulk {
        let request = RequestInstruments::new(
            None,
            None,
            None,
            Some(*DERIBIT_VENUE),
            request_id,
            UnixNanos::default(),
            None,
        );

        client.request_instruments(request).unwrap();
    } else {
        let request = RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(*DERIBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        );

        client.request_instrument(request).unwrap();
    }

    let observations = tokio::time::timeout(TEST_TIMEOUT, async {
        [
            observation_rx.recv().await.unwrap(),
            observation_rx.recv().await.unwrap(),
        ]
    })
    .await
    .unwrap();

    let [
        (DataEvent::Data(Data::Instrument(instrument)), published_locked),
        (DataEvent::Response(response), completed_locked),
    ] = &observations
    else {
        panic!("expected instrument publication and terminal response, was {observations:?}");
    };

    assert_eq!(instrument.id(), instrument_id);
    assert_eq!(*response.correlation_id(), request_id);
    assert!(
        *published_locked,
        "instrument publication must hold the refresh lock"
    );
    assert!(
        *completed_locked,
        "terminal response must hold the refresh lock"
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_forced_shutdown_before_poll() {
    const CHILD: &str = "DERIBIT_REQUEST_SHUTDOWN_TEST_CHILD";

    // Isolate the global runtime so the test can hold its only worker before admission
    if std::env::var_os(CHILD).is_none() {
        let output = Command::new(std::env::current_exe().unwrap())
            .arg("--exact")
            .arg(
                concat!(
                    module_path!(),
                    "::test_data_client_request_forced_shutdown_before_poll"
                )
                .trim_start_matches("nautilus_deribit::"),
            )
            .env(CHILD, "1")
            .output()
            .unwrap();
        assert!(
            output.status.success() && String::from_utf8_lossy(&output.stdout).contains("1 passed"),
            "request shutdown child failed: {}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr),
        );
        return;
    }

    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let handle = runtime.handle().clone();
    set_runtime(runtime).unwrap();
    let (started_tx, started_rx) = tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();

    let blocker = handle.spawn(async move {
        started_tx.send(()).unwrap();
        release_rx.recv_timeout(TEST_TIMEOUT).unwrap();
    });

    tokio::time::timeout(TEST_TIMEOUT, started_rx)
        .await
        .unwrap()
        .unwrap();

    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let request_id = UUID4::new();

    let request = RequestInstrument::new(
        InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
        None,
        None,
        Some(*DERIBIT_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_instrument(request).unwrap();
    assert_eq!(client.command_tasks.len(), 1);

    client.command_tasks.abort();
    release_tx.send(()).unwrap();
    blocker.await.unwrap();
    client
        .command_tasks
        .finish_shutdown(TEST_TIMEOUT, TEST_TIMEOUT)
        .await
        .unwrap();

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let [DataEvent::RequestFailed(failure)] = events.as_slice() else {
        panic!("expected one failed request, was {events:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(
        failure.reason,
        "Deribit instrument request dropped before completion"
    );
    assert!(failure.response.is_none());
    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        0
    );
}

#[rstest]
#[case::bars(true, Some((0, 1)), Some((3, NANOSECONDS_IN_MINUTE)), None, 0..4)]
#[case::bars_inclusive_start(true, Some((1, 0)), Some((3, NANOSECONDS_IN_MINUTE)), None, 0..4)]
#[case::bars_limit_before_end(true, Some((0, 1)), Some((3, NANOSECONDS_IN_MINUTE - 1)), Some(NonZeroUsize::MIN), 2..3)]
#[case::trades(false, Some((1, 0)), Some((5, 0)), None, 1..6)]
#[case::trade_limit_after_start(false, Some((0, 1)), Some((3, 0)), Some(NonZeroUsize::MIN), 1..2)]
#[case::trades_start_only(false, Some((1, 0)), None, None, 1..7)]
#[case::bars_end_only(true, None, Some((3, NANOSECONDS_IN_MINUTE)), None, 0..4)]
#[case::bars_unbounded(true, None, None, None, 1..5)]
#[tokio::test]
async fn test_historical_response_uses_replay_time(
    #[case] bars: bool,
    #[case] start: Option<(usize, u64)>,
    #[case] end: Option<(usize, u64)>,
    #[case] limit: Option<NonZeroUsize>,
    #[case] expected_range: std::ops::Range<usize>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let client_id = *DERIBIT_CLIENT_ID;
    let client = DeribitDataClient::new(client_id, create_test_config(addr)).unwrap();
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    let instrument_request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    client.request_instrument(instrument_request).unwrap();

    let instrument_events = tokio::time::timeout(TEST_TIMEOUT, async {
        [rx.recv().await.unwrap(), rx.recv().await.unwrap()]
    })
    .await;

    let instrument_events = instrument_events.unwrap();
    assert_eq!(
        instrument_response(&instrument_events)
            .unwrap()
            .instrument_id,
        instrument_id
    );

    let minute = DurationNanos::new(NANOSECONDS_IN_MINUTE);
    let minute_ms = minute.as_millis();

    let event_times_ms = if bars && start.is_none() && end.is_none() {
        let now = UnixNanos::from(jiff::Timestamp::now()).as_millis();
        let open = now - now % minute_ms;
        let ticks = [120, 8, 7, 6, 5].map(|minutes| open - minutes * minute_ms);
        *state.chart_ticks.lock() = Some(ticks.to_vec());
        ticks.to_vec()
    } else if bars {
        vec![
            1_766_483_460_000,
            1_766_483_520_000,
            1_766_483_580_000,
            1_766_483_640_000,
            1_766_483_700_000,
        ]
    } else {
        vec![
            1_779_107_382_051,
            1_779_107_382_435,
            1_779_107_383_084,
            1_779_107_383_418,
            1_779_107_384_137,
            1_779_107_385_189,
            1_779_107_386_210,
        ]
    };

    let close_offset = if bars {
        minute
    } else {
        DurationNanos::default()
    };

    let event_times: Vec<_> = event_times_ms
        .iter()
        .map(|ms| UnixNanos::from_millis(*ms))
        .collect();
    let start = start.map(|(index, offset)| event_times[index] + DurationNanos::new(offset));
    let end = end.map(|(index, offset)| event_times[index] + DurationNanos::new(offset));
    let request_id = UUID4::new();
    let bar_type = BarType::from("BTC-PERPETUAL.DERIBIT-1-MINUTE-LAST-EXTERNAL");

    if bars {
        let request = RequestBars::new(
            bar_type,
            start.map(|value| value.to_datetime_utc()),
            end.map(|value| value.to_datetime_utc()),
            limit,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            None,
        );

        client.request_bars(request).unwrap();
    } else {
        let request = RequestTrades::new(
            instrument_id,
            start.map(|value| value.to_datetime_utc()),
            end.map(|value| value.to_datetime_utc()),
            limit,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            None,
        );

        client.request_trades(request).unwrap();
    }

    let event = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
        .await
        .unwrap()
        .unwrap();

    let DataEvent::Response(mut response) = event else {
        panic!("expected historical response, received {event:?}");
    };

    assert_eq!(response.correlation_id(), &request_id);
    assert_eq!(response.client_id(), &client_id);
    assert_eq!(response.start(), start);
    assert_eq!(response.end(), end);
    assert_eq!(response.record_count(), Some(expected_range.len()));
    response.trim_to_bounds();

    if bars {
        let chart_request = state.chart_request.lock();
        let chart_request = chart_request.as_ref().unwrap();

        let end_ms = end.map_or(chart_request.end_timestamp, |end| {
            end.as_millis().cast_signed()
        });

        let start_ms = start.map_or(end_ms - 60 * minute_ms.cast_signed(), |start| {
            start.as_millis().cast_signed()
        });

        assert_eq!(
            chart_request.start_timestamp,
            start_ms - minute_ms.cast_signed()
        );
        assert_eq!(chart_request.end_timestamp, end_ms);
    }

    let received: Vec<_> = match &response {
        DataResponse::Bars(response) if bars => {
            assert_eq!(response.bar_type, bar_type);
            response
                .data
                .iter()
                .map(|bar| (bar.ts_event, bar.ts_init))
                .collect()
        }
        DataResponse::Trades(response) if !bars => {
            assert_eq!(response.single_instrument_id().unwrap(), instrument_id);
            response
                .data
                .iter()
                .map(|trade| (trade.ts_event, trade.ts_init))
                .collect()
        }
        _ => panic!("unexpected historical response {response:?}"),
    };

    let expected: Vec<_> = event_times[expected_range]
        .iter()
        .map(|&event| (event, event + close_offset))
        .collect();
    assert_eq!(received, expected);
    assert!(response.ts_init() > expected.last().unwrap().1);
}

#[derive(Debug)]
struct HistoricalBarActor {
    core: DataActorCore,
    node: LiveNodeHandle,
    source: BarType,
    composite: BarType,
    close: UnixNanos,
}

nautilus_actor!(HistoricalBarActor);

impl DataActor for HistoricalBarActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        let start = self.close - DurationNanos::new(2 * NANOSECONDS_IN_MINUTE - 1);
        let params = serde_json::from_value(json!({
            "bar_types": [self.composite.to_string()],
            "update_subscriptions": false,
        }))?;
        self.request_bars(
            self.source,
            Some(start.to_datetime_utc()),
            Some(self.close.to_datetime_utc()),
            None,
            Some(*DERIBIT_CLIENT_ID),
            Some(params),
        )?;
        Ok(())
    }

    fn on_historical_bars(&mut self, _bars: &[Bar]) -> anyhow::Result<()> {
        self.node.stop();
        Ok(())
    }
}

#[tokio::test]
async fn test_historical_source_bars_complete_composite_at_exact_close() {
    let (addr, _) = start_test_server().await.unwrap();
    let source = BarType::from("BTC-PERPETUAL.DERIBIT-1-MINUTE-LAST-EXTERNAL");
    let composite = BarType::from("BTC-PERPETUAL.DERIBIT-2-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let close = UnixNanos::from_millis(1_766_483_640_000);
    let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)
        .unwrap()
        .with_delay_post_stop_secs(0)
        .add_data_client(
            None,
            Box::new(DeribitDataClientFactory::new()),
            Box::new(create_test_config(addr)),
        )
        .unwrap()
        .build()
        .unwrap();
    node.add_actor(HistoricalBarActor {
        core: DataActorCore::new(DataActorConfig::default()),
        node: node.handle(),
        source,
        composite,
        close,
    })
    .unwrap();

    tokio::time::timeout(TEST_TIMEOUT, node.run())
        .await
        .unwrap()
        .unwrap();

    let expected = Bar::new(
        composite.standard(),
        Price::from("87456.5"),
        Price::from("87456.5"),
        Price::from("87456.0"),
        Price::from("87456.0"),
        Quantity::from("270200"),
        close,
        close,
    );

    assert_eq!(
        node.kernel().cache.borrow().bars(&composite.standard()),
        Some(vec![expected])
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_connect_disconnect() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);

    let config = create_test_config(addr);
    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| DeribitDataClient::new(*DERIBIT_CLIENT_ID, config))
        .unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    assert!(client.is_connected());

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;
    let event = tokio::time::timeout(TEST_TIMEOUT, system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("deribit-data-streams");
    let handle = registry.handle(*DERIBIT_CLIENT_ID, endpoint).unwrap();

    assert_eq!(*state.connection_count.lock().await, 1);
    assert_eq!(change.client_id, *DERIBIT_CLIENT_ID);
    assert_eq!(change.venue, Some(*DERIBIT_VENUE));
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let event = tokio::time::timeout(TEST_TIMEOUT, system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert!(registry.handle(*DERIBIT_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[case::public(false, false)]
#[case::authenticated(true, false)]
#[case::reauthentication_failed(true, true)]
#[tokio::test]
async fn test_data_connect_waits_for_replacement_socket(
    #[case] authenticated: bool,
    #[case] fail_reauth: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.update_instruments_interval_mins = 0;
    if authenticated {
        config.api_key = Some("test_api_key".into());
        config.api_secret = Some("test_api_secret".into());
    }

    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    assert!(!client.is_connected());
    client.connect().await.unwrap();
    assert!(client.is_connected());
    wait_until_async(
        || async { *state.connection_count.lock().await == 1 },
        TEST_TIMEOUT,
    )
    .await;
    let attempts_after_connect = state.ws_upgrade_attempts.load(Ordering::SeqCst);

    state.hold_ws_upgrades.store(true, Ordering::SeqCst);
    state.disconnect_trigger.store(true, Ordering::SeqCst);
    wait_until_async(
        || async {
            *state.connection_count.lock().await == 0
                && state.ws_upgrade_attempts.load(Ordering::SeqCst) == attempts_after_connect + 1
        },
        TEST_TIMEOUT,
    )
    .await;

    assert!(!client.is_connected());
    assert!(client.is_disconnected());

    let (release_auth, auth_gate) = tokio::sync::oneshot::channel();
    *state.auth_response_gate.lock().await = Some(auth_gate);
    state.fail_auth.store(fail_reauth, Ordering::SeqCst);

    let result = {
        let mut connect_again = std::pin::pin!(client.connect());
        assert!(futures_util::poll!(connect_again.as_mut()).is_pending());
        state.disconnect_trigger.store(false, Ordering::SeqCst);
        state.hold_ws_upgrades.store(false, Ordering::SeqCst);

        if authenticated {
            tokio::select! {
                biased;
                result = connect_again.as_mut() => panic!("connect returned before authentication: {result:?}"),
                () = wait_until_async(
                    || async { state.auth_request_count.load(Ordering::Relaxed) == 2 },
                    TEST_TIMEOUT,
                ) => {},
            }
            assert!(
                futures_util::poll!(connect_again.as_mut()).is_pending(),
                "connect returned before authentication"
            );
            release_auth.send(()).unwrap();
        }

        tokio::time::timeout(Duration::from_secs(12), connect_again)
            .await
            .unwrap()
    };

    if fail_reauth {
        assert!(matches!(
            result.unwrap_err().downcast_ref::<DeribitWsError>(),
            Some(DeribitWsError::Authentication(reason)) if reason == "WebSocket re-authentication failed"
        ));
    } else {
        result.unwrap();
    }

    wait_until_async(
        || async { *state.connection_count.lock().await == 1 },
        TEST_TIMEOUT,
    )
    .await;
    assert_eq!(
        state.ws_upgrade_attempts.load(Ordering::SeqCst),
        attempts_after_connect + 1
    );
    assert_eq!(client.is_connected(), !fail_reauth);
    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    wait_until_async(
        || async { *state.connection_count.lock().await == 0 },
        TEST_TIMEOUT,
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_data_failed_auth_retry_reconnects() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.api_key = Some("test_api_key".into());
    config.api_secret = Some("test_api_secret".into());
    config.auth_timeout_secs = Some(3);
    config.update_instruments_interval_mins = 0;
    state.fail_auth.store(true, Ordering::SeqCst);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();

    let failed = client.connect().await;
    assert!(failed.is_err(), "expected auth failure, was {failed:?}");
    assert!(!client.is_connected());
    wait_until_async(
        || async { *state.connection_count.lock().await == 0 },
        TEST_TIMEOUT,
    )
    .await;

    state.fail_auth.store(false, Ordering::SeqCst);
    client
        .connect()
        .await
        .expect("retry after auth failure should connect");
    assert!(client.is_connected());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_repeated_shutdown_is_safe() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.update_instruments_interval_mins = 0;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();

    client.connect().await.unwrap();
    client.disconnect().await.unwrap();
    client.disconnect().await.unwrap();
    client.stop().unwrap();
    client.stop().unwrap();
    client.reset().unwrap();
    client.reset().unwrap();
    client.dispose().unwrap();
    client.dispose().unwrap();

    assert!(!client.is_connected());
    wait_until_async(
        || async { *state.connection_count.lock().await == 0 },
        TEST_TIMEOUT,
    )
    .await;
}

#[tokio::test]
async fn test_routed_spot_data_client_rejects_trades_and_charts_locally() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.product_types = vec![DeribitProductType::Spot];
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTC_USDC.DERIBIT");

    let trades_error =
        dispatch_subscribe(&mut client, SubscribeKind::Trades, instrument_id).unwrap_err();
    let bars_error =
        dispatch_subscribe(&mut client, SubscribeKind::Bars, instrument_id).unwrap_err();
    let trade_history_error = client
        .request_trades(RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(*DERIBIT_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap_err();
    let bar_type = BarType::from("BTC_USDC.DERIBIT-1-MINUTE-LAST-EXTERNAL");
    let bar_history_error = client
        .request_bars(RequestBars::new(
            bar_type,
            None,
            None,
            None,
            Some(*DERIBIT_CLIENT_ID),
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap_err();
    let book_channel = "book.BTC_USDC.none.10.100ms";
    dispatch_subscribe(&mut client, SubscribeKind::BookDeltas, instrument_id).unwrap();
    wait_until_async(
        || async {
            state
                .subscription_events
                .lock()
                .await
                .iter()
                .any(|(channel, subscribe)| *subscribe && channel == book_channel)
        },
        TEST_TIMEOUT,
    )
    .await;

    let channels = state.subscription_events.lock().await.clone();
    client.disconnect().await.unwrap();

    assert_eq!(
        trades_error.to_string(),
        "Deribit routed spot does not support public trades or charts for BTC_USDC.DERIBIT"
    );
    assert_eq!(bars_error.to_string(), trades_error.to_string());
    assert_eq!(trade_history_error.to_string(), trades_error.to_string());
    assert_eq!(bar_history_error.to_string(), trades_error.to_string());
    assert_eq!(
        channels
            .iter()
            .filter(|(channel, _)| channel.starts_with("trades.") || channel.starts_with("chart."))
            .count(),
        0
    );
    assert_eq!(
        channels
            .iter()
            .filter(|(channel, subscribe)| *subscribe && channel == book_channel)
            .count(),
        1
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_trades(#[values(false, true)] batch: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    let cmd = SubscribeTrades::new(
        if batch {
            vec![InstrumentId::from("UNCACHED.DERIBIT"), instrument_id]
        } else {
            vec![instrument_id]
        },
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let result = client.subscribe_trades(cmd);
    if batch {
        let error = result.unwrap_err();
        let partial = error.downcast_ref::<SubscriptionError>().unwrap();
        assert_eq!(partial.instrument_ids_accepted, vec![instrument_id]);
        assert_eq!(partial.bar_types_accepted, Vec::<BarType>::new());
        assert!(partial.source.to_string().contains("UNCACHED.DERIBIT"));
    } else {
        result.unwrap();
    }

    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        TEST_TIMEOUT,
    )
    .await;

    let event = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
        .await
        .expect("timeout waiting for event")
        .expect("channel closed");

    assert!(
        matches!(event, DataEvent::Data(Data::Trade(_))),
        "Expected Trade event, was: {event:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_combo_legs_expands_trade_channels() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_test_config(addr);
    config.product_types = vec![DeribitProductType::Future, DeribitProductType::FutureCombo];
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    state.subscription_events.lock().await.clear();

    let instrument_id = InstrumentId::from("BTC-COMBO-1.DERIBIT");
    let params = Params::new([("subscribe_combo_legs".to_string(), json!(true))].into());

    let subscribe = SubscribeTrades::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params.clone()),
    );

    client.subscribe_trades(subscribe).unwrap();

    wait_until_async(
        || async {
            subscription_event_trade_symbols(&state, true).await
                == sorted_strings(&["BTC-27DEC24", "BTC-COMBO-1", "BTC-PERPETUAL"])
        },
        TEST_TIMEOUT,
    )
    .await;

    let unsubscribe = UnsubscribeTrades::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.unsubscribe_trades(&unsubscribe).unwrap();

    wait_until_async(
        || async {
            subscription_event_trade_symbols(&state, false).await
                == sorted_strings(&["BTC-27DEC24", "BTC-COMBO-1", "BTC-PERPETUAL"])
        },
        TEST_TIMEOUT,
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_combo_legs_delivers_parent_and_leg_trades() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_test_config(addr);
    config.product_types = vec![DeribitProductType::Future, DeribitProductType::FutureCombo];
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    while rx.try_recv().is_ok() {}
    state.subscription_events.lock().await.clear();

    let instrument_id = InstrumentId::from("BTC-COMBO-1.DERIBIT");
    let params = Params::new([("subscribe_combo_legs".to_string(), json!(true))].into());

    let subscribe = SubscribeTrades::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );

    client.subscribe_trades(subscribe).unwrap();

    wait_until_async(
        || async {
            subscription_event_trade_symbols(&state, true).await
                == sorted_strings(&["BTC-27DEC24", "BTC-COMBO-1", "BTC-PERPETUAL"])
        },
        TEST_TIMEOUT,
    )
    .await;

    let trades = collect_trades(&mut rx, 3).await;
    let instrument_ids = trades
        .iter()
        .map(|trade| trade.instrument_id)
        .collect::<AHashSet<_>>();
    let expected_instrument_ids = [
        InstrumentId::from("BTC-COMBO-1.DERIBIT"),
        InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
        InstrumentId::from("BTC-27DEC24.DERIBIT"),
    ]
    .into_iter()
    .collect::<AHashSet<_>>();
    assert_eq!(instrument_ids, expected_instrument_ids,);

    let trades_by_instrument = trades
        .into_iter()
        .map(|trade| (trade.instrument_id, trade))
        .collect::<AHashMap<_, _>>();

    assert_eq!(
        trades_by_instrument
            .get(&InstrumentId::from("BTC-COMBO-1.DERIBIT"))
            .unwrap()
            .trade_id
            .to_string(),
        "900001"
    );
    assert_eq!(
        trades_by_instrument
            .get(&InstrumentId::from("BTC-PERPETUAL.DERIBIT"))
            .unwrap()
            .trade_id
            .to_string(),
        "COMBO-900002"
    );
    assert_eq!(
        trades_by_instrument
            .get(&InstrumentId::from("BTC-27DEC24.DERIBIT"))
            .unwrap()
            .trade_id
            .to_string(),
        "COMBO-900003"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_combo_legs_repeated_unsubscribes_last_reference() {
    let _capture_guard = lock_log_capture().await;
    let logger = install_capturing_debug_logger();
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_test_config(addr);
    config.product_types = vec![DeribitProductType::Future, DeribitProductType::FutureCombo];
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    state.subscription_events.lock().await.clear();

    let instrument_id = InstrumentId::from("BTC-COMBO-1.DERIBIT");
    let params = Params::new([("subscribe_combo_legs".to_string(), json!(true))].into());

    let first_command_id = UUID4::new();

    let first_subscribe = SubscribeTrades::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        first_command_id,
        UnixNanos::default(),
        None,
        Some(params.clone()),
    );

    logger.clear();
    client.subscribe_trades(first_subscribe).unwrap();

    wait_until_async(
        || async {
            subscription_event_trade_symbols(&state, true).await
                == sorted_strings(&["BTC-27DEC24", "BTC-COMBO-1", "BTC-PERPETUAL"])
        },
        TEST_TIMEOUT,
    )
    .await;

    wait_until_async(
        || async {
            logger.contains(&format!(
                "Processed trade subscription batch: command_id={first_command_id}, \
                 requests=3, instrument=BTC-COMBO-1.DERIBIT"
            ))
        },
        TEST_TIMEOUT,
    )
    .await;

    state.subscription_events.lock().await.clear();

    let second_command_id = UUID4::new();

    let second_subscribe = SubscribeTrades::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        second_command_id,
        UnixNanos::default(),
        None,
        Some(params),
    );

    logger.clear();
    client.subscribe_trades(second_subscribe).unwrap();

    wait_until_async(
        || async {
            logger.contains(&format!(
                "Processed trade subscription batch: command_id={second_command_id}, \
                 requests=3, instrument=BTC-COMBO-1.DERIBIT"
            ))
        },
        TEST_TIMEOUT,
    )
    .await;

    assert!(state.subscription_events.lock().await.is_empty());

    let unsubscribe_command_id = UUID4::new();

    let unsubscribe = UnsubscribeTrades::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        unsubscribe_command_id,
        UnixNanos::default(),
        None,
        None,
    );

    logger.clear();
    client.unsubscribe_trades(&unsubscribe).unwrap();

    wait_until_async(
        || async {
            logger.contains(&format!(
                "Processed trade unsubscription batch: command_id={unsubscribe_command_id}, \
                 requests=3, instrument=BTC-COMBO-1.DERIBIT"
            ))
        },
        TEST_TIMEOUT,
    )
    .await;

    assert!(state.subscription_events.lock().await.is_empty());

    client.unsubscribe_trades(&unsubscribe).unwrap();

    wait_until_async(
        || async {
            subscription_event_trade_symbols(&state, false).await
                == sorted_strings(&["BTC-27DEC24", "BTC-COMBO-1", "BTC-PERPETUAL"])
        },
        TEST_TIMEOUT,
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[case(None)]
#[case(Some(false))]
#[tokio::test]
async fn test_data_client_subscribe_combo_legs_requires_opt_in(#[case] opt_in: Option<bool>) {
    let _capture_guard = lock_log_capture().await;
    let logger = install_capturing_debug_logger();
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_test_config(addr);
    config.product_types = vec![DeribitProductType::Future, DeribitProductType::FutureCombo];
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    state.subscription_events.lock().await.clear();

    let instrument_id = InstrumentId::from("BTC-COMBO-1.DERIBIT");

    let params = opt_in
        .map(|value| Params::new([("subscribe_combo_legs".to_string(), json!(value))].into()));

    let command_id = UUID4::new();

    let subscribe = SubscribeTrades::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        command_id,
        UnixNanos::default(),
        None,
        params,
    );

    logger.clear();
    client.subscribe_trades(subscribe).unwrap();

    wait_until_async(
        || async {
            let events = state.subscription_events.lock().await;
            events.iter().any(|(channel, is_subscribe)| {
                *is_subscribe && trade_symbol_from_channel(channel) == Some("BTC-COMBO-1")
            })
        },
        TEST_TIMEOUT,
    )
    .await;

    wait_until_async(
        || async {
            logger.contains(&format!(
                "Processed trade subscription batch: command_id={command_id}, \
                 requests=1, instrument=BTC-COMBO-1.DERIBIT"
            ))
        },
        TEST_TIMEOUT,
    )
    .await;

    let events = state.subscription_events.lock().await;
    let subscribed = events
        .iter()
        .filter(|(_, is_subscribe)| *is_subscribe)
        .filter_map(|(channel, _)| trade_symbol_from_channel(channel))
        .collect::<Vec<_>>();

    assert_eq!(subscribed, vec!["BTC-COMBO-1"]);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_combo_legs_after_lazy_loading_combo() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_test_config(addr);
    config.auto_load_missing_instruments = true;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    state.subscription_events.lock().await.clear();

    let instrument_id = InstrumentId::from("BTC-COMBO-1.DERIBIT");
    let params = Params::new([("subscribe_combo_legs".to_string(), json!(true))].into());

    let subscribe = SubscribeTrades::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );

    client.subscribe_trades(subscribe).unwrap();

    wait_until_async(
        || async {
            let subscribed = subscription_event_trade_symbols(&state, true).await;

            subscribed.iter().any(|i: &String| i == "BTC-COMBO-1")
                && subscribed.iter().any(|i: &String| i == "BTC-PERPETUAL")
                && subscribed.iter().any(|i: &String| i == "BTC-27DEC24")
        },
        TEST_TIMEOUT,
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_quotes() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    let cmd = SubscribeQuotes::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_quotes(cmd).unwrap();

    wait_until_async(
        || async {
            state
                .subscription_events
                .lock()
                .await
                .iter()
                .any(|(topic, _)| topic.contains("quote."))
        },
        TEST_TIMEOUT,
    )
    .await;

    let event = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
        .await
        .expect("timeout waiting for event")
        .expect("channel closed");

    assert!(
        matches!(event, DataEvent::Data(Data::Quote(_))),
        "Expected Quote event, was: {event:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::deltas(SubscribeKind::BookDeltas)]
#[case::depth(SubscribeKind::BookDepth)]
#[tokio::test]
async fn test_data_client_subscribe_book(#[case] kind: SubscribeKind) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    dispatch_subscribe(&mut client, kind, instrument_id).unwrap();

    wait_until_async(
        || async {
            state
                .subscription_events
                .lock()
                .await
                .iter()
                .any(|(topic, _)| topic.contains("book."))
        },
        TEST_TIMEOUT,
    )
    .await;

    let event = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
        .await
        .expect("timeout waiting for event")
        .expect("channel closed");

    match (kind, event) {
        (SubscribeKind::BookDeltas, DataEvent::Data(Data::BookDeltas(deltas))) => {
            assert_eq!(deltas.sequence, 136_725_664_747);
            assert_eq!(deltas.deltas.len(), 21);
        }
        (SubscribeKind::BookDepth, DataEvent::Data(Data::BookDepth(depth))) => {
            assert_eq!(depth.instrument_id, instrument_id);
            assert_eq!(depth.sequence, 136_725_664_747);
            assert_eq!(depth.bids.len(), 10);
            assert_eq!(depth.asks.len(), 10);
            assert_eq!(depth.bids[0].price.as_decimal(), dec!(89532.5));
            assert_eq!(depth.bids[0].size.as_decimal(), dec!(254900));
            assert_eq!(depth.asks[0].price.as_decimal(), dec!(89533));
            assert_eq!(depth.asks[0].size.as_decimal(), dec!(91570));
        }
        (_, event) => panic!("unexpected book event: {event:?}"),
    }

    assert!(rx.try_recv().is_err());

    client.disconnect().await.unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let kind_reconnected = if matches!(kind, SubscribeKind::BookDepth) {
        SubscribeKind::BookDeltas
    } else {
        SubscribeKind::BookDepth
    };

    dispatch_subscribe(&mut client, kind_reconnected, instrument_id).unwrap();
    let event = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
        .await
        .expect("timeout waiting for book after reconnect")
        .expect("channel closed");

    match (kind_reconnected, event) {
        (SubscribeKind::BookDeltas, DataEvent::Data(Data::BookDeltas(deltas))) => {
            assert_eq!(deltas.instrument_id, instrument_id);
            assert_eq!(deltas.sequence, 136_725_664_747);
            assert_eq!(deltas.deltas.len(), 21);
        }
        (SubscribeKind::BookDepth, DataEvent::Data(Data::BookDepth(depth))) => {
            assert_eq!(depth.instrument_id, instrument_id);
            assert_eq!(depth.sequence, 136_725_664_747);
            assert_eq!(depth.bids.len(), 10);
            assert_eq!(depth.asks.len(), 10);
        }
        (_, event) => panic!("unexpected book event after reconnect: {event:?}"),
    }

    client.disconnect().await.unwrap();
}

#[derive(Debug)]
struct BookSubscriber {
    core: DataActorCore,
}

nautilus_actor!(BookSubscriber);

impl DataActor for BookSubscriber {}

#[derive(Debug)]
struct PublicBookClientFactory;

impl DataClientFactory for PublicBookClientFactory {
    fn create(
        &self,
        name: &str,
        config: &dyn ClientConfig,
        _cache: CacheView,
        _clock: Rc<RefCell<dyn Clock>>,
    ) -> anyhow::Result<Box<dyn DataClient>> {
        let config = config
            .as_any()
            .downcast_ref::<DeribitDataClientConfig>()
            .unwrap()
            .clone();
        Ok(Box::new(public_book_data_client(
            ClientId::from(name),
            config,
        )?))
    }

    fn name(&self) -> &str {
        DERIBIT
    }

    fn config_type(&self) -> &'static str {
        "DeribitDataClientConfig"
    }
}

fn public_book_data_client(
    client_id: ClientId,
    mut config: DeribitDataClientConfig,
) -> anyhow::Result<DeribitDataClient> {
    let ws_client = DeribitWebSocketClient::new_unauthenticated(
        config.base_url_ws.clone(),
        config.heartbeat_interval_secs,
        config.environment,
    )?;
    config.api_key = Some("fixture_key".into());
    config.api_secret = Some("fixture_secret".into());
    let mut client = DeribitDataClient::new(client_id, config)?;
    client.ws_client = Some(ws_client);
    Ok(client)
}

async fn wait_for_subscription(state: &TestServerState, topic: &str) {
    wait_until_async(
        || async {
            state
                .subscription_events
                .lock()
                .await
                .iter()
                .any(|(channel, acquired)| *acquired && channel == topic)
        },
        TEST_TIMEOUT,
    )
    .await;
}

async fn assert_book_subscriptions(state: &TestServerState, expected: &[(&str, bool)]) {
    wait_until_async(
        || async {
            state
                .subscription_events
                .lock()
                .await
                .iter()
                .filter(|(channel, _)| channel.starts_with("book."))
                .count()
                >= expected.len()
        },
        TEST_TIMEOUT,
    )
    .await;

    let events = state.subscription_events.lock().await;

    let books: Vec<_> = events
        .iter()
        .filter_map(|(channel, acquired)| {
            channel
                .starts_with("book.")
                .then_some((channel.as_str(), *acquired))
        })
        .collect();

    assert_eq!(books, expected);
}

#[rstest]
#[case::explicit(false)]
#[case::retirement(true)]
#[tokio::test]
async fn test_grouped_book_deltas_final_release(#[case] retire: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)
        .unwrap()
        .with_delay_post_stop_secs(0)
        .add_data_client(
            None,
            Box::new(PublicBookClientFactory),
            Box::new(create_test_config(addr)),
        )
        .unwrap()
        .build()
        .unwrap();

    let first = ActorId::from("BookDeltas-001");
    let second = ActorId::from("BookDeltas-002");
    let depth = ActorId::from("BookDepth-001");
    for actor_id in [first, second, depth] {
        node.add_actor(BookSubscriber {
            core: DataActorCore::new(DataActorConfig {
                actor_id: Some(actor_id),
                ..Default::default()
            }),
        })
        .unwrap();
    }

    tokio::time::timeout(TEST_TIMEOUT, node.start())
        .await
        .unwrap()
        .unwrap();
    replace_data_cmd_sender(Arc::new(SyncDataCommandSender));

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let client_id = Some(*DERIBIT_CLIENT_ID);
    let deltas_topic = "book.BTC-PERPETUAL.none.20.100ms";
    let depth_topic = "book.BTC-PERPETUAL.none.10.100ms";

    for actor_id in [first, second] {
        get_actor_unchecked::<BookSubscriber>(&actor_id.inner()).subscribe_book_deltas(
            instrument_id,
            BookType::L2_MBP,
            NonZeroUsize::new(20),
            client_id,
            false,
            None,
        );
    }

    drain_data_cmd_queue();
    wait_for_subscription(&state, deltas_topic).await;

    get_actor_unchecked::<BookSubscriber>(&depth.inner()).subscribe_book_depth(
        instrument_id,
        BookType::L2_MBP,
        NonZeroUsize::new(10),
        client_id,
        false,
        None,
    );
    drain_data_cmd_queue();
    wait_for_subscription(&state, depth_topic).await;

    node.kernel()
        .trader()
        .borrow_mut()
        .remove_actor(&first)
        .unwrap();
    get_actor_unchecked::<BookSubscriber>(&depth.inner()).subscribe_quotes(
        instrument_id,
        client_id,
        None,
    );
    drain_data_cmd_queue();
    wait_for_subscription(&state, "quote.BTC-PERPETUAL").await;
    let acquired = [(deltas_topic, true), (depth_topic, true)];
    assert_book_subscriptions(&state, &acquired).await;
    assert_eq!(
        node.kernel().data_engine().subscribed_book_deltas(),
        [instrument_id]
    );

    if retire {
        node.kernel()
            .trader()
            .borrow_mut()
            .remove_actor(&second)
            .unwrap();
    } else {
        get_actor_unchecked::<BookSubscriber>(&second.inner()).unsubscribe_book_deltas(
            instrument_id,
            client_id,
            None,
        );
    }

    drain_data_cmd_queue();
    let mut expected = acquired.to_vec();
    expected.push((deltas_topic, false));
    assert_book_subscriptions(&state, &expected).await;
    assert!(
        node.kernel()
            .data_engine()
            .subscribed_book_deltas()
            .is_empty()
    );
    assert_eq!(
        node.kernel().data_engine().subscribed_book_depth(),
        [instrument_id]
    );

    let attempts = state.ws_upgrade_attempts.load(Ordering::Relaxed);
    state.hold_ws_upgrades.store(true, Ordering::Relaxed);
    state.disconnect_trigger.store(true, Ordering::Relaxed);
    wait_until_async(
        || async {
            *state.connection_count.lock().await == 0
                && state.ws_upgrade_attempts.load(Ordering::Relaxed) > attempts
        },
        TEST_TIMEOUT,
    )
    .await;

    state.disconnect_trigger.store(false, Ordering::Relaxed);
    state.hold_ws_upgrades.store(false, Ordering::Relaxed);
    expected.push((depth_topic, true));
    assert_book_subscriptions(&state, &expected).await;
    get_actor_unchecked::<BookSubscriber>(&depth.inner()).subscribe_trades(
        instrument_id,
        client_id,
        None,
    );
    drain_data_cmd_queue();
    wait_for_subscription(&state, "trades.BTC-PERPETUAL.100ms").await;

    assert_book_subscriptions(&state, &expected).await;
    tokio::time::timeout(TEST_TIMEOUT, node.stop())
        .await
        .unwrap()
        .unwrap();
}

fn book_deltas_subscription(
    instrument_id: InstrumentId,
    depth: Option<usize>,
    params: Option<Params>,
) -> SubscribeBookDeltas {
    SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        depth.and_then(NonZeroUsize::new),
        false,
        None,
        params,
    )
}

fn book_deltas_release(cmd: SubscribeBookDeltas) -> UnsubscribeBookDeltas {
    let UnsubscribeCommand::BookDeltas(release) = SubscribeCommand::BookDeltas(cmd)
        .into_unsubscribe(UUID4::new(), UnixNanos::default(), None)
    else {
        unreachable!()
    };

    release
}

#[rstest]
#[tokio::test]
async fn test_book_deltas_direct_references_and_depth_selectors() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let depth_20 = "book.BTC-PERPETUAL.none.20.100ms";
    let depth_10 = "book.BTC-PERPETUAL.none.10.100ms";
    let typed = book_deltas_subscription(instrument_id, Some(20), None);
    let repeated = book_deltas_subscription(instrument_id, Some(20), None);
    let venue_params = |depth| Some(serde_json::from_value(json!({"depth": depth})).unwrap());
    let same_channel = book_deltas_subscription(instrument_id, None, venue_params(20));
    let different_channel = book_deltas_subscription(instrument_id, None, venue_params(10));
    for cmd in [&typed, &typed, &repeated, &same_channel, &different_channel] {
        client.subscribe_book_deltas(cmd.clone()).unwrap();
    }

    let mut expected = vec![(depth_20, true), (depth_10, true)];
    assert_book_subscriptions(&state, &expected).await;

    let ambiguous = book_deltas_subscription(instrument_id, Some(10), None);
    let error = client.subscribe_book_deltas(ambiguous).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Conflicting Deribit book delta channels for {instrument_id}: {depth_20} and {depth_10} have the same unsubscribe parameters"
        )
    );

    for cmd in [typed, repeated] {
        client
            .unsubscribe_book_deltas(&book_deltas_release(cmd))
            .unwrap();
    }

    dispatch_subscribe(&mut client, SubscribeKind::Quotes, instrument_id).unwrap();
    wait_for_subscription(&state, "quote.BTC-PERPETUAL").await;
    assert_book_subscriptions(&state, &expected).await;

    client
        .unsubscribe_book_deltas(&book_deltas_release(same_channel))
        .unwrap();
    expected.push((depth_20, false));
    assert_book_subscriptions(&state, &expected).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(different_channel))
        .unwrap();
    expected.push((depth_10, false));
    assert_book_subscriptions(&state, &expected).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::typed_first(true)]
#[case::explicit_first(false)]
#[tokio::test]
async fn test_book_deltas_duplicate_release_keeps_other_route(#[case] typed_first: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let typed = book_deltas_subscription(instrument_id, Some(20), None);
    let explicit = book_deltas_subscription(
        instrument_id,
        None,
        Some(serde_json::from_value(json!({"depth": 10})).unwrap()),
    );
    let depth_20 = "book.BTC-PERPETUAL.none.20.100ms";
    let depth_10 = "book.BTC-PERPETUAL.none.10.100ms";
    client.subscribe_book_deltas(typed.clone()).unwrap();
    client.subscribe_book_deltas(explicit.clone()).unwrap();
    let mut expected = vec![(depth_20, true), (depth_10, true)];
    assert_book_subscriptions(&state, &expected).await;

    let (first, first_topic, second, second_topic) = if typed_first {
        (typed, depth_20, explicit, depth_10)
    } else {
        (explicit, depth_10, typed, depth_20)
    };

    let release = book_deltas_release(first);
    client.unsubscribe_book_deltas(&release).unwrap();
    expected.push((first_topic, false));
    assert_book_subscriptions(&state, &expected).await;

    client.unsubscribe_book_deltas(&release).unwrap();
    dispatch_subscribe(&mut client, SubscribeKind::Quotes, instrument_id).unwrap();
    wait_for_subscription(&state, "quote.BTC-PERPETUAL").await;
    assert_book_subscriptions(&state, &expected).await;

    client
        .unsubscribe_book_deltas(&book_deltas_release(second))
        .unwrap();
    expected.push((second_topic, false));
    assert_book_subscriptions(&state, &expected).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_book_deltas_reacquire_raw_after_transport_reference_lost() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.api_key = Some("test_key".into());
    config.api_secret = Some("test_secret".into());
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let topic = "book.BTC-PERPETUAL.raw";
    let first = book_deltas_subscription(instrument_id, None, None);
    client.subscribe_book_deltas(first.clone()).unwrap();
    wait_for_subscription(&state, topic).await;

    // Reauthentication exhaustion also removes the raw transport reference
    client
        .ws_client
        .as_ref()
        .unwrap()
        .unsubscribe(vec![topic.to_string()])
        .await
        .unwrap();
    assert_book_subscriptions(&state, &[(topic, true), (topic, false)]).await;

    let second = book_deltas_subscription(instrument_id, None, None);
    client.subscribe_book_deltas(second.clone()).unwrap();
    assert_book_subscriptions(&state, &[(topic, true), (topic, false), (topic, true)]).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(first))
        .unwrap();
    dispatch_subscribe(&mut client, SubscribeKind::Quotes, instrument_id).unwrap();
    wait_for_subscription(&state, "quote.BTC-PERPETUAL").await;
    assert_book_subscriptions(&state, &[(topic, true), (topic, false), (topic, true)]).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(second))
        .unwrap();
    assert_book_subscriptions(
        &state,
        &[(topic, true), (topic, false), (topic, true), (topic, false)],
    )
    .await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_book_deltas_reject_raw_before_loading_uncached_instrument() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.instruments_response.lock().await = Some(instruments_body(&[]));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.auto_load_missing_instruments = true;
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let params = Some(serde_json::from_value(json!({"interval": "raw"})).unwrap());
    let error = client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, None, params))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Authentication error: Raw streams require authentication. Call authenticate() first."
    );
    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        0
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::shared_reference(false)]
#[case::fresh_session(true)]
#[tokio::test]
async fn test_book_deltas_release_preserves_shared_depth_topic(#[case] reconnect: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let topic = "book.BTC-PERPETUAL.none.10.100ms";
    let cmd = book_deltas_subscription(instrument_id, Some(10), None);
    client.subscribe_book_deltas(cmd.clone()).unwrap();
    wait_for_subscription(&state, topic).await;

    let mut expected = vec![(topic, true)];

    if reconnect {
        client.disconnect().await.unwrap();
        client.connect().await.unwrap();
        expected.push((topic, true));
    }

    dispatch_subscribe(&mut client, SubscribeKind::BookDepth, instrument_id).unwrap();
    wait_until_async(|| async { client.command_tasks.is_empty() }, TEST_TIMEOUT).await;
    assert_book_subscriptions(&state, &expected).await;

    client
        .unsubscribe_book_deltas(&book_deltas_release(cmd))
        .unwrap();
    dispatch_subscribe(&mut client, SubscribeKind::Quotes, instrument_id).unwrap();
    wait_for_subscription(&state, "quote.BTC-PERPETUAL").await;

    let independent = UnsubscribeBookDepth::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    assert_book_subscriptions(&state, &expected).await;
    client.unsubscribe_book_depth(&independent).unwrap();
    expected.push((topic, false));
    assert_book_subscriptions(&state, &expected).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_book_deltas_retry_retains_channel_after_reauthentication() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.instruments_response.lock().await = Some(instruments_body(&[]));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.api_key = Some("test_key".into());
    config.api_secret = Some("test_secret".into());
    config.auto_load_missing_instruments = true;
    config.max_retries = 0;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    assert_eq!(state.auth_request_count.load(Ordering::Relaxed), 1);

    let (release_auth, gate) = tokio::sync::oneshot::channel();
    *state.auth_response_gate.lock().await = Some(gate);
    let attempts = state.ws_upgrade_attempts.load(Ordering::SeqCst);
    state.hold_ws_upgrades.store(true, Ordering::SeqCst);
    state.disconnect_trigger.store(true, Ordering::SeqCst);
    wait_until_async(
        || async {
            *state.connection_count.lock().await == 0
                && state.ws_upgrade_attempts.load(Ordering::SeqCst) > attempts
        },
        TEST_TIMEOUT,
    )
    .await;

    state.disconnect_trigger.store(false, Ordering::SeqCst);
    state.hold_ws_upgrades.store(false, Ordering::SeqCst);
    wait_until_async(
        || async { state.auth_request_count.load(Ordering::Relaxed) == 2 },
        TEST_TIMEOUT,
    )
    .await;
    assert!(!client.ws_client.as_ref().unwrap().is_authenticated());

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let topic = "book.BTC-PERPETUAL.none.20.100ms";
    let first = book_deltas_subscription(instrument_id, Some(20), None);
    state.fail_get_instrument.store(true, Ordering::Relaxed);
    client.subscribe_book_deltas(first.clone()).unwrap();
    wait_until_async(|| async { client.command_tasks.is_empty() }, TEST_TIMEOUT).await;
    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        1
    );
    assert_book_subscriptions(&state, &[]).await;

    release_auth.send(()).unwrap();
    client.connect().await.unwrap();
    assert!(client.ws_client.as_ref().unwrap().is_authenticated());
    state.fail_get_instrument.store(false, Ordering::Relaxed);
    client.subscribe_book_deltas(first.clone()).unwrap();
    assert_book_subscriptions(&state, &[(topic, true)]).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(first))
        .unwrap();
    assert_book_subscriptions(&state, &[(topic, true), (topic, false)]).await;
    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        2
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::retry_same_acquisition(false)]
#[case::distinct_acquisition(true)]
#[tokio::test]
async fn test_book_deltas_reacquire_after_lazy_load_failure(#[case] distinct: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.instruments_response.lock().await = Some(instruments_body(&[]));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.auto_load_missing_instruments = true;
    config.max_retries = 0;
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let topic = "book.BTC-PERPETUAL.none.20.100ms";
    let first = book_deltas_subscription(instrument_id, Some(20), None);
    let (release_load, gate) = tokio::sync::oneshot::channel();
    *state.instrument_response_gate.lock().await = Some(gate);
    state.fail_get_instrument.store(true, Ordering::Relaxed);
    client.subscribe_book_deltas(first.clone()).unwrap();
    wait_until_async(
        || async { state.instrument_response_gate.lock().await.is_none() },
        TEST_TIMEOUT,
    )
    .await;
    client.subscribe_book_deltas(first.clone()).unwrap();
    release_load.send(()).unwrap();
    wait_until_async(|| async { client.command_tasks.is_empty() }, TEST_TIMEOUT).await;
    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        1
    );
    assert_book_subscriptions(&state, &[]).await;

    let next = if distinct {
        book_deltas_subscription(instrument_id, Some(20), None)
    } else {
        first.clone()
    };

    state.fail_get_instrument.store(false, Ordering::Relaxed);
    client.subscribe_book_deltas(next.clone()).unwrap();
    assert_book_subscriptions(&state, &[(topic, true)]).await;
    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        2
    );

    if distinct {
        client
            .unsubscribe_book_deltas(&book_deltas_release(first))
            .unwrap();
        dispatch_subscribe(&mut client, SubscribeKind::Quotes, instrument_id).unwrap();
        wait_for_subscription(&state, "quote.BTC-PERPETUAL").await;
        assert_book_subscriptions(&state, &[(topic, true)]).await;
    }

    client
        .unsubscribe_book_deltas(&book_deltas_release(next))
        .unwrap();
    assert_book_subscriptions(&state, &[(topic, true), (topic, false)]).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_book_deltas_failed_acquisition_preserves_release_selector() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.instruments_response.lock().await = Some(instruments_body(&[]));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.auto_load_missing_instruments = true;
    config.max_retries = 0;
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let depth_10 = "book.BTC-PERPETUAL.none.10.100ms";
    let depth_20 = "book.BTC-PERPETUAL.none.20.100ms";
    let depth_1 = "book.BTC-PERPETUAL.none.1.100ms";
    let first = book_deltas_subscription(instrument_id, Some(10), None);
    let next = book_deltas_subscription(instrument_id, Some(20), None);
    let explicit = book_deltas_subscription(
        instrument_id,
        None,
        Some(serde_json::from_value(json!({"depth": 1})).unwrap()),
    );
    state.fail_get_instrument.store(true, Ordering::Relaxed);
    client.subscribe_book_deltas(first.clone()).unwrap();
    wait_until_async(|| async { client.command_tasks.is_empty() }, TEST_TIMEOUT).await;
    assert_book_subscriptions(&state, &[]).await;
    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        1
    );

    state.fail_get_instrument.store(false, Ordering::Relaxed);
    let error = client.subscribe_book_deltas(next.clone()).unwrap_err();
    assert_eq!(
        error.to_string(),
        format!(
            "Conflicting Deribit book delta channels for {instrument_id}: {depth_10} and {depth_20} have the same unsubscribe parameters"
        )
    );
    client.subscribe_book_deltas(explicit.clone()).unwrap();
    assert_book_subscriptions(&state, &[(depth_1, true)]).await;

    let release = book_deltas_release(first);
    assert_eq!(release.correlation_id, None);
    client.unsubscribe_book_deltas(&release).unwrap();
    client.subscribe_book_deltas(next.clone()).unwrap();
    assert_book_subscriptions(&state, &[(depth_1, true), (depth_20, true)]).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(next))
        .unwrap();
    client
        .unsubscribe_book_deltas(&book_deltas_release(explicit))
        .unwrap();
    assert_book_subscriptions(
        &state,
        &[
            (depth_1, true),
            (depth_20, true),
            (depth_20, false),
            (depth_1, false),
        ],
    )
    .await;
    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        2
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_book_deltas_lazy_load_uses_concurrently_cached_instrument() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.instruments_response.lock().await = Some(instruments_body(&[]));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.auto_load_missing_instruments = true;
    config.max_retries = 0;
    config.http_timeout_secs = 20;
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let topic = "book.BTC-PERPETUAL.none.20.100ms";
    let (release_load, gate) = tokio::sync::oneshot::channel();
    *state.instrument_response_gate.lock().await = Some(gate);
    let first = book_deltas_subscription(instrument_id, Some(20), None);
    client.subscribe_book_deltas(first.clone()).unwrap();
    wait_until_async(
        || async { state.instrument_response_gate.lock().await.is_none() },
        TEST_TIMEOUT,
    )
    .await;

    dispatch_subscribe(&mut client, SubscribeKind::Quotes, instrument_id).unwrap();
    wait_for_subscription(&state, "quote.BTC-PERPETUAL").await;
    let second = book_deltas_subscription(instrument_id, Some(20), None);
    client.subscribe_book_deltas(second.clone()).unwrap();
    assert_book_subscriptions(&state, &[(topic, true)]).await;

    state.fail_get_instrument.store(true, Ordering::Relaxed);
    release_load.send(()).unwrap();
    wait_until_async(|| async { client.command_tasks.is_empty() }, TEST_TIMEOUT).await;

    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        2
    );
    assert_book_subscriptions(&state, &[(topic, true)]).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(first))
        .unwrap();
    dispatch_subscribe(&mut client, SubscribeKind::Trades, instrument_id).unwrap();
    wait_for_subscription(&state, "trades.BTC-PERPETUAL.100ms").await;
    assert_book_subscriptions(&state, &[(topic, true)]).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(second))
        .unwrap();
    assert_book_subscriptions(&state, &[(topic, true), (topic, false)]).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_book_deltas_release_and_reacquire_during_lazy_load() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.instruments_response.lock().await = Some(instruments_body(&[]));
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.auto_load_missing_instruments = true;
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let topic = "book.BTC-PERPETUAL.none.20.100ms";
    let (release_load, gate) = tokio::sync::oneshot::channel();
    *state.instrument_response_gate.lock().await = Some(gate);
    let first = book_deltas_subscription(instrument_id, Some(20), None);
    client.subscribe_book_deltas(first.clone()).unwrap();
    wait_until_async(
        || async { state.instrument_response_gate.lock().await.is_none() },
        TEST_TIMEOUT,
    )
    .await;

    client
        .unsubscribe_book_deltas(&book_deltas_release(first))
        .unwrap();
    let second = book_deltas_subscription(instrument_id, Some(20), None);
    client.subscribe_book_deltas(second.clone()).unwrap();
    assert_book_subscriptions(&state, &[(topic, true)]).await;
    release_load.send(()).unwrap();
    wait_until_async(|| async { client.command_tasks.is_empty() }, TEST_TIMEOUT).await;

    client
        .unsubscribe_book_deltas(&book_deltas_release(second))
        .unwrap();
    let third = book_deltas_subscription(instrument_id, Some(20), None);
    client.subscribe_book_deltas(third.clone()).unwrap();
    let mut expected = vec![(topic, true), (topic, false), (topic, true)];
    assert_book_subscriptions(&state, &expected).await;

    client
        .unsubscribe_book_deltas(&book_deltas_release(third))
        .unwrap();
    expected.push((topic, false));
    assert_book_subscriptions(&state, &expected).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::raw(None, None, true, "book.BTC-PERPETUAL.raw")]
#[case::raw_with_unused_group(None, Some(json!({"interval": "raw", "group": null})), true, "book.BTC-PERPETUAL.raw")]
#[case::grouped(None, Some(json!({"group": "5", "interval": "agg2", "depth": 1})), false, "book.BTC-PERPETUAL.5.1.agg2")]
#[case::grouped_with_fallback_group(None, Some(json!({"group": 5})), false, "book.BTC-PERPETUAL.none.10.100ms")]
#[case::grouped_with_fallback_depth(None, Some(json!({"depth": -1})), false, "book.BTC-PERPETUAL.none.10.100ms")]
#[tokio::test]
async fn test_book_deltas_release_retains_selected_channel(
    #[case] depth: Option<usize>,
    #[case] params: Option<Value>,
    #[case] authenticated: bool,
    #[case] topic: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    if authenticated {
        config.api_key = Some("test_key".into());
        config.api_secret = Some("test_secret".into());
    }

    let mut client = if authenticated {
        DeribitDataClient::new(*DERIBIT_CLIENT_ID, config)
    } else {
        public_book_data_client(*DERIBIT_CLIENT_ID, config)
    }
    .unwrap();

    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let cmd = book_deltas_subscription(
        instrument_id,
        depth,
        params.map(|v| serde_json::from_value(v).unwrap()),
    );
    client.subscribe_book_deltas(cmd.clone()).unwrap();
    wait_for_subscription(&state, topic).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(cmd))
        .unwrap();
    assert_book_subscriptions(&state, &[(topic, true), (topic, false)]).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_book_deltas_typed_depth_preserves_null_release_selector() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let depth_10 = "book.BTC-PERPETUAL.none.10.100ms";
    let depth_20 = "book.BTC-PERPETUAL.none.20.100ms";
    let omitted = book_deltas_subscription(instrument_id, None, None);
    let explicit = book_deltas_subscription(
        instrument_id,
        Some(20),
        Some(serde_json::from_value(json!({"depth": null})).unwrap()),
    );
    client.subscribe_book_deltas(omitted.clone()).unwrap();
    client.subscribe_book_deltas(explicit.clone()).unwrap();
    let mut expected = vec![(depth_10, true), (depth_20, true)];
    assert_book_subscriptions(&state, &expected).await;

    client
        .unsubscribe_book_deltas(&book_deltas_release(explicit))
        .unwrap();
    expected.push((depth_20, false));
    assert_book_subscriptions(&state, &expected).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(omitted))
        .unwrap();
    expected.push((depth_10, false));
    assert_book_subscriptions(&state, &expected).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::negative_depth(json!({"depth": -1}))]
#[case::non_string_group(json!({"group": 5}))]
#[tokio::test]
async fn test_book_deltas_nonmatching_release_preserves_route(#[case] params: Value) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let topic = "book.BTC-PERPETUAL.none.20.100ms";
    let valid = book_deltas_subscription(instrument_id, Some(20), None);

    let nonmatching = SubscribeBookDeltas {
        params: Some(serde_json::from_value(params).unwrap()),
        ..valid.clone()
    };

    client.subscribe_book_deltas(valid.clone()).unwrap();
    assert_book_subscriptions(&state, &[(topic, true)]).await;

    client
        .unsubscribe_book_deltas(&book_deltas_release(nonmatching))
        .unwrap();
    dispatch_subscribe(&mut client, SubscribeKind::Quotes, instrument_id).unwrap();
    wait_for_subscription(&state, "quote.BTC-PERPETUAL").await;
    assert_book_subscriptions(&state, &[(topic, true)]).await;
    client
        .unsubscribe_book_deltas(&book_deltas_release(valid))
        .unwrap();
    assert_book_subscriptions(&state, &[(topic, true), (topic, false)]).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[cfg_attr(target_pointer_width = "64", case::typed_overflow(Some((1_usize << 32) + 20), None, "Deribit book depth exceeds the supported integer range"))]
#[case::parameter_overflow(None, Some(json!({"depth": (1_u64 << 32) + 10})), "Deribit book depth exceeds the supported integer range")]
#[case::unsupported_depth(Some(2), None, "invalid depth 2, supported depths are [1, 10, 20]")]
#[case::unknown_interval(None, Some(json!({"interval": "250ms"})), "invalid Deribit book interval \"250ms\"")]
#[case::non_string_interval(None, Some(json!({"interval": 100})), "book interval must be a string")]
#[case::unauthenticated_raw(None, Some(json!({"interval": "raw"})), "Authentication error: Raw streams require authentication. Call authenticate() first.")]
#[tokio::test]
async fn test_book_deltas_reject_invalid_channel_parameters(
    #[case] depth: Option<usize>,
    #[case] params: Option<Value>,
    #[case] error: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = public_book_data_client(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let cmd = book_deltas_subscription(
        instrument_id,
        depth,
        params.map(|v| serde_json::from_value(v).unwrap()),
    );
    let result = client.subscribe_book_deltas(cmd);
    let valid = book_deltas_subscription(instrument_id, Some(20), None);
    client.subscribe_book_deltas(valid).unwrap();

    assert_eq!(result.unwrap_err().to_string(), error);
    assert_book_subscriptions(&state, &[("book.BTC-PERPETUAL.none.20.100ms", true)]).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_reset_clears_state() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();

    client.reset().unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    assert!(client.is_connected());

    client.reset().unwrap();
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_subscribe_quotes_uncached_instrument_fails_fast() {
    // Bug #4035: subscribing to an instrument that has not been preloaded must not
    // silently succeed and then have its frames dropped at the WebSocket handler.
    // Default `auto_load_missing_instruments=false` means subscribe should error up front.
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr); // product_types=[Future] -> option not preloaded
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let option_id = InstrumentId::from("BTC-27DEC24-100000-C.DERIBIT");

    let cmd = SubscribeQuotes::new(
        option_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let err = client
        .subscribe_quotes(cmd)
        .expect_err("expected subscribe to error on uncached instrument");
    let msg = err.to_string();
    assert!(
        msg.contains("auto_load_missing_instruments"),
        "error should reference the config flag, was: {msg}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case(SubscribeKind::Trades, "trades")]
#[case(SubscribeKind::Bars, "bars")]
#[tokio::test]
async fn test_routed_spot_lazy_load_rejects_public_trades(
    #[case] kind: SubscribeKind,
    #[case] description: &str,
) {
    let _capture_guard = lock_log_capture().await;
    let logger = install_capturing_debug_logger();
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.auto_load_missing_instruments = true;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTC_USDC.DERIBIT");
    let expected_error = format!(
        "Failed to subscribe to {description} for {instrument_id}: Subscribe error: \
         Deribit routed spot does not support public trades or charts for {instrument_id}"
    );

    dispatch_subscribe(&mut client, kind, instrument_id).unwrap();
    wait_until_async(|| async { logger.contains(&expected_error) }, TEST_TIMEOUT).await;
    let channels = state.subscription_events.lock().await.clone();
    client.disconnect().await.unwrap();

    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        1
    );
    assert_eq!(
        channels
            .iter()
            .filter(|(channel, _)| channel.starts_with("trades.") || channel.starts_with("chart."))
            .count(),
        0
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_quotes_uncached_instrument_lazy_loads() {
    // Bug #4035: when `auto_load_missing_instruments=true`, subscribe accepts an
    // uncached instrument, fetches it via HTTP, seeds the WebSocket handler cache,
    // and forwards the WS subscribe so subsequent quote frames are emitted as data.
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_test_config(addr);
    config.auto_load_missing_instruments = true;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    // Drain instrument-load events from connect()
    while rx.try_recv().is_ok() {}

    let option_id = InstrumentId::from("BTC-27DEC24-100000-C.DERIBIT");

    let cmd = SubscribeQuotes::new(
        option_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client
        .subscribe_quotes(cmd)
        .expect("subscribe should accept uncached instrument when auto_load is enabled");

    let (quote, published) = tokio::time::timeout(TEST_TIMEOUT, async {
        let mut published = false;

        loop {
            let event = rx.recv().await.expect("channel closed");
            match event {
                DataEvent::Data(Data::Instrument(instrument)) if instrument.id() == option_id => {
                    published = true;
                }
                DataEvent::Data(Data::Quote(quote)) if quote.instrument_id == option_id => {
                    break (quote, published);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("timeout waiting for lazy-loaded option quote");

    assert_eq!(quote.instrument_id, option_id);
    assert!(published, "the definition must arrive before quote data");

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscribe_quotes_lazy_load_http_failure_skips_ws_subscribe() {
    let _capture_guard = lock_log_capture().await;
    let logger = install_capturing_debug_logger();
    // Bug #4035: when lazy-load fails (HTTP error), the WS subscribe must be
    // skipped. Otherwise Deribit would ack the subscribe and stream frames the
    // handler cannot match, reintroducing the silent-drop behavior.
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_test_config(addr);
    config.auto_load_missing_instruments = true;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    // Force the next get_instrument to fail
    state.fail_get_instrument.store(true, Ordering::Relaxed);

    let option_id = InstrumentId::from("BTC-27DEC24-100000-C.DERIBIT");
    let command_id = UUID4::new();

    let cmd = SubscribeQuotes::new(
        option_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        command_id,
        UnixNanos::default(),
        None,
        None,
    );

    logger.clear();
    client
        .subscribe_quotes(cmd)
        .expect("subscribe returns Ok; the failure is logged on the spawned task");

    wait_until_async(
        || async {
            logger.contains(&format!(
                "Lazy-load failed for BTC-27DEC24-100000-C.DERIBIT \
                 (quotes, command_id={command_id}):"
            ))
        },
        TEST_TIMEOUT,
    )
    .await;

    let saw_quote_channel = state
        .subscription_events
        .lock()
        .await
        .iter()
        .any(|(topic, _)| topic.starts_with("quote."));

    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        1
    );
    assert!(
        !saw_quote_channel,
        "lazy-load HTTP failure must not forward the WebSocket subscribe"
    );

    client.disconnect().await.unwrap();
}

#[derive(Clone, Copy, Debug)]
enum SubscribeKind {
    Quotes,
    Trades,
    BookDeltas,
    BookDepth,
    MarkPrices,
    IndexPrices,
    Bars,
    FundingRates,
    OptionGreeks,
}

fn dispatch_subscribe(
    client: &mut DeribitDataClient,
    kind: SubscribeKind,
    instrument_id: InstrumentId,
) -> anyhow::Result<()> {
    let client_id = Some(*DERIBIT_CLIENT_ID);
    let cmd_id = UUID4::new();
    let ts = UnixNanos::default();
    let book_params = Params::new([("interval".to_string(), json!("100ms"))].into());

    match kind {
        SubscribeKind::Quotes => client.subscribe_quotes(SubscribeQuotes::new(
            instrument_id,
            client_id,
            None,
            cmd_id,
            ts,
            None,
            None,
        )),
        SubscribeKind::Trades => client.subscribe_trades(SubscribeTrades::new(
            instrument_id,
            client_id,
            None,
            cmd_id,
            ts,
            None,
            None,
        )),
        SubscribeKind::BookDeltas => client.subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            client_id,
            None,
            cmd_id,
            ts,
            None,
            false,
            None,
            Some(book_params),
        )),
        SubscribeKind::BookDepth => client.subscribe_book_depth(SubscribeBookDepth::new(
            instrument_id,
            BookType::L2_MBP,
            client_id,
            None,
            cmd_id,
            ts,
            None,
            false,
            None,
            Some(book_params),
        )),
        SubscribeKind::MarkPrices => client.subscribe_mark_prices(SubscribeMarkPrices::new(
            instrument_id,
            client_id,
            None,
            cmd_id,
            ts,
            None,
            None,
        )),
        SubscribeKind::IndexPrices => client.subscribe_index_prices(SubscribeIndexPrices::new(
            instrument_id,
            client_id,
            None,
            cmd_id,
            ts,
            None,
            None,
        )),
        SubscribeKind::Bars => {
            let bar_type =
                BarType::from(format!("{instrument_id}-1-MINUTE-LAST-EXTERNAL").as_str());
            client.subscribe_bars(SubscribeBars::new(
                bar_type, client_id, None, cmd_id, ts, None, None,
            ))
        }
        SubscribeKind::FundingRates => client.subscribe_funding_rates(SubscribeFundingRates::new(
            instrument_id,
            client_id,
            None,
            cmd_id,
            ts,
            None,
            None,
        )),
        SubscribeKind::OptionGreeks => client.subscribe_option_greeks(SubscribeOptionGreeks::new(
            instrument_id,
            client_id,
            None,
            cmd_id,
            ts,
            None,
            None,
        )),
    }
}

#[rstest]
#[case::quotes(SubscribeKind::Quotes)]
#[case::trades(SubscribeKind::Trades)]
#[case::book_deltas(SubscribeKind::BookDeltas)]
#[case::book_depth(SubscribeKind::BookDepth)]
#[case::mark_prices(SubscribeKind::MarkPrices)]
#[case::index_prices(SubscribeKind::IndexPrices)]
#[case::bars(SubscribeKind::Bars)]
#[case::funding_rates(SubscribeKind::FundingRates)]
#[case::option_greeks(SubscribeKind::OptionGreeks)]
#[tokio::test]
async fn test_subscribe_uncached_instrument_fails_fast(#[case] kind: SubscribeKind) {
    // Bug #4035: every subscribe entry-point shares prepare_subscribe and must
    // fail fast on uncached instruments when auto_load_missing_instruments is off.
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr); // auto_load=false, product_types=[Future]
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let option_id = InstrumentId::from("BTC-27DEC24-100000-C.DERIBIT");
    let err = dispatch_subscribe(&mut client, kind, option_id)
        .expect_err("subscribe must error on uncached instrument");
    let msg = err.to_string();
    assert!(
        msg.contains("auto_load_missing_instruments"),
        "{kind:?} error should reference the config flag, was: {msg}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscribe_funding_rates_rejects_non_perpetual() {
    let _capture_guard = lock_log_capture().await;
    let logger = install_capturing_debug_logger();
    // Funding rates are perpetual-only; subscribing for a future must log a
    // warning and skip the WS subscribe rather than emit a perpetual.* channel.
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr); // product_types=[Future] preloads BTC-27DEC24
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;

    let future_id = InstrumentId::from("BTC-27DEC24.DERIBIT");
    let command_id = UUID4::new();

    let cmd = SubscribeFundingRates::new(
        future_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        command_id,
        UnixNanos::default(),
        None,
        None,
    );

    logger.clear();
    client
        .subscribe_funding_rates(cmd)
        .expect("subscribe returns Ok; rejection is async + logged");

    wait_until_async(
        || async {
            logger.contains(&format!(
                "Funding rates subscription rejected for BTC-27DEC24.DERIBIT \
                 (command_id={command_id}): only available for perpetual instruments"
            ))
        },
        TEST_TIMEOUT,
    )
    .await;

    let saw_perpetual_channel = state
        .subscription_events
        .lock()
        .await
        .iter()
        .any(|(topic, _)| topic.starts_with("perpetual."));
    assert!(
        !saw_perpetual_channel,
        "funding rates subscribe for a non-perpetual must not forward a perpetual.* subscribe"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_connect_publishes_load_ids_missing_from_product_types() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.load_ids = Some(vec![InstrumentId::from("BTC_USDC.DERIBIT")]);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();

    client.connect().await.expect("connect");
    let mut published = Vec::new();

    while let Ok(event) = rx.try_recv() {
        if let DataEvent::Data(Data::Instrument(instrument)) = event {
            published.push(instrument.id());
        }
    }

    client.disconnect().await.unwrap();

    assert!(state.get_instrument_request_count.load(Ordering::Relaxed) >= 1);
    assert!(published.contains(&InstrumentId::from("BTC_USDC.DERIBIT")));
}

#[rstest]
#[tokio::test]
async fn test_data_reset_republishes_cached_load_ids() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.load_ids = Some(vec![InstrumentId::from("BTC_USDC.DERIBIT")]);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();

    client.connect().await.expect("connect");

    while rx.try_recv().is_ok() {}
    client.disconnect().await.unwrap();
    client.reset().unwrap();
    client.connect().await.expect("reconnect");
    let mut republished = Vec::new();

    while let Ok(event) = rx.try_recv() {
        if let DataEvent::Data(Data::Instrument(instrument)) = event {
            republished.push(instrument.id());
        }
    }

    client.disconnect().await.unwrap();

    assert!(republished.contains(&InstrumentId::from("BTC_USDC.DERIBIT")));
}

#[rstest]
#[tokio::test]
async fn test_data_client_emits_instruments_on_connect() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();

    client.connect().await.unwrap();

    let instruments_received = Arc::new(AtomicUsize::new(0));
    let counter = instruments_received.clone();

    wait_until_async(
        || {
            while let Ok(event) = rx.try_recv() {
                if matches!(event, DataEvent::Data(Data::Instrument(_))) {
                    counter.fetch_add(1, Ordering::Relaxed);
                }
            }

            let count = counter.load(Ordering::Relaxed);
            async move { count > 0 }
        },
        TEST_TIMEOUT,
    )
    .await;

    assert!(
        instruments_received.load(Ordering::Relaxed) > 0,
        "Expected to receive instrument events on connect"
    );

    client.disconnect().await.unwrap();
}

fn book_summary_data_type(currency: &str, kind: &str) -> DataType {
    let metadata = Params::new(
        [
            (
                "currency".to_string(),
                serde_json::Value::String(currency.to_string()),
            ),
            (
                "kind".to_string(),
                serde_json::Value::String(kind.to_string()),
            ),
        ]
        .into(),
    );

    DataType::new(
        "DeribitBookSummary",
        Some(metadata),
        None, // selector-only; adapter must canonicalize identifier
    )
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_book_summaries_round_trip() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let request_data_type = book_summary_data_type("btc", "option");
    assert_eq!(request_data_type.identifier(), None);

    client
        .request_data(RequestCustomData::new(
            *DERIBIT_CLIENT_ID,
            request_data_type.clone(),
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let response = loop {
        let event = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
            .await
            .expect("timeout waiting for book summary response")
            .expect("channel closed");

        if let DataEvent::Response(DataResponse::Data(response)) = event {
            break response;
        }
    };

    let items = response
        .data
        .as_ref()
        .downcast_ref::<Vec<CustomData>>()
        .expect("expected Vec<CustomData> payload");

    assert_eq!(items.len(), 2);
    assert_eq!(response.data_type.type_name(), "DeribitBookSummary");
    assert_eq!(
        response.data_type.identifier(),
        Some("BTC:option"),
        "adapter must canonicalize response identity"
    );
    assert_eq!(
        response
            .data_type
            .metadata()
            .and_then(|m| m.get("currency"))
            .and_then(|v| v.as_str()),
        Some("BTC"),
    );
    assert_eq!(
        response
            .data_type
            .metadata()
            .and_then(|m| m.get("kind"))
            .and_then(|v| v.as_str()),
        Some("option"),
    );

    for custom in items {
        assert_eq!(custom.data_type.type_name(), "DeribitBookSummary");
        assert_eq!(custom.data_type.identifier(), Some("BTC:option"));
    }

    let first = items[0]
        .data
        .as_any()
        .downcast_ref::<DeribitBookSummary>()
        .expect("expected DeribitBookSummary");
    assert_eq!(
        first.instrument_id,
        InstrumentId::from("BTC-28MAR25-90000-C.DERIBIT")
    );
    assert_eq!(first.instrument_name, "BTC-28MAR25-90000-C");
    assert_eq!(first.mark_price, Some(dec!(0.042)));
    assert_eq!(first.mark_iv, Some(dec!(55.2)));
    assert_eq!(first.bid_price, Some(dec!(0.040)));
    assert_eq!(first.ask_price, Some(dec!(0.042)));
    assert_eq!(first.open_interest, Some(dec!(123.5)));
    assert_eq!(first.last_price, Some(dec!(0.0415)));
    assert_eq!(first.underlying_price, Some(dec!(95000.5)));
    assert_ne!(first.ts_event, UnixNanos::default());
    assert_eq!(first.ts_event, UnixNanos::from_millis(1_710_000_000_000));
    assert!(first.ts_init > first.ts_event);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_book_summaries_rejects_missing_currency() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let data_type = DataType::new("DeribitBookSummary", None, None);
    let result = client.request_data(RequestCustomData::new(
        *DERIBIT_CLIENT_ID,
        data_type,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    ));
    assert!(result.is_err(), "missing currency must reject");

    assert!(client.command_tasks.all_finished());
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_book_summaries_defaults_kind_and_uppercases_currency() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    // Selector-only: lowercase currency, omit kind, no catalog identifier.
    let metadata = Params::new(
        [(
            "currency".to_string(),
            serde_json::Value::String("eth".to_string()),
        )]
        .into(),
    );

    let request_data_type = DataType::new("DeribitBookSummary", Some(metadata), None);

    client
        .request_data(RequestCustomData::new(
            *DERIBIT_CLIENT_ID,
            request_data_type,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let response = loop {
        let event = tokio::time::timeout(TEST_TIMEOUT, rx.recv())
            .await
            .expect("timeout waiting for book summary response")
            .expect("channel closed");

        if let DataEvent::Response(DataResponse::Data(response)) = event {
            break response;
        }
    };

    assert_eq!(response.data_type.type_name(), "DeribitBookSummary");
    assert_eq!(response.data_type.identifier(), Some("ETH:option"));
    assert_eq!(
        response
            .data_type
            .metadata()
            .and_then(|m| m.get("currency"))
            .and_then(|v| v.as_str()),
        Some("ETH"),
    );
    assert_eq!(
        response
            .data_type
            .metadata()
            .and_then(|m| m.get("kind"))
            .and_then(|v| v.as_str()),
        Some("option"),
    );

    let items = response
        .data
        .as_ref()
        .downcast_ref::<Vec<CustomData>>()
        .expect("expected Vec<CustomData> payload");

    for custom in items {
        assert_eq!(custom.data_type.identifier(), Some("ETH:option"));
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_data_rejects_unsupported_custom_type() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let data_type = DataType::new("NotADeribitType", None, None);
    let result = client.request_data(RequestCustomData::new(
        *DERIBIT_CLIENT_ID,
        data_type,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
    ));
    assert_eq!(
        result.unwrap_err().to_string(),
        "Unsupported Deribit custom data request: NotADeribitType",
    );
    assert!(client.command_tasks.all_finished());
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::book(
    "public/get_order_book",
    "failed to request Deribit book snapshot for BTC-PERPETUAL.DERIBIT"
)]
#[case::trades(
    "public/get_last_trades_by_instrument_and_time",
    "failed to request Deribit trades for BTC-PERPETUAL.DERIBIT"
)]
#[case::bars(
    "public/get_tradingview_chart_data",
    "failed to request Deribit bars for BTC-PERPETUAL.DERIBIT-1-MINUTE-LAST-EXTERNAL"
)]
#[case::funding(
    "public/get_funding_rate_history",
    "failed to request Deribit funding rates for BTC-PERPETUAL.DERIBIT"
)]
#[case::summaries(
    "public/get_book_summary_by_currency",
    "failed to request Deribit book summaries for BTC/option"
)]
#[tokio::test]
async fn test_data_client_request_market_data_completion(
    #[case] method: &'static str,
    #[case] failure_context: &str,
    #[values(false, true)] venue_error: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let client_id = *DERIBIT_CLIENT_ID;
    let client = DeribitDataClient::new(client_id, create_test_config(addr)).unwrap();
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let bar_type = BarType::from("BTC-PERPETUAL.DERIBIT-1-MINUTE-LAST-EXTERNAL");

    let instrument = client
        .http_client
        .request_instrument(instrument_id)
        .await
        .unwrap();
    client.http_client.cache_instruments(&[instrument]);

    let response = if venue_error {
        json!({
            "jsonrpc": "2.0",
            "error": {"code": 13020, "message": "Instrument is not available"}
        })
    } else {
        let result = match method {
            "public/get_order_book" => load_json("http_get_order_book.json")["result"].clone(),
            "public/get_last_trades_by_instrument_and_time" => {
                json!({"has_more": false, "trades": []})
            }
            "public/get_tradingview_chart_data" => json!({
                "status": "no_data",
                "ticks": [],
                "open": [],
                "high": [],
                "low": [],
                "close": [],
                "volume": [],
                "cost": [],
            }),
            "public/get_funding_rate_history" => json!([]),
            "public/get_book_summary_by_currency" => json!([]),
            _ => unreachable!("unexpected market data method {method}"),
        };

        json!({"jsonrpc": "2.0", "result": result})
    };

    state.response_overrides.lock().insert(method, response);

    let start = jiff::Timestamp::from_millisecond(1_766_483_460_000).unwrap();
    let end = jiff::Timestamp::from_millisecond(1_766_483_700_000).unwrap();
    let request_id = UUID4::new();
    let params = Params::new([("request_tag".to_string(), json!("market-data"))].into());
    let ts = UnixNanos::from(42);

    match method {
        "public/get_order_book" => client.request_book_snapshot(RequestBookSnapshot::new(
            instrument_id,
            NonZeroUsize::new(20),
            Some(client_id),
            request_id,
            ts,
            Some(params.clone()),
        )),
        "public/get_last_trades_by_instrument_and_time" => {
            client.request_trades(RequestTrades::new(
                instrument_id,
                Some(start),
                Some(end),
                NonZeroUsize::new(9),
                Some(client_id),
                request_id,
                ts,
                Some(params.clone()),
            ))
        }
        "public/get_tradingview_chart_data" => client.request_bars(RequestBars::new(
            bar_type,
            Some(start),
            Some(end),
            NonZeroUsize::new(9),
            Some(client_id),
            request_id,
            ts,
            Some(params.clone()),
        )),
        "public/get_funding_rate_history" => {
            client.request_funding_rates(RequestFundingRates::new(
                instrument_id,
                Some(start),
                Some(end),
                Some(NonZeroUsize::MIN),
                Some(client_id),
                request_id,
                ts,
                Some(params.clone()),
            ))
        }
        "public/get_book_summary_by_currency" => client.request_data(RequestCustomData::new(
            client_id,
            book_summary_data_type("btc", "option"),
            Some(start),
            Some(end),
            None,
            request_id,
            ts,
            Some(params.clone()),
        )),
        _ => unreachable!("unexpected market data method {method}"),
    }
    .unwrap();

    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    if venue_error {
        let [DataEvent::RequestFailed(failure)] = events.as_slice() else {
            panic!("expected one failed {method} request, was {events:?}");
        };

        assert_eq!(failure.request_id, request_id);
        assert_eq!(
            failure.reason,
            format!("{failure_context}: Deribit error 13020: Instrument is not available"),
        );
        assert!(failure.response.is_none());
        return;
    }

    let [DataEvent::Response(response)] = events.as_slice() else {
        panic!("expected one {method} response, was {events:?}");
    };

    assert_eq!(*response.correlation_id(), request_id);
    assert_eq!(*response.client_id(), client_id);
    assert_eq!(response.params(), Some(&params));

    let expected_bounds = if method == "public/get_order_book" {
        (None, None)
    } else {
        (Some(UnixNanos::from(start)), Some(UnixNanos::from(end)))
    };

    assert_eq!((response.start(), response.end()), expected_bounds);

    match (method, response) {
        ("public/get_order_book", DataResponse::Book(response)) => {
            assert_eq!(response.instrument_id, instrument_id);
            assert_eq!(
                response.data.best_bid_price().unwrap().as_decimal(),
                dec!(87002.5)
            );
            assert_eq!(
                response.data.best_bid_size().unwrap().as_decimal(),
                dec!(199190)
            );
            assert_eq!(
                response.data.best_ask_price().unwrap().as_decimal(),
                dec!(87003)
            );
            assert_eq!(
                response.data.best_ask_size().unwrap().as_decimal(),
                dec!(125090)
            );
        }
        ("public/get_last_trades_by_instrument_and_time", DataResponse::Trades(response)) => {
            assert_eq!(response.instrument_ids.as_slice(), [instrument_id]);
            assert_eq!(response.data.len(), 0);
        }
        ("public/get_tradingview_chart_data", DataResponse::Bars(response)) => {
            assert_eq!(response.bar_type, bar_type);
            assert_eq!(response.data.len(), 0);
        }
        ("public/get_funding_rate_history", DataResponse::FundingRates(response)) => {
            assert_eq!(response.instrument_id, instrument_id);
            assert!(response.data.is_empty());
        }
        ("public/get_book_summary_by_currency", DataResponse::Data(response)) => {
            assert_eq!(response.venue, Some(*DERIBIT_VENUE));
            assert_eq!(response.data_type.identifier(), Some("BTC:option"));
            let items = response.data.downcast_ref::<Vec<CustomData>>().unwrap();
            assert_eq!(items.len(), 0);
        }
        _ => panic!("unexpected {method} payload: {response:?}"),
    }
}

async fn start_history_client(
    instrument_id: InstrumentId,
) -> (
    DeribitDataClient,
    TestServerState,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(tx);
    let client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let instrument = client
        .http_client
        .request_instrument(instrument_id)
        .await
        .unwrap();
    client.http_client.cache_instruments(&[instrument]);

    (client, state, rx)
}

#[rstest]
#[case::venue_error(
    Some(TradeHistoryResponse::Ready(json!({
        "jsonrpc": "2.0",
        "error": {"code": 13020, "message": "Instrument is not available"},
    }))),
    Some("Deribit error 13020: Instrument is not available"),
)]
#[case::missing_result(
    Some(TradeHistoryResponse::Ready(json!({"jsonrpc": "2.0"}))),
    Some("JSON error: Response contains neither result nor error"),
)]
#[case::success(None, None)]
#[case::cancelled(
    Some(TradeHistoryResponse::Held),
    Some("Deribit trade request cancelled")
)]
#[tokio::test]
async fn test_data_client_request_trades_pagination(
    #[case] second_page: Option<TradeHistoryResponse>,
    #[case] expected_failure: Option<&str>,
) {
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let (mut client, state, mut rx) = start_history_client(instrument_id).await;
    let fixture = load_json("http_get_last_trades_perpetual_with_combo_tags.json");
    let rows = fixture["result"]["trades"].as_array().unwrap();
    let cancelled = matches!(second_page, Some(TradeHistoryResponse::Held));

    let pages = [
        TradeHistoryResponse::Ready(
            json!({"jsonrpc": "2.0", "result": {"trades": &rows[..2], "has_more": true}}),
        ),
        second_page.unwrap_or_else(|| {
            TradeHistoryResponse::Ready(
                json!({"jsonrpc": "2.0", "result": {"trades": &rows[1..3], "has_more": false}}),
            )
        }),
    ];

    state.trade_history_responses.lock().extend(pages.clone());

    let first = UnixNanos::from_millis(1_779_107_382_051);
    let boundary = UnixNanos::from_millis(1_779_107_382_435);
    let last = UnixNanos::from_millis(1_779_107_383_084);
    let start = first.to_datetime_utc();
    let end = last.to_datetime_utc();
    let request_id = UUID4::new();
    let client_id = ClientId::new("HISTORICAL-TRADES");
    let params = Params::new([("request_tag".to_string(), json!("trade-pages"))].into());
    let before = client.clock.get_time_ns();

    client
        .request_trades(RequestTrades::new(
            instrument_id,
            Some(start),
            Some(end),
            None,
            Some(client_id),
            request_id,
            UnixNanos::from(42),
            Some(params.clone()),
        ))
        .unwrap();

    if cancelled {
        wait_until_async(
            || async { state.trade_history_requests.lock().len() == 2 },
            TEST_TIMEOUT,
        )
        .await;
        client.stop().unwrap();
    }

    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let response = match (expected_failure, events.as_slice()) {
        (None, [DataEvent::Response(DataResponse::Trades(response))]) => response,
        (Some(reason), [DataEvent::RequestFailed(failure)]) => {
            assert_eq!(failure.request_id, request_id);

            let reason = if cancelled {
                reason.to_string()
            } else {
                format!("failed to request Deribit trades for {instrument_id}: {reason}")
            };

            assert_eq!(failure.reason, reason);

            let Some(DataResponse::Trades(response)) = &failure.response else {
                panic!("expected partial trade history, was {failure:?}");
            };

            response
        }
        _ => panic!("expected one trade history completion, was {events:?}"),
    };

    let expected_rows = [
        ("COMBO-244343036", "77315.5", "20", first),
        ("COMBO-244343039", "77304.5", "10", boundary),
        ("COMBO-244343041", "77304.5", "10", last),
    ];

    let expected_rows = &expected_rows[..if expected_failure.is_some() { 2 } else { 3 }];

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_ids.as_slice(), [instrument_id]);
    assert_eq!((response.start, response.end), (Some(first), Some(last)));
    assert_eq!(response.params, Some(params));
    assert!((before..=client.clock.get_time_ns()).contains(&response.ts_init));
    assert_eq!(response.data.len(), expected_rows.len());

    for (row, &(trade_id, price, size, time)) in response.data.iter().zip(expected_rows) {
        assert_eq!(row.instrument_id, instrument_id);
        assert_eq!(row.trade_id, TradeId::new(trade_id));
        assert_eq!(row.price.to_string(), price);
        assert_eq!(row.size.to_string(), size);
        assert_eq!(row.aggressor_side, AggressorSide::Buy);
        assert_eq!((row.ts_event, row.ts_init), (time, time));
    }

    let expected_requests = [start.as_millisecond(), 1_779_107_382_435].map(|cursor| {
        json!({
            "instrument_name": "BTC-PERPETUAL",
            "start_timestamp": cursor,
            "end_timestamp": end.as_millisecond(),
            "count": 1000,
            "sorting": "asc",
        })
    });

    assert_eq!(
        state.trade_history_requests.lock().as_slice(),
        expected_requests
    );

    if let Some(reason) = expected_failure
        && !cancelled
    {
        state.trade_history_responses.lock().extend(pages);
        let e = client
            .http_client
            .request_trades(instrument_id, Some(start), Some(end), None)
            .await
            .unwrap_err();
        assert_eq!(e.to_string(), reason);
    }
}

// A continuous future request that starts at the roll asks the old contract for equal bounds
#[rstest]
#[case::minute("1-MINUTE", "1", 1_766_483_640_000, 60_000)]
#[case::hour("1-HOUR", "60", 1_766_484_000_000, 3_600_000)]
#[case::day("1-DAY", "1D", 1_766_534_400_000, 86_400_000)]
#[tokio::test]
async fn test_data_client_request_bars_with_start_at_end(
    #[case] spec: &str,
    #[case] resolution: &str,
    #[case] close: u64,
    #[case] slot: u64,
) {
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let (client, state, mut rx) = start_history_client(instrument_id).await;
    let bar_type = BarType::from(format!("{instrument_id}-{spec}-LAST-EXTERNAL").as_str());
    let bound = UnixNanos::from_millis(close).to_datetime_utc();
    let request_id = UUID4::new();

    // The reply also holds the candles closing before and after the bound
    *state.chart_ticks.lock() = Some(vec![
        close - 3 * slot,
        close - 2 * slot,
        close - slot,
        close,
        close + slot,
    ]);

    client
        .request_bars(RequestBars::new(
            bar_type,
            Some(bound),
            Some(bound),
            None,
            Some(*DERIBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let [DataEvent::Response(DataResponse::Bars(response))] = events.as_slice() else {
        panic!("expected one bars response, was {events:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    let times: Vec<_> = response
        .data
        .iter()
        .map(|bar| (bar.ts_event, bar.ts_init))
        .collect();
    assert_eq!(
        times,
        [(
            UnixNanos::from_millis(close - slot),
            UnixNanos::from_millis(close),
        )]
    );

    let chart_request = state.chart_request.lock();
    let chart_request = chart_request.as_ref().unwrap();
    assert_eq!(chart_request.instrument_name, "BTC-PERPETUAL");
    assert_eq!(chart_request.start_timestamp, (close - slot).cast_signed());
    assert_eq!(chart_request.end_timestamp, close.cast_signed());
    assert_eq!(chart_request.resolution, resolution);
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_trades_with_start_at_end() {
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let (client, state, mut rx) = start_history_client(instrument_id).await;
    let fixture = load_json("http_get_last_trades_perpetual_with_combo_tags.json");
    let rows = &fixture["result"]["trades"].as_array().unwrap()[..3];

    // The reply also holds the trades before and after the bound
    state
        .trade_history_responses
        .lock()
        .push_back(TradeHistoryResponse::Ready(
            json!({"jsonrpc": "2.0", "result": {"trades": rows, "has_more": false}}),
        ));
    let time = UnixNanos::from_millis(1_779_107_382_435);
    let bound = time.to_datetime_utc();
    let request_id = UUID4::new();

    client
        .request_trades(RequestTrades::new(
            instrument_id,
            Some(bound),
            Some(bound),
            None,
            Some(*DERIBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let [DataEvent::Response(DataResponse::Trades(response))] = events.as_slice() else {
        panic!("expected one trades response, was {events:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(
        &response.data[..],
        &[TradeTick::new(
            instrument_id,
            Price::from("77304.5"),
            Quantity::from("10"),
            AggressorSide::Buy,
            TradeId::new("COMBO-244343039"),
            time,
            time,
        )]
    );
    assert_eq!(
        state.trade_history_requests.lock().as_slice(),
        [json!({
            "instrument_name": "BTC-PERPETUAL",
            "start_timestamp": 1_779_107_382_435_u64,
            "end_timestamp": 1_779_107_382_435_u64,
            "count": 1000,
            "sorting": "asc",
        })]
    );
}

#[rstest]
#[case::bars("bars", "BTC-PERPETUAL.DERIBIT-1-MINUTE-LAST-EXTERNAL")]
#[case::trades("trades", "BTC-PERPETUAL.DERIBIT")]
#[tokio::test]
async fn test_data_client_request_history_with_start_after_end_fails(
    #[case] kind: &str,
    #[case] target: &str,
) {
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let (client, state, mut rx) = start_history_client(instrument_id).await;
    let start = jiff::Timestamp::from_millisecond(1_766_483_640_001).unwrap();
    let end = jiff::Timestamp::from_millisecond(1_766_483_640_000).unwrap();
    let request_id = UUID4::new();

    if kind == "bars" {
        client.request_bars(RequestBars::new(
            BarType::from(target),
            Some(start),
            Some(end),
            None,
            Some(*DERIBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
    } else {
        client.request_trades(RequestTrades::new(
            instrument_id,
            Some(start),
            Some(end),
            None,
            Some(*DERIBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
    }
    .unwrap();
    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let [DataEvent::RequestFailed(failure)] = events.as_slice() else {
        panic!("expected one failed request, was {events:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(
        failure.reason,
        format!(
            "failed to request Deribit {kind} for {target}: Invalid time range: start={start:?} end={end:?}"
        )
    );
    assert!(failure.response.is_none());
    assert!(state.chart_request.lock().is_none());
    assert!(state.trade_history_requests.lock().is_empty());
}

const FUNDING_HISTORY: &str = include_str!("../../test_data/http_get_funding_rate_history.json");
const FUNDING_TIMESTAMPS_MS: [u64; 5] = [
    1_797_429_600_000,
    1_797_433_200_000,
    1_797_436_800_000,
    1_797_440_400_000,
    1_797_444_000_000,
];

fn funding_time(index: usize) -> jiff::Timestamp {
    UnixNanos::from_millis(FUNDING_TIMESTAMPS_MS[index]).to_datetime_utc()
}

#[track_caller]
fn assert_funding_history_rows(
    rates: &[FundingRateUpdate],
    instrument_id: InstrumentId,
    indices: &[usize],
) {
    let expected_rates = [
        dec!(0.0000024511259515276417),
        dec!(0.000000044472219031781626),
        dec!(-0.000007445000009408704),
        dec!(-0.000007398648460473693),
        dec!(-0.0000004938694999806444),
    ];

    assert_eq!(rates.len(), indices.len());

    for (rate, &index) in rates.iter().zip(indices) {
        let expected_time = UnixNanos::from_millis(FUNDING_TIMESTAMPS_MS[index]);
        assert_eq!(rate.instrument_id, instrument_id);
        assert_eq!(rate.rate, expected_rates[index]);
        assert_eq!(rate.interval, None);
        assert_eq!(rate.next_funding_ns, None);
        assert_eq!(rate.ts_event, expected_time);
        assert_eq!(rate.ts_init, expected_time);
    }
}

#[rstest]
#[case::inclusive(Some(funding_time(0)), funding_time(4), None, Some(FUNDING_TIMESTAMPS_MS[0] - 1), &[0, 1, 2, 3, 4])]
#[case::fractional(
    Some(funding_time(0) + jiff::SignedDuration::from_nanos(1)),
    funding_time(4) - jiff::SignedDuration::from_nanos(1),
    None,
    Some(FUNDING_TIMESTAMPS_MS[0]),
    &[1, 2, 3],
)]
#[case::capped(
    Some(funding_time(0) + jiff::SignedDuration::from_nanos(1)),
    funding_time(4) - jiff::SignedDuration::from_nanos(1),
    Some(2),
    Some(FUNDING_TIMESTAMPS_MS[0]),
    &[2, 3],
)]
#[case::exact(Some(funding_time(1)), funding_time(1), None, Some(FUNDING_TIMESTAMPS_MS[1] - 1), &[1])]
#[case::default_start(None, funding_time(4), Some(40), Some(FUNDING_TIMESTAMPS_MS[3] - 1), &[3, 4])]
#[case::no_whole_millisecond(
    Some(funding_time(1) + jiff::SignedDuration::from_nanos(1)),
    funding_time(1) + jiff::SignedDuration::from_nanos(2),
    None,
    None,
    &[],
)]
#[tokio::test]
async fn test_data_client_request_funding_rates_bounds(
    #[case] start: Option<jiff::Timestamp>,
    #[case] end: jiff::Timestamp,
    #[case] limit: Option<usize>,
    #[case] wire_start: Option<u64>,
    #[case] expected: &[usize],
) {
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let (client, state, mut rx) = start_history_client(instrument_id).await;
    state
        .funding_history_responses
        .lock()
        .push_back(FundingHistoryResponse::Ready(FUNDING_HISTORY.into()));

    let request_id = UUID4::new();
    let client_id = ClientId::from("HISTORICAL");
    let params = Params::new([("request_tag".to_string(), json!("funding"))].into());
    let before = client.clock.get_time_ns();
    client
        .request_funding_rates(RequestFundingRates::new(
            instrument_id,
            start,
            Some(end),
            limit.and_then(NonZeroUsize::new),
            Some(client_id),
            request_id,
            UnixNanos::from(42),
            Some(params.clone()),
        ))
        .unwrap();

    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let [DataEvent::Response(DataResponse::FundingRates(response))] = events.as_slice() else {
        panic!("expected one funding history response, was {events:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.start, start.map(UnixNanos::from));
    assert_eq!(response.end, Some(UnixNanos::from(end)));
    assert_eq!(response.params, Some(params));
    assert!((before..=client.clock.get_time_ns()).contains(&response.ts_init));
    assert_funding_history_rows(&response.data, instrument_id, expected);

    let expected_requests = wire_start.map(|start| {
        json!({
            "instrument_name": "BTC-PERPETUAL",
            "start_timestamp": start,
            "end_timestamp": end.as_millisecond(),
        })
    });

    assert_eq!(
        state.funding_history_requests.lock().as_slice(),
        expected_requests.as_slice()
    );
}

#[derive(Clone, Copy)]
enum FundingListing {
    Created(u64),
    Unavailable,
}

#[rstest]
#[case::full_range(funding_time(0), None, None, false, Some(FUNDING_TIMESTAMPS_MS[0] - 1), &[0, 1, 2, 3, 4])]
#[case::limit_across_windows(jiff::Timestamp::UNIX_EPOCH, Some(4), None, false, Some(1_794_758_400_000), &[1, 2, 3, 4])]
#[case::limit_in_first_window(funding_time(0), Some(1), None, false, None, &[4])]
#[case::partial_on_earlier_failure(funding_time(0), None, None, true, Some(FUNDING_TIMESTAMPS_MS[0] - 1), &[3, 4])]
#[case::stop_at_creation(jiff::Timestamp::UNIX_EPOCH, None, Some(FundingListing::Created(FUNDING_TIMESTAMPS_MS[1])), false, Some(FUNDING_TIMESTAMPS_MS[1] - 1), &[1, 2])]
#[case::definition_unavailable(funding_time(0), None, Some(FundingListing::Unavailable), false, Some(FUNDING_TIMESTAMPS_MS[0] - 1), &[0, 1, 2])]
#[tokio::test]
async fn test_data_client_request_funding_rates_windows(
    #[case] start: jiff::Timestamp,
    #[case] limit: Option<usize>,
    #[case] listing: Option<FundingListing>,
    #[case] fail_earlier: bool,
    #[case] earlier_start_ms: Option<u64>,
    #[case] expected: &[usize],
) {
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let (client, state, mut rx) = start_history_client(instrument_id).await;

    if let Some(FundingListing::Created(creation_ms)) = listing {
        let mut definition = load_json("http_get_instrument.json");
        definition["result"]["creation_timestamp"] = json!(creation_ms);
        state
            .response_overrides
            .lock()
            .insert("public/get_instrument", definition);
    }

    let definition_unavailable = matches!(listing, Some(FundingListing::Unavailable));
    state
        .fail_get_instrument
        .store(definition_unavailable, Ordering::Relaxed);

    // Give populated windows the same observations to exercise their shared boundary
    let latest_response = if listing.is_some() {
        json!({ "jsonrpc": "2.0", "result": [] }).to_string().into()
    } else {
        FUNDING_HISTORY.into()
    };

    let venue_error = json!({
        "jsonrpc": "2.0",
        "error": { "code": 13020, "message": "Instrument is not available" },
    })
    .to_string();

    let earlier_response = if fail_earlier {
        venue_error.clone().into()
    } else {
        FUNDING_HISTORY.into()
    };

    state.funding_history_responses.lock().extend(
        [latest_response, earlier_response, venue_error.into()].map(FundingHistoryResponse::Ready),
    );

    let cutoff = funding_time(2);
    let end = cutoff + jiff::SignedDuration::from_hours(31 * 24);
    let request_id = UUID4::new();
    client
        .request_funding_rates(RequestFundingRates::new(
            instrument_id,
            Some(start),
            Some(end),
            limit.and_then(NonZeroUsize::new),
            None,
            request_id,
            UnixNanos::from(42),
            None,
        ))
        .unwrap();

    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();
    let response = match (fail_earlier, events.as_slice()) {
        (false, [DataEvent::Response(DataResponse::FundingRates(response))]) => response,
        (true, [DataEvent::RequestFailed(failure)]) => {
            assert_eq!(failure.request_id, request_id);
            assert_eq!(
                failure.reason,
                "failed to request Deribit funding rates for BTC-PERPETUAL.DERIBIT: Deribit error 13020: Instrument is not available"
            );

            let Some(DataResponse::FundingRates(response)) = &failure.response else {
                panic!("expected a partial funding history response");
            };

            response
        }
        _ => panic!("expected one funding history completion, was {events:?}"),
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *DERIBIT_CLIENT_ID);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.start, Some(UnixNanos::from(start)));
    assert_eq!(response.end, Some(UnixNanos::from(end)));
    assert_eq!(response.params, None);
    assert_funding_history_rows(&response.data, instrument_id, expected);

    let mut requests = vec![json!({
        "instrument_name": "BTC-PERPETUAL",
        "start_timestamp": cutoff.as_millisecond(),
        "end_timestamp": end.as_millisecond(),
    })];

    if let Some(earlier_start_ms) = earlier_start_ms {
        requests.push(json!({
            "instrument_name": "BTC-PERPETUAL",
            "start_timestamp": earlier_start_ms,
            "end_timestamp": cutoff.as_millisecond(),
        }));
    }

    assert_eq!(*state.funding_history_requests.lock(), requests);
    assert_eq!(
        state.get_instrument_request_count.load(Ordering::Relaxed),
        1 + usize::from(listing.is_some())
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_funding_rates_preserves_partial_on_stop() {
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let (mut client, state, mut rx) = start_history_client(instrument_id).await;
    let (started, waiting) = tokio::sync::oneshot::channel();
    let (release, gate) = tokio::sync::oneshot::channel();
    state.funding_history_responses.lock().extend([
        FundingHistoryResponse::Ready(FUNDING_HISTORY.into()),
        FundingHistoryResponse::Held {
            body: FUNDING_HISTORY,
            started,
            release: gate,
        },
    ]);

    let start = funding_time(0);
    let end = funding_time(2) + jiff::SignedDuration::from_hours(31 * 24);
    let request_id = UUID4::new();
    client
        .request_funding_rates(RequestFundingRates::new(
            instrument_id,
            Some(start),
            Some(end),
            None,
            None,
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    tokio::time::timeout(TEST_TIMEOUT, waiting)
        .await
        .unwrap()
        .unwrap();
    client.stop().unwrap();
    client.disconnect().await.unwrap();
    let _ = release.send(());

    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let [DataEvent::RequestFailed(failure)] = events.as_slice() else {
        panic!("expected one cancelled funding history request, was {events:?}");
    };

    let Some(DataResponse::FundingRates(response)) = &failure.response else {
        panic!("cancelled funding request lost its prior page");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(
        failure.reason,
        "failed to request Deribit funding rates for BTC-PERPETUAL.DERIBIT: funding rates request cancelled"
    );
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *DERIBIT_CLIENT_ID);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.start, Some(UnixNanos::from(start)));
    assert_eq!(response.end, Some(UnixNanos::from(end)));
    assert_eq!(response.params, None);
    assert_funding_history_rows(&response.data, instrument_id, &[3, 4]);
}

#[rstest]
#[case::non_perpetual(
    "BTC-27DEC24-100000-C.DERIBIT",
    "BTC-27DEC24-100000-C.DERIBIT",
    None,
    "Funding rates are only available for perpetual instruments: BTC-27DEC24-100000-C.DERIBIT"
)]
#[case::inverted(
    "BTC-PERPETUAL.DERIBIT",
    "BTC-PERPETUAL.DERIBIT",
    Some((funding_time(1), funding_time(0))),
    "Invalid time range: start=2026-12-16T15:00:00Z end=2026-12-16T14:00:00Z",
)]
#[case::wrong_venue(
    "BTC-PERPETUAL.DERIBIT",
    "BTC-PERPETUAL.OTHER",
    None,
    "instrument not found in cache: BTC-PERPETUAL.OTHER"
)]
#[tokio::test]
async fn test_data_client_request_funding_rates_rejects_invalid_input(
    #[case] cached_id: &str,
    #[case] requested_id: &str,
    #[case] bounds: Option<(jiff::Timestamp, jiff::Timestamp)>,
    #[case] reason: &str,
) {
    let instrument_id = InstrumentId::from(requested_id);
    let (client, state, mut rx) = start_history_client(InstrumentId::from(cached_id)).await;
    state
        .funding_history_responses
        .lock()
        .push_back(FundingHistoryResponse::Ready(FUNDING_HISTORY.into()));

    let request_id = UUID4::new();
    client
        .request_funding_rates(RequestFundingRates::new(
            instrument_id,
            bounds.map(|(start, _)| start),
            bounds.map(|(_, end)| end),
            None,
            None,
            request_id,
            UnixNanos::from(42),
            None,
        ))
        .unwrap();

    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;
    let events: Vec<_> = std::iter::from_fn(|| rx.try_recv().ok()).collect();

    let [DataEvent::RequestFailed(failure)] = events.as_slice() else {
        panic!("expected one funding history failure, was {events:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(
        failure.reason,
        format!("failed to request Deribit funding rates for {instrument_id}: {reason}")
    );
    assert!(failure.response.is_none());
    assert!(state.funding_history_requests.lock().is_empty());
}

#[rstest]
#[case::initial(false)]
#[case::retry(true)]
#[tokio::test]
async fn test_instrument_refresh_waits_for_interval(#[case] retry: bool) {
    let _capture = lock_log_capture().await;
    let logger = install_capturing_debug_logger();
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.update_instruments_interval_mins = 1;
    let client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();

    tokio::time::pause();
    let mut refresh = Box::pin(client.instrument_refresh().unwrap());
    assert!(futures_util::poll!(refresh.as_mut()).is_pending());

    if retry {
        let mut failure = load_json("ws_error.json");
        failure["error"]["code"] = json!(10000);
        *state.instruments_response.lock().await = Some(failure);
        tokio::time::advance(Duration::from_secs(60)).await;
        tokio::time::resume();

        tokio::time::timeout(
            TEST_TIMEOUT,
            std::future::poll_fn(|cx| {
                // Freeze the clock while polling so the next interval starts at a known time
                tokio::time::pause();
                assert!(refresh.as_mut().poll(cx).is_pending());

                if logger.contains("Failed to refresh instruments for Future:") {
                    std::task::Poll::Ready(())
                } else {
                    tokio::time::resume();
                    std::task::Poll::Pending
                }
            }),
        )
        .await
        .expect("refresh failure must rearm its timer");

        *state.instruments_response.lock().await = None;
    }

    let wake = Arc::new(RefreshWake::default());
    let waker = Waker::from(Arc::clone(&wake));
    assert!(
        refresh
            .as_mut()
            .poll(&mut Context::from_waker(&waker))
            .is_pending()
    );

    // Observe timer expiry before polling can move the refresh into pending HTTP I/O
    assert!(
        tokio::time::timeout(Duration::from_secs(59), std::future::pending::<()>())
            .await
            .is_err()
    );
    assert!(!wake.0.load(Ordering::Acquire), "refresh timer fired early");
    assert_eq!(
        state.get_instruments_request_count.load(Ordering::SeqCst),
        usize::from(retry)
    );
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );

    tokio::time::advance(Duration::from_secs(1)).await;
    tokio::time::resume();

    let task = tokio::spawn(refresh);
    let refreshed = recv_instrument(&mut rx, TEST_TIMEOUT).await;
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());

    assert_eq!(refreshed.id().venue, *DERIBIT_VENUE);
    assert_eq!(
        state.get_instruments_request_count.load(Ordering::SeqCst),
        1 + usize::from(retry)
    );
}

#[derive(Default)]
struct RefreshWake(AtomicBool);

impl Wake for RefreshWake {
    fn wake(self: Arc<Self>) {
        self.0.store(true, Ordering::Release);
    }
}

#[rstest]
#[tokio::test]
async fn test_scheduled_instrument_refresh_publishes_and_caches_definitions(
    #[values(false, true)] reconnect: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.update_instruments_interval_mins = 1;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    connect_with_refresh(&mut client).await;
    if reconnect {
        client.disconnect().await.unwrap();
        connect_with_refresh(&mut client).await;
    }

    // A repeated connect while connected must not spawn a second refresh task
    connect_with_refresh(&mut client).await;
    let initial_calls = state.get_instruments_request_count.load(Ordering::SeqCst);
    assert_eq!(initial_calls, if reconnect { 2 } else { 1 });

    while rx.try_recv().is_ok() {}

    let perp_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let listing_id = InstrumentId::from("BTC-27JUN25.DERIBIT");
    assert!(
        client
            .subscribe_quotes(subscribe_quotes(listing_id))
            .is_err()
    );
    let snapshot = book_snapshot(listing_id);
    let request_id = snapshot.request_id;
    client.request_book_snapshot(snapshot).unwrap();
    wait_until_async(
        || async { client.command_tasks.all_finished() },
        TEST_TIMEOUT,
    )
    .await;

    let event = rx.try_recv().unwrap();

    let DataEvent::RequestFailed(failure) = event else {
        panic!("expected snapshot failure before instrument refresh, was {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(
        failure.reason,
        "failed to request Deribit book snapshot for BTC-27JUN25.DERIBIT: instrument not found in cache: BTC-27JUN25.DERIBIT",
    );
    assert!(failure.response.is_none());

    let mut rows = instrument_rows();
    instrument_row_mut(&mut rows, "BTC-PERPETUAL")["tick_size"] = json!(1.0);
    let mut listing = instrument_row_mut(&mut rows, "BTC-27DEC24").clone();
    listing["instrument_name"] = json!("BTC-27JUN25");
    listing["instrument_id"] = json!(345_678);
    listing["expiration_timestamp"] = json!(1_751_011_200_000_i64);
    rows.push(listing);
    *state.instruments_response.lock().await = Some(instruments_body(&rows));

    advance_refresh_clock(Duration::from_secs(60)).await;
    let mut refreshed = AHashMap::new();

    for _ in 0..2 {
        let instrument = recv_instrument(&mut rx, TEST_TIMEOUT).await;
        refreshed.insert(instrument.id(), instrument);
    }

    assert_eq!(refreshed[&perp_id].price_increment().as_decimal(), dec!(1));
    assert!(refreshed.contains_key(&listing_id));
    assert_eq!(
        state.get_instruments_request_count.load(Ordering::SeqCst),
        initial_calls + 1
    );

    assert_eq!(
        client
            .http_client
            .get_instrument(&listing_id.symbol.inner())
            .unwrap()
            .id(),
        listing_id
    );
    assert_eq!(
        client
            .http_client
            .get_instrument(&perp_id.symbol.inner())
            .unwrap()
            .price_increment()
            .as_decimal(),
        dec!(1),
    );
    client
        .subscribe_quotes(subscribe_quotes(listing_id))
        .unwrap();

    let quote = tokio::time::timeout(TEST_TIMEOUT, async {
        match rx.recv().await.unwrap() {
            DataEvent::Data(Data::Quote(quote)) => quote,
            event => panic!("expected refreshed quote, was {event:?}"),
        }
    })
    .await
    .unwrap();

    assert_eq!(quote.instrument_id, listing_id);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_scheduled_instrument_refresh_during_reconnect_reaches_handler() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.update_instruments_interval_mins = 1;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    connect_with_refresh(&mut client).await;

    while rx.try_recv().is_ok() {}

    let listing_id = InstrumentId::from("BTC-27JUN25.DERIBIT");
    let mut rows = instrument_rows();
    let mut listing = instrument_row_mut(&mut rows, "BTC-27DEC24").clone();
    listing["instrument_name"] = json!("BTC-27JUN25");
    listing["instrument_id"] = json!(345_678);
    listing["expiration_timestamp"] = json!(1_751_011_200_000_i64);
    rows.push(listing);
    *state.instruments_response.lock().await = Some(instruments_body(&rows));

    // Drop the socket and refuse upgrades so the refresh lands while reconnecting
    state.reject_ws_upgrades.store(true, Ordering::SeqCst);
    state.disconnect_trigger.store(true, Ordering::SeqCst);
    client
        .subscribe_quotes(subscribe_quotes(InstrumentId::from(
            "BTC-PERPETUAL.DERIBIT",
        )))
        .unwrap();
    wait_until_async(
        || async { state.rejected_ws_upgrades.load(Ordering::SeqCst) > 0 },
        TEST_TIMEOUT,
    )
    .await;

    advance_refresh_clock(Duration::from_secs(60)).await;

    loop {
        let instrument = recv_instrument(&mut rx, TEST_TIMEOUT).await;
        if instrument.id() == listing_id {
            break;
        }
    }

    assert_eq!(*state.connection_count.lock().await, 0);

    state.disconnect_trigger.store(false, Ordering::SeqCst);
    state.reject_ws_upgrades.store(false, Ordering::SeqCst);
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(45),
    )
    .await;

    client
        .subscribe_quotes(subscribe_quotes(listing_id))
        .unwrap();
    tokio::time::timeout(TEST_TIMEOUT, async {
        loop {
            if let Some(DataEvent::Data(Data::Quote(quote))) = rx.recv().await
                && quote.instrument_id == listing_id
            {
                break;
            }
        }
    })
    .await
    .expect("handler did not parse quotes for the listing refreshed during reconnect");

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_scheduled_instrument_refresh_retries_after_failure() {
    let _capture = lock_log_capture().await;
    let logger = install_capturing_debug_logger();
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.update_instruments_interval_mins = 1;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    connect_with_refresh(&mut client).await;
    let initial_calls = state.get_instruments_request_count.load(Ordering::SeqCst);

    while rx.try_recv().is_ok() {}

    let perp_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    *state.instruments_response.lock().await = Some(json!({
        "jsonrpc": "2.0",
        "id": 0,
        "error": {"code": 10000, "message": "temporary refresh failure"},
        "testnet": true
    }));
    advance_refresh_clock(Duration::from_secs(60)).await;
    wait_until_async(
        || async { logger.contains("Failed to refresh instruments for Future:") },
        TEST_TIMEOUT,
    )
    .await;

    assert_eq!(
        state.get_instruments_request_count.load(Ordering::SeqCst),
        initial_calls + 1
    );
    assert!(rx.try_recv().is_err());
    assert_eq!(
        client
            .http_client
            .get_instrument(&perp_id.symbol.inner())
            .unwrap()
            .id(),
        perp_id
    );
    assert!(client.is_connected());

    let mut rows = instrument_rows();
    instrument_row_mut(&mut rows, "BTC-PERPETUAL")["tick_size"] = json!(1.0);
    *state.instruments_response.lock().await = Some(instruments_body(&rows));
    advance_refresh_clock(Duration::from_secs(60)).await;
    let refreshed = recv_instrument(&mut rx, TEST_TIMEOUT).await;

    assert_eq!(refreshed.id().venue, *DERIBIT_VENUE);
    assert!(client.is_connected());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_scheduled_instrument_refresh_preserves_combo_legs_when_combos_fail() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.product_types = vec![DeribitProductType::Future, DeribitProductType::FutureCombo];
    config.update_instruments_interval_mins = 1;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    connect_with_refresh(&mut client).await;

    while rx.try_recv().is_ok() {}

    state.fail_get_combos.store(true, Ordering::Relaxed);
    let combo_id = InstrumentId::from("BTC-COMBO-1.DERIBIT");
    let mut rows = instrument_rows();
    instrument_row_mut(&mut rows, "BTC-COMBO-1")["tick_size"] = json!(0.02);
    *state.instruments_response.lock().await = Some(instruments_body(&rows));
    advance_refresh_clock(Duration::from_secs(60)).await;

    let refreshed = recv_instrument(&mut rx, TEST_TIMEOUT).await;
    assert_eq!(refreshed.id(), combo_id);
    assert_eq!(refreshed.price_increment().as_decimal(), dec!(0.02));

    let InstrumentAny::CryptoFuturesSpread(spread) = refreshed else {
        panic!("expected futures spread, was {refreshed:?}");
    };

    let legs = spread
        .info
        .as_ref()
        .and_then(|info| info.get("deribit_combo_legs"));
    assert_eq!(
        legs,
        Some(&json!([
            {"amount": "-1", "instrument_id": "BTC-PERPETUAL.DERIBIT", "instrument_name": "BTC-PERPETUAL"},
            {"amount": "1", "instrument_id": "BTC-27DEC24.DERIBIT", "instrument_name": "BTC-27DEC24"},
        ])),
    );

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        TEST_TIMEOUT,
    )
    .await;
    state.subscription_events.lock().await.clear();
    let params = Params::new([("subscribe_combo_legs".to_string(), json!(true))].into());
    client
        .subscribe_trades(SubscribeTrades::new(
            combo_id,
            Some(*DERIBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            Some(params),
        ))
        .unwrap();

    wait_until_async(
        || async {
            subscription_event_trade_symbols(&state, true).await
                == sorted_strings(&["BTC-27DEC24", "BTC-COMBO-1", "BTC-PERPETUAL"])
        },
        TEST_TIMEOUT,
    )
    .await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::disconnect("disconnect", false)]
#[case::disconnect_in_flight("disconnect", true)]
#[case::stop("stop", false)]
#[case::stop_in_flight("stop", true)]
#[case::reset("reset", false)]
#[case::dispose("dispose", false)]
#[tokio::test]
async fn test_scheduled_instrument_refresh_shutdown(
    #[case] shutdown: &str,
    #[case] in_flight: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.update_instruments_interval_mins = 1;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    connect_with_refresh(&mut client).await;
    let initial_calls = state.get_instruments_request_count.load(Ordering::SeqCst);

    while rx.try_recv().is_ok() {}

    let gate = Arc::new(tokio::sync::Semaphore::new(0));
    if in_flight {
        *state.instruments_gate.lock().await = Some(Arc::clone(&gate));
        advance_refresh_clock(Duration::from_secs(60)).await;
        wait_until_async(
            || async { state.get_instruments_request_count.load(Ordering::SeqCst) > initial_calls },
            Duration::from_secs(15),
        )
        .await;
    }

    match shutdown {
        "stop" => client.stop().unwrap(),
        "reset" => client.reset().unwrap(),
        "dispose" => client.dispose().unwrap(),
        "disconnect" => tokio::time::timeout(Duration::from_secs(5), client.disconnect())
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
    gate.add_permits(1);
    let calls = state.get_instruments_request_count.load(Ordering::SeqCst);

    assert!(!client.is_connected());
    advance_refresh_clock(Duration::from_secs(61)).await;
    assert!(rx.try_recv().is_err());
    assert_eq!(
        state.get_instruments_request_count.load(Ordering::SeqCst),
        calls
    );
    assert_eq!(calls, initial_calls + usize::from(in_flight));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_scheduled_instrument_refresh_disabled_when_interval_zero() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.update_instruments_interval_mins = 0;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
    connect_with_refresh(&mut client).await;
    let initial_calls = state.get_instruments_request_count.load(Ordering::SeqCst);

    while rx.try_recv().is_ok() {}

    advance_refresh_clock(Duration::from_secs(61)).await;
    assert!(rx.try_recv().is_err());
    assert_eq!(
        state.get_instruments_request_count.load(Ordering::SeqCst),
        initial_calls
    );
    client.disconnect().await.unwrap();
}

fn instrument_rows() -> Vec<Value> {
    load_json("http_get_instruments.json")["result"]
        .as_array()
        .unwrap()
        .clone()
}

fn instrument_row_mut<'a>(rows: &'a mut [Value], name: &str) -> &'a mut Value {
    rows.iter_mut()
        .find(|row| row["instrument_name"] == name)
        .unwrap()
}

fn instruments_body(rows: &[Value]) -> Value {
    let mut body = load_json("http_get_instruments.json");
    body["result"] = json!(rows);
    body
}

fn subscribe_quotes(instrument_id: InstrumentId) -> SubscribeQuotes {
    SubscribeQuotes::new(
        instrument_id,
        Some(*DERIBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn book_snapshot(instrument_id: InstrumentId) -> RequestBookSnapshot {
    RequestBookSnapshot::new(
        instrument_id,
        None,
        Some(*DERIBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    )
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
#[ignore = "requires Deribit mainnet public network access"]
async fn test_scheduled_instrument_refresh_mainnet() {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);

    let config = DeribitDataClientConfig {
        environment: DeribitEnvironment::Mainnet,
        update_instruments_interval_mins: 1,
        ..Default::default()
    };

    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();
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

        initial.push(*instrument);
    }

    let perp_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let initial_perp = initial
        .iter()
        .find(|instrument| instrument.id() == perp_id)
        .unwrap()
        .clone();
    let mut refreshed_perp = None;
    while refreshed_perp.is_none() {
        let instrument = recv_instrument(&mut rx, Duration::from_secs(90)).await;
        if instrument.id() == perp_id {
            refreshed_perp = Some(instrument);
        }
    }

    tokio::time::timeout(Duration::from_secs(5), client.disconnect())
        .await
        .unwrap()
        .unwrap();
    let refreshed_perp = refreshed_perp.unwrap();

    assert!(started.elapsed() >= Duration::from_secs(60));
    assert!(refreshed_perp.ts_init() > initial_perp.ts_init());
    assert_eq!(
        refreshed_perp.price_increment(),
        initial_perp.price_increment()
    );
    assert!(!client.is_connected());
    println!(
        "Deribit mainnet: {} startup instruments; scheduled REST refresh published a fresh BTC-PERPETUAL definition after {:.1}s; disconnected",
        initial.len(),
        started.elapsed().as_secs_f64()
    );
}

#[rstest]
#[case::disabled(0)]
#[case::enabled(1)]
#[tokio::test]
async fn test_connect_registers_one_instrument_refresh(#[case] minutes: u64) {
    let (addr, _state) = start_test_server().await.unwrap();
    let mut config = create_test_config(addr);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    replace_data_event_sender(tx);
    config.update_instruments_interval_mins = minutes;
    let mut client = DeribitDataClient::new(*DERIBIT_CLIENT_ID, config).unwrap();

    client.connect().await.unwrap();
    client.connect().await.unwrap();

    assert_eq!(client.session_tasks.len(), 1 + usize::from(minutes != 0));
    client.disconnect().await.unwrap();
    assert!(client.session_tasks.is_empty());
}

async fn connect_with_refresh(client: &mut DeribitDataClient) {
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
}
