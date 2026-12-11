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

//! Integration tests for Hyperliquid WebSocket client using a mock server.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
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
use nautilus_hyperliquid::{
    common::enums::HyperliquidEnvironment,
    data_types::{
        HyperliquidAllDexsAssetCtxs, HyperliquidAllMids, HyperliquidPublicTrade,
        HyperliquidTwapHistory, HyperliquidTwapSliceFill,
    },
    websocket::{client::HyperliquidWebSocketClient, messages::NautilusWsMessage},
};
use nautilus_model::{
    data::{BarType, Data},
    identifiers::{AccountId, InstrumentId},
};
use nautilus_network::websocket::TransportBackend;
use rstest::rstest;
use serde_json::{Value, json};

const TEST_USER_ADDRESS: &str = "0x1234567890123456789012345678901234567890";
const TEST_PING_PAYLOAD: &[u8] = b"test-server-ping";

#[derive(Clone)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    subscriptions: Arc<tokio::sync::Mutex<Vec<(String, Value)>>>, // (type, full subscription data)
    unsubscriptions: Arc<tokio::sync::Mutex<Vec<Value>>>,
    subscription_events: Arc<tokio::sync::Mutex<Vec<(String, bool)>>>, // (type, success)
    fail_next_subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    drop_next_connection: Arc<AtomicBool>,
    next_upgrade_delay_ms: Arc<AtomicU64>,
    next_upgrade_gate: Arc<tokio::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>>,
    send_initial_ping: Arc<AtomicBool>,
    received_pong: Arc<AtomicBool>,
    last_pong: Arc<tokio::sync::Mutex<Option<Vec<u8>>>>,
    ping_count: Arc<AtomicUsize>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            connection_count: Arc::new(tokio::sync::Mutex::new(0)),
            subscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            unsubscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            subscription_events: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            fail_next_subscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            drop_next_connection: Arc::new(AtomicBool::new(false)),
            next_upgrade_delay_ms: Arc::new(AtomicU64::new(0)),
            next_upgrade_gate: Arc::new(tokio::sync::Mutex::new(None)),
            send_initial_ping: Arc::new(AtomicBool::new(false)),
            received_pong: Arc::new(AtomicBool::new(false)),
            last_pong: Arc::new(tokio::sync::Mutex::new(None)),
            ping_count: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl TestServerState {
    async fn clear_subscription_events(&self) {
        self.subscription_events.lock().await.clear();
    }

    async fn subscription_events(&self) -> Vec<(String, bool)> {
        self.subscription_events.lock().await.clone()
    }

    async fn fail_next_subscription(&self, sub_type: &str) {
        self.fail_next_subscriptions
            .lock()
            .await
            .push(sub_type.to_string());
    }

    async fn pop_fail_subscription(&self, sub_type: &str) -> bool {
        let mut pending = self.fail_next_subscriptions.lock().await;
        if let Some(pos) = pending.iter().position(|entry| entry == sub_type) {
            pending.remove(pos);
            true
        } else {
            false
        }
    }

    fn delay_next_upgrade(&self, delay: Duration) {
        let delay_ms = u64::try_from(delay.as_millis()).expect("upgrade delay too large");
        self.next_upgrade_delay_ms
            .store(delay_ms, Ordering::Relaxed);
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

async fn handle_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<TestServerState>>,
) -> Response {
    let gate = state.next_upgrade_gate.lock().await.take();
    if let Some(gate) = gate {
        let _ = gate.await;
    }

    let upgrade_delay_ms = state.next_upgrade_delay_ms.swap(0, Ordering::Relaxed);
    if upgrade_delay_ms > 0 {
        tokio::time::sleep(Duration::from_millis(upgrade_delay_ms)).await;
    }

    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: Arc<TestServerState>) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    if state.send_initial_ping.load(Ordering::Relaxed)
        && socket
            .send(Message::Ping(TEST_PING_PAYLOAD.to_vec().into()))
            .await
            .is_err()
    {
        return;
    }

    let trades_payload = json!({
        "channel": "trades",
        "data": [{
            "coin": "BTC",
            "side": "B",
            "px": "98450.00",
            "sz": "0.5",
            "time": 1_703_875_200_000_u64,
            "tid": 123_456_u64,
            "hash": "0xabc123",
            "users": ["0xbuyer", "0xseller"]
        }]
    });

    let book_payload = load_json("ws_book_data.json");
    let allmids_payload = load_json("ws_allmids.json");
    let all_dexs_asset_ctxs_payload = load_json("ws_all_dexs_asset_ctxs.json");

    while let Some(message) = socket.next().await {
        let Ok(message) = message else { break };

        match message {
            Message::Text(text) => {
                if let Ok(payload) = serde_json::from_str::<Value>(&text) {
                    let method = payload.get("method").and_then(|m| m.as_str());

                    match method {
                        Some("subscribe") => {
                            if let Some(subscription) = payload.get("subscription") {
                                let sub_type = subscription
                                    .get("type")
                                    .and_then(|t| t.as_str())
                                    .unwrap_or("unknown");

                                let should_fail = state.pop_fail_subscription(sub_type).await;

                                if !should_fail {
                                    let mut subs = state.subscriptions.lock().await;
                                    subs.push((sub_type.to_string(), subscription.clone()));
                                }

                                state
                                    .subscription_events
                                    .lock()
                                    .await
                                    .push((sub_type.to_string(), !should_fail));

                                // Send subscription acknowledgment (HyperLiquid doesn't send explicit acks)
                                // but we'll send data immediately to simulate subscription success

                                if !should_fail {
                                    let data_msg = match sub_type {
                                        "trades" => trades_payload.clone(),
                                        "l2Book" => book_payload.clone(),
                                        "candle" => json!({
                                            "channel": "candle",
                                            "data": {
                                                "t": 1_703_875_200_000_u64,
                                                "T": 1_703_875_260_000_u64,
                                                "s": "BTC",
                                                "i": "1m",
                                                "o": "98450.00",
                                                "c": "98460.00",
                                                "h": "98470.00",
                                                "l": "98440.00",
                                                "v": "10.5",
                                                "n": 42
                                            }
                                        }),
                                        "userEvents" | "orderUpdates" | "userFills" => json!({
                                            "channel": sub_type,
                                            "data": []
                                        }),
                                        "bbo" => json!({
                                            "channel": "bbo",
                                            "data": {
                                                "coin": "BTC",
                                                "bid": "98450.00",
                                                "ask": "98451.00",
                                                "time": 1_703_875_200_000_u64
                                            }
                                        }),
                                        "allMids" => allmids_payload.clone(),
                                        "allDexsAssetCtxs" => all_dexs_asset_ctxs_payload.clone(),
                                        "userTwapHistory" => load_json("ws_user_twap_history.json"),
                                        "userTwapSliceFills" => {
                                            load_json("ws_user_twap_slice_fills.json")
                                        }
                                        _ => json!({"channel": sub_type, "data": {}}),
                                    };

                                    if socket
                                        .send(Message::Text(data_msg.to_string().into()))
                                        .await
                                        .is_err()
                                    {
                                        break;
                                    }
                                }

                                if state.drop_next_connection.swap(false, Ordering::Relaxed) {
                                    let _ = socket.send(Message::Close(None)).await;
                                    break;
                                }
                            }
                        }
                        Some("unsubscribe") => {
                            if let Some(subscription) = payload.get("subscription") {
                                {
                                    let mut unsubs = state.unsubscriptions.lock().await;
                                    unsubs.push(subscription.clone());
                                }

                                // Remove from active subscriptions
                                let sub_type = subscription
                                    .get("type")
                                    .and_then(|t| t.as_str())
                                    .unwrap_or("unknown");
                                let mut subs = state.subscriptions.lock().await;
                                subs.retain(|(t, _)| t != sub_type);
                            }
                        }
                        Some("ping") => {
                            state.ping_count.fetch_add(1, Ordering::Relaxed);
                            // HyperLiquid expects a pong response
                            let pong_response = json!({"channel": "pong"});

                            if socket
                                .send(Message::Text(pong_response.to_string().into()))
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
            Message::Ping(payload) => {
                state.ping_count.fetch_add(1, Ordering::Relaxed);

                if socket.send(Message::Pong(payload)).await.is_err() {
                    break;
                }
            }
            Message::Pong(payload) => {
                state.received_pong.store(true, Ordering::Relaxed);
                *state.last_pong.lock().await = Some(payload.to_vec());
            }
            Message::Close(_) => break,
            _ => {}
        }

        if state.drop_next_connection.load(Ordering::Relaxed) {
            let _ = socket.send(Message::Close(None)).await;
            break;
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

async fn start_ws_server(state: Arc<TestServerState>) -> SocketAddr {
    let router = Router::new()
        .route("/ws", get(handle_ws_upgrade))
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

    tokio::time::sleep(Duration::from_millis(50)).await;
    addr
}

async fn connect_client(ws_url: &str, account_id: Option<AccountId>) -> HyperliquidWebSocketClient {
    let mut client = HyperliquidWebSocketClient::new(
        Some(ws_url.to_string()),
        HyperliquidEnvironment::Mainnet,
        account_id,
        TransportBackend::default(),
        None,
    );
    cache_test_instruments(&mut client);
    client
}

fn cache_test_instruments(client: &mut HyperliquidWebSocketClient) {
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_model::{
        identifiers::{InstrumentId, Symbol},
        instruments::{CryptoPerpetual, InstrumentAny},
        types::{Currency, Price, Quantity},
    };

    let clock = get_atomic_clock_realtime();
    let ts = clock.get_time_ns();

    // Create stub instruments for testing
    let instruments = vec![
        ("BTC", "BTC-USD-PERP"),
        ("ETH", "ETH-USD-PERP"),
        ("SOL", "SOL-USD-PERP"),
        ("ATOM", "ATOM-USD-PERP"),
        ("xyz:XYZ100", "xyz:XYZ100-USD-PERP"),
        ("xyz:TSLA", "xyz:TSLA-USD-PERP"),
        ("xyz:NVDA", "xyz:NVDA-USD-PERP"),
    ];

    let mut test_instruments = Vec::new();
    for (raw_symbol, symbol_str) in instruments {
        let raw_symbol = Symbol::new(raw_symbol);
        let instrument_id = InstrumentId::from(format!("{symbol_str}.HYPERLIQUID"));

        let instrument = InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(instrument_id)
                .raw_symbol(raw_symbol)
                .base_currency(Currency::USD())
                .quote_currency(Currency::USD())
                .settlement_currency(Currency::USD())
                .is_inverse(false)
                .price_precision(2)
                .size_precision(3)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.001"))
                .ts_event(ts)
                .ts_init(ts)
                .build()
                .unwrap(),
        );
        test_instruments.push(instrument);
    }

    client.cache_instruments(test_instruments);
    client.cache_all_dex_asset_ctxs_instrument_ids(ahash::AHashMap::from_iter([
        (
            ustr::Ustr::from(""),
            vec![
                Some(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID")),
                Some(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID")),
                Some(InstrumentId::from("ATOM-USD-PERP.HYPERLIQUID")),
            ],
        ),
        (
            ustr::Ustr::from("xyz"),
            vec![
                Some(InstrumentId::from("xyz:XYZ100-USD-PERP.HYPERLIQUID")),
                Some(InstrumentId::from("xyz:TSLA-USD-PERP.HYPERLIQUID")),
                Some(InstrumentId::from("xyz:NVDA-USD-PERP.HYPERLIQUID")),
            ],
        ),
    ]));
}

async fn wait_until_active(
    client: &HyperliquidWebSocketClient,
    timeout_secs: f64,
) -> anyhow::Result<()> {
    let timeout = Duration::from_secs_f64(timeout_secs);
    let start = std::time::Instant::now();

    while start.elapsed() < timeout {
        if client.is_active() {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    anyhow::bail!("Timeout waiting for client to become active")
}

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
async fn test_client_creation() {
    let client = connect_client("ws://127.0.0.1:9999/ws", None).await;
    assert!(!client.is_active());
}

#[rstest]
#[tokio::test]
async fn test_websocket_connection() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");

    wait_for_connection_count(&state, 1, Duration::from_secs(5)).await;

    client.disconnect().await.expect("close failed");

    wait_for_connection_count(&state, 0, Duration::from_secs(5)).await;
}

#[rstest]
#[tokio::test]
async fn test_wait_until_active_timeout() {
    let client = connect_client("ws://127.0.0.1:0/ws", None).await;
    let result = wait_until_active(&client, 0.1).await;
    assert!(result.is_err(), "expected timeout error");
}

#[rstest]
#[tokio::test]
async fn test_is_active_lifecycle() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;

    assert!(
        !client.is_active(),
        "Client should not be active before connect"
    );

    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    assert!(
        client.is_active(),
        "Client should be active after connect completes"
    );

    client.disconnect().await.expect("close failed");
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(
        !client.is_active(),
        "Client should not be active after close"
    );
}

#[rstest]
#[tokio::test]
async fn test_is_active_false_after_close() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    assert!(
        client.is_active(),
        "Expected is_active() to be true after connect"
    );

    client.disconnect().await.expect("close failed");
    tokio::time::sleep(Duration::from_millis(100)).await;

    assert!(
        !client.is_active(),
        "Expected is_active() to be false after close"
    );
}

#[rstest]
#[tokio::test]
async fn test_is_active_false_during_reconnection() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");
    assert!(client.is_active(), "Client should be active after connect");

    state.delay_next_upgrade(Duration::from_millis(500));
    state.drop_next_connection.store(true, Ordering::Relaxed);
    let _ = client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await;

    wait_until_async(|| async { !client.is_active() }, Duration::from_secs(2)).await;

    assert!(
        !client.is_active(),
        "Client should not be active during reconnection"
    );

    wait_until_active(&client, 5.0)
        .await
        .expect("client did not reconnect");

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_close_connection() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");

    wait_for_connection_count(&state, 1, Duration::from_secs(5)).await;

    client.disconnect().await.expect("close failed");

    wait_for_connection_count(&state, 0, Duration::from_secs(5)).await;
}

#[rstest]
#[tokio::test]
async fn test_subscribe_trades() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscription_events.lock().await.is_empty() }
        },
        Duration::from_secs(2),
    )
    .await;

    let events = state.subscription_events().await;
    assert!(
        events.iter().any(|(t, ok)| t == "trades" && *ok),
        "Expected trades subscription success"
    );

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_public_trades_emits_complete_custom_data() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_public_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    let msg = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(msg) = client.next_event().await {
                break msg;
            }
        }
    })
    .await
    .expect("timeout waiting for public trade");

    let NautilusWsMessage::CustomData(Data::Custom(custom)) = msg else {
        panic!("Expected custom public trade");
    };
    let trade = custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidPublicTrade>()
        .expect("expected HyperliquidPublicTrade");
    assert_eq!(trade.trade_id, "123456");
    assert_eq!(trade.buyer, "0xbuyer");
    assert_eq!(trade.seller, "0xseller");
    assert_eq!(trade.hash, "0xabc123");

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_user_twap_history_emits_custom_data() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_user_twap_history(TEST_USER_ADDRESS)
        .await
        .expect("subscribe failed");

    let msg = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(msg) = client.next_event().await {
                break msg;
            }
        }
    })
    .await
    .expect("timeout waiting for TWAP history");

    let NautilusWsMessage::CustomData(Data::Custom(custom)) = msg else {
        panic!("Expected custom TWAP history, was: {msg:?}");
    };
    let history = custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidTwapHistory>()
        .expect("expected HyperliquidTwapHistory");
    // Fixture is a live mainnet snapshot (user may differ from TEST_USER_ADDRESS).
    assert!(!history.user.is_empty());
    assert!(!history.coin.is_empty());
    assert!(history.twap_id.is_some());
    assert!(history.is_snapshot);
    assert_eq!(custom.data_type.type_name(), "HyperliquidTwapHistory");

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_user_twap_slice_fills_emits_custom_data() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_user_twap_slice_fills(TEST_USER_ADDRESS)
        .await
        .expect("subscribe failed");

    let msg = tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            if let Some(msg) = client.next_event().await {
                break msg;
            }
        }
    })
    .await
    .expect("timeout waiting for TWAP slice fill");

    let NautilusWsMessage::CustomData(Data::Custom(custom)) = msg else {
        panic!("Expected custom TWAP slice fill, was: {msg:?}");
    };
    let fill = custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidTwapSliceFill>()
        .expect("expected HyperliquidTwapSliceFill");
    // Fixture is a live mainnet snapshot (user may differ from TEST_USER_ADDRESS).
    assert!(!fill.user.is_empty());
    assert!(fill.twap_id > 0);
    assert!(!fill.hash.is_empty());
    assert!(fill.is_snapshot);
    assert_eq!(custom.data_type.type_name(), "HyperliquidTwapSliceFill");

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_public_and_generic_trades_share_one_venue_subscription() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_trades(instrument_id)
        .await
        .expect("subscribe ticks failed");
    client
        .subscribe_public_trades(instrument_id)
        .await
        .expect("subscribe public trades failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscription_events().await.len() == 1 }
        },
        Duration::from_secs(2),
    )
    .await;
    assert_eq!(state.subscription_events().await.len(), 1);

    client
        .unsubscribe_trades(instrument_id)
        .await
        .expect("unsubscribe ticks failed");
    assert!(state.unsubscriptions.lock().await.is_empty());

    client
        .unsubscribe_public_trades(instrument_id)
        .await
        .expect("unsubscribe public trades failed");
    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.unsubscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(2),
    )
    .await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_public_trade_replay_is_suppressed_after_reconnection() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_public_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe public trades failed");

    tokio::time::timeout(Duration::from_secs(2), client.next_event())
        .await
        .expect("timeout waiting for initial public trade")
        .expect("public trade stream closed");

    assert!(
        client.request_reconnect(),
        "an active connection must accept the reconnect request"
    );

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscription_events()
                    .await
                    .iter()
                    .filter(|(topic, ok)| topic == "trades" && *ok)
                    .count()
                    >= 2
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let replay = tokio::time::timeout(Duration::from_secs(2), client.next_event())
        .await
        .expect("timeout waiting for reconnect notification");
    assert!(
        matches!(replay, Some(NautilusWsMessage::Reconnected)),
        "reconnect must forward Reconnected before later market data: {replay:?}"
    );

    let extra = tokio::time::timeout(Duration::from_millis(250), client.next_event()).await;
    assert!(
        extra.is_err(),
        "replayed public trade must not reach the strategy-facing stream: {extra:?}"
    );

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_reconnect_forwards_reconnected_after_resubscribe() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscription_events()
                    .await
                    .iter()
                    .any(|(topic, ok)| topic == "trades" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    tokio::time::timeout(Duration::from_secs(2), client.next_event())
        .await
        .expect("timeout waiting for the initial trade snapshot")
        .expect("trade stream closed before the initial snapshot");

    assert!(
        client.request_reconnect(),
        "an active connection must accept the reconnect request"
    );

    let event = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("timeout waiting for Reconnected")
        .expect("stream closed before Reconnected");
    assert!(
        matches!(event, NautilusWsMessage::Reconnected),
        "expected Reconnected after resubscribe commands were queued, was {event:?}"
    );

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_orderbook() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_book(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscription_events.lock().await.is_empty() }
        },
        Duration::from_secs(2),
    )
    .await;

    let events = state.subscription_events().await;
    assert!(
        events.iter().any(|(t, ok)| t == "l2Book" && *ok),
        "Expected l2Book subscription success"
    );

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_quotes() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_quotes(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscription_events
                    .lock()
                    .await
                    .iter()
                    .any(|(t, ok)| t == "bbo" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_user_events() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let account_id = AccountId::from("HYPERLIQUID-001");
    let mut client = connect_client(&ws_url, Some(account_id)).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_user_events(TEST_USER_ADDRESS)
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscription_events
                    .lock()
                    .await
                    .iter()
                    .any(|(t, ok)| t == "userEvents" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_flow() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(2),
    )
    .await;

    client
        .unsubscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("unsubscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.unsubscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(2),
    )
    .await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_multiple_subscriptions() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe BTC trades failed");
    client
        .subscribe_trades(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe ETH trades failed");
    client
        .subscribe_quotes(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe BTC bbo failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscription_events.lock().await.len() >= 3 }
        },
        Duration::from_secs(2),
    )
    .await;

    let events = state.subscription_events().await;
    assert!(
        events.iter().filter(|(t, ok)| t == "trades" && *ok).count() >= 2,
        "Expected at least 2 trades subscriptions"
    );
    assert!(
        events.iter().any(|(t, ok)| t == "bbo" && *ok),
        "Expected bbo subscription"
    );

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_reconnection_scenario() {
    let state = Arc::new(TestServerState::default());
    state.drop_next_connection.store(true, Ordering::Relaxed);

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    // Wait for reconnection to complete
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let count = *state.connection_count.lock().await;
                let events = state.subscription_events().await;
                // Should have reconnected and resubscribed
                count >= 1 && !events.is_empty()
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_heartbeat_timeout_reconnection() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    // Client should maintain connection with heartbeat
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(client.is_active(), "Client should still be active");

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_reconnection_retries_failed_subscriptions() {
    let state = Arc::new(TestServerState::default());
    state.fail_next_subscription("trades").await;

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    state.clear_subscription_events().await;

    // Wait to ensure events are cleared
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscription_events().await.is_empty() }
        },
        Duration::from_secs(2),
    )
    .await;

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe call succeeded");

    // Wait for first subscription attempt (should fail)
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            let events = state.subscription_events().await;
            if events.iter().any(|(t, ok)| t == "trades" && !*ok) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("expected subscription failure");

    // Note: Full retry logic requires reconnection implementation
    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_subscription_restoration_tracking() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe BTC trades failed");
    client
        .subscribe_quotes(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe ETH bbo failed");

    wait_for_subscription_events(&state, Duration::from_secs(2), |events| events.len() >= 2).await;

    let events = state.subscription_events().await;
    assert!(
        events.iter().any(|(t, ok)| t == "trades" && *ok),
        "Expected trades subscription"
    );
    assert!(
        events.iter().any(|(t, ok)| t == "bbo" && *ok),
        "Expected bbo subscription"
    );

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_true_auto_reconnect_with_verification() {
    let state = Arc::new(TestServerState::default());
    state.drop_next_connection.store(true, Ordering::Relaxed);

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    // Connection should drop and reconnect
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                // Wait for connection to stabilize after drop
                *state.connection_count.lock().await >= 1
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_rapid_consecutive_reconnections() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    // Trigger multiple rapid disconnects
    for _ in 0..3 {
        state.clear_subscription_events().await;

        // Wait to ensure events are cleared
        wait_until_async(
            || {
                let state = state.clone();
                async move { state.subscription_events().await.is_empty() }
            },
            Duration::from_secs(2),
        )
        .await;

        state.drop_next_connection.store(true, Ordering::Relaxed);

        let _ = client
            .subscribe_quotes(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
            .await;

        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    // Client should eventually stabilize
    tokio::time::sleep(Duration::from_secs(2)).await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_reconnection_race_condition() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    // Trigger disconnect during active connection
    state.drop_next_connection.store(true, Ordering::Relaxed);
    let _ = client
        .subscribe_quotes(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
        .await;

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Trigger another disconnect while reconnecting
    state.drop_next_connection.store(true, Ordering::Relaxed);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Client should eventually recover
    tokio::time::sleep(Duration::from_secs(3)).await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_multiple_partial_subscription_failures() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    // Subscribe to multiple channels
    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe BTC trades");
    client
        .subscribe_quotes(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe BTC bbo");
    client
        .subscribe_book(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe ETH book");

    wait_for_subscription_events(&state, Duration::from_secs(2), |events| events.len() >= 3).await;

    state.clear_subscription_events().await;

    // Wait to ensure events are cleared
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscription_events().await.is_empty() }
        },
        Duration::from_secs(2),
    )
    .await;

    // Set one to fail on next attempt
    state.fail_next_subscription("trades").await;
    state.drop_next_connection.store(true, Ordering::Relaxed);

    client
        .subscribe_trades(InstrumentId::from("SOL-USD-PERP.HYPERLIQUID"))
        .await
        .expect("trigger disconnect");

    // Wait for reconnection and subscription attempts
    tokio::time::sleep(Duration::from_secs(3)).await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_subscribe_after_next_event_call() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0).await.expect("wait failed");

    // Subscribe to get some events
    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    tokio::time::sleep(Duration::from_millis(100)).await;

    // Try to get an event
    tokio::select! {
        _ = client.next_event() => {},
        () = tokio::time::sleep(Duration::from_millis(200)) => {}
    }

    // Subscribe should still work after next_event
    let result = client
        .subscribe_quotes(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
        .await;
    assert!(
        result.is_ok(),
        "Subscribe should work after next_event() is called"
    );

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_sends_pong_for_control_ping() {
    let state = Arc::new(TestServerState::default());
    state.send_initial_ping.store(true, Ordering::Relaxed);

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");

    wait_until_async(
        || async {
            let guard = state.last_pong.lock().await;
            guard
                .as_ref()
                .is_some_and(|payload| payload.as_slice() == TEST_PING_PAYLOAD)
        },
        Duration::from_secs(2),
    )
    .await;

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribed_channel_not_resubscribed_after_disconnect() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe trades failed");
    client
        .subscribe_quotes(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe quotes failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let subscriptions = state.subscriptions.lock().await;
                let trades_count = subscriptions.iter().filter(|(t, _)| t == "trades").count();
                let quotes_count = subscriptions.iter().filter(|(t, _)| t == "bbo").count();
                trades_count >= 1 && quotes_count >= 1
            }
        },
        Duration::from_secs(1),
    )
    .await;

    client
        .unsubscribe_quotes(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("unsubscribe quotes failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state.unsubscriptions.lock().await.iter().any(|value| {
                    value
                        .get("type")
                        .and_then(|t| t.as_str())
                        .is_some_and(|t| t == "bbo")
                })
            }
        },
        Duration::from_secs(1),
    )
    .await;

    state.clear_subscription_events().await;

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscription_events().await.is_empty() }
        },
        Duration::from_secs(1),
    )
    .await;

    state.drop_next_connection.store(true, Ordering::Relaxed);

    client
        .subscribe_book(InstrumentId::from("SOL-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe book (triggers disconnect) failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().filter(|(t, _)| t == "trades").count() >= 1
            }
        },
        Duration::from_secs(3),
    )
    .await;

    let subscriptions = state.subscriptions.lock().await;
    let quotes_count = subscriptions.iter().filter(|(t, _)| t == "bbo").count();
    let trades_count = subscriptions.iter().filter(|(t, _)| t == "trades").count();

    assert_eq!(
        quotes_count, 0,
        "quotes channel was resubscribed unexpectedly"
    );
    assert!(
        trades_count >= 1,
        "expected trades channel to be restored on reconnect"
    );

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_during_reconnect_does_not_reach_replacement_socket() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");
    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.unwrap();
    let btc = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client.subscribe_trades(btc).await.unwrap();
    client.subscribe_quotes(btc).await.unwrap();

    wait_until_async(
        || async { state.subscriptions.lock().await.len() == 2 },
        Duration::from_secs(2),
    )
    .await;

    let (resume, gate) = tokio::sync::oneshot::channel();
    *state.next_upgrade_gate.lock().await = Some(gate);
    assert!(client.request_reconnect());
    client.unsubscribe_quotes(btc).await.unwrap();
    client
        .subscribe_book_with_options(
            InstrumentId::from("SOL-USD-PERP.HYPERLIQUID"),
            Some(5),
            Some(2),
        )
        .await
        .unwrap();
    state.subscriptions.lock().await.clear();
    state.unsubscriptions.lock().await.clear();
    resume.send(()).unwrap();

    wait_until_async(
        || async {
            let subscriptions = state.subscriptions.lock().await;
            subscriptions.iter().any(|(t, _)| t == "trades")
                && subscriptions.iter().any(|(t, _)| t == "l2Book")
        },
        Duration::from_secs(5),
    )
    .await;

    let subscriptions = state.subscriptions.lock().await;
    assert!(subscriptions.iter().all(|(t, _)| t != "bbo"));
    for (_, book) in subscriptions.iter().filter(|(t, _)| t == "l2Book") {
        assert_eq!(book["nSigFigs"], 5);
        assert_eq!(book["mantissa"], 2);
    }
    assert!(state.unsubscriptions.lock().await.is_empty());
    drop(subscriptions);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_candle_subscription_survives_reconnection() {
    let state = Arc::new(TestServerState::default());
    state.drop_next_connection.store(true, Ordering::Relaxed);

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    let bar_type = BarType::from("BTC-USD-PERP.HYPERLIQUID-1-HOUR-LAST-EXTERNAL");
    client
        .subscribe_bars(bar_type)
        .await
        .expect("subscribe bars failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let subscriptions = state.subscriptions.lock().await;
                subscriptions.iter().any(|(t, _)| t == "candle")
            }
        },
        Duration::from_secs(1),
    )
    .await;

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().filter(|(t, _)| t == "candle").count() >= 2
            }
        },
        Duration::from_secs(3),
    )
    .await;

    let subscriptions = state.subscriptions.lock().await;
    let candle_subs: Vec<_> = subscriptions
        .iter()
        .filter(|(t, _)| t == "candle")
        .collect();

    assert!(
        !candle_subs.is_empty(),
        "expected candle subscription to be restored on reconnect"
    );

    for (_, sub) in &candle_subs {
        let has_btc = sub.get("coin").is_some_and(|c| c.as_str() == Some("BTC"));
        assert!(has_btc, "expected candle subscription for BTC coin");
    }

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_book_precision_options_survive_reconnection() {
    let state = Arc::new(TestServerState::default());
    state.drop_next_connection.store(true, Ordering::Relaxed);

    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_book_with_options(
            InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"),
            Some(5),
            Some(2),
        )
        .await
        .expect("subscribe failed");

    // Initial subscribe, then the resubscribe after the dropped connection
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().filter(|(t, _)| t == "l2Book").count() >= 2
            }
        },
        Duration::from_secs(3),
    )
    .await;

    let subscriptions = state.subscriptions.lock().await;
    let book_subs: Vec<_> = subscriptions
        .iter()
        .filter(|(t, _)| t == "l2Book")
        .collect();
    assert!(
        !book_subs.is_empty(),
        "expected l2Book subscription to be restored on reconnect"
    );

    for (_, sub) in &book_subs {
        assert_eq!(
            sub.get("nSigFigs").and_then(Value::as_u64),
            Some(5),
            "expected nSigFigs preserved in {sub}"
        );
        assert_eq!(
            sub.get("mantissa").and_then(Value::as_u64),
            Some(2),
            "expected mantissa preserved in {sub}"
        );
    }
    drop(subscriptions);

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_book_resubscribe_after_reconnect_cycle_reaches_venue() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_with_options(instrument_id, Some(5), None)
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().any(|(t, ok)| t == "l2Book" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    client.disconnect().await.expect("close failed");
    wait_for_connection_count(&state, 0, Duration::from_secs(5)).await;

    // A fresh socket has no venue-side subscriptions; the registry must not
    // gate the venue subscribe for the re-subscription after reconnecting
    client.connect().await.expect("reconnect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive after reconnect");

    client
        .subscribe_book_with_options(instrument_id, Some(5), None)
        .await
        .expect("resubscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().filter(|(t, ok)| t == "l2Book" && *ok).count() >= 2
            }
        },
        Duration::from_secs(2),
    )
    .await;

    let events = state.subscription_events().await;
    assert_eq!(
        events.iter().filter(|(t, ok)| t == "l2Book" && *ok).count(),
        2,
        "expected the post-reconnect subscription to reach the venue"
    );

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_book_subscribe_recovers_after_venue_reject() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    state.fail_next_subscription("l2Book").await;

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_with_options(instrument_id, Some(5), None)
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().any(|(t, ok)| t == "l2Book" && !*ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    // The venue rejected the stream; the engine-shaped recovery is
    // unsubscribe then subscribe, which must reach the venue again
    // (the registry entry must not gate the retry off)
    client
        .unsubscribe_book(instrument_id)
        .await
        .expect("unsubscribe failed");
    client
        .subscribe_book_with_options(instrument_id, Some(5), None)
        .await
        .expect("resubscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().any(|(t, ok)| t == "l2Book" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    let events = state.subscription_events().await;
    let l2_events: Vec<_> = events.iter().filter(|(t, _)| t == "l2Book").collect();
    assert_eq!(
        l2_events.len(),
        2,
        "expected the recovery subscribe to reach the venue"
    );
    assert!(
        !l2_events[0].1,
        "expected the first subscribe to be rejected"
    );
    assert!(l2_events[1].1, "expected the recovery subscribe to succeed");

    let subscriptions = state.subscriptions.lock().await;
    let (_, recovered) = subscriptions
        .iter()
        .find(|(t, _)| t == "l2Book")
        .expect("recovered subscription");
    assert_eq!(
        recovered.get("nSigFigs").and_then(Value::as_u64),
        Some(5),
        "expected recovery subscribe to preserve options"
    );
    drop(subscriptions);

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_book_deltas_keeps_shared_stream_for_depth() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book(instrument_id)
        .await
        .expect("subscribe deltas failed");
    client
        .subscribe_book_depth(instrument_id)
        .await
        .expect("subscribe depth failed");

    // Releasing deltas must not tear down the stream while depth remains;
    // releasing depth as the last use must. Commands are processed in
    // order, so a lone unsubscription after the final release proves the
    // deltas release sent none.
    client
        .unsubscribe_book(instrument_id)
        .await
        .expect("unsubscribe deltas failed");
    client
        .unsubscribe_book_depth(instrument_id)
        .await
        .expect("unsubscribe depth failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.unsubscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(2),
    )
    .await;

    let events = state.subscription_events().await;
    assert_eq!(
        events.iter().filter(|(t, _)| t == "l2Book").count(),
        1,
        "expected a single venue subscribe for the shared l2Book stream"
    );

    let unsubscriptions = state.unsubscriptions.lock().await;
    assert_eq!(
        unsubscriptions.len(),
        1,
        "expected a single venue unsubscribe after the last logical use released"
    );
    assert_eq!(
        unsubscriptions[0].get("type").and_then(Value::as_str),
        Some("l2Book"),
    );
    drop(unsubscriptions);

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_depth_only_unsubscribe_tears_down_stream_with_original_options() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_depth_with_options(instrument_id, Some(4), None)
        .await
        .expect("subscribe depth failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().any(|(t, ok)| t == "l2Book" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    client
        .unsubscribe_book_depth(instrument_id)
        .await
        .expect("unsubscribe depth failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.unsubscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(2),
    )
    .await;

    let unsubscriptions = state.unsubscriptions.lock().await;
    assert_eq!(
        unsubscriptions.len(),
        1,
        "expected depth-only unsubscribe to tear down the venue stream"
    );
    assert_eq!(
        unsubscriptions[0].get("type").and_then(Value::as_str),
        Some("l2Book"),
    );
    assert_eq!(
        unsubscriptions[0].get("coin").and_then(Value::as_str),
        Some("BTC"),
    );
    assert_eq!(
        unsubscriptions[0].get("nSigFigs").and_then(Value::as_u64),
        Some(4),
        "expected unsubscribe to carry the original subscription options"
    );
    drop(unsubscriptions);

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_resubscribe_book_echoes_original_options() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_book_with_options(instrument_id, Some(5), Some(2))
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().any(|(t, ok)| t == "l2Book" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    client
        .resubscribe_book(instrument_id)
        .await
        .expect("resubscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().filter(|(t, _)| t == "l2Book").count() >= 2
                    && !state.unsubscriptions.lock().await.is_empty()
            }
        },
        Duration::from_secs(2),
    )
    .await;

    let unsubscriptions = state.unsubscriptions.lock().await;
    assert_eq!(unsubscriptions.len(), 1);
    assert_eq!(
        unsubscriptions[0].get("type").and_then(Value::as_str),
        Some("l2Book"),
    );
    assert_eq!(
        unsubscriptions[0].get("nSigFigs").and_then(Value::as_u64),
        Some(5),
        "expected the targeted unsubscribe to echo the original options"
    );
    assert_eq!(
        unsubscriptions[0].get("mantissa").and_then(Value::as_u64),
        Some(2),
    );
    drop(unsubscriptions);

    let subscriptions = state.subscriptions.lock().await;
    let (_, resubscribed) = subscriptions
        .iter()
        .rev()
        .find(|(t, _)| t == "l2Book")
        .expect("resubscribed stream")
        .clone();
    assert_eq!(
        resubscribed.get("nSigFigs").and_then(Value::as_u64),
        Some(5),
        "expected the targeted resubscribe to preserve options"
    );
    assert_eq!(
        resubscribed.get("mantissa").and_then(Value::as_u64),
        Some(2),
    );
    drop(subscriptions);

    client
        .unsubscribe_book(instrument_id)
        .await
        .expect("unsubscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.unsubscriptions.lock().await.len() >= 2 }
        },
        Duration::from_secs(2),
    )
    .await;

    let unsubscriptions = state.unsubscriptions.lock().await;
    assert_eq!(
        unsubscriptions[1].get("nSigFigs").and_then(Value::as_u64),
        Some(5),
        "expected the registry to survive the targeted resubscribe"
    );
    drop(unsubscriptions);

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_resubscribe_book_skips_unregistered_stream() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .resubscribe_book(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("resubscribe of an unregistered stream should be a no-op");

    tokio::time::sleep(Duration::from_millis(300)).await;

    assert!(
        state.subscription_events().await.is_empty(),
        "no venue subscribe may result from an unregistered resubscribe"
    );
    assert!(state.unsubscriptions.lock().await.is_empty());

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_resubscribe_quotes_sends_unsubscribe_then_subscribe() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_quotes(instrument_id)
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().any(|(t, ok)| t == "bbo" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    client
        .resubscribe_quotes(instrument_id)
        .await
        .expect("resubscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().filter(|(t, _)| t == "bbo").count() >= 2
                    && !state.unsubscriptions.lock().await.is_empty()
            }
        },
        Duration::from_secs(2),
    )
    .await;

    let events = state.subscription_events().await;
    assert_eq!(
        events.iter().filter(|(t, _)| t == "bbo").count(),
        2,
        "expected the targeted resubscribe to reach the venue"
    );

    let unsubscriptions = state.unsubscriptions.lock().await;
    assert_eq!(unsubscriptions.len(), 1);
    assert_eq!(
        unsubscriptions[0].get("type").and_then(Value::as_str),
        Some("bbo"),
    );
    assert_eq!(
        unsubscriptions[0].get("coin").and_then(Value::as_str),
        Some("BTC"),
    );
    drop(unsubscriptions);

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_resubscribe_quotes_skips_unsubscribed_stream() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    let instrument_id = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client
        .subscribe_quotes(instrument_id)
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().any(|(t, ok)| t == "bbo" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    client
        .unsubscribe_quotes(instrument_id)
        .await
        .expect("unsubscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.unsubscriptions.lock().await.len() == 1 }
        },
        Duration::from_secs(2),
    )
    .await;

    client
        .resubscribe_quotes(instrument_id)
        .await
        .expect("resubscribe of an unsubscribed stream should be a no-op");

    tokio::time::sleep(Duration::from_millis(300)).await;

    let events = state.subscription_events().await;
    assert_eq!(
        events.iter().filter(|(t, _)| t == "bbo").count(),
        1,
        "no venue subscribe may result from an unsubscribed resubscribe",
    );

    let unsubscriptions = state.unsubscriptions.lock().await;
    assert_eq!(
        unsubscriptions.len(),
        1,
        "no venue unsubscribe may result from an unsubscribed resubscribe",
    );
    drop(unsubscriptions);

    client.disconnect().await.expect("close failed");
}

#[rstest]
#[tokio::test]
async fn test_request_reconnect_replays_subscriptions() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    assert!(
        !client.request_reconnect(),
        "a client that never connected must reject the reconnect request"
    );

    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().any(|(t, ok)| t == "trades" && *ok)
            }
        },
        Duration::from_secs(2),
    )
    .await;

    assert!(
        client.request_reconnect(),
        "an active connection must accept the reconnect request"
    );

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let events = state.subscription_events().await;
                events.iter().filter(|(t, ok)| t == "trades" && *ok).count() >= 2
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let events = state.subscription_events().await;
    assert!(
        events.iter().filter(|(t, ok)| t == "trades" && *ok).count() >= 2,
        "expected trades to be replayed after the forced reconnect, events: {events:?}"
    );

    wait_until_active(&client, 5.0)
        .await
        .expect("client should return to active after the forced reconnect");

    client.disconnect().await.expect("close failed");
}

#[tokio::test]
async fn test_all_mids_subscription() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    client
        .subscribe_all_mids()
        .await
        .expect("subscribe allMids failed");

    // Wait for subscription to be recorded
    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|(t, _)| t == "allMids")
            }
        },
        Duration::from_secs(5),
    )
    .await;

    // Receive allMids data
    let msg = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("timeout waiting for allMids message")
        .expect("no message received");

    match msg {
        NautilusWsMessage::CustomData(data) => {
            if let Data::Custom(custom) = data {
                let all_mids = custom
                    .data
                    .as_any()
                    .downcast_ref::<HyperliquidAllMids>()
                    .expect("expected HyperliquidAllMids");
                assert_eq!(all_mids.mids.len(), 3);
                assert!(
                    all_mids
                        .mids
                        .contains_key(&InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
                );
                assert!(
                    all_mids
                        .mids
                        .contains_key(&InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
                );
                assert!(
                    all_mids
                        .mids
                        .contains_key(&InstrumentId::from("SOL-USD-PERP.HYPERLIQUID"))
                );
            } else {
                panic!("expected CustomData, found {data:?}");
            }
        }
        other => panic!("unexpected message type: {other:?}"),
    }

    client.disconnect().await.expect("close failed");
}

#[tokio::test]
async fn test_all_mids_subscription_with_dex() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    client
        .subscribe_all_mids_with_dex(Some("hyperliquid"))
        .await
        .expect("subscribe allMids with dex failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|(t, _)| t == "allMids")
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let subscriptions = state.subscriptions.lock().await;
    let (_, subscription) = subscriptions
        .iter()
        .find(|(t, _)| t == "allMids")
        .expect("expected allMids subscription");
    assert_eq!(
        subscription.get("dex").and_then(|value| value.as_str()),
        Some("hyperliquid"),
    );

    let msg = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("timeout waiting for allMids message")
        .expect("no message received");

    match msg {
        NautilusWsMessage::CustomData(Data::Custom(custom)) => {
            assert_eq!(
                custom
                    .data_type
                    .metadata()
                    .and_then(|metadata| metadata.get_str("dex")),
                Some("hyperliquid"),
            );
        }
        other => panic!("unexpected message type: {other:?}"),
    }

    client.disconnect().await.expect("close failed");
}

#[tokio::test]
async fn test_all_mids_default_and_dex_subscriptions_emit_distinct_data_types() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    client
        .subscribe_all_mids()
        .await
        .expect("subscribe allMids failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|(topic, subscription)| {
                        topic == "allMids" && subscription.get("dex").is_none()
                    })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(next_all_mids_dex(&mut client).await.as_deref(), None);

    client
        .subscribe_all_mids_with_dex(Some("hyperliquid"))
        .await
        .expect("subscribe allMids with dex failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                let subscriptions = state.subscriptions.lock().await;
                let has_default = subscriptions.iter().any(|(topic, subscription)| {
                    topic == "allMids" && subscription.get("dex").is_none()
                });
                let has_dex = subscriptions.iter().any(|(topic, subscription)| {
                    topic == "allMids"
                        && subscription.get("dex").and_then(|value| value.as_str())
                            == Some("hyperliquid")
                });
                has_default && has_dex
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let emissions = [
        next_all_mids_emission(&mut client).await,
        next_all_mids_emission(&mut client).await,
    ];

    assert!(emissions.iter().any(|(dex, _)| dex.is_none()));
    assert!(
        emissions
            .iter()
            .any(|(dex, _)| dex.as_deref() == Some("hyperliquid"))
    );

    // Both emissions must carry the full `mids` payload, not just one.
    // The handler reuses the parsed map across subscribers via `mem::take`
    // on the final iteration; a regression that gives the moved-out empty
    // map to the wrong iteration would leave a count of zero here.
    for (dex, count) in &emissions {
        assert!(
            *count > 0,
            "AllMids emission for dex={dex:?} carried an empty mids map",
        );
    }

    client.disconnect().await.expect("close failed");
}

#[tokio::test]
async fn test_all_dexs_asset_ctxs_subscription_emits_normalized_custom_data() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");

    let mut client = connect_client(&ws_url, None).await;
    client.connect().await.expect("connect failed");
    client
        .subscribe_all_dexs_asset_ctxs()
        .await
        .expect("subscribe allDexsAssetCtxs failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .subscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|(t, _)| t == "allDexsAssetCtxs")
            }
        },
        Duration::from_secs(5),
    )
    .await;

    let msg = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("timeout waiting for allDexsAssetCtxs message")
        .expect("no message received");

    match msg {
        NautilusWsMessage::CustomData(Data::Custom(custom)) => {
            let payload = custom
                .data
                .as_any()
                .downcast_ref::<HyperliquidAllDexsAssetCtxs>()
                .expect("expected HyperliquidAllDexsAssetCtxs");
            assert_eq!(payload.entries.len(), 6);

            let btc = payload
                .entries
                .iter()
                .find(|entry| entry.instrument_id == InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
                .expect("expected BTC entry");
            assert_eq!(btc.dex, "");
            assert_eq!(btc.mark_price.to_string(), "77562.0");
            assert_eq!(btc.open_interest.to_string(), "27353.17682");

            let tsla = payload
                .entries
                .iter()
                .find(|entry| {
                    entry.instrument_id == InstrumentId::from("xyz:TSLA-USD-PERP.HYPERLIQUID")
                })
                .expect("expected xyz:TSLA entry");
            assert_eq!(tsla.dex, "xyz");
            assert_eq!(tsla.oracle_price.to_string(), "433.95");
            assert_eq!(tsla.day_base_volume.to_string(), "11640.042");
            assert!(tsla.impact_prices.is_some());
        }
        other => panic!("unexpected message type: {other:?}"),
    }

    client
        .unsubscribe_all_dexs_asset_ctxs()
        .await
        .expect("unsubscribe allDexsAssetCtxs failed");

    wait_until_async(
        || {
            let state = state.clone();
            async move {
                state
                    .unsubscriptions
                    .lock()
                    .await
                    .iter()
                    .any(|subscription| {
                        subscription.get("type").and_then(|value| value.as_str())
                            == Some("allDexsAssetCtxs")
                    })
            }
        },
        Duration::from_secs(5),
    )
    .await;

    client.disconnect().await.expect("close failed");
}

async fn next_all_mids_dex(client: &mut HyperliquidWebSocketClient) -> Option<String> {
    next_all_mids_emission(client).await.0
}

/// Reads one `AllMids` emission and returns `(dex, mids_count)` so callers can
/// assert both the routing metadata and that the payload itself was populated.
async fn next_all_mids_emission(
    client: &mut HyperliquidWebSocketClient,
) -> (Option<String>, usize) {
    let msg = tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("timeout waiting for allMids message")
        .expect("no message received");

    match msg {
        NautilusWsMessage::CustomData(Data::Custom(custom)) => {
            let all_mids = custom
                .data
                .as_any()
                .downcast_ref::<HyperliquidAllMids>()
                .expect("expected HyperliquidAllMids");
            let dex = custom
                .data_type
                .metadata()
                .and_then(|metadata| metadata.get_str("dex"))
                .map(ToString::to_string);
            (dex, all_mids.mids.len())
        }
        other => panic!("unexpected message type: {other:?}"),
    }
}
