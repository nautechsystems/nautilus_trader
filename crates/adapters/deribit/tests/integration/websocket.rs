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

//! Integration tests for the Deribit WebSocket client using a mock Axum server.

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::{Duration, Instant},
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
use futures_util::{StreamExt, pin_mut};
use nautilus_common::testing::wait_until_async;
use nautilus_core::{AtomicSet, UnixNanos};
use nautilus_deribit::{
    common::{
        consts::{DERIBIT_VENUE, DERIBIT_WS_SUBSCRIPTION_KEY, DERIBIT_WS_SUBSCRIPTION_QUOTA},
        enums::DeribitEnvironment,
    },
    data_types::DeribitVolatilityIndex,
    websocket::{
        auth::DERIBIT_DATA_SESSION_NAME,
        client::DeribitWebSocketClient,
        enums::DeribitUpdateInterval,
        handler::{DeribitWsFeedHandler, HandlerCommand},
        messages::{DeribitOrderParams, NautilusWsMessage},
    },
};
use nautilus_live::{
    book::conformance::BookStreamChecker,
    socket::{SocketControl, SocketReconnectRegistry, SocketReconnectRequestOutcome},
};
use nautilus_model::{
    data::Data,
    enums::{AggressorSide, BookType, OrderSide},
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, StrategyId, Symbol, TradeId, TraderId,
    },
    instruments::{CryptoPerpetual, InstrumentAny},
    types::{Currency, Price, Quantity},
};
use nautilus_network::websocket::{
    AuthTracker, SubscriptionState, TransportBackend, WebSocketClient, WebSocketConfig,
    channel_message_handler,
};
use parking_lot::Mutex;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use serde_json::{Value, json};
use ustr::Ustr;

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

/// Creates a mock BTC-PERPETUAL instrument for testing.
fn create_btc_perpetual() -> InstrumentAny {
    InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(InstrumentId::new(
                Symbol::from("BTC-PERPETUAL"),
                *DERIBIT_VENUE,
            ))
            .raw_symbol(Symbol::from("BTC-PERPETUAL"))
            .base_currency(Currency::BTC())
            .quote_currency(Currency::USD())
            .settlement_currency(Currency::BTC())
            .is_inverse(false)
            .price_precision(1)
            .size_precision(0)
            .price_increment(Price::new(0.5, 1))
            .size_increment(Quantity::new(1.0, 0))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn load_test_instruments() -> Vec<InstrumentAny> {
    vec![create_btc_perpetual()]
}

/// Book frames for gap-recovery tests: the first subscribe sends a snapshot, a linked
/// delta, then a gapped delta; every resubscribe sends a fresh snapshot episode.
fn book_gap_frames(n: usize, channel: &str, snapshot: &Value, delta: &Value) -> Vec<Value> {
    let with_ids = |frame: &Value, change_id: u64, prev_change_id: Option<u64>| {
        let mut frame = frame.clone();
        frame["params"]["channel"] = json!(channel);
        frame["params"]["data"]["change_id"] = json!(change_id);
        if let Some(prev) = prev_change_id {
            frame["params"]["data"]["prev_change_id"] = json!(prev);
        }

        frame
    };

    let mut delta = delta.clone();
    delta["params"]["data"]["bids"][1][1] = json!(42497.5);

    if n == 0 {
        vec![
            with_ids(snapshot, 100, None),
            with_ids(&delta, 103, Some(100)),
            with_ids(&delta, 105, Some(104)),
        ]
    } else {
        vec![
            with_ids(snapshot, 200, None),
            with_ids(&delta, 201, Some(200)),
        ]
    }
}

async fn send_book_gap_frames(
    socket: &mut WebSocket,
    state: &TestServerState,
    channel: &str,
    snapshot: &Value,
    delta: &Value,
) {
    let n = state.book_subscribe_count.fetch_add(1, Ordering::Relaxed);
    let frames = book_gap_frames(n, channel, snapshot, delta);
    for frame in frames {
        if socket
            .send(Message::Text(frame.to_string().into()))
            .await
            .is_err()
        {
            break;
        }
    }
}

async fn send_raw_market_data(
    socket: &mut WebSocket,
    state: &TestServerState,
    channels: &[String],
    book_snapshot: &Value,
    book_delta: &Value,
    trades: &Value,
) {
    for channel in channels {
        match channel.as_str() {
            "book.BTC-PERPETUAL.raw" if state.book_gap_mode.load(Ordering::Relaxed) => {
                send_book_gap_frames(socket, state, channel, book_snapshot, book_delta).await;
            }
            "trades.BTC-PERPETUAL.raw" => {
                let mut payload = trades.clone();
                payload["params"]["channel"] = json!(channel);

                if socket
                    .send(Message::Text(payload.to_string().into()))
                    .await
                    .is_err()
                {
                    break;
                }
            }
            _ => {}
        }
    }
}

#[derive(Clone, Default)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    connection_total: Arc<AtomicUsize>,
    close_frames: Arc<AtomicUsize>,
    requests: Arc<tokio::sync::Mutex<Vec<(usize, String)>>>,
    request_times: Arc<tokio::sync::Mutex<Vec<Instant>>>,
    subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    subscription_events: Arc<tokio::sync::Mutex<Vec<(String, bool)>>>,
    unsubscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    heartbeat_enabled: Arc<AtomicBool>,
    test_request_count: Arc<AtomicUsize>,
    test_response_count: Arc<AtomicUsize>,
    disconnect_trigger: Arc<AtomicBool>,
    fail_next_subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    drop_next_connection: Arc<AtomicBool>,
    send_test_request: Arc<AtomicBool>,
    // Authentication state
    auth_request_count: Arc<AtomicUsize>,
    auth_scopes: Arc<tokio::sync::Mutex<Vec<String>>>,
    is_authenticated: Arc<AtomicBool>,
    fail_next_auth: Arc<AtomicBool>,
    auth_expires_in: Arc<tokio::sync::Mutex<u64>>,
    suppress_private_subscribe_ack: Arc<AtomicBool>,
    book_gap_mode: Arc<AtomicBool>,
    book_subscribe_count: Arc<AtomicUsize>,
}

impl TestServerState {
    async fn subscription_events(&self) -> Vec<(String, bool)> {
        self.subscription_events.lock().await.clone()
    }

    async fn subscription_methods(&self, channel: &str) -> Vec<String> {
        let channels = json!([channel]);
        self.requests
            .lock()
            .await
            .iter()
            .map(|(_, request)| serde_json::from_str::<Value>(request).unwrap())
            .filter(|request| request["params"]["channels"] == channels)
            .map(|request| request["method"].as_str().unwrap().to_string())
            .collect()
    }

    async fn clear_subscription_events(&self) {
        self.subscription_events.lock().await.clear();
    }
}

async fn handle_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<TestServerState>>,
) -> Response {
    ws.max_message_size(32_000)
        .on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: Arc<TestServerState>) {
    let connection = state.connection_total.fetch_add(1, Ordering::Relaxed) + 1;

    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    // Load test data payloads
    let trades_payload = load_json("ws_trades.json");
    let book_snapshot_payload = load_json("ws_book_snapshot.json");
    let book_delta_payload = load_json("ws_book_delta.json");
    let ticker_payload = load_json("ws_ticker.json");
    let quote_payload = load_json("ws_quote.json");
    let chart_payload = load_json("ws_chart.json");
    let volatility_index_payload = load_json("ws_volatility_index.json");

    // Create a second chart payload with a later timestamp for emit-on-next pattern
    let mut chart_payload_next = chart_payload.clone();
    if let Some(data) = chart_payload_next
        .get_mut("params")
        .and_then(|p| p.get_mut("data"))
        && let Some(tick) = data.get("tick").and_then(|t| t.as_u64())
    {
        data["tick"] = json!(tick + 60000); // Next minute
    }

    while let Some(message) = socket.recv().await {
        let Ok(message) = message else { break };

        // Check for disconnect trigger
        if state.disconnect_trigger.load(Ordering::Relaxed) {
            let _ = socket.send(Message::Close(None)).await;
            break;
        }

        match message {
            Message::Text(text) => {
                // Parse JSON-RPC request
                let Ok(payload) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                let method = payload.get("method").and_then(|m| m.as_str());
                let id = payload.get("id").and_then(|i| i.as_u64());

                state
                    .requests
                    .lock()
                    .await
                    .push((connection, text.to_string()));

                state.request_times.lock().await.push(Instant::now());

                match method {
                    Some("public/subscribe") => {
                        if let Some(params) = payload.get("params")
                            && let Some(channels) =
                                params.get("channels").and_then(|c| c.as_array())
                        {
                            let mut subscribed_channels = Vec::new();
                            let fail_list = state.fail_next_subscriptions.lock().await.clone();

                            for channel in channels {
                                if let Some(channel_str) = channel.as_str() {
                                    let should_fail =
                                        fail_list.iter().any(|i: &String| i == channel_str);

                                    state
                                        .subscription_events
                                        .lock()
                                        .await
                                        .push((channel_str.to_string(), !should_fail));
                                    if !should_fail {
                                        subscribed_channels.push(channel_str.to_string());
                                        state
                                            .subscriptions
                                            .lock()
                                            .await
                                            .push(channel_str.to_string());
                                    }
                                }
                            }

                            // Send subscription response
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

                            // Send test data based on channel type
                            for channel in &subscribed_channels {
                                let data_payload = if channel.starts_with("trades.") {
                                    Some(&trades_payload)
                                } else if channel.starts_with("book.") {
                                    if state.book_gap_mode.load(Ordering::Relaxed) {
                                        send_book_gap_frames(
                                            &mut socket,
                                            &state,
                                            channel,
                                            &book_snapshot_payload,
                                            &book_delta_payload,
                                        )
                                        .await;

                                        None
                                    } else {
                                        // Send snapshot first, then delta
                                        if socket
                                            .send(Message::Text(
                                                book_snapshot_payload.to_string().into(),
                                            ))
                                            .await
                                            .is_err()
                                        {
                                            break;
                                        }

                                        Some(&book_delta_payload)
                                    }
                                } else if channel.starts_with("ticker.") {
                                    Some(&ticker_payload)
                                } else if channel.starts_with("quote.") {
                                    Some(&quote_payload)
                                } else if channel.starts_with("chart.trades.") {
                                    // For chart subscriptions, send two bars to trigger emit-on-next
                                    if socket
                                        .send(Message::Text(chart_payload.to_string().into()))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }

                                    Some(&chart_payload_next)
                                } else if channel.starts_with("deribit_volatility_index.") {
                                    Some(&volatility_index_payload)
                                } else {
                                    None
                                };

                                if let Some(payload) = data_payload
                                    && socket
                                        .send(Message::Text(payload.to_string().into()))
                                        .await
                                        .is_err()
                                {
                                    break;
                                }
                            }

                            // Check if we should drop the connection after subscription
                            if state.drop_next_connection.swap(false, Ordering::Relaxed) {
                                let _ = socket.send(Message::Close(None)).await;
                                break;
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
                                        .unsubscriptions
                                        .lock()
                                        .await
                                        .push(channel_str.to_string());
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
                        if payload["params"]["interval"].is_u64() {
                            state.heartbeat_enabled.store(true, Ordering::Relaxed);

                            let response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": "ok",
                                "testnet": true
                            });

                            if socket
                                .send(Message::Text(response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }

                            // Send test_request if configured
                            if state.send_test_request.load(Ordering::Relaxed) {
                                let test_request = json!({
                                    "jsonrpc": "2.0",
                                    "method": "heartbeat",
                                    "params": {
                                        "type": "test_request"
                                    }
                                });
                                state.test_request_count.fetch_add(1, Ordering::Relaxed);

                                if socket
                                    .send(Message::Text(test_request.to_string().into()))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    Some("public/auth") => {
                        // Handle authentication request
                        state.auth_request_count.fetch_add(1, Ordering::Relaxed);

                        // Check if we should fail auth
                        if state.fail_next_auth.swap(false, Ordering::Relaxed) {
                            let error_response = json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": {
                                    "code": 13004,
                                    "message": "invalid_credentials"
                                },
                                "testnet": true
                            });

                            if socket
                                .send(Message::Text(error_response.to_string().into()))
                                .await
                                .is_err()
                            {
                                break;
                            }

                            continue;
                        }

                        // Extract scope from params
                        let scope = payload
                            .get("params")
                            .and_then(|p| p.get("scope"))
                            .and_then(|s| s.as_str())
                            .unwrap_or("connection")
                            .to_string();

                        state.auth_scopes.lock().await.push(scope.clone());
                        state.is_authenticated.store(true, Ordering::Relaxed);

                        // Get configured expires_in or default to 900
                        let expires_in = {
                            let exp = state.auth_expires_in.lock().await;
                            if *exp > 0 { *exp } else { 900 }
                        };

                        let auth_response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": {
                                "access_token": "mock_access_token_12345",
                                "refresh_token": "mock_refresh_token_67890",
                                "expires_in": expires_in,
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
                        // Client responding to test_request
                        state.test_response_count.fetch_add(1, Ordering::Relaxed);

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

                        // Send heartbeat acknowledgment
                        let heartbeat = json!({
                            "jsonrpc": "2.0",
                            "method": "heartbeat",
                            "params": {
                                "type": "heartbeat"
                            }
                        });

                        if socket
                            .send(Message::Text(heartbeat.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some(
                        "private/buy"
                        | "private/sell"
                        | "private/edit"
                        | "private/cancel"
                        | "private/cancel_all_by_instrument",
                    ) => {
                        let error_response = json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {"code": 10009, "message": "not_enough_funds"},
                            "testnet": true
                        });

                        if socket
                            .send(Message::Text(error_response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                    Some("private/subscribe") => {
                        // Suppress ACK to simulate a lost/rejected subscription
                        if state.suppress_private_subscribe_ack.load(Ordering::Relaxed) {
                            continue;
                        }

                        if let Some(params) = payload.get("params")
                            && let Some(channels) =
                                params.get("channels").and_then(|c| c.as_array())
                        {
                            let mut subscribed_channels = Vec::new();
                            let fail_list = state.fail_next_subscriptions.lock().await.clone();

                            for channel in channels {
                                if let Some(channel_str) = channel.as_str() {
                                    let should_fail =
                                        fail_list.iter().any(|i: &String| i == channel_str);

                                    state
                                        .subscription_events
                                        .lock()
                                        .await
                                        .push((channel_str.to_string(), !should_fail));
                                    if !should_fail {
                                        subscribed_channels.push(channel_str.to_string());
                                        state
                                            .subscriptions
                                            .lock()
                                            .await
                                            .push(channel_str.to_string());
                                    }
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

                            send_raw_market_data(
                                &mut socket,
                                &state,
                                &subscribed_channels,
                                &book_snapshot_payload,
                                &book_delta_payload,
                                &trades_payload,
                            )
                            .await;
                        }
                    }
                    _ => {}
                }
            }
            // Inner if consumes `data`, cannot hoist into a match guard
            #[allow(clippy::collapsible_match)]
            Message::Ping(data) => {
                if socket.send(Message::Pong(data)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => {
                state.close_frames.fetch_add(1, Ordering::Relaxed);
                break;
            }
            _ => {}
        }
    }

    // Cleanup on disconnect
    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

async fn start_ws_server(state: Arc<TestServerState>) -> SocketAddr {
    let router = Router::new()
        .route("/ws/api/v2", get(handle_ws_upgrade))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("failed to bind websocket listener");
    let addr = listener.local_addr().expect("missing local addr");
    tokio::spawn(async move {
        axum::serve(listener, router)
            .await
            .expect("websocket server failed");
    });

    addr
}

fn create_test_client(ws_url: &str) -> DeribitWebSocketClient {
    DeribitWebSocketClient::new(
        Some(ws_url.to_string()),
        None,                        // api_key
        None,                        // api_secret
        30,                          // heartbeat_interval
        None,                        // auth_timeout_secs
        DeribitEnvironment::Testnet, // environment,
        TransportBackend::default(),
        None, // proxy_url
    )
    .expect("failed to construct deribit websocket client")
}

/// Creates a test client that explicitly has no credentials.
///
/// Does NOT fall back to environment variables.
fn create_test_client_without_credentials(ws_url: &str) -> DeribitWebSocketClient {
    DeribitWebSocketClient::new_unauthenticated(
        Some(ws_url.to_string()),
        30,
        DeribitEnvironment::Testnet,
    )
    .expect("failed to construct deribit websocket client")
}

async fn connect_and_wait(client: &mut DeribitWebSocketClient) {
    client.connect().await.expect("connect failed");
    client
        .wait_until_active(5.0)
        .await
        .expect("client inactive");
}

async fn wait_for_subscription_event(
    state: &Arc<TestServerState>,
    prefix: &'static str,
    expected_success: bool,
) {
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscription_events()
                    .await
                    .iter()
                    .any(|(ch, ok)| ch.starts_with(prefix) && *ok == expected_success)
            }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[tokio::test]
async fn test_websocket_connection() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    client.connect().await.expect("connect failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.connection_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(client.is_active());

    client.close().await.expect("close failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.connection_count.lock().await == 0 }
        },
        Duration::from_secs(5),
    )
    .await;
}

#[tokio::test]
async fn test_wait_until_active_timeout() {
    let client = DeribitWebSocketClient::new(
        Some("ws://127.0.0.1:0/ws/api/v2".to_string()),
        None,                        // api_key
        None,                        // api_secret
        30,                          // heartbeat_interval
        None,                        // auth_timeout_secs
        DeribitEnvironment::Testnet, // environment,
        TransportBackend::default(),
        None, // proxy_url
    )
    .expect("construct client");

    let result = client.wait_until_active(0.1).await;
    assert!(result.is_err(), "expected timeout error");
}

#[tokio::test]
async fn test_order_command_send_failure_emits_one_rejection() {
    let signal = Arc::new(AtomicBool::new(false));
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (_raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
    let (out_tx, mut out_rx) = tokio::sync::mpsc::unbounded_channel();

    let mut handler = DeribitWsFeedHandler::new(
        signal.clone(),
        cmd_rx,
        raw_rx,
        out_tx,
        AuthTracker::new(),
        SubscriptionState::new('.'),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        Some(AccountId::from("DERIBIT-001")),
        true,
        Arc::new(Mutex::new(Vec::new())),
    );

    let handle = tokio::spawn(async move { handler.next().await });
    cmd_tx
        .send(HandlerCommand::Buy {
            causation_id: None,
            params: DeribitOrderParams {
                instrument_name: "BTC-PERPETUAL".to_string(),
                amount: Decimal::new(1, 0),
                order_type: "limit".to_string(),
                label: Some("ws-send-fail-test-001".to_string()),
                price: Some(Decimal::new(50_000, 0)),
                time_in_force: Some("good_til_cancelled".to_string()),
                post_only: Some(true),
                reject_post_only: Some(true),
                reduce_only: None,
                trigger_price: None,
                trigger: None,
                max_show: None,
                valid_until: None,
            },
            client_order_id: ClientOrderId::new("ws-send-fail-test-001"),
            trader_id: TraderId::from("TESTER-001"),
            strategy_id: StrategyId::from("S-001"),
            instrument_id: InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
        })
        .unwrap();

    let message = tokio::time::timeout(Duration::from_millis(300), out_rx.recv())
        .await
        .expect("handler send failure should emit")
        .expect("event channel closed");

    let NautilusWsMessage::OrderRejected(rejected) = message else {
        panic!("expected one OrderRejected, was {message:?}");
    };

    assert_eq!(rejected.client_order_id.as_str(), "ws-send-fail-test-001");
    assert_eq!(rejected.reason.as_str(), "not connected");
    assert!(!rejected.due_post_only);
    assert!(
        out_rx.try_recv().is_err(),
        "handler send failure should emit one rejection"
    );

    signal.store(true, Ordering::Relaxed);
    assert!(handle.await.unwrap().is_none());
}

#[tokio::test]
async fn test_is_active_and_is_closed_states() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let mut client = create_test_client(&ws_url);

    // Before connect
    assert!(!client.is_active());

    // After connect
    client.connect().await.expect("connect failed");
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.connection_count.lock().await == 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(client.is_active());
    assert!(!client.is_closed());

    // After close
    client.close().await.expect("close failed");

    wait_until_async(
        || {
            let client = client.clone();
            async move { client.is_closed() }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(client.is_closed());
}

#[rstest]
#[case::raw(
    Some(DeribitUpdateInterval::Raw),
    "trades.BTC-PERPETUAL.raw",
    "private/subscribe"
)]
#[case::aggregated(None, "trades.BTC-PERPETUAL.100ms", "public/subscribe")]
#[tokio::test]
async fn test_trades_subscription_flow(
    #[case] interval: Option<DeribitUpdateInterval>,
    #[case] channel: &'static str,
    #[case] subscribe: &'static str,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_authenticated_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;
    if interval == Some(DeribitUpdateInterval::Raw) {
        client.authenticate(None).await.unwrap();
    }

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    client
        .subscribe_trades(instrument_id, interval)
        .await
        .expect("subscribe failed");

    // Verify subscription event recorded
    wait_for_subscription_event(&state, channel, true).await;

    // Receive trade data from stream
    let stream = client.stream().unwrap();
    pin_mut!(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("no message received")
        .expect("stream ended unexpectedly");

    let NautilusWsMessage::Data(data) = message else {
        panic!("expected trade data, was {message:?}");
    };

    let [Data::Trade(first), Data::Trade(second)] = data.as_slice() else {
        panic!("expected both trades, was {data:?}");
    };

    assert_eq!(first.instrument_id, instrument_id);
    assert_eq!(first.trade_id, TradeId::from("403691824"));
    assert_eq!(first.price, Price::from("92294.5"));
    assert_eq!(first.size, Quantity::from(10));
    assert_eq!(first.aggressor_side, AggressorSide::Sell);
    assert_eq!(first.ts_event, UnixNanos::from(1_765_531_356_452_000_000));
    assert_eq!(second.instrument_id, instrument_id);
    assert_eq!(second.trade_id, TradeId::from("403691825"));
    assert_eq!(second.price, Price::from("92288.5"));
    assert_eq!(second.size, Quantity::from(750));
    assert_eq!(second.aggressor_side, AggressorSide::Sell);
    assert_eq!(second.ts_event, UnixNanos::from(1_765_531_356_452_000_000));
    assert_eq!(state.subscription_methods(channel).await, [subscribe]);

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_book_subscription_snapshot() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    client
        .subscribe_book(instrument_id, None)
        .await
        .expect("subscribe failed");

    // Verify subscription event recorded
    wait_for_subscription_event(&state, "book.", true).await;

    // Receive book data from stream (should receive snapshot first)
    let stream = client.stream().unwrap();
    pin_mut!(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("no message received")
        .expect("stream ended unexpectedly");

    match message {
        NautilusWsMessage::Deltas(deltas) => {
            assert!(!deltas.deltas.is_empty(), "expected book deltas");
        }
        other => panic!("unexpected message: {other:?}"),
    }

    client.close().await.expect("close failed");
}

#[rstest]
#[case::raw(
    Some(DeribitUpdateInterval::Raw),
    "book.BTC-PERPETUAL.raw",
    ["private/subscribe", "private/unsubscribe", "private/subscribe"],
)]
#[case::aggregated(
    None,
    "book.BTC-PERPETUAL.100ms",
    ["public/subscribe", "public/unsubscribe", "public/subscribe"],
)]
#[tokio::test]
async fn test_book_gap_recovery_emits_valid_stream(
    #[case] interval: Option<DeribitUpdateInterval>,
    #[case] channel: &'static str,
    #[case] methods: [&'static str; 3],
) {
    let state = Arc::new(TestServerState::default());
    state.book_gap_mode.store(true, Ordering::Relaxed);
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_authenticated_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;
    if interval == Some(DeribitUpdateInterval::Raw) {
        client.authenticate(None).await.unwrap();
    }

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    client
        .subscribe_book(instrument_id, interval)
        .await
        .expect("subscribe failed");

    let mut checker = BookStreamChecker::new(BookType::L2_MBP, true);
    checker.open(instrument_id);

    let stream = client.stream().unwrap();
    pin_mut!(stream);

    let snapshot_bids = BTreeMap::from([
        (dec!(42500.0), dec!(1000)),
        (dec!(42499.5), dec!(500)),
        (dec!(42499.0), dec!(750)),
        (dec!(42498.5), dec!(1200)),
        (dec!(42498.0), dec!(800)),
    ]);
    let snapshot_asks = BTreeMap::from([
        (dec!(42501.0), dec!(800)),
        (dec!(42501.5), dec!(600)),
        (dec!(42502.0), dec!(400)),
        (dec!(42502.5), dec!(900)),
        (dec!(42503.0), dec!(550)),
    ]);
    let mut bids = snapshot_bids.clone();
    bids.extend([(dec!(42500.0), dec!(950)), (dec!(42497.5), dec!(300))]);
    let mut asks = snapshot_asks.clone();
    asks.remove(&dec!(42501.0));
    asks.insert(dec!(42501.5), dec!(700));

    let mut sequences = Vec::new();
    while sequences.len() < 4 {
        let message = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("timed out waiting for book data")
            .expect("stream ended unexpectedly");

        let NautilusWsMessage::Deltas(deltas) = message else {
            panic!("unexpected message: {message:?}");
        };

        checker
            .apply(&deltas)
            .expect("book stream broke the contract");

        let (expected_bids, expected_asks) = match deltas.sequence {
            100 | 200 => (&snapshot_bids, &snapshot_asks),
            103 | 201 => (&bids, &asks),
            sequence => panic!("unexpected book sequence {sequence}"),
        };

        checker
            .verify(instrument_id, 10, expected_bids, expected_asks)
            .unwrap();

        sequences.push(deltas.sequence);
    }

    assert_eq!(sequences, vec![100, 103, 200, 201]);
    assert_eq!(checker.coverage(), (2, 2));
    assert_eq!(state.subscription_methods(channel).await, methods);

    client
        .unsubscribe_book(instrument_id, interval)
        .await
        .expect("unsubscribe failed");
    checker.close(instrument_id);

    let quiet = tokio::time::timeout(Duration::from_secs(2), stream.next()).await;
    assert!(quiet.is_err(), "unexpected output after close: {quiet:?}");

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_ticker_subscription_flow() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);

    // Set mark price subs so handler emits MarkPriceUpdate from ticker
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let mark_price_subs = Arc::new(AtomicSet::new());
    mark_price_subs.insert(instrument_id);
    client.set_mark_price_subs(mark_price_subs);

    connect_and_wait(&mut client).await;

    client
        .subscribe_ticker(instrument_id, None)
        .await
        .expect("subscribe failed");

    // Verify subscription event recorded
    wait_for_subscription_event(&state, "ticker.", true).await;

    // Receive ticker data from stream
    let stream = client.stream().unwrap();
    pin_mut!(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("no message received")
        .expect("stream ended unexpectedly");

    match message {
        NautilusWsMessage::Data(data) => {
            assert!(!data.is_empty(), "expected ticker payload");
        }
        other => panic!("unexpected message: {other:?}"),
    }

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_ticker_subscription_emits_index_price_update() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);

    // Set index price subs so handler emits IndexPriceUpdate from ticker
    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    let index_price_subs = Arc::new(AtomicSet::new());
    index_price_subs.insert(instrument_id);
    client.set_index_price_subs(index_price_subs);

    connect_and_wait(&mut client).await;

    client
        .subscribe_ticker(instrument_id, None)
        .await
        .expect("subscribe failed");

    // Verify subscription event recorded
    wait_for_subscription_event(&state, "ticker.", true).await;

    // Receive ticker data from stream
    let stream = client.stream().unwrap();
    pin_mut!(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("no message received")
        .expect("stream ended unexpectedly");

    match message {
        NautilusWsMessage::Data(data) => {
            assert!(!data.is_empty(), "expected index price payload");
        }
        other => panic!("unexpected message: {other:?}"),
    }

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_quote_subscription_flow() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    client
        .subscribe_quotes(instrument_id)
        .await
        .expect("subscribe failed");

    // Verify subscription event recorded
    wait_for_subscription_event(&state, "quote.", true).await;

    // Receive quote data from stream
    let stream = client.stream().unwrap();
    pin_mut!(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("no message received")
        .expect("stream ended unexpectedly");

    let NautilusWsMessage::Data(data) = message else {
        panic!("expected quote data, was {message:?}");
    };

    let [Data::Quote(quote)] = data.as_slice() else {
        panic!("expected one top-of-book snapshot, was {data:?}");
    };

    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.bid_price, Price::from("92288.0"));
    assert_eq!(quote.ask_price, Price::from("92288.5"));
    assert_eq!(quote.bid_size, Quantity::from(133_440));
    assert_eq!(quote.ask_size, Quantity::from(99_470));
    assert_eq!(quote.ts_event, UnixNanos::from(1_765_541_767_174_000_000));

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_volatility_index_subscription_flow() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    client
        .subscribe_volatility_index("btc_usd")
        .await
        .expect("subscribe failed");

    wait_for_subscription_event(&state, "deribit_volatility_index.", true).await;

    let stream = client.stream().unwrap();
    pin_mut!(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("no message received")
        .expect("stream ended unexpectedly");

    match message {
        NautilusWsMessage::Data(data) => {
            let custom = data
                .iter()
                .find_map(|item| {
                    if let Data::Custom(custom) = item {
                        Some(custom)
                    } else {
                        None
                    }
                })
                .expect("expected custom data payload");

            let dvol = custom
                .data
                .as_any()
                .downcast_ref::<DeribitVolatilityIndex>()
                .expect("expected DeribitVolatilityIndex");
            assert_eq!(dvol.index_name, "btc_usd");
            assert_eq!(dvol.volatility, 129.36);
            assert_eq!(
                custom
                    .data_type
                    .metadata()
                    .as_ref()
                    .and_then(|m| m.get("index_name"))
                    .and_then(|v| v.as_str()),
                Some("btc_usd"),
            );
        }
        other => panic!("unexpected message: {other:?}"),
    }

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_chart_subscription_flow() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    client
        .subscribe_chart(instrument_id, "1")
        .await
        .expect("subscribe failed");

    // Verify subscription event recorded
    wait_for_subscription_event(&state, "chart.trades.", true).await;

    // Receive bar data from stream
    let stream = client.stream().unwrap();
    pin_mut!(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("no message received")
        .expect("stream ended unexpectedly");

    match message {
        NautilusWsMessage::Data(data) => {
            assert!(!data.is_empty(), "expected bar payload");
        }
        other => panic!("unexpected message: {other:?}"),
    }

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_multiple_subscriptions() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    // Subscribe to multiple channels
    client
        .subscribe_trades(instrument_id, None)
        .await
        .expect("subscribe trades failed");
    client
        .subscribe_ticker(instrument_id, None)
        .await
        .expect("subscribe ticker failed");

    // Verify all subscription events recorded
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events
                    .iter()
                    .any(|(ch, ok)| ch.starts_with("trades.") && *ok)
                    && events
                        .iter()
                        .any(|(ch, ok)| ch.starts_with("ticker.") && *ok)
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_unsubscribe() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    // Subscribe
    client
        .subscribe_trades(instrument_id, None)
        .await
        .expect("subscribe failed");

    wait_for_subscription_event(&state, "trades.", true).await;

    // Unsubscribe
    client
        .unsubscribe_trades(instrument_id, None)
        .await
        .expect("unsubscribe failed");

    // Verify unsubscription recorded
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let unsubs = state.unsubscriptions.lock().await;
                unsubs.iter().any(|ch| ch.starts_with("trades."))
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_configured_heartbeat_on_connect_and_reconnect() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let registry = SocketReconnectRegistry::default();
    let client_id = ClientId::from("HEARTBEAT-TEST");
    let endpoint = Ustr::from("heartbeat");
    let control =
        SocketControl::with_registry(client_id, Some(*DERIBIT_VENUE), endpoint, &registry);
    let mut client = DeribitWebSocketClient::new_unauthenticated(
        Some(format!("ws://{addr}/ws/api/v2")),
        37,
        DeribitEnvironment::Testnet,
    )
    .unwrap()
    .with_socket_control(control);
    connect_and_wait(&mut client).await;

    let heartbeat_requests = || async {
        state
            .requests
            .lock()
            .await
            .iter()
            .map(|(connection, request)| {
                (*connection, serde_json::from_str::<Value>(request).unwrap())
            })
            .filter(|(_, request)| request["method"] == "public/set_heartbeat")
            .map(|(connection, request)| (connection, request["params"].clone()))
            .collect::<Vec<_>>()
    };

    wait_until_async(
        || async { state.heartbeat_enabled.load(Ordering::Relaxed) },
        Duration::from_secs(5),
    )
    .await;

    let handle = registry.handle(client_id, endpoint).unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted,
    );

    wait_until_async(
        || async { heartbeat_requests().await.len() >= 2 },
        Duration::from_secs(5),
    )
    .await;
    client.close().await.expect("close failed");

    assert_eq!(
        heartbeat_requests().await,
        vec![(1, json!({"interval": 37})), (2, json!({"interval": 37}))],
    );
}

#[tokio::test]
async fn test_cancel_all_requests_leaves_a_later_subscription_usable() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");
    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&load_test_instruments());
    connect_and_wait(&mut client).await;

    client.cancel_all_requests();
    assert!(client.cancellation_token().is_cancelled());

    client
        .subscribe_chart(InstrumentId::from("BTC-PERPETUAL.DERIBIT"), "1")
        .await
        .expect("later subscription sends");
    wait_for_subscription_event(&state, "chart.trades.", true).await;

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_heartbeat_test_request_response() {
    let state = Arc::new(TestServerState::default());
    state.send_test_request.store(true, Ordering::Relaxed);

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    // Heartbeat is automatically enabled on connect (configured with 10s interval)
    // Wait for heartbeat to be enabled
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.heartbeat_enabled.load(Ordering::Relaxed) }
        },
        Duration::from_secs(5),
    )
    .await;

    // Wait for test_request to be sent by server
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.test_request_count.load(Ordering::Relaxed) > 0 }
        },
        Duration::from_secs(5),
    )
    .await;

    // Wait for client to respond with public/test
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.test_response_count.load(Ordering::Relaxed) > 0 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        state.test_request_count.load(Ordering::Relaxed),
        1,
        "Server should have sent one test_request"
    );
    assert_eq!(
        state.test_response_count.load(Ordering::Relaxed),
        1,
        "Client should have responded to test_request"
    );

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_subscription_failure_handling() {
    let state = Arc::new(TestServerState::default());

    {
        let mut pending = state.fail_next_subscriptions.lock().await;
        pending.push("trades.BTC-PERPETUAL.100ms".to_string());
    }

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    client
        .subscribe_trades(instrument_id, None)
        .await
        .expect("subscribe call should not fail");

    // Verify failure event recorded
    wait_for_subscription_event(&state, "trades.", false).await;

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_reconnection_after_disconnect() {
    let state = Arc::new(TestServerState::default());
    state.drop_next_connection.store(true, Ordering::Relaxed);

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    client
        .subscribe_trades(instrument_id, None)
        .await
        .expect("subscribe failed");

    // Wait for initial subscription
    wait_for_subscription_event(&state, "trades.", true).await;

    state.clear_subscription_events().await;

    // Wait for reconnection and resubscription
    wait_until_async(
        || {
            let state = state.clone();

            async move {
                // Should have at least 2 subscriptions total (initial + reconnect)
                state.subscriptions.lock().await.len() >= 2
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_instrument_cache_usage() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_test_client(&ws_url);

    // Cache instruments before connect
    client.cache_instruments(&instruments);

    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    client
        .subscribe_trades(instrument_id, None)
        .await
        .expect("subscribe failed");

    // Receive and verify trade data is properly parsed using cached instrument
    let stream = client.stream().unwrap();
    pin_mut!(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("no message received")
        .expect("stream ended unexpectedly");

    match message {
        NautilusWsMessage::Data(data) => {
            assert!(!data.is_empty(), "expected parsed trade data");
            // Trades should be parsed correctly with instrument metadata
        }
        other => panic!("unexpected message: {other:?}"),
    }

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_cache_instrument_single() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let mut client = create_test_client(&ws_url);

    // Cache single instrument
    let instrument = create_btc_perpetual();
    client.cache_instrument(instrument);

    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");
    client
        .subscribe_trades(instrument_id, None)
        .await
        .expect("subscribe failed");

    // Verify trades can be parsed with cached instrument
    let stream = client.stream().unwrap();
    pin_mut!(stream);
    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("no message received")
        .expect("stream ended unexpectedly");

    match message {
        NautilusWsMessage::Data(data) => {
            assert!(!data.is_empty(), "expected parsed trade data");
        }
        other => panic!("unexpected message: {other:?}"),
    }

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn venue_rejection_sends_one_order_command() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");
    let mut client = create_authenticated_client(&ws_url);
    connect_and_wait(&mut client).await;
    client
        .authenticate(None)
        .await
        .expect("authentication failed");
    let stream = client.stream().expect("stream");
    pin_mut!(stream);

    client
        .submit_order(
            OrderSide::Buy,
            DeribitOrderParams {
                instrument_name: "BTC-PERPETUAL".to_string(),
                amount: Decimal::new(1, 0),
                order_type: "limit".to_string(),
                label: Some("retry-once-001".to_string()),
                price: Some(Decimal::new(50_000, 0)),
                time_in_force: Some("good_til_cancelled".to_string()),
                post_only: None,
                reject_post_only: None,
                reduce_only: None,
                trigger_price: None,
                trigger: None,
                max_show: None,
                valid_until: None,
            },
            ClientOrderId::new("retry-once-001"),
            TraderId::from("TESTER-001"),
            StrategyId::from("S-001"),
            InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
        )
        .await
        .expect("submit queued");

    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .expect("venue rejection should arrive")
        .expect("stream ended");
    let requests = state.requests.lock().await;
    let buys: Vec<_> = requests
        .iter()
        .filter(|(_, body)| body.contains("private/buy"))
        .collect();

    match message {
        NautilusWsMessage::OrderRejected(rejected) => {
            assert_eq!(rejected.client_order_id.as_str(), "retry-once-001");
            assert_eq!(rejected.reason.as_str(), "not_enough_funds");
        }
        other => panic!("expected one OrderRejected, was {other:?}"),
    }

    assert_eq!(buys.len(), 1);
    assert!(buys[0].1.contains("BTC-PERPETUAL"));

    drop(requests);
    client.close().await.expect("close failed");
}

fn create_authenticated_client(ws_url: &str) -> DeribitWebSocketClient {
    DeribitWebSocketClient::new(
        Some(ws_url.to_string()),
        Some("test_api_key".to_string()),
        Some("test_api_secret".to_string()),
        30,                          // heartbeat_interval
        None,                        // auth_timeout_secs
        DeribitEnvironment::Testnet, // environment,
        TransportBackend::default(),
        None, // proxy_url
    )
    .expect("failed to construct authenticated deribit websocket client")
}

#[tokio::test]
async fn test_authentication_success() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_authenticated_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    // Before auth
    assert!(!client.is_authenticated());

    // Authenticate
    client
        .authenticate(None)
        .await
        .expect("authentication failed");

    // After auth
    assert!(client.is_authenticated());
    assert_eq!(state.auth_request_count.load(Ordering::Relaxed), 1);

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_authentication_session_scope() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_authenticated_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    // Authenticate with session scope
    client
        .authenticate_session(DERIBIT_DATA_SESSION_NAME)
        .await
        .expect("session authentication failed");

    assert!(client.is_authenticated());

    // Verify session scope was used
    let scopes = state.auth_scopes.lock().await;
    assert_eq!(scopes.len(), 1);
    assert!(
        scopes[0].starts_with("session:"),
        "expected session scope, was: {}",
        scopes[0]
    );

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_authentication_without_credentials_fails() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    // Create client explicitly without credentials (bypasses env var resolution)
    let mut client = create_test_client_without_credentials(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    // Attempt to authenticate should fail
    let result = client.authenticate(None).await;
    assert!(
        result.is_err(),
        "expected authentication error without credentials"
    );

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_raw_subscription_requires_authentication() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_authenticated_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    // Attempt raw subscription without authentication should fail
    let result = client
        .subscribe_trades(instrument_id, Some(DeribitUpdateInterval::Raw))
        .await;

    assert!(
        result.is_err(),
        "expected error when subscribing to raw without auth"
    );

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_raw_subscription_after_authentication() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_authenticated_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    // Authenticate first
    client
        .authenticate_session(DERIBIT_DATA_SESSION_NAME)
        .await
        .expect("authentication failed");
    assert!(client.is_authenticated());

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    // Raw subscription should succeed after authentication
    client
        .subscribe_trades(instrument_id, Some(DeribitUpdateInterval::Raw))
        .await
        .expect("raw subscription failed");

    // Verify subscription was sent with "raw" interval
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscription_events()
                    .await
                    .iter()
                    .any(|(ch, ok)| ch.contains(".raw") && *ok)
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_100ms_subscription_without_authentication() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    // Create client without credentials (public only)
    let mut client = create_test_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    // 100ms subscription should work without authentication
    client
        .subscribe_trades(instrument_id, Some(DeribitUpdateInterval::Ms100))
        .await
        .expect("100ms subscription should succeed without auth");

    // Verify subscription was sent with "100ms" interval
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscription_events()
                    .await
                    .iter()
                    .any(|(ch, ok)| ch.contains(".100ms") && *ok)
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_reconnection_with_reauthentication() {
    let state = Arc::new(TestServerState::default());
    state.drop_next_connection.store(true, Ordering::Relaxed);

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let instruments = load_test_instruments();

    let mut client = create_authenticated_client(&ws_url);
    client.cache_instruments(&instruments);
    connect_and_wait(&mut client).await;

    // Authenticate with session scope
    client
        .authenticate_session(DERIBIT_DATA_SESSION_NAME)
        .await
        .expect("authentication failed");
    assert!(client.is_authenticated());

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    // Subscribe (will trigger disconnect after response)
    client
        .subscribe_trades(instrument_id, None)
        .await
        .expect("subscribe failed");

    // Wait for initial auth + subscription
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.auth_request_count.load(Ordering::Relaxed) >= 1 }
        },
        Duration::from_secs(5),
    )
    .await;

    // Wait for reconnection and re-authentication
    wait_until_async(
        || {
            let state = state.clone();

            async move {
                // Should have 2 auth requests (initial + reconnect)
                state.auth_request_count.load(Ordering::Relaxed) >= 2
            }
        },
        Duration::from_secs(5),
    )
    .await;

    // Verify scope was preserved across reconnection
    let scopes = state.auth_scopes.lock().await;
    assert!(scopes.len() >= 2, "expected at least 2 auth scopes");
    assert!(
        scopes.iter().all(|s| s.starts_with("session:")),
        "all scopes should be session-based"
    );

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_user_subscription_confirmed_after_auth() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let mut client = create_authenticated_client(&ws_url);
    connect_and_wait(&mut client).await;

    client
        .authenticate_session("nautilus-test")
        .await
        .expect("auth failed");

    client
        .subscribe_user_orders()
        .await
        .expect("subscribe failed");
    client
        .subscribe_user_trades()
        .await
        .expect("subscribe failed");
    client
        .subscribe_user_portfolio()
        .await
        .expect("subscribe failed");

    client
        .wait_for_subscriptions_confirmed(5.0)
        .await
        .expect("subscriptions should be confirmed");

    // Verify all three user channels were subscribed on the server
    let subs = state.subscriptions.lock().await;
    assert!(subs.contains(&"user.orders.any.any.raw".to_string()));
    assert!(subs.contains(&"user.trades.any.any.raw".to_string()));
    assert!(subs.contains(&"user.portfolio.any".to_string()));

    client.close().await.expect("close failed");
}

#[tokio::test]
async fn test_user_subscription_failure_leaves_state_clean_for_retry() {
    let state = Arc::new(TestServerState::default());

    // Suppress all private/subscribe ACKs so subscriptions stay pending
    state
        .suppress_private_subscribe_ack
        .store(true, Ordering::Relaxed);

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");

    let mut client = create_authenticated_client(&ws_url);
    connect_and_wait(&mut client).await;

    client
        .authenticate_session("nautilus-test")
        .await
        .expect("auth failed");

    client
        .subscribe_user_orders()
        .await
        .expect("subscribe failed");
    client
        .subscribe_user_trades()
        .await
        .expect("subscribe failed");
    client
        .subscribe_user_portfolio()
        .await
        .expect("subscribe failed");

    // Confirmation should time out because server never ACKs
    let result = client.wait_for_subscriptions_confirmed(1.0).await;
    assert!(result.is_err(), "should timeout with pending subscriptions");

    // Roll back subscriptions (mirrors what execution.rs connect() does)
    let _ = client.unsubscribe_user_orders().await;
    let _ = client.unsubscribe_user_trades().await;
    let _ = client.unsubscribe_user_portfolio().await;

    // Re-enable ACKs so retry succeeds
    state
        .suppress_private_subscribe_ack
        .store(false, Ordering::Relaxed);

    // Retry: re-subscribe should re-send requests (not skip as "already subscribed")
    client
        .subscribe_user_orders()
        .await
        .expect("retry subscribe failed");
    client
        .subscribe_user_trades()
        .await
        .expect("retry subscribe failed");
    client
        .subscribe_user_portfolio()
        .await
        .expect("retry subscribe failed");

    client
        .wait_for_subscriptions_confirmed(5.0)
        .await
        .expect("retry subscriptions should be confirmed");

    // Verify all three channels confirmed on retry
    let subs = state.subscriptions.lock().await;
    assert!(
        subs.contains(&"user.orders.any.any.raw".to_string()),
        "user.orders should be subscribed on retry"
    );
    assert!(
        subs.contains(&"user.trades.any.any.raw".to_string()),
        "user.trades should be subscribed on retry"
    );
    assert!(
        subs.contains(&"user.portfolio.any".to_string()),
        "user.portfolio should be subscribed on retry"
    );

    client.close().await.expect("close failed");
}

#[rstest]
#[case::public_initial(false, false)]
#[case::private_initial(true, false)]
#[case::public_reconnect(false, true)]
#[case::private_reconnect(true, true)]
#[tokio::test]
async fn test_subscription_batches_cover_initial_burst_and_reconnect(
    #[case] authenticated: bool,
    #[case] reconnect: bool,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");
    let registry = SocketReconnectRegistry::default();
    let client_id = ClientId::from("BATCH-TEST");
    let endpoint = Ustr::from("subscriptions");
    let control =
        SocketControl::with_registry(client_id, Some(*DERIBIT_VENUE), endpoint, &registry);

    let mut client = if authenticated {
        create_authenticated_client(&ws_url)
    } else {
        create_test_client_without_credentials(&ws_url)
    }
    .with_socket_control(control);

    client.connect().await.unwrap();
    if authenticated {
        client
            .authenticate_session(DERIBIT_DATA_SESSION_NAME)
            .await
            .unwrap();
    }

    let channels: Vec<String> = (0..1500)
        .map(|i| {
            if authenticated {
                format!("user.changes.BTC-27DEC30-{}-C.100ms", 100_000 + i)
            } else {
                format!("ticker.BTC-27DEC30-{}-C.100ms", 100_000 + i)
            }
        })
        .collect();

    client.subscribe(channels.clone()).await.unwrap();
    client
        .subscribe(vec![channels[0].clone(), channels[1499].clone()])
        .await
        .unwrap();

    client.wait_for_subscriptions_confirmed(5.0).await.unwrap();

    if reconnect {
        let handle = registry.handle(client_id, endpoint).unwrap();
        assert_eq!(
            handle.request_reconnect(),
            SocketReconnectRequestOutcome::Accepted
        );
    }

    let connection = if reconnect { 2 } else { 1 };

    let method = if authenticated {
        "private/subscribe"
    } else {
        "public/subscribe"
    };

    wait_until_async(
        || async {
            state
                .requests
                .lock()
                .await
                .iter()
                .filter(|(generation, _)| *generation == connection)
                .map(|(_, text)| serde_json::from_str::<Value>(text).unwrap())
                .filter(|request| request["method"] == method)
                .map(|request| request["params"]["channels"].as_array().unwrap().len())
                .sum::<usize>()
                == channels.len()
        },
        Duration::from_secs(15),
    )
    .await;

    client.wait_for_subscriptions_confirmed(5.0).await.unwrap();
    client
        .unsubscribe(vec![channels[0].clone(), channels[1499].clone()])
        .await
        .unwrap();
    client.unsubscribe(channels.clone()).await.unwrap();
    wait_until_async(
        || async { state.unsubscriptions.lock().await.len() == channels.len() },
        Duration::from_secs(5),
    )
    .await;
    client.close().await.unwrap();

    let requests = state.requests.lock().await.clone();

    let batches: Vec<Value> = requests
        .iter()
        .filter(|(generation, _)| *generation == connection)
        .map(|(_, text)| {
            assert!(text.len() <= 32_000);
            serde_json::from_str(text).unwrap()
        })
        .filter(|request: &Value| request["method"] == method)
        .collect();

    assert_eq!(batches.len(), 2);
    let mut actual: Vec<String> = batches
        .iter()
        .flat_map(|request| request["params"]["channels"].as_array().unwrap())
        .map(|channel| channel.as_str().unwrap().to_string())
        .collect();
    actual.sort();
    assert_eq!(actual, channels);
    let mut unsubscribed = state.unsubscriptions.lock().await.clone();
    unsubscribed.sort();
    assert_eq!(unsubscribed, channels);

    if authenticated {
        assert_eq!(state.auth_request_count.load(Ordering::Relaxed), connection);
    }

    eprintln!(
        "Subscription burst: {} channels -> {} requests (connection {connection})",
        channels.len(),
        batches.len()
    );
}

#[tokio::test]
async fn test_subscription_batching_preserves_unsubscribe_barrier() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");
    let mut client = create_test_client_without_credentials(&ws_url);
    client.connect().await.unwrap();
    let first = "ticker.BTC-PERPETUAL.100ms".to_string();
    let last = "ticker.ETH-PERPETUAL.100ms".to_string();

    let started = Instant::now();

    for _ in 0..6 {
        client.subscribe(vec![first.clone()]).await.unwrap();
        client.unsubscribe(vec![first.clone()]).await.unwrap();
    }

    client.subscribe(vec![last.clone()]).await.unwrap();
    client.subscribe(vec![last.clone()]).await.unwrap();
    client.unsubscribe(vec![last.clone()]).await.unwrap();
    wait_until_async(
        || async {
            state.subscription_events.lock().await.len() == 7
                && state.unsubscriptions.lock().await.len() == 6
        },
        Duration::from_secs(5),
    )
    .await;

    client.wait_for_subscriptions_confirmed(5.0).await.unwrap();
    client.close().await.unwrap();
    let requests: Vec<Value> = state
        .requests
        .lock()
        .await
        .iter()
        .map(|(_, text)| serde_json::from_str(text).unwrap())
        .filter(|request: &Value| request["method"].as_str().unwrap().contains("subscribe"))
        .collect();
    assert_eq!(requests.len(), 13);

    for pair in requests[..12].as_chunks::<2>().0 {
        assert_eq!(pair[0]["method"], "public/subscribe");
        assert_eq!(pair[0]["params"]["channels"], json!([first]));
        assert_eq!(pair[1]["method"], "public/unsubscribe");
        assert_eq!(pair[1]["params"]["channels"], json!([first]));
    }

    assert_eq!(requests[12]["method"], "public/subscribe");
    assert_eq!(requests[12]["params"]["channels"], json!([last]));
    let last_request = *state.request_times.lock().await.last().unwrap();
    assert!(
        last_request.duration_since(started)
            >= DERIBIT_WS_SUBSCRIPTION_QUOTA.replenish_interval() * 3
    );
    let mut active = std::collections::BTreeSet::new();

    for request in &requests {
        for channel in request["params"]["channels"].as_array().unwrap() {
            if request["method"] == "public/subscribe" {
                active.insert(channel.as_str().unwrap());
            } else {
                active.remove(channel.as_str().unwrap());
            }
        }
    }

    assert_eq!(active, std::collections::BTreeSet::from([last.as_str()]));
}

#[tokio::test]
async fn test_adjacent_subscription_burst_reduces_wire_requests() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");
    let (message_handler, raw_rx) = channel_message_handler();
    let config = WebSocketConfig::builder().url(ws_url).build().unwrap();
    let ws_client = WebSocketClient::builder()
        .config(config)
        .message_handler(message_handler)
        .default_quota(*DERIBIT_WS_SUBSCRIPTION_QUOTA)
        .connect()
        .await
        .unwrap();
    let signal = Arc::new(AtomicBool::new(false));
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();
    let subscriptions = SubscriptionState::new('.');

    let mut handler = DeribitWsFeedHandler::new(
        signal.clone(),
        cmd_rx,
        raw_rx,
        out_tx,
        AuthTracker::new(),
        subscriptions.clone(),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        None,
        true,
        Arc::new(Mutex::new(Vec::new())),
    );

    cmd_tx.send(HandlerCommand::SetClient(ws_client)).unwrap();
    let channels: Vec<String> = (0..1500)
        .map(|i| format!("ticker.BTC-27DEC30-{}-C.100ms", 100_000 + i))
        .collect();

    for channel in &channels {
        subscriptions.add_reference(channel);
        subscriptions.mark_subscribe(channel);
        cmd_tx
            .send(HandlerCommand::Subscribe {
                channels: vec![channel.clone()],
            })
            .unwrap();
    }

    cmd_tx
        .send(HandlerCommand::SetHeartbeat { interval: 37 })
        .unwrap();

    let task = tokio::spawn(async move { handler.next().await });
    wait_until_async(
        || async {
            subscriptions.pending_subscribe_topics().is_empty()
                && state.heartbeat_enabled.load(Ordering::Relaxed)
        },
        Duration::from_secs(5),
    )
    .await;

    cmd_tx.send(HandlerCommand::Disconnect).unwrap();
    wait_until_async(
        || async { *state.connection_count.lock().await == 0 },
        Duration::from_secs(5),
    )
    .await;
    signal.store(true, Ordering::Relaxed);
    assert!(task.await.unwrap().is_none());

    let requests: Vec<Value> = state
        .requests
        .lock()
        .await
        .iter()
        .map(|(_, payload)| {
            assert!(payload.len() <= 32_000);
            serde_json::from_str(payload).unwrap()
        })
        .collect();

    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[2],
        json!({"jsonrpc": "2.0", "id": 3, "method": "public/set_heartbeat", "params": {"interval": 37}})
    );

    let actual: Vec<String> = requests[..2]
        .iter()
        .flat_map(|request| {
            assert_eq!(request["jsonrpc"], "2.0");
            assert_eq!(request["method"], "public/subscribe");
            request["params"]["channels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|channel| channel.as_str().unwrap().to_string())
        })
        .collect();

    assert_eq!(actual, channels);
    assert_eq!(requests[0]["id"], 1);
    assert_eq!(requests[1]["id"], 2);
    eprintln!("Adjacent initial burst: 1500 individual Subscribe commands -> 2 wire requests");
}

#[tokio::test]
async fn test_close_during_subscription_batches_sends_close_frame() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");
    let (message_handler, raw_rx) = channel_message_handler();
    let config = WebSocketConfig::builder().url(ws_url).build().unwrap();
    let ws_client = WebSocketClient::builder()
        .config(config)
        .message_handler(message_handler)
        .default_quota(*DERIBIT_WS_SUBSCRIPTION_QUOTA)
        .connect()
        .await
        .unwrap();
    let signal = Arc::new(AtomicBool::new(false));
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();

    let mut handler = DeribitWsFeedHandler::new(
        signal.clone(),
        cmd_rx,
        raw_rx,
        out_tx,
        AuthTracker::new(),
        SubscriptionState::new('.'),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        None,
        true,
        Arc::new(Mutex::new(Vec::new())),
    );

    cmd_tx.send(HandlerCommand::SetClient(ws_client)).unwrap();
    let channels: Vec<String> = (0..15000)
        .map(|i| format!("user.changes.BTC-27DEC30-{}-C.100ms", 100_000 + i))
        .collect();
    cmd_tx.send(HandlerCommand::Subscribe { channels }).unwrap();

    let task = tokio::spawn(async move {
        let result = handler.next().await;
        (handler, result)
    });

    wait_until_async(
        || async { state.requests.lock().await.len() >= 10 },
        Duration::from_secs(5),
    )
    .await;
    signal.store(true, Ordering::Relaxed);
    let (handler, result) = tokio::time::timeout(Duration::from_secs(2), task)
        .await
        .unwrap()
        .unwrap();
    assert!(result.is_none());
    wait_until_async(
        || async {
            state.close_frames.load(Ordering::Relaxed) == 1
                && *state.connection_count.lock().await == 0
        },
        Duration::from_secs(2),
    )
    .await;

    assert_eq!(state.close_frames.load(Ordering::Relaxed), 1);
    assert_eq!(*state.connection_count.lock().await, 0);
    drop(handler);
}

#[rstest]
#[case::public_subscribe(false, true, "public/subscribe")]
#[case::private_subscribe(true, true, "private/subscribe")]
#[case::public_unsubscribe(false, false, "public/unsubscribe")]
#[case::private_unsubscribe(true, false, "private/unsubscribe")]
#[tokio::test]
async fn test_subscription_batches_exhaust_named_quota(
    #[case] private: bool,
    #[case] subscribe: bool,
    #[case] method: &str,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws/api/v2");
    let (message_handler, raw_rx) = channel_message_handler();
    let config = WebSocketConfig::builder().url(ws_url).build().unwrap();
    let ws_client = WebSocketClient::builder()
        .config(config)
        .message_handler(message_handler)
        .keyed_quotas(vec![(
            DERIBIT_WS_SUBSCRIPTION_KEY.to_string(),
            *DERIBIT_WS_SUBSCRIPTION_QUOTA,
        )])
        .connect()
        .await
        .unwrap();
    let signal = Arc::new(AtomicBool::new(false));
    let (cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();

    let mut handler = DeribitWsFeedHandler::new(
        signal.clone(),
        cmd_rx,
        raw_rx,
        out_tx,
        AuthTracker::new(),
        SubscriptionState::new('.'),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        None,
        true,
        Arc::new(Mutex::new(Vec::new())),
    );

    cmd_tx.send(HandlerCommand::SetClient(ws_client)).unwrap();

    let channels: Vec<String> = (0..11000)
        .map(|i| {
            if private {
                format!("user.changes.BTC-27DEC30-{}-C.100ms", 100_000 + i)
            } else {
                format!("ticker.BTC-27DEC30-{}-C.100ms", 100_000 + i)
            }
        })
        .collect();

    let command = if subscribe {
        HandlerCommand::Subscribe {
            channels: channels.clone(),
        }
    } else {
        HandlerCommand::Unsubscribe {
            channels: channels.clone(),
        }
    };

    cmd_tx.send(command).unwrap();
    cmd_tx
        .send(HandlerCommand::SetHeartbeat { interval: 37 })
        .unwrap();
    let started = Instant::now();

    let task = tokio::spawn(async move { handler.next().await });
    wait_until_async(
        || async { state.heartbeat_enabled.load(Ordering::Relaxed) },
        Duration::from_secs(10),
    )
    .await;
    signal.store(true, Ordering::Relaxed);
    assert!(task.await.unwrap().is_none());

    let requests = state.requests.lock().await;

    let batches: Vec<Value> = requests[..requests.len() - 1]
        .iter()
        .map(|(_, text)| {
            assert!(text.len() <= 32_000);
            serde_json::from_str(text).unwrap()
        })
        .collect();

    let actual: Vec<String> = batches
        .iter()
        .flat_map(|request| {
            assert_eq!(request["method"], method);
            request["params"]["channels"]
                .as_array()
                .unwrap()
                .iter()
                .map(|ch| ch.as_str().unwrap().to_string())
        })
        .collect();

    let times = state.request_times.lock().await;
    let burst = DERIBIT_WS_SUBSCRIPTION_QUOTA.burst_size().get() as usize;
    assert!(batches.len() > burst + 1);
    assert_eq!(times.len(), requests.len());
    assert_eq!(actual, channels);
    assert_eq!(
        serde_json::from_str::<Value>(&requests.last().unwrap().1).unwrap(),
        json!({"jsonrpc":"2.0","id":batches.len() + 1,"method":"public/set_heartbeat","params":{"interval":37}})
    );

    for (index, time) in times.iter().take(batches.len()).enumerate().skip(burst) {
        let minimum =
            DERIBIT_WS_SUBSCRIPTION_QUOTA.replenish_interval() * (index - burst + 1) as u32;
        assert!(
            time.duration_since(started) >= minimum,
            "Request {index} arrived before quota replenished: {:?} < {minimum:?}",
            time.duration_since(started)
        );
    }
}
