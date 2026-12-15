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

//! Mock WebSocket and HTTP server for integration testing.

#![allow(dead_code)]

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    body::{Body, Bytes},
    extract::{
        Query, State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::{StatusCode, Uri, header::CONTENT_TYPE},
    response::{IntoResponse, Response},
    routing::{get, post},
};
use futures_util::stream;
use nautilus_common::testing::wait_until_async;
use nautilus_model::{
    enums::AssetClass,
    identifiers::{InstrumentId, Symbol},
    instruments::{InstrumentAny, PerpetualContract},
    types::{Currency, Price, Quantity},
};
use rust_decimal::Decimal;
use serde::Deserialize;
use serde_json::json;
use ustr::Ustr;

use super::adapter::{
    common::consts::AX_VENUE,
    http::query::{
        GetFillsParams, GetInstrumentParams, GetOpenOrdersParams, GetOrderStatusParams,
        GetUnderlyingPricesParams,
    },
};

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct CapturedOrdersQuery {
    pub order_id: Option<String>,
    pub start_timestamp_ns: Option<i64>,
    pub end_timestamp_ns: Option<i64>,
    pub limit: Option<i32>,
    pub cursor: Option<String>,
}

#[derive(Clone)]
pub(crate) struct TestServerState {
    pub connection_count: Arc<tokio::sync::Mutex<usize>>,
    pub subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    pub subscription_events: Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
    pub fail_next_subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    // When set, L2 and L3 subscribes are acknowledged without a book snapshot
    pub withhold_book: Arc<AtomicBool>,
    // When set, L2 and L3 snapshots carry `st: false`, which the adapter cannot convert
    pub invalid_book: Arc<AtomicBool>,
    // When set, an unsubscribe is answered with an L2 frame sent before the venue processed it
    pub trailing_book: Arc<AtomicBool>,
    pub l2_book_timestamp_nanos: Arc<AtomicUsize>,
    pub md_ticker_states: Arc<tokio::sync::Mutex<Vec<String>>>,
    pub authenticated: Arc<AtomicBool>,
    pub disconnect_trigger: Arc<AtomicBool>,
    pub ping_count: Arc<AtomicUsize>,
    pub pong_count: Arc<AtomicUsize>,
    pub heartbeat_count: Arc<AtomicUsize>,
    pub messages_received: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    pub cancel_all_count: Arc<AtomicUsize>,
    pub cancel_all_fail: Arc<AtomicBool>,
    pub whoami_count: Arc<AtomicUsize>,
    pub whoami_fail: Arc<AtomicBool>,
    pub whoami_payload: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    pub order_fill_payload: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    pub omit_place_order_response: Arc<AtomicBool>,
    pub order_injected_events: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    pub order_initial_events: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    pub order_login_response: Arc<AtomicBool>,
    pub order_upgrade_reject: Arc<AtomicBool>,
    pub order_login_cod: Arc<tokio::sync::Mutex<Option<bool>>>,
    pub order_upgrade_queries: Arc<tokio::sync::Mutex<Vec<String>>>,
    pub instruments_payload: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    pub instrument_queries: Arc<tokio::sync::Mutex<Vec<GetInstrumentParams>>>,
    pub instrument_payload: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    pub instrument_fail: Arc<AtomicBool>,
    pub instrument_response_delay: Arc<AtomicBool>,
    pub instrument_response_dropped: Arc<tokio::sync::Notify>,
    pub instrument_response_entered: Arc<tokio::sync::Notify>,
    pub instrument_response_release: Arc<tokio::sync::Notify>,
    pub underlying_prices_response_delay: Arc<AtomicBool>,
    pub underlying_prices_response_dropped: Arc<tokio::sync::Notify>,
    pub underlying_prices_response_entered: Arc<tokio::sync::Notify>,
    pub underlying_prices_response_release: Arc<tokio::sync::Notify>,
    pub preview_count: Arc<AtomicUsize>,
    pub preview_empty: Arc<AtomicBool>,
    pub preview_fail: Arc<AtomicBool>,
    pub preview_partial: Arc<AtomicBool>,
    pub place_order_response_release: Arc<tokio::sync::Mutex<Option<Arc<tokio::sync::Notify>>>>,
    pub replace_order_response_delay: Arc<AtomicBool>,
    pub replace_order_response_release: Arc<tokio::sync::Notify>,
    pub replace_order_response_sent: Arc<tokio::sync::Notify>,
    pub replace_order_fail: Arc<AtomicBool>,
    pub replace_order_count: Arc<AtomicUsize>,
    pub replace_order_requests: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    pub replace_order_oid: Arc<tokio::sync::Mutex<Option<String>>>,
    pub order_status_responses: Arc<tokio::sync::Mutex<Vec<(String, u16, serde_json::Value)>>>,
    pub order_status_response: Arc<tokio::sync::Mutex<Option<(u16, serde_json::Value)>>>,
    pub order_status_queries: Arc<tokio::sync::Mutex<Vec<GetOrderStatusParams>>>,
    pub open_orders_queries: Arc<tokio::sync::Mutex<Vec<GetOpenOrdersParams>>>,
    pub open_orders_payload: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    pub order_report_response_delay: Arc<AtomicBool>,
    pub order_report_response_entered: Arc<tokio::sync::Notify>,
    pub order_report_response_release: Arc<tokio::sync::Notify>,
    pub orders_queries: Arc<tokio::sync::Mutex<Vec<CapturedOrdersQuery>>>,
    pub fills_queries: Arc<tokio::sync::Mutex<Vec<GetFillsParams>>>,
    pub orders_payload: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    pub orders_page_size: Arc<tokio::sync::Mutex<Option<usize>>>,
    pub orders_repeated_cursor: Arc<tokio::sync::Mutex<Option<String>>>,
    pub fills_payload: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
    pub positions_payload: Arc<tokio::sync::Mutex<Option<serde_json::Value>>>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            connection_count: Arc::new(tokio::sync::Mutex::new(0)),
            subscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            subscription_events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_next_subscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            withhold_book: Arc::new(AtomicBool::new(false)),
            invalid_book: Arc::new(AtomicBool::new(false)),
            trailing_book: Arc::new(AtomicBool::new(false)),
            l2_book_timestamp_nanos: Arc::new(AtomicUsize::new(0)),
            md_ticker_states: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            authenticated: Arc::new(AtomicBool::new(false)),
            disconnect_trigger: Arc::new(AtomicBool::new(false)),
            ping_count: Arc::new(AtomicUsize::new(0)),
            pong_count: Arc::new(AtomicUsize::new(0)),
            heartbeat_count: Arc::new(AtomicUsize::new(0)),
            messages_received: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            cancel_all_count: Arc::new(AtomicUsize::new(0)),
            cancel_all_fail: Arc::new(AtomicBool::new(false)),
            whoami_count: Arc::new(AtomicUsize::new(0)),
            whoami_fail: Arc::new(AtomicBool::new(false)),
            whoami_payload: Arc::new(tokio::sync::Mutex::new(None)),
            order_fill_payload: Arc::new(tokio::sync::Mutex::new(None)),
            omit_place_order_response: Arc::new(AtomicBool::new(false)),
            order_injected_events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            order_initial_events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            order_login_response: Arc::new(AtomicBool::new(true)),
            order_upgrade_reject: Arc::new(AtomicBool::new(false)),
            order_login_cod: Arc::new(tokio::sync::Mutex::new(None)),
            order_upgrade_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            instruments_payload: Arc::new(tokio::sync::Mutex::new(None)),
            instrument_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            instrument_payload: Arc::new(tokio::sync::Mutex::new(None)),
            instrument_fail: Arc::new(AtomicBool::new(false)),
            instrument_response_delay: Arc::new(AtomicBool::new(false)),
            instrument_response_dropped: Arc::new(tokio::sync::Notify::new()),
            instrument_response_entered: Arc::new(tokio::sync::Notify::new()),
            instrument_response_release: Arc::new(tokio::sync::Notify::new()),
            underlying_prices_response_delay: Arc::new(AtomicBool::new(false)),
            underlying_prices_response_dropped: Arc::new(tokio::sync::Notify::new()),
            underlying_prices_response_entered: Arc::new(tokio::sync::Notify::new()),
            underlying_prices_response_release: Arc::new(tokio::sync::Notify::new()),
            preview_count: Arc::new(AtomicUsize::new(0)),
            preview_empty: Arc::new(AtomicBool::new(false)),
            preview_fail: Arc::new(AtomicBool::new(false)),
            preview_partial: Arc::new(AtomicBool::new(false)),
            place_order_response_release: Arc::new(tokio::sync::Mutex::new(None)),
            replace_order_response_delay: Arc::new(AtomicBool::new(false)),
            replace_order_response_release: Arc::new(tokio::sync::Notify::new()),
            replace_order_response_sent: Arc::new(tokio::sync::Notify::new()),
            replace_order_fail: Arc::new(AtomicBool::new(false)),
            replace_order_count: Arc::new(AtomicUsize::new(0)),
            replace_order_requests: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            replace_order_oid: Arc::new(tokio::sync::Mutex::new(None)),
            order_status_responses: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            order_status_response: Arc::new(tokio::sync::Mutex::new(None)),
            order_status_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            open_orders_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            open_orders_payload: Arc::new(tokio::sync::Mutex::new(None)),
            order_report_response_delay: Arc::new(AtomicBool::new(false)),
            order_report_response_entered: Arc::new(tokio::sync::Notify::new()),
            order_report_response_release: Arc::new(tokio::sync::Notify::new()),
            orders_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fills_queries: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            orders_payload: Arc::new(tokio::sync::Mutex::new(None)),
            orders_page_size: Arc::new(tokio::sync::Mutex::new(None)),
            orders_repeated_cursor: Arc::new(tokio::sync::Mutex::new(None)),
            fills_payload: Arc::new(tokio::sync::Mutex::new(None)),
            positions_payload: Arc::new(tokio::sync::Mutex::new(None)),
        }
    }
}

impl TestServerState {
    pub(crate) async fn reset(&self) {
        *self.connection_count.lock().await = 0;
        self.subscriptions.lock().await.clear();
        self.subscription_events.lock().await.clear();
        self.fail_next_subscriptions.lock().await.clear();
        self.md_ticker_states.lock().await.clear();
        self.authenticated.store(false, Ordering::Relaxed);
        self.disconnect_trigger.store(false, Ordering::Relaxed);
        self.ping_count.store(0, Ordering::Relaxed);
        self.pong_count.store(0, Ordering::Relaxed);
        self.heartbeat_count.store(0, Ordering::Relaxed);
        self.messages_received.lock().await.clear();
        self.order_upgrade_queries.lock().await.clear();
        self.cancel_all_count.store(0, Ordering::Relaxed);
        self.instrument_fail.store(false, Ordering::Relaxed);
        self.instrument_response_delay
            .store(false, Ordering::Relaxed);
        self.underlying_prices_response_delay
            .store(false, Ordering::Relaxed);
        *self.instruments_payload.lock().await = None;
        *self.instrument_payload.lock().await = None;
        self.order_status_queries.lock().await.clear();
        self.instrument_queries.lock().await.clear();
        self.open_orders_queries.lock().await.clear();
        self.orders_queries.lock().await.clear();
        self.fills_queries.lock().await.clear();
        *self.orders_page_size.lock().await = None;
        *self.orders_repeated_cursor.lock().await = None;
    }

    pub(crate) async fn set_subscription_failures(&self, topics: Vec<String>) {
        *self.fail_next_subscriptions.lock().await = topics;
    }

    pub(crate) async fn subscription_events(&self) -> Vec<(String, bool)> {
        self.subscription_events.lock().await.clone()
    }

    pub(crate) async fn get_messages(&self) -> Vec<serde_json::Value> {
        self.messages_received.lock().await.clone()
    }
}

async fn handle_md_websocket(
    ws: WebSocketUpgrade,
    State(state): State<TestServerState>,
) -> Response {
    ws.on_upgrade(|socket| handle_md_socket(socket, state))
}

async fn handle_md_socket(mut socket: WebSocket, state: TestServerState) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    let state_clone = state.clone();

    let heartbeat_handle = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;

            if state_clone.disconnect_trigger.load(Ordering::Relaxed) {
                break;
            }
            state_clone.heartbeat_count.fetch_add(1, Ordering::Relaxed);
        }
    });

    loop {
        if state.disconnect_trigger.load(Ordering::Relaxed) {
            break;
        }

        let msg_opt = match tokio::time::timeout(Duration::from_millis(50), socket.recv()).await {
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
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };

                state.messages_received.lock().await.push(value.clone());

                let msg_type = value.get("type").and_then(|v| v.as_str());

                match msg_type {
                    Some("subscribe") => {
                        let rid = value.get("rid").and_then(|v| v.as_i64()).unwrap_or(0);
                        let symbol = value.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
                        let level = value
                            .get("level")
                            .and_then(|v| v.as_str())
                            .unwrap_or("LEVEL_1");
                        let include_trades = value
                            .get("trades")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(true);
                        let key = format!("{symbol}:{level}");

                        let fail_list = state.fail_next_subscriptions.lock().await.clone();
                        let should_fail = fail_list.contains(&key);

                        state
                            .subscription_events
                            .lock()
                            .await
                            .push((key.clone(), !should_fail));

                        if should_fail {
                            let error = json!({
                                "rid": rid,
                                "error": {
                                    "code": 400,
                                    "message": "subscription failed",
                                },
                            });

                            if socket
                                .send(Message::Text(error.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                            continue;
                        }

                        {
                            let mut subs = state.subscriptions.lock().await;
                            if !subs.contains(&key) {
                                subs.push(key);
                            }
                        }

                        let ack = json!({
                            "rid": rid,
                            "result": {
                                "subscribed": symbol,
                            },
                        });

                        if socket
                            .send(Message::Text(ack.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        if let Some(book_msg) = book_message(&state, level)
                            && socket
                                .send(Message::Text(book_msg.to_string().into()))
                                .await
                                .is_err()
                        {
                            break;
                        }

                        if level == "TRADES" || include_trades {
                            let mut trade_msg = load_test_data("ws_md_trade.json");
                            trade_msg["s"] = json!(symbol);

                            if socket
                                .send(Message::Text(trade_msg.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }

                        for instrument_state in state.md_ticker_states.lock().await.clone() {
                            let mut ticker = load_test_data("ws_md_ticker.json");
                            ticker["s"] = json!(symbol);
                            ticker["i"] = json!(instrument_state);

                            if socket
                                .send(Message::Text(ticker.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Some("unsubscribe") => {
                        let rid = value.get("rid").and_then(|v| v.as_i64()).unwrap_or(0);
                        let symbol = value.get("symbol").and_then(|v| v.as_str()).unwrap_or("");

                        {
                            let mut subs = state.subscriptions.lock().await;
                            subs.retain(|s| !s.starts_with(symbol));
                        }

                        {
                            let mut events = state.subscription_events.lock().await;
                            events.retain(|(t, _)| !t.starts_with(symbol));
                        }

                        if state.trailing_book.load(Ordering::Relaxed)
                            && socket
                                .send(Message::Text(
                                    load_test_data("ws_md_book_l2.json").to_string().into(),
                                ))
                                .await
                                .is_err()
                        {
                            break;
                        }

                        let ack = json!({
                            "rid": rid,
                            "result": {
                                "unsubscribed": symbol,
                            },
                        });

                        if socket
                            .send(Message::Text(ack.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("subscribe_candles") => {
                        let rid = value.get("rid").and_then(|v| v.as_i64()).unwrap_or(0);
                        let symbol = value.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
                        let width = value.get("width").and_then(|v| v.as_str()).unwrap_or("1m");

                        let key = format!("{symbol}:candle:{width}");
                        state
                            .subscription_events
                            .lock()
                            .await
                            .push((key.clone(), true));

                        let mut subs = state.subscriptions.lock().await;
                        if !subs.contains(&key) {
                            subs.push(key.clone());
                        }

                        let ack = json!({
                            "rid": rid,
                            "result": {
                                "subscribed_candle": key,
                            },
                        });

                        if socket
                            .send(Message::Text(ack.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        // Send two candles with different timestamps to trigger bar emission
                        // (handler only emits when a candle closes, i.e., timestamp changes)
                        let candle1 = r#"{"t":"c","symbol":"EURUSD-PERP","width":"1m","open":"50000","high":"50100","low":"49900","close":"50050","volume":100,"buy_volume":60,"sell_volume":40,"ts":1234567890}"#;
                        if socket.send(Message::Text(candle1.into())).await.is_err() {
                            break;
                        }

                        let candle2 = r#"{"t":"c","symbol":"EURUSD-PERP","width":"1m","open":"50050","high":"50150","low":"49950","close":"50100","volume":110,"buy_volume":65,"sell_volume":45,"ts":1234567950}"#;
                        if socket.send(Message::Text(candle2.into())).await.is_err() {
                            break;
                        }
                    }
                    Some("unsubscribe_candles") => {
                        let rid = value.get("rid").and_then(|v| v.as_i64()).unwrap_or(0);
                        let symbol = value.get("symbol").and_then(|v| v.as_str()).unwrap_or("");
                        let width = value.get("width").and_then(|v| v.as_str()).unwrap_or("1m");

                        {
                            let mut subs = state.subscriptions.lock().await;
                            subs.retain(|s| !s.starts_with(&format!("{symbol}:candle")));
                        }

                        let ack = json!({
                            "rid": rid,
                            "result": {
                                "unsubscribed_candle": format!("{symbol}:candle:{width}"),
                            },
                        });

                        if socket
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
            Message::Ping(_) => {
                state.ping_count.fetch_add(1, Ordering::Relaxed);

                if socket.send(Message::Pong(vec![].into())).await.is_err() {
                    break;
                }
            }
            Message::Pong(_) => {
                state.pong_count.fetch_add(1, Ordering::Relaxed);
            }
            Message::Close(_) => {
                break;
            }
            _ => {}
        }
    }

    heartbeat_handle.abort();

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

// Returns the book frame a subscribe at `level` delivers, honoring the withhold and invalid knobs
fn book_message(state: &TestServerState, level: &str) -> Option<serde_json::Value> {
    let is_book = matches!(level, "LEVEL_2" | "LEVEL_3");

    if level == "TRADES" || (is_book && state.withhold_book.load(Ordering::Relaxed)) {
        return None;
    }

    let mut book_msg = match level {
        "LEVEL_2" => load_test_data("ws_md_book_l2.json"),
        "LEVEL_3" => load_test_data("ws_md_book_l3.json"),
        _ => load_test_data("ws_md_book_l1.json"),
    };

    let l2_timestamp_nanos = state.l2_book_timestamp_nanos.load(Ordering::Relaxed);
    if level == "LEVEL_2" && l2_timestamp_nanos != 0 {
        book_msg["tn"] = json!(l2_timestamp_nanos);
    }

    if is_book && state.invalid_book.load(Ordering::Relaxed) {
        book_msg["st"] = json!(false);
    }

    Some(book_msg)
}

async fn handle_orders_websocket(
    ws: WebSocketUpgrade,
    State(state): State<TestServerState>,
    uri: Uri,
) -> Response {
    if state.order_upgrade_reject.load(Ordering::Relaxed) {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    let query = uri.query().unwrap_or("").to_string();
    ws.on_upgrade(|socket| async move {
        state.order_upgrade_queries.lock().await.push(query);
        handle_orders_socket(socket, state).await;
    })
}

async fn handle_orders_socket(mut socket: WebSocket, state: TestServerState) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    state.authenticated.store(true, Ordering::Relaxed);
    if !send_order_login(&mut socket, &state).await {
        return;
    }

    let initial_events = state.order_initial_events.lock().await.clone();
    for event in initial_events {
        if socket
            .send(Message::Text(event.to_string().into()))
            .await
            .is_err()
        {
            return;
        }
    }

    loop {
        let frames = std::mem::take(&mut *state.order_injected_events.lock().await);
        for frame in frames {
            if socket
                .send(Message::Text(frame.to_string().into()))
                .await
                .is_err()
            {
                return;
            }
        }

        if state.disconnect_trigger.load(Ordering::Relaxed) {
            break;
        }

        let msg_opt = match tokio::time::timeout(Duration::from_millis(50), socket.recv()).await {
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

        if !handle_order_frame(&mut socket, &state, msg).await {
            break;
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

async fn send_order_login(socket: &mut WebSocket, state: &TestServerState) -> bool {
    if !state.order_login_response.load(Ordering::Relaxed) {
        return true;
    }

    let cod = *state.order_login_cod.lock().await;
    let mut result = json!({
        "li": "test-user",
        "o": [],
    });

    if let Some(cod) = cod {
        result["cod"] = json!(cod);
    }

    let login = json!({
        "rid": 0,
        "res": result,
    });

    socket
        .send(Message::Text(login.to_string().into()))
        .await
        .is_ok()
}

async fn handle_order_frame(
    socket: &mut WebSocket,
    state: &TestServerState,
    message: Message,
) -> bool {
    match message {
        Message::Text(text) => {
            let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                return true;
            };

            state.messages_received.lock().await.push(value.clone());

            let msg_type = value.get("t").and_then(|v| v.as_str());
            match msg_type {
                Some("p") => send_place_order_response(socket, state, &value)
                    .await
                    .is_ok(),
                Some("x") => {
                    // CancelOrder request: ack with a cancel-response shape
                    let rid = value.get("rid").and_then(|v| v.as_i64()).unwrap_or(0);
                    let ack = json!({
                        "rid": rid,
                        "res": {
                            "cxl_rx": true,
                        },
                    });

                    socket
                        .send(Message::Text(ack.to_string().into()))
                        .await
                        .is_ok()
                }
                Some("o") => {
                    let rid = value.get("rid").and_then(|v| v.as_i64()).unwrap_or(0);
                    let mut response = load_test_data("ws_orders_open_orders.json");
                    if let Some(obj) = response.as_object_mut() {
                        obj.insert("rid".to_string(), json!(rid));
                    }

                    socket
                        .send(Message::Text(response.to_string().into()))
                        .await
                        .is_ok()
                }
                _ => true,
            }
        }
        Message::Ping(_) => {
            state.ping_count.fetch_add(1, Ordering::Relaxed);
            socket.send(Message::Pong(vec![].into())).await.is_ok()
        }
        Message::Pong(_) => {
            state.pong_count.fetch_add(1, Ordering::Relaxed);
            true
        }
        Message::Close(_) => false,
        _ => true,
    }
}

async fn send_place_order_response(
    socket: &mut WebSocket,
    state: &TestServerState,
    request: &serde_json::Value,
) -> Result<(), axum::Error> {
    let release = state.place_order_response_release.lock().await.take();
    if let Some(release) = release {
        release.notified().await;
    }

    let rid = request.get("rid").and_then(|v| v.as_i64()).unwrap_or(0);

    if !state.omit_place_order_response.load(Ordering::Relaxed) {
        let ack = json!({
            "rid": rid,
            "res": {"oid": format!("order-{rid}")},
        });
        socket.send(Message::Text(ack.to_string().into())).await?;
    }

    let fill = state.order_fill_payload.lock().await.clone();

    if let Some(mut fill) = fill {
        fill["o"]["oid"] = json!(format!("order-{rid}"));
        fill["o"]["cid"] = request["cid"].clone();
        socket.send(Message::Text(fill.to_string().into())).await?;
    }

    Ok(())
}

pub(crate) fn load_test_data(filename: &str) -> serde_json::Value {
    let path = format!("{}/test_data/{filename}", env!("CARGO_MANIFEST_DIR"));
    let content = std::fs::read_to_string(&path).unwrap_or_else(|_| match filename {
        "ws_md_book_l1.json" => r#"{"t":"1","s":"EURUSD-PERP","b":"50000.00","B":"1.0","a":"50001.00","A":"1.0","ts":"1234567890000000000"}"#.to_string(),
        "ws_md_book_l2.json" => r#"{"t":"2","s":"EURUSD-PERP","b":[],"a":[],"ts":"1234567890000000000"}"#.to_string(),
        "ws_md_book_l3.json" => r#"{"t":"3","s":"EURUSD-PERP","b":[],"a":[],"ts":"1234567890000000000"}"#.to_string(),
        "ws_md_trade.json" => r#"{"t":"s","s":"EURUSD-PERP","p":"50000.00","q":1,"d":"BUY","tx":"123","ts":"1234567890000000000"}"#.to_string(),
        "ws_md_candle.json" => r#"{"t":"c","s":"EURUSD-PERP","o":"50000","h":"50100","l":"49900","c":"50050","v":100,"ts":"1234567890000000000"}"#.to_string(),
        "ws_orders_open_orders.json" => r#"{"t":"O","orders":[]}"#.to_string(),
        _ => "{}".to_string(),
    });
    serde_json::from_str(&content).unwrap_or_else(|_| json!({}))
}

async fn handle_get_instruments(State(state): State<TestServerState>) -> Json<serde_json::Value> {
    let payload = state.instruments_payload.lock().await.clone();
    Json(payload.unwrap_or_else(|| load_test_data("http_get_instruments.json")))
}

async fn handle_get_instrument(
    State(state): State<TestServerState>,
    Query(params): Query<GetInstrumentParams>,
) -> Response {
    state.instrument_queries.lock().await.push(params.clone());

    if state.instrument_fail.load(Ordering::Relaxed) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error":"instrument unavailable"})),
        )
            .into_response();
    }

    let mut instrument = state
        .instrument_payload
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| load_test_data("http_get_instruments.json")["instruments"][0].clone());
    instrument["symbol"] = json!(params.symbol.as_str());

    if state.instrument_response_delay.load(Ordering::Relaxed) {
        let dropped = Arc::clone(&state.instrument_response_dropped);
        let entered = Arc::clone(&state.instrument_response_entered);
        let release = Arc::clone(&state.instrument_response_release);
        let body = Body::from_stream(stream::once(async move {
            let _drop_signal = DropSignal(dropped);
            entered.notify_one();
            release.notified().await;
            Ok::<Bytes, std::convert::Infallible>(Bytes::from(instrument.to_string()))
        }));

        return Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .expect("valid delayed instrument response");
    }

    Json(instrument).into_response()
}

struct DropSignal(Arc<tokio::sync::Notify>);

impl Drop for DropSignal {
    fn drop(&mut self) {
        self.0.notify_one();
    }
}

async fn handle_get_balances() -> Json<serde_json::Value> {
    Json(load_test_data("http_get_balances.json"))
}

async fn handle_get_risk_snapshot() -> Json<serde_json::Value> {
    Json(load_test_data("http_get_risk_snapshot.json"))
}

async fn handle_get_whoami(State(state): State<TestServerState>) -> axum::response::Response {
    state.whoami_count.fetch_add(1, Ordering::Relaxed);
    if state.whoami_fail.load(Ordering::Relaxed) {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"server error"})),
        )
            .into_response()
    } else {
        let payload = state.whoami_payload.lock().await.clone();
        Json(payload.unwrap_or_else(|| load_test_data("http_get_whoami.json"))).into_response()
    }
}

async fn handle_authenticate() -> Json<serde_json::Value> {
    Json(json!({
        "token": "mock_session_token_for_testing"
    }))
}

async fn handle_cancel_all_orders(
    State(state): State<TestServerState>,
) -> axum::response::Response {
    state.cancel_all_count.fetch_add(1, Ordering::Relaxed);
    if state.cancel_all_fail.load(Ordering::Relaxed) {
        (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error":"server error"})),
        )
            .into_response()
    } else {
        Json(load_test_data("http_cancel_all_orders.json")).into_response()
    }
}

async fn handle_preview_aggressive_limit_order(
    State(state): State<TestServerState>,
) -> axum::response::Response {
    state.preview_count.fetch_add(1, Ordering::Relaxed);
    if state.preview_fail.load(Ordering::Relaxed) {
        return (
            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
            Json(json!({"error": "preview failed"})),
        )
            .into_response();
    }

    if state.preview_empty.load(Ordering::Relaxed) {
        return Json(json!({
            "filled_quantity": 0,
            "remaining_quantity": 100,
            "limit_price": null,
            "vwap": null,
        }))
        .into_response();
    }

    if state.preview_partial.load(Ordering::Relaxed) {
        return Json(json!({
            "filled_quantity": 40,
            "remaining_quantity": 60,
            "limit_price": "50001.00",
            "vwap": "50000.50",
        }))
        .into_response();
    }
    Json(json!({
        "filled_quantity": 100,
        "remaining_quantity": 0,
        "limit_price": "50001.00",
        "vwap": "50000.50",
    }))
    .into_response()
}

async fn handle_replace_order(
    State(state): State<TestServerState>,
    axum::Json(payload): axum::Json<serde_json::Value>,
) -> axum::response::Response {
    state
        .replace_order_requests
        .lock()
        .await
        .push(payload.clone());
    state.replace_order_count.fetch_add(1, Ordering::Relaxed);
    if state.replace_order_response_delay.load(Ordering::Relaxed) {
        state.replace_order_response_release.notified().await;
    }

    state.replace_order_response_sent.notify_one();
    if state.replace_order_fail.load(Ordering::Relaxed) {
        return (
            axum::http::StatusCode::BAD_REQUEST,
            Json(json!({"error":"invalid modification"})),
        )
            .into_response();
    }
    let old_oid = payload
        .get("oid")
        .and_then(|v| v.as_str())
        .unwrap_or("OLD-OID");
    let new_oid = state
        .replace_order_oid
        .lock()
        .await
        .clone()
        .unwrap_or_else(|| format!("{old_oid}-REPL"));
    Json(json!({ "oid": new_oid })).into_response()
}

async fn handle_order_status(
    State(state): State<TestServerState>,
    Query(params): Query<GetOrderStatusParams>,
) -> Response {
    let response = {
        let mut responses = state.order_status_responses.lock().await;
        let index = responses
            .iter()
            .position(|(id, _, _)| params.order_id.as_ref() == Some(id));
        index.map(|index| {
            let (_, status, body) = responses[index].clone();
            if responses
                .iter()
                .skip(index + 1)
                .any(|(id, _, _)| params.order_id.as_ref() == Some(id))
            {
                responses.remove(index);
            }

            (status, body)
        })
    };

    state.order_status_queries.lock().await.push(params);

    let (status, body) = match response {
        Some(response) => response,
        None => state
            .order_status_response
            .lock()
            .await
            .clone()
            .unwrap_or_else(|| (200, load_test_data("http_get_order_status.json"))),
    };

    (
        axum::http::StatusCode::from_u16(status).unwrap(),
        Json(body),
    )
        .into_response()
}

async fn handle_open_orders(
    State(state): State<TestServerState>,
    Query(params): Query<GetOpenOrdersParams>,
) -> Json<serde_json::Value> {
    state.open_orders_queries.lock().await.push(params.clone());
    if state
        .order_report_response_delay
        .swap(false, Ordering::Relaxed)
    {
        state.order_report_response_entered.notify_one();
        state.order_report_response_release.notified().await;
    }

    let guard = state.open_orders_payload.lock().await;
    let payload = guard
        .as_ref()
        .cloned()
        .unwrap_or_else(|| load_test_data("http_get_open_orders.json"));
    let orders = payload
        .get("orders")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total_count = orders.len();
    let offset = params.offset.unwrap_or(0).max(0) as usize;
    let limit = params.limit.unwrap_or(100).max(0) as usize;
    let page = orders
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>();

    Json(json!({
        "orders": page,
        "total_count": total_count,
        "limit": limit,
        "offset": offset,
    }))
}

async fn handle_orders(
    State(state): State<TestServerState>,
    Query(params): Query<CapturedOrdersQuery>,
) -> Json<serde_json::Value> {
    state.orders_queries.lock().await.push(params.clone());
    if state
        .order_report_response_delay
        .swap(false, Ordering::Relaxed)
    {
        state.order_report_response_entered.notify_one();
        state.order_report_response_release.notified().await;
    }

    let guard = state.orders_payload.lock().await;
    let payload = guard
        .as_ref()
        .cloned()
        .unwrap_or_else(|| load_test_data("http_get_orders.json"));
    let orders = payload
        .get("orders")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();

    let orders = orders
        .into_iter()
        .filter(|order| {
            let timestamp =
                order["ts"].as_i64().unwrap() * 1_000_000_000 + order["tn"].as_i64().unwrap();
            params
                .order_id
                .as_ref()
                .is_none_or(|id| order["oid"].as_str() == Some(id.as_str()))
                && params
                    .start_timestamp_ns
                    .is_none_or(|start| timestamp >= start)
                && params.end_timestamp_ns.is_none_or(|end| timestamp <= end)
        })
        .collect::<Vec<_>>();

    let total_count = orders.len();
    let repeated_cursor = state.orders_repeated_cursor.lock().await.clone();
    let offset = match params.cursor.as_deref() {
        Some(cursor) if repeated_cursor.as_deref() == Some(cursor) => 1,
        Some(cursor) => cursor.parse::<usize>().unwrap_or(0),
        None => 0,
    };
    let limit = params.limit.unwrap_or(100).max(0) as usize;
    let page_size = (*state.orders_page_size.lock().await).unwrap_or(limit);
    let page = orders
        .into_iter()
        .skip(offset)
        .take(page_size.min(limit))
        .collect::<Vec<_>>();
    let next_offset = offset + page.len();
    let next_cursor = (next_offset < total_count)
        .then(|| repeated_cursor.unwrap_or_else(|| next_offset.to_string()));

    Json(json!({
        "orders": page,
        "total_count": total_count,
        "limit": limit,
        "next_cursor": next_cursor,
    }))
}

async fn handle_fills(
    State(state): State<TestServerState>,
    Query(params): Query<GetFillsParams>,
) -> Json<serde_json::Value> {
    state.fills_queries.lock().await.push(params.clone());
    let guard = state.fills_payload.lock().await;
    let payload = guard
        .as_ref()
        .cloned()
        .unwrap_or_else(|| load_test_data("http_get_fills.json"));
    let fills = payload
        .get("fills")
        .and_then(serde_json::Value::as_array)
        .cloned()
        .unwrap_or_default();
    let total_count = fills.len();
    let offset = params
        .cursor
        .as_deref()
        .and_then(|cursor| cursor.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = params.limit.unwrap_or(100).max(0) as usize;
    let page = fills
        .into_iter()
        .skip(offset)
        .take(limit)
        .collect::<Vec<_>>();
    let next_offset = offset + page.len();
    let next_cursor = (next_offset < total_count).then(|| next_offset.to_string());

    Json(json!({
        "fills": page,
        "total_count": total_count,
        "limit": limit,
        "next_cursor": next_cursor,
    }))
}

async fn handle_positions(State(state): State<TestServerState>) -> Json<serde_json::Value> {
    let guard = state.positions_payload.lock().await;
    if let Some(v) = guard.as_ref() {
        return Json(v.clone());
    }
    Json(load_test_data("http_get_positions.json"))
}

async fn handle_underlying_prices(
    State(state): State<TestServerState>,
    Query(params): Query<GetUnderlyingPricesParams>,
) -> Response {
    let mut payload = load_test_data("http_get_underlying_prices.json");
    for row in payload["underlying_prices"].as_array_mut().unwrap() {
        row["symbol"] = json!(params.symbol.as_str());
    }

    if state
        .underlying_prices_response_delay
        .load(Ordering::Relaxed)
    {
        let dropped = Arc::clone(&state.underlying_prices_response_dropped);
        let entered = Arc::clone(&state.underlying_prices_response_entered);
        let release = Arc::clone(&state.underlying_prices_response_release);

        let body = Body::from_stream(stream::once(async move {
            let _drop_signal = DropSignal(dropped);
            entered.notify_one();
            release.notified().await;
            Ok::<Bytes, std::convert::Infallible>(Bytes::from(payload.to_string()))
        }));

        return Response::builder()
            .header(CONTENT_TYPE, "application/json")
            .body(body)
            .expect("valid delayed underlying prices response");
    }

    Json(payload).into_response()
}

async fn handle_funding_rates() -> Json<serde_json::Value> {
    let mut payload = load_test_data("http_get_funding_rates.json");
    payload["funding_rates"].as_array_mut().unwrap().reverse();
    Json(payload)
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        // WebSocket routes
        .route("/md/ws", get(handle_md_websocket))
        .route("/orders/ws", get(handle_orders_websocket))
        // HTTP API routes
        .route("/authenticate", post(handle_authenticate))
        .route("/instruments", get(handle_get_instruments))
        .route("/instrument", get(handle_get_instrument))
        .route("/balances", get(handle_get_balances))
        .route("/risk-snapshot", get(handle_get_risk_snapshot))
        .route("/whoami", get(handle_get_whoami))
        .route("/positions", get(handle_positions))
        .route("/underlying-prices", get(handle_underlying_prices))
        .route("/funding-rates", get(handle_funding_rates))
        .route("/cancel-all-orders", post(handle_cancel_all_orders))
        .route(
            "/preview-aggressive-limit-order",
            post(handle_preview_aggressive_limit_order),
        )
        .route("/replace-order", post(handle_replace_order))
        .route("/order-status", get(handle_order_status))
        .route("/open-orders", get(handle_open_orders))
        .route("/orders", get(handle_orders))
        .route("/fills", get(handle_fills))
        .with_state(state)
}

pub(crate) async fn start_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let state = TestServerState::default();
    let router = create_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    wait_until_async(
        || async { tokio::net::TcpStream::connect(addr).await.is_ok() },
        Duration::from_secs(5),
    )
    .await;

    Ok((addr, state))
}

pub(crate) async fn wait_for_connection(state: &TestServerState) {
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;
}

pub(crate) fn create_test_instrument(symbol: &str) -> InstrumentAny {
    let underlying = Ustr::from(symbol.split('-').next().unwrap_or(symbol));
    let instrument = PerpetualContract::builder()
        .instrument_id(InstrumentId::new(Symbol::new(symbol), *AX_VENUE))
        .raw_symbol(Symbol::new(symbol))
        .underlying(underlying)
        .asset_class(AssetClass::Cryptocurrency)
        .quote_currency(Currency::USD())
        .settlement_currency(Currency::USD())
        .is_inverse(false)
        .price_precision(2)
        .size_precision(3)
        .price_increment(Price::new(0.01, 2))
        .size_increment(Quantity::new(0.001, 3))
        .margin_init(Decimal::new(1, 2))
        .margin_maint(Decimal::new(5, 3))
        .ts_event(0.into())
        .ts_init(0.into())
        .build()
        .unwrap();
    InstrumentAny::PerpetualContract(instrument)
}
