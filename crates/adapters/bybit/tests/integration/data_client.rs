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

//! Integration tests for `BybitDataClient`.
//!
//! These tests verify the full data flow from WebSocket messages through
//! parsing to event emission via the data event channel.

use std::{
    collections::HashMap,
    net::SocketAddr,
    num::NonZeroUsize,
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
    response::{IntoResponse, Json, Response},
    routing::get,
};
use jiff::Timestamp;
use nautilus_bybit::{
    common::{
        consts::{BYBIT_CLIENT_ID, BYBIT_VENUE},
        enums::{BybitEnvironment, BybitProductType},
    },
    config::BybitDataClientConfig,
    data::BybitDataClient,
    data_types::BybitLiquidation,
    http::client::BybitHttpClient,
};
use nautilus_common::{
    clients::DataClient,
    live::runner::{replace_system_event_sender, set_data_event_sender},
    messages::{
        DataEvent, SystemEvent,
        data::{
            DataResponse, RequestBars, RequestBookSnapshot, RequestFundingRates, RequestInstrument,
            RequestInstruments, RequestOptionChainReferencePrice, RequestTrades, SubscribeBars,
            SubscribeBookDeltas, SubscribeCustomData, SubscribeInstrument,
            SubscribeInstrumentStatus, SubscribeInstruments, SubscribeQuotes, SubscribeTrades,
            UnsubscribeBookDeltas, UnsubscribeCustomData, UnsubscribeQuotes, UnsubscribeTrades,
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{
    Params, UUID4, UnixNanos, datetime::datetime_to_unix_nanos, time::get_atomic_clock_realtime,
};
use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::{BarType, CustomData, Data, DataType, OrderBookDeltas, QuoteTick},
    enums::{BookAction, BookType, MarketStatusAction, PositionSide, RecordFlag},
    identifiers::{InstrumentId, OptionSeriesId},
    instruments::Instrument,
    types::{Price, Quantity},
};
use nautilus_network::{http::HttpClient, websocket::TransportBackend};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use ustr::Ustr;

#[path = "../../../../network/tests/integration/common/client_logging.rs"]
#[allow(dead_code, reason = "these tests reuse only the shared log capture")]
mod client_logging;

use client_logging::{capture_logs, messages};

#[derive(Clone)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    upgrade_count: Arc<AtomicUsize>,
    instrument_requests: Arc<AtomicUsize>,
    new_option_listed: Arc<AtomicBool>,
    instrument_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    upgrade_gate: tokio::sync::watch::Sender<bool>,
    socket_drops: Arc<tokio::sync::Mutex<HashMap<usize, tokio::sync::oneshot::Sender<()>>>>,
    subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    subscription_events: Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
    disconnect_trigger: Arc<AtomicBool>,
    ping_count: Arc<AtomicUsize>,
    ticker_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    ticker_response: Arc<tokio::sync::Mutex<Option<Value>>>,
    book_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    book_updates: Arc<tokio::sync::Mutex<Vec<Value>>>,
    book_snapshot_drops: Arc<AtomicUsize>,
    liquidation_frame: Arc<tokio::sync::Mutex<Option<Value>>>,
    instrument_error_categories: Arc<tokio::sync::Mutex<Vec<String>>>,
    instruments_empty: Arc<AtomicBool>,
    trade_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    trade_response: Arc<tokio::sync::Mutex<Option<(StatusCode, Value)>>>,
    trade_response_gate: Arc<tokio::sync::Mutex<Option<Arc<tokio::sync::Notify>>>>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            connection_count: Arc::new(tokio::sync::Mutex::new(0)),
            upgrade_count: Arc::new(AtomicUsize::new(0)),
            instrument_requests: Arc::new(AtomicUsize::new(0)),
            new_option_listed: Arc::default(),
            instrument_queries: Arc::default(),
            upgrade_gate: tokio::sync::watch::channel(true).0,
            socket_drops: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
            subscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            subscription_events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            disconnect_trigger: Arc::new(AtomicBool::new(false)),
            ping_count: Arc::new(AtomicUsize::new(0)),
            ticker_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            ticker_response: Arc::new(tokio::sync::Mutex::new(None)),
            book_queries: Arc::default(),
            book_updates: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            book_snapshot_drops: Arc::new(AtomicUsize::new(0)),
            liquidation_frame: Arc::new(tokio::sync::Mutex::new(None)),
            instrument_error_categories: Arc::default(),
            instruments_empty: Arc::default(),
            trade_queries: Arc::default(),
            trade_response: Arc::default(),
            trade_response_gate: Arc::default(),
        }
    }
}

async fn wait_for_socket_registrations(state: &TestServerState, expected: &[usize]) {
    wait_until_async(
        || async {
            let sockets = state.socket_drops.lock().await;
            sockets.len() == expected.len() && expected.iter().all(|id| sockets.contains_key(id))
        },
        Duration::from_secs(5),
    )
    .await;
}

fn load_test_data(filename: &str) -> Value {
    let path = format!("test_data/{filename}");
    let content = std::fs::read_to_string(path).expect("Failed to read test data");
    serde_json::from_str(&content).expect("Failed to parse test data")
}

async fn handle_get_instruments(
    State(state): State<TestServerState>,
    query: Query<HashMap<String, String>>,
) -> impl IntoResponse {
    state.instrument_requests.fetch_add(1, Ordering::Relaxed);
    state.instrument_queries.lock().await.push(query.0.clone());
    let category = query.get("category").map(String::as_str);
    let filename = match category {
        Some("linear") => "http_get_instruments_linear.json",
        Some("spot") => "http_get_instruments_spot.json",
        Some("inverse") => "http_get_instruments_inverse.json",
        Some("option") => "http_get_instruments_option.json",
        _ => {
            return (
                axum::http::StatusCode::BAD_REQUEST,
                Json(json!({
                    "retCode": 10001,
                    "retMsg": "Invalid category",
                    "result": {},
                    "time": 1_704_470_400_123_i64
                })),
            )
                .into_response();
        }
    };

    if state
        .instrument_error_categories
        .lock()
        .await
        .iter()
        .any(|failed| Some(failed.as_str()) == category)
    {
        return Json(json!({
            "retCode": 10001,
            "retMsg": "product fetch failed",
            "result": {},
            "retExtInfo": {},
            "time": 1_704_470_400_123_i64
        }))
        .into_response();
    }

    let mut instruments = load_test_data(filename);
    if state.instruments_empty.load(Ordering::Relaxed) {
        instruments["result"]["list"] = json!([]);
    } else if category == Some("option") && state.new_option_listed.load(Ordering::Relaxed) {
        let list = instruments["result"]["list"].as_array_mut().unwrap();
        let mut listed = list[0].clone();
        listed["symbol"] = json!("ETH-26JUN26-16500-P");
        list.push(listed);
    }

    Json(instruments).into_response()
}

async fn handle_get_fee_rate() -> impl IntoResponse {
    let fee_rate = load_test_data("http_get_fee_rate.json");
    Json(fee_rate).into_response()
}

async fn handle_get_server_time() -> impl IntoResponse {
    Json(json!({
        "retCode": 0,
        "retMsg": "OK",
        "result": {
            "timeSecond": "1704470400",
            "timeNano": "1704470400123456789"
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    }))
}

async fn handle_get_orderbook(
    State(state): State<TestServerState>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    state.book_queries.lock().await.push(query);

    let orderbook = load_test_data("http_get_orderbook.json");
    Json(orderbook).into_response()
}

async fn handle_get_klines(Query(query): Query<HashMap<String, String>>) -> impl IntoResponse {
    assert_eq!(query.get("category").map(String::as_str), Some("linear"));
    assert_eq!(query.get("symbol").map(String::as_str), Some("BTCUSDT"));
    assert_eq!(query.get("interval").map(String::as_str), Some("5"));
    Json(load_test_data("http_get_klines_linear.json"))
}

async fn handle_get_recent_trades(
    State(state): State<TestServerState>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    state.trade_queries.lock().await.push(query);
    let gate = state.trade_response_gate.lock().await.clone();
    if let Some(gate) = gate {
        gate.notified().await;
    }

    let (status, payload) = state
        .trade_response
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| {
            (
                StatusCode::OK,
                load_test_data("http_get_trades_recent.json"),
            )
        });

    (status, Json(payload))
}

async fn handle_get_funding_history() -> impl IntoResponse {
    let funding = load_test_data("http_get_funding_history.json");
    Json(funding).into_response()
}

async fn handle_get_tickers(
    State(state): State<TestServerState>,
    Query(query): Query<HashMap<String, String>>,
) -> impl IntoResponse {
    state.ticker_queries.lock().await.push(query);
    Json(
        state
            .ticker_response
            .lock()
            .await
            .clone()
            .expect("ticker response must be configured"),
    )
}

async fn handle_websocket(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    let mut gate = state.upgrade_gate.subscribe();
    gate.wait_for(|open| *open).await.unwrap();
    ws.on_upgrade(move |socket| async move {
        let socket_id = state.upgrade_count.fetch_add(1, Ordering::Relaxed) + 1;
        let (drop_tx, drop_rx) = tokio::sync::oneshot::channel();
        state.socket_drops.lock().await.insert(socket_id, drop_tx);
        handle_socket(socket, state, socket_id, drop_rx).await;
    })
}

async fn handle_socket(
    mut socket: WebSocket,
    state: TestServerState,
    socket_id: usize,
    mut drop_rx: tokio::sync::oneshot::Receiver<()>,
) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    loop {
        if state.disconnect_trigger.load(Ordering::Relaxed) {
            break;
        }

        for update in std::mem::take(&mut *state.book_updates.lock().await) {
            let topic = update["topic"].as_str().unwrap();
            if state.subscriptions.lock().await.iter().any(|s| s == topic) {
                socket
                    .send(Message::Text(update.to_string().into()))
                    .await
                    .unwrap();
            }
        }

        let received = tokio::select! {
            _ = &mut drop_rx => break,
            received = tokio::time::timeout(Duration::from_millis(50), socket.recv()) => received,
        };
        let msg_opt = match received {
            Ok(opt) => opt,
            Err(_) => continue,
        };

        let Some(msg) = msg_opt else {
            break;
        };

        let msg = match msg {
            Ok(m) => m,
            Err(_) => break,
        };

        match msg {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                let op = value.get("op").and_then(|v| v.as_str());

                match op {
                    Some("ping") => {
                        state.ping_count.fetch_add(1, Ordering::Relaxed);
                        let pong_response = json!({
                            "success": true,
                            "ret_msg": "pong",
                            "conn_id": "test-conn-id",
                            "req_id": value.get("req_id").and_then(|v| v.as_str()).unwrap_or(""),
                            "op": "pong"
                        });

                        if socket
                            .send(Message::Text(pong_response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("subscribe") => {
                        let args = value.get("args").and_then(|a| a.as_array());
                        if let Some(topics) = args {
                            for topic in topics {
                                if let Some(topic_str) = topic.as_str() {
                                    state
                                        .subscription_events
                                        .lock()
                                        .await
                                        .push((topic_str.to_string(), true));

                                    let mut subs = state.subscriptions.lock().await;
                                    if !subs.contains(&topic_str.to_string()) {
                                        subs.push(topic_str.to_string());
                                    }
                                }
                            }
                        }

                        let sub_response = json!({
                            "success": true,
                            "ret_msg": "",
                            "conn_id": "test-conn-id",
                            "req_id": value.get("req_id").and_then(|v| v.as_str()).unwrap_or(""),
                            "op": "subscribe"
                        });

                        if socket
                            .send(Message::Text(sub_response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        if let Some(topics) = args
                            && let Some(first_topic) = topics.first().and_then(|t| t.as_str())
                        {
                            if first_topic.contains("publicTrade") {
                                let trade_msg = load_test_data("ws_public_trade.json");

                                if socket
                                    .send(Message::Text(trade_msg.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            } else if first_topic.contains("orderbook") {
                                // Answers the subscribe without its snapshot
                                if state
                                    .book_snapshot_drops
                                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |drops| {
                                        drops.checked_sub(1)
                                    })
                                    .is_ok()
                                {
                                    continue;
                                }

                                let mut orderbook_msg =
                                    load_test_data("ws_orderbook_snapshot.json");
                                orderbook_msg["topic"] = first_topic.into();
                                orderbook_msg["data"]["s"] =
                                    first_topic.rsplit('.').next().unwrap().into();

                                if socket
                                    .send(Message::Text(orderbook_msg.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            } else if first_topic.contains("tickers") {
                                let ticker_msg = load_test_data("ws_ticker_linear.json");

                                if socket
                                    .send(Message::Text(ticker_msg.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            } else if first_topic.contains("kline") {
                                let mut kline_msg = load_test_data("ws_kline.json");
                                kline_msg["data"][0]["confirm"] = json!(true);

                                if socket
                                    .send(Message::Text(kline_msg.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            } else if first_topic.starts_with("allLiquidation") {
                                let liquidation_msg =
                                    state.liquidation_frame.lock().await.clone().unwrap_or_else(
                                        || load_test_data("ws_all_liquidation.json"),
                                    );

                                if socket
                                    .send(Message::Text(liquidation_msg.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Some("unsubscribe") => {
                        let args = value.get("args").and_then(|a| a.as_array());
                        if let Some(topics) = args {
                            for topic in topics {
                                if let Some(topic_str) = topic.as_str() {
                                    let mut events = state.subscription_events.lock().await;
                                    events.retain(|(t, _)| t != topic_str);
                                    drop(events);

                                    let mut subs = state.subscriptions.lock().await;
                                    subs.retain(|s| s != topic_str);
                                }
                            }
                        }

                        let unsub_response = json!({
                            "success": true,
                            "ret_msg": "",
                            "conn_id": "test-conn-id",
                            "req_id": value.get("req_id").and_then(|v| v.as_str()).unwrap_or(""),
                            "op": "unsubscribe"
                        });

                        if socket
                            .send(Message::Text(unsub_response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    _ => {}
                }
            }
            Message::Ping(_) => {
                state.ping_count.fetch_add(1, Ordering::Relaxed);

                if socket.send(Message::Pong(vec![].into())).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => {
                break;
            }
            _ => {}
        }
    }

    state.socket_drops.lock().await.remove(&socket_id);
    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/v5/market/instruments-info", get(handle_get_instruments))
        .route("/v5/market/orderbook", get(handle_get_orderbook))
        .route("/v5/market/kline", get(handle_get_klines))
        .route("/v5/market/recent-trade", get(handle_get_recent_trades))
        .route(
            "/v5/market/funding/history",
            get(handle_get_funding_history),
        )
        .route("/v5/market/tickers", get(handle_get_tickers))
        .route("/v5/account/fee-rate", get(handle_get_fee_rate))
        .route("/v3/public/time", get(handle_get_server_time))
        .route("/v5/public/linear", get(handle_websocket))
        .route("/v5/public/inverse", get(handle_websocket))
        .route("/v5/public/spot", get(handle_websocket))
        .route("/v5/public/option", get(handle_websocket))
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

    let health_url = format!("http://{addr}/v3/public/time");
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

    Ok((addr, state))
}

fn create_test_config(addr: SocketAddr) -> BybitDataClientConfig {
    BybitDataClientConfig {
        api_key: None,
        api_secret: None,
        product_types: vec![BybitProductType::Linear],
        environment: BybitEnvironment::Mainnet,
        base_url_http: Some(format!("http://{addr}")),
        base_url_ws_public: Some(format!("ws://{addr}/v5/public/linear")),
        base_url_ws_private: None,
        proxy_url: None,
        http_timeout_secs: 10,
        max_retries: 1,
        retry_delay_initial_ms: 100,
        retry_delay_max_ms: 1000,
        heartbeat_interval_secs: 5,
        recv_window_ms: 5000,
        update_instruments_interval_mins: None,
        instrument_poll_interval_secs: None,
        book_snapshot_timeout_secs: 10,
        transport_backend: TransportBackend::default(),
        bars_timestamp_on_close: true,
    }
}

fn liquidation_data_type(instrument_id: Option<&str>, identifier: Option<&str>) -> DataType {
    let metadata = instrument_id.map(|instrument_id| {
        Params::new(
            [(
                "instrument_id".to_string(),
                Value::String(instrument_id.to_string()),
            )]
            .into(),
        )
    });

    DataType::new(
        "BybitLiquidation",
        metadata,
        identifier.map(ToString::to_string),
    )
}

fn subscribe_custom_data(data_type: DataType) -> SubscribeCustomData {
    SubscribeCustomData::new(
        Some(*BYBIT_CLIENT_ID),
        None,
        data_type,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn unsubscribe_custom_data(data_type: DataType) -> UnsubscribeCustomData {
    UnsubscribeCustomData::new(
        Some(*BYBIT_CLIENT_ID),
        None,
        data_type,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

async fn recv_custom_data(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    count: usize,
) -> Vec<CustomData> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut events = Vec::new();
        while events.len() < count {
            if let DataEvent::Data(Data::Custom(custom)) = rx.recv().await.unwrap() {
                events.push(custom);
            }
        }

        events
    })
    .await
    .expect("timeout waiting for custom data")
}

fn as_liquidation(custom: &CustomData) -> &BybitLiquidation {
    custom
        .data
        .as_any()
        .downcast_ref::<BybitLiquidation>()
        .expect("expected BybitLiquidation")
}

async fn wait_for_server_topics(state: &TestServerState, expected: &[&str]) {
    wait_until_async(
        || async { *state.subscriptions.lock().await == expected },
        Duration::from_secs(5),
    )
    .await;
}

fn option_ticker_response(ret_code: i64, underlying_price: &str) -> Value {
    json!({
        "retCode": ret_code,
        "retMsg": if ret_code == 0 { "OK" } else { "Invalid request" },
        "result": {
            "category": "option",
            "nextPageCursor": "",
            "list": [{
                "symbol": "BTC-28MAR25-90000-C",
                "bid1Price": "1",
                "bid1Size": "2",
                "bid1Iv": "0.4",
                "ask1Price": "3",
                "ask1Size": "4",
                "ask1Iv": "0.5",
                "lastPrice": "2",
                "highPrice24h": "4",
                "lowPrice24h": "1",
                "markPrice": "2.5",
                "indexPrice": "96900",
                "markIv": "0.45",
                "underlyingPrice": underlying_price,
                "openInterest": "10",
                "turnover24h": "20",
                "volume24h": "30",
                "totalVolume": "40",
                "totalTurnover": "50",
                "delta": "0.5",
                "gamma": "0.01",
                "vega": "0.1",
                "theta": "-0.1",
                "predictedDeliveryPrice": "97100",
                "change24h": "0.01"
            }]
        },
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    })
}

fn assert_recent_trade_has_no_time_bounds(query: &HashMap<String, String>) {
    for key in ["start", "end", "startTime", "endTime"] {
        assert!(
            !query.contains_key(key),
            "recent-trade query included {key}, was {query:?}"
        );
    }
}

async fn recv_first_request_failed(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    request_id: UUID4,
) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        match receiver.recv().await {
            Some(DataEvent::RequestFailed(failure)) if failure.request_id == request_id => {
                assert!(
                    failure.response.is_none(),
                    "request failure included a payload: {failure:?}"
                );
                failure.reason
            }
            Some(event) => panic!("failed request emitted {event:?} before the failure"),
            None => panic!("data event channel closed"),
        }
    })
    .await
    .expect("timeout waiting for request failure")
}

fn assert_no_instrument_publication(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    while let Ok(event) = receiver.try_recv() {
        let published = matches!(
            event,
            DataEvent::Response(_)
                | DataEvent::RequestFailed(_)
                | DataEvent::Data(Data::Instrument(_))
        );
        assert!(
            !published,
            "failed instrument request emitted {event:?} after completion"
        );
    }
}

async fn recv_request_failed(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    request_id: UUID4,
) -> String {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match receiver.recv().await {
                Some(DataEvent::RequestFailed(failure)) if failure.request_id == request_id => {
                    assert!(
                        failure.response.is_none(),
                        "request failure included a payload: {failure:?}"
                    );
                    return failure.reason;
                }
                Some(DataEvent::Response(response)) if response.correlation_id() == &request_id => {
                    panic!("failed request emitted a success response: {response:?}");
                }
                Some(_) => {}
                None => panic!("data event channel closed"),
            }
        }
    })
    .await
    .expect("timeout waiting for request failure")
}

async fn wait_for_log(needle: &str) {
    wait_until_async(
        || async {
            messages()
                .iter()
                .any(|(_, message)| message.contains(needle))
        },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[case::valid(Some("97000.125"), Some("97000.125"))]
#[case::zero(Some("0"), None)]
#[case::negative(Some("-1"), None)]
#[case::empty(None, None)]
#[tokio::test]
async fn test_option_chain_reference_price_response(
    #[case] value: Option<&str>,
    #[case] expected: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut payload = option_ticker_response(0, value.unwrap_or("0"));
    if value.is_none() {
        payload["result"]["list"] = json!([]);
    }

    *state.ticker_response.lock().await = Some(payload);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let series_id = OptionSeriesId::new_derived(
        *BYBIT_VENUE,
        Ustr::from("BTC"),
        Ustr::from("USDC"),
        UnixNanos::from(1_743_120_000_000_000_000),
    );
    let instrument_id = InstrumentId::from("BTC-28MAR25-90000-C-OPTION.BYBIT");
    let params = Params::new([("test-case".to_string(), json!("reference-price"))].into());

    let request = RequestOptionChainReferencePrice::new(
        series_id,
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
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
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for option-chain reference price")
        .expect("data event channel closed");
    let after_ns = clock.get_time_ns();
    let DataEvent::Response(DataResponse::OptionChainReferencePrice(response)) = event else {
        panic!("expected option-chain reference price response, received {event:?}");
    };
    let queries = state.ticker_queries.lock().await;

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *BYBIT_CLIENT_ID);
    assert_eq!(response.series_id, series_id);
    assert_eq!(response.price, expected.map(Price::from));
    assert!(response.ts_init >= before_ns && response.ts_init <= after_ns);
    assert_eq!(response.params, Some(params));
    assert_eq!(queries.len(), 1);
    assert_eq!(
        queries[0].get("category").map(String::as_str),
        Some("option")
    );
    assert_eq!(
        queries[0].get("symbol").map(String::as_str),
        Some("BTC-28MAR25-90000-C")
    );
}

#[rstest]
#[case::invalid(0, "not_a_number", "failed to parse Bybit option underlying price")]
#[case::unrepresentable(
    0,
    "79228162514264337593543950335",
    "failed to convert Bybit option underlying price"
)]
#[case::venue_error(10001, "97000.125", "10001")]
#[tokio::test]
async fn test_option_chain_reference_price_failure_sends_no_response(
    #[case] ret_code: i64,
    #[case] value: &str,
    #[case] cause: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.ticker_response.lock().await = Some(option_ticker_response(ret_code, value));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let series_id = OptionSeriesId::new_derived(
        *BYBIT_VENUE,
        Ustr::from("BTC"),
        Ustr::from("USDC"),
        UnixNanos::from(1_743_120_000_000_000_000),
    );

    let request = RequestOptionChainReferencePrice::new(
        series_id,
        InstrumentId::from("BTC-28MAR25-90000-C-OPTION.BYBIT"),
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::from(42),
        None,
    );

    let request_id = request.request_id;

    client
        .request_option_chain_reference_price(request)
        .expect("request option-chain reference price");
    let reason = recv_first_request_failed(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    assert!(
        reason.contains("option-chain reference price request failed"),
        "{reason}"
    );
    assert!(reason.contains(cause), "{reason}");
    assert_eq!(state.ticker_queries.lock().await.len(), 1);
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::only_product(vec![BybitProductType::Linear], "linear", "Linear")]
#[case::later_product(vec![BybitProductType::Linear, BybitProductType::Spot], "spot", "Spot")]
#[tokio::test]
async fn test_request_instruments_product_failure_sends_no_response(
    #[case] product_types: Vec<BybitProductType>,
    #[case] failed_category: &str,
    #[case] failed_log: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    state
        .instrument_error_categories
        .lock()
        .await
        .push(failed_category.to_string());
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.product_types = product_types;
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();

    let request = RequestInstruments::new(
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        Some(*BYBIT_VENUE),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let request_id = request.request_id;

    client.request_instruments(request).unwrap();
    let reason = recv_first_request_failed(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    assert!(
        reason.contains(&format!(
            "failed to fetch Bybit instruments for {failed_log}"
        )),
        "{reason}"
    );
    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[tokio::test]
async fn test_request_instruments_empty_catalog_succeeds() {
    let (addr, state) = start_test_server().await.unwrap();
    state.instruments_empty.store(true, Ordering::Relaxed);
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();

    let request = RequestInstruments::new(
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        Some(*BYBIT_VENUE),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let request_id = request.request_id;

    client.request_instruments(request).unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for instruments response")
        .expect("data event channel closed");
    client.disconnect().await.unwrap();

    let DataEvent::Response(DataResponse::Instruments(response)) = event else {
        panic!("expected empty instruments response, received {event:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *BYBIT_CLIENT_ID);
    assert_eq!(response.venue, *BYBIT_VENUE);
    assert!(response.data.is_empty());
    assert_no_instrument_publication(&mut rx);
}

fn recent_trades_with_missing_price() -> Value {
    let mut trades = load_test_data("http_get_trades_recent.json");
    let list = trades["result"]["list"]
        .as_array_mut()
        .expect("recent-trade list");
    let mut bad = list[0].clone();
    bad.as_object_mut().expect("recent trade").remove("price");
    bad["execId"] = json!("missing-price");
    list.push(bad);
    trades
}

fn recent_trades_with_unparsed_row() -> Value {
    let mut trades = load_test_data("http_get_trades_recent.json");
    let list = trades["result"]["list"]
        .as_array_mut()
        .expect("recent-trade list");
    let mut bad = list[0].clone();
    bad["execId"] = json!("bad-trade");
    bad["price"] = json!("not_a_price");
    list.push(bad);
    trades
}

fn venue_error_recent_trades() -> Value {
    json!({
        "retCode": 10001,
        "retMsg": "Invalid request",
        "result": {},
        "retExtInfo": {},
        "time": 1_704_470_400_123_i64
    })
}

#[rstest]
#[tokio::test]
async fn test_request_trades_parse_failure_returns_error() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.trade_response.lock().await = Some((StatusCode::OK, recent_trades_with_unparsed_row()));
    let client =
        BybitHttpClient::new(Some(format!("http://{addr}")), 10, 0, 1, 1, 5_000, None).unwrap();
    let instruments = client
        .request_instruments(BybitProductType::Linear, None, None)
        .await
        .unwrap();
    let instrument_id = instruments[0].id();
    client.cache_instruments(&instruments);

    let error = client
        .request_trades(BybitProductType::Linear, instrument_id, None)
        .await
        .expect_err("unparsed recent trade must fail the request");
    let rendered = format!("{error:#}");

    assert!(
        rendered.contains("failed to parse Bybit recent trade 'bad-trade'"),
        "{rendered}"
    );
    assert!(
        rendered.contains("Failed to parse trade.price='not_a_price'"),
        "{rendered}"
    );
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_unparsed_trade_sends_no_response() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.trade_response.lock().await = Some((StatusCode::OK, recent_trades_with_unparsed_row()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let request = RequestTrades::new(
        InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
        None,
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let request_id = request.request_id;

    client.request_trades(request).unwrap();
    let reason = recv_request_failed(&mut rx, request_id).await;

    assert!(
        reason.contains("failed to parse Bybit recent trade 'bad-trade'"),
        "{reason}"
    );
    assert!(
        reason.contains("Failed to parse trade.price='not_a_price'"),
        "{reason}"
    );
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_missing_trade_field_fails_request() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.trade_response.lock().await = Some((StatusCode::OK, recent_trades_with_missing_price()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let request = RequestTrades::new(
        InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
        None,
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let request_id = request.request_id;

    client.request_trades(request).unwrap();
    let reason = recv_request_failed(&mut rx, request_id).await;

    assert!(
        reason.contains("failed to parse Bybit recent trades"),
        "{reason}"
    );
    assert!(reason.contains("missing field `price`"), "{reason}");
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_trade_parse_failure_after_reset_sends_nothing() {
    let (addr, state) = start_test_server().await.unwrap();
    let gate = Arc::new(tokio::sync::Notify::new());
    *state.trade_response_gate.lock().await = Some(gate.clone());
    *state.trade_response.lock().await = Some((StatusCode::OK, recent_trades_with_missing_price()));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let request = RequestTrades::new(
        InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
        None,
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    client.request_trades(request).unwrap();
    wait_until_async(
        || async { !state.trade_queries.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;
    client.reset().unwrap();
    gate.notify_one();
    client.disconnect().await.unwrap();

    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::venue(StatusCode::OK, venue_error_recent_trades())]
#[case::redirect(StatusCode::FOUND, json!({}))]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_trade_http_error_sends_nothing(
    #[case] status: StatusCode,
    #[case] payload: Value,
) {
    let _logs = capture_logs().await;
    let (addr, state) = start_test_server().await.unwrap();
    *state.trade_response.lock().await = Some((status, payload));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let request = RequestTrades::new(
        InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
        None,
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    client.request_trades(request).unwrap();
    wait_for_log("Trade request failed").await;
    client.disconnect().await.unwrap();

    while let Ok(event) = rx.try_recv() {
        assert!(
            !matches!(event, DataEvent::Response(_) | DataEvent::RequestFailed(_)),
            "HTTP trade failure emitted {event:?}"
        );
    }
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ranged_trade_request_echoes_bounds_without_ignoring_ranged_endpoint() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let start = Timestamp::from_second(1_700_000_000).unwrap();
    let end = Timestamp::from_second(1_700_000_060).unwrap();
    let limit = std::num::NonZeroUsize::new(5).unwrap();

    let request = RequestTrades::new(
        InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
        Some(start),
        Some(end),
        Some(limit),
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let request_id = request.request_id;
    client.request_trades(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(DataEvent::Response(DataResponse::Trades(response))) = rx.recv().await
                && response.correlation_id == request_id
            {
                break response;
            }
        }
    })
    .await
    .expect("timeout waiting for trades response");

    let queries = state.trade_queries.lock().await;

    assert_eq!(queries.len(), 1);
    assert_recent_trade_has_no_time_bounds(&queries[0]);
    assert_eq!(
        queries[0].get("category").map(String::as_str),
        Some("linear")
    );
    assert_eq!(
        queries[0].get("symbol").map(String::as_str),
        Some("BTCUSDT")
    );
    assert_eq!(queries[0].get("limit").map(String::as_str), Some("5"));
    assert_eq!(event.correlation_id, request_id);
    assert_eq!(
        event.instrument_ids,
        vec![InstrumentId::from("BTCUSDT-LINEAR.BYBIT")]
    );
    assert_eq!(event.data.len(), 1);
    assert_eq!(event.start, datetime_to_unix_nanos(Some(start)));
    assert_eq!(event.end, datetime_to_unix_nanos(Some(end)));
    client.disconnect().await.unwrap();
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
        .scope(|| BybitDataClient::new(*BYBIT_CLIENT_ID, config))
        .unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    assert!(client.is_connected());

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;
    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("bybit-linear-data-streams");
    let handle = registry.handle(*BYBIT_CLIENT_ID, endpoint).unwrap();

    assert_eq!(*state.connection_count.lock().await, 1);
    assert_eq!(change.client_id, *BYBIT_CLIENT_ID);
    assert_eq!(change.venue, Some(*BYBIT_VENUE));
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
    assert!(registry.handle(*BYBIT_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[case::linear(vec![BybitProductType::Linear], 1)]
#[case::linear_and_spot_drop_first(vec![BybitProductType::Linear, BybitProductType::Spot], 1)]
#[case::linear_and_spot_drop_second(vec![BybitProductType::Linear, BybitProductType::Spot], 2)]
#[tokio::test]
async fn test_data_client_transport_reconnect(
    #[case] product_types: Vec<BybitProductType>,
    #[case] dropped_socket: usize,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let mut config = create_test_config(addr);
    let socket_count = product_types.len();
    config.product_types = product_types;
    let mut client = registry
        .scope(|| BybitDataClient::new(*BYBIT_CLIENT_ID, config))
        .unwrap();
    assert!(!client.is_connected());
    assert!(client.is_disconnected());
    client.connect().await.unwrap();

    let mut endpoints = Vec::new();

    for _ in 0..socket_count {
        let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
            .await
            .unwrap()
            .unwrap();
        let SystemEvent::SocketState(change) = event;
        assert_eq!(change.state, SocketState::Connected);
        endpoints.push(change.endpoint);
    }
    let mut registered_sockets: Vec<_> = (1..=socket_count).collect();
    wait_for_socket_registrations(&state, &registered_sockets).await;
    assert!(client.is_connected());
    assert!(!client.is_disconnected());
    assert_eq!(state.upgrade_count.load(Ordering::Relaxed), socket_count);
    let instrument_requests = state.instrument_requests.load(Ordering::Relaxed);
    assert_eq!(instrument_requests, socket_count);

    state.upgrade_gate.send_replace(false);
    state
        .socket_drops
        .lock()
        .await
        .remove(&dropped_socket)
        .unwrap()
        .send(())
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.state, SocketState::Disconnected);
    let dropped_endpoint = change.endpoint;
    assert!(endpoints.contains(&dropped_endpoint));
    assert!(
        !client.is_connected(),
        "transport loss must clear aggregate availability"
    );
    assert!(client.is_disconnected());
    registered_sockets.retain(|id| *id != dropped_socket);
    wait_for_socket_registrations(&state, &registered_sockets).await;
    assert_eq!(state.socket_drops.lock().await.len(), socket_count - 1);

    tokio::time::timeout(Duration::from_secs(2), client.connect())
        .await
        .expect("connect mid-reconnect must reuse the established session")
        .unwrap();
    assert!(!client.is_connected());
    assert!(client.is_disconnected());
    assert_eq!(
        state.instrument_requests.load(Ordering::Relaxed),
        instrument_requests
    );

    state.upgrade_gate.send_replace(true);
    let event = tokio::time::timeout(Duration::from_secs(10), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.endpoint, dropped_endpoint);
    assert_eq!(change.state, SocketState::Connected);
    wait_until_async(|| async { client.is_connected() }, Duration::from_secs(5)).await;
    assert!(!client.is_disconnected());
    registered_sockets.push(socket_count + 1);
    wait_for_socket_registrations(&state, &registered_sockets).await;
    assert_eq!(
        state.upgrade_count.load(Ordering::Relaxed),
        socket_count + 1
    );
    assert_eq!(state.socket_drops.lock().await.len(), socket_count);
    assert_eq!(
        state.instrument_requests.load(Ordering::Relaxed),
        instrument_requests
    );

    client.disconnect().await.unwrap();
    assert!(!client.is_connected());
    assert!(client.is_disconnected());
    for endpoint in endpoints {
        assert!(registry.handle(*BYBIT_CLIENT_ID, endpoint).is_none());
    }
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_trades() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let cmd = SubscribeTrades::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe_trades(cmd).unwrap();

    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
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
async fn test_data_client_routes_uncached_inverse_trades() {
    let (addr, state) = start_test_server().await.unwrap();
    state.instruments_empty.store(true, Ordering::Relaxed);
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let mut config = create_test_config(addr);
    config.product_types = vec![BybitProductType::Inverse];
    config.base_url_ws_public = Some(format!("ws://{addr}/v5/public/inverse"));
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSD-INVERSE.BYBIT");

    let subscribe = SubscribeTrades::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let unsubscribe = UnsubscribeTrades::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.subscribe_trades(subscribe).unwrap();
    wait_for_server_topics(&state, &["publicTrade.BTCUSD"]).await;
    client.unsubscribe_trades(&unsubscribe).unwrap();
    wait_for_server_topics(&state, &[]).await;

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_quotes_linear() {
    let (addr, state) = start_test_server().await.unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let cmd = SubscribeQuotes::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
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
                .any(|(topic, subscribed)| topic == "orderbook.1.BTCUSDT" && *subscribed)
        },
        Duration::from_secs(5),
    )
    .await;

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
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
#[tokio::test]
async fn test_data_client_subscribe_book_deltas() {
    let (addr, state) = start_test_server().await.unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        false,
        None,
        None,
    );
    client.subscribe_book_deltas(cmd).unwrap();

    wait_until_async(
        || async {
            state
                .subscription_events
                .lock()
                .await
                .iter()
                .any(|(topic, _)| topic.contains("orderbook"))
        },
        Duration::from_secs(5),
    )
    .await;

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for event")
        .expect("channel closed");

    assert!(
        matches!(event, DataEvent::Data(Data::BookDeltas(_))),
        "Expected Deltas event, was: {event:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::default_25(None, 25)]
#[case::explicit_100(Some(100), 100)]
#[tokio::test]
async fn test_data_client_subscribe_option_book_deltas(
    #[case] depth: Option<usize>,
    #[case] expected_depth: usize,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.product_types = vec![BybitProductType::Option];
    config.base_url_ws_public = Some(format!("ws://{addr}/v5/public/option"));
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");

    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        depth.and_then(NonZeroUsize::new),
        false,
        None,
        None,
    );
    client.subscribe_book_deltas(cmd).unwrap();

    let expected_topic = format!("orderbook.{expected_depth}.ETH-26JUN26-16000-P");
    wait_until_async(
        || async {
            state
                .subscription_events
                .lock()
                .await
                .contains(&(expected_topic.clone(), true))
        },
        Duration::from_secs(5),
    )
    .await;

    let snapshot = next_book_deltas(&mut rx).await;

    let mut delta = load_test_data("ws_orderbook_delta.json");
    delta["topic"] = expected_topic.clone().into();
    delta["data"]["s"] = "ETH-26JUN26-16000-P".into();
    delta["data"]["b"][0][1] = "2".into();
    state.book_updates.lock().await.push(delta);
    let update = next_book_deltas(&mut rx).await;
    let subscription_events = state.subscription_events.lock().await.clone();
    client.disconnect().await.unwrap();

    let book_events: Vec<_> = subscription_events
        .into_iter()
        .filter(|(topic, _)| topic.starts_with("orderbook."))
        .collect();
    assert_eq!(book_events, [(expected_topic, true)]);
    assert_eq!(snapshot.instrument_id, instrument_id);
    assert_eq!(snapshot.deltas.len(), 5);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert!(
        snapshot
            .deltas
            .iter()
            .all(|delta| RecordFlag::F_SNAPSHOT.matches(delta.flags))
    );
    assert_eq!(update.instrument_id, instrument_id);
    assert_eq!(update.ts_event, UnixNanos::new(1_709_891_679_500_000_000));
    assert_eq!(
        update
            .deltas
            .iter()
            .map(|delta| delta.action)
            .collect::<Vec<_>>(),
        [BookAction::Update, BookAction::Delete],
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_book_gap_resubscribes_for_fresh_snapshot() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");

    let book = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(50),
        false,
        None,
        None,
    );

    // The server answers every subscribe with the snapshot fixture, whose update ID is 123456789
    let mut gapped = load_test_data("ws_orderbook_delta.json");
    gapped["topic"] = "orderbook.50.BTCUSDT".into();
    gapped["ts"] = 1_709_891_700_000_u64.into();
    gapped["data"]["u"] = 123_456_791_u64.into();
    let mut linked = gapped.clone();
    linked["ts"] = 1_709_891_701_000_u64.into();
    linked["data"]["u"] = 123_456_790_u64.into();

    client.subscribe_book_deltas(book).unwrap();
    let initial = next_book_deltas(&mut rx).await;
    state.book_updates.lock().await.push(gapped);
    let resynced = next_book_deltas(&mut rx).await;
    state.book_updates.lock().await.push(linked);
    let update = next_book_deltas(&mut rx).await;

    for snapshot in [&initial, &resynced] {
        assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
        assert!(
            snapshot
                .deltas
                .iter()
                .all(|delta| RecordFlag::F_SNAPSHOT.matches(delta.flags))
        );
    }

    assert_eq!(update.ts_event, UnixNanos::new(1_709_891_701_000_000_000));
    assert_eq!(
        update
            .deltas
            .iter()
            .map(|delta| delta.action)
            .collect::<Vec<_>>(),
        [BookAction::Update, BookAction::Delete],
    );
    client.disconnect().await.unwrap();
}

// A dropped snapshot must lead to another subscribe within the retry budget, well before the
// one-minute interval that follows it
#[rstest]
#[case::initial_snapshot(false)]
#[case::replacement_snapshot(true)]
#[tokio::test]
async fn test_data_client_book_recovers_dropped_snapshot(#[case] after_gap: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = BybitDataClientConfig {
        book_snapshot_timeout_secs: 1,
        ..create_test_config(addr)
    };

    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let book = SubscribeBookDeltas::new(
        InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
        BookType::L2_MBP,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(50),
        false,
        None,
        None,
    );

    // The snapshot fixture carries update ID 123456789
    let mut gapped = load_test_data("ws_orderbook_delta.json");
    gapped["topic"] = "orderbook.50.BTCUSDT".into();
    gapped["data"]["u"] = 123_456_791_u64.into();

    if after_gap {
        client.subscribe_book_deltas(book).unwrap();
        next_book_deltas(&mut rx).await;
        state.book_snapshot_drops.store(1, Ordering::SeqCst);
        state.book_updates.lock().await.push(gapped);
    } else {
        state.book_snapshot_drops.store(1, Ordering::SeqCst);
        client.subscribe_book_deltas(book).unwrap();
    }

    let snapshot = next_book_deltas(&mut rx).await;

    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(snapshot.deltas.len(), 5);
    assert_eq!(state.book_snapshot_drops.load(Ordering::SeqCst), 0);
    client.disconnect().await.unwrap();
}

// Recovery resubscribes a depth-1 topic that quotes also hold, so quotes must outlive the book
#[rstest]
#[tokio::test]
async fn test_data_client_shared_depth_one_recovery_keeps_quotes() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let topic = "orderbook.1.BTCUSDT";

    let quotes = SubscribeQuotes::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let book = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(1),
        false,
        None,
        None,
    );

    let unsubscribe_book = UnsubscribeBookDeltas::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    // The snapshot fixture uses the depth-1 topic and carries update ID 123456789
    let mut snapshot = load_test_data("ws_orderbook_snapshot.json");
    snapshot["ts"] = 1_709_891_700_000_u64.into();
    let mut gapped = load_test_data("ws_orderbook_delta.json");
    gapped["data"]["u"] = 123_456_791_u64.into();
    let mut later = load_test_data("ws_orderbook_snapshot.json");
    later["ts"] = 1_709_891_800_000_u64.into();

    // Consumes the subscribe snapshot first so the book can only sync from the injected one
    client.subscribe_quotes(quotes).unwrap();
    next_quote(&mut rx, UnixNanos::new(1_709_891_679_000_000_000)).await;
    client.subscribe_book_deltas(book).unwrap();
    state.book_updates.lock().await.push(snapshot);
    let synced = next_book_deltas(&mut rx).await;
    state.book_updates.lock().await.push(gapped);

    // The server answers only a subscribe with the fixture timestamp
    let resynced = next_book_deltas(&mut rx).await;
    client.unsubscribe_book_deltas(&unsubscribe_book).unwrap();
    state.book_updates.lock().await.push(later);
    let quote = next_quote(&mut rx, UnixNanos::new(1_709_891_800_000_000_000)).await;

    assert_eq!(synced.deltas[0].action, BookAction::Clear);
    assert_eq!(synced.ts_event, UnixNanos::new(1_709_891_700_000_000_000));
    assert_eq!(resynced.deltas[0].action, BookAction::Clear);
    assert_eq!(resynced.ts_event, UnixNanos::new(1_709_891_679_000_000_000));
    assert_eq!(quote.instrument_id, instrument_id);
    assert!(state.subscriptions.lock().await.iter().any(|t| t == topic));
    client.disconnect().await.unwrap();
}

async fn next_quote(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    ts_event: UnixNanos,
) -> QuoteTick {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Data(Data::Quote(quote)) = rx.recv().await.unwrap()
                && quote.ts_event == ts_event
            {
                return quote;
            }
        }
    })
    .await
    .expect("timeout waiting for quote")
}

async fn next_book_deltas(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> OrderBookDeltas {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Data(Data::BookDeltas(deltas)) = rx.recv().await.unwrap() {
                return *deltas;
            }
        }
    })
    .await
    .expect("timeout waiting for book deltas")
}

#[rstest]
#[tokio::test]
async fn test_data_client_reset_clears_state() {
    let (addr, _state) = start_test_server().await.unwrap();

    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();

    client.reset().unwrap();
    assert!(!client.is_connected());

    client.connect().await.unwrap();
    assert!(client.is_connected());

    client.reset().unwrap();
    assert!(!client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_data_client_emits_instruments_on_connect() {
    let (addr, _state) = start_test_server().await.unwrap();

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();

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
        Duration::from_secs(5),
    )
    .await;

    assert!(
        instruments_received.load(Ordering::Relaxed) > 0,
        "Expected to receive instrument events on connect"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_instrument_poll_refreshes_new_listing_without_definition_subscription() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.product_types = vec![BybitProductType::Option];
    config.base_url_ws_public = Some(format!("ws://{addr}/v5/public/option"));
    config.instrument_poll_interval_secs = Some(1);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let existing = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");
    let listed = InstrumentId::from("ETH-26JUN26-16500-P-OPTION.BYBIT");
    client
        .subscribe_instrument(SubscribeInstrument::new(
            existing,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_instrument_status(SubscribeInstrumentStatus::new(
            listed,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    state.new_option_listed.store(true, Ordering::Relaxed);

    let (definitions, status) = tokio::time::timeout(Duration::from_secs(5), async {
        let mut definitions = Vec::new();

        loop {
            match rx.recv().await.unwrap() {
                DataEvent::Data(Data::Instrument(definition)) => definitions.push(definition.id()),
                DataEvent::Data(Data::InstrumentStatus(status)) => break (definitions, status),
                _ => {}
            }
        }
    })
    .await
    .unwrap();

    client.disconnect().await.unwrap();

    assert_eq!(definitions, vec![existing, listed]);
    assert_eq!(status.instrument_id, listed);
    assert_eq!(status.action, MarketStatusAction::Trading);
}

#[rstest]
#[case::status_poll(false)]
#[case::instrument_and_status_poll(true)]
#[tokio::test]
async fn test_option_bulk_requests_load_all_base_coins(#[case] poll_instruments: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.product_types = vec![BybitProductType::Option];
    config.base_url_ws_public = Some(format!("ws://{addr}/v5/public/option"));
    config.instrument_poll_interval_secs = Some(1);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();

    client.connect().await.unwrap();

    let instrument = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(DataEvent::Data(Data::Instrument(instrument))) = rx.recv().await {
                break instrument;
            }
        }
    })
    .await
    .unwrap();

    let connect_queries = state.instrument_queries.lock().await.clone();
    state.instrument_queries.lock().await.clear();

    let request = RequestInstruments::new(
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        Some(*BYBIT_VENUE),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_instruments(request).unwrap();

    let refreshed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(DataEvent::Response(DataResponse::Instruments(response))) = rx.recv().await
            {
                break response.data;
            }
        }
    })
    .await
    .unwrap();

    let refresh_queries = state.instrument_queries.lock().await.clone();
    state.instrument_queries.lock().await.clear();

    let cmd = SubscribeInstrumentStatus::new(
        instrument.id(),
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    client.subscribe_instrument_status(cmd).unwrap();

    if poll_instruments {
        let cmd = SubscribeInstruments::new(
            Some(*BYBIT_CLIENT_ID),
            *BYBIT_VENUE,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        );
        client.subscribe_instruments(cmd).unwrap();
    }

    wait_until_async(
        || async { !state.instrument_queries.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;
    client.disconnect().await.unwrap();

    let expected = HashMap::from([
        ("category".to_string(), "option".to_string()),
        ("baseCoin".to_string(), "All".to_string()),
        ("limit".to_string(), "1000".to_string()),
    ]);
    assert_eq!(
        instrument.id(),
        InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT")
    );
    assert_eq!(refreshed.len(), 1);
    assert_eq!(refreshed[0].id(), instrument.id());
    assert_eq!(connect_queries, vec![expected.clone(), expected.clone()]);
    assert_eq!(refresh_queries, vec![expected.clone()]);

    for query in state.instrument_queries.lock().await.iter() {
        assert_eq!(query, &expected);
    }
}

#[rstest]
#[case::omitted(None, None)]
#[cfg_attr(
    target_pointer_width = "64",
    case::above_u32(NonZeroUsize::new(u32::MAX as usize + 2), Some("1000"))
)]
#[tokio::test]
async fn test_data_client_request_book_snapshot(
    #[case] depth: Option<NonZeroUsize>,
    #[case] expected_limit: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let request_id = UUID4::new();

    let request = RequestBookSnapshot::new(
        instrument_id,
        depth,
        Some(*BYBIT_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );
    client.request_book_snapshot(request).unwrap();

    let response = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.expect("channel closed") {
                DataEvent::Response(DataResponse::Book(response)) => return response,
                DataEvent::Data(Data::Instrument(_)) => {}
                event => panic!("Unexpected data event: {event:?}"),
            }
        }
    })
    .await
    .expect("timeout waiting for book snapshot response");

    client.disconnect().await.unwrap();

    let mut expected = HashMap::from([
        ("category".to_string(), "linear".to_string()),
        ("symbol".to_string(), "BTCUSDT".to_string()),
    ]);

    if let Some(expected_limit) = expected_limit {
        expected.insert("limit".to_string(), expected_limit.to_string());
    }

    assert_eq!(*state.book_queries.lock().await, vec![expected]);
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *BYBIT_CLIENT_ID);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.data.book_type, BookType::L2_MBP);
    assert_eq!(response.data.bids(None).count(), 3);
    assert_eq!(response.data.asks(None).count(), 3);
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_funding_rates() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    // Drain instrument events from connect
    tokio::time::sleep(Duration::from_millis(500)).await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let request = RequestFundingRates::new(
        instrument_id,
        None,
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    client.request_funding_rates(request).unwrap();

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for funding rates response")
        .expect("channel closed");

    assert!(
        matches!(event, DataEvent::Response(DataResponse::FundingRates(_))),
        "Expected FundingRates response, was: {event:?}"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_funding_rates_rejects_spot() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;

    let instrument_id = InstrumentId::from("BTCUSDT-SPOT.BYBIT");
    let request = RequestFundingRates::new(
        instrument_id,
        None,
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    let result = client.request_funding_rates(request);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Funding rates not available for Spot instruments"),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_funding_rates_rejects_option() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    tokio::time::sleep(Duration::from_millis(500)).await;

    let instrument_id = InstrumentId::from("BTC-26DEC25-100000-C-OPTION.BYBIT");
    let request = RequestFundingRates::new(
        instrument_id,
        None,
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    let result = client.request_funding_rates(request);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Funding rates not available for Option instruments"),
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_request_instruments() {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    // Drain instrument events from connect
    tokio::time::sleep(Duration::from_millis(500)).await;

    while rx.try_recv().is_ok() {}

    let request = RequestInstruments::new(
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
        Some(*BYBIT_VENUE),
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
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);

    let config = create_test_config(addr);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    // Drain instrument events from connect
    tokio::time::sleep(Duration::from_millis(500)).await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(*BYBIT_CLIENT_ID),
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
#[case::shared_quotes_first(1, true, true)]
#[case::shared_book_first(1, false, false)]
#[case::shared_remove_book_first(1, true, false)]
#[case::shared_remove_quotes_first(1, false, true)]
#[case::deeper_remove_quotes_first(50, true, true)]
#[case::deeper_remove_book_first(50, false, false)]
#[tokio::test]
async fn test_data_client_book_quote_topic_lifetime(
    #[case] depth: usize,
    #[case] quotes_first: bool,
    #[case] remove_quotes_first: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let quotes = SubscribeQuotes::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let book = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(depth),
        false,
        None,
        None,
    );

    for subscribe_quotes in [quotes_first, !quotes_first] {
        if subscribe_quotes {
            client.subscribe_quotes(quotes.clone()).unwrap();
        } else {
            client.subscribe_book_deltas(book.clone()).unwrap();
        }
    }
    let mut expected_topics = vec!["orderbook.1.BTCUSDT".to_string()];
    if depth != 1 {
        expected_topics.push(format!("orderbook.{depth}.BTCUSDT"));
    }
    wait_until_async(
        || async {
            let mut topics = state.subscriptions.lock().await.clone();
            topics.sort();
            topics == expected_topics
        },
        Duration::from_secs(5),
    )
    .await;

    let mut different_depth = book.clone();
    different_depth.depth = NonZeroUsize::new(if depth == 1 { 50 } else { 1 });
    assert_eq!(
        client
            .subscribe_book_deltas(different_depth)
            .unwrap_err()
            .to_string(),
        format!("Already subscribed to book depth {depth} for {instrument_id}"),
    );

    // Repeating either request must not acquire another transport reference
    client.subscribe_quotes(quotes).unwrap();
    client.subscribe_book_deltas(book).unwrap();
    let unsubscribe_quotes = UnsubscribeQuotes::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let unsubscribe_book = UnsubscribeBookDeltas::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    if remove_quotes_first {
        client.unsubscribe_quotes(&unsubscribe_quotes).unwrap();
    } else {
        client.unsubscribe_book_deltas(&unsubscribe_book).unwrap();
    }
    let remaining_depth = if remove_quotes_first { depth } else { 1 };
    let mut snapshot = load_test_data("ws_orderbook_snapshot.json");
    snapshot["topic"] = format!("orderbook.{remaining_depth}.BTCUSDT").into();
    snapshot["ts"] = 1_709_891_700_000_u64.into();
    state.book_updates.lock().await.push(snapshot);
    let expected_ts = UnixNanos::new(1_709_891_700_000_000_000);
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.unwrap() {
                DataEvent::Data(Data::Quote(quote)) if quote.ts_event == expected_ts => {
                    assert!(!remove_quotes_first);
                    assert_eq!(quote.instrument_id, instrument_id);
                    assert_eq!(quote.bid_price.as_decimal(), Decimal::from(27450));
                    assert_eq!(quote.ask_price.as_decimal(), Decimal::from(27451));
                    break;
                }
                DataEvent::Data(Data::BookDeltas(deltas)) if deltas.ts_event == expected_ts => {
                    assert!(remove_quotes_first);
                    assert_eq!(deltas.instrument_id, instrument_id);
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("remaining subscriber must still receive fresh book data");

    if remove_quotes_first {
        client.unsubscribe_book_deltas(&unsubscribe_book).unwrap();
    } else {
        client.unsubscribe_quotes(&unsubscribe_quotes).unwrap();
    }
    wait_until_async(
        || async { state.subscriptions.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;
    assert!(state.subscriptions.lock().await.is_empty());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_failed_quote_subscription_keeps_shared_book_topic() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let quotes = SubscribeQuotes::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let book = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        NonZeroUsize::new(1),
        false,
        None,
        None,
    );
    let unsubscribe_quotes = UnsubscribeQuotes::new(
        instrument_id,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    // The command channel is closed before connect, so the quote subscription fails
    client.subscribe_quotes(quotes).unwrap();
    client.connect().await.unwrap();
    client.subscribe_book_deltas(book).unwrap();
    let subscribed = next_book_deltas(&mut rx).await;
    client.unsubscribe_quotes(&unsubscribe_quotes).unwrap();
    let mut snapshot = load_test_data("ws_orderbook_snapshot.json");
    snapshot["ts"] = 1_709_891_700_000_u64.into();
    state.book_updates.lock().await.push(snapshot);
    let updated = next_book_deltas(&mut rx).await;

    assert_eq!(
        subscribed.ts_event,
        UnixNanos::new(1_709_891_679_000_000_000)
    );
    assert_eq!(updated.ts_event, UnixNanos::new(1_709_891_700_000_000_000));
    assert_eq!(*state.subscriptions.lock().await, ["orderbook.1.BTCUSDT"]);
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::open(false, 1_672_324_800_000_000_000)]
#[case::close(true, 1_672_325_100_000_000_000)]
#[tokio::test]
async fn test_data_client_live_bar_timestamp(#[case] on_close: bool, #[case] expected: u64) {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.bars_timestamp_on_close = on_close;
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
    client
        .subscribe_bars(SubscribeBars::new(
            bar_type,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
        .unwrap();
    let bar = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(DataEvent::Data(Data::Bar(bar))) = rx.recv().await {
                break bar;
            }
        }
    })
    .await
    .unwrap();
    client.disconnect().await.unwrap();
    assert_eq!(bar.bar_type, bar_type);
    assert_eq!(bar.ts_event, UnixNanos::from(expected));
}

#[rstest]
#[case::open(false, 1_709_891_679_000_000_000)]
#[case::close(true, 1_709_891_979_000_000_000)]
#[tokio::test]
async fn test_data_client_request_bar_timestamp(#[case] on_close: bool, #[case] expected: u64) {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.bars_timestamp_on_close = on_close;
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
    let request = RequestBars::new(
        bar_type,
        None,
        None,
        NonZeroUsize::new(1),
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    let request_id = request.request_id;
    client.request_bars(request).unwrap();
    let response = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(DataEvent::Response(DataResponse::Bars(response))) = rx.recv().await {
                break response;
            }
        }
    })
    .await
    .unwrap();
    client.disconnect().await.unwrap();
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(response.data.len(), 1);
    assert_eq!(response.data[0].ts_event, UnixNanos::from(expected));
    assert_eq!(
        response.data[0].ts_init,
        UnixNanos::from(1_709_891_979_000_000_000)
    );
}

#[rstest]
#[case::metadata_only(None)]
#[case::with_identifier(Some("bybit-liquidations"))]
#[tokio::test]
async fn test_data_client_subscribe_liquidations_emits_subscribed_data_type(
    #[case] identifier: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let data_type = liquidation_data_type(Some("BTCUSDT-LINEAR.BYBIT"), identifier);

    client
        .subscribe(subscribe_custom_data(data_type.clone()))
        .unwrap();

    wait_for_server_topics(&state, &["allLiquidation.BTCUSDT"]).await;
    let events = recv_custom_data(&mut rx, 2).await;
    let long = as_liquidation(&events[0]);
    let short = as_liquidation(&events[1]);

    assert_eq!(events[0].data_type, data_type);
    assert_eq!(events[0].data_type.topic(), data_type.topic());
    assert_eq!(events[0].data_type.identifier(), identifier);
    assert_eq!(events[1].data_type, data_type);
    assert_eq!(long.instrument_id, instrument_id);
    assert_eq!(long.position_side, PositionSide::Long);
    assert_eq!(long.bankruptcy_price, Price::from("96250.5"));
    assert_eq!(long.quantity, Quantity::from("0.015"));
    assert_eq!(long.ts_event, UnixNanos::new(1_739_502_302_929_000_000));
    assert_eq!(short.instrument_id, instrument_id);
    assert_eq!(short.position_side, PositionSide::Short);
    assert_eq!(short.bankruptcy_price, Price::from("97410.0"));
    assert_eq!(short.quantity, Quantity::from("1.250"));
    assert_eq!(short.ts_event, UnixNanos::new(1_739_502_303_011_000_000));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_unsubscribe_liquidations() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();
    let data_type = liquidation_data_type(Some("BTCUSDT-LINEAR.BYBIT"), None);
    client
        .subscribe(subscribe_custom_data(data_type.clone()))
        .unwrap();
    wait_for_server_topics(&state, &["allLiquidation.BTCUSDT"]).await;

    client
        .unsubscribe(&unsubscribe_custom_data(data_type))
        .unwrap();

    wait_for_server_topics(&state, &[]).await;
    assert!(state.subscriptions.lock().await.is_empty());
    assert!(state.subscription_events.lock().await.is_empty());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_liquidations_routes_inverse_to_inverse_client() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut frame = load_test_data("ws_all_liquidation.json");
    frame["topic"] = "allLiquidation.BTCUSD".into();
    frame["data"][0]["s"] = "BTCUSD".into();
    frame["data"][0]["v"] = "1500".into();
    frame["data"][1]["s"] = "BTCUSD".into();
    frame["data"][1]["v"] = "25000".into();
    *state.liquidation_frame.lock().await = Some(frame);
    let mut config = create_test_config(addr);
    config.product_types = vec![BybitProductType::Linear, BybitProductType::Inverse];
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("BTCUSD-INVERSE.BYBIT");
    let data_type = liquidation_data_type(Some("BTCUSD-INVERSE.BYBIT"), None);

    client
        .subscribe(subscribe_custom_data(data_type.clone()))
        .unwrap();

    // Only the inverse stream resolves BTCUSD to the inverse instrument
    wait_for_server_topics(&state, &["allLiquidation.BTCUSD"]).await;
    let events = recv_custom_data(&mut rx, 2).await;
    let long = as_liquidation(&events[0]);
    let short = as_liquidation(&events[1]);

    assert_eq!(events[0].data_type, data_type);
    assert_eq!(events[1].data_type, data_type);
    assert_eq!(long.instrument_id, instrument_id);
    assert_eq!(long.position_side, PositionSide::Long);
    assert_eq!(long.bankruptcy_price, Price::from("96250.5"));
    assert_eq!(long.quantity, Quantity::from("1500"));
    assert_eq!(long.ts_event, UnixNanos::new(1_739_502_302_929_000_000));
    assert_eq!(short.instrument_id, instrument_id);
    assert_eq!(short.position_side, PositionSide::Short);
    assert_eq!(short.bankruptcy_price, Price::from("97410.0"));
    assert_eq!(short.quantity, Quantity::from("25000"));
    assert_eq!(short.ts_event, UnixNanos::new(1_739_502_303_011_000_000));

    client.disconnect().await.unwrap();
}

#[rstest]
#[case::spot(
    Some("BTCUSDT-SPOT.BYBIT"),
    "Liquidations not available for Spot instruments"
)]
#[case::option(
    Some("BTC-26DEC25-100000-C-OPTION.BYBIT"),
    "Liquidations not available for Option instruments"
)]
#[case::missing_instrument_id(None, "BybitLiquidation requires `instrument_id` metadata")]
#[case::invalid_instrument_id(
    Some("BTCUSDT-LINEAR"),
    concat!(
        "Invalid instrument_id metadata `BTCUSDT-LINEAR`: invalid `InstrumentId` value ",
        "'BTCUSDT-LINEAR': missing '.' separator between symbol and venue components",
    )
)]
#[case::other_venue(
    Some("BTCUSDT-PERP.BINANCE"),
    "BybitLiquidation requires a BYBIT instrument, received BTCUSDT-PERP.BINANCE"
)]
#[case::unknown_product(
    Some("BTCUSDT.BYBIT"),
    "Liquidations require a -LINEAR or -INVERSE instrument, received BTCUSDT.BYBIT"
)]
#[case::inverse_without_client(
    Some("BTCUSD-INVERSE.BYBIT"),
    "No Bybit WebSocket client configured for Inverse"
)]
#[tokio::test]
async fn test_data_client_subscribe_liquidations_rejects(
    #[case] instrument_id: Option<&str>,
    #[case] expected_error: &str,
) {
    let (addr, _state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();
    let data_type = liquidation_data_type(instrument_id, None);

    let error = client
        .subscribe(subscribe_custom_data(data_type))
        .unwrap_err();

    assert_eq!(error.to_string(), expected_error);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_unsupported_custom_data_type_is_ignored() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();
    let unsupported = DataType::new("BybitOpenInterest", None, None);

    client
        .subscribe(subscribe_custom_data(unsupported.clone()))
        .unwrap();
    client
        .unsubscribe(&unsubscribe_custom_data(unsupported))
        .unwrap();
    client
        .subscribe(subscribe_custom_data(liquidation_data_type(
            Some("BTCUSDT-LINEAR.BYBIT"),
            None,
        )))
        .unwrap();

    wait_for_server_topics(&state, &["allLiquidation.BTCUSDT"]).await;
    assert_eq!(
        *state.subscription_events.lock().await,
        vec![("allLiquidation.BTCUSDT".to_string(), true)],
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_duplicate_liquidation_subscription() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();
    let data_type = liquidation_data_type(Some("BTCUSDT-LINEAR.BYBIT"), None);
    let other_data_type = liquidation_data_type(Some("BTCUSDT-LINEAR.BYBIT"), Some("other"));
    client
        .subscribe(subscribe_custom_data(data_type.clone()))
        .unwrap();
    wait_for_server_topics(&state, &["allLiquidation.BTCUSDT"]).await;
    recv_custom_data(&mut rx, 2).await;

    // Repeating the request must not acquire another transport reference
    client
        .subscribe(subscribe_custom_data(data_type.clone()))
        .unwrap();
    let error = client
        .subscribe(subscribe_custom_data(other_data_type))
        .unwrap_err();
    client
        .unsubscribe(&unsubscribe_custom_data(data_type.clone()))
        .unwrap();
    wait_for_server_topics(&state, &[]).await;

    let mut frame = load_test_data("ws_all_liquidation.json");
    frame["data"][0]["T"] = 1_739_502_310_000_u64.into();
    frame["data"][1]["T"] = 1_739_502_310_500_u64.into();
    *state.liquidation_frame.lock().await = Some(frame);
    client
        .subscribe(subscribe_custom_data(data_type.clone()))
        .unwrap();
    wait_for_server_topics(&state, &["allLiquidation.BTCUSDT"]).await;
    let events = recv_custom_data(&mut rx, 2).await;

    assert_eq!(
        error.to_string(),
        format!(
            "Already subscribed to liquidations for BTCUSDT-LINEAR.BYBIT as {}",
            data_type.topic()
        ),
    );
    assert_eq!(events[0].data_type, data_type);
    assert_eq!(events[1].data_type, data_type);
    assert_eq!(
        as_liquidation(&events[0]).ts_event,
        UnixNanos::new(1_739_502_310_000_000_000)
    );
    assert_eq!(
        as_liquidation(&events[1]).ts_event,
        UnixNanos::new(1_739_502_310_500_000_000)
    );

    client.disconnect().await.unwrap();
}
