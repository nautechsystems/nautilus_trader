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

//! Integration tests for the Polymarket WebSocket client using a mock server.

use std::{
    net::SocketAddr,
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
    response::Response,
    routing::get,
};
use futures_util::StreamExt;
use nautilus_common::testing::wait_until_async;
use nautilus_network::{SocketState, SocketStateSink, websocket::TransportBackend};
use nautilus_polymarket::{
    common::credential::Credential,
    websocket::{
        client::PolymarketWebSocketClient, messages::PolymarketWsMessage,
        pool::PolymarketMarketConnectionPool,
    },
};
use nautilus_testkit::clock::with_clock_hold;
use parking_lot::Mutex;
use rstest::rstest;
use serde_json::{Value, json};

// base64url of b"test_secret_key_32bytes_pad12345"
const TEST_API_SECRET_B64: &str = "dGVzdF9zZWNyZXRfa2V5XzMyYnl0ZXNfcGFkMTIzNDU=";
const TEST_ASSET_ID: &str =
    "71321045679252212594626385532706912750332728571942532289631379312455583992563";
const TEST_ASSET_ID_2: &str =
    "52114319501245915516055106046884209969926127482827954674443846427813813222426";
const TEST_ASSET_ID_3: &str =
    "16678291189211314787145083999015737376658799626183230671758641503291735614088";

#[derive(Clone)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    subscribed_assets: Arc<tokio::sync::Mutex<Vec<String>>>,
    received_market_texts: Arc<tokio::sync::Mutex<Vec<String>>>,
    received_market_payloads: Arc<tokio::sync::Mutex<Vec<Value>>>,
    received_user_auth: Arc<tokio::sync::Mutex<Option<Value>>>,
    drop_next_connection: Arc<AtomicBool>,
    ping_count: Arc<AtomicUsize>,
    frame_received: Arc<tokio::sync::Notify>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            connection_count: Arc::new(tokio::sync::Mutex::new(0)),
            subscribed_assets: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            received_market_texts: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            received_market_payloads: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            received_user_auth: Arc::new(tokio::sync::Mutex::new(None)),
            drop_next_connection: Arc::new(AtomicBool::new(false)),
            ping_count: Arc::new(AtomicUsize::new(0)),
            frame_received: Arc::new(tokio::sync::Notify::new()),
        }
    }
}

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

fn test_credential() -> Credential {
    Credential::new(
        "test_api_key".into(),
        TEST_API_SECRET_B64.into(),
        "test_pass".into(),
    )
    .unwrap()
}

async fn handle_market_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<TestServerState>>,
) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state, false))
}

async fn handle_user_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<TestServerState>>,
) -> Response {
    ws.on_upgrade(move |socket| handle_socket(socket, state, true))
}

async fn handle_socket(mut socket: WebSocket, state: Arc<TestServerState>, is_user: bool) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    let book_msg = json!([load_json("ws_market_book_msg.json")]).to_string();
    let user_order_msg = json!([load_json("ws_user_order_msg.json")]).to_string();

    while let Some(result) = socket.next().await {
        let Ok(msg) = result else { break };
        match msg {
            Message::Text(text) => {
                if !is_user {
                    state
                        .received_market_texts
                        .lock()
                        .await
                        .push(text.to_string());
                    state.frame_received.notify_one();
                }

                if text == "PING" {
                    if socket.send(Message::Text("PONG".into())).await.is_err() {
                        break;
                    }

                    continue;
                }

                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                if is_user {
                    if payload.get("type").and_then(Value::as_str) == Some("user") {
                        *state.received_user_auth.lock().await = payload.get("auth").cloned();

                        if socket
                            .send(Message::Text(user_order_msg.clone().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                } else if payload.get("type").and_then(Value::as_str) == Some("market")
                    || payload.get("operation").and_then(Value::as_str).is_some()
                {
                    state
                        .received_market_payloads
                        .lock()
                        .await
                        .push(payload.clone());
                    if let Some(ids) = payload.get("assets_ids").and_then(Value::as_array) {
                        let mut assets = state.subscribed_assets.lock().await;

                        match payload.get("operation").and_then(Value::as_str) {
                            Some("unsubscribe") => {
                                for id in ids {
                                    if let Some(s) = id.as_str() {
                                        assets.retain(|asset| asset != s);
                                    }
                                }
                            }
                            _ => {
                                for id in ids {
                                    if let Some(s) = id.as_str() {
                                        assets.push(s.to_string());
                                    }
                                }
                            }
                        }
                    }

                    if state.drop_next_connection.swap(false, Ordering::Relaxed) {
                        let _ = socket.send(Message::Close(None)).await;
                        break;
                    }

                    if socket
                        .send(Message::Text(book_msg.clone().into()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
            Message::Ping(data) => {
                state.ping_count.fetch_add(1, Ordering::Relaxed);

                state.frame_received.notify_one();

                if socket.send(Message::Pong(data)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

fn create_test_router(state: Arc<TestServerState>) -> Router {
    Router::new()
        .route("/ws/market", get(handle_market_upgrade))
        .route("/ws/user", get(handle_user_upgrade))
        .with_state(state)
}

async fn start_ws_server(state: Arc<TestServerState>) -> SocketAddr {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("failed to bind");
    let addr = listener.local_addr().expect("missing local addr");
    let router = create_test_router(state);
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("ws server failed");
    });

    addr
}

async fn wait_until_active(client: &PolymarketWebSocketClient, timeout_secs: f64) {
    wait_until_async(
        || {
            let active = client.is_active();
            async move { active }
        },
        Duration::from_secs_f64(timeout_secs),
    )
    .await;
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

async fn wait_for_market_payload_count(
    state: &TestServerState,
    expected: usize,
    timeout: Duration,
) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.received_market_payloads.lock().await.len() >= expected }
        },
        timeout,
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_client_not_active_before_connect() {
    let client = PolymarketWebSocketClient::new_market(
        Some("ws://127.0.0.1:9999/ws/market".to_string()),
        true,
        TransportBackend::default(),
    );
    assert!(!client.is_active());
}

#[rstest]
#[tokio::test]
async fn test_market_client_connects_and_disconnects() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");

    wait_for_connection_count(&state, 1, Duration::from_secs(5)).await;

    client.disconnect().await.expect("disconnect failed");

    wait_for_connection_count(&state, 0, Duration::from_secs(5)).await;
}

#[rstest]
#[tokio::test(start_paused = true)]
async fn test_market_heartbeat_uses_control_frames_before_initial_subscription() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");
    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), false, TransportBackend::default());

    with_clock_hold("market heartbeat", async {
        client.connect().await.expect("connect failed");
        assert!(client.is_active());
        tokio::task::yield_now().await;

        let started = tokio::time::Instant::now();
        tokio::time::advance(Duration::from_secs(10)).await;
        state.frame_received.notified().await;

        assert_eq!(started.elapsed(), Duration::from_secs(10));
        assert_eq!(state.ping_count.load(Ordering::Relaxed), 1);
        assert!(state.received_market_texts.lock().await.is_empty());
    })
    .await;

    // The handler runs on the global live runtime, so use real time for its shutdown deadlines
    tokio::time::resume();
    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_is_active_lifecycle() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());

    assert!(!client.is_active(), "should not be active before connect");

    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    assert!(client.is_active(), "should be active after connect");

    client.disconnect().await.expect("disconnect failed");
    wait_until_async(
        || {
            let active = client.is_active();
            async move { !active }
        },
        Duration::from_secs(2),
    )
    .await;

    assert!(!client.is_active(), "should not be active after disconnect");
}

#[rstest]
#[tokio::test]
async fn test_double_connect_is_idempotent() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("first connect failed");
    wait_until_active(&client, 2.0).await;

    let result = client.connect().await;
    assert!(result.is_ok(), "second connect should not error");

    wait_for_connection_count(&state, 1, Duration::from_secs(2)).await;

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_url_accessor_returns_configured_url() {
    let url = "ws://127.0.0.1:9999/ws/market";
    let client = PolymarketWebSocketClient::new_market(
        Some(url.to_string()),
        true,
        TransportBackend::default(),
    );
    assert_eq!(client.url(), url);
}

#[rstest]
#[tokio::test]
async fn test_subscribe_market_sends_assets_ids() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string(), TEST_ASSET_ID_2.to_string()])
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscribed_assets.lock().await.len() >= 2 }
        },
        Duration::from_secs(2),
    )
    .await;

    let assets = state.subscribed_assets.lock().await;
    assert!(assets.contains(&TEST_ASSET_ID.to_string()));
    assert!(assets.contains(&TEST_ASSET_ID_2.to_string()));

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[case::custom_features_enabled(true)]
#[case::custom_features_disabled(false)]
#[tokio::test]
async fn test_subscribe_unsubscribe_subscribe_uses_exact_market_messages(
    #[case] custom_features_enabled: bool,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client = PolymarketWebSocketClient::new_market(
        Some(ws_url),
        custom_features_enabled,
        TransportBackend::default(),
    );
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string()])
        .await
        .expect("initial subscribe failed");

    client
        .unsubscribe_market(vec![TEST_ASSET_ID.to_string()])
        .await
        .expect("unsubscribe failed");

    client
        .subscribe_market(vec![TEST_ASSET_ID_2.to_string()])
        .await
        .expect("incremental subscribe failed");

    wait_for_market_payload_count(&state, 3, Duration::from_secs(2)).await;

    let payloads = state.received_market_payloads.lock().await.clone();
    assert_eq!(
        payloads.len(),
        3,
        "expected initial subscribe, unsubscribe, and incremental subscribe payloads"
    );

    let mut expected_initial = json!({
        "assets_ids": [TEST_ASSET_ID],
        "type": "market",
        "initial_dump": true,
    });
    let mut expected_incremental = json!({
        "assets_ids": [TEST_ASSET_ID_2],
        "operation": "subscribe",
        "initial_dump": true,
    });

    if custom_features_enabled {
        expected_initial["custom_feature_enabled"] = json!(true);
        expected_incremental["custom_feature_enabled"] = json!(true);
    }

    assert_eq!(
        payloads[0], expected_initial,
        "first market subscribe should use MarketInitialSubscribeRequest"
    );
    assert_eq!(
        payloads[1],
        json!({
            "assets_ids": [TEST_ASSET_ID],
            "operation": "unsubscribe",
        }),
        "unsubscribe should use MarketUnsubscribeRequest"
    );
    assert_eq!(
        payloads[2], expected_incremental,
        "second market subscribe should use MarketSubscribeRequest"
    );

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_user_sends_auth_payload() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/user");

    let mut client = PolymarketWebSocketClient::new_user(
        Some(ws_url),
        test_credential(),
        TransportBackend::default(),
    );
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_user()
        .await
        .expect("subscribe_user failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.received_user_auth.lock().await.is_some() }
        },
        Duration::from_secs(2),
    )
    .await;

    let auth = state.received_user_auth.lock().await;
    let auth = auth.as_ref().unwrap();
    assert!(auth.get("apiKey").is_some(), "auth must contain 'apiKey'");
    assert!(auth.get("secret").is_some(), "auth must contain 'secret'");
    assert!(
        auth.get("passphrase").is_some(),
        "auth must contain 'passphrase'"
    );
    assert_eq!(
        auth.get("apiKey").unwrap().as_str().unwrap(),
        "test_api_key"
    );
    // WebSocket auth sends the raw API secret, not an HMAC signature
    assert_eq!(
        auth.get("secret").unwrap().as_str().unwrap(),
        TEST_API_SECRET_B64
    );
    assert_eq!(
        auth.get("passphrase").unwrap().as_str().unwrap(),
        "test_pass"
    );
    // No timestamp or nonce fields in WebSocket auth
    assert!(
        auth.get("timestamp").is_none(),
        "auth must NOT contain 'timestamp'"
    );
    assert!(auth.get("nonce").is_none(), "auth must NOT contain 'nonce'");

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_next_message_receives_market_book() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string()])
        .await
        .expect("subscribe failed");

    // Server sends back a book snapshot after subscribing
    let msg = tokio::time::timeout(Duration::from_secs(3), client.next_message())
        .await
        .expect("timed out waiting for message");

    assert!(
        matches!(msg, Some(PolymarketWsMessage::Market(_))),
        "expected a market message, received: {msg:?}"
    );

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_next_message_receives_user_order() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/user");

    let mut client = PolymarketWebSocketClient::new_user(
        Some(ws_url),
        test_credential(),
        TransportBackend::default(),
    );
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_user()
        .await
        .expect("subscribe_user failed");

    let msg = tokio::time::timeout(Duration::from_secs(3), client.next_message())
        .await
        .expect("timed out waiting for user message");

    assert!(
        matches!(msg, Some(PolymarketWsMessage::User(_))),
        "expected a user message, received: {msg:?}"
    );

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_subscription_count_is_zero_before_subscribe() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    assert_eq!(client.subscription_count(), 0);

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_subscription_count_increments_after_subscribe() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string(), TEST_ASSET_ID_2.to_string()])
        .await
        .expect("subscribe failed");

    wait_for_market_payload_count(&state, 1, Duration::from_secs(5)).await;

    assert_eq!(client.subscription_count(), 2);

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_subscription_count_decrements_after_unsubscribe() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string(), TEST_ASSET_ID_2.to_string()])
        .await
        .expect("subscribe failed");

    wait_for_market_payload_count(&state, 1, Duration::from_secs(2)).await;

    client
        .unsubscribe_market(vec![TEST_ASSET_ID_2.to_string()])
        .await
        .expect("unsubscribe failed");

    wait_for_market_payload_count(&state, 2, Duration::from_secs(2)).await;

    assert_eq!(client.subscription_count(), 1);

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_subscription_count_multiple_subscribe_calls() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string()])
        .await
        .expect("first subscribe failed");
    client
        .subscribe_market(vec![
            TEST_ASSET_ID_2.to_string(),
            TEST_ASSET_ID_3.to_string(),
        ])
        .await
        .expect("second subscribe failed");

    wait_for_market_payload_count(&state, 2, Duration::from_secs(2)).await;

    assert_eq!(client.subscription_count(), 3);

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_subscription_count_unsubscribe_all() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string(), TEST_ASSET_ID_2.to_string()])
        .await
        .expect("subscribe failed");

    wait_for_market_payload_count(&state, 1, Duration::from_secs(2)).await;

    client
        .unsubscribe_market(vec![TEST_ASSET_ID.to_string(), TEST_ASSET_ID_2.to_string()])
        .await
        .expect("unsubscribe failed");

    wait_for_market_payload_count(&state, 2, Duration::from_secs(2)).await;

    assert_eq!(client.subscription_count(), 0);

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_market_removes_assets_from_reconnect_set() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string(), TEST_ASSET_ID_2.to_string()])
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscribed_assets.lock().await.len() >= 2 }
        },
        Duration::from_secs(2),
    )
    .await;

    client
        .unsubscribe_market(vec![TEST_ASSET_ID_2.to_string()])
        .await
        .expect("unsubscribe failed");

    // Clear server state to verify reconnect re-subscribes only the remaining asset
    state.subscribed_assets.lock().await.clear();

    // Trigger a reconnect by dropping and re-connecting
    state.drop_next_connection.store(true, Ordering::Relaxed);
    let _ = client
        .subscribe_market(vec![TEST_ASSET_ID.to_string()])
        .await;

    wait_until_async(
        || {
            let state = state.clone();
            // After reconnect, resubscribe_all fires; verify assets repopulated
            async move { !state.subscribed_assets.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let assets = state.subscribed_assets.lock().await.clone();

    assert!(
        assets.iter().any(|i: &String| i == TEST_ASSET_ID),
        "asset_id should be re-subscribed after reconnect"
    );
    assert!(
        !assets.iter().any(|i: &String| i == TEST_ASSET_ID_2),
        "unsubscribed asset_id_2 must not appear after reconnect"
    );

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_reconnect_resubscribes_all_market_assets() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let socket_states = Arc::new(Mutex::new(Vec::new()));
    let socket_states_callback = Arc::clone(&socket_states);
    let sink = SocketStateSink::new(move |state| {
        socket_states_callback.lock().push(state);
    });

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default())
            .with_state_sink(sink);
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string(), TEST_ASSET_ID_2.to_string()])
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscribed_assets.lock().await.len() >= 2 }
        },
        Duration::from_secs(2),
    )
    .await;

    // Clear server-side subscriptions so we can verify they are restored
    state.subscribed_assets.lock().await.clear();

    // Trigger reconnect: server drops on next subscribe
    state.drop_next_connection.store(true, Ordering::Relaxed);
    let _ = client
        .subscribe_market(vec![TEST_ASSET_ID.to_string()])
        .await;

    // Wait for resubscription after reconnect (handler calls resubscribe_all)
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscribed_assets.lock().await.len() >= 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    let assets = state.subscribed_assets.lock().await.clone();
    assert!(
        assets.iter().any(|i: &String| i == TEST_ASSET_ID),
        "asset_id must be resubscribed after reconnect"
    );
    assert!(
        assets.iter().any(|i: &String| i == TEST_ASSET_ID_2),
        "asset_id_2 must be resubscribed after reconnect"
    );
    let payloads = state.received_market_payloads.lock().await;
    let mut replay = payloads.last().cloned().expect("reconnect replay payload");
    drop(payloads);
    replay["assets_ids"]
        .as_array_mut()
        .expect("replay assets_ids array")
        .sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    assert_eq!(
        replay,
        json!({
            "assets_ids": [TEST_ASSET_ID_2, TEST_ASSET_ID],
            "type": "market",
            "initial_dump": true,
            "custom_feature_enabled": true,
        }),
        "reconnect should replay an exact initial market subscribe payload"
    );
    wait_until_async(
        || async { socket_states.lock().len() == 3 },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        *socket_states.lock(),
        vec![
            SocketState::Connected,
            SocketState::Disconnected,
            SocketState::Connected,
        ]
    );

    client.disconnect().await.expect("disconnect failed");
    assert_eq!(socket_states.lock().len(), 3);
}

#[rstest]
#[tokio::test]
async fn test_disconnect_connect_replays_discovery_without_assets() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");
    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());

    client.connect().await.expect("initial connect failed");
    client
        .subscribe_market(vec![])
        .await
        .expect("discovery subscribe failed");
    wait_until_async(
        || {
            let state = state.clone();
            async move { count_discovery_payloads(&state).await >= 1 }
        },
        Duration::from_secs(2),
    )
    .await;

    client.disconnect().await.expect("disconnect failed");
    client.connect().await.expect("reconnect failed");
    wait_until_async(
        || {
            let state = state.clone();
            async move { count_discovery_payloads(&state).await >= 2 }
        },
        Duration::from_secs(2),
    )
    .await;

    let payloads = state.received_market_payloads.lock().await;

    let discovery_payloads: Vec<Value> = payloads
        .iter()
        .filter(|payload| {
            payload
                .get("assets_ids")
                .and_then(Value::as_array)
                .is_some_and(|ids| ids.is_empty())
        })
        .cloned()
        .collect();

    let expected = json!({
        "assets_ids": [],
        "type": "market",
        "initial_dump": true,
        "custom_feature_enabled": true,
    });
    assert_eq!(discovery_payloads, vec![expected.clone(), expected]);
    drop(payloads);

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_disconnect_connect_does_not_infer_discovery_from_assets() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");
    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());

    client.connect().await.expect("initial connect failed");
    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string()])
        .await
        .expect("asset subscribe failed");
    wait_for_market_payload_count(&state, 1, Duration::from_secs(2)).await;
    client
        .unsubscribe_market(vec![TEST_ASSET_ID.to_string()])
        .await
        .expect("asset unsubscribe failed");
    wait_for_market_payload_count(&state, 2, Duration::from_secs(2)).await;

    client.disconnect().await.expect("disconnect failed");
    client.connect().await.expect("reconnect failed");
    client
        .subscribe_market(vec![TEST_ASSET_ID_2.to_string()])
        .await
        .expect("post-reconnect asset subscribe failed");
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .received_market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| payload.get("assets_ids") == Some(&json!([TEST_ASSET_ID_2])))
            }
        },
        Duration::from_secs(2),
    )
    .await;

    let payloads = state.received_market_payloads.lock().await;
    assert_eq!(payloads.len(), 3);
    drop(payloads);
    assert_eq!(count_discovery_payloads(&state).await, 0);

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_is_authenticated_false_before_connect() {
    let client = PolymarketWebSocketClient::new_user(
        Some("ws://127.0.0.1:9999/ws/user".to_string()),
        test_credential(),
        TransportBackend::default(),
    );
    assert!(!client.is_authenticated());
}

#[rstest]
#[tokio::test]
async fn test_is_authenticated_false_after_connect_before_subscribe_user() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/user");

    let mut client = PolymarketWebSocketClient::new_user(
        Some(ws_url),
        test_credential(),
        TransportBackend::default(),
    );
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    assert!(!client.is_authenticated());

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_is_authenticated_true_after_subscribe_user() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/user");

    let mut client = PolymarketWebSocketClient::new_user(
        Some(ws_url),
        test_credential(),
        TransportBackend::default(),
    );
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_user()
        .await
        .expect("subscribe_user failed");

    wait_until_async(
        || {
            let authenticated = client.is_authenticated();
            async move { authenticated }
        },
        Duration::from_secs(2),
    )
    .await;

    assert!(client.is_authenticated());

    client.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn test_is_authenticated_false_after_disconnect() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/user");

    let mut client = PolymarketWebSocketClient::new_user(
        Some(ws_url),
        test_credential(),
        TransportBackend::default(),
    );
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_user()
        .await
        .expect("subscribe_user failed");

    wait_until_async(
        || {
            let authenticated = client.is_authenticated();
            async move { authenticated }
        },
        Duration::from_secs(2),
    )
    .await;

    assert!(
        client.is_authenticated(),
        "should be authenticated before disconnect"
    );

    client.disconnect().await.expect("disconnect failed");

    // disconnect() calls auth_tracker.invalidate()
    assert!(
        !client.is_authenticated(),
        "should not be authenticated after disconnect"
    );
}

#[rstest]
#[tokio::test]
async fn test_market_client_is_never_authenticated() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/market");

    let mut client =
        PolymarketWebSocketClient::new_market(Some(ws_url), true, TransportBackend::default());
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await;

    client
        .subscribe_market(vec![TEST_ASSET_ID.to_string()])
        .await
        .expect("subscribe failed");

    wait_for_market_payload_count(&state, 1, Duration::from_secs(2)).await;

    // Market channel does not use auth tracker
    assert!(!client.is_authenticated());

    client.disconnect().await.expect("disconnect failed");
}

async fn connect_market_pool(
    addr: SocketAddr,
    subscribe_new_markets: bool,
    max_subscriptions: usize,
) -> PolymarketMarketConnectionPool {
    let pool = PolymarketMarketConnectionPool::new(
        Some(format!("ws://{addr}/ws/market")),
        subscribe_new_markets,
        TransportBackend::default(),
        max_subscriptions,
    );

    pool.connect().await.expect("pool connect failed");
    pool
}

async fn wait_for_unique_subscribed_count(
    state: &TestServerState,
    expected: usize,
    timeout: Duration,
) {
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let assets = state.subscribed_assets.lock().await;
                let unique: std::collections::HashSet<&String> = assets.iter().collect();
                unique.len() >= expected
            }
        },
        timeout,
    )
    .await;
}

async fn count_discovery_payloads(state: &TestServerState) -> usize {
    state
        .received_market_payloads
        .lock()
        .await
        .iter()
        .filter(|payload| {
            payload
                .get("assets_ids")
                .and_then(Value::as_array)
                .is_some_and(|ids| ids.is_empty())
        })
        .count()
}

// With a cap of 200, 250 unique assets must spread across exactly two connections.
#[rstest]
#[tokio::test]
async fn pool_shards_assets_across_two_connections_at_cap() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;

    let pool = PolymarketMarketConnectionPool::new(
        Some(format!("ws://{addr}/ws/market")),
        false,
        TransportBackend::default(),
        200,
    );

    pool.connect().await.expect("pool connect failed");
    wait_for_connection_count(&state, 1, Duration::from_secs(5)).await;

    let assets: Vec<String> = (0..250).map(|i| format!("asset-{i}")).collect();
    pool.handle()
        .subscribe_market(assets)
        .await
        .expect("subscribe failed");

    assert_eq!(pool.connection_count(), 2);
    assert_eq!(pool.subscription_count(), 250);
    wait_for_connection_count(&state, 2, Duration::from_secs(5)).await;
    wait_for_unique_subscribed_count(&state, 250, Duration::from_secs(5)).await;

    pool.disconnect().await.expect("disconnect failed");
}

// A universe below the cap stays on a single connection.
#[rstest]
#[tokio::test]
async fn pool_uses_single_connection_below_cap() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let pool = connect_market_pool(addr, false, 200).await;

    let assets: Vec<String> = (0..3).map(|i| format!("asset-{i}")).collect();
    pool.handle()
        .subscribe_market(assets)
        .await
        .expect("subscribe failed");

    assert_eq!(pool.connection_count(), 1);
    assert_eq!(pool.subscription_count(), 3);
    wait_for_unique_subscribed_count(&state, 3, Duration::from_secs(5)).await;

    pool.disconnect().await.expect("disconnect failed");
}

// A shard grows only once the current shard is full; the boundary asset stays on
// the first connection, the boundary-plus-one asset opens the second.
#[rstest]
#[tokio::test]
async fn pool_grows_only_when_shard_full() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let pool = connect_market_pool(addr, false, 2).await;
    let handle = pool.handle();

    handle
        .subscribe_market(vec!["a".to_string(), "b".to_string()])
        .await
        .expect("subscribe to cap");
    assert_eq!(
        pool.connection_count(),
        1,
        "exact cap stays on one connection"
    );

    handle
        .subscribe_market(vec!["c".to_string()])
        .await
        .expect("subscribe past cap");
    assert_eq!(pool.connection_count(), 2, "cap-plus-one opens a second");
    assert_eq!(pool.subscription_count(), 3);
    wait_for_connection_count(&state, 2, Duration::from_secs(5)).await;

    pool.disconnect().await.expect("disconnect failed");
}

// Repeated subscribes for the same asset consume no extra capacity or connections.
#[rstest]
#[tokio::test]
async fn pool_duplicate_subscribe_keeps_single_connection() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let pool = connect_market_pool(addr, false, 1).await;
    let handle = pool.handle();

    handle
        .subscribe_market(vec!["a".to_string()])
        .await
        .expect("first subscribe");
    handle
        .subscribe_market(vec!["a".to_string()])
        .await
        .expect("duplicate subscribe");

    assert_eq!(pool.connection_count(), 1);
    assert_eq!(pool.subscription_count(), 1);

    pool.disconnect().await.expect("disconnect failed");
}

// Releasing the last asset on a secondary shard closes it; the primary persists.
#[rstest]
#[tokio::test]
async fn pool_unsubscribe_closes_empty_secondary_shard() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let pool = connect_market_pool(addr, false, 1).await;
    let handle = pool.handle();

    handle
        .subscribe_market(vec!["a".to_string()])
        .await
        .expect("subscribe a");
    handle
        .subscribe_market(vec!["b".to_string()])
        .await
        .expect("subscribe b");
    assert_eq!(pool.connection_count(), 2);

    handle
        .unsubscribe_market(vec!["b".to_string()])
        .await
        .expect("unsubscribe b");

    assert_eq!(pool.connection_count(), 1, "empty secondary must close");
    assert_eq!(pool.subscription_count(), 1);
    wait_for_connection_count(&state, 1, Duration::from_secs(5)).await;

    pool.disconnect().await.expect("disconnect failed");
}

// A closed secondary is reopened fresh when capacity is needed again.
#[rstest]
#[tokio::test]
async fn pool_resubscribe_reopens_secondary_after_close() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let pool = connect_market_pool(addr, false, 1).await;
    let handle = pool.handle();

    handle
        .subscribe_market(vec!["a".to_string(), "b".to_string()])
        .await
        .expect("subscribe a and b");
    assert_eq!(pool.connection_count(), 2);

    handle
        .unsubscribe_market(vec!["b".to_string()])
        .await
        .expect("unsubscribe b");
    assert_eq!(pool.connection_count(), 1);

    handle
        .subscribe_market(vec!["c".to_string()])
        .await
        .expect("subscribe c");
    assert_eq!(
        pool.connection_count(),
        2,
        "secondary reopens for new capacity"
    );
    wait_for_connection_count(&state, 2, Duration::from_secs(5)).await;

    pool.disconnect().await.expect("disconnect failed");
}

// New-market discovery is sent exactly once, on the primary shard only, even after
// a secondary shard opens.
#[rstest]
#[tokio::test]
async fn pool_new_market_discovery_subscribed_once() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let pool = connect_market_pool(addr, true, 1).await;

    pool.subscribe_new_markets_feed()
        .await
        .expect("discovery subscribe");
    pool.handle()
        .subscribe_market(vec!["a".to_string(), "b".to_string()])
        .await
        .expect("subscribe a and b");

    assert_eq!(pool.connection_count(), 2);
    wait_for_unique_subscribed_count(&state, 2, Duration::from_secs(5)).await;
    assert_eq!(
        count_discovery_payloads(&state).await,
        1,
        "discovery must be sent exactly once across all shards",
    );
    let payloads = state.received_market_payloads.lock().await;

    let asset_payloads: Vec<&Value> = payloads
        .iter()
        .filter(|payload| {
            payload
                .get("assets_ids")
                .and_then(Value::as_array)
                .is_some_and(|ids| !ids.is_empty())
        })
        .collect();

    assert_eq!(asset_payloads.len(), 2);
    assert!(asset_payloads.iter().all(|payload| {
        payload
            .get("custom_feature_enabled")
            .and_then(Value::as_bool)
            == Some(true)
    }));
    drop(payloads);

    pool.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn pool_primary_reconnect_replays_discovery_without_assets() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let pool = connect_market_pool(addr, true, 200).await;

    state.drop_next_connection.store(true, Ordering::Relaxed);
    pool.subscribe_new_markets_feed()
        .await
        .expect("discovery subscribe");

    wait_until_async(
        || {
            let state = state.clone();
            async move { count_discovery_payloads(&state).await >= 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    let payloads = state.received_market_payloads.lock().await.clone();

    let discovery_payloads: Vec<Value> = payloads
        .iter()
        .filter(|payload| {
            payload
                .get("assets_ids")
                .and_then(Value::as_array)
                .is_some_and(|ids| ids.is_empty())
        })
        .cloned()
        .collect();

    let expected = json!({
        "assets_ids": [],
        "type": "market",
        "initial_dump": true,
        "custom_feature_enabled": true,
    });
    assert_eq!(discovery_payloads, vec![expected.clone(), expected],);
    assert_eq!(pool.connection_count(), 1);

    pool.disconnect().await.expect("disconnect failed");
}

// A dropped primary connection reconnects and replays its own assets with no extra
// shard; secondary shards are independent connections with their own replay state.
#[rstest]
#[tokio::test]
async fn pool_primary_reconnect_replays_assets() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let pool = connect_market_pool(addr, false, 200).await;
    let handle = pool.handle();

    handle
        .subscribe_market(vec!["a".to_string(), "b".to_string()])
        .await
        .expect("subscribe a and b");
    wait_for_unique_subscribed_count(&state, 2, Duration::from_secs(5)).await;

    state.drop_next_connection.store(true, Ordering::Relaxed);
    handle
        .subscribe_market(vec!["c".to_string()])
        .await
        .expect("subscribe c triggers drop");

    // After reconnect the shard replays all three assets; the pool keeps one shard.
    wait_for_unique_subscribed_count(&state, 3, Duration::from_secs(10)).await;
    assert_eq!(pool.connection_count(), 1);
    assert_eq!(pool.subscription_count(), 3);

    pool.disconnect().await.expect("disconnect failed");
}

#[rstest]
#[tokio::test]
async fn pool_primary_reconnect_replays_assets_and_discovery_together() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let pool = connect_market_pool(addr, true, 200).await;
    let handle = pool.handle();

    pool.subscribe_new_markets_feed()
        .await
        .expect("discovery subscribe");
    handle
        .subscribe_market(vec!["a".to_string(), "b".to_string()])
        .await
        .expect("subscribe a and b");
    wait_for_unique_subscribed_count(&state, 2, Duration::from_secs(5)).await;

    state.drop_next_connection.store(true, Ordering::Relaxed);
    handle
        .subscribe_market(vec!["c".to_string()])
        .await
        .expect("subscribe c triggers drop");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .received_market_payloads
                    .lock()
                    .await
                    .iter()
                    .any(|payload| {
                        payload.get("type").and_then(Value::as_str) == Some("market")
                            && payload.get("assets_ids") == Some(&json!(["a", "b", "c"]))
                    })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let payloads = state.received_market_payloads.lock().await;

    let replay = payloads
        .iter()
        .find(|payload| {
            payload.get("type").and_then(Value::as_str) == Some("market")
                && payload.get("assets_ids") == Some(&json!(["a", "b", "c"]))
        })
        .expect("combined reconnect replay payload");

    assert_eq!(
        replay,
        &json!({
            "assets_ids": ["a", "b", "c"],
            "type": "market",
            "initial_dump": true,
            "custom_feature_enabled": true,
        }),
    );
    assert_eq!(pool.connection_count(), 1);
    assert_eq!(pool.subscription_count(), 3);
    drop(payloads);

    pool.disconnect().await.expect("disconnect failed");
}

mod reconnect_marker {
    use axum::extract::ws::Message as AxumWsMessage;
    use nautilus_network::RECONNECTED;

    use super::*;

    async fn handle_upgrade(ws: WebSocketUpgrade) -> Response {
        ws.on_upgrade(handle_socket)
    }

    async fn handle_socket(mut socket: WebSocket) {
        let _ = socket
            .send(AxumWsMessage::Text(RECONNECTED.to_string().into()))
            .await;
    }

    async fn start_test_server() -> SocketAddr {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind test websocket server");
        let addr = listener.local_addr().expect("test websocket address");
        let router = Router::new().route("/ws", get(handle_upgrade));
        tokio::spawn(async move {
            axum::serve(listener, router)
                .await
                .expect("test websocket server failed");
        });

        addr
    }

    #[rstest]
    #[tokio::test]
    async fn connect_forwards_reconnected_message_to_receiver() {
        let addr = start_test_server().await;
        let mut client = PolymarketWebSocketClient::new_market(
            Some(format!("ws://{addr}/ws")),
            false,
            TransportBackend::default(),
        );

        client.connect().await.expect("connect websocket client");

        let message =
            tokio::time::timeout(tokio::time::Duration::from_secs(2), client.next_message())
                .await
                .expect("wait for websocket message");

        assert!(matches!(
            message,
            Some(PolymarketWsMessage::Reconnected { .. })
        ));

        client
            .disconnect()
            .await
            .expect("disconnect websocket client");
    }
}

mod snapshot_cycle {
    use futures_util::{SinkExt, StreamExt};
    use nautilus_live::book::snapshot::SnapshotGate;
    use nautilus_polymarket::websocket::{handler::CycleMarketOutcome, messages::MarketWsMessage};
    use tokio_tungstenite::tungstenite::Message;
    use tokio_util::sync::CancellationToken;

    use super::*;

    #[rstest]
    #[tokio::test]
    async fn cycle_recovers_snapshot_that_duplicate_subscribe_misses() {
        let snapshot = include_str!("../../test_data/ws_market_book_msg.json");
        let url = snapshot_gated_server(snapshot).await;
        let mut client =
            PolymarketWebSocketClient::new_market(Some(url), false, TransportBackend::Tungstenite);
        client.connect().await.unwrap();
        let handle = client.clone_subscription_handle();
        let assets = vec![TEST_ASSET_ID.to_string()];
        handle.subscribe_market(assets.clone()).await.unwrap();
        let first = next_market_message(&mut client).await;

        let MarketWsMessage::Book(first) = first else {
            panic!("expected initial book")
        };

        assert_eq!(first.asset_id.as_str(), TEST_ASSET_ID);
        handle.subscribe_market(assets.clone()).await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(500), next_market_message(&mut client))
                .await
                .is_err()
        );
        let (responder, response) = tokio::sync::oneshot::channel();
        handle
            .cycle_market_subscription(
                assets,
                CancellationToken::new(),
                responder,
                SnapshotGate::default(),
            )
            .await
            .unwrap();
        let outcome = tokio::time::timeout(Duration::from_secs(5), response)
            .await
            .unwrap()
            .unwrap();
        let recovered = next_market_message(&mut client).await;

        let MarketWsMessage::Book(recovered) = recovered else {
            panic!("expected recovered book")
        };

        assert_eq!(recovered, first);
        assert!(matches!(outcome, CycleMarketOutcome::Completed));
        assert_eq!(client.subscription_count(), 1);
        client.disconnect().await.unwrap();
    }

    async fn next_market_message(client: &mut PolymarketWebSocketClient) -> MarketWsMessage {
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match client.next_message().await {
                    Some(PolymarketWsMessage::Market(message)) => return message,
                    Some(_) => {}
                    None => panic!("market socket closed before the expected message"),
                }
            }
        })
        .await
        .unwrap()
    }

    /// Scripted venue: a subscribe only yields a snapshot when the venue-side
    /// state flips from unsubscribed. This reproduces the live finding that a
    /// duplicate mid-connection subscribe receives no snapshot.
    async fn snapshot_gated_server(snapshot: &'static str) -> String {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind snapshot-gated server");
        let addr = listener.local_addr().expect("snapshot-gated address");
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept websocket client");
            let mut socket = tokio_tungstenite::accept_async(stream)
                .await
                .expect("accept websocket handshake");
            let mut subscribed = false;

            while let Some(message) = socket.next().await {
                match message.expect("read websocket message") {
                    Message::Text(text) => {
                        let Ok(value) = serde_json::from_str::<Value>(&text) else {
                            continue;
                        };

                        let operation = value.get("operation").and_then(Value::as_str);
                        let is_initial =
                            value.get("type").and_then(Value::as_str) == Some("market");

                        if operation == Some("unsubscribe") {
                            subscribed = false;
                        } else if (operation == Some("subscribe") || is_initial) && !subscribed {
                            subscribed = true;
                            socket
                                .send(Message::Text(snapshot.into()))
                                .await
                                .expect("send gated snapshot");
                        }
                    }
                    Message::Close(_) => break,
                    _ => {}
                }
            }
        });

        format!("ws://{addr}")
    }
}
