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

//! Integration tests for Hyperliquid WebSocket client using a mock server.

use std::{
    collections::HashMap,
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc, Mutex,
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
use nautilus_core::{Params, UnixNanos};
use nautilus_hyperliquid::{
    common::enums::HyperliquidEnvironment,
    data_types::{
        HyperliquidAllDexsAssetCtxs, HyperliquidAllMids, HyperliquidPublicTrade,
        HyperliquidTwapHistory, HyperliquidTwapSliceFill,
    },
    websocket::{client::HyperliquidWebSocketClient, messages::NautilusWsMessage},
};
use nautilus_model::{
    data::{Bar, BarType, Data, DataType},
    identifiers::{AccountId, InstrumentId},
    types::Price,
};
use nautilus_network::{SocketState, SocketStateSink, websocket::TransportBackend};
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
    drop_on_quote_subscription: Arc<tokio::sync::Mutex<Option<&'static str>>>,
    hold_next_upgrade: Arc<AtomicBool>,
    upgrade_seen: Arc<tokio::sync::Notify>,
    upgrade_release: Arc<tokio::sync::Notify>,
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
            drop_on_quote_subscription: Arc::default(),
            hold_next_upgrade: Arc::default(),
            upgrade_seen: Arc::default(),
            upgrade_release: Arc::default(),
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

    async fn should_drop_on_subscription(&self, topic: &str, subscription: &Value) -> bool {
        if self.drop_next_connection.swap(false, Ordering::Relaxed) {
            return true;
        }

        if topic != "bbo" {
            return false;
        }

        let mut expected_coin = self.drop_on_quote_subscription.lock().await;
        if let Some(coin) = *expected_coin
            && subscription["coin"] == coin
        {
            *expected_coin = None;
            return true;
        }

        false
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
    if state.hold_next_upgrade.swap(false, Ordering::Relaxed) {
        state.upgrade_seen.notify_one();
        state.upgrade_release.notified().await;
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
                                        "allMids" => {
                                            send_all_mids_ack(
                                                &mut socket,
                                                "subscribe",
                                                subscription,
                                            )
                                            .await;
                                            all_mids_payload(all_mids_selector(subscription))
                                        }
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

                                if state
                                    .should_drop_on_subscription(sub_type, subscription)
                                    .await
                                {
                                    let _ = socket.send(Message::Close(None)).await;
                                    break;
                                }
                            }
                        }
                        Some("unsubscribe") => {
                            handle_unsubscribe(&mut socket, &state, payload.get("subscription"))
                                .await;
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

async fn handle_unsubscribe(
    socket: &mut WebSocket,
    state: &TestServerState,
    subscription: Option<&Value>,
) {
    let Some(subscription) = subscription else {
        return;
    };

    state
        .unsubscriptions
        .lock()
        .await
        .push(subscription.clone());
    let sub_type = subscription["type"].as_str().unwrap_or("unknown");
    let mut subs = state.subscriptions.lock().await;
    if sub_type != "allMids" {
        subs.retain(|(topic, _)| topic != sub_type);
        return;
    }

    let dex = all_mids_selector(subscription);
    subs.retain(|(topic, sub)| topic != "allMids" || all_mids_selector(sub) != dex);
    let remaining_dex = subs
        .iter()
        .find(|(topic, _)| topic == "allMids")
        .map(|(_, sub)| all_mids_selector(sub).to_owned());
    drop(subs);

    send_all_mids_ack(socket, "unsubscribe", subscription).await;
    // A queued frame can arrive for the removed selector
    let _ = socket
        .send(Message::Text(all_mids_payload(dex).to_string().into()))
        .await;

    if let Some(dex) = remaining_dex {
        let _ = socket
            .send(Message::Text(all_mids_payload(&dex).to_string().into()))
            .await;
    }
}

fn all_mids_selector(subscription: &Value) -> &str {
    subscription["dex"].as_str().unwrap_or_default()
}

fn all_mids_payload(dex: &str) -> Value {
    load_json(match dex {
        "" => "ws_allmids.json",
        "xyz" => "ws_allmids_xyz.json",
        _ => panic!("unexpected test DEX {dex}"),
    })
}

async fn send_all_mids_ack(socket: &mut WebSocket, method: &str, subscription: &Value) {
    let mut subscription = subscription.clone();
    if all_mids_selector(&subscription).is_empty() {
        subscription.as_object_mut().unwrap().remove("dex");
    }

    let ack = json!({
        "channel": "subscriptionResponse",
        "data": {"method": method, "subscription": subscription},
    });
    let _ = socket.send(Message::Text(ack.to_string().into())).await;
}

async fn start_ws_server(state: Arc<TestServerState>) -> SocketAddr {
    let router = Router::new()
        .route("/ws", get(handle_ws_upgrade))
        .with_state(state);
    serve_ws(router).await
}

async fn serve_ws(router: Router) -> SocketAddr {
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
    tokio::time::timeout(timeout, async {
        let mut checks = tokio::time::interval(Duration::from_millis(50));
        while !client.is_active() {
            checks.tick().await;
        }
    })
    .await
    .map_err(|_| anyhow::anyhow!("Timeout waiting for client to become active"))
}

async fn wait_for_subscription_events<F>(
    state: &TestServerState,
    timeout: Duration,
    predicate: F,
) -> Vec<(String, bool)>
where
    F: Fn(&[(String, bool)]) -> bool,
{
    wait_until_async(
        || async { predicate(&state.subscription_events.lock().await) },
        timeout,
    )
    .await;
    state.subscription_events().await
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

async fn recv_reconnected(client: &mut HyperliquidWebSocketClient) {
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = client.next_event().await.expect("WebSocket stream closed");

            if matches!(event, NautilusWsMessage::Reconnected) {
                break;
            }
        }
    })
    .await
    .expect("timed out waiting for reconnect notification");
}

async fn recv_candle(ws_client: &mut HyperliquidWebSocketClient) -> Bar {
    let event = tokio::time::timeout(Duration::from_secs(5), ws_client.next_event())
        .await
        .expect("timed out waiting for candle")
        .expect("WebSocket stream closed");

    let NautilusWsMessage::Candle(bar) = event else {
        panic!("Expected a candle, was: {event:?}");
    };

    bar
}

async fn recv_client_command(socket: &mut WebSocket) -> Value {
    let frame = tokio::time::timeout(Duration::from_secs(5), socket.recv())
        .await
        .expect("timed out waiting for WebSocket command")
        .expect("WebSocket stream closed")
        .unwrap();
    serde_json::from_str(&frame.into_text().unwrap()).unwrap()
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
#[tokio::test(start_paused = true)]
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

    state.hold_next_upgrade.store(true, Ordering::Relaxed);
    state.drop_next_connection.store(true, Ordering::Relaxed);
    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe failed");

    tokio::time::timeout(Duration::from_secs(5), state.upgrade_seen.notified())
        .await
        .expect("reconnect upgrade did not arrive");

    assert!(
        !client.is_active(),
        "Client should not be active during reconnection"
    );

    state.upgrade_release.notify_one();
    recv_reconnected(&mut client).await;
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
async fn test_client_remains_active_after_peer_ping() {
    let state = Arc::new(TestServerState::default());
    state.send_initial_ping.store(true, Ordering::Relaxed);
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

    let events = wait_for_subscription_events(&state, Duration::from_secs(5), |events| {
        events
            .iter()
            .any(|(topic, success)| topic == "trades" && *success)
    })
    .await;

    wait_until_async(
        || async { state.last_pong.lock().await.as_deref() == Some(TEST_PING_PAYLOAD) },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(events, vec![("trades".to_string(), true)]);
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

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .expect("subscribe call succeeded");

    let events = wait_for_subscription_events(&state, Duration::from_secs(2), |events| {
        events
            .iter()
            .any(|(topic, success)| topic == "trades" && !success)
    })
    .await;

    assert_eq!(events, vec![("trades".to_string(), false)]);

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

    wait_for_subscription_events(&state, Duration::from_secs(5), |events| !events.is_empty()).await;

    for (index, coin) in ["ETH", "SOL", "ATOM"].into_iter().enumerate() {
        state.clear_subscription_events().await;
        *state.drop_on_quote_subscription.lock().await = Some(coin);

        let instrument_id = InstrumentId::from(format!("{coin}-USD-PERP.HYPERLIQUID"));
        client.subscribe_quotes(instrument_id).await.unwrap();

        recv_reconnected(&mut client).await;

        // Expect the trigger frame followed by a replay of trades and every quote subscription.
        let events = wait_for_subscription_events(&state, Duration::from_secs(5), |events| {
            events.len() >= index + 3
        })
        .await;

        assert_eq!(
            events
                .iter()
                .filter(|(topic, ok)| topic == "trades" && *ok)
                .count(),
            1
        );
        assert!(client.is_active());
    }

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

    wait_for_subscription_events(&state, Duration::from_secs(5), |events| !events.is_empty()).await;
    state.hold_next_upgrade.store(true, Ordering::Relaxed);
    *state.drop_on_quote_subscription.lock().await = Some("ETH");
    client
        .subscribe_quotes(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), state.upgrade_seen.notified())
        .await
        .expect("reconnect upgrade did not arrive");
    assert!(!client.is_active());
    *state.drop_on_quote_subscription.lock().await = Some("ETH");
    state.upgrade_release.notify_one();

    recv_reconnected(&mut client).await;
    recv_reconnected(&mut client).await;
    wait_until_active(&client, 5.0).await.unwrap();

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

    state.fail_next_subscription("trades").await;
    *state.drop_on_quote_subscription.lock().await = Some("SOL");

    client
        .subscribe_quotes(InstrumentId::from("SOL-USD-PERP.HYPERLIQUID"))
        .await
        .expect("trigger disconnect");

    recv_reconnected(&mut client).await;

    let events = wait_for_subscription_events(&state, Duration::from_secs(5), |events| {
        events.iter().any(|(t, ok)| t == "trades" && !ok)
            && events.iter().any(|(t, ok)| t == "l2Book" && *ok)
            && events.iter().filter(|(t, ok)| t == "bbo" && *ok).count() >= 3
    })
    .await;

    assert_eq!(
        events.iter().filter(|(t, ok)| t == "trades" && !ok).count(),
        1
    );
    assert!(client.is_active());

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

    let event = tokio::time::timeout(Duration::from_secs(2), client.next_event())
        .await
        .expect("timed out waiting for trades");
    assert!(matches!(event, Some(NautilusWsMessage::Trades(trades)) if trades.len() == 1));

    // Subscribe should still work after next_event
    let result = client
        .subscribe_quotes(InstrumentId::from("ETH-USD-PERP.HYPERLIQUID"))
        .await;
    assert!(
        result.is_ok(),
        "Subscribe should work after next_event() is called"
    );
    wait_for_subscription_events(&state, Duration::from_secs(2), |events| {
        events.iter().any(|(t, ok)| t == "bbo" && *ok)
    })
    .await;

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
#[case("BID")]
#[case("ASK")]
#[case("MID")]
#[tokio::test]
async fn test_candle_subscription_rejects_quote_price_types(#[case] price_type: &str) {
    let (socket_tx, mut socket_rx) = tokio::sync::mpsc::channel(1);

    let router = Router::new().route(
        "/ws",
        get(move |upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(move |socket| async move {
                socket_tx.send(socket).await.unwrap();
            })
        }),
    );

    let addr = serve_ws(router).await;
    let ws_url = format!("ws://{addr}/ws");
    let mut ws_client = connect_client(&ws_url, None).await;
    ws_client.connect().await.unwrap();
    let mut socket = tokio::time::timeout(Duration::from_secs(5), socket_rx.recv())
        .await
        .expect("timed out waiting for WebSocket upgrade")
        .unwrap();

    let bar_type = BarType::from("BTC-USD-PERP.HYPERLIQUID-1-MINUTE-LAST-EXTERNAL");
    let invalid_bar_type =
        BarType::from(format!("BTC-USD-PERP.HYPERLIQUID-1-MINUTE-{price_type}-EXTERNAL").as_str());
    let subscription = json!({"type": "candle", "coin": "BTC", "interval": "1m"});
    let subscribe = json!({"method": "subscribe", "subscription": subscription});
    ws_client.subscribe_bars(bar_type).await.unwrap();
    assert_eq!(recv_client_command(&mut socket).await, subscribe);
    let ack = json!({"channel": "subscriptionResponse", "data": subscribe});
    socket
        .send(Message::Text(ack.to_string().into()))
        .await
        .unwrap();

    let mut candle = load_json("ws_candle.json");
    let open_ms = 1_703_875_200_000_u64;
    candle["data"]["t"] = json!(open_ms);
    candle["data"]["T"] = json!(open_ms + 59_999);
    socket
        .send(Message::Text(candle.to_string().into()))
        .await
        .unwrap();
    assert_eq!(recv_candle(&mut ws_client).await.bar_type, bar_type);
    assert_eq!(ws_client.subscription_count(), 1);

    let subscribe_error = ws_client
        .subscribe_bars(invalid_bar_type)
        .await
        .unwrap_err();
    assert_eq!(ws_client.get_bar_type("BTC", "1m"), Some(bar_type));
    let unsubscribe_error = ws_client
        .unsubscribe_bars(invalid_bar_type)
        .await
        .unwrap_err();
    assert_eq!(ws_client.get_bar_type("BTC", "1m"), Some(bar_type));

    // The next command proves neither rejected command reached the socket
    ws_client
        .subscribe_quotes(bar_type.instrument_id())
        .await
        .unwrap();
    assert_eq!(
        recv_client_command(&mut socket).await,
        json!({"method": "subscribe", "subscription": {"type": "bbo", "coin": "BTC"}})
    );

    candle["data"]["t"] = json!(open_ms + 60_000);
    candle["data"]["T"] = json!(open_ms + 119_999);
    socket
        .send(Message::Text(candle.to_string().into()))
        .await
        .unwrap();
    let following = recv_candle(&mut ws_client).await;
    assert_eq!(ws_client.subscription_count(), 1);

    ws_client.unsubscribe_bars(bar_type).await.unwrap();
    let unsubscribe = recv_client_command(&mut socket).await;

    let expected_error = format!("Hyperliquid candles do not support {price_type} bars");
    assert_eq!(subscribe_error.to_string(), expected_error);
    assert_eq!(unsubscribe_error.to_string(), expected_error);
    assert_eq!(following.bar_type, bar_type);
    assert_eq!(following.ts_event, UnixNanos::from_millis(open_ms + 60_000));
    assert_eq!(ws_client.get_bar_type("BTC", "1m"), None);
    assert_eq!(ws_client.subscription_count(), 0);
    assert_eq!(
        unsubscribe,
        json!({"method": "unsubscribe", "subscription": subscription})
    );
    ws_client.disconnect().await.unwrap();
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

    client
        .subscribe_trades(InstrumentId::from("BTC-USD-PERP.HYPERLIQUID"))
        .await
        .unwrap();

    let events = wait_for_subscription_events(&state, Duration::from_secs(2), |events| {
        events.iter().any(|(t, ok)| t == "trades" && *ok)
    })
    .await;

    assert_eq!(
        events,
        vec![("trades".to_string(), true)],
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

    client.subscribe_trades(instrument_id).await.unwrap();

    let events = wait_for_subscription_events(&state, Duration::from_secs(2), |events| {
        events.iter().any(|(t, ok)| t == "trades" && *ok)
    })
    .await;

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

    let states = Arc::new(Mutex::new(Vec::new()));
    let sink_states = Arc::clone(&states);

    let mut client = connect_client(&ws_url, None)
        .await
        .with_state_sink(SocketStateSink::new(move |socket_state| {
            sink_states.lock().unwrap().push(socket_state);
        }));
    let peer = client.clone();
    assert!(
        !client.request_reconnect(),
        "a client that never connected must reject the reconnect request"
    );

    client.connect().await.expect("connect failed");
    wait_until_active(&client, 2.0)
        .await
        .expect("client inactive");
    assert_eq!(*states.lock().unwrap(), vec![SocketState::Connected]);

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
        peer.request_reconnect(),
        "an active connection must accept the reconnect request"
    );
    assert_eq!(
        states.lock().unwrap().get(..2),
        Some(&[SocketState::Connected, SocketState::Disconnected][..]),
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
    wait_until_async(
        || {
            let states = Arc::clone(&states);
            async move { states.lock().unwrap().len() >= 3 }
        },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        *states.lock().unwrap(),
        vec![
            SocketState::Connected,
            SocketState::Disconnected,
            SocketState::Connected,
        ],
    );

    client.disconnect().await.expect("close failed");
    assert!(
        !peer.request_reconnect(),
        "a disconnected client must reject the reconnect request"
    );
    assert_eq!(
        *states.lock().unwrap(),
        vec![
            SocketState::Connected,
            SocketState::Disconnected,
            SocketState::Connected,
        ],
    );
}

#[rstest]
#[case(None, Some("xyz"))]
#[case(Some("xyz"), None)]
#[case(Some(""), Some("xyz"))]
#[tokio::test]
async fn test_all_mids_selector_routing(#[case] first: Option<&str>, #[case] second: Option<&str>) {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let ws_url = format!("ws://{addr}/ws");
    let mut client = connect_client(&ws_url, None).await;
    cache_all_mids_instruments(&client);
    client.connect().await.unwrap();

    for dex in [first, second] {
        let expected = if let Some(dex) = dex {
            client.subscribe_all_mids_with_dex(Some(dex)).await.unwrap();
            json!({"type": "allMids", "dex": dex})
        } else {
            client.subscribe_all_mids().await.unwrap();
            json!({"type": "allMids"})
        };

        assert_all_mids(&mut client, dex).await;

        let subscriptions = state.subscriptions.lock().await;
        assert_eq!(subscriptions.last().unwrap().1, expected);
    }

    assert!(client.request_reconnect());
    assert!(matches!(
        next_message(&mut client).await,
        NautilusWsMessage::Reconnected
    ));
    let mut selectors = [first, second];
    selectors.sort_unstable();

    for dex in selectors {
        assert_all_mids(&mut client, dex).await;
    }

    client
        .unsubscribe_all_mids_with_dex(first.filter(|dex| !dex.is_empty()))
        .await
        .unwrap();
    assert_all_mids(&mut client, second).await;

    client
        .unsubscribe_all_mids_with_dex(second.or(Some("")))
        .await
        .unwrap();
    let btc = InstrumentId::from("BTC-USD-PERP.HYPERLIQUID");
    client.subscribe_trades(btc).await.unwrap();
    assert!(matches!(
        next_message(&mut client).await,
        NautilusWsMessage::Trades(trades) if trades.len() == 1 && trades[0].instrument_id == btc
    ));

    client.disconnect().await.unwrap();
}

fn cache_all_mids_instruments(client: &HyperliquidWebSocketClient) {
    use nautilus_model::{
        enums::{AssetClass, CurrencyType},
        identifiers::Symbol,
        instruments::{BinaryOption, CurrencyPair, InstrumentAny},
        types::{Currency, Quantity},
    };

    let ts = UnixNanos::default();
    let purr = CurrencyPair::builder()
        .instrument_id(InstrumentId::from("PURR-USDC-SPOT.HYPERLIQUID"))
        .raw_symbol(Symbol::from("PURR/USDC"))
        .base_currency(Currency::new("PURR", 8, 0, "PURR", CurrencyType::Crypto))
        .quote_currency(Currency::USDC())
        .price_precision(7)
        .size_precision(0)
        .price_increment(Price::from("0.0000001"))
        .size_increment(Quantity::from("1"))
        .ts_event(ts)
        .ts_init(ts)
        .build()
        .unwrap();
    let outcome = BinaryOption::builder()
        .instrument_id(InstrumentId::from("11492-YES-OUTCOME.HYPERLIQUID"))
        .raw_symbol(Symbol::from("#114920"))
        .asset_class(AssetClass::Alternative)
        .currency(Currency::USDC())
        .activation_ns(ts)
        .expiration_ns(ts)
        .price_precision(6)
        .size_precision(0)
        .price_increment(Price::from("0.000001"))
        .size_increment(Quantity::from("1"))
        .ts_event(ts)
        .ts_init(ts)
        .build()
        .unwrap();
    client.cache_instrument(InstrumentAny::CurrencyPair(purr));
    client.cache_instrument(InstrumentAny::BinaryOption(outcome));
}

async fn assert_all_mids(client: &mut HyperliquidWebSocketClient, dex: Option<&str>) {
    let msg = next_message(client).await;

    let NautilusWsMessage::CustomData(Data::Custom(custom)) = msg else {
        panic!("expected allMids custom data, found {msg:?}");
    };

    let all_mids = custom
        .data
        .as_any()
        .downcast_ref::<HyperliquidAllMids>()
        .unwrap();

    let expected_data_type = DataType::new(
        "HyperliquidAllMids",
        dex.map(|dex| Params::new([("dex".to_owned(), json!(dex))].into())),
        None,
    );

    let expected_prices: &[(&str, &str)] = if dex == Some("xyz") {
        &[
            ("xyz:NVDA-USD-PERP.HYPERLIQUID", "212.925"),
            ("xyz:TSLA-USD-PERP.HYPERLIQUID", "250.0"),
            ("xyz:XYZ100-USD-PERP.HYPERLIQUID", "26482.5"),
        ]
    } else {
        &[
            ("BTC-USD-PERP.HYPERLIQUID", "48703.5"),
            ("ETH-USD-PERP.HYPERLIQUID", "1563.25"),
            ("SOL-USD-PERP.HYPERLIQUID", "59.47"),
            ("PURR-USDC-SPOT.HYPERLIQUID", "0.0755845"),
            ("11492-YES-OUTCOME.HYPERLIQUID", "0.064735"),
        ]
    };

    let expected_mids = expected_prices
        .iter()
        .map(|&(id, price)| (InstrumentId::from(id), Price::from(price)))
        .collect::<HashMap<_, _>>();

    assert_eq!(custom.data_type, expected_data_type);
    assert_eq!(custom.data_type.metadata(), expected_data_type.metadata());
    assert_eq!(all_mids.mids, expected_mids);
    assert_eq!(all_mids.ts_event, all_mids.ts_init);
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

async fn next_message(client: &mut HyperliquidWebSocketClient) -> NautilusWsMessage {
    tokio::time::timeout(Duration::from_secs(5), client.next_event())
        .await
        .expect("timeout waiting for WebSocket message")
        .expect("no message received")
}
