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

//! Integration tests for `BybitDataClient`.
//!
//! These tests verify the full data flow from WebSocket messages through
//! parsing to event emission via the data event channel.

use std::{
    collections::{HashMap, HashSet, VecDeque},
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
        Query, Request, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{StatusCode, Uri},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse, Json, Response},
    routing::get,
};
use jiff::Timestamp;
use nautilus_bybit::{
    common::{
        consts::{BYBIT_CLIENT_ID, BYBIT_VENUE},
        enums::{BybitEnvironment, BybitKlineInterval, BybitProductType},
    },
    config::BybitDataClientConfig,
    data::BybitDataClient,
    data_types::BybitLiquidation,
    http::{client::BybitHttpClient, query::BybitKlinesParams},
};
use nautilus_common::{
    clients::DataClient,
    live::runner::{replace_system_event_sender, set_data_event_sender},
    messages::{
        DataEvent, SystemEvent,
        data::{
            DataRequestFailed, DataResponse, RequestBars, RequestBookSnapshot, RequestFundingRates,
            RequestInstrument, RequestInstruments, RequestOptionChainReferencePrice, RequestTrades,
            SubscribeBars, SubscribeBookDeltas, SubscribeCustomData, SubscribeInstrument,
            SubscribeInstrumentStatus, SubscribeInstruments, SubscribeMarkPrices,
            SubscribeOptionGreeks, SubscribeQuotes, SubscribeTrades, SubscriptionError,
            UnsubscribeBars, UnsubscribeBookDeltas, UnsubscribeCustomData, UnsubscribeMarkPrices,
            UnsubscribeOptionGreeks, UnsubscribeQuotes, UnsubscribeTrades,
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
    data::{
        Bar, BarType, CustomData, Data, DataType, MarkPriceUpdate, OrderBookDeltas, QuoteTick,
        TradeTick,
    },
    enums::{AggressorSide, BookAction, BookType, MarketStatusAction, PositionSide, RecordFlag},
    identifiers::{InstrumentId, OptionSeriesId, TradeId, Venue},
    instruments::{Instrument, InstrumentAny},
    types::{Price, Quantity},
};
use nautilus_network::{http::HttpClient, websocket::TransportBackend};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use ustr::Ustr;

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
    stream_updates: Arc<tokio::sync::Mutex<Vec<Value>>>,
    subscription_frames: Arc<tokio::sync::Mutex<HashMap<&'static str, Vec<Value>>>>,
    book_snapshot_drops: Arc<AtomicUsize>,
    liquidation_frame: Arc<tokio::sync::Mutex<Option<Value>>>,
    instrument_error_categories: Arc<tokio::sync::Mutex<Vec<String>>>,
    instruments_empty: Arc<AtomicBool>,
    trade_queries: Arc<tokio::sync::Mutex<Vec<HashMap<String, String>>>>,
    trade_response: Arc<tokio::sync::Mutex<Option<(StatusCode, Value)>>>,
    market_gate: Arc<tokio::sync::Mutex<Option<MarketGate>>>,
    market_responses: Arc<tokio::sync::Mutex<HashMap<&'static str, VecDeque<Value>>>>,
}

#[derive(Clone)]
struct MarketGate {
    arrivals: tokio::sync::mpsc::UnboundedSender<Uri>,
    release: tokio::sync::watch::Receiver<bool>,
    query: Option<&'static str>,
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
            stream_updates: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            subscription_frames: Arc::default(),
            book_snapshot_drops: Arc::new(AtomicUsize::new(0)),
            liquidation_frame: Arc::new(tokio::sync::Mutex::new(None)),
            instrument_error_categories: Arc::default(),
            instruments_empty: Arc::default(),
            trade_queries: Arc::default(),
            trade_response: Arc::default(),
            market_gate: Arc::default(),
            market_responses: Arc::default(),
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

    if let Some(symbol) = query.get("symbol") {
        instruments["result"]["list"]
            .as_array_mut()
            .unwrap()
            .retain(|row| row["symbol"].as_str() == Some(symbol));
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

async fn intercept_market_request(
    State(state): State<TestServerState>,
    request: Request,
    next: Next,
) -> Response {
    let uri = request.uri();
    if uri.path().starts_with("/v5/market/") {
        let gate = state.market_gate.lock().await.clone();
        if let Some(mut gate) = gate
            && gate
                .query
                .is_none_or(|query| uri.query().is_some_and(|actual| actual.contains(query)))
        {
            gate.arrivals.send(uri.clone()).unwrap();
            gate.release.wait_for(|released| *released).await.unwrap();
        }

        let response = state
            .market_responses
            .lock()
            .await
            .get_mut(uri.path())
            .and_then(VecDeque::pop_front);

        if let Some(response) = response {
            return Json(response).into_response();
        }
    }

    next.run(request).await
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

        for update in std::mem::take(&mut *state.stream_updates.lock().await) {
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
                            && let Some(first_topic) = topics.first().and_then(Value::as_str)
                            && send_subscription_frames(&mut socket, &state, first_topic)
                                .await
                                .is_err()
                        {
                            break;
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
        .layer(from_fn_with_state(state.clone(), intercept_market_request))
        .with_state(state)
}

async fn send_subscription_frames(
    socket: &mut WebSocket,
    state: &TestServerState,
    topic: &str,
) -> Result<(), axum::Error> {
    let frames = state.subscription_frames.lock().await.get(topic).cloned();
    if let Some(frames) = frames {
        for frame in frames {
            socket.send(Message::Text(frame.to_string().into())).await?;
        }

        return Ok(());
    }

    let frame = if topic.contains("publicTrade") {
        load_test_data("ws_public_trade.json")
    } else if topic.contains("orderbook") {
        // Answers the subscribe without its snapshot
        if state
            .book_snapshot_drops
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |drops| {
                drops.checked_sub(1)
            })
            .is_ok()
        {
            return Ok(());
        }

        let mut orderbook = load_test_data("ws_orderbook_snapshot.json");
        orderbook["topic"] = topic.into();
        orderbook["data"]["s"] = topic.rsplit('.').next().unwrap().into();
        orderbook
    } else if topic == "tickers.BTCUSDT" {
        load_test_data("ws_ticker_linear.json")
    } else if topic.contains("kline") {
        let mut kline = load_test_data("ws_kline.json");
        kline["data"][0]["confirm"] = json!(true);
        kline
    } else if topic.starts_with("allLiquidation") {
        state
            .liquidation_frame
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| load_test_data("ws_all_liquidation.json"))
    } else {
        return Ok(());
    };

    socket.send(Message::Text(frame.to_string().into())).await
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
) -> DataRequestFailed {
    tokio::time::timeout(Duration::from_secs(5), async {
        match receiver.recv().await {
            Some(DataEvent::RequestFailed(failure)) if failure.request_id == request_id => failure,
            Some(event) => panic!("failed request emitted {event:?} before the failure"),
            None => panic!("data event channel closed"),
        }
    })
    .await
    .expect("timeout waiting for request failure")
}

async fn recv_instrument_publications(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    count: usize,
) -> Vec<InstrumentAny> {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut instruments = Vec::with_capacity(count);
        for _ in 0..count {
            let Some(DataEvent::Data(Data::Instrument(instrument))) = receiver.recv().await else {
                panic!("expected instrument publication before request completion");
            };
            instruments.push(*instrument);
        }
        instruments
    })
    .await
    .expect("timeout waiting for instrument publications")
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

#[rstest]
#[case::valid(Some("97000.125"), None, Some("97000.125"))]
#[case::wrong_before_match(Some("97000.125"), Some(json!("95000.25")), Some("97000.125"))]
#[case::wrong_before_zero(Some("0"), Some(json!("95000.25")), None)]
#[case::malformed_wrong_before_match(Some("97000.125"), Some(json!(false)), Some("97000.125"))]
#[case::zero(Some("0"), None, None)]
#[case::negative(Some("-1"), None, None)]
#[case::empty(None, None, None)]
#[tokio::test]
async fn test_option_chain_reference_price_response(
    #[case] value: Option<&str>,
    #[case] wrong_price: Option<Value>,
    #[case] expected: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut payload = option_ticker_response(0, value.unwrap_or("0"));
    if value.is_none() {
        payload["result"]["list"] = json!([]);
    }

    if let Some(wrong_price) = wrong_price {
        let rows = payload["result"]["list"].as_array_mut().unwrap();
        let mut wrong = rows[0].clone();
        wrong["symbol"] = json!("BTC-28MAR25-95000-C");
        wrong["underlyingPrice"] = wrong_price;
        rows.insert(0, wrong);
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
#[case::series_venue(
    "BTC-28MAR25-90000-C-OPTION.BYBIT",
    "OTHER",
    "invalid Bybit option series venue"
)]
#[case::instrument_venue(
    "BTC-28MAR25-90000-C-OPTION.OTHER",
    "BYBIT",
    "invalid Bybit option instrument venue"
)]
#[case::wrong_product(
    "BTC-28MAR25-90000-C-LINEAR.BYBIT",
    "BYBIT",
    "invalid Bybit option symbol"
)]
#[case::missing_suffix(
    "BTC-28MAR25-90000-C-USDT.BYBIT",
    "BYBIT",
    "invalid Bybit option symbol"
)]
#[case::empty_symbol("-OPTION.BYBIT", "BYBIT", "invalid Bybit option symbol")]
#[tokio::test]
async fn test_option_chain_reference_price_rejects_invalid_identity_before_admission(
    #[case] instrument_id: &str,
    #[case] series_venue: &str,
    #[case] expected: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let series_id = OptionSeriesId::new_derived(
        Venue::from(series_venue),
        Ustr::from("BTC"),
        Ustr::from("USDT"),
        UnixNanos::from(1_743_120_000_000_000_000),
    );

    let request = RequestOptionChainReferencePrice::new(
        series_id,
        InstrumentId::from(instrument_id),
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::from(42),
        None,
    );

    let result = client.request_option_chain_reference_price(request);
    client.disconnect().await.unwrap();

    let error = result.unwrap_err().to_string();
    assert!(error.starts_with(expected), "{error}");
    assert!(state.ticker_queries.lock().await.is_empty());
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[rstest]
#[case::invalid(
    0,
    "not_a_number",
    None,
    "failed to parse Bybit option underlying price"
)]
#[case::unrepresentable(
    0,
    "79228162514264337593543950335",
    None,
    "failed to convert Bybit option underlying price"
)]
#[case::venue_error(10001, "97000.125", None, "10001")]
#[case::wrong_symbol(0, "97000.125", Some(("symbol", "BTC-28MAR25-95000-C")), "did not include requested symbol 'BTC-28MAR25-90000-C'")]
#[case::wrong_category(0, "97000.125", Some(("category", "linear")), "category 'linear' does not match requested 'option'")]
#[tokio::test]
async fn test_option_chain_reference_price_failure_sends_no_response(
    #[case] ret_code: i64,
    #[case] value: &str,
    #[case] mismatch: Option<(&str, &str)>,
    #[case] cause: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut payload = option_ticker_response(ret_code, value);
    match mismatch {
        Some(("symbol", symbol)) => payload["result"]["list"][0]["symbol"] = json!(symbol),
        Some((field, actual)) => payload["result"][field] = json!(actual),
        None => (),
    }

    *state.ticker_response.lock().await = Some(payload);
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
    let failure = recv_first_request_failed(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    let reason = failure.reason;
    assert!(failure.response.is_none());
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
async fn test_request_instruments_product_failure_retains_previous_products(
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
    let keeps_partial = failed_category == "spot";
    let published = recv_instrument_publications(&mut rx, if keeps_partial { 2 } else { 0 }).await;
    let failure = recv_first_request_failed(&mut rx, request_id).await;

    let reason = failure.reason;
    assert!(
        reason.contains(&format!(
            "failed to fetch Bybit instruments for {failed_log}"
        )),
        "{reason}"
    );

    if keeps_partial {
        let Some(DataResponse::Instruments(response)) = failure.response else {
            panic!("expected partial instruments response");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.client_id, *BYBIT_CLIENT_ID);
        assert_eq!(response.venue, *BYBIT_VENUE);
        let ids: Vec<_> = response.data.iter().map(Instrument::id).collect();
        assert_eq!(
            ids,
            [
                InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
                InstrumentId::from("ETHUSDT-LINEAR.BYBIT"),
            ],
        );
        assert_eq!(
            published.iter().map(Instrument::id).collect::<Vec<_>>(),
            ids
        );

        let trade_request_id = UUID4::new();
        client
            .request_trades(RequestTrades::new(
                ids[0],
                None,
                None,
                None,
                Some(*BYBIT_CLIENT_ID),
                trade_request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();
        let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .expect("timeout waiting for follow-up trades response");
        let Some(DataEvent::Response(DataResponse::Trades(trades))) = event else {
            panic!("cached partial definition must support a trade request, received {event:?}");
        };
        let queries = state.trade_queries.lock().await;
        assert_eq!(trades.correlation_id, trade_request_id);
        assert_eq!(trades.instrument_ids, [ids[0]]);
        assert_eq!(trades.data.len(), 1);
        assert_eq!(trades.data[0].instrument_id, ids[0]);
        assert_eq!(queries.len(), 1);
        assert_eq!(
            queries[0].get("symbol").map(String::as_str),
            Some("BTCUSDT")
        );
    } else {
        assert!(failure.response.is_none());
    }

    client.disconnect().await.unwrap();
    assert_no_instrument_publication(&mut rx);
}

#[derive(Clone, Copy)]
enum InstrumentPageFailure {
    Venue,
    InvalidRow,
    UndecodableRow,
    InvalidCurrency,
    InvalidSymbol,
    Cursor,
}

#[rstest]
#[case::venue(InstrumentPageFailure::Venue, "10001", false, false)]
#[case::invalid_row(
    InstrumentPageFailure::InvalidRow,
    "failed to parse Bybit instrument",
    true,
    false
)]
#[case::bounded_invalid_row(
    InstrumentPageFailure::InvalidRow,
    "failed to parse Bybit instrument",
    true,
    true
)]
#[case::undecodable_row(
    InstrumentPageFailure::UndecodableRow,
    "invalid type: boolean",
    true,
    false
)]
#[case::currency(InstrumentPageFailure::InvalidCurrency, "baseCoin", true, false)]
#[case::symbol(
    InstrumentPageFailure::InvalidSymbol,
    "failed to parse Bybit instrument -LINEAR",
    true,
    false
)]
#[case::cursor(
    InstrumentPageFailure::Cursor,
    "pagination cursor did not advance",
    true,
    false
)]
#[tokio::test]
async fn test_request_instruments_retains_valid_definitions_from_failed_walk(
    #[case] failure: InstrumentPageFailure,
    #[case] cause: &str,
    #[case] keeps_second_page: bool,
    #[case] bounded: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut first = load_test_data("http_get_instruments_linear.json");
    let mut second = first.clone();
    first["result"]["list"].as_array_mut().unwrap().truncate(1);
    first["result"]["nextPageCursor"] = json!("after-btc");
    second["result"]["list"].as_array_mut().unwrap().remove(0);

    let second = match failure {
        InstrumentPageFailure::Venue => invalid_market_request(),
        InstrumentPageFailure::InvalidRow
        | InstrumentPageFailure::UndecodableRow
        | InstrumentPageFailure::InvalidCurrency
        | InstrumentPageFailure::InvalidSymbol => {
            let rows = second["result"]["list"].as_array_mut().unwrap();
            let mut invalid = rows[0].clone();
            invalid["symbol"] = json!("INVALIDUSDT");
            match failure {
                InstrumentPageFailure::InvalidCurrency => invalid["baseCoin"] = json!(" "),
                InstrumentPageFailure::InvalidSymbol => invalid["symbol"] = json!(""),
                InstrumentPageFailure::UndecodableRow => {
                    invalid["priceFilter"]["tickSize"] = json!(false);
                }
                _ => invalid["priceFilter"]["tickSize"] = json!("0"),
            }

            rows.insert(0, invalid);
            second
        }
        InstrumentPageFailure::Cursor => {
            second["result"]["nextPageCursor"] = json!("after-btc");
            second
        }
    };

    state.market_responses.lock().await.insert(
        "/v5/market/instruments-info",
        VecDeque::from([first, second]),
    );
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let request_id = UUID4::new();
    let start = bounded.then(|| Timestamp::from_millisecond(1_709_891_000_000).unwrap());
    client
        .request_instruments(RequestInstruments::new(
            start,
            None,
            Some(*BYBIT_CLIENT_ID),
            Some(*BYBIT_VENUE),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    let count = if bounded {
        0
    } else {
        1 + usize::from(keeps_second_page)
    };
    let published = recv_instrument_publications(&mut rx, count).await;
    let failure = recv_first_request_failed(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    assert!(failure.reason.contains(cause), "{failure:?}");

    let Some(DataResponse::Instruments(response)) = failure.response else {
        panic!("expected partial instrument definitions");
    };

    let mut expected = vec![InstrumentId::from("BTCUSDT-LINEAR.BYBIT")];
    if keeps_second_page {
        expected.push(InstrumentId::from("ETHUSDT-LINEAR.BYBIT"));
    }

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *BYBIT_CLIENT_ID);
    assert_eq!(response.venue, *BYBIT_VENUE);
    assert_eq!(response.start, datetime_to_unix_nanos(start));
    assert_eq!(response.end, None);
    assert_eq!(
        response.data.iter().map(Instrument::id).collect::<Vec<_>>(),
        expected
    );

    if !bounded {
        assert_eq!(published.len(), response.data.len());
        for (published, definition) in published.iter().zip(&response.data) {
            assert!(published.same_definition(definition));
            assert_eq!(published.ts_init(), definition.ts_init());
        }
    }
    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[case::reset(false)]
#[case::drop(true)]
#[tokio::test]
async fn test_shutdown_retains_completed_instrument_pages(#[case] drop_client: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let mut first = load_test_data("http_get_instruments_linear.json");
    first["result"]["list"].as_array_mut().unwrap().truncate(1);
    first["result"]["nextPageCursor"] = json!("after-btc");
    state
        .market_responses
        .lock()
        .await
        .insert("/v5/market/instruments-info", VecDeque::from([first]));

    let (arrivals, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (release_tx, release) = tokio::sync::watch::channel(false);
    *state.market_gate.lock().await = Some(MarketGate {
        arrivals,
        release,
        query: Some("cursor=after-btc"),
    });

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let request_id = UUID4::new();
    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(*BYBIT_CLIENT_ID),
            Some(*BYBIT_VENUE),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let next_page = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("second page must arrive before shutdown")
        .unwrap();
    let mut client = Some(client);
    if drop_client {
        drop(client.take());
    } else {
        client.as_mut().unwrap().reset().unwrap();
    }

    let failure = recv_first_request_failed(&mut rx, request_id).await;
    release_tx.send(true).unwrap();

    if let Some(mut client) = client {
        client.disconnect().await.unwrap();
    }

    assert_eq!(next_page.path(), "/v5/market/instruments-info");
    assert!(failure.reason.contains("cancelled"), "{failure:?}");

    let Some(DataResponse::Instruments(response)) = failure.response else {
        panic!("expected completed page in partial response");
    };

    assert_eq!(response.correlation_id, request_id);
    let ids: Vec<_> = response.data.iter().map(Instrument::id).collect();
    assert_eq!(ids, [InstrumentId::from("BTCUSDT-LINEAR.BYBIT")]);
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

fn mixed_recent_trades() -> Value {
    let mut trades = load_test_data("http_get_trades_recent_linear_ordering.json");
    let list = trades["result"]["list"].as_array_mut().unwrap();
    list.swap(1, 3);
    trades
}

fn assert_recent_trades(trades: &[TradeTick], instrument_id: InstrumentId) {
    let expected = [
        (
            "77017da2-3842-5491-aebc-fcba7f621aed",
            1_798_413_351_289_000_000,
            "49076.1",
            "0.014",
            AggressorSide::Buy,
        ),
        (
            "962d0cb8-3d36-524b-879b-771bbe6640be",
            1_798_413_356_415_000_000,
            "48750.0",
            "0.023",
            AggressorSide::Sell,
        ),
        (
            "d530a4d2-898d-5d6b-a489-b3978f181472",
            1_798_413_361_515_000_000,
            "49500.0",
            "0.012",
            AggressorSide::Buy,
        ),
        (
            "25972f41-07b6-57e4-96e8-7bde9c8c1ac4",
            1_798_413_361_515_000_000,
            "49386.8",
            "0.001",
            AggressorSide::Buy,
        ),
    ]
    .map(|(id, timestamp, price, size, side)| {
        let timestamp = UnixNanos::new(timestamp);

        TradeTick::new(
            instrument_id,
            Price::from(price),
            Quantity::from(size),
            side,
            TradeId::new(id),
            timestamp,
            timestamp,
        )
    });

    assert_eq!(trades, expected);

    for (trade, expected) in trades.iter().zip(expected) {
        assert_eq!(trade.price.precision, expected.price.precision);
        assert_eq!(trade.size.precision, expected.size.precision);
    }
}

fn recent_trades_with_missing_price() -> Value {
    let mut trades = mixed_recent_trades();
    let list = trades["result"]["list"]
        .as_array_mut()
        .expect("recent-trade list");
    let mut bad = list[0].clone();
    bad.as_object_mut().expect("recent trade").remove("price");
    bad["execId"] = json!("missing-price");
    list.insert(2, bad);
    trades
}

fn recent_trades_with_unparsed_row() -> Value {
    let mut trades = mixed_recent_trades();
    let list = trades["result"]["list"]
        .as_array_mut()
        .expect("recent-trade list");
    let mut bad = list[0].clone();
    bad["execId"] = json!("bad-trade");
    bad["price"] = json!("not_a_price");
    list.insert(2, bad);
    trades
}

fn recent_trades_with_wrong_symbol() -> Value {
    let mut trades = mixed_recent_trades();
    let list = trades["result"]["list"].as_array_mut().unwrap();
    let mut wrong = list[0].clone();
    wrong["execId"] = json!("foreign-trade");
    wrong["symbol"] = json!("ETHUSDT");
    list.insert(0, wrong);
    trades
}

fn invalid_market_request() -> Value {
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
#[case::domain(
    recent_trades_with_unparsed_row(),
    "failed to parse Bybit recent trade 'bad-trade'",
    "Failed to parse trade.price='not_a_price'",
    true
)]
#[case::wire(
    recent_trades_with_missing_price(),
    "failed to parse Bybit recent trades",
    "missing field `price`",
    true
)]
#[case::symbol(
    recent_trades_with_wrong_symbol(),
    "failed to parse Bybit recent trade 'foreign-trade'",
    "symbol 'ETHUSDT' does not match requested 'BTCUSDT'",
    true
)]
#[case::category(
    {
        let mut payload = load_test_data("http_get_trades_recent.json");
        payload["result"]["category"] = json!("spot");
        payload
    },
    "failed to request Bybit trades",
    "category 'spot' does not match requested 'linear'",
    false
)]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_trade_parse_failure_retains_valid_rows(
    #[case] payload: Value,
    #[case] context: &str,
    #[case] detail: &str,
    #[case] expect_partial: bool,
) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.trade_response.lock().await = Some((StatusCode::OK, payload));
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");

    let request = RequestTrades::new(
        instrument_id,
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
    let failure = recv_first_request_failed(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    let reason = failure.reason;
    assert!(reason.contains(context), "{reason}");
    assert!(reason.contains(detail), "{reason}");
    assert_eq!(failure.response.is_some(), expect_partial);
    assert!(rx.try_recv().is_err());

    if let Some(response) = failure.response {
        let DataResponse::Trades(response) = response else {
            panic!("expected partial trades response");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.client_id, *BYBIT_CLIENT_ID);
        assert_eq!(response.instrument_ids, [instrument_id]);
        assert_recent_trades(&response.data, instrument_id);
    }
}

fn submit_market_requests(client: &BybitDataClient) -> [(UUID4, anyhow::Result<()>); 7] {
    let [
        instruments,
        instrument,
        snapshot,
        trades,
        bars,
        funding,
        reference,
    ] = std::array::from_fn(|_| UUID4::new());
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
    let option_id = InstrumentId::from("BTC-28MAR25-90000-C-OPTION.BYBIT");
    let series_id = OptionSeriesId::new_derived(
        *BYBIT_VENUE,
        Ustr::from("BTC"),
        Ustr::from("USDC"),
        UnixNanos::from(1_743_120_000_000_000_000),
    );
    let client_id = Some(*BYBIT_CLIENT_ID);
    let now = UnixNanos::default();

    [
        (
            instruments,
            client.request_instruments(RequestInstruments::new(
                None,
                None,
                client_id,
                Some(*BYBIT_VENUE),
                instruments,
                now,
                None,
            )),
        ),
        (
            instrument,
            client.request_instrument(RequestInstrument::new(
                instrument_id,
                None,
                None,
                client_id,
                instrument,
                now,
                None,
            )),
        ),
        (
            snapshot,
            client.request_book_snapshot(RequestBookSnapshot::new(
                instrument_id,
                None,
                client_id,
                snapshot,
                now,
                None,
            )),
        ),
        (
            trades,
            client.request_trades(RequestTrades::new(
                instrument_id,
                None,
                None,
                None,
                client_id,
                trades,
                now,
                None,
            )),
        ),
        (
            bars,
            client.request_bars(RequestBars::new(
                bar_type, None, None, None, client_id, bars, now, None,
            )),
        ),
        (
            funding,
            client.request_funding_rates(RequestFundingRates::new(
                instrument_id,
                None,
                None,
                None,
                client_id,
                funding,
                now,
                None,
            )),
        ),
        (
            reference,
            client.request_option_chain_reference_price(RequestOptionChainReferencePrice::new(
                series_id, option_id, client_id, reference, now, None,
            )),
        ),
    ]
}

const MARKET_REQUEST_PATHS: [&str; 7] = [
    "/v5/market/funding/history",
    "/v5/market/instruments-info",
    "/v5/market/instruments-info",
    "/v5/market/kline",
    "/v5/market/orderbook",
    "/v5/market/recent-trade",
    "/v5/market/tickers",
];

async fn assert_failed_market_requests(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    mut pending: HashSet<UUID4>,
    cause: &str,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while !pending.is_empty() {
            let event = receiver.recv().await.unwrap();

            let DataEvent::RequestFailed(failure) = event else {
                panic!("expected request failure, was {event:?}");
            };

            assert!(pending.remove(&failure.request_id), "{failure:?}");
            assert!(failure.reason.contains(cause), "{failure:?}");
            assert!(failure.response.is_none(), "{failure:?}");
        }
    })
    .await
    .expect("pending market requests must complete");
}

#[rstest]
#[tokio::test]
async fn test_data_client_refuses_every_request_after_admission_closes() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let (arrivals, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (_, release) = tokio::sync::watch::channel(true);
    *state.market_gate.lock().await = Some(MarketGate {
        arrivals,
        release,
        query: None,
    });

    client.stop().unwrap();
    let results = submit_market_requests(&client);
    client.disconnect().await.unwrap();

    for (_, result) in results {
        assert_eq!(
            result.unwrap_err().to_string(),
            "task group admission is closed"
        );
    }

    assert_eq!(
        requests.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert_eq!(
        rx.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
}

#[derive(Clone, Copy)]
enum RequestShutdown {
    Stop,
    Reset,
    Disconnect,
    Drop,
}

#[rstest]
#[case::stop(RequestShutdown::Stop)]
#[case::reset(RequestShutdown::Reset)]
#[case::disconnect(RequestShutdown::Disconnect)]
#[case::drop(RequestShutdown::Drop)]
#[tokio::test]
async fn test_data_client_completes_every_request_during_shutdown(
    #[case] shutdown: RequestShutdown,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let (arrivals, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (release_tx, release) = tokio::sync::watch::channel(false);
    *state.market_gate.lock().await = Some(MarketGate {
        arrivals,
        release,
        query: None,
    });

    let pending = submit_market_requests(&client)
        .into_iter()
        .map(|(id, result)| {
            result.unwrap();
            id
        })
        .collect();

    let mut paths = tokio::time::timeout(Duration::from_secs(5), async {
        let mut paths = Vec::new();
        for _ in MARKET_REQUEST_PATHS {
            paths.push(requests.recv().await.unwrap().path().to_string());
        }

        paths
    })
    .await
    .expect("every accepted request must reach the mock before shutdown");

    paths.sort();
    assert_eq!(paths, MARKET_REQUEST_PATHS);

    let mut client = Some(client);
    match shutdown {
        RequestShutdown::Stop => client.as_mut().unwrap().stop().unwrap(),
        RequestShutdown::Reset => client.as_mut().unwrap().reset().unwrap(),
        RequestShutdown::Disconnect => client.as_mut().unwrap().disconnect().await.unwrap(),
        RequestShutdown::Drop => drop(client.take()),
    }

    assert_failed_market_requests(&mut rx, pending, "cancelled").await;

    release_tx.send(true).unwrap();

    if let Some(mut client) = client {
        client.disconnect().await.unwrap();
    }

    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[tokio::test]
async fn test_data_client_completes_every_provider_rejection() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    {
        let mut responses = state.market_responses.lock().await;
        for path in MARKET_REQUEST_PATHS {
            responses
                .entry(path)
                .or_default()
                .push_back(invalid_market_request());
        }
    }

    let pending = submit_market_requests(&client)
        .into_iter()
        .map(|(id, result)| {
            result.unwrap();
            id
        })
        .collect();

    assert_failed_market_requests(&mut rx, pending, "10001").await;
    client.disconnect().await.unwrap();

    assert!(
        state
            .market_responses
            .lock()
            .await
            .values()
            .all(VecDeque::is_empty)
    );
    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[tokio::test]
async fn test_data_client_returns_confirmed_empty_market_data() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    {
        let mut responses = state.market_responses.lock().await;

        for (path, fixture) in [
            (
                "/v5/market/instruments-info",
                "http_get_instruments_linear.json",
            ),
            ("/v5/market/kline", "http_get_klines_linear.json"),
            ("/v5/market/recent-trade", "http_get_trades_recent.json"),
            (
                "/v5/market/funding/history",
                "http_get_funding_history.json",
            ),
        ] {
            let mut response = load_test_data(fixture);
            response["result"]["list"] = json!([]);
            let queue = responses.entry(path).or_default();
            if path == "/v5/market/instruments-info" {
                queue.push_back(response.clone());
            }

            queue.push_back(response);
        }

        let mut reference = option_ticker_response(0, "0");
        reference["result"]["list"] = json!([]);
        responses
            .entry("/v5/market/tickers")
            .or_default()
            .push_back(reference);
        let mut book = load_test_data("http_get_orderbook.json");
        book["result"]["a"] = json!([]);
        book["result"]["b"] = json!([]);
        responses
            .entry("/v5/market/orderbook")
            .or_default()
            .push_back(book);
    }

    let [
        instruments,
        instrument,
        book,
        trades,
        bars,
        funding,
        reference,
    ] = submit_market_requests(&client).map(|(id, result)| {
        result.unwrap();
        id
    });

    let mut pending = HashSet::from([
        instruments,
        instrument,
        book,
        trades,
        bars,
        funding,
        reference,
    ]);

    tokio::time::timeout(Duration::from_secs(5), async {
        while !pending.is_empty() {
            let id = match rx.recv().await.unwrap() {
                DataEvent::Response(DataResponse::Instruments(response)) => {
                    assert_eq!(response.correlation_id, instruments);
                    assert!(response.data.is_empty());
                    response.correlation_id
                }
                DataEvent::Response(DataResponse::Book(response)) => {
                    assert_eq!(response.correlation_id, book);
                    assert_eq!(response.data.bids(None).count(), 0);
                    assert_eq!(response.data.asks(None).count(), 0);
                    response.correlation_id
                }
                DataEvent::Response(DataResponse::Trades(response)) => {
                    assert_eq!(response.correlation_id, trades);
                    assert!(response.data.is_empty());
                    response.correlation_id
                }
                DataEvent::Response(DataResponse::Bars(response)) => {
                    assert_eq!(response.correlation_id, bars);
                    assert!(response.data.is_empty());
                    response.correlation_id
                }
                DataEvent::Response(DataResponse::FundingRates(response)) => {
                    assert_eq!(response.correlation_id, funding);
                    assert!(response.data.is_empty());
                    response.correlation_id
                }
                DataEvent::Response(DataResponse::OptionChainReferencePrice(response)) => {
                    assert_eq!(response.correlation_id, reference);
                    assert_eq!(response.price, None);
                    response.correlation_id
                }
                DataEvent::RequestFailed(failure) => {
                    assert_eq!(failure.request_id, instrument);
                    assert_eq!(
                        failure.reason,
                        "Bybit instrument not found: BTCUSDT-LINEAR.BYBIT"
                    );
                    assert!(failure.response.is_none());
                    failure.request_id
                }
                event => panic!("unexpected request event: {event:?}"),
            };

            assert!(pending.remove(&id), "duplicate request outcome {id}");
        }
    })
    .await
    .expect("all request outcomes must arrive");

    client.disconnect().await.unwrap();
    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[case::venue(StatusCode::OK, invalid_market_request(), "10001")]
#[case::redirect(StatusCode::FOUND, json!({}), "302")]
#[tokio::test(flavor = "multi_thread")]
async fn test_data_client_trade_http_error_completes_once(
    #[case] status: StatusCode,
    #[case] payload: Value,
    #[case] cause: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    *state.trade_response.lock().await = Some((status, payload));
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

    let request_id = request.request_id;
    client.request_trades(request).unwrap();
    let failure = recv_first_request_failed(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    assert!(failure.reason.contains(cause), "{}", failure.reason);
    assert!(failure.response.is_none());
    assert!(rx.try_recv().is_err());
}

#[rstest]
#[tokio::test(flavor = "multi_thread")]
async fn test_ranged_trade_request_echoes_bounds_without_ignoring_ranged_endpoint() {
    let (addr, state) = start_test_server().await.unwrap();
    *state.trade_response.lock().await = Some((StatusCode::OK, mixed_recent_trades()));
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
    assert_recent_trades(&event.data, InstrumentId::from("BTCUSDT-LINEAR.BYBIT"));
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
#[case::active(false)]
#[case::rejected_after_stop(true)]
#[tokio::test]
async fn test_data_client_resubscribes_after_stop(#[case] rejected_after_stop: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let instrument = "BTCUSDT-LINEAR.BYBIT";
    let instrument_id = InstrumentId::from(instrument);
    let client_id = Some(*BYBIT_CLIENT_ID);
    let ts_init = UnixNanos::default();
    let data_type = liquidation_data_type(Some(instrument), None);

    let book = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        client_id,
        None,
        UUID4::new(),
        ts_init,
        NonZeroUsize::new(50),
        false,
        None,
        None,
    );

    let mark = SubscribeMarkPrices::new(
        instrument_id,
        client_id,
        None,
        UUID4::new(),
        ts_init,
        None,
        None,
    );

    let liquidations = subscribe_custom_data(data_type.clone());

    let subscribe = |client: &mut BybitDataClient| {
        client.subscribe_book_deltas(book.clone()).unwrap();
        client.subscribe(liquidations.clone()).unwrap();
        client.subscribe_mark_prices(mark.clone())
    };

    let topics = [
        "allLiquidation.BTCUSDT",
        "orderbook.50.BTCUSDT",
        "tickers.BTCUSDT",
    ];

    let expected = topics.map(|topic| (topic.to_string(), true));

    client.connect().await.unwrap();

    let fresh_socket = if rejected_after_stop {
        2
    } else {
        subscribe(&mut client).unwrap();
        wait_until_async(
            || async {
                let mut observed = state.subscription_events.lock().await.clone();
                observed.sort();
                observed == expected
            },
            Duration::from_secs(5),
        )
        .await;

        let initial_mark = next_mark_price(&mut rx).await;
        state
            .socket_drops
            .lock()
            .await
            .remove(&1)
            .unwrap()
            .send(())
            .unwrap();
        wait_for_socket_registrations(&state, &[2]).await;
        let replayed_mark = next_mark_price(&mut rx).await;
        assert_eq!(replayed_mark.instrument_id, initial_mark.instrument_id);
        assert_eq!(replayed_mark.value, initial_mark.value);
        assert_eq!(replayed_mark.ts_event, initial_mark.ts_event);
        3
    };

    client.stop().unwrap();
    assert!(client.is_disconnected());

    if rejected_after_stop {
        assert_eq!(
            subscribe(&mut client).unwrap_err().to_string(),
            "Bybit data command task admission is closed"
        );
    }

    wait_for_socket_registrations(&state, &[]).await;
    state.subscriptions.lock().await.clear();
    state.subscription_events.lock().await.clear();

    client.connect().await.unwrap();
    wait_for_socket_registrations(&state, &[fresh_socket]).await;

    while rx.try_recv().is_ok() {}
    assert!(state.subscription_events.lock().await.is_empty());
    client.subscribe_book_deltas(book.clone()).unwrap();
    client.subscribe_book_deltas(book).unwrap();
    let snapshot = next_book_deltas(&mut rx).await;

    client.subscribe_mark_prices(mark.clone()).unwrap();
    client.subscribe_mark_prices(mark).unwrap();

    let mark_update = next_mark_price(&mut rx).await;

    client.subscribe(liquidations.clone()).unwrap();
    client.subscribe(liquidations).unwrap();
    let custom = recv_custom_data(&mut rx, 2).await;

    let mut observed = state.subscription_events.lock().await.clone();
    observed.sort();
    assert_eq!(observed, expected);
    assert_eq!(snapshot.instrument_id, instrument_id);
    assert_eq!(snapshot.sequence, 987_654_321);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(mark_update.instrument_id, instrument_id);
    assert_eq!(mark_update.value, Price::from("17217.3"));
    assert_eq!(
        mark_update.ts_event,
        UnixNanos::new(1_673_272_861_686_000_000)
    );
    assert_eq!(custom[0].data_type, data_type);
    assert_eq!(as_liquidation(&custom[0]).instrument_id, instrument_id);
    assert_eq!(as_liquidation(&custom[0]).position_side, PositionSide::Long);
    assert_eq!(custom[1].data_type, data_type);
    assert_eq!(as_liquidation(&custom[1]).instrument_id, instrument_id);
    assert_eq!(
        as_liquidation(&custom[1]).position_side,
        PositionSide::Short
    );

    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            client_id,
            None,
            UUID4::new(),
            ts_init,
            None,
            None,
        ))
        .unwrap();
    client
        .unsubscribe_mark_prices(&UnsubscribeMarkPrices::new(
            instrument_id,
            client_id,
            None,
            UUID4::new(),
            ts_init,
            None,
            None,
        ))
        .unwrap();
    client
        .unsubscribe(&unsubscribe_custom_data(data_type))
        .unwrap();
    wait_for_server_topics(&state, &[]).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_option_ticker_ownership_after_stop() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.product_types = vec![BybitProductType::Option];
    config.base_url_ws_public = Some(format!("ws://{addr}/v5/public/option"));
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    let instrument_id = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");
    let client_id = Some(*BYBIT_CLIENT_ID);
    let ts_init = UnixNanos::default();

    let quotes = SubscribeQuotes::new(
        instrument_id,
        client_id,
        None,
        UUID4::new(),
        ts_init,
        None,
        None,
    );

    let greeks = SubscribeOptionGreeks::new(
        instrument_id,
        client_id,
        None,
        UUID4::new(),
        ts_init,
        None,
        None,
    );

    let topic = "tickers.ETH-26JUN26-16000-P";
    let mut ticker = load_test_data("ws_ticker_option.json");
    ticker["topic"] = topic.into();
    ticker["data"]["symbol"] = "ETH-26JUN26-16000-P".into();
    ticker["data"]["askSize"] = "7".into();

    client.connect().await.unwrap();
    client.subscribe_quotes(quotes.clone()).unwrap();
    client.subscribe_option_greeks(greeks.clone()).unwrap();
    wait_for_server_topics(&state, &[topic]).await;
    assert_eq!(
        *state.subscription_events.lock().await,
        [(topic.to_string(), true)]
    );

    client.stop().unwrap();
    wait_for_socket_registrations(&state, &[]).await;
    state.subscriptions.lock().await.clear();
    state.subscription_events.lock().await.clear();

    client.connect().await.unwrap();
    wait_for_socket_registrations(&state, &[2]).await;
    assert!(state.subscription_events.lock().await.is_empty());
    client.subscribe_quotes(quotes).unwrap();
    wait_for_server_topics(&state, &[topic]).await;
    state.stream_updates.lock().await.push(ticker.clone());

    let quote = next_quote(&mut rx, UnixNanos::new(1_672_917_511_074_000_000)).await;

    // Stale Greeks for the first frame would arrive before the second quote
    ticker["ts"] = 1_672_917_511_075_u64.into();
    ticker["data"]["askPrice"] = "11".into();
    state.stream_updates.lock().await.push(ticker.clone());

    let DataEvent::Data(Data::Quote(next)) =
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("Expected another quote before any Greeks demand");
    };

    assert_eq!(next.instrument_id, instrument_id);
    assert_eq!(next.ask_price, Price::from("11.0"));
    assert_eq!(next.ts_event, UnixNanos::new(1_672_917_511_075_000_000));

    client.subscribe_option_greeks(greeks).unwrap();
    ticker["ts"] = 1_672_917_511_076_u64.into();
    state.stream_updates.lock().await.push(ticker.clone());

    let greeks_ts = UnixNanos::new(1_672_917_511_076_000_000);

    let first_greeks = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Data(Data::OptionGreeks(greeks)) = rx.recv().await.unwrap()
                && greeks.ts_event == greeks_ts
            {
                return greeks;
            }
        }
    })
    .await
    .expect("Expected option Greeks from the frame sent after registration");

    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.ask_price, Price::from("10.0"));
    assert_eq!(quote.ask_size, Quantity::from("7"));
    assert_eq!(first_greeks.instrument_id, instrument_id);
    assert!((first_greeks.mark_iv.unwrap() - 0.4896).abs() < f64::EPSILON);
    assert_eq!(
        *state.subscription_events.lock().await,
        [(topic.to_string(), true)]
    );

    client
        .unsubscribe_quotes(&UnsubscribeQuotes::new(
            instrument_id,
            client_id,
            None,
            UUID4::new(),
            ts_init,
            None,
            None,
        ))
        .unwrap();
    ticker["ts"] = 1_672_917_511_077_u64.into();
    ticker["data"]["askPrice"] = "12".into();
    state.stream_updates.lock().await.push(ticker);

    let DataEvent::Data(Data::OptionGreeks(remaining_greeks)) =
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
            .unwrap()
    else {
        panic!("Releasing quotes must leave the shared ticker with only Greeks demand");
    };

    assert_eq!(remaining_greeks.instrument_id, instrument_id);
    assert_eq!(
        remaining_greeks.ts_event,
        UnixNanos::new(1_672_917_511_077_000_000)
    );
    assert_eq!(*state.subscriptions.lock().await, [topic]);

    client
        .unsubscribe_option_greeks(&UnsubscribeOptionGreeks::new(
            instrument_id,
            client_id,
            None,
            UUID4::new(),
            ts_init,
            None,
            None,
        ))
        .unwrap();
    wait_for_server_topics(&state, &[]).await;
    client.disconnect().await.unwrap();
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

#[derive(Clone, Copy)]
enum MarketSessionEnd {
    Stop,
    Disconnect,
    Reset,
}

async fn restart_market_session(
    client: &mut BybitDataClient,
    state: &TestServerState,
    end: MarketSessionEnd,
) {
    match end {
        MarketSessionEnd::Stop => client.stop().unwrap(),
        MarketSessionEnd::Disconnect => client.disconnect().await.unwrap(),
        MarketSessionEnd::Reset => client.reset().unwrap(),
    }

    assert!(!client.is_connected());
    wait_for_socket_registrations(state, &[]).await;
    state.subscriptions.lock().await.clear();
    state.subscription_events.lock().await.clear();

    client.start().unwrap();
    client.connect().await.unwrap();
    wait_for_socket_registrations(state, &[2]).await;
    assert!(state.subscription_events.lock().await.is_empty());
}

async fn reconnect_market_session(
    registry: &SocketReconnectRegistry,
    state: &TestServerState,
    endpoint: &str,
    socket_id: usize,
) {
    state.upgrade_gate.send_replace(false);
    let handle = registry
        .handle(*BYBIT_CLIENT_ID, Ustr::from(endpoint))
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    state.subscriptions.lock().await.clear();
    state.subscription_events.lock().await.clear();
    state.upgrade_gate.send_replace(true);
    wait_for_socket_registrations(state, &[socket_id]).await;
}

async fn assert_market_subscription(state: &TestServerState, topic: &str) {
    wait_for_server_topics(state, &[topic]).await;
    assert_eq!(
        *state.subscription_events.lock().await,
        [(topic.to_string(), true)]
    );
}

async fn next_market_event(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> Data {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Data(data @ (Data::Trade(_) | Data::Bar(_))) =
                rx.recv().await.unwrap()
            {
                return data;
            }
        }
    })
    .await
    .expect("timeout waiting for trade or bar")
}

fn mixed_option_trade_frame(topic: &str) -> Value {
    let base = load_test_data("ws_public_trade.json");
    let mut first_row = base["data"][0].clone();
    first_row["s"] = json!("ETH-26JUN26-16000-P");
    first_row["p"] = json!("12.4");
    first_row["v"] = json!("2");
    first_row["i"] = json!("first-contract");
    let mut second_row = first_row.clone();
    second_row["s"] = json!("ETH-26JUN26-16500-P");
    second_row["p"] = json!("15.1");
    second_row["v"] = json!("3");
    second_row["S"] = json!("Sell");
    second_row["i"] = json!("second-contract");
    second_row["T"] = json!(1_709_891_679_001_u64);
    let mut mixed = base;
    mixed["topic"] = json!(topic);
    mixed["data"] = json!([first_row, second_row]);
    mixed
}

#[rstest]
#[case::stop(MarketSessionEnd::Stop)]
#[case::disconnect(MarketSessionEnd::Disconnect)]
#[case::reset(MarketSessionEnd::Reset)]
#[tokio::test]
async fn test_option_trade_replacement_after_fresh_session(#[case] end: MarketSessionEnd) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    state.new_option_listed.store(true, Ordering::Relaxed);
    let mut config = create_test_config(addr);
    config.product_types = vec![BybitProductType::Option];
    config.base_url_ws_public = Some(format!("ws://{addr}/v5/public/option"));
    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| BybitDataClient::new(*BYBIT_CLIENT_ID, config))
        .unwrap();
    let first = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");
    let second = InstrumentId::from("ETH-26JUN26-16500-P-OPTION.BYBIT");
    let topic = "publicTrade.ETH";

    let subscribe = |instrument_id| {
        SubscribeTrades::new(
            instrument_id,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )
    };

    let mixed = mixed_option_trade_frame(topic);
    state
        .subscription_frames
        .lock()
        .await
        .insert(topic, vec![mixed]);

    client.start().unwrap();
    client.connect().await.unwrap();
    client.subscribe_trades(subscribe(first)).unwrap();

    let Data::Trade(tick) = next_market_event(&mut rx).await else {
        panic!("expected trade for the first contract");
    };

    assert_eq!(
        tick,
        TradeTick::new(
            first,
            Price::from("12.4"),
            Quantity::from("2"),
            AggressorSide::Buy,
            TradeId::from("first-contract"),
            UnixNanos::new(1_709_891_679_000_000_000),
            tick.ts_init,
        )
    );
    assert_market_subscription(&state, topic).await;

    restart_market_session(&mut client, &state, end).await;
    client.subscribe_trades(subscribe(second)).unwrap();

    for (reconnect, trade_id, timestamp) in [
        (false, "second-contract", 1_709_891_679_001_u64),
        (true, "replayed-contract", 1_709_891_679_002),
    ] {
        if reconnect {
            {
                let mut frames = state.subscription_frames.lock().await;
                let row = &mut frames.get_mut(topic).unwrap()[0]["data"][1];
                row["i"] = json!(trade_id);
                row["T"] = json!(timestamp);
            }

            reconnect_market_session(&registry, &state, "bybit-option-data-streams", 3).await;
        }

        let Data::Trade(tick) = next_market_event(&mut rx).await else {
            panic!("expected trade for the second contract");
        };

        assert_eq!(
            tick,
            TradeTick::new(
                second,
                Price::from("15.1"),
                Quantity::from("3"),
                AggressorSide::Sell,
                TradeId::from(trade_id),
                UnixNanos::new(timestamp * 1_000_000),
                tick.ts_init,
            )
        );
        assert_market_subscription(&state, topic).await;
    }

    client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_option_trade_release_filters_mixed_contracts_on_replay() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    state.new_option_listed.store(true, Ordering::Relaxed);
    let mut config = create_test_config(addr);
    config.product_types = vec![BybitProductType::Option];
    config.base_url_ws_public = Some(format!("ws://{addr}/v5/public/option"));
    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| BybitDataClient::new(*BYBIT_CLIENT_ID, config))
        .unwrap();
    let first = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");
    let second = InstrumentId::from("ETH-26JUN26-16500-P-OPTION.BYBIT");
    let topic = "publicTrade.ETH";

    let subscribe = SubscribeTrades::new(
        [first, second],
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let release = UnsubscribeTrades::new(
        first,
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    client.start().unwrap();
    client.connect().await.unwrap();
    client.subscribe_trades(subscribe).unwrap();
    assert_market_subscription(&state, topic).await;

    let mixed = mixed_option_trade_frame(topic);
    state.stream_updates.lock().await.push(mixed.clone());

    for (id, price, qty, side, trade_id, timestamp) in [
        (
            first,
            "12.4",
            "2",
            AggressorSide::Buy,
            "first-contract",
            1_709_891_679_000,
        ),
        (
            second,
            "15.1",
            "3",
            AggressorSide::Sell,
            "second-contract",
            1_709_891_679_001,
        ),
    ] {
        let Data::Trade(tick) = next_market_event(&mut rx).await else {
            panic!("Expected a mixed frame trade for {id}");
        };

        assert_eq!(
            tick,
            TradeTick::new(
                id,
                Price::from(price),
                Quantity::from(qty),
                side,
                TradeId::from(trade_id),
                UnixNanos::new(timestamp * 1_000_000),
                tick.ts_init,
            ),
        );
    }

    client.unsubscribe_trades(&release).unwrap();
    let mut replay = mixed;
    replay["data"][1]["i"] = json!("replayed-contract");
    replay["data"][1]["T"] = json!(1_709_891_679_002_u64);
    state
        .subscription_frames
        .lock()
        .await
        .insert(topic, vec![replay]);
    reconnect_market_session(&registry, &state, "bybit-option-data-streams", 2).await;

    let Data::Trade(tick) = next_market_event(&mut rx).await else {
        panic!("Expected a replayed trade for the surviving contract");
    };

    assert_eq!(
        tick,
        TradeTick::new(
            second,
            Price::from("15.1"),
            Quantity::from("3"),
            AggressorSide::Sell,
            TradeId::from("replayed-contract"),
            UnixNanos::new(1_709_891_679_002_000_000),
            tick.ts_init,
        ),
    );
    assert_market_subscription(&state, topic).await;

    client
        .unsubscribe_trades(&release.with_instrument_ids(second))
        .unwrap();
    wait_for_server_topics(&state, &[]).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::stop(MarketSessionEnd::Stop)]
#[case::disconnect(MarketSessionEnd::Disconnect)]
#[case::reset(MarketSessionEnd::Reset)]
#[tokio::test]
async fn test_kline_replacement_after_fresh_session(#[case] end: MarketSessionEnd) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)))
        .unwrap();
    let first = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
    let second = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");

    let subscribe = |bar_type| {
        SubscribeBars::new(
            bar_type,
            Some(*BYBIT_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )
    };

    let first_topic = "kline.5.BTCUSDT";
    let second_topic = "kline.1.BTCUSDT";
    let mut old_interval = load_test_data("ws_kline.json");
    old_interval["data"][0]["confirm"] = json!(true);
    let mut open = old_interval.clone();
    open["topic"] = json!(second_topic);
    open["data"][0]["interval"] = json!("1");
    open["data"][0]["end"] = json!(1_672_324_859_999_u64);
    open["data"][0]["timestamp"] = json!(1_672_324_858_999_u64);
    open["ts"] = json!(1_672_324_858_999_u64);
    open["data"][0]["confirm"] = json!(false);
    let mut confirmed = open.clone();
    confirmed["data"][0]["close"] = json!("16672.5");
    confirmed["data"][0]["confirm"] = json!(true);
    *state.subscription_frames.lock().await = HashMap::from([
        (first_topic, vec![old_interval.clone()]),
        // A late closed bar for the retired topic must be filtered before the new interval emits
        (second_topic, vec![old_interval, open, confirmed]),
    ]);

    client.start().unwrap();
    client.connect().await.unwrap();
    client.subscribe_bars(subscribe(first)).unwrap();

    let Data::Bar(bar) = next_market_event(&mut rx).await else {
        panic!("expected a confirmed five-minute bar");
    };

    assert_eq!(
        bar,
        Bar::new(
            first,
            Price::from("16649.5"),
            Price::from("16677.0"),
            Price::from("16608.0"),
            Price::from("16677.0"),
            Quantity::from("2.081"),
            UnixNanos::new(1_672_325_100_000_000_000),
            bar.ts_init,
        )
    );
    assert_market_subscription(&state, first_topic).await;

    restart_market_session(&mut client, &state, end).await;
    client.subscribe_bars(subscribe(second)).unwrap();

    for (reconnect, start) in [(false, 1_672_324_800_000_u64), (true, 1_672_324_860_000)] {
        if reconnect {
            {
                let mut frames = state.subscription_frames.lock().await;
                let frame = frames.get_mut(second_topic).unwrap().last_mut().unwrap();
                frame["ts"] = json!(start + 59_999);
                frame["data"][0]["start"] = json!(start);
                frame["data"][0]["end"] = json!(start + 59_999);
                frame["data"][0]["timestamp"] = json!(start + 58_999);
            }

            reconnect_market_session(&registry, &state, "bybit-linear-data-streams", 3).await;
        }

        let Data::Bar(bar) = next_market_event(&mut rx).await else {
            panic!("expected a confirmed one-minute bar");
        };

        assert_eq!(
            bar,
            Bar::new(
                second,
                Price::from("16649.5"),
                Price::from("16677.0"),
                Price::from("16608.0"),
                Price::from("16672.5"),
                Quantity::from("2.081"),
                UnixNanos::new((start + 60_000) * 1_000_000),
                bar.ts_init,
            )
        );
        assert_market_subscription(&state, second_topic).await;
    }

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
#[case::default_25(None, "orderbook.25.ETH-26JUN26-16000-P")]
#[case::explicit_100(Some(100), "orderbook.100.ETH-26JUN26-16000-P")]
#[tokio::test]
async fn test_data_client_subscribe_option_book_deltas(
    #[case] depth: Option<usize>,
    #[case] expected_topic: &'static str,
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

    let symbol = "ETH-26JUN26-16000-P";
    let instrument_id = InstrumentId::from("ETH-26JUN26-16000-P-OPTION.BYBIT");
    let mut frame = load_test_data("ws_orderbook_snapshot.json");
    frame["topic"] = expected_topic.into();
    frame["data"]["s"] = symbol.into();
    frame["data"]["b"] = json!([["410.2", "1"], ["410.1", "2"]]);
    frame["data"]["a"] = json!([["410.3", "3"], ["410.4", "4"]]);
    state
        .subscription_frames
        .lock()
        .await
        .insert(expected_topic, vec![frame]);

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

    wait_until_async(
        || async {
            state
                .subscription_events
                .lock()
                .await
                .iter()
                .any(|(topic, subscribed)| topic == expected_topic && *subscribed)
        },
        Duration::from_secs(5),
    )
    .await;

    let snapshot = next_book_deltas(&mut rx).await;

    let mut delta = load_test_data("ws_orderbook_delta.json");
    delta["topic"] = expected_topic.into();
    delta["data"]["s"] = symbol.into();
    delta["data"]["b"][0] = json!(["410.2", "5"]);
    delta["data"]["a"][0] = json!(["410.3", "0"]);
    state.stream_updates.lock().await.push(delta);
    let update = next_book_deltas(&mut rx).await;
    let subscription_events = state.subscription_events.lock().await.clone();
    client.disconnect().await.unwrap();

    let book_events: Vec<_> = subscription_events
        .into_iter()
        .filter(|(topic, _)| topic.starts_with("orderbook."))
        .collect();
    assert_eq!(book_events, [(expected_topic.to_string(), true)]);
    assert_eq!(snapshot.instrument_id, instrument_id);
    assert_eq!(snapshot.deltas.len(), 5);
    assert_eq!(snapshot.deltas[0].action, BookAction::Clear);
    assert_eq!(snapshot.deltas[1].action, BookAction::Add);
    assert_eq!(snapshot.deltas[1].order.size, Quantity::from("1"));
    assert_eq!(snapshot.deltas[1].order.size.precision, 0);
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
    state.stream_updates.lock().await.push(gapped);
    let resynced = next_book_deltas(&mut rx).await;
    state.stream_updates.lock().await.push(linked);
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
        state.stream_updates.lock().await.push(gapped);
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
    state.stream_updates.lock().await.push(snapshot);
    let synced = next_book_deltas(&mut rx).await;
    state.stream_updates.lock().await.push(gapped);

    // The server answers only a subscribe with the fixture timestamp
    let resynced = next_book_deltas(&mut rx).await;
    client.unsubscribe_book_deltas(&unsubscribe_book).unwrap();
    state.stream_updates.lock().await.push(later);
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

async fn next_mark_price(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> MarkPriceUpdate {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Data(Data::MarkPrice(update)) = rx.recv().await.unwrap() {
                return update;
            }
        }
    })
    .await
    .expect("timeout waiting for mark price")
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
async fn test_data_client_request_book_snapshot_rejects_wrong_symbol() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let mut snapshot = load_test_data("http_get_orderbook.json");
    snapshot["result"]["s"] = json!("ETHUSDT");
    state
        .market_responses
        .lock()
        .await
        .insert("/v5/market/orderbook", VecDeque::from([snapshot]));

    let request_id = UUID4::new();
    client
        .request_book_snapshot(RequestBookSnapshot::new(
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
            None,
            Some(*BYBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();
    let failure = recv_first_request_failed(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    assert!(failure.response.is_none());
    assert!(
        failure
            .reason
            .contains("symbol 'ETHUSDT' does not match requested 'BTCUSDT'"),
        "{failure:?}"
    );
    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[tokio::test]
async fn test_request_funding_rates_rejects_wrong_category() {
    let (addr, state) = start_test_server().await.unwrap();
    let client =
        BybitHttpClient::new(Some(format!("http://{addr}")), 2, 0, 1, 1, 5_000, None).unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let instruments = client
        .request_instruments(BybitProductType::Linear, Some("BTCUSDT".to_string()), None)
        .await
        .unwrap();
    client.cache_instruments(&instruments);

    let mut payload = load_test_data("http_get_funding_history.json");
    payload["result"]["category"] = json!("inverse");
    state
        .market_responses
        .lock()
        .await
        .insert("/v5/market/funding/history", VecDeque::from([payload]));

    let error = client
        .request_funding_rates(BybitProductType::Linear, instrument_id, None, None, Some(1))
        .await
        .expect_err("standalone funding must reject the mismatched category");

    assert_eq!(
        error.to_string(),
        "Bybit market data response category 'inverse' does not match requested 'linear'"
    );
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
#[case::unbounded(false)]
#[case::bounded(true)]
#[tokio::test]
async fn test_instrument_request_publishes_only_unbounded_definitions(#[case] bounded: bool) {
    let (addr, _) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let request_id = UUID4::new();
    let start = bounded.then(|| Timestamp::from_millisecond(1_709_891_000_000).unwrap());
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            start,
            None,
            Some(*BYBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            None,
        ))
        .unwrap();

    let (published, event) = tokio::time::timeout(Duration::from_secs(5), async {
        let first = rx.recv().await.unwrap();
        if let DataEvent::Data(Data::Instrument(instrument)) = first {
            (Some(instrument), rx.recv().await.unwrap())
        } else {
            (None, first)
        }
    })
    .await
    .expect("instrument request must complete");

    client.disconnect().await.unwrap();

    let DataEvent::Response(DataResponse::Instrument(response)) = event else {
        panic!("expected instrument response, was {event:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.start, datetime_to_unix_nanos(start));
    assert_eq!(response.end, None);
    assert_eq!(response.data.id(), instrument_id);

    if bounded {
        assert!(published.is_none());
    } else {
        let published = published.unwrap();
        assert_eq!(published.id(), response.data.id());
        assert_eq!(published.ts_init(), response.data.ts_init());
        assert_eq!(published.price_increment(), response.data.price_increment());
        assert_eq!(published.size_increment(), response.data.size_increment());
    }

    assert_no_instrument_publication(&mut rx);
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
    state.stream_updates.lock().await.push(snapshot);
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
    state.stream_updates.lock().await.push(snapshot);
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
#[tokio::test]
async fn test_live_bar_batches_only_dispatch_accepted_members() {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    let first = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");
    let unsupported = BarType::from("BTCUSDT-LINEAR.BYBIT-2-MINUTE-LAST-EXTERNAL");
    let last = BarType::from("BTCUSDT-LINEAR.BYBIT-3-MINUTE-LAST-EXTERNAL");
    let retained = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
    let internal = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-INTERNAL");

    let command = SubscribeBars::new(
        [first, unsupported, retained, last],
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let unsubscribe = UnsubscribeBars::new(
        [first, internal, last],
        Some(*BYBIT_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let error = client
        .subscribe_bars(command)
        .unwrap_err()
        .downcast::<SubscriptionError>()
        .unwrap();
    assert_eq!(
        error.source.to_string(),
        "Bybit only supports minute intervals 1, 3, 5, 15, 30 (use HOUR for >= 60)"
    );
    assert_eq!(error.bar_types_accepted, [first, retained, last]);
    assert_eq!(error.instrument_ids_accepted, []);

    let retained_topic = "kline.5.BTCUSDT";
    let expected_topics = ["kline.1.BTCUSDT", "kline.3.BTCUSDT", retained_topic];
    wait_until_async(
        || async {
            let mut topics = state.subscriptions.lock().await.clone();
            topics.sort_unstable();
            topics == expected_topics
        },
        Duration::from_secs(5),
    )
    .await;

    let error = client
        .unsubscribe_bars(&unsubscribe)
        .unwrap_err()
        .downcast::<SubscriptionError>()
        .unwrap();
    assert_eq!(
        error.source.to_string(),
        "Invalid bar type: Bybit bars only support EXTERNAL aggregation source, received INTERNAL"
    );
    assert_eq!(error.bar_types_accepted, [first, last]);
    assert_eq!(error.instrument_ids_accepted, []);
    wait_for_server_topics(&state, &[retained_topic]).await;

    client
        .unsubscribe_bars(&unsubscribe.with_bar_types(retained))
        .unwrap();
    wait_for_server_topics(&state, &[]).await;
    client.disconnect().await.unwrap();
}

#[rstest]
#[case::page(None, None, "10001")]
#[case::row(Some(json!("bad-close")), None, "kline.close")]
#[case::undecodable_row(Some(json!(false)), None, "invalid type: boolean")]
#[case::wrong_symbol(None, Some(("symbol", "ETHUSDT")), "symbol 'ETHUSDT' does not match requested 'BTCUSDT'")]
#[case::wrong_category(None, Some(("category", "spot")), "category 'spot' does not match requested 'linear'")]
#[tokio::test]
async fn test_data_client_bar_failure_retains_closed_bars(
    #[case] malformed_close: Option<Value>,
    #[case] page_mismatch: Option<(&str, &str)>,
    #[case] cause: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let mut first = load_test_data("http_get_klines_linear.json");
    let responses = if let Some(close) = malformed_close {
        let rows = first["result"]["list"].as_array_mut().unwrap();
        let mut invalid = rows[0].clone();
        invalid[0] = json!("1709891379000");
        invalid[4] = close;
        rows.push(invalid);
        VecDeque::from([first])
    } else if let Some((field, value)) = page_mismatch {
        let mut wrong = first.clone();
        wrong["result"][field] = json!(value);
        wrong["result"]["list"][0][0] = json!("1709891379000");
        VecDeque::from([first, wrong, invalid_market_request()])
    } else {
        VecDeque::from([first, invalid_market_request()])
    };

    state
        .market_responses
        .lock()
        .await
        .insert("/v5/market/kline", responses);

    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
    let request_id = UUID4::new();
    let start = Timestamp::from_millisecond(1_709_891_000_000).unwrap();
    let end = Timestamp::from_millisecond(1_709_892_000_000).unwrap();
    let params = Params::new([("partial".to_string(), json!("bars"))].into());
    client
        .request_bars(RequestBars::new(
            bar_type,
            Some(start),
            Some(end),
            None,
            Some(*BYBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ))
        .unwrap();
    let failure = recv_first_request_failed(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    assert!(failure.reason.contains(cause), "{failure:?}");
    let remaining = state.market_responses.lock().await;
    assert_eq!(
        remaining["/v5/market/kline"].len(),
        usize::from(page_mismatch.is_some())
    );

    let Some(DataResponse::Bars(response)) = failure.response else {
        panic!("expected partial bars");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *BYBIT_CLIENT_ID);
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(response.start, datetime_to_unix_nanos(Some(start)));
    assert_eq!(response.end, datetime_to_unix_nanos(Some(end)));
    assert_eq!(response.params, Some(params));
    let close = UnixNanos::from(1_709_891_979_000_000_000);
    assert_eq!(
        response.data.as_ref(),
        &[Bar::new(
            bar_type,
            Price::from("27450"),
            Price::from("27460"),
            Price::from("27440"),
            Price::from("27455"),
            Quantity::from("123.45"),
            close,
            close,
        )],
    );
    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[case::page(&[], "10001", false, Some(480))]
#[case::rate_before_valid_duplicate(
    &[("fundingRate", json!("malformed"))],
    "funding.rate",
    false,
    Some(480)
)]
#[case::malformed_middle_rate(
    &[("fundingRate", json!("malformed"))],
    "funding.rate",
    true,
    Some(480)
)]
#[case::undecodable_middle_rate(
    &[("fundingRate", json!(false))],
    "invalid type: boolean",
    true,
    Some(480)
)]
#[case::undecodable_middle_settlement(
    &[("symbol", Value::Null)],
    "missing field `symbol`",
    true,
    None
)]
#[case::wrong_replacement_symbol(
    &[("symbol", json!("ETHUSDT"))],
    "symbol 'ETHUSDT' does not match requested 'BTCUSDT'",
    true,
    None
)]
#[case::wrong_symbol_malformed_timestamp(
    &[("symbol", json!("ETHUSDT")), ("fundingRateTimestamp", json!(false))],
    "symbol 'ETHUSDT' does not match requested 'BTCUSDT'",
    false,
    None
)]
#[case::wrong_later_category(
    &[("category", json!("inverse"))],
    "category 'inverse' does not match requested 'linear'",
    false,
    Some(480)
)]
#[case::timestamp(
    &[("fundingRateTimestamp", json!("malformed"))],
    "invalid funding rate timestamp",
    false,
    None
)]
#[case::timestamp_range(
    &[("fundingRateTimestamp", json!("-1"))],
    "invalid funding rate timestamp",
    false,
    None
)]
#[tokio::test]
async fn test_data_client_funding_failure_retains_valid_rates(
    #[case] edits: &[(&str, Value)],
    #[case] cause: &str,
    #[case] missing_settlement: bool,
    #[case] latest_interval: Option<u16>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let mut first = load_test_data("http_get_funding_history.json");
    let responses = match edits {
        [] => VecDeque::from([first, invalid_market_request()]),
        [("category", value)] => {
            let mut wrong = first.clone();
            wrong["result"]["category"] = value.clone();
            wrong["result"]["list"][0]["fundingRateTimestamp"] = json!("1709827200000");
            VecDeque::from([first, wrong, invalid_market_request()])
        }
        edits => {
            let rows = first["result"]["list"].as_array_mut().unwrap();
            let mut invalid = rows[0].clone();
            if missing_settlement {
                rows[0]["fundingRateTimestamp"] = json!("1709913600000");
            }

            for &(field, ref value) in edits {
                if value.is_null() {
                    invalid.as_object_mut().unwrap().remove(field);
                } else {
                    invalid[field] = value.clone();
                }
            }

            rows.insert(0, invalid);
            let mut empty = first.clone();
            empty["result"]["list"] = json!([]);
            VecDeque::from([first, empty])
        }
    };

    state
        .market_responses
        .lock()
        .await
        .insert("/v5/market/funding/history", responses);

    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let request_id = UUID4::new();
    let start = Timestamp::from_millisecond(1_709_800_000_000).unwrap();
    let end = Timestamp::from_millisecond(1_710_000_000_000).unwrap();
    let params = Params::new([("partial".to_string(), json!("funding"))].into());
    client
        .request_funding_rates(RequestFundingRates::new(
            instrument_id,
            Some(start),
            Some(end),
            None,
            Some(*BYBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ))
        .unwrap();
    let failure = recv_first_request_failed(&mut rx, request_id).await;
    client.disconnect().await.unwrap();

    assert!(failure.reason.contains(cause), "{failure:?}");
    let remaining = state.market_responses.lock().await;
    assert_eq!(
        remaining["/v5/market/funding/history"].len(),
        usize::from(!edits.is_empty())
    );

    let Some(DataResponse::FundingRates(response)) = failure.response else {
        panic!("expected partial funding rates");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *BYBIT_CLIENT_ID);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.start, datetime_to_unix_nanos(Some(start)));
    assert_eq!(response.end, datetime_to_unix_nanos(Some(end)));
    assert_eq!(response.params, Some(params));
    assert_eq!(response.data.len(), 2);

    let latest_ns = if missing_settlement {
        1_709_913_600_000_000_000
    } else {
        1_709_884_800_000_000_000
    };

    for (rate, (value, interval, ns)) in response.data.iter().zip([
        (dec!(0.00015), None, 1_709_856_000_000_000_000),
        (dec!(0.0001), latest_interval, latest_ns),
    ]) {
        assert_eq!(rate.instrument_id, instrument_id);
        assert_eq!(rate.rate, value);
        assert_eq!(rate.interval, interval);
        assert_eq!(rate.next_funding_ns, None);
        assert_eq!(rate.ts_event, UnixNanos::from(ns));
        assert_eq!(rate.ts_init, UnixNanos::from(ns));
    }

    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[case::bars("/v5/market/kline", "end=1709891678999", "http_get_klines_linear.json")]
#[case::funding(
    "/v5/market/funding/history",
    "endTime=1709855999999",
    "http_get_funding_history.json"
)]
#[tokio::test]
async fn test_client_drop_retains_completed_history_pages(
    #[case] path: &'static str,
    #[case] continuation: &'static str,
    #[case] fixture: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    state
        .market_responses
        .lock()
        .await
        .insert(path, VecDeque::from([load_test_data(fixture)]));
    let (arrivals, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (release_tx, release) = tokio::sync::watch::channel(false);
    *state.market_gate.lock().await = Some(MarketGate {
        arrivals,
        release,
        query: Some(continuation),
    });

    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
    let request_id = UUID4::new();
    let start = Some(Timestamp::from_millisecond(1_709_800_000_000).unwrap());
    let end = Some(Timestamp::from_millisecond(1_710_000_000_000).unwrap());
    let ts_init = UnixNanos::default();

    if path == "/v5/market/kline" {
        client
            .request_bars(RequestBars::new(
                bar_type,
                start,
                end,
                None,
                Some(*BYBIT_CLIENT_ID),
                request_id,
                ts_init,
                None,
            ))
            .unwrap();
    } else {
        client
            .request_funding_rates(RequestFundingRates::new(
                instrument_id,
                start,
                end,
                None,
                Some(*BYBIT_CLIENT_ID),
                request_id,
                ts_init,
                None,
            ))
            .unwrap();
    }

    let next_page = tokio::time::timeout(Duration::from_secs(5), requests.recv())
        .await
        .expect("expected the second history page before client drop")
        .unwrap();
    drop(client);
    let failure = recv_first_request_failed(&mut rx, request_id).await;
    release_tx.send(true).unwrap();

    assert_eq!(next_page.path(), path);
    assert!(failure.reason.contains("cancelled"), "{failure:?}");

    match failure.response {
        Some(DataResponse::Bars(response)) if path == "/v5/market/kline" => {
            let close = UnixNanos::from(1_709_891_979_000_000_000);
            assert_eq!(response.correlation_id, request_id);
            assert_eq!(
                response.data.as_ref(),
                &[Bar::new(
                    bar_type,
                    Price::from("27450"),
                    Price::from("27460"),
                    Price::from("27440"),
                    Price::from("27455"),
                    Quantity::from("123.45"),
                    close,
                    close,
                )],
            );
        }
        Some(DataResponse::FundingRates(response)) if path == "/v5/market/funding/history" => {
            assert_eq!(response.correlation_id, request_id);
            assert_eq!(response.data.len(), 2);

            for (rate, (value, interval, ns)) in response.data.iter().zip([
                (dec!(0.00015), None, 1_709_856_000_000_000_000),
                (dec!(0.0001), Some(480), 1_709_884_800_000_000_000),
            ]) {
                assert_eq!(rate.instrument_id, instrument_id);
                assert_eq!(rate.rate, value);
                assert_eq!(rate.interval, interval);
                assert_eq!(rate.next_funding_ns, None);
                assert_eq!(rate.ts_event, UnixNanos::from(ns));
                assert_eq!(rate.ts_init, UnixNanos::from(ns));
            }
        }
        response => panic!("expected retained rows for {path}, received {response:?}"),
    }

    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[case::bid("BID")]
#[case::ask("ASK")]
#[case::mid("MID")]
#[case::mark("MARK")]
#[case::index("INDEX")]
#[tokio::test]
async fn test_request_bars_rejects_unsupported_price_before_admission_and_http(
    #[case] price_type: &str,
) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, create_test_config(addr)).unwrap();
    client.connect().await.unwrap();
    let http =
        BybitHttpClient::new(Some(format!("http://{addr}")), 2, 0, 1, 1, 5_000, None).unwrap();
    let instruments = http
        .request_instruments(BybitProductType::Linear, Some("BTCUSDT".to_string()), None)
        .await
        .unwrap();
    http.cache_instruments(&instruments);

    while rx.try_recv().is_ok() {}

    let (arrivals, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (_release_tx, release) = tokio::sync::watch::channel(true);
    *state.market_gate.lock().await = Some(MarketGate {
        arrivals,
        release,
        query: None,
    });

    let bar_type =
        BarType::from(format!("BTCUSDT-LINEAR.BYBIT-5-MINUTE-{price_type}-EXTERNAL").as_str());
    let admission = client.request_bars(RequestBars::new(
        bar_type,
        None,
        None,
        NonZeroUsize::new(1),
        Some(*BYBIT_CLIENT_ID),
        UUID4::new(),
        UnixNanos::default(),
        None,
    ));
    let standalone = http
        .request_bars(
            BybitProductType::Linear,
            bar_type,
            None,
            None,
            Some(1),
            true,
        )
        .await;
    client.disconnect().await.unwrap();

    let error = format!("Bybit historical candles do not support {price_type} bars");
    assert_eq!(admission.unwrap_err().to_string(), error);
    assert_eq!(standalone.unwrap_err().to_string(), error);
    assert_eq!(
        requests.try_recv().unwrap_err(),
        tokio::sync::mpsc::error::TryRecvError::Empty
    );
    assert_no_instrument_publication(&mut rx);
}

#[rstest]
#[case::all(None, None, None, 0..4)]
#[case::limit(None, None, Some(2), 2..4)]
#[case::end(None, Some(0), None, 0..3)]
#[case::end_limit(None, Some(0), Some(1), 2..3)]
#[case::start(Some(0), None, None, 1..4)]
#[case::start_limit(Some(0), None, Some(2), 2..4)]
#[case::bounded(Some(0), Some(0), None, 1..3)]
#[case::bounded_limit(Some(0), Some(0), Some(1), 2..3)]
#[case::just_outside(Some(-1), Some(1), None, 1..3)]
#[case::just_inside(Some(1), Some(-1), None, 2..2)]
#[tokio::test]
async fn test_request_bars_inclusive_close_bounds(
    #[case] start_offset_ns: Option<i128>,
    #[case] end_offset_ns: Option<i128>,
    #[case] limit: Option<usize>,
    #[case] expected: std::ops::Range<usize>,
) {
    let opens = [
        1_798_517_880_000,
        1_798_517_940_000,
        1_798_518_000_000,
        1_798_518_060_000,
    ];

    let start = start_offset_ns
        .map(|delta| Timestamp::from_nanosecond(1_798_518_000_000_000_000 + delta).unwrap());
    let end = end_offset_ns
        .map(|delta| Timestamp::from_nanosecond(1_798_518_060_000_000_000 + delta).unwrap());
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");
    let (bars, queries) = request_bar_pages(bar_type, start, end, limit, false, &[&opens]).await;

    let query = &queries[0];
    assert_eq!(
        queries.len(),
        if start.is_none() && limit.is_none() {
            2
        } else {
            1
        }
    );
    assert_eq!(query.interval, BybitKlineInterval::Minute1);
    assert_eq!(
        query.start,
        start_offset_ns.map(|ns| 1_798_517_940_000 - i64::from(ns < 0))
    );
    assert_eq!(
        query.end,
        end_offset_ns.map(|ns| 1_798_518_000_000 - i64::from(ns < 0))
    );
    assert_eq!(bars.len(), expected.len());

    for (bar, &open) in bars.iter().zip(&opens[expected]) {
        assert_eq!(bar.ts_event, UnixNanos::from_millis(open as u64));
        assert_eq!(bar.ts_init, UnixNanos::from_millis((open + 60_000) as u64));
    }
}

#[tokio::test]
async fn test_request_bars_before_first_close() {
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");
    let end = Timestamp::from_millisecond(59_999).unwrap();

    let (bars, queries) = request_bar_pages(bar_type, None, Some(end), None, true, &[]).await;

    assert!(bars.is_empty());
    assert!(queries.is_empty());
}

#[tokio::test]
async fn test_request_bars_preserves_open_bounds() {
    let (addr, state) = start_test_server().await.unwrap();
    let http =
        BybitHttpClient::new(Some(format!("http://{addr}")), 2, 0, 1, 1, 5_000, None).unwrap();
    let instruments = http
        .request_instruments(BybitProductType::Linear, Some("BTCUSDT".to_string()), None)
        .await
        .unwrap();
    http.cache_instruments(&instruments);

    let (arrivals, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (_release_tx, release) = tokio::sync::watch::channel(true);
    *state.market_gate.lock().await = Some(MarketGate {
        arrivals,
        release,
        query: Some("interval="),
    });

    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
    let start = Timestamp::from_millisecond(1_709_891_600_000).unwrap();
    let end = Timestamp::from_millisecond(1_709_891_679_000).unwrap();
    let bars = http
        .request_bars(
            BybitProductType::Linear,
            bar_type,
            Some(start),
            Some(end),
            Some(1),
            false,
        )
        .await
        .unwrap();
    let uri = requests.try_recv().unwrap();
    let Query(query) = Query::<BybitKlinesParams>::try_from_uri(&uri).unwrap();

    assert_eq!(query.start, Some(start.as_millisecond()));
    assert_eq!(query.end, Some(end.as_millisecond()));
    assert_eq!(bars.len(), 1);
    assert_eq!(bars[0].ts_event, UnixNanos::from(end));
    assert_eq!(bars[0].ts_init, UnixNanos::from_millis(1_709_891_979_000));
}

#[rstest]
#[case::page(1_000)]
#[case::next_page(1_001)]
#[tokio::test]
async fn test_request_bars_paginates_by_eligible_closes(#[case] limit: usize) {
    let end_ms = 1_798_518_060_000;
    let end = Timestamp::from_millisecond(end_ms).unwrap();
    let opens: Vec<_> = (0..=1_002).rev().map(|i| end_ms - i * 60_000).collect();
    let start = Timestamp::from_millisecond(opens[opens.len() - limit]).unwrap();
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");
    let (bars, queries) = request_bar_pages(
        bar_type,
        Some(start),
        Some(end),
        Some(limit),
        true,
        &[&opens[3..], &opens[..3]],
    )
    .await;

    assert_eq!(queries.len(), 2);
    assert_eq!(queries[0].start, Some(start.as_millisecond() - 60_000));
    assert_eq!(queries[1].start, queries[0].start);
    assert_eq!(queries[0].end, Some(end_ms - 60_000));
    assert_eq!(queries[1].end, Some(opens[3] - 1));
    assert_eq!(bars.len(), limit);

    for (bar, &close) in bars.iter().zip(&opens[opens.len() - limit..]) {
        assert_eq!(bar.ts_event, UnixNanos::from_millis(close as u64));
        assert_eq!(bar.ts_init, bar.ts_event);
    }
}

#[rstest]
#[case::open(false)]
#[case::close(true)]
#[tokio::test]
async fn test_request_bars_calendar_months(#[case] on_close: bool) {
    let boundaries = [
        1_701_388_800_000,
        1_704_067_200_000,
        1_706_745_600_000,
        1_709_251_200_000,
        1_711_929_600_000,
        1_714_521_600_000,
    ];

    let start = Timestamp::from_millisecond(boundaries[1]).unwrap();
    let end = Timestamp::from_millisecond(boundaries[5]).unwrap();
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MONTH-LAST-EXTERNAL");
    let (bars, queries) = request_bar_pages(
        bar_type,
        Some(start),
        Some(end),
        None,
        on_close,
        &[&boundaries],
    )
    .await;

    assert_eq!(queries.len(), 1);
    assert_eq!(queries[0].interval, BybitKlineInterval::Month1);
    assert_eq!(queries[0].start, Some(boundaries[0]));
    assert_eq!(queries[0].end, Some(boundaries[5] - 1));
    assert_eq!(bars.len(), 5);

    for (bar, window) in bars.iter().zip(boundaries.windows(2)) {
        assert_eq!(
            bar.ts_event,
            UnixNanos::from_millis(window[usize::from(on_close)] as u64)
        );
        assert_eq!(bar.ts_init, UnixNanos::from_millis(window[1] as u64));
    }
}

async fn request_bar_pages(
    bar_type: BarType,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    limit: Option<usize>,
    on_close: bool,
    pages: &[&[i64]],
) -> (Vec<Bar>, Vec<BybitKlinesParams>) {
    let (addr, state) = start_test_server().await.unwrap();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);
    let mut config = create_test_config(addr);
    config.bars_timestamp_on_close = on_close;
    let mut client = BybitDataClient::new(*BYBIT_CLIENT_ID, config).unwrap();
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let (arrivals, mut requests) = tokio::sync::mpsc::unbounded_channel();
    let (_release_tx, release) = tokio::sync::watch::channel(true);
    *state.market_gate.lock().await = Some(MarketGate {
        arrivals,
        release,
        query: Some("interval="),
    });

    let mut responses = VecDeque::new();

    for opens in pages.iter().copied().chain([&[][..]]) {
        let mut page = load_test_data("http_get_klines_linear.json");
        let row = page["result"]["list"][0].clone();
        page["result"]["list"] = opens
            .iter()
            .rev()
            .map(|open| {
                let mut kline = row.clone();
                kline[0] = json!(open.to_string());
                kline
            })
            .collect();

        responses.push_back(page);
    }

    state
        .market_responses
        .lock()
        .await
        .insert("/v5/market/kline", responses);

    let request_id = UUID4::new();
    let params = Params::new([("source".to_string(), json!("klines"))].into());
    client
        .request_bars(RequestBars::new(
            bar_type,
            start,
            end,
            limit.and_then(NonZeroUsize::new),
            Some(*BYBIT_CLIENT_ID),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ))
        .unwrap();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap();
    client.disconnect().await.unwrap();

    let Some(DataEvent::Response(DataResponse::Bars(response))) = event else {
        panic!("expected a bar response, received {event:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, *BYBIT_CLIENT_ID);
    assert_eq!(response.bar_type, bar_type);
    assert_eq!(response.start, datetime_to_unix_nanos(start));
    assert_eq!(response.end, datetime_to_unix_nanos(end));
    assert_eq!(response.params, Some(params));
    assert_no_instrument_publication(&mut rx);

    let mut queries = Vec::new();

    while let Ok(uri) = requests.try_recv() {
        assert_eq!(uri.path(), "/v5/market/kline");
        let Query(query) = Query::<BybitKlinesParams>::try_from_uri(&uri).unwrap();
        assert_eq!(query.category, BybitProductType::Linear);
        assert_eq!(query.symbol, "BTCUSDT");
        assert_eq!(query.limit, Some(1_000));
        queries.push(query);
    }

    (response.data.to_vec(), queries)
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
    assert_eq!(
        response.data.as_ref(),
        &[Bar::new(
            bar_type,
            Price::from("27450"),
            Price::from("27460"),
            Price::from("27440"),
            Price::from("27455"),
            Quantity::from("123.45"),
            UnixNanos::from(expected),
            UnixNanos::from(1_709_891_979_000_000_000),
        )]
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

mod request_group {
    use std::{cell::RefCell, rc::Rc, time::Duration};

    use nautilus_bybit::{common::consts::BYBIT_CLIENT_ID, factories::BybitDataClientFactory};
    use nautilus_common::{
        actor::{DataActor, DataActorConfig, DataActorCore},
        enums::Environment,
        messages::data::{DataResponse, DataResponseEnvelope},
        nautilus_actor,
    };
    use nautilus_core::UUID4;
    use nautilus_live::node::{LiveNode, LiveNodeHandle};
    use nautilus_model::{
        identifiers::{InstrumentId, TraderId},
        instruments::Instrument,
    };
    use rstest::rstest;

    use super::{create_test_config, start_test_server};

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
            let found = self.request_instrument(
                InstrumentId::from("BTCUSDT-LINEAR.BYBIT"),
                None,
                None,
                Some(*BYBIT_CLIENT_ID),
                None,
            )?;
            let missing = self.request_instrument(
                InstrumentId::from("MISSINGUSDT-LINEAR.BYBIT"),
                None,
                None,
                Some(*BYBIT_CLIENT_ID),
                None,
            )?;
            let group = self.request_group(vec![found, missing], None)?;
            self.requests.borrow_mut().extend([found, missing, group]);
            Ok(())
        }

        #[expect(clippy::panic_in_result_fn, reason = "hook errors are logged")]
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
    async fn test_missing_instrument_completes_actor_and_request_group() {
        let (addr, state) = start_test_server().await.unwrap();
        let requests = Rc::new(RefCell::new(Vec::new()));
        let responses = Rc::new(RefCell::new(Vec::new()));
        let mut node = LiveNode::builder(TraderId::from("TESTER-001"), Environment::Live)
            .unwrap()
            .with_name("BybitInstrumentRequests")
            .with_reconciliation(false)
            .with_delay_post_stop_secs(0)
            .add_data_client(
                None,
                Box::new(BybitDataClientFactory::new()),
                Box::new(create_test_config(addr)),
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
            .expect("both requests and the group must complete")
            .unwrap();

        let queries = state.instrument_queries.lock().await;
        assert_eq!(
            queries
                .iter()
                .filter(|q| q.get("symbol").is_some_and(|s| s == "MISSINGUSDT"))
                .count(),
            1,
        );

        let requests = requests.borrow();
        let responses = responses.borrow();
        assert_eq!(responses.len(), 3);

        let matched: Vec<_> = requests
            .iter()
            .map(|id| {
                let mut matched = responses.iter().filter(|r| r.correlation_id() == id);
                let response = matched.next().unwrap();
                assert!(matched.next().is_none());
                response
            })
            .collect();

        let found = matched[0];
        assert!(found.failure_reason().is_none());

        let Some(DataResponse::Instrument(response)) = found.response() else {
            panic!("expected single instrument response");
        };

        assert_eq!(
            response.data.id(),
            InstrumentId::from("BTCUSDT-LINEAR.BYBIT")
        );

        let missing = "Bybit instrument not found: MISSINGUSDT-LINEAR.BYBIT";
        assert_eq!(matched[1].failure_reason(), Some(missing));
        assert!(matched[1].response().is_none());
        assert_eq!(
            matched[2].failure_reason(),
            Some(format!("Request {}: {missing}", requests[1]).as_str()),
        );
        assert!(matched[2].response().is_none());
    }
}
