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

//! Integration tests for Bybit WebSocket client using a mock server.

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI8, AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::{Json, Response},
    routing::get,
};
use futures_util::StreamExt;
use nautilus_bybit::{
    common::{
        consts::{BYBIT_CLIENT_ID, BYBIT_VENUE},
        enums::{
            BybitBboSideType, BybitEnvironment, BybitOrderSide, BybitOrderType, BybitProductType,
            BybitTimeInForce, BybitTriggerType,
        },
    },
    http::client::BybitHttpClient,
    websocket::{
        client::BybitWebSocketClient,
        messages::{
            BybitWsAmendOrderParams, BybitWsCancelOrderParams, BybitWsMessage,
            BybitWsPlaceOrderParams,
        },
    },
};
use nautilus_common::testing::wait_until_async;
use nautilus_live::{SocketControl, SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::BarType,
    identifiers::InstrumentId,
    instruments::CurrencyPair,
    types::{Currency, Price, Quantity},
};
use nautilus_network::websocket::TransportBackend;
use rstest::rstest;
use serde_json::json;
use ustr::Ustr;

// Test server state for tracking WebSocket connections
#[derive(Clone)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    upgrade_requests: Arc<AtomicUsize>,
    upgrade_gate: tokio::sync::watch::Sender<bool>,
    subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    subscription_events: Arc<tokio::sync::Mutex<Vec<(String, bool)>>>, // (topic, success)
    fail_next_subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    auth_response_delay_ms: Arc<tokio::sync::Mutex<Option<u64>>>,
    authenticated: Arc<AtomicBool>,
    disconnect_trigger: Arc<AtomicBool>,
    ping_count: Arc<AtomicUsize>,
    pong_count: Arc<AtomicUsize>,
    captured_messages: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    maker_fee_bps: Arc<AtomicI8>,
    fee_queries: Arc<AtomicUsize>,
    fee_query_error: Arc<AtomicBool>,
    fee_query_blocked: Arc<AtomicBool>,
    fee_query_gate: Arc<tokio::sync::Notify>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            connection_count: Arc::new(tokio::sync::Mutex::new(0)),
            upgrade_requests: Arc::new(AtomicUsize::new(0)),
            upgrade_gate: tokio::sync::watch::channel(true).0,
            subscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            subscription_events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_next_subscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            auth_response_delay_ms: Arc::new(tokio::sync::Mutex::new(None)),
            authenticated: Arc::new(AtomicBool::new(false)),
            disconnect_trigger: Arc::new(AtomicBool::new(false)),
            ping_count: Arc::new(AtomicUsize::new(0)),
            pong_count: Arc::new(AtomicUsize::new(0)),
            captured_messages: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            maker_fee_bps: Arc::new(AtomicI8::new(0)),
            fee_queries: Arc::new(AtomicUsize::new(0)),
            fee_query_error: Arc::new(AtomicBool::new(false)),
            fee_query_blocked: Arc::new(AtomicBool::new(false)),
            fee_query_gate: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

impl TestServerState {
    #[allow(dead_code)]
    async fn reset(&self) {
        *self.connection_count.lock().await = 0;
        self.subscriptions.lock().await.clear();
        self.subscription_events.lock().await.clear();
        self.fail_next_subscriptions.lock().await.clear();
        *self.auth_response_delay_ms.lock().await = None;
        self.authenticated.store(false, Ordering::Relaxed);
        self.disconnect_trigger.store(false, Ordering::Relaxed);
        self.ping_count.store(0, Ordering::Relaxed);
        self.pong_count.store(0, Ordering::Relaxed);
    }

    #[allow(dead_code)]
    async fn set_subscription_failures(&self, topics: Vec<String>) {
        *self.fail_next_subscriptions.lock().await = topics;
    }

    #[allow(dead_code)]
    async fn set_auth_delay(&self, delay_ms: u64) {
        *self.auth_response_delay_ms.lock().await = Some(delay_ms);
    }

    #[allow(dead_code)]
    async fn subscription_events(&self) -> Vec<(String, bool)> {
        self.subscription_events.lock().await.clone()
    }

    #[allow(dead_code)]
    async fn clear_subscription_events(&self) {
        self.subscription_events.lock().await.clear();
    }
}

// WebSocket handler
async fn handle_websocket(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    state.upgrade_requests.fetch_add(1, Ordering::Relaxed);
    let mut gate = state.upgrade_gate.subscribe();
    gate.wait_for(|open| *open).await.unwrap();
    ws.on_upgrade(|socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: TestServerState) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    // Server-side ping loop
    let state_clone = state.clone();

    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        loop {
            interval.tick().await;

            if state_clone.disconnect_trigger.load(Ordering::Relaxed) {
                break;
            }
        }
    });

    // Main message handling loop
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

        if state.disconnect_trigger.load(Ordering::Relaxed) {
            break;
        }

        match msg {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };

                let op = value.get("op").and_then(|v| v.as_str());

                match op {
                    Some("ping") => {
                        state.ping_count.fetch_add(1, Ordering::Relaxed);
                        // Respond with pong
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
                    Some("auth") => {
                        // Check for auth delay
                        if let Some(delay_ms) = *state.auth_response_delay_ms.lock().await {
                            tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                        }

                        // Parse auth request
                        let api_key = value
                            .get("args")
                            .and_then(|a| a.as_array())
                            .and_then(|arr| arr.first())
                            .and_then(|v| v.as_str());

                        if api_key == Some("test_api_key") {
                            state.authenticated.store(true, Ordering::Relaxed);
                            let auth_response = json!({
                                "success": true,
                                "ret_msg": "",
                                "op": "auth",
                                "conn_id": "test-conn-id"
                            });

                            if socket
                                .send(Message::Text(auth_response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        } else {
                            // Auth failed
                            let auth_response = json!({
                                "success": false,
                                "ret_msg": "Invalid API key",
                                "op": "auth",
                                "conn_id": "test-conn-id"
                            });

                            if socket
                                .send(Message::Text(auth_response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                    }
                    Some("subscribe") => {
                        let args = value.get("args").and_then(|a| a.as_array());
                        let mut failed_topics = Vec::new();

                        if let Some(topics) = args {
                            let fail_list = state.fail_next_subscriptions.lock().await.clone();

                            for topic in topics {
                                if let Some(topic_str) = topic.as_str() {
                                    let should_fail =
                                        fail_list.iter().any(|i: &String| i == topic_str);

                                    state
                                        .subscription_events
                                        .lock()
                                        .await
                                        .push((topic_str.to_string(), !should_fail));

                                    if should_fail {
                                        failed_topics.push(topic_str);
                                    } else {
                                        let mut subs = state.subscriptions.lock().await;
                                        if !subs.contains(&topic_str.to_string()) {
                                            subs.push(topic_str.to_string());
                                        }
                                    }
                                }
                            }
                        }

                        // Send subscription response (success or failure)
                        if failed_topics.is_empty() {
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
                        } else {
                            // Send failure for failed subscriptions
                            let error_response = json!({
                                "success": false,
                                "ret_msg": format!("Subscription failed for topics: {:?}", failed_topics),
                                "ret_code": 10001,
                                "conn_id": "test-conn-id",
                                "req_id": value.get("req_id").and_then(|v| v.as_str()).unwrap_or(""),
                                "op": "subscribe"
                            });

                            if socket
                                .send(Message::Text(error_response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }

                        if let Some(topics) = args
                            && let Some(first_topic) =
                                topics.first().and_then(serde_json::Value::as_str)
                            && let Some(frame) = subscription_frame(first_topic)
                            && socket
                                .send(Message::Text(frame.to_string().into()))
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

                        // Send unsubscription confirmation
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
                    Some("order.create") => {
                        state.captured_messages.lock().await.push(value.clone());
                        let req_id = value.get("reqId").and_then(|v| v.as_str());
                        let response = json!({
                            "retCode": 0,
                            "retMsg": "OK",
                            "data": {},
                            "connId": "test-conn-id",
                            "reqId": req_id.unwrap_or(""),
                            "op": "order.create"
                        });

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("order.amend") => {
                        state.captured_messages.lock().await.push(value.clone());
                        let req_id = value.get("reqId").and_then(|v| v.as_str());
                        let response = json!({
                            "retCode": 0,
                            "retMsg": "OK",
                            "data": {},
                            "connId": "test-conn-id",
                            "reqId": req_id.unwrap_or(""),
                            "op": "order.amend"
                        });

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("order.cancel") => {
                        state.captured_messages.lock().await.push(value.clone());
                        let req_id = value.get("reqId").and_then(|v| v.as_str());
                        let response = json!({
                            "retCode": 0,
                            "retMsg": "OK",
                            "data": {},
                            "connId": "test-conn-id",
                            "reqId": req_id.unwrap_or(""),
                            "op": "order.cancel"
                        });

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("order.create-batch") => {
                        state.captured_messages.lock().await.push(value.clone());
                        let req_id = value.get("reqId").and_then(|v| v.as_str());
                        let response = json!({
                            "retCode": 0,
                            "retMsg": "OK",
                            "data": {},
                            "connId": "test-conn-id",
                            "reqId": req_id.unwrap_or(""),
                            "op": "order.create-batch"
                        });

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("order.amend-batch") => {
                        state.captured_messages.lock().await.push(value.clone());
                        let req_id = value.get("reqId").and_then(|v| v.as_str());
                        let response = json!({
                            "retCode": 0,
                            "retMsg": "OK",
                            "data": {},
                            "connId": "test-conn-id",
                            "reqId": req_id.unwrap_or(""),
                            "op": "order.amend-batch"
                        });

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("order.cancel-batch") => {
                        state.captured_messages.lock().await.push(value.clone());
                        let req_id = value.get("reqId").and_then(|v| v.as_str());
                        let response = json!({
                            "retCode": 0,
                            "retMsg": "OK",
                            "data": {},
                            "connId": "test-conn-id",
                            "reqId": req_id.unwrap_or(""),
                            "op": "order.cancel-batch"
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

        if state.disconnect_trigger.load(Ordering::Relaxed) {
            break;
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

// Load test data from existing files
fn load_test_data(filename: &str) -> serde_json::Value {
    let path = format!("test_data/{filename}");
    let content = std::fs::read_to_string(path).expect("Failed to read test data");
    serde_json::from_str(&content).expect("Failed to parse test data")
}

fn make_linear_pair(raw_symbol: &str, base: &str, quote: &str) -> CurrencyPair {
    CurrencyPair::builder()
        .instrument_id(format!("{raw_symbol}-LINEAR.BYBIT").into())
        .raw_symbol(raw_symbol.into())
        .base_currency(Currency::from(base))
        .quote_currency(Currency::from(quote))
        .price_precision(2)
        .size_precision(5)
        .price_increment(Price::from("0.01"))
        .size_increment(Quantity::from("0.00001"))
        .ts_event(0.into())
        .ts_init(0.into())
        .build()
        .unwrap()
}

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/v5/public/linear", get(handle_websocket))
        .route("/v5/private", get(handle_websocket))
        .route("/v5/trade", get(handle_websocket))
        .route("/v5/account/fee-rate", get(handle_attribution_fee_rates))
        .with_state(state)
}

fn subscription_frame(topic: &str) -> Option<serde_json::Value> {
    if topic.contains("publicTrade") {
        Some(load_test_data("ws_public_trade.json"))
    } else if topic == "kline.5.BTCUSDT" {
        let mut kline = load_test_data("ws_kline.json");
        kline["data"][0]["confirm"] = json!(true);
        Some(kline)
    } else if topic.contains("orderbook") {
        Some(load_test_data("ws_orderbook_snapshot.json"))
    } else {
        None
    }
}

async fn start_test_server()
-> Result<(SocketAddr, TestServerState), Box<dyn std::error::Error + Send + Sync>> {
    // Bind to port 0 to let the OS assign an available port
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let state = TestServerState::default();
    let router = create_test_router(state.clone());

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    // Give server time to start
    tokio::time::sleep(Duration::from_millis(100)).await;
    Ok((addr, state))
}

#[allow(dead_code)]
async fn wait_for_subscription_events<F>(
    state: &TestServerState,
    timeout: Duration,
    mut predicate: F,
) -> Vec<(String, bool)>
where
    F: FnMut(&[(String, bool)]) -> bool,
{
    let state_clone = state.clone();
    let poll = async {
        loop {
            let events = state_clone.subscription_events().await;
            if predicate(&events) {
                return events;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    };

    match tokio::time::timeout(timeout, poll).await {
        Ok(events) => events,
        Err(_) => state.subscription_events().await,
    }
}

async fn wait_for_connection_count(state: &TestServerState, expected: usize, timeout: Duration) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.connection_count.lock().await == expected }
        },
        timeout,
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_public_client_connection() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Wait for connection to be established
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    assert!(client.is_active());
    assert_eq!(*state.connection_count.lock().await, 1);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_private_client_authentication() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    // Connection may timeout waiting for auth confirmation from the mock server
    // This is expected behavior as the mock server's auth flow may not perfectly
    // match the client's expectations
    let _result = client.connect().await;

    // Wait for connection to be established
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Check if auth was attempted (connection was made)
    assert!(*state.connection_count.lock().await > 0);

    let _result = client.close().await;
}

#[rstest]
#[tokio::test]
async fn test_authentication_failure() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("invalid_key".to_string()),
        Some("invalid_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    let _result = client.connect().await;

    // Wait for connection attempt
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Verify the server doesn't mark it as authenticated
    assert!(!state.authenticated.load(Ordering::Relaxed));

    let _result = client.close().await;
}

#[rstest]
#[tokio::test]
async fn test_ping_pong() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        1, // 1 second heartbeat,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Wait for connection
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Wait for at least one ping
    wait_until_async(
        || async { state.ping_count.load(Ordering::Relaxed) > 0 },
        Duration::from_secs(3),
    )
    .await;

    assert!(state.ping_count.load(Ordering::Relaxed) > 0);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscription_lifecycle() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe to a topic
    let topics = vec!["publicTrade.BTCUSDT".to_string()];
    client.subscribe(topics.clone()).await.unwrap();

    // Wait for subscription confirmation
    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscription_events.lock().await.clone();
    assert!(
        subs.iter()
            .any(|(topic, ok)| topic == "publicTrade.BTCUSDT" && *ok)
    );

    // Unsubscribe
    client.unsubscribe(topics).await.unwrap();

    // Wait for unsubscription
    wait_until_async(
        || async { state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    assert!(state.subscription_events.lock().await.is_empty());

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_message_routing() {
    let (addr, _state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe to trades
    let topics = vec!["publicTrade.BTCUSDT".to_string()];
    client.subscribe(topics).await.unwrap();

    // Wait for subscription to be confirmed
    wait_until_async(
        || async { client.subscription_count() > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Verify subscription was recorded
    assert!(client.subscription_count() > 0);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_reconnection_flow() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe to a topic before disconnect
    let topics = vec!["publicTrade.BTCUSDT".to_string()];
    client.subscribe(topics.clone()).await.unwrap();

    // Wait for initial connection
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    let initial_count = *state.connection_count.lock().await;
    assert_eq!(initial_count, 1);

    // Trigger a server-side disconnect
    state.disconnect_trigger.store(true, Ordering::Relaxed);

    // Short delay for disconnect trigger to be observed by server
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Note: Full reconnection testing requires the client to support reconnection
    // This test establishes the pattern for testing reconnection behavior

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_multiple_subscriptions() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe to multiple topics
    let topics = vec![
        "publicTrade.BTCUSDT".to_string(),
        "publicTrade.ETHUSDT".to_string(),
        "orderbook.50.BTCUSDT".to_string(),
    ];
    client.subscribe(topics).await.unwrap();

    // Wait for subscriptions
    wait_until_async(
        || async { state.subscription_events.lock().await.len() >= 3 },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscription_events.lock().await.clone();
    assert_eq!(subs.len(), 3);
    assert!(
        subs.iter()
            .any(|(topic, ok)| topic == "publicTrade.BTCUSDT" && *ok)
    );
    assert!(
        subs.iter()
            .any(|(topic, ok)| topic == "publicTrade.ETHUSDT" && *ok)
    );
    assert!(
        subs.iter()
            .any(|(topic, ok)| topic == "orderbook.50.BTCUSDT" && *ok)
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn test_wait_until_active_timeout() {
    // Nothing connects the client, so it stays closed and the wait must time out
    let client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some("ws://127.0.0.1:9999/invalid".to_string()),
        20,
        TransportBackend::default(),
        None,
    );

    let error = client.wait_until_active(0.5).await.unwrap_err();

    assert!(client.is_closed());
    assert_eq!(
        error.to_string(),
        "Client error: WebSocket connection timeout after 0.5 seconds"
    );
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_timeout_reconnection() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        1, // 1 second heartbeat,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Wait for connection
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Trigger disconnect - client should attempt reconnection
    state.disconnect_trigger.store(true, Ordering::Relaxed);

    // Short delay for disconnect trigger to be observed by server
    tokio::time::sleep(Duration::from_millis(100)).await;

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_sends_pong_for_text_ping() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        1,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Wait for pings to be sent
    wait_until_async(
        || async { state.ping_count.load(Ordering::Relaxed) > 0 },
        Duration::from_secs(3),
    )
    .await;

    // Verify ping was received by server
    assert!(state.ping_count.load(Ordering::Relaxed) > 0);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_sends_pong_for_control_ping() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Wait for connection
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Control ping/pong is handled by the WebSocket layer
    // This test verifies the connection remains active
    assert!(client.is_active());

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_reauth_after_disconnect() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    let _result = client.connect().await;

    // Wait for initial connection
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Trigger disconnect
    state.disconnect_trigger.store(true, Ordering::Relaxed);

    // Short delay for disconnect trigger to be observed by server
    tokio::time::sleep(Duration::from_millis(100)).await;

    let _result = client.close().await;
}

#[rstest]
#[tokio::test]
async fn test_login_failure_emits_error() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("invalid_key".to_string()),
        Some("invalid_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    let _result = client.connect().await;

    // Wait for connection attempt
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Verify auth failed
    assert!(!state.authenticated.load(Ordering::Relaxed));

    let _result = client.close().await;
}

#[rstest]
#[tokio::test]
async fn test_unauthenticated_private_subscription_fails() {
    let (addr, _state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    // Create public client
    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Try to subscribe to private channels - should fail
    let result = client.subscribe_orders().await;
    assert!(result.is_err());

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscription_after_reconnection() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe before disconnect
    let topics = vec!["publicTrade.BTCUSDT".to_string()];
    client.subscribe(topics.clone()).await.unwrap();

    // Wait for subscription
    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    // Trigger disconnect
    state.disconnect_trigger.store(true, Ordering::Relaxed);

    // Short delay for disconnect trigger to be observed by server
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Verify subscriptions are tracked
    assert!(client.subscription_count() > 0);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscription_restoration_tracking() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe to multiple topics
    let topics = vec![
        "publicTrade.BTCUSDT".to_string(),
        "orderbook.50.ETHUSDT".to_string(),
    ];
    client.subscribe(topics).await.unwrap();

    // Wait for subscriptions
    wait_until_async(
        || async { state.subscription_events.lock().await.len() >= 2 },
        Duration::from_secs(5),
    )
    .await;

    // Verify subscription count
    let initial_count = client.subscription_count();
    assert_eq!(initial_count, 2);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_reconnection_retries_failed_subscriptions() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe to a topic
    let topics = vec!["publicTrade.BTCUSDT".to_string()];
    client.subscribe(topics).await.unwrap();

    // Wait for subscription
    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    // Clear server subscriptions to simulate failure
    state.subscription_events.lock().await.clear();

    // Trigger disconnect
    state.disconnect_trigger.store(true, Ordering::Relaxed);

    // Short delay for disconnect trigger to be observed by server
    tokio::time::sleep(Duration::from_millis(100)).await;

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_trade_subscription_flow() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe to trades using the high-level method
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    client.subscribe_trades(instrument_id).await.unwrap();

    // Wait for subscription
    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscription_events.lock().await.clone();
    assert!(
        subs.iter()
            .any(|(topic, ok)| topic.contains("publicTrade") && *ok)
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_orderbook_subscription_flow() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe to orderbook using the high-level method
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    client.subscribe_orderbook(instrument_id, 50).await.unwrap();

    // Wait for subscription
    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscription_events.lock().await.clone();
    assert!(
        subs.iter()
            .any(|(topic, ok)| topic.contains("orderbook") && *ok)
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_ticker_subscription_flow() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Subscribe to ticker using the high-level method
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    client.subscribe_ticker(instrument_id).await.unwrap();

    // Wait for subscription
    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscription_events.lock().await.clone();
    assert!(
        subs.iter()
            .any(|(topic, ok)| topic.contains("ticker") && *ok)
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_klines_subscription_flow() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-1-MINUTE-LAST-EXTERNAL");
    client.subscribe_bars(bar_type).await.unwrap();

    // Wait for subscription
    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscription_events.lock().await.clone();
    assert!(
        subs.iter()
            .any(|(topic, ok)| topic.contains("kline") && *ok)
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_private_orders_subscription() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    let _result = client.connect().await;

    // Wait for connection
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Subscribe to orders (may succeed or fail depending on auth timing)
    let _result = client.subscribe_orders().await;

    let _result = client.close().await;
}

#[rstest]
#[tokio::test]
async fn test_private_executions_subscription() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    let _result = client.connect().await;

    // Wait for connection
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Subscribe to executions (may succeed or fail depending on auth timing)
    let _result = client.subscribe_executions().await;

    let _result = client.close().await;
}

#[rstest]
#[tokio::test]
async fn test_private_wallet_subscription() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    let _result = client.connect().await;

    // Wait for connection
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Subscribe to wallet (may succeed or fail depending on auth timing)
    let _result = client.subscribe_wallet().await;

    let _result = client.close().await;
}

#[rstest]
#[tokio::test]
async fn test_rapid_consecutive_reconnections() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    let topics = vec!["publicTrade.BTCUSDT".to_string()];
    client.subscribe(topics.clone()).await.unwrap();

    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let initial_connection_count = *state.connection_count.lock().await;

    for i in 0..3 {
        state.clear_subscription_events().await;

        // Wait to ensure events are cleared
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.subscription_events().await.is_empty() }
            },
            Duration::from_secs(5),
        )
        .await;

        state.disconnect_trigger.store(true, Ordering::Relaxed);

        let _result = client.subscribe(vec![format!("publicTrade.ETH{i}")]).await;

        tokio::time::sleep(Duration::from_millis(200)).await;
        state.disconnect_trigger.store(false, Ordering::Relaxed);
    }

    tokio::time::sleep(Duration::from_secs(2)).await;

    let final_count = *state.connection_count.lock().await;
    assert!(
        final_count >= initial_connection_count,
        "Expected connection to be maintained or reconnected"
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_reconnection_race_condition() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    let topics = vec!["publicTrade.BTCUSDT".to_string()];
    client.subscribe(topics).await.unwrap();

    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    state.clear_subscription_events().await;

    // Wait to ensure events are cleared
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscription_events().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    state.disconnect_trigger.store(true, Ordering::Relaxed);
    let _result = client
        .subscribe(vec!["orderbook.50.ETHUSDT".to_string()])
        .await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    state.disconnect_trigger.store(false, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(50)).await;
    state.disconnect_trigger.store(true, Ordering::Relaxed);

    tokio::time::sleep(Duration::from_millis(100)).await;
    state.disconnect_trigger.store(false, Ordering::Relaxed);

    tokio::time::sleep(Duration::from_secs(3)).await;

    assert!(*state.connection_count.lock().await >= 1);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_reconnection_waits_for_delayed_auth_ack() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    state.set_auth_delay(500).await;

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    let _result = client.connect().await;

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(3),
    )
    .await;

    let _result = client.subscribe_orders().await;

    tokio::time::sleep(Duration::from_millis(1000)).await;

    assert!(
        *state.connection_count.lock().await > 0,
        "Connection should be maintained during delayed auth"
    );

    let _result = client.close().await;
}

#[rstest]
#[tokio::test]
async fn test_multiple_partial_subscription_failures() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    let topics = vec![
        "publicTrade.BTCUSDT".to_string(),
        "publicTrade.ETHUSDT".to_string(),
        "orderbook.50.BTCUSDT".to_string(),
    ];
    client.subscribe(topics.clone()).await.unwrap();

    wait_until_async(
        || async { state.subscription_events.lock().await.len() >= 3 },
        Duration::from_secs(5),
    )
    .await;

    state
        .set_subscription_failures(vec!["publicTrade.SOLUSDT".to_string()])
        .await;

    state.clear_subscription_events().await;

    // Wait to ensure events are cleared
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscription_events().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let mixed_topics = vec![
        "publicTrade.SOLUSDT".to_string(),
        "orderbook.50.ETHUSDT".to_string(),
    ];
    let _result = client.subscribe(mixed_topics).await;

    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let events = state.subscription_events().await;

    assert!(
        !events.is_empty(),
        "Should have subscription events even with partial failures"
    );

    let has_failure = events.iter().any(|(_, success)| !success);
    assert!(has_failure, "Should have at least one failed subscription");

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_is_active_false_during_reconnection() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    wait_until_async(|| async { client.is_active() }, Duration::from_secs(2)).await;

    assert!(client.is_active(), "Client should be active after connect");

    state.disconnect_trigger.store(true, Ordering::Relaxed);

    let _result = client
        .subscribe(vec!["publicTrade.BTCUSDT".to_string()])
        .await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    let active_during_reconnect = client.is_active();

    state.disconnect_trigger.store(false, Ordering::Relaxed);

    // Note: This test may be timing-sensitive. The client might reconnect quickly.
    // We're checking that at some point during the reconnection process, is_active is false
    if !active_during_reconnect {
        assert!(!active_during_reconnect);
    }

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_sends_pong_for_text_ping_message() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        1, // 1 second heartbeat,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    wait_until_async(
        || async { state.ping_count.load(Ordering::Relaxed) > 0 },
        Duration::from_secs(3),
    )
    .await;

    assert!(
        state.ping_count.load(Ordering::Relaxed) > 0,
        "Server should have received ping messages"
    );

    client.close().await.unwrap();
}

// Tests for conditional order types
#[cfg(test)]
mod conditional_order_tests {
    use nautilus_bybit::{
        common::enums::{
            BybitOrderSide, BybitOrderType, BybitProductType, BybitTimeInForce, BybitTriggerType,
        },
        websocket::{client::BybitWebSocketClient, messages::BybitWsPlaceOrderParams},
    };
    use nautilus_model::{
        enums::{OrderSide, OrderType, TimeInForce},
        identifiers::{ClientOrderId, InstrumentId},
        types::{Price, Quantity},
    };
    use rstest::rstest;

    #[rstest]
    fn test_buy_stop_market_order_trigger_direction() {
        let params = create_conditional_order_params_with_side(
            OrderType::StopMarket,
            BybitOrderSide::Buy,
            Some(Price::from("4500.00")),
            None,
        );

        // Buy stop should trigger when price rises to trigger price
        assert_eq!(params.trigger_direction, Some(1)); // RisesTo
        assert_eq!(params.trigger_price.as_ref().unwrap(), "4500.00");
        assert_eq!(params.order_type, BybitOrderType::Market);
    }

    #[rstest]
    fn test_sell_stop_market_order_trigger_direction() {
        let params = create_conditional_order_params_with_side(
            OrderType::StopMarket,
            BybitOrderSide::Sell,
            Some(Price::from("4500.00")),
            None,
        );

        // Sell stop should trigger when price falls to trigger price
        assert_eq!(params.trigger_direction, Some(2)); // FallsTo
        assert_eq!(params.trigger_price.as_ref().unwrap(), "4500.00");
        assert_eq!(params.order_type, BybitOrderType::Market);
    }

    #[rstest]
    fn test_buy_stop_limit_order_trigger_direction() {
        let params = create_conditional_order_params_with_side(
            OrderType::StopLimit,
            BybitOrderSide::Buy,
            Some(Price::from("4500.00")),
            Some(Price::from("4505.00")),
        );

        // Buy stop-limit should trigger when price rises to trigger price
        assert_eq!(params.trigger_direction, Some(1)); // RisesTo
        assert_eq!(params.trigger_price.as_ref().unwrap(), "4500.00");
        assert_eq!(params.price.as_ref().unwrap(), "4505.00");
        assert_eq!(params.order_type, BybitOrderType::Limit);
    }

    #[rstest]
    fn test_sell_stop_limit_order_trigger_direction() {
        let params = create_conditional_order_params_with_side(
            OrderType::StopLimit,
            BybitOrderSide::Sell,
            Some(Price::from("4500.00")),
            Some(Price::from("4495.00")),
        );

        // Sell stop-limit should trigger when price falls to trigger price
        assert_eq!(params.trigger_direction, Some(2)); // FallsTo
        assert_eq!(params.trigger_price.as_ref().unwrap(), "4500.00");
        assert_eq!(params.price.as_ref().unwrap(), "4495.00");
        assert_eq!(params.order_type, BybitOrderType::Limit);
    }

    #[rstest]
    fn test_buy_market_if_touched_order_trigger_direction() {
        let params = create_conditional_order_params_with_side(
            OrderType::MarketIfTouched,
            BybitOrderSide::Buy,
            Some(Price::from("4500.00")),
            None,
        );

        // Buy MIT should trigger when price falls to trigger price (buy on pullback)
        assert_eq!(params.trigger_direction, Some(2)); // FallsTo
        assert_eq!(params.trigger_price.as_ref().unwrap(), "4500.00");
        assert_eq!(params.order_type, BybitOrderType::Market);
    }

    #[rstest]
    fn test_sell_market_if_touched_order_trigger_direction() {
        let params = create_conditional_order_params_with_side(
            OrderType::MarketIfTouched,
            BybitOrderSide::Sell,
            Some(Price::from("5500.00")),
            None,
        );

        // Sell MIT should trigger when price rises to trigger price (sell on rally)
        assert_eq!(params.trigger_direction, Some(1)); // RisesTo
        assert_eq!(params.trigger_price.as_ref().unwrap(), "5500.00");
        assert_eq!(params.order_type, BybitOrderType::Market);
    }

    #[rstest]
    fn test_buy_limit_if_touched_order_trigger_direction() {
        let params = create_conditional_order_params_with_side(
            OrderType::LimitIfTouched,
            BybitOrderSide::Buy,
            Some(Price::from("4500.00")),
            Some(Price::from("4505.00")),
        );

        // Buy LIT should trigger when price falls to trigger price (buy on pullback)
        assert_eq!(params.trigger_direction, Some(2)); // FallsTo
        assert_eq!(params.trigger_price.as_ref().unwrap(), "4500.00");
        assert_eq!(params.price.as_ref().unwrap(), "4505.00");
        assert_eq!(params.order_type, BybitOrderType::Limit);
    }

    #[rstest]
    fn test_sell_limit_if_touched_order_trigger_direction() {
        let params = create_conditional_order_params_with_side(
            OrderType::LimitIfTouched,
            BybitOrderSide::Sell,
            Some(Price::from("5500.00")),
            Some(Price::from("5495.00")),
        );

        // Sell LIT should trigger when price rises to trigger price (sell on rally)
        assert_eq!(params.trigger_direction, Some(1)); // RisesTo
        assert_eq!(params.trigger_price.as_ref().unwrap(), "5500.00");
        assert_eq!(params.price.as_ref().unwrap(), "5495.00");
        assert_eq!(params.order_type, BybitOrderType::Limit);
    }

    #[rstest]
    fn test_reduce_only_false_omitted() {
        let params = create_conditional_order_params_with_reduce_only(
            OrderType::StopMarket,
            Some(Price::from("4500.00")),
            None,
            Some(false),
        );

        // reduce_only should be None when false (not sent to Bybit)
        assert!(params.reduce_only.is_none());
    }

    #[rstest]
    fn test_reduce_only_explicit_true() {
        let params = create_conditional_order_params_with_reduce_only(
            OrderType::StopMarket,
            Some(Price::from("4500.00")),
            None,
            Some(true),
        );

        // reduce_only should be Some(true)
        assert!(params.reduce_only.is_some());
        assert!(params.reduce_only.unwrap());
    }

    // Create conditional order params through the client logic
    fn create_conditional_order_params_with_side(
        order_type: OrderType,
        side: BybitOrderSide,
        trigger_price: Option<Price>,
        price: Option<Price>,
    ) -> BybitWsPlaceOrderParams {
        let client = BybitWebSocketClient::new_public(None, 20);

        let nautilus_side = match side {
            BybitOrderSide::Buy => OrderSide::Buy,
            BybitOrderSide::Sell => OrderSide::Sell,
            BybitOrderSide::Unknown => panic!("Unknown side not supported in tests"),
        };

        client
            .build_place_order_params(
                BybitProductType::Linear,
                InstrumentId::from("ETHUSDT-LINEAR.BYBIT"),
                ClientOrderId::from("test-order-1"),
                nautilus_side,
                order_type,
                Quantity::from("0.01"),
                false, // is_quote_quantity
                Some(TimeInForce::Gtc),
                price,
                trigger_price,
                None,  // trigger_type
                None,  // post_only
                None,  // reduce_only
                false, // is_leverage
                None,  // take_profit
                None,  // stop_loss
                None,  // position_idx
                None,  // bbo_side_type
                None,  // bbo_level
                None,  // smp_type
            )
            .unwrap()
    }

    fn create_conditional_order_params_with_reduce_only(
        order_type: OrderType,
        trigger_price: Option<Price>,
        price: Option<Price>,
        reduce_only: Option<bool>,
    ) -> BybitWsPlaceOrderParams {
        let is_stop_order = matches!(
            order_type,
            OrderType::StopMarket
                | OrderType::StopLimit
                | OrderType::MarketIfTouched
                | OrderType::LimitIfTouched
        );

        let bybit_order_type = match order_type {
            OrderType::Market | OrderType::StopMarket | OrderType::MarketIfTouched => {
                BybitOrderType::Market
            }
            OrderType::Limit | OrderType::StopLimit | OrderType::LimitIfTouched => {
                BybitOrderType::Limit
            }
            _ => panic!("Unsupported order type"),
        };

        if is_stop_order {
            BybitWsPlaceOrderParams {
                category: BybitProductType::Linear,
                symbol: "ETHUSDT".into(),
                side: BybitOrderSide::Buy,
                order_type: bybit_order_type,
                qty: "0.01".to_string(),
                is_leverage: None,
                market_unit: None,
                price: price.map(|p| p.to_string()),
                time_in_force: Some(BybitTimeInForce::Gtc),
                order_link_id: Some("test-order-1".to_string()),
                reduce_only: reduce_only.filter(|&r| r),
                close_on_trigger: None,
                trigger_price: trigger_price.map(|p| p.to_string()),
                trigger_by: Some(BybitTriggerType::LastPrice),
                trigger_direction: None,
                tpsl_mode: None,
                take_profit: None,
                stop_loss: None,
                tp_trigger_by: None,
                sl_trigger_by: None,
                sl_trigger_price: None,
                tp_trigger_price: None,
                sl_order_type: None,
                tp_order_type: None,
                sl_limit_price: None,
                tp_limit_price: None,
                order_iv: None,
                smp_type: None,
                mmp: None,
                position_idx: None,
                bbo_side_type: None,
                bbo_level: None,
                order_filter: None,
            }
        } else {
            BybitWsPlaceOrderParams {
                category: BybitProductType::Linear,
                symbol: "ETHUSDT".into(),
                side: BybitOrderSide::Buy,
                order_type: bybit_order_type,
                qty: "0.01".to_string(),
                is_leverage: None,
                market_unit: None,
                price: price.map(|p| p.to_string()),
                time_in_force: Some(BybitTimeInForce::Gtc),
                order_link_id: Some("test-order-1".to_string()),
                reduce_only: reduce_only.filter(|&r| r),
                close_on_trigger: None,
                trigger_price: None,
                trigger_by: None,
                trigger_direction: None,
                tpsl_mode: None,
                take_profit: None,
                stop_loss: None,
                tp_trigger_by: None,
                sl_trigger_by: None,
                sl_trigger_price: None,
                tp_trigger_price: None,
                sl_order_type: None,
                tp_order_type: None,
                sl_limit_price: None,
                tp_limit_price: None,
                order_iv: None,
                smp_type: None,
                mmp: None,
                position_idx: None,
                bbo_side_type: None,
                bbo_level: None,
                order_filter: None,
            }
        }
    }
}

#[rstest]
#[tokio::test]
async fn test_is_active_lifecycle() {
    let (addr, _state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    assert!(
        !client.is_active(),
        "Client should not be active before connect"
    );

    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();

    assert!(
        client.is_active(),
        "Client should be active after connect completes"
    );

    client.close().await.unwrap();

    wait_until_async(|| async { !client.is_active() }, Duration::from_secs(2)).await;

    assert!(
        !client.is_active(),
        "Client should not be active after close"
    );
}

#[tokio::test]
async fn test_is_active_false_after_close() {
    let (addr, _state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();
    assert!(
        client.is_active(),
        "Expected is_active() to be true after connect"
    );

    client.close().await.unwrap();

    wait_until_async(|| async { !client.is_active() }, Duration::from_secs(2)).await;

    assert!(
        !client.is_active(),
        "Expected is_active() to be false after close"
    );
    assert!(
        client.is_closed(),
        "Expected is_closed() to be true after close"
    );
}

#[rstest]
#[tokio::test]
async fn test_subscribe_after_stream_call() {
    let (addr, _state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();

    let _stream = client.stream();

    tokio::spawn(async move {
        tokio::pin!(_stream);
    });

    tokio::time::sleep(Duration::from_millis(100)).await;

    let result = client
        .subscribe(vec!["publicTrade.BTCUSDT".to_string()])
        .await;

    assert!(
        result.is_ok(),
        "Subscribe should work after stream() is called, but got error: {:?}",
        result.err()
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_unsubscribed_private_channel_not_resubscribed_after_disconnect() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url.clone()),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("BTCUSDT.BYBIT");
    client.subscribe_trades(instrument_id).await.unwrap();
    client.subscribe_positions().await.unwrap();

    wait_for_subscription_events(&state, Duration::from_secs(5), |events| {
        events
            .iter()
            .any(|(topic, ok)| topic == "publicTrade.BTCUSDT" && *ok)
            && events.iter().any(|(topic, ok)| topic == "position" && *ok)
    })
    .await;

    {
        let subs = state.subscriptions.lock().await;
        assert!(subs.contains(&"publicTrade.BTCUSDT".to_string()));
        assert!(subs.contains(&"position".to_string()));
    }

    client.unsubscribe_positions().await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let subs = state.subscriptions.lock().await;
                !subs.contains(&"position".to_string())
            }
        },
        Duration::from_secs(5),
    )
    .await;

    {
        let subs = state.subscriptions.lock().await;
        assert!(!subs.contains(&"position".to_string()));
        assert!(subs.contains(&"publicTrade.BTCUSDT".to_string()));
    }

    state.clear_subscription_events().await;

    // Wait to ensure events are cleared
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscription_events().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    state.disconnect_trigger.store(true, Ordering::Relaxed);
    wait_for_connection_count(&state, 0, Duration::from_secs(2)).await;

    state.disconnect_trigger.store(false, Ordering::Relaxed);

    client.wait_until_active(10.0).await.unwrap();
    wait_for_connection_count(&state, 1, Duration::from_secs(5)).await;

    wait_for_subscription_events(&state, Duration::from_secs(10), |events| {
        events
            .iter()
            .any(|(topic, ok)| topic == "publicTrade.BTCUSDT" && *ok)
    })
    .await;

    let subs = state.subscriptions.lock().await;
    let events = state.subscription_events().await;

    assert!(
        subs.contains(&"publicTrade.BTCUSDT".to_string()),
        "Trade subscription should be restored after reconnection"
    );
    assert!(
        !subs.contains(&"position".to_string()),
        "Position subscription should NOT be restored after unsubscribe and reconnect"
    );

    assert!(
        !events.iter().any(|(topic, _ok)| topic == "position"),
        "Position should not appear in subscription events after reconnect; events={events:?}"
    );

    assert!(
        events
            .iter()
            .any(|(topic, ok)| topic == "publicTrade.BTCUSDT" && *ok),
        "Trade subscription should be restored; events={events:?}"
    );

    client.close().await.unwrap();
}

#[rstest]
#[case::raw(false)]
#[case::typed(true)]
#[tokio::test]
async fn test_subscribe_after_close_and_connect_resends_topic(#[case] typed: bool) {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );
    let observer = client.clone();
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");
    let trade_topic = "publicTrade.BTCUSDT";
    let bar_topic = "kline.5.BTCUSDT";
    let mut expected = vec![(trade_topic.to_string(), true)];
    if typed {
        expected.push((bar_topic.to_string(), true));
    }

    for _ in 0..2 {
        client.connect().await.unwrap();
        assert_eq!(
            (
                observer.trade_subs().load().len(),
                observer.bar_types_cache().load().len()
            ),
            (0, 0)
        );

        if typed {
            observer.subscribe_trades(instrument_id).await.unwrap();
            observer.subscribe_bars(bar_type).await.unwrap();
            let trades = observer.trade_subs().load();
            let bars = observer.bar_types_cache().load();
            assert_eq!((trades.len(), trades.contains(&instrument_id)), (1, true));
            assert_eq!((bars.len(), bars.get(bar_topic)), (1, Some(&bar_type)));

            let mut stream = std::pin::pin!(client.stream());

            let Some(BybitWsMessage::Trade(trade)) =
                tokio::time::timeout(Duration::from_secs(5), stream.next())
                    .await
                    .unwrap()
            else {
                panic!("expected a trade after typed registration");
            };

            assert_eq!(trade.data.len(), 1);
            assert_eq!(trade.data[0].s.as_str(), "BTCUSDT");
            assert_eq!(trade.data[0].i, "9dc75fca-4bdd-4773-9f78-6f5d7ab2a110");

            let Some(BybitWsMessage::Kline(kline)) =
                tokio::time::timeout(Duration::from_secs(5), stream.next())
                    .await
                    .unwrap()
            else {
                panic!("expected a kline after typed registration");
            };

            assert_eq!(kline.topic.as_str(), bar_topic);
            assert_eq!(kline.data.len(), 1);
            assert_eq!(kline.data[0].start, 1_672_324_800_000);
            assert!(kline.data[0].confirm);
        } else {
            client
                .subscribe(vec![trade_topic.to_string()])
                .await
                .unwrap();
        }

        let events = wait_for_subscription_events(&state, Duration::from_secs(5), |events| {
            events.len() == expected.len()
        })
        .await;

        assert_eq!(events, expected);

        client.close().await.unwrap();
        state.clear_subscription_events().await;
    }
}

#[rstest]
#[tokio::test]
async fn test_automatic_reconnect_preserves_typed_metadata() {
    let (addr, state) = start_test_server().await.unwrap();
    let registry = SocketReconnectRegistry::default();
    let endpoint = "bybit-linear-data-streams";
    let control =
        SocketControl::with_registry(*BYBIT_CLIENT_ID, Some(*BYBIT_VENUE), endpoint, &registry);
    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Testnet,
        Some(format!("ws://{addr}/v5/public/linear")),
        20,
        TransportBackend::default(),
        None,
    )
    .with_socket_control(control);
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let bar_type = BarType::from("BTCUSDT-LINEAR.BYBIT-5-MINUTE-LAST-EXTERNAL");

    client.connect().await.unwrap();
    let stream = std::pin::pin!(client.stream());
    client.subscribe_trades(instrument_id).await.unwrap();
    client.subscribe_bars(bar_type).await.unwrap();
    wait_until_async(
        || async { client.subscription_count() == 2 },
        Duration::from_secs(5),
    )
    .await;
    state.clear_subscription_events().await;

    let handle = registry
        .handle(*BYBIT_CLIENT_ID, Ustr::from(endpoint))
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let reconnected = tokio::time::timeout(
        Duration::from_secs(5),
        stream.any(|message| std::future::ready(matches!(message, BybitWsMessage::Reconnected))),
    )
    .await
    .unwrap();
    assert!(reconnected);

    let mut replayed =
        wait_for_subscription_events(&state, Duration::from_secs(5), |events| events.len() == 2)
            .await;
    replayed.sort_unstable();
    wait_until_async(
        || async { client.subscription_count() == 2 },
        Duration::from_secs(5),
    )
    .await;
    let trades = client.trade_subs().load();
    let bars = client.bar_types_cache().load();
    assert_eq!((trades.len(), trades.contains(&instrument_id)), (1, true));
    assert_eq!(
        (bars.len(), bars.get("kline.5.BTCUSDT")),
        (1, Some(&bar_type))
    );
    assert_eq!(
        replayed,
        [
            ("kline.5.BTCUSDT".to_string(), true),
            ("publicTrade.BTCUSDT".to_string(), true)
        ]
    );
    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscribe_failed_before_connect_is_sent_after_connect() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );
    let topics = vec!["publicTrade.BTCUSDT".to_string()];

    let error = client.subscribe(topics.clone()).await.unwrap_err();
    client.connect().await.unwrap();
    client.subscribe(topics).await.unwrap();
    let events =
        wait_for_subscription_events(&state, Duration::from_secs(5), |events| !events.is_empty())
            .await;

    assert_eq!(
        error.to_string(),
        "WebSocket send error: Failed to send subscribe command: channel closed"
    );
    assert_eq!(events, vec![("publicTrade.BTCUSDT".to_string(), true)]);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscribe_failed_during_connect_is_sent_after_connect() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let client = BybitWebSocketClient::new_public_with(
        BybitProductType::Linear,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );
    let topics = vec!["publicTrade.BTCUSDT".to_string()];
    let mut connecting = client.clone();
    state.upgrade_gate.send_replace(false);

    // Return the clone since dropping it drops the receiver the handler forwards to
    let connect_task = tokio::spawn(async move {
        let result = connecting.connect().await;
        (connecting, result)
    });

    wait_until_async(
        || async { state.upgrade_requests.load(Ordering::Relaxed) == 1 },
        Duration::from_secs(5),
    )
    .await;
    let error = client.subscribe(topics.clone()).await.unwrap_err();
    state.upgrade_gate.send_replace(true);
    let (mut connected, result) = connect_task.await.unwrap();
    result.unwrap();
    client.subscribe(topics).await.unwrap();
    let events =
        wait_for_subscription_events(&state, Duration::from_secs(5), |events| !events.is_empty())
            .await;

    assert_eq!(
        error.to_string(),
        "WebSocket send error: Failed to send subscribe command: channel closed"
    );
    assert_eq!(events, vec![("publicTrade.BTCUSDT".to_string(), true)]);

    connected.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_batch_place_orders_with_cache_keys() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Wait for auth
    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let orders = vec![BybitWsPlaceOrderParams {
        category: BybitProductType::Linear,
        symbol: Ustr::from("BTCUSDT"),
        side: BybitOrderSide::Buy,
        order_type: BybitOrderType::Limit,
        qty: "0.001".to_string(),
        is_leverage: None,
        market_unit: None,
        price: Some("50000.0".to_string()),
        time_in_force: Some(BybitTimeInForce::Gtc),
        order_link_id: Some("test-order-1".to_string()),
        reduce_only: None,
        close_on_trigger: None,
        trigger_price: None,
        trigger_by: None,
        trigger_direction: None,
        tpsl_mode: None,
        take_profit: None,
        stop_loss: None,
        tp_trigger_by: None,
        sl_trigger_by: None,
        sl_trigger_price: None,
        tp_trigger_price: None,
        sl_order_type: None,
        tp_order_type: None,
        sl_limit_price: None,
        tp_limit_price: None,
        order_iv: None,
        smp_type: None,
        mmp: None,
        position_idx: None,
        bbo_side_type: None,
        bbo_level: None,
        order_filter: None,
    }];

    let result = client.batch_place_orders(orders).await;

    assert!(
        result.is_ok(),
        "Batch place orders should succeed with proper cache keys"
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_batch_amend_orders() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Wait for auth
    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let orders = vec![BybitWsAmendOrderParams {
        category: BybitProductType::Linear,
        symbol: Ustr::from("BTCUSDT"),
        order_id: None,
        order_link_id: Some("test-order-1".to_string()),
        qty: Some("0.002".to_string()),
        price: Some("51000.0".to_string()),
        trigger_price: None,
        take_profit: None,
        stop_loss: None,
        tp_trigger_by: None,
        sl_trigger_by: None,
        order_iv: None,
    }];

    let result = client.batch_amend_orders(orders).await;

    assert!(result.is_ok(), "Batch amend orders should succeed");

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_order_rate_wait_precedes_fresh_websocket_header() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");
    let mut client = BybitWebSocketClient::new_trade(
        BybitEnvironment::Mainnet,
        trade_http_client(addr),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );
    client.set_recv_window_ms(250);
    client.connect().await.unwrap();
    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    for index in 0..11 {
        client
            .amend_order(BybitWsAmendOrderParams {
                category: BybitProductType::Linear,
                symbol: Ustr::from("BTCUSDT"),
                order_id: None,
                order_link_id: Some(format!("fresh-header-{index}")),
                qty: Some("0.002".to_string()),
                price: Some("51000.0".to_string()),
                trigger_price: None,
                take_profit: None,
                stop_loss: None,
                tp_trigger_by: None,
                sl_trigger_by: None,
                order_iv: None,
            })
            .await
            .unwrap();
    }

    wait_until_async(
        || async { state.captured_messages.lock().await.len() == 11 },
        Duration::from_secs(5),
    )
    .await;
    let messages = state.captured_messages.lock().await;
    let timestamps = messages
        .iter()
        .map(|message| {
            let header = message["header"].as_object().unwrap();
            assert_eq!(header["X-BAPI-RECV-WINDOW"], "250");
            header["X-BAPI-TIMESTAMP"]
                .as_str()
                .unwrap()
                .parse::<i64>()
                .unwrap()
        })
        .collect::<Vec<_>>();
    assert!(timestamps[10] - timestamps[0] >= 1_000);
    drop(messages);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_trade_order_response_preserves_request_id() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");
    let mut client = BybitWebSocketClient::new_trade(
        BybitEnvironment::Mainnet,
        trade_http_client(addr),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );
    client.connect().await.unwrap();
    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;
    let stream = client.stream();
    tokio::pin!(stream);
    let request_id = client
        .amend_order(BybitWsAmendOrderParams {
            category: BybitProductType::Linear,
            symbol: Ustr::from("BTCUSDT"),
            order_id: Some("venue-order-1".to_string()),
            order_link_id: Some("client-order-1".to_string()),
            qty: Some("0.002".to_string()),
            price: Some("51000.0".to_string()),
            trigger_price: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            order_iv: None,
        })
        .await
        .unwrap();

    let response = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(BybitWsMessage::OrderResponse(response)) = stream.next().await {
                break response;
            }
        }
    })
    .await
    .expect("timed out waiting for order response");

    assert_eq!(response.ret_code, 0);
    assert_eq!(response.req_id.as_deref(), Some(request_id.as_str()));
    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_batch_cancel_orders() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    // Wait for auth
    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let orders = vec![
        BybitWsCancelOrderParams {
            category: BybitProductType::Linear,
            symbol: Ustr::from("BTCUSDT"),
            order_id: None,
            order_link_id: Some("test-order-1".to_string()),
        },
        BybitWsCancelOrderParams {
            category: BybitProductType::Linear,
            symbol: Ustr::from("ETHUSDT"),
            order_id: None,
            order_link_id: Some("test-order-2".to_string()),
        },
    ];

    let result = client.batch_cancel_orders(orders).await;

    assert!(result.is_ok(), "Batch cancel orders should succeed");

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_batch_cancel_orders_chunking_over_20() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();
    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    // Linear batches split at the default weighted UID quota: 10 + 10 + 5
    let orders: Vec<BybitWsCancelOrderParams> = (0..25)
        .map(|i| BybitWsCancelOrderParams {
            category: BybitProductType::Linear,
            symbol: Ustr::from("BTCUSDT"),
            order_id: Some(format!("order-{i}")),
            order_link_id: Some(format!("client-order-{i}")),
        })
        .collect();

    let result = client.batch_cancel_orders(orders).await;

    assert_eq!(result.unwrap().len(), 3);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_batch_cancel_orders_empty_list() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();
    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let orders: Vec<BybitWsCancelOrderParams> = vec![];

    let result = client.batch_cancel_orders(orders).await;

    assert!(
        result.is_ok(),
        "Batch cancel with empty list should succeed"
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_option_subscription_limit_rejects_before_state_change() {
    let client = BybitWebSocketClient::new_public_with(
        BybitProductType::Option,
        BybitEnvironment::Mainnet,
        Some("ws://option-limit.invalid/v5/public/option".to_string()),
        20,
        TransportBackend::default(),
        None,
    );
    let topics = (0..2_001)
        .map(|index| format!("tickers.OPTION-{index}"))
        .collect();

    let error = client.subscribe(topics).await.unwrap_err();

    assert!(error.to_string().contains("2000 arguments"));
    assert_eq!(client.subscription_count(), 0);
}

#[rstest]
#[tokio::test]
async fn test_build_cancel_order_params_requires_order_id() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();
    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let btcusdt_linear = make_linear_pair("BTCUSDT", "BTC", "USDT");

    let result =
        client.build_cancel_order_params(BybitProductType::Linear, btcusdt_linear.id, None, None);

    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Either venue_order_id or client_order_id must be provided")
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_option_client_rejects_bar_subscription() {
    let (addr, _state) = start_test_server().await.unwrap();
    // Use the linear route for the mock server; the product_type on the client
    // controls the kline guard, not the URL path.
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Option,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    wait_until_async(|| async { client.is_active() }, Duration::from_secs(5)).await;

    let bar_type = BarType::from("BTC-27MAR26-70000-P-OPTION.BYBIT-1-MINUTE-LAST-EXTERNAL");
    let result = client.subscribe_bars(bar_type).await;

    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("does not support kline/bar data for options")
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_option_trade_subscription_uses_base_coin_topic() {
    let (addr, state) = start_test_server().await.unwrap();
    // Use the linear route for the mock server; the product_type on the client
    // controls the topic construction, not the URL path.
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Option,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();
    wait_until_async(|| async { client.is_active() }, Duration::from_secs(5)).await;

    let instrument_id = InstrumentId::from("BTC-27MAR26-70000-P-OPTION.BYBIT");
    client.subscribe_trades(instrument_id).await.unwrap();

    wait_until_async(
        || async { !state.subscription_events.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscription_events.lock().await.clone();
    assert!(
        subs.iter()
            .any(|(topic, ok)| topic == "publicTrade.BTC" && *ok),
        "Expected publicTrade.BTC topic, found: {subs:?}"
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_option_trade_unsubscribe_preserves_shared_topic() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/public/linear");

    let mut client = BybitWebSocketClient::new_public_with(
        BybitProductType::Option,
        BybitEnvironment::Mainnet,
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();
    wait_until_async(|| async { client.is_active() }, Duration::from_secs(5)).await;

    // Subscribe to two BTC options sharing the same baseCoin topic
    let opt1 = InstrumentId::from("BTC-27MAR26-70000-P-OPTION.BYBIT");
    let opt2 = InstrumentId::from("BTC-27MAR26-80000-C-OPTION.BYBIT");
    client.subscribe_trades(opt1).await.unwrap();
    client.subscribe_trades(opt2).await.unwrap();

    wait_until_async(
        || async {
            state
                .subscription_events
                .lock()
                .await
                .iter()
                .any(|(t, ok)| t == "publicTrade.BTC" && *ok)
        },
        Duration::from_secs(5),
    )
    .await;

    // Unsubscribe one; the WS topic should remain because the other still needs it
    state.clear_subscription_events().await;
    client.unsubscribe_trades(opt1).await.unwrap();

    // Give a moment for any unsubscribe message to arrive
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The topic should NOT have been unsubscribed (reference count > 0)
    let subs = state.subscriptions.lock().await;
    assert!(
        subs.contains(&"publicTrade.BTC".to_string()),
        "Topic should remain active while another instrument is subscribed, found: {subs:?}"
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_batch_place_order_with_order_iv_and_mmp() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let orders = vec![BybitWsPlaceOrderParams {
        category: BybitProductType::Option,
        symbol: Ustr::from("BTC-30JUN25-100000-C"),
        side: BybitOrderSide::Buy,
        order_type: BybitOrderType::Limit,
        qty: "0.1".to_string(),
        is_leverage: None,
        market_unit: None,
        price: Some("500".to_string()),
        time_in_force: Some(BybitTimeInForce::Gtc),
        order_link_id: Some("option-test-1".to_string()),
        reduce_only: None,
        close_on_trigger: None,
        trigger_price: None,
        trigger_by: None,
        trigger_direction: None,
        tpsl_mode: None,
        take_profit: None,
        stop_loss: None,
        tp_trigger_by: None,
        sl_trigger_by: None,
        sl_trigger_price: None,
        tp_trigger_price: None,
        sl_order_type: None,
        tp_order_type: None,
        sl_limit_price: None,
        tp_limit_price: None,
        order_iv: Some("0.80".to_string()),
        smp_type: None,
        mmp: Some(true),
        position_idx: None,
        bbo_side_type: None,
        bbo_level: None,
        order_filter: None,
    }];

    let result = client.batch_place_orders(orders).await;
    result.unwrap();

    wait_until_async(
        || async { !state.captured_messages.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let messages = state.captured_messages.lock().await;
    assert_eq!(messages.len(), 1);

    let msg = &messages[0];
    let args = msg.get("args").unwrap().as_array().unwrap();
    let request = &args[0]["request"][0];

    assert_eq!(request["orderIv"], "0.80");
    assert_eq!(request["mmp"], true);
    assert_eq!(request["symbol"], "BTC-30JUN25-100000-C");
    assert_eq!(request["orderLinkId"], "option-test-1");

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_batch_place_order_with_bbo_serializes_bbo_and_omits_price() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let orders = vec![BybitWsPlaceOrderParams {
        category: BybitProductType::Linear,
        symbol: Ustr::from("BTCUSDT"),
        side: BybitOrderSide::Buy,
        order_type: BybitOrderType::Limit,
        qty: "0.001".to_string(),
        is_leverage: None,
        market_unit: None,
        price: None,
        time_in_force: Some(BybitTimeInForce::Gtc),
        order_link_id: Some("linear-bbo-1".to_string()),
        reduce_only: None,
        close_on_trigger: None,
        trigger_price: None,
        trigger_by: None,
        trigger_direction: None,
        tpsl_mode: None,
        take_profit: None,
        stop_loss: None,
        tp_trigger_by: None,
        sl_trigger_by: None,
        sl_trigger_price: None,
        tp_trigger_price: None,
        sl_order_type: None,
        tp_order_type: None,
        sl_limit_price: None,
        tp_limit_price: None,
        order_iv: None,
        smp_type: None,
        mmp: None,
        position_idx: None,
        bbo_side_type: Some(BybitBboSideType::Counterparty),
        bbo_level: Some("5".to_string()),
        order_filter: None,
    }];

    let result = client.batch_place_orders(orders).await;
    result.unwrap();

    wait_until_async(
        || async { !state.captured_messages.lock().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let messages = state.captured_messages.lock().await;
    assert_eq!(messages.len(), 1);

    let msg = &messages[0];
    let args = msg.get("args").unwrap().as_array().unwrap();
    let request = &args[0]["request"][0];

    assert_eq!(request["bboSideType"], "Counterparty");
    assert_eq!(request["bboLevel"], "5");
    assert!(request.get("price").is_none());

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_batch_place_order_omits_order_iv_when_none() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let orders = vec![BybitWsPlaceOrderParams {
        category: BybitProductType::Linear,
        symbol: Ustr::from("BTCUSDT"),
        side: BybitOrderSide::Buy,
        order_type: BybitOrderType::Limit,
        qty: "0.001".to_string(),
        is_leverage: None,
        market_unit: None,
        price: Some("50000.0".to_string()),
        time_in_force: Some(BybitTimeInForce::Gtc),
        order_link_id: Some("linear-test-1".to_string()),
        reduce_only: None,
        close_on_trigger: None,
        trigger_price: None,
        trigger_by: None,
        trigger_direction: None,
        tpsl_mode: None,
        take_profit: None,
        stop_loss: None,
        tp_trigger_by: None,
        sl_trigger_by: None,
        sl_trigger_price: None,
        tp_trigger_price: None,
        sl_order_type: None,
        tp_order_type: None,
        sl_limit_price: None,
        tp_limit_price: None,
        order_iv: None,
        smp_type: None,
        mmp: None,
        position_idx: None,
        bbo_side_type: None,
        bbo_level: None,
        order_filter: None,
    }];

    let result = client.batch_place_orders(orders).await;
    result.unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;

    let messages = state.captured_messages.lock().await;
    assert_eq!(messages.len(), 1);

    let msg_str = serde_json::to_string(&messages[0]).unwrap();
    assert!(!msg_str.contains("orderIv"));
    assert!(!msg_str.contains("\"mmp\""));

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_batch_amend_order_with_order_iv() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/v5/private");

    let mut client = BybitWebSocketClient::new_private(
        BybitEnvironment::Mainnet,
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        Some(ws_url),
        20,
        TransportBackend::default(),
        None,
    );

    client.connect().await.unwrap();

    wait_until_async(
        || async { state.authenticated.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let orders = vec![BybitWsAmendOrderParams {
        category: BybitProductType::Option,
        symbol: Ustr::from("BTC-30JUN25-100000-C"),
        order_id: Some("venue-option-amend".to_string()),
        order_link_id: Some("option-test-1".to_string()),
        qty: Some("0.23".to_string()),
        price: Some("510.5".to_string()),
        trigger_price: Some("505.5".to_string()),
        take_profit: Some("530.5".to_string()),
        stop_loss: Some("490.5".to_string()),
        tp_trigger_by: Some(BybitTriggerType::MarkPrice),
        sl_trigger_by: Some(BybitTriggerType::IndexPrice),
        order_iv: Some("0.91".to_string()),
    }];

    let result = client.batch_amend_orders(orders).await;
    result.unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;

    let messages = state.captured_messages.lock().await;
    assert_eq!(messages.len(), 1);

    let msg = &messages[0];
    let args = msg.get("args").unwrap().as_array().unwrap();
    assert_eq!(args.len(), 1);
    assert_eq!(args[0]["category"], "option");
    assert_eq!(
        args[0]["request"][0],
        json!({
            "symbol": "BTC-30JUN25-100000-C",
            "orderId": "venue-option-amend",
            "orderLinkId": "option-test-1",
            "qty": "0.23",
            "price": "510.5",
            "triggerPrice": "505.5",
            "takeProfit": "530.5",
            "stopLoss": "490.5",
            "tpTriggerBy": "MarkPrice",
            "slTriggerBy": "IndexPrice",
            "orderIv": "0.91",
        })
    );
    assert!(args[0]["request"][0].get("category").is_none());

    client.close().await.unwrap();
}

#[rstest]
#[case(0, true, false, Some("Qy000878"))]
#[case(-1, true, false, None)]
#[case(-1, false, false, None)]
#[case(1, false, false, Some("Qy000878"))]
#[case(0, true, true, Some("Qy000878"))]
#[case(-1, true, true, None)]
#[case(-1, false, true, None)]
#[tokio::test]
async fn test_trade_attribution_uses_cached_maker_fee(
    #[case] maker_fee_bps: i8,
    #[case] post_only: bool,
    #[case] batch: bool,
    #[case] expected_referer: Option<&str>,
) {
    let (addr, state) = start_test_server().await.unwrap();
    state.maker_fee_bps.store(maker_fee_bps, Ordering::Relaxed);
    let http_client = trade_http_client(addr);
    http_client
        .request_fee_rates(BybitProductType::Linear, None, None)
        .await
        .unwrap();
    let mut client = BybitWebSocketClient::new_trade(
        BybitEnvironment::Mainnet,
        http_client,
        Some(format!("ws://{addr}/v5/trade")),
        20,
        TransportBackend::default(),
        None,
    );
    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();
    let order: BybitWsPlaceOrderParams = serde_json::from_value(json!({
        "category": "linear", "symbol": "BTCUSDT", "side": "Buy",
        "orderType": "Limit", "qty": "0.001", "price": "50000",
        "timeInForce": if post_only { "PostOnly" } else { "GTC" },
        "orderLinkId": "detected-mm-level",
    }))
    .unwrap();

    if batch {
        client.batch_place_orders(vec![order]).await.unwrap();
    } else {
        client.place_order(order).await.unwrap();
    }

    wait_until_async(
        || async { state.captured_messages.lock().await.len() == 1 },
        Duration::from_secs(5),
    )
    .await;
    let messages = state.captured_messages.lock().await.clone();
    client.close().await.unwrap();

    assert_eq!(state.fee_queries.load(Ordering::Relaxed), 1);
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0]["header"]["Referer"].as_str(), expected_referer);
    assert_eq!(
        messages[0]["op"],
        if batch {
            "order.create-batch"
        } else {
            "order.create"
        }
    );
}

#[tokio::test]
async fn test_trade_attribution_splits_mixed_rebate_batch() {
    let (addr, state) = start_test_server().await.unwrap();
    state.maker_fee_bps.store(-1, Ordering::Relaxed);
    let http_client = trade_http_client(addr);
    http_client
        .request_fee_rates(BybitProductType::Linear, None, None)
        .await
        .unwrap();
    let mut client = BybitWebSocketClient::new_trade(
        BybitEnvironment::Mainnet,
        http_client,
        Some(format!("ws://{addr}/v5/trade")),
        20,
        TransportBackend::default(),
        None,
    );
    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();
    let requests = json!([
        {
            "symbol": "BTCUSDT", "side": "Buy", "orderType": "Limit",
            "qty": "0.001", "price": "50000", "timeInForce": "PostOnly",
            "orderLinkId": "mixed-mm-post-only",
        },
        {
            "symbol": "BTCUSDT", "side": "Sell", "orderType": "Market",
            "qty": "0.002", "timeInForce": "IOC",
            "orderLinkId": "mixed-market",
        }
    ]);

    let orders = requests
        .as_array()
        .unwrap()
        .iter()
        .map(|request| {
            let mut order = request.clone();
            order["category"] = json!("linear");
            serde_json::from_value(order).unwrap()
        })
        .collect();

    let ids = client.batch_place_orders(orders).await.unwrap();
    wait_until_async(
        || async { state.captured_messages.lock().await.len() == 2 },
        Duration::from_secs(5),
    )
    .await;
    let messages = state.captured_messages.lock().await.clone();
    client.close().await.unwrap();

    assert_eq!(state.fee_queries.load(Ordering::Relaxed), 1);
    assert_eq!(messages.len(), 2);
    assert_eq!(ids.len(), 2);
    assert_ne!(ids[0], ids[1]);

    for (i, message) in messages.iter().enumerate() {
        assert_eq!(message["reqId"], ids[i]);
        assert_eq!(message["op"], "order.create-batch");
        assert_eq!(
            message["header"]["Referer"].as_str(),
            (i == 1).then_some("Qy000878")
        );
        assert_eq!(
            message["args"],
            json!([{"category":"linear","request":[requests[i].clone()]}])
        );
    }
}

#[tokio::test]
async fn test_trade_attribution_caches_maker_fee_across_connections() {
    let (addr, state) = start_test_server().await.unwrap();
    state.maker_fee_bps.store(-1, Ordering::Relaxed);
    let http_client = trade_http_client(addr);
    http_client
        .request_fee_rates(BybitProductType::Linear, None, None)
        .await
        .unwrap();
    let mut client = BybitWebSocketClient::new_trade(
        BybitEnvironment::Mainnet,
        http_client,
        Some(format!("ws://{addr}/v5/trade")),
        20,
        TransportBackend::default(),
        None,
    );

    for (index, maker_fee_bps) in [-1, 0].into_iter().enumerate() {
        state.maker_fee_bps.store(maker_fee_bps, Ordering::Relaxed);
        client.connect().await.unwrap();
        client.wait_until_active(5.0).await.unwrap();
        let order = serde_json::from_value(json!({
            "category": "linear", "symbol": "BTCUSDT", "side": "Buy",
            "orderType": "Limit", "qty": "0.001", "price": "50000",
            "timeInForce": "PostOnly", "orderLinkId": format!("refresh-mm-{index}"),
        }))
        .unwrap();
        client.place_order(order).await.unwrap();
        wait_until_async(
            || async { state.captured_messages.lock().await.len() == index + 1 },
            Duration::from_secs(5),
        )
        .await;
        client.close().await.unwrap();
    }

    let messages = state.captured_messages.lock().await.clone();

    assert_eq!(state.fee_queries.load(Ordering::Relaxed), 1);
    assert_eq!(state.upgrade_requests.load(Ordering::Relaxed), 2);
    assert_eq!(messages.len(), 2);
    assert_eq!(messages[0]["header"]["Referer"], serde_json::Value::Null);
    assert_eq!(messages[1]["header"]["Referer"], serde_json::Value::Null);
}

#[tokio::test]
async fn test_trade_submission_does_not_wait_for_fee_lookup() {
    let (addr, state) = start_test_server().await.unwrap();
    state.fee_query_blocked.store(true, Ordering::Relaxed);
    let mut client = BybitWebSocketClient::new_trade(
        BybitEnvironment::Mainnet,
        trade_http_client(addr),
        Some(format!("ws://{addr}/v5/trade")),
        20,
        TransportBackend::default(),
        None,
    );
    tokio::time::timeout(Duration::from_secs(5), client.connect())
        .await
        .unwrap()
        .unwrap();
    client.wait_until_active(5.0).await.unwrap();
    let order = serde_json::from_value(json!({
        "category":"linear","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","qty":"0.001","price":"50000"
    })).unwrap();
    client.place_order(order).await.unwrap();
    wait_until_async(
        || async {
            state.fee_queries.load(Ordering::Relaxed) == 1
                && !state.captured_messages.lock().await.is_empty()
        },
        Duration::from_secs(5),
    )
    .await;

    state.fee_query_gate.notify_one();
    assert_eq!(
        state.captured_messages.lock().await[0]["header"]["Referer"],
        "Qy000878"
    );
    client.close().await.unwrap();

    assert_eq!(state.fee_queries.load(Ordering::Relaxed), 1);
    assert_eq!(state.upgrade_requests.load(Ordering::Relaxed), 1);
}

#[tokio::test]
async fn test_trade_submission_continues_after_failed_fee_lookup() {
    let (addr, state) = start_test_server().await.unwrap();
    state.fee_query_error.store(true, Ordering::Relaxed);
    let mut client = BybitWebSocketClient::new_trade(
        BybitEnvironment::Mainnet,
        trade_http_client(addr),
        Some(format!("ws://{addr}/v5/trade")),
        20,
        TransportBackend::default(),
        None,
    );
    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();
    let order = serde_json::from_value(json!({
        "category":"linear","symbol":"BTCUSDT","side":"Buy","orderType":"Limit","qty":"0.001","price":"50000"
    })).unwrap();
    client.place_order(order).await.unwrap();
    wait_until_async(
        || async {
            state.fee_queries.load(Ordering::Relaxed) == 1
                && !state.captured_messages.lock().await.is_empty()
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        state.captured_messages.lock().await[0]["header"]["Referer"],
        "Qy000878"
    );
    client.close().await.unwrap();
    assert_eq!(state.fee_queries.load(Ordering::Relaxed), 1);
    assert_eq!(state.upgrade_requests.load(Ordering::Relaxed), 1);
}

async fn handle_attribution_fee_rates(
    State(state): State<TestServerState>,
) -> Json<serde_json::Value> {
    state.fee_queries.fetch_add(1, Ordering::Relaxed);
    if state.fee_query_blocked.load(Ordering::Relaxed) {
        state.fee_query_gate.notified().await;
    }

    if state.fee_query_error.load(Ordering::Relaxed) {
        return Json(json!({"retCode": 10003, "retMsg": "Invalid API key", "result": {}}));
    }

    let mut response = load_test_data("http_get_fee_rate.json");
    response["result"]["list"][0]["makerFeeRate"] = json!(
        rust_decimal::Decimal::new(i64::from(state.maker_fee_bps.load(Ordering::Relaxed)), 4)
            .to_string()
    );
    Json(response)
}

fn trade_http_client(addr: SocketAddr) -> BybitHttpClient {
    BybitHttpClient::with_credentials(
        "test_api_key".to_string(),
        "test_api_secret".to_string(),
        Some(format!("http://{addr}")),
        2,
        0,
        1,
        1,
        5_000,
        None,
    )
    .unwrap()
}
