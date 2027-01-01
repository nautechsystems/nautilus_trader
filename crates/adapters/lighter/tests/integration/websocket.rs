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

//! Integration tests for the Lighter WebSocket client using a mock Axum server.
//!
//! A `TestServerState` records every inbound message from the client, a `handle_socket` task replies with venue
//! acks and pre-arranged update frames, and each test drives the public
//! [`LighterWebSocketClient`] surface and asserts on the resulting
//! [`NautilusWsMessage`] stream and the recorded server-side state.

use std::{
    net::SocketAddr,
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};

use ahash::AHashMap;
use axum::{
    Router,
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::get,
};
use futures_util::{SinkExt, StreamExt};
use nautilus_common::testing::wait_until_async;
use nautilus_core::UnixNanos;
use nautilus_lighter::{
    common::{
        consts::{
            LIGHTER_ERROR_CODE_ALREADY_SUBSCRIBED, LIGHTER_ERROR_CODE_WS_SUBSCRIBE_FAILED,
            SUBSCRIBE_RETRY_MAX,
        },
        enums::{LighterCandleResolution, LighterEnvironment, LighterProductType, LighterTxType},
        symbol::MarketRegistry,
    },
    websocket::{
        NautilusWsMessage,
        client::LighterWebSocketClient,
        messages::{LighterMarketSelection, LighterWsChannel},
    },
};
use nautilus_live::book::DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS;
use nautilus_model::{
    data::OrderBookDepth,
    enums::{BookAction, RecordFlag},
    identifiers::{InstrumentId, Symbol},
    instruments::{CryptoPerpetual, CurrencyPair, InstrumentAny},
    types::{Currency, Price, Quantity},
};
use nautilus_network::{
    SocketState, SocketStateSink, transport::TransportError, websocket::TransportBackend,
};
use parking_lot::Mutex;
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};

const PERP_MARKET_INDEX: i64 = 0;
const PERP_VENUE_SYMBOL: &str = "ETH";
const SECOND_MARKET_INDEX: i64 = 1;
const SECOND_VENUE_SYMBOL: &str = "BTC";
const SPOT_MARKET_INDEX: i64 = 2048;
const SPOT_VENUE_SYMBOL: &str = "ETH";

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("failed to read {filename}"));
    serde_json::from_str(&content).expect("invalid json")
}

fn perp_instrument(
    market_index: i64,
    venue_symbol: &str,
    registry: &MarketRegistry,
) -> InstrumentAny {
    let instrument_id = registry.insert(market_index, venue_symbol, LighterProductType::Perp);
    InstrumentAny::CryptoPerpetual(
        CryptoPerpetual::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::new(format!("{venue_symbol}-PERP")))
            .base_currency(Currency::from(venue_symbol))
            .quote_currency(Currency::from("USDC"))
            .settlement_currency(Currency::from("USDC"))
            .is_inverse(false)
            .price_precision(2)
            .size_precision(4)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.0001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

fn spot_instrument(
    market_index: i64,
    venue_symbol: &str,
    registry: &MarketRegistry,
) -> InstrumentAny {
    let instrument_id = registry.insert(market_index, venue_symbol, LighterProductType::Spot);
    InstrumentAny::CurrencyPair(
        CurrencyPair::builder()
            .instrument_id(instrument_id)
            .raw_symbol(Symbol::new(format!("{venue_symbol}-SPOT")))
            .base_currency(Currency::from(venue_symbol))
            .quote_currency(Currency::from("USDC"))
            .price_precision(2)
            .size_precision(4)
            .price_increment(Price::from("0.01"))
            .size_increment(Quantity::from("0.0001"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap(),
    )
}

// Queued test frames are sent one per handled subscribe in FIFO order
#[derive(Clone, Default)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    book_ack_mode: Arc<AtomicUsize>,
    nonbook_acks_silent: Arc<AtomicUsize>,
    upgrade_attempts: Arc<AtomicUsize>,
    transient_upgrade_failures: Arc<AtomicUsize>,
    reject_upgrade: Arc<AtomicBool>,
    subscribes: Arc<tokio::sync::Mutex<Vec<Value>>>,
    subscribe_answers: Arc<tokio::sync::Mutex<AHashMap<String, Value>>>,
    unsubscribes: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unsubscribe_answers: Arc<tokio::sync::Mutex<AHashMap<String, Vec<Value>>>>,
    send_txs: Arc<tokio::sync::Mutex<Vec<Value>>>,
    push_after_subscribe: Arc<tokio::sync::Mutex<Vec<String>>>,
    drop_after_next_subscribe: Arc<AtomicBool>,
}

impl TestServerState {
    async fn subscribes(&self) -> Vec<Value> {
        self.subscribes.lock().await.clone()
    }

    async fn unsubscribes(&self) -> Vec<Value> {
        self.unsubscribes.lock().await.clone()
    }

    async fn send_txs(&self) -> Vec<Value> {
        self.send_txs.lock().await.clone()
    }

    async fn enqueue_push(&self, frame: Value) {
        self.push_after_subscribe
            .lock()
            .await
            .push(frame.to_string());
    }

    async fn pop_push(&self) -> Option<String> {
        let mut q = self.push_after_subscribe.lock().await;
        if q.is_empty() {
            None
        } else {
            Some(q.remove(0))
        }
    }
}

async fn handle_ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<TestServerState>>,
) -> Response {
    state.upgrade_attempts.fetch_add(1, Ordering::SeqCst);

    if state.reject_upgrade.load(Ordering::SeqCst) {
        return StatusCode::UNAUTHORIZED.into_response();
    }

    if state
        .transient_upgrade_failures
        .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
            remaining.checked_sub(1)
        })
        .is_ok()
    {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }

    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: Arc<TestServerState>) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }

    // Send the initial Lighter handshake frame so any future control-frame
    // tests have a representative server greeting.
    let (mut sink, mut stream) = socket.split();
    let _ = sink
        .send(Message::Text(
            json!({"type":"connected"}).to_string().into(),
        ))
        .await;

    while let Some(message) = stream.next().await {
        let Ok(message) = message else { break };
        match message {
            Message::Text(text) => {
                let Ok(value) = serde_json::from_str::<Value>(&text) else {
                    continue;
                };

                let kind = value.get("type").and_then(Value::as_str).unwrap_or("");
                match kind {
                    "subscribe" => {
                        let channel = value
                            .get("channel")
                            .and_then(Value::as_str)
                            .map_or_default(|s| s.replace('/', ":"));

                        let mode = if channel.starts_with("order_book:") {
                            state.book_ack_mode.load(Ordering::SeqCst)
                        } else {
                            usize::from(
                                state
                                    .nonbook_acks_silent
                                    .try_update(Ordering::SeqCst, Ordering::SeqCst, |remaining| {
                                        remaining.checked_sub(1)
                                    })
                                    .is_ok(),
                            )
                        };

                        state.subscribes.lock().await.push(value.clone());

                        let ack = match mode {
                            2 => {
                                json!({"type":"error", "code": LIGHTER_ERROR_CODE_ALREADY_SUBSCRIBED, "message": format!("Already Subscribed to : {channel}")})
                            }
                            3 => {
                                json!({"type":"error", "code": LIGHTER_ERROR_CODE_WS_SUBSCRIBE_FAILED, "channel": channel, "message": "failed to subscribe"})
                            }
                            _ => json!({"type":"subscribed", "channel": channel}),
                        };

                        let ack = state
                            .subscribe_answers
                            .lock()
                            .await
                            .get(&channel)
                            .cloned()
                            .unwrap_or(ack);

                        if mode != 1
                            && sink
                                .send(Message::Text(ack.to_string().into()))
                                .await
                                .is_err()
                        {
                            break;
                        }

                        // Drain any pending push frame queued by the test.
                        if let Some(payload) = state.pop_push().await
                            && sink.send(Message::Text(payload.into())).await.is_err()
                        {
                            break;
                        }

                        if state
                            .drop_after_next_subscribe
                            .swap(false, Ordering::Relaxed)
                        {
                            let _ = sink.send(Message::Close(None)).await;
                            break;
                        }
                    }
                    "unsubscribe" => {
                        state.unsubscribes.lock().await.push(value.clone());

                        let channel = value
                            .get("channel")
                            .and_then(Value::as_str)
                            .map_or_default(|s| s.replace('/', ":"));

                        let answers = state
                            .unsubscribe_answers
                            .lock()
                            .await
                            .remove(&channel)
                            .unwrap_or_else(|| {
                                vec![json!({"type":"unsubscribed", "channel": channel})]
                            });

                        for answer in answers {
                            let _ = sink.send(Message::Text(answer.to_string().into())).await;
                        }
                    }
                    "jsonapi/sendtx" => {
                        state.send_txs.lock().await.push(value);
                    }
                    _ => {}
                }
            }
            Message::Ping(payload) if sink.send(Message::Pong(payload.clone())).await.is_err() => {
                break;
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    let mut count = state.connection_count.lock().await;
    *count = count.saturating_sub(1);
}

async fn start_ws_server(state: Arc<TestServerState>) -> SocketAddr {
    let router = Router::new()
        .route("/stream", get(handle_ws_upgrade))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ws listener");
    let addr = listener.local_addr().expect("local addr");

    tokio::spawn(async move {
        axum::serve(listener, router).await.expect("ws server");
    });

    wait_until_async(
        || async { tokio::net::TcpStream::connect(addr).await.is_ok() },
        Duration::from_secs(2),
    )
    .await;
    addr
}

struct ClientHarness {
    client: LighterWebSocketClient,
    registry: Arc<MarketRegistry>,
}

impl ClientHarness {
    async fn build(addr: SocketAddr) -> Self {
        Self::build_with_state_sink(addr, None).await
    }

    async fn build_with_state_sink(addr: SocketAddr, state_sink: Option<SocketStateSink>) -> Self {
        let registry = Arc::new(MarketRegistry::new());
        let perp = perp_instrument(PERP_MARKET_INDEX, PERP_VENUE_SYMBOL, &registry);
        let second = perp_instrument(SECOND_MARKET_INDEX, SECOND_VENUE_SYMBOL, &registry);
        let spot = spot_instrument(SPOT_MARKET_INDEX, SPOT_VENUE_SYMBOL, &registry);

        let client = LighterWebSocketClient::new(
            Some(format!("ws://{addr}/stream")),
            LighterEnvironment::Testnet,
            Arc::clone(&registry),
            TransportBackend::default(),
            5,
            Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
            None,
        );

        let mut client = match state_sink {
            Some(sink) => client.with_state_sink(sink),
            None => client,
        };

        client.cache_instruments(vec![
            (PERP_MARKET_INDEX, perp),
            (SECOND_MARKET_INDEX, second),
            (SPOT_MARKET_INDEX, spot),
        ]);
        client.connect().await.expect("connect");

        Self { client, registry }
    }

    fn instrument(&self, market_index: i64) -> InstrumentId {
        self.registry
            .instrument_id(market_index)
            .expect("registered")
    }
}

async fn next_event_within(
    client: &mut LighterWebSocketClient,
    timeout: Duration,
) -> Option<NautilusWsMessage> {
    next_event_matching(client, timeout, |_| true).await
}

async fn next_event_matching<F>(
    client: &mut LighterWebSocketClient,
    timeout: Duration,
    mut predicate: F,
) -> Option<NautilusWsMessage>
where
    F: FnMut(&NautilusWsMessage) -> bool,
{
    tokio::time::timeout(timeout, async {
        while let Some(event) = client.next_event().await {
            if predicate(&event) {
                return Some(event);
            }
        }

        None
    })
    .await
    .ok()
    .flatten()
}

async fn await_subscribe_count(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscribes.lock().await.len() >= target }
        },
        Duration::from_secs(2),
    )
    .await;
}

async fn await_unsubscribe_count(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.unsubscribes.lock().await.len() >= target }
        },
        Duration::from_secs(2),
    )
    .await;
}

async fn await_send_tx_count(state: &TestServerState, target: usize) {
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.send_txs.lock().await.len() >= target }
        },
        Duration::from_secs(2),
    )
    .await;
}

async fn await_upgrade_attempts(state: &TestServerState, target: usize) {
    wait_until_async(
        || async { state.upgrade_attempts.load(Ordering::SeqCst) >= target },
        Duration::from_secs(2),
    )
    .await;
}

async fn await_subscription_count(client: &LighterWebSocketClient, target: usize) {
    wait_until_async(
        || async { client.subscription_count() >= target },
        Duration::from_secs(2),
    )
    .await;
}

async fn await_subscription_count_at_most(client: &LighterWebSocketClient, target: usize) {
    wait_until_async(
        || async { client.subscription_count() <= target },
        Duration::from_secs(2),
    )
    .await;
}

/// Returns a clone of the `order_book` fixture rewritten to target a specific
/// `market_index`.
fn book_snapshot_frame_for_market(market_index: i64) -> Value {
    let mut frame = load_json("ws_order_book_subscribed.json");
    frame["channel"] = json!(format!("order_book:{market_index}"));
    frame
}

fn book_update_frame_for_market(market_index: i64) -> Value {
    let mut frame = json!({
        "channel": "order_book:0",
        "last_updated_at": 1_778_138_389_656_150_u64,
        "offset": 2165,
        "order_book": {
            "code": 0,
            "asks": [
                {"price": "2325.00", "size": "0.0000"},
                {"price": "2330.00", "size": "0.1200"}
            ],
            "bids": [
                {"price": "2000.00", "size": "0.0500"},
                {"price": "1999.00", "size": "0.0100"}
            ],
            "offset": 2165,
            "nonce": 904_846,
            "last_updated_at": 1_778_138_389_656_150_u64,
            "begin_nonce": 904_845
        },
        "timestamp": 1_778_138_583_602_u64,
        "type": "update/order_book"
    });
    frame["channel"] = json!(format!("order_book:{market_index}"));
    frame
}

fn book_update_frame_with_cached_changes() -> Value {
    book_update_frame_for_market(PERP_MARKET_INDEX)
}

fn assert_depth_matches_cached_changes(depth: &OrderBookDepth) {
    assert_eq!(depth.sequence, 904_846);
    assert_eq!(depth.bids[0].price, Price::from("2000.00"));
    assert_eq!(depth.bids[0].size, Quantity::from("0.0500"));
    assert_eq!(depth.bids[1].price, Price::from("1999.00"));
    assert_eq!(depth.bids[1].size, Quantity::from("0.0100"));
    assert_eq!(depth.asks[0].price, Price::from("2330.00"));
    assert_eq!(depth.asks[0].size, Quantity::from("0.1200"));
    assert_eq!(depth.asks[1].price, Price::from("2341.25"));
    assert_eq!(depth.asks[1].size, Quantity::from("340.1028"));
}

#[tokio::test]
async fn test_websocket_connection_lifecycle() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;

    let mut harness = ClientHarness::build(addr).await;
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.connection_count.lock().await == 1 }
        },
        Duration::from_secs(2),
    )
    .await;

    assert!(harness.client.is_active());

    harness.client.disconnect().await.expect("disconnect");
    wait_until_async(
        || {
            let state = state.clone();
            async move { *state.connection_count.lock().await == 0 }
        },
        Duration::from_secs(2),
    )
    .await;
}

#[tokio::test]
async fn test_initial_connect_retries_transient_upgrade_rejection() {
    let state = Arc::new(TestServerState::default());
    state.transient_upgrade_failures.store(1, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;

    let mut client = LighterWebSocketClient::new(
        Some(format!("ws://{addr}/stream")),
        LighterEnvironment::Testnet,
        Arc::new(MarketRegistry::new()),
        TransportBackend::default(),
        5,
        Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
        None,
    );

    client.connect().await.expect("connect after retry");

    assert_eq!(state.upgrade_attempts.load(Ordering::SeqCst), 2);
    assert!(client.is_active());

    client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_initial_connect_does_not_retry_permanent_upgrade_rejection() {
    let state = Arc::new(TestServerState::default());
    state.reject_upgrade.store(true, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;

    let mut client = LighterWebSocketClient::new(
        Some(format!("ws://{addr}/stream")),
        LighterEnvironment::Testnet,
        Arc::new(MarketRegistry::new()),
        TransportBackend::default(),
        5,
        Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
        None,
    );

    let error = client
        .connect()
        .await
        .expect_err("permanent rejection must fail");

    assert_eq!(state.upgrade_attempts.load(Ordering::SeqCst), 1);
    assert!(matches!(
        error.downcast_ref::<TransportError>(),
        Some(TransportError::UpgradeRejected(401)),
    ));
}

#[tokio::test]
async fn test_initial_connect_retries_share_configured_timeout_budget() {
    let state = Arc::new(TestServerState::default());
    state.transient_upgrade_failures.store(10, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;

    let mut client = LighterWebSocketClient::new(
        Some(format!("ws://{addr}/stream")),
        LighterEnvironment::Testnet,
        Arc::new(MarketRegistry::new()),
        TransportBackend::default(),
        1,
        Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
        None,
    );

    let error = tokio::time::timeout(Duration::from_secs(2), client.connect())
        .await
        .expect("initial connect exceeded configured timeout budget")
        .expect_err("transient rejections must exhaust the timeout budget");

    assert_eq!(
        error.to_string(),
        "Lighter WebSocket initial connection timeout after 1 seconds",
    );
    // The shared deadline can expire before the second attempt under scheduler load
    let attempts = state.upgrade_attempts.load(Ordering::SeqCst);
    assert!((1..=2).contains(&attempts), "upgrade attempts: {attempts}");
}

#[tokio::test]
async fn test_disconnect_cancels_initial_connect_and_allows_retry() {
    let state = Arc::new(TestServerState::default());
    state.transient_upgrade_failures.store(10, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;

    let client = LighterWebSocketClient::new(
        Some(format!("ws://{addr}/stream")),
        LighterEnvironment::Testnet,
        Arc::new(MarketRegistry::new()),
        TransportBackend::default(),
        5,
        Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
        None,
    );

    let mut connecting_client = client.clone();
    let mut disconnecting_client = client;

    let connect_task = tokio::spawn(async move {
        let result = connecting_client.connect().await;
        (connecting_client, result)
    });

    await_upgrade_attempts(&state, 1).await;

    disconnecting_client
        .disconnect()
        .await
        .expect("cancel initial connect");
    let (mut reconnecting_client, result) =
        tokio::time::timeout(Duration::from_secs(1), connect_task)
            .await
            .expect("initial connect cancellation timeout")
            .expect("initial connect task");

    let error = result.expect_err("initial connect must be cancelled");
    let transport_error = error
        .downcast_ref::<TransportError>()
        .expect("transport cancellation error");

    let TransportError::Io(io_error) = transport_error else {
        panic!("expected I/O cancellation error, was {transport_error:?}");
    };

    assert_eq!(io_error.kind(), std::io::ErrorKind::Interrupted);

    state.transient_upgrade_failures.store(0, Ordering::SeqCst);
    reconnecting_client.connect().await.expect("reconnect");

    assert!(reconnecting_client.is_active());

    reconnecting_client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_state_sink_reports_connection_loss_and_recovery() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;

    let observed = Arc::new(Mutex::new(Vec::new()));
    let recorded = Arc::clone(&observed);
    let sink = SocketStateSink::new(move |state| recorded.lock().push(state));

    let harness = ClientHarness::build_with_state_sink(addr, Some(sink)).await;
    assert_eq!(*observed.lock(), vec![SocketState::Connected]);

    // The server acks this subscribe and then closes, so the client observes a
    // connection loss rather than a graceful disconnect.
    state
        .drop_after_next_subscribe
        .store(true, Ordering::Relaxed);
    harness
        .client
        .subscribe_book(harness.instrument(PERP_MARKET_INDEX))
        .await
        .expect("subscribe_book");
    await_subscribe_count(&state, 1).await;

    wait_until_async(
        || {
            let observed = observed.clone();
            async move { observed.lock().len() >= 3 }
        },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(
        *observed.lock(),
        vec![
            SocketState::Connected,
            SocketState::Disconnected,
            SocketState::Connected,
        ]
    );
}

#[tokio::test]
async fn test_subscribe_book_sends_outbound_slash_payload() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    assert_eq!(harness.client.subscription_count(), 0, "initial state");

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("subscribe_book");

    await_subscribe_count(&state, 1).await;
    let subs = state.subscribes().await;
    assert_eq!(subs[0]["type"], "subscribe");
    assert_eq!(subs[0]["channel"], "order_book/0");
    assert!(subs[0].get("auth").is_none());

    // The harness sends the `subscribed` ack synchronously; pin the
    // SubscriptionState transition to confirmed.
    await_subscription_count(&harness.client, 1).await;
    assert_eq!(harness.client.subscription_count(), 1);

    harness.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::deltas(true, false)]
#[case::depth(false, true)]
#[case::shared(true, true)]
#[tokio::test]
async fn test_new_session_resends_order_book_subscriptions(
    #[case] deltas: bool,
    #[case] depth: bool,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let mut new_session_count = None;

    for session in 0..2 {
        if session == 1 {
            harness.client.connect().await.expect("second connect");
            new_session_count = Some(harness.client.subscription_count());
        }

        if deltas {
            harness
                .client
                .subscribe_book(id)
                .await
                .expect("subscribe_book");
        }

        if depth {
            harness
                .client
                .subscribe_book_depth(id)
                .await
                .expect("subscribe_book_depth");
        }

        await_subscribe_count(&state, session + 1).await;
        await_subscription_count(&harness.client, 1).await;
        harness.client.connect().await.expect("already connected");
        assert_eq!(harness.client.subscription_count(), 1);
        harness.client.disconnect().await.expect("disconnect");
    }

    assert_eq!(new_session_count, Some(0));
    assert_eq!(state.upgrade_attempts.load(Ordering::SeqCst), 2);
    assert_eq!(
        state.subscribes().await,
        vec![
            json!({"type": "subscribe", "channel": "order_book/0"}),
            json!({"type": "subscribe", "channel": "order_book/0"}),
        ]
    );
}

#[tokio::test]
async fn test_unsubscribe_book_sends_outbound_payload() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness.client.subscribe_book(id).await.expect("subscribe");
    await_subscribe_count(&state, 1).await;

    harness
        .client
        .unsubscribe_book(id)
        .await
        .expect("unsubscribe");
    await_unsubscribe_count(&state, 1).await;

    let unsubs = state.unsubscribes().await;
    assert_eq!(unsubs[0]["type"], "unsubscribe");
    assert_eq!(unsubs[0]["channel"], "order_book/0");

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_subscribe_candles_sends_outbound_slash_payload() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_candles(id, LighterCandleResolution::OneMinute)
        .await
        .expect("subscribe_candles");

    await_subscribe_count(&state, 1).await;
    let subs = state.subscribes().await;
    assert_eq!(subs[0]["type"], "subscribe");
    assert_eq!(subs[0]["channel"], "candle/0/1m");
    assert!(subs[0].get("auth").is_none());

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_unsubscribe_candles_sends_outbound_payload() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_candles(id, LighterCandleResolution::OneMinute)
        .await
        .expect("subscribe");
    await_subscribe_count(&state, 1).await;

    harness
        .client
        .unsubscribe_candles(id, LighterCandleResolution::OneMinute)
        .await
        .expect("unsubscribe");
    await_unsubscribe_count(&state, 1).await;

    let unsubs = state.unsubscribes().await;
    assert_eq!(unsubs[0]["type"], "unsubscribe");
    assert_eq!(unsubs[0]["channel"], "candle/0/1m");

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_subscribe_candles_rejects_one_week_before_queueing() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    let err = harness
        .client
        .subscribe_candles(id, LighterCandleResolution::OneWeek)
        .await
        .unwrap_err();

    assert!(
        err.to_string()
            .contains("not offered on the Lighter candle WebSocket stream"),
        "expected WS-streamable rejection, was: {err}",
    );
    // No outbound payload should have been queued.
    assert!(state.subscribes().await.is_empty());

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_send_tx_sends_outbound_payload() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let tx_info_str = r#"{"example":"signed"}"#.to_string();
    let raw = serde_json::value::RawValue::from_string(tx_info_str.clone()).expect("valid JSON");
    harness
        .client
        .send_tx(LighterTxType::CreateOrder as u8, raw)
        .await
        .expect("send_tx");

    await_send_tx_count(&state, 1).await;
    let send_txs = state.send_txs().await;
    assert_eq!(send_txs.len(), 1, "sendTx must dispatch exactly once");
    assert_eq!(send_txs[0]["type"], "jsonapi/sendtx");
    assert_eq!(
        send_txs[0]["data"]["tx_type"],
        LighterTxType::CreateOrder as u8,
    );
    let expected: Value = serde_json::from_str(&tx_info_str).expect("parse expected");
    assert_eq!(send_txs[0]["data"]["tx_info"], expected);

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_send_tx_errors_when_handler_unavailable() {
    let registry = Arc::new(MarketRegistry::new());

    let client = LighterWebSocketClient::new(
        Some("ws://127.0.0.1:9/stream".to_string()),
        LighterEnvironment::Testnet,
        registry,
        TransportBackend::default(),
        5,
        Duration::from_secs(DEFAULT_BOOK_SNAPSHOT_TIMEOUT_SECS),
        None,
    );

    let raw = serde_json::value::RawValue::from_string("{}".to_string()).expect("valid JSON");
    let err = client
        .send_tx(LighterTxType::CreateOrder as u8, raw)
        .await
        .expect_err("send_tx should fail before connect");
    assert!(err.to_string().contains("handler unavailable"));
}

#[tokio::test]
async fn test_order_book_update_before_snapshot_is_dropped() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_order_book_update.json"))
        .await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness.client.subscribe_book(id).await.expect("subscribe");

    assert!(
        next_event_within(&mut harness.client, Duration::from_millis(300))
            .await
            .is_none(),
        "pre-snapshot update/order_book must not seed or clear the book",
    );

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger snapshot push");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("expected snapshot after dropped update");

    let NautilusWsMessage::Deltas(deltas) = event else {
        panic!("expected Deltas, was {event:?}");
    };

    assert_eq!(deltas.instrument_id, id);
    let first = deltas.deltas.first().expect("at least one delta");
    assert_eq!(first.action, BookAction::Clear);
    assert!(
        deltas
            .deltas
            .iter()
            .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
        "later subscribed/order_book must still seed the book",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::control_ack_only(0)]
#[case::silent(1)]
#[case::already_subscribed(2)]
#[tokio::test]
async fn book_missing_initial_snapshot_recovers(#[case] mode: usize) {
    let state = Arc::new(TestServerState::default());
    state.book_ack_mode.store(mode, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let subscriber = harness.client.clone();

    let subscription = tokio::spawn(async move { subscriber.subscribe_book(id).await });
    await_subscribe_count(&state, 1).await;
    // The replacement receives a typed snapshot after the first deadline expires.
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    if mode == 0 {
        // The missing predecessor snapshot leaves one trailing completion to retire.
        state
            .enqueue_push(load_json("ws_order_book_subscribed.json"))
            .await;
    }

    state.book_ack_mode.store(0, Ordering::SeqCst);
    let event = next_event_within(&mut harness.client, Duration::from_secs(30))
        .await
        .unwrap();

    let NautilusWsMessage::Deltas(deltas) = event else {
        panic!("expected snapshot deltas");
    };

    subscription.await.unwrap().unwrap();

    assert_eq!(deltas.instrument_id, id);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);

    let replacements = if mode == 0 { 2 } else { 1 };
    assert_eq!(state.subscribes().await.len(), replacements + 1);
    assert_eq!(state.unsubscribes().await.len(), replacements);
    harness.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn book_rejected_subscription_allows_resubscribe() {
    let state = Arc::new(TestServerState::default());
    state.book_ack_mode.store(3, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);

    let error = harness
        .client
        .subscribe_book(id)
        .await
        .expect_err("venue rejection must fail the subscribe");
    let subscribes_after_rejection = state.subscribes().await.len();

    state.book_ack_mode.store(0, Ordering::SeqCst);
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("resubscribe after rejection");
    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("snapshot deltas");

    let NautilusWsMessage::Deltas(deltas) = event else {
        panic!("expected snapshot Deltas, was {event:?}");
    };

    assert!(
        error.to_string().contains("30012"),
        "unexpected rejection: {error}"
    );
    assert_eq!(subscribes_after_rejection, 1);
    assert_eq!(deltas.instrument_id, id);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert_eq!(state.subscribes().await.len(), 2);
    assert!(state.unsubscribes().await.is_empty());

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn book_subscribe_failure_preserves_distinct_waiting_subscriber() {
    let state = Arc::new(TestServerState::default());
    state.book_ack_mode.store(1, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let failed_id = harness.instrument(PERP_MARKET_INDEX);
    let valid_id = harness.instrument(SECOND_MARKET_INDEX);
    let failed_client = harness.client.clone();
    let valid_client = harness.client.clone();

    let failed = tokio::spawn(async move { failed_client.subscribe_book(failed_id).await });
    await_subscribe_count(&state, 1).await;
    state
        .enqueue_push(load_json("ws_order_book_subscribe_failed.json"))
        .await;

    let valid = tokio::spawn(async move { valid_client.subscribe_book(valid_id).await });
    await_subscribe_count(&state, 2).await;

    let error = tokio::time::timeout(Duration::from_secs(2), failed)
        .await
        .expect("failed subscription must answer")
        .unwrap()
        .unwrap_err();
    let mut snapshot = load_json("ws_order_book_subscribed.json");
    snapshot["channel"] = json!("order_book:1");
    state.enqueue_push(snapshot).await;
    harness.client.subscribe_trades(failed_id).await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), valid)
        .await
        .expect("valid subscription must acknowledge")
        .unwrap()
        .unwrap();
    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("valid snapshot");

    let NautilusWsMessage::Deltas(deltas) = event else {
        panic!("expected valid snapshot Deltas, was {event:?}");
    };

    assert_eq!(
        error.to_string(),
        "client error: client error: venue rejected the WebSocket subscribe with code 30012: order_book:0"
    );
    assert_eq!(deltas.instrument_id, valid_id);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert_eq!(state.subscribes().await.len(), 3);
    assert!(state.unsubscribes().await.is_empty());
    harness.client.disconnect().await.unwrap();
}

#[rstest]
#[case::limit(
    json!({"error": {"code": 23001, "message": "Too Many Subscriptions!"}}),
    "code 23001: too many subscriptions"
)]
#[case::invalid_channel(
    json!({"error": {"code": 30005, "message": "Invalid Channel:  (marketId)"}}),
    "code 30005: invalid channel"
)]
#[tokio::test]
async fn unnamed_rejection_fails_rejected_subscriber_and_frees_its_slot(
    #[case] rejection: Value,
    #[case] reason: &str,
) {
    let state = Arc::new(TestServerState::default());
    state.nonbook_acks_silent.store(2, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let accepted_id = harness.instrument(PERP_MARKET_INDEX);
    let rejected_id = harness.instrument(SECOND_MARKET_INDEX);
    let accepted_client = harness.client.clone();
    let rejected_client = harness.client.clone();

    let accepted = tokio::spawn(async move { accepted_client.subscribe_trades(accepted_id).await });
    await_subscribe_count(&state, 1).await;
    state.enqueue_push(rejection).await;
    state
        .enqueue_push(json!({"type": "subscribed", "channel": "trade:0"}))
        .await;

    let rejected = tokio::spawn(async move { rejected_client.subscribe_trades(rejected_id).await });
    await_subscribe_count(&state, 2).await;

    // The mock pushes one frame per subscribe, so this one releases the delayed acknowledgement
    harness.client.subscribe_book(accepted_id).await.unwrap();

    tokio::time::timeout(Duration::from_secs(10), accepted)
        .await
        .expect("accepted subscription must acknowledge")
        .unwrap()
        .unwrap();
    let error = tokio::time::timeout(Duration::from_secs(10), rejected)
        .await
        .expect("rejected subscription must answer")
        .unwrap()
        .unwrap_err();
    harness.client.subscribe_trades(rejected_id).await.unwrap();

    assert_eq!(
        error.to_string(),
        format!(
            "client error: subscription trade:1 failed after 1 attempts: venue rejected the \
             WebSocket subscribe with {reason}"
        )
    );
    assert_eq!(state.subscribes().await.len(), 4);
    harness.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn invalid_channel_after_unsubscribe_sends_slow_subscribe_again() {
    let state = Arc::new(TestServerState::default());
    state.nonbook_acks_silent.store(2, Ordering::SeqCst);
    state.unsubscribe_answers.lock().await.insert(
        "trade:1".to_string(),
        vec![
            json!({"error": {"code": 30005, "message": "Invalid Channel:  (marketId)"}}),
            json!({"error": {"code": 30002, "message": "Not Subscribed to : trade:1"}}),
        ],
    );
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let slow_id = harness.instrument(PERP_MARKET_INDEX);
    let invalid_id = harness.instrument(SECOND_MARKET_INDEX);
    let slow_client = harness.client.clone();
    let invalid_client = harness.client.clone();

    let slow = tokio::spawn(async move { slow_client.subscribe_trades(slow_id).await });
    await_subscribe_count(&state, 1).await;

    let invalid = tokio::spawn(async move { invalid_client.subscribe_trades(invalid_id).await });
    await_subscribe_count(&state, 2).await;
    harness.client.unsubscribe_trades(invalid_id).await.unwrap();

    let error = tokio::time::timeout(Duration::from_secs(10), invalid)
        .await
        .expect("unsubscribed subscription must answer")
        .unwrap()
        .unwrap_err();

    tokio::time::timeout(Duration::from_secs(10), slow)
        .await
        .expect("slow subscription must acknowledge")
        .unwrap()
        .unwrap();

    assert_eq!(
        error.to_string(),
        "client error: subscription cancelled before venue acknowledgement: trade:1"
    );
    let channels: Vec<_> = state
        .subscribes()
        .await
        .into_iter()
        .map(|frame| frame["channel"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(channels, ["trade/0", "trade/1", "trade/0"]);
    harness.client.disconnect().await.unwrap();
}

// Each entry lists the answers sent for one unsubscribe: 30005 or 30002 with a refused market
#[rstest]
#[case::paired(|i, _| vec![(30005, i), (30002, i)])]
#[case::grouped(|i, count| {
    let rejections = if i == 0 { count } else { 0 };
    (0..rejections).map(|j| (30005, j)).chain([(30002, i)]).collect()
})]
#[case::overlapping(|i, count| {
    let mut answers = vec![(30005, i)];
    answers.extend((i > 0).then(|| (30002, i - 1)));
    answers.extend((i + 1 == count).then_some((30002, i)));
    answers
})]
#[tokio::test]
async fn canceled_invalid_channels_do_not_fail_slow_valid_subscribes(
    #[case] answers: fn(i64, i64) -> Vec<(u64, i64)>,
) {
    const REFUSED: i64 = 12;

    let state = Arc::new(TestServerState::default());
    state
        .nonbook_acks_silent
        .store(1 + usize::try_from(REFUSED).unwrap(), Ordering::SeqCst);
    state.book_ack_mode.store(1, Ordering::SeqCst);

    for i in 0..REFUSED {
        let frames = answers(i, REFUSED)
            .into_iter()
            .map(|(code, market)| {
                let message = if code == 30005 {
                    "Invalid Channel:  (marketId)".to_string()
                } else {
                    format!("Not Subscribed to : market_stats:{}", 100 + market)
                };

                json!({"error": {"code": code, "message": message}})
            })
            .collect();

        state
            .unsubscribe_answers
            .lock()
            .await
            .insert(format!("market_stats:{}", 100 + i), frames);
    }

    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let quotes_client = harness.client.clone();
    let book_client = harness.client.clone();

    let quotes = tokio::spawn(async move { quotes_client.subscribe_quotes(id).await });

    let book = tokio::spawn(async move { book_client.subscribe_book(id).await });
    let mut refused = Vec::new();

    for i in 0..REFUSED {
        let client = harness.client.clone();

        refused.push(tokio::spawn(async move {
            let selection = LighterMarketSelection::Market(100 + i);
            client.subscribe_market_stats(selection).await
        }));
    }

    await_subscribe_count(&state, usize::try_from(REFUSED).unwrap() + 2).await;

    // The mock pushes one frame per subscribe, so the replacement book finds a snapshot
    for _ in 0..3 {
        state
            .enqueue_push(load_json("ws_order_book_subscribed.json"))
            .await;
    }

    state.book_ack_mode.store(0, Ordering::SeqCst);

    for i in 0..REFUSED {
        let selection = LighterMarketSelection::Market(100 + i);
        harness
            .client
            .unsubscribe_market_stats(selection)
            .await
            .unwrap();
    }

    for subscription in refused {
        let error = subscription.await.unwrap().unwrap_err();
        assert!(error.to_string().contains("cancelled"), "{error}");
    }

    for subscription in [quotes, book] {
        tokio::time::timeout(Duration::from_secs(30), subscription)
            .await
            .expect("valid subscription must acknowledge")
            .unwrap()
            .unwrap();
    }

    let event = next_event_within(&mut harness.client, Duration::from_secs(10))
        .await
        .expect("book snapshot");
    let subscribes = state.subscribes().await;
    let sent = |channel: &str| {
        subscribes
            .iter()
            .filter(|frame| frame["channel"] == channel)
            .count()
    };

    assert!(matches!(event, NautilusWsMessage::Deltas(_)), "{event:?}");

    // The first send plus the retries, which must stay below the retry limit
    let expected = 2..=usize::from(SUBSCRIBE_RETRY_MAX);
    assert!(expected.contains(&sent("ticker/0")), "{}", sent("ticker/0"));
    assert!(
        expected.contains(&sent("order_book/0")),
        "{}",
        sent("order_book/0")
    );
    harness.client.disconnect().await.unwrap();
}

#[rstest]
#[case::rate_limit(30009)]
#[case::inflight_limit(30010)]
#[tokio::test]
async fn resubscribe_completes_after_rejected_unsubscribe(#[case] code: u64) {
    let state = Arc::new(TestServerState::default());
    state.nonbook_acks_silent.store(2, Ordering::SeqCst);
    state.unsubscribe_answers.lock().await.insert(
        "trade:1".to_string(),
        vec![json!({"error": {"code": code}})],
    );
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let other_id = harness.instrument(PERP_MARKET_INDEX);
    let id = harness.instrument(SECOND_MARKET_INDEX);
    let canceled_client = harness.client.clone();
    let client = harness.client.clone();

    let canceled = tokio::spawn(async move { canceled_client.subscribe_trades(id).await });
    await_subscribe_count(&state, 1).await;
    harness.client.unsubscribe_trades(id).await.unwrap();
    canceled.await.unwrap().unwrap_err();
    wait_until_async(
        || async { state.unsubscribes().await.len() == 1 },
        Duration::from_secs(10),
    )
    .await;

    // The late answer to the first pair arrives while the new subscribe is in flight
    state
        .enqueue_push(json!({"error": {"code": 30002, "message": "Not Subscribed to : trade:1"}}))
        .await;

    let resubscribed = tokio::spawn(async move { client.subscribe_trades(id).await });
    await_subscribe_count(&state, 2).await;

    // The mock pushes one frame per subscribe, so this one releases the delayed acknowledgement
    state
        .enqueue_push(json!({"type": "subscribed", "channel": "trade:1"}))
        .await;
    harness.client.subscribe_trades(other_id).await.unwrap();

    tokio::time::timeout(Duration::from_secs(10), resubscribed)
        .await
        .expect("new subscription must acknowledge")
        .unwrap()
        .unwrap();
    assert_eq!(state.subscribes().await.len(), 3);
    harness.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn invalid_channels_beyond_inflight_limit_all_fail() {
    const REQUESTS: usize = 40;

    let state = Arc::new(TestServerState::default());
    state.nonbook_acks_silent.store(REQUESTS, Ordering::SeqCst);

    for _ in 0..REQUESTS {
        state
            .enqueue_push(
                json!({"error": {"code": 30005, "message": "Invalid Channel:  (marketId)"}}),
            )
            .await;
    }

    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let mut subscriptions = Vec::new();

    for market_index in 100..100 + i64::try_from(REQUESTS).unwrap() {
        let client = harness.client.clone();

        subscriptions.push(tokio::spawn(async move {
            let selection = LighterMarketSelection::Market(market_index);
            (market_index, client.subscribe_market_stats(selection).await)
        }));
    }

    for subscription in subscriptions {
        let (market_index, result) = tokio::time::timeout(Duration::from_secs(30), subscription)
            .await
            .expect("rejected subscription must answer")
            .unwrap();

        assert_eq!(
            result.unwrap_err().to_string(),
            format!(
                "client error: subscription market_stats:{market_index} failed after 1 attempts: \
                 venue rejected the WebSocket subscribe with code 30005: invalid channel"
            )
        );
    }

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness.client.subscribe_trades(id).await.unwrap();

    assert_eq!(state.subscribes().await.len(), REQUESTS + 1);
    assert_eq!(harness.client.subscription_count(), 1);
    harness.client.disconnect().await.unwrap();
}

#[rstest]
#[case::limit_rejects_deltas(json!({"error": {"code": 23001}}), "23001", false)]
#[case::invalid_channel_rejects_deltas(json!({"error": {"code": 30005}}), "30005", false)]
#[case::venue_rejects_depth(
    json!({"type": "error", "code": 30012, "channel": "order_book:0"}),
    "30012",
    true
)]
#[tokio::test]
async fn book_rejected_initial_subscribe_resubscribes_for_other_consumer(
    #[case] rejection: Value,
    #[case] code: &str,
    #[case] depth_rejected: bool,
) {
    let state = Arc::new(TestServerState::default());
    state.book_ack_mode.store(1, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let subscriber = harness.client.clone();

    let subscription = tokio::spawn(async move {
        if depth_rejected {
            subscriber.subscribe_book_depth(id).await
        } else {
            subscriber.subscribe_book(id).await
        }
    });

    await_subscribe_count(&state, 1).await;

    if depth_rejected {
        harness.client.subscribe_book(id).await.unwrap();
    } else {
        harness.client.subscribe_book_depth(id).await.unwrap();
    }

    // The mock pushes one frame per subscribe: the rejection, then the snapshot
    state.enqueue_push(rejection).await;
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    state.book_ack_mode.store(0, Ordering::SeqCst);
    harness
        .client
        .subscribe_trades(harness.instrument(SECOND_MARKET_INDEX))
        .await
        .unwrap();

    let error = tokio::time::timeout(Duration::from_secs(10), subscription)
        .await
        .expect("rejected subscription must answer")
        .unwrap()
        .unwrap_err();
    let event = next_event_within(&mut harness.client, Duration::from_secs(10))
        .await
        .expect("snapshot for the other consumer");

    let instrument_id = match event {
        NautilusWsMessage::Deltas(deltas) if depth_rejected => deltas.instrument_id,
        NautilusWsMessage::Depth(depth) if !depth_rejected => depth.instrument_id,
        event => panic!("unexpected event for the other consumer: {event:?}"),
    };

    let channels: Vec<_> = state
        .subscribes()
        .await
        .into_iter()
        .map(|frame| frame["channel"].as_str().unwrap().to_string())
        .collect();

    assert!(error.to_string().contains(code), "{error}");
    assert_eq!(instrument_id, id);
    assert_eq!(channels, ["order_book/0", "trade/1", "order_book/0"]);
    assert!(state.unsubscribes().await.is_empty());
    harness.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn unattributed_subscribe_failure_recovers_book_and_completes_waiter() {
    let state = Arc::new(TestServerState::default());
    state.book_ack_mode.store(1, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let subscriber = harness.client.clone();

    let subscription = tokio::spawn(async move { subscriber.subscribe_book(id).await });
    await_subscribe_count(&state, 1).await;
    state.enqueue_push(json!({"error": {"code": 30012}})).await;
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    state.book_ack_mode.store(0, Ordering::SeqCst);
    harness
        .client
        .subscribe_trades(harness.instrument(SECOND_MARKET_INDEX))
        .await
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), subscription)
        .await
        .expect("recovery must complete the original waiter")
        .unwrap()
        .unwrap();
    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("recovered snapshot");

    let NautilusWsMessage::Deltas(deltas) = event else {
        panic!("expected recovered snapshot Deltas, was {event:?}");
    };

    let channels: Vec<_> = state
        .subscribes()
        .await
        .into_iter()
        .map(|frame| frame["channel"].as_str().unwrap().to_string())
        .collect();
    let unsubscribes = state.unsubscribes().await;

    assert_eq!(deltas.instrument_id, id);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert_eq!(channels, ["order_book/0", "trade/1", "order_book/0"]);
    assert_eq!(unsubscribes.len(), 1);
    assert_eq!(
        unsubscribes[0],
        json!({"type": "unsubscribe", "channel": "order_book/0"})
    );
    harness.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn unattributed_subscribe_failure_retries_distinct_nonbook_waiters() {
    let state = Arc::new(TestServerState::default());
    state.nonbook_acks_silent.store(2, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let trade_client = harness.client.clone();
    let stats_client = harness.client.clone();

    let trade = tokio::spawn(async move { trade_client.subscribe_trades(id).await });
    await_subscribe_count(&state, 1).await;
    state.enqueue_push(json!({"error": {"code": 30012}})).await;

    let stats = tokio::spawn(async move {
        stats_client
            .subscribe_market_stats(LighterMarketSelection::Market(SECOND_MARKET_INDEX))
            .await
    });

    tokio::time::timeout(Duration::from_secs(5), async {
        trade.await.unwrap().unwrap();
        stats.await.unwrap().unwrap();
    })
    .await
    .expect("timer-driven retries must complete both original waiters");

    let mut subscribes = state.subscribes().await;
    subscribes.sort_by(|left, right| {
        left["channel"]
            .as_str()
            .unwrap()
            .cmp(right["channel"].as_str().unwrap())
    });

    assert_eq!(
        subscribes,
        [
            json!({"type": "subscribe", "channel": "market_stats/1"}),
            json!({"type": "subscribe", "channel": "market_stats/1"}),
            json!({"type": "subscribe", "channel": "trade/0"}),
            json!({"type": "subscribe", "channel": "trade/0"}),
        ]
    );
    assert_eq!(harness.client.subscription_count(), 2);
    assert!(state.unsubscribes().await.is_empty());
    harness.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn book_rejected_replacement_answers_waiting_subscriber() {
    let state = Arc::new(TestServerState::default());
    // A silent initial subscribe misses its snapshot deadline, which starts a recovery
    state.book_ack_mode.store(1, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let subscriber = harness.client.clone();

    let subscription = tokio::spawn(async move { subscriber.subscribe_book(id).await });
    await_subscribe_count(&state, 1).await;
    state.book_ack_mode.store(3, Ordering::SeqCst);

    let error = tokio::time::timeout(Duration::from_secs(30), subscription)
        .await
        .expect("rejected replacement must answer the waiting subscriber")
        .unwrap()
        .expect_err("venue rejection must fail the subscribe");

    // The rejected caller's release ends the recovery, which would otherwise drop a resubscribe
    state.book_ack_mode.store(0, Ordering::SeqCst);
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("resubscribe after rejection");
    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("snapshot deltas");

    let NautilusWsMessage::Deltas(deltas) = event else {
        panic!("expected snapshot Deltas, was {event:?}");
    };

    assert!(
        error.to_string().contains("30012"),
        "unexpected rejection: {error}"
    );
    assert_eq!(deltas.instrument_id, id);
    assert_eq!(deltas.deltas[0].action, BookAction::Clear);
    assert_eq!(state.subscribes().await.len(), 3);
    assert_eq!(state.unsubscribes().await.len(), 1);

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_order_book_nonce_gap_drops_update_and_resubscribes() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness.client.subscribe_book(id).await.expect("subscribe");

    let snapshot_event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("snapshot deltas");

    let NautilusWsMessage::Deltas(deltas) = snapshot_event else {
        panic!("expected snapshot Deltas, was {snapshot_event:?}");
    };

    assert!(
        deltas
            .deltas
            .iter()
            .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
        "initial snapshot must seed the cached book",
    );

    state
        .enqueue_push(load_json("ws_order_book_update.json"))
        .await;
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger nonce-gap update");

    await_unsubscribe_count(&state, 1).await;
    await_subscribe_count(&state, 3).await;

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("resync snapshot");

    let NautilusWsMessage::Deltas(deltas) = event else {
        panic!("expected resync snapshot Deltas, was {event:?}");
    };

    let first = deltas.deltas.first().expect("at least one delta");

    assert_eq!(first.action, BookAction::Clear);
    assert!(
        deltas
            .deltas
            .iter()
            .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
        "nonce-gap update must be dropped until a fresh snapshot arrives",
    );

    let order_book_subs = state
        .subscribes()
        .await
        .into_iter()
        .filter(|sub| sub["channel"] == "order_book/0")
        .count();
    let order_book_unsubs = state
        .unsubscribes()
        .await
        .into_iter()
        .filter(|unsub| unsub["channel"] == "order_book/0")
        .count();

    assert_eq!(order_book_subs, 2, "gap must force one book resubscribe");
    assert_eq!(
        order_book_unsubs, 1,
        "gap must force one venue book unsubscribe",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_order_book_depth_nonce_gap_drops_update_and_resubscribes() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book_depth(id)
        .await
        .expect("subscribe_book_depth");

    let snapshot_event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("snapshot depth");

    let NautilusWsMessage::Depth(depth) = snapshot_event else {
        panic!("expected snapshot Depth, was {snapshot_event:?}");
    };

    assert_eq!(depth.instrument_id, id);
    assert_eq!(depth.sequence, 904_845);

    state
        .enqueue_push(load_json("ws_order_book_update.json"))
        .await;
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger nonce-gap update");

    await_unsubscribe_count(&state, 1).await;
    await_subscribe_count(&state, 3).await;

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("resync depth");

    let NautilusWsMessage::Depth(depth) = event else {
        panic!("expected resync Depth, was {event:?}");
    };

    assert_eq!(depth.instrument_id, id);
    assert_eq!(depth.sequence, 904_845);

    let order_book_subs = state
        .subscribes()
        .await
        .into_iter()
        .filter(|sub| sub["channel"] == "order_book/0")
        .count();
    let order_book_unsubs = state
        .unsubscribes()
        .await
        .into_iter()
        .filter(|unsub| unsub["channel"] == "order_book/0")
        .count();

    assert_eq!(order_book_subs, 2, "gap must force one book resubscribe");
    assert_eq!(
        order_book_unsubs, 1,
        "gap must force one venue book unsubscribe",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_order_book_second_frame_is_incremental_no_depth() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    // First subscribe drains one push (the snapshot frame); the second push
    // is delivered after the second subscribe ack. In production Lighter
    // sends incrementals on the same stream, so simulate by re-subscribing
    // is not realistic. Instead, queue snapshot first and then push an
    // incremental directly through a fresh subscribe-ack path below.
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("subscribe 1");
    let snapshot_event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("snapshot delta");
    assert!(matches!(snapshot_event, NautilusWsMessage::Deltas(_)));

    // Push a second order_book frame directly via a unsubscribe/subscribe
    // cycle so the test harness can deliver another payload. The handler
    // tracks book_snapshots_seen per market_index across the connection,
    // so the second frame parses as incremental even when delivered through
    // a fresh push.
    state
        .enqueue_push(book_update_frame_with_cached_changes())
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger second push");

    let second = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("incremental delta");

    let NautilusWsMessage::Deltas(deltas) = second else {
        panic!("expected Deltas, was {second:?}");
    };

    assert!(
        !deltas
            .deltas
            .iter()
            .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
        "second frame must not carry F_SNAPSHOT",
    );

    // Depth is not subscribed, so no Depth message should follow.
    let next = next_event_matching(&mut harness.client, Duration::from_millis(200), |event| {
        matches!(event, NautilusWsMessage::Depth(_))
    })
    .await;

    assert!(
        next.is_none(),
        "no Depth expected without subscribe_book_depth",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_order_book_depth_emits_on_snapshot() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book_depth(id)
        .await
        .expect("subscribe_book_depth");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("depth event");
    assert!(
        matches!(event, NautilusWsMessage::Depth(_)),
        "expected Depth on snapshot, was {event:?}",
    );

    let next = next_event_matching(&mut harness.client, Duration::from_millis(200), |event| {
        matches!(event, NautilusWsMessage::Deltas(_))
    })
    .await;

    assert!(
        next.is_none(),
        "depth-only subscription must not emit Deltas",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_order_book_depth_emits_on_incremental_update() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book_depth(id)
        .await
        .expect("subscribe_book_depth");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("initial depth");
    assert!(matches!(event, NautilusWsMessage::Depth(_)));

    state
        .enqueue_push(book_update_frame_with_cached_changes())
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger incremental push");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("updated depth");

    let NautilusWsMessage::Depth(depth) = event else {
        panic!("expected updated Depth, was {event:?}");
    };

    assert_depth_matches_cached_changes(&depth);

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_order_book_incremental_emits_deltas_and_depth_when_both_subscribed() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book_depth(id)
        .await
        .expect("subscribe_book_depth");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("initial depth");
    assert!(matches!(event, NautilusWsMessage::Depth(_)));

    harness
        .client
        .subscribe_book(id)
        .await
        .expect("subscribe_book");
    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("cached deltas");
    assert!(matches!(event, NautilusWsMessage::Deltas(_)));

    state
        .enqueue_push(book_update_frame_with_cached_changes())
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger incremental push");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("incremental deltas");

    let NautilusWsMessage::Deltas(deltas) = event else {
        panic!("expected Deltas, was {event:?}");
    };

    assert!(
        !deltas
            .deltas
            .iter()
            .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
        "incremental frame must not carry F_SNAPSHOT",
    );

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("updated depth");

    let NautilusWsMessage::Depth(depth) = event else {
        panic!("expected updated Depth, was {event:?}");
    };

    assert_depth_matches_cached_changes(&depth);

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_late_depth_uses_cached_book_after_incremental_updates() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("subscribe_book");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("snapshot deltas");
    assert!(matches!(event, NautilusWsMessage::Deltas(_)));

    state
        .enqueue_push(book_update_frame_with_cached_changes())
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger incremental push");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("incremental deltas");
    assert!(matches!(event, NautilusWsMessage::Deltas(_)));

    harness
        .client
        .subscribe_book_depth(id)
        .await
        .expect("subscribe_book_depth");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("cached depth");

    let NautilusWsMessage::Depth(depth) = event else {
        panic!("expected cached Depth, was {event:?}");
    };

    let order_book_subs = state
        .subscribes()
        .await
        .into_iter()
        .filter(|sub| sub["channel"] == "order_book/0")
        .count();
    assert_eq!(
        order_book_subs, 1,
        "late depth must reuse the active order_book stream",
    );

    assert_depth_matches_cached_changes(&depth);

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_trade_frame_includes_liquidation_trades() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let mut frame = load_json("ws_trade_update.json");
    let trades_clone = frame["trades"].as_array().cloned().unwrap_or_default();
    frame["liquidation_trades"] = Value::Array(trades_clone);
    state.enqueue_push(frame).await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_trades(id)
        .await
        .expect("subscribe_trades");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("trades event");

    let NautilusWsMessage::Trades(ticks) = event else {
        panic!("expected Trades, was {event:?}");
    };

    assert_eq!(ticks.len(), 2, "must merge `trades` + `liquidation_trades`");
    assert!(ticks.iter().all(|t| t.instrument_id == id));

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_ticker_frame_resolves_via_channel_index() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    // Use the existing fixture but rewrite `s` to a symbol that does NOT
    // match any cached raw_symbol - verifies the handler resolves from the
    // channel field, not the payload symbol field.
    let mut frame = load_json("ws_ticker_update.json");
    frame["ticker"]["s"] = json!("UNRELATED");
    state.enqueue_push(frame).await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("subscribe_quotes");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("quote event");

    let NautilusWsMessage::Quote(quote) = event else {
        panic!("expected Quote, was {event:?}");
    };

    assert_eq!(quote.instrument_id, id);

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_market_stats_frame_emits_mark_index_and_funding_updates() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_market_stats_update_single.json"))
        .await;
    harness
        .client
        .subscribe_market_stats(LighterMarketSelection::Market(PERP_MARKET_INDEX))
        .await
        .expect("subscribe_market_stats");
    await_subscribe_count(&state, 1).await;

    let subs = state.subscribes().await;
    assert_eq!(subs[0]["channel"], "market_stats/0");

    let mut saw_mark = false;
    let mut saw_index = false;
    let mut saw_funding = false;

    for _ in 0..4 {
        let Some(event) = next_event_within(&mut harness.client, Duration::from_secs(2)).await
        else {
            break;
        };

        match event {
            NautilusWsMessage::MarkPrice(update) => {
                saw_mark = true;
                assert_eq!(update.instrument_id, harness.instrument(PERP_MARKET_INDEX));
                assert_eq!(update.value, Price::from("2064.47"));
            }
            NautilusWsMessage::IndexPrice(update) => {
                saw_index = true;
                assert_eq!(update.instrument_id, harness.instrument(PERP_MARKET_INDEX));
                assert_eq!(update.value, Price::from("2064.48"));
            }
            NautilusWsMessage::FundingRate(update) => {
                saw_funding = true;
                assert_eq!(update.instrument_id, harness.instrument(PERP_MARKET_INDEX));
                assert_eq!(update.rate, Decimal::new(1, 8));
                assert_eq!(update.next_funding_ns, None);
            }
            _ => {}
        }

        if saw_mark && saw_index && saw_funding {
            break;
        }
    }

    assert!(saw_mark, "expected mark price update");
    assert!(saw_index, "expected index price update");
    assert!(saw_funding, "expected funding rate update");

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_spot_market_stats_frame_emits_index_update() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let mut frame = load_json("ws_spot_market_stats_update_single.json");
    frame["spot_market_stats"]["symbol"] = json!(SPOT_VENUE_SYMBOL);
    state.enqueue_push(frame).await;
    harness
        .client
        .subscribe_spot_market_stats(LighterMarketSelection::Market(SPOT_MARKET_INDEX))
        .await
        .expect("subscribe_spot_market_stats");
    await_subscribe_count(&state, 1).await;

    let subs = state.subscribes().await;
    assert_eq!(subs[0]["channel"], "spot_market_stats/2048");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("spot index price");

    let NautilusWsMessage::IndexPrice(update) = event else {
        panic!("expected IndexPrice, was {event:?}");
    };

    assert_eq!(update.instrument_id, harness.instrument(SPOT_MARKET_INDEX));
    assert_eq!(update.value, Price::from("1.00"));

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_one_sided_ticker_frame_does_not_emit_quote() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    // Lighter emits empty `price`/`size` strings on a side that currently has
    // no resting orders; the parser must skip the frame rather than error or
    // emit a malformed Quote.
    let mut frame = load_json("ws_ticker_update.json");
    frame["ticker"]["b"]["price"] = json!("");
    frame["ticker"]["b"]["size"] = json!("");
    state.enqueue_push(frame).await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("subscribe_quotes");

    let event = next_event_within(&mut harness.client, Duration::from_millis(300)).await;
    assert!(
        event.is_none(),
        "one-sided ticker must not emit a Quote event, was {event:?}",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_typed_snapshot_then_update_marks_only_first_with_f_snapshot() {
    // Drive the production framing: `subscribed/order_book` is the initial
    // full book and must produce `F_SNAPSHOT`-tagged deltas; the following
    // `update/order_book` must NOT carry `F_SNAPSHOT`.
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("subscribe_book");

    let snapshot_event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("snapshot deltas");

    let NautilusWsMessage::Deltas(deltas) = snapshot_event else {
        panic!("expected Deltas on snapshot, was {snapshot_event:?}");
    };

    assert_eq!(deltas.instrument_id, id);
    let first = deltas.deltas.first().expect("at least one delta");
    assert_eq!(first.action, BookAction::Clear);
    assert!(
        deltas
            .deltas
            .iter()
            .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
        "subscribed/order_book frame must produce F_SNAPSHOT-flagged deltas",
    );

    // Now drive an incremental `update/order_book` through the same harness
    // by triggering another push via a sibling subscribe. The handler
    // tracks `book_snapshots_seen` per market_index, so the second frame
    // must parse as incremental.
    state
        .enqueue_push(book_update_frame_with_cached_changes())
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger second push");

    let incremental_event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("incremental deltas");

    let NautilusWsMessage::Deltas(deltas) = incremental_event else {
        panic!("expected Deltas on incremental, was {incremental_event:?}");
    };

    assert!(
        !deltas
            .deltas
            .iter()
            .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
        "update/order_book after a typed snapshot must not carry F_SNAPSHOT",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_unsubscribe_trade_does_not_clear_book_snapshot_state() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    // Establish the order book snapshot for market_index 0.
    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("subscribe_book");
    let _ = next_event_within(&mut harness.client, Duration::from_secs(2)).await;

    // Subscribe and unsubscribe trade for the same market; this must NOT
    // clear book_snapshots_seen because the predicate is now scoped to
    // `order_book:*` topics. After this, the next order_book frame must
    // still parse as incremental (no F_SNAPSHOT).
    harness
        .client
        .subscribe_trades(id)
        .await
        .expect("subscribe_trades");
    harness
        .client
        .unsubscribe_trades(id)
        .await
        .expect("unsubscribe_trades");
    await_unsubscribe_count(&state, 1).await;

    // Push a second order_book frame.
    state
        .enqueue_push(book_update_frame_with_cached_changes())
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger push");

    // Drain events until we see the order_book Deltas; assert it is incremental.
    let mut saw_book = false;

    for _ in 0..6 {
        let Some(event) = next_event_within(&mut harness.client, Duration::from_secs(2)).await
        else {
            break;
        };

        if let NautilusWsMessage::Deltas(deltas) = event {
            assert!(
                !deltas
                    .deltas
                    .iter()
                    .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
                "trade unsubscribe must not clear book snapshot state",
            );
            saw_book = true;
            break;
        }
    }

    assert!(saw_book, "expected a Deltas message after the second push");

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_unsubscribe_book_ack_resets_snapshot_state() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("subscribe_book");
    let _ = next_event_within(&mut harness.client, Duration::from_secs(2)).await;

    harness
        .client
        .unsubscribe_book(id)
        .await
        .expect("unsubscribe_book");
    await_unsubscribe_count(&state, 1).await;

    // Resubscribe; an update arriving before the next subscription snapshot
    // must be dropped because the unsubscribe ack cleared book_snapshots_seen.
    state
        .enqueue_push(book_update_frame_with_cached_changes())
        .await;
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("re-subscribe");
    assert!(
        next_event_within(&mut harness.client, Duration::from_millis(300))
            .await
            .is_none(),
        "update after book unsubscribe must not use the prior snapshot state",
    );

    state
        .enqueue_push(load_json("ws_order_book_subscribed.json"))
        .await;
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("trigger snapshot push");

    let mut saw_snapshot = false;

    for _ in 0..6 {
        let Some(event) = next_event_within(&mut harness.client, Duration::from_secs(2)).await
        else {
            break;
        };

        if let NautilusWsMessage::Deltas(deltas) = event
            && deltas
                .deltas
                .iter()
                .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0)
        {
            saw_snapshot = true;
            break;
        }
    }

    assert!(
        saw_snapshot,
        "fresh subscribe after unsubscribe must yield snapshot deltas"
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_subscribe_account_includes_auth_field() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let token = "schnorr-signature-bytes".to_string();
    harness
        .client
        .subscribe_account(LighterWsChannel::AccountAll(123_456), token.clone().into())
        .await
        .expect("subscribe_account");

    await_subscribe_count(&state, 1).await;
    let subs = state.subscribes().await;
    assert_eq!(subs[0]["type"], "subscribe");
    assert_eq!(subs[0]["channel"], "account_all/123456");
    assert_eq!(subs[0]["auth"].as_str(), Some(token.as_str()));

    // Pin the redacting Debug: the bearer token must not leak into the
    // formatted output even though it is held in `subscription_args` for
    // reconnect replay.
    let dbg = format!("{:?}", harness.client);
    assert!(
        !dbg.contains(&token),
        "Debug output must not contain the auth token, found: {dbg}",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::snapshot("subscribed/height")]
#[case::update("update/height")]
#[tokio::test]
async fn test_height_subscription_routes_original_frame_through_raw(#[case] frame_type: &str) {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let mut frame = load_json("ws_height_update.json");
    frame["type"] = json!(frame_type);
    frame["unmodeled_sentinel"] = json!({"kept": [1, "two"]});

    state.enqueue_push(frame.clone()).await;
    harness
        .client
        .subscribe_height()
        .await
        .expect("subscribe_height");

    let event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("height frame routed");

    let NautilusWsMessage::Raw(value) = event else {
        panic!("expected Raw, was {event:?}");
    };

    assert_eq!(value, frame);

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_subscription_count_tracks_subscribe_then_ack() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    assert_eq!(harness.client.subscription_count(), 0, "initial");

    let id = harness.instrument(PERP_MARKET_INDEX);
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("subscribe_book");
    await_subscribe_count(&state, 1).await;
    await_subscription_count(&harness.client, 1).await;
    assert_eq!(
        harness.client.subscription_count(),
        1,
        "after subscribe ack"
    );

    harness
        .client
        .unsubscribe_book(id)
        .await
        .expect("unsubscribe_book");
    await_unsubscribe_count(&state, 1).await;

    await_subscription_count_at_most(&harness.client, 0).await;
    assert_eq!(
        harness.client.subscription_count(),
        0,
        "after unsubscribe ack"
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
async fn test_multi_market_book_state_isolation() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let id0 = harness.instrument(PERP_MARKET_INDEX);
    let id1 = harness.instrument(SECOND_MARKET_INDEX);

    // First subscribe drains a snapshot for market 0; the second subscribe
    // drains a snapshot for market 1. Each market_index has its own
    // book_snapshots_seen entry, so both frames must carry F_SNAPSHOT.
    state
        .enqueue_push(book_snapshot_frame_for_market(PERP_MARKET_INDEX))
        .await;
    state
        .enqueue_push(book_snapshot_frame_for_market(SECOND_MARKET_INDEX))
        .await;

    harness
        .client
        .subscribe_book(id0)
        .await
        .expect("subscribe market 0");
    let market0_event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("market 0 deltas");

    let NautilusWsMessage::Deltas(deltas0) = market0_event else {
        panic!("expected Deltas for market 0, was {market0_event:?}");
    };

    assert_eq!(deltas0.instrument_id, id0);
    assert!(
        deltas0
            .deltas
            .iter()
            .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
        "market 0 first frame must carry F_SNAPSHOT",
    );

    harness
        .client
        .subscribe_book(id1)
        .await
        .expect("subscribe market 1");
    let market1_event = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("market 1 deltas");

    let NautilusWsMessage::Deltas(deltas1) = market1_event else {
        panic!("expected Deltas for market 1, was {market1_event:?}");
    };

    assert_eq!(
        deltas1.instrument_id, id1,
        "market 1 frame must resolve to market 1 instrument, not market 0",
    );
    assert!(
        deltas1
            .deltas
            .iter()
            .any(|d| d.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
        "market 1 first frame must carry F_SNAPSHOT independently of market 0",
    );

    // Push a second market 1 frame via a third subscribe (channel doesn't
    // matter for the queue drain). The second frame for market 1 must parse
    // as incremental, not as a fresh snapshot.
    state
        .enqueue_push(book_update_frame_for_market(SECOND_MARKET_INDEX))
        .await;
    harness
        .client
        .subscribe_quotes(id0)
        .await
        .expect("trigger third push");

    let mut saw_incremental_market1 = false;

    for _ in 0..6 {
        let Some(event) = next_event_within(&mut harness.client, Duration::from_secs(2)).await
        else {
            break;
        };

        if let NautilusWsMessage::Deltas(d) = event
            && d.instrument_id == id1
        {
            assert!(
                !d.deltas
                    .iter()
                    .any(|delta| delta.flags & RecordFlag::F_SNAPSHOT as u8 != 0),
                "second market 1 frame must be incremental",
            );
            saw_incremental_market1 = true;
            break;
        }
    }

    assert!(
        saw_incremental_market1,
        "expected an incremental market 1 frame after the snapshot",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[rstest]
#[case::deltas(false)]
#[case::depth(true)]
#[tokio::test]
async fn test_old_session_book_failure_preserves_current_session(#[case] depth: bool) {
    let state = Arc::new(TestServerState::default());
    state.book_ack_mode.store(1, Ordering::SeqCst);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let previous_client = harness.client.clone();

    let mut pending = Box::pin(async {
        if depth {
            previous_client.subscribe_book_depth(id).await
        } else {
            previous_client.subscribe_book(id).await
        }
    });

    assert!(futures_util::poll!(pending.as_mut()).is_pending());
    await_subscribe_count(&state, 1).await;
    harness.client.disconnect().await.expect("first disconnect");
    state.book_ack_mode.store(0, Ordering::SeqCst);
    harness.client.connect().await.expect("second connect");

    if depth {
        harness
            .client
            .subscribe_book_depth(id)
            .await
            .expect("current depth");
    } else {
        harness
            .client
            .subscribe_book(id)
            .await
            .expect("current deltas");
    }

    let error = pending
        .await
        .expect_err("previous handler drops pending result");
    assert!(
        error
            .to_string()
            .contains("handler dropped subscription result for order_book:0")
    );
    state
        .drop_after_next_subscribe
        .store(true, Ordering::Relaxed);
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("reconnect trigger");
    let event = next_event_within(&mut harness.client, Duration::from_secs(5))
        .await
        .expect("reconnect event");
    assert!(matches!(
        event,
        NautilusWsMessage::Reconnected {
            connection_epoch: 1
        }
    ));
    await_subscribe_count(&state, 5).await;

    state
        .enqueue_push(book_snapshot_frame_for_market(PERP_MARKET_INDEX))
        .await;
    harness
        .client
        .subscribe_quotes(harness.instrument(SECOND_MARKET_INDEX))
        .await
        .expect("snapshot trigger");
    let snapshot = next_event_within(&mut harness.client, Duration::from_secs(2))
        .await
        .expect("current book snapshot");
    harness
        .client
        .disconnect()
        .await
        .expect("second disconnect");

    match (depth, snapshot) {
        (true, NautilusWsMessage::Depth(book)) => assert_eq!(book.instrument_id, id),
        (false, NautilusWsMessage::Deltas(book)) => assert_eq!(book.instrument_id, id),
        (_, event) => panic!("expected current book snapshot, was {event:?}"),
    }

    let subs = state.subscribes().await;
    assert_eq!(subs.len(), 6);
    assert_eq!(
        subs.iter()
            .filter(|s| s["channel"] == "order_book/0")
            .count(),
        3
    );
    assert_eq!(state.upgrade_attempts.load(Ordering::SeqCst), 3);
}

#[tokio::test]
async fn test_new_session_reconnect_replays_only_current_subscriptions() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id0 = harness.instrument(PERP_MARKET_INDEX);
    let id1 = harness.instrument(SECOND_MARKET_INDEX);

    harness
        .client
        .subscribe_quotes(id0)
        .await
        .expect("old session quotes");
    harness.client.disconnect().await.expect("first disconnect");
    harness.client.connect().await.expect("second connect");

    state
        .drop_after_next_subscribe
        .store(true, Ordering::Relaxed);
    harness
        .client
        .subscribe_book(id1)
        .await
        .expect("new session book");

    let event = next_event_within(&mut harness.client, Duration::from_secs(5))
        .await
        .expect("reconnect event");
    assert!(matches!(
        event,
        NautilusWsMessage::Reconnected {
            connection_epoch: 1
        }
    ));
    await_subscribe_count(&state, 3).await;
    harness
        .client
        .subscribe_quotes(id1)
        .await
        .expect("current session quotes");
    harness
        .client
        .disconnect()
        .await
        .expect("second disconnect");

    assert_eq!(state.upgrade_attempts.load(Ordering::SeqCst), 3);
    assert_eq!(
        state.subscribes().await,
        vec![
            json!({"type": "subscribe", "channel": "ticker/0"}),
            json!({"type": "subscribe", "channel": "order_book/1"}),
            json!({"type": "subscribe", "channel": "order_book/1"}),
            json!({"type": "subscribe", "channel": "ticker/1"}),
        ]
    );
}

// Closes the socket after one quotes subscribe and holds the reconnect until the test allows it
async fn hold_reconnect(state: &TestServerState, harness: &ClientHarness) {
    state
        .transient_upgrade_failures
        .store(usize::MAX, Ordering::SeqCst);
    state
        .drop_after_next_subscribe
        .store(true, Ordering::SeqCst);
    let id = harness.instrument(SPOT_MARKET_INDEX);
    harness.client.subscribe_quotes(id).await.unwrap();
    wait_until_async(
        || async { !harness.client.is_active() },
        Duration::from_secs(10),
    )
    .await;
}

#[rstest]
#[case::limit(
    json!({"error": {"code": 23001, "message": "Too Many Subscriptions!"}}),
    "code 23001: too many subscriptions"
)]
#[case::invalid_channel(
    json!({"error": {"code": 30005, "message": "Invalid Channel:  (marketId)"}}),
    "code 30005: invalid channel"
)]
#[tokio::test]
async fn subscribes_during_reconnect_are_sent_once_and_fail_only_the_rejected(
    #[case] rejection: Value,
    #[case] reason: &str,
) {
    let state = Arc::new(TestServerState::default());
    state
        .subscribe_answers
        .lock()
        .await
        .insert("trade:1".to_string(), rejection);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let rejected_id = harness.instrument(SECOND_MARKET_INDEX);
    hold_reconnect(&state, &harness).await;

    let client = harness.client.clone();
    let mut rejected = Box::pin(client.subscribe_trades(rejected_id));
    let mut book = Box::pin(client.subscribe_book(id));
    let mut trades = Box::pin(client.subscribe_trades(id));

    // The first poll queues each subscribe before the reconnect
    assert!(futures_util::poll!(rejected.as_mut()).is_pending());
    assert!(futures_util::poll!(book.as_mut()).is_pending());
    assert!(futures_util::poll!(trades.as_mut()).is_pending());
    state.transient_upgrade_failures.store(0, Ordering::SeqCst);

    let (rejected, book, trades) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(rejected, book, trades)
    })
    .await
    .expect("every subscribe must answer");

    let mut channels: Vec<_> = state
        .subscribes()
        .await
        .into_iter()
        .map(|frame| frame["channel"].as_str().unwrap().to_string())
        .collect();
    channels[1..].sort_unstable();

    book.unwrap();
    trades.unwrap();
    assert_eq!(
        rejected.unwrap_err().to_string(),
        format!(
            "client error: subscription trade:1 failed after 1 attempts: venue rejected the \
             WebSocket subscribe with {reason}"
        )
    );
    assert_eq!(
        channels,
        [
            "ticker/2048",
            "order_book/0",
            "ticker/2048",
            "trade/0",
            "trade/1"
        ]
    );
    harness.client.disconnect().await.unwrap();
}

#[rstest]
#[case::limit(
    json!({"error": {"code": 23001, "message": "Too Many Subscriptions!"}}),
    "code 23001: too many subscriptions"
)]
#[case::invalid_channel(
    json!({"error": {"code": 30005, "message": "Invalid Channel:  (marketId)"}}),
    "code 30005: invalid channel"
)]
#[tokio::test]
async fn subscribes_pending_at_a_drop_are_replayed_and_fail_only_the_rejected(
    #[case] rejection: Value,
    #[case] reason: &str,
) {
    let state = Arc::new(TestServerState::default());
    state
        .subscribe_answers
        .lock()
        .await
        .insert("trade:1".to_string(), rejection);
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let rejected_id = harness.instrument(SECOND_MARKET_INDEX);
    state.nonbook_acks_silent.store(1, Ordering::SeqCst);
    state.book_ack_mode.store(1, Ordering::SeqCst);

    // The first connection answers only the rejected subscribe, then closes
    let client = harness.client.clone();
    let mut trades = Box::pin(client.subscribe_trades(id));
    let mut book = Box::pin(client.subscribe_book(id));
    let mut rejected = Box::pin(client.subscribe_trades(rejected_id));
    assert!(futures_util::poll!(trades.as_mut()).is_pending());
    assert!(futures_util::poll!(book.as_mut()).is_pending());
    wait_until_async(
        || async { state.subscribes().await.len() == 2 },
        Duration::from_secs(10),
    )
    .await;
    state
        .transient_upgrade_failures
        .store(usize::MAX, Ordering::SeqCst);
    state
        .drop_after_next_subscribe
        .store(true, Ordering::SeqCst);
    assert!(futures_util::poll!(rejected.as_mut()).is_pending());
    wait_until_async(
        || async { !harness.client.is_active() },
        Duration::from_secs(10),
    )
    .await;

    state.subscribe_answers.lock().await.insert(
        "order_book:0".to_string(),
        load_json("ws_order_book_subscribed.json"),
    );
    state.book_ack_mode.store(0, Ordering::SeqCst);
    state.transient_upgrade_failures.store(0, Ordering::SeqCst);

    let (trades, book, rejected) = tokio::time::timeout(Duration::from_secs(30), async {
        tokio::join!(trades, book, rejected)
    })
    .await
    .expect("every subscribe must answer");

    let event = next_event_matching(&mut harness.client, Duration::from_secs(10), |event| {
        matches!(event, NautilusWsMessage::Deltas(_))
    })
    .await;

    let mut channels: Vec<_> = state
        .subscribes()
        .await
        .into_iter()
        .map(|frame| frame["channel"].as_str().unwrap().to_string())
        .collect();
    channels[..3].sort_unstable();
    channels[3..].sort_unstable();

    trades.unwrap();
    book.unwrap();
    assert_eq!(
        rejected.unwrap_err().to_string(),
        format!(
            "client error: subscription trade:1 failed after 1 attempts: venue rejected the \
             WebSocket subscribe with {reason}"
        )
    );

    let Some(NautilusWsMessage::Deltas(deltas)) = event else {
        panic!("expected the order book snapshot, was {event:?}");
    };

    let actions: Vec<_> = deltas.deltas.iter().map(|delta| delta.action).collect();
    assert_eq!(deltas.instrument_id, id);
    assert_eq!(
        actions,
        [
            BookAction::Clear,
            BookAction::Add,
            BookAction::Add,
            BookAction::Add
        ]
    );
    assert_eq!(
        channels,
        [
            "order_book/0",
            "trade/0",
            "trade/1",
            "order_book/0",
            "trade/0",
            "trade/1"
        ]
    );
    harness.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn unsubscribe_during_reconnect_is_not_sent_or_replayed() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let id = harness.instrument(PERP_MARKET_INDEX);
    let dropped_id = harness.instrument(SPOT_MARKET_INDEX);
    hold_reconnect(&state, &harness).await;

    harness.client.unsubscribe_quotes(dropped_id).await.unwrap();
    let client = harness.client.clone();
    let mut trades = Box::pin(client.subscribe_trades(id));
    assert!(futures_util::poll!(trades.as_mut()).is_pending());
    state.transient_upgrade_failures.store(0, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(30), trades)
        .await
        .expect("subscribe must answer")
        .unwrap();

    // A new subscribe to the same channel must reach the replacement connection
    harness.client.subscribe_quotes(dropped_id).await.unwrap();

    assert_eq!(
        state.subscribes().await,
        [
            json!({"type": "subscribe", "channel": "ticker/2048"}),
            json!({"type": "subscribe", "channel": "trade/0"}),
            json!({"type": "subscribe", "channel": "ticker/2048"}),
        ]
    );
    assert!(state.unsubscribes().await.is_empty());
    harness.client.disconnect().await.unwrap();
}

#[tokio::test]
async fn test_reconnect_replays_authenticated_and_public_subscriptions() {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;

    let id = harness.instrument(PERP_MARKET_INDEX);
    let second = harness.instrument(SECOND_MARKET_INDEX);
    let token = "schnorr-token-replay-test".to_string();

    // Subscribe out of topic order so replaying in the original order would fail
    harness
        .client
        .subscribe_trades(id)
        .await
        .expect("subscribe_trades");
    harness
        .client
        .subscribe_quotes(second)
        .await
        .expect("subscribe second quotes");
    harness
        .client
        .subscribe_quotes(id)
        .await
        .expect("subscribe_quotes");
    harness
        .client
        .subscribe_book(id)
        .await
        .expect("subscribe_book");
    await_subscribe_count(&state, 4).await;

    state
        .drop_after_next_subscribe
        .store(true, Ordering::Relaxed);
    harness
        .client
        .subscribe_account(LighterWsChannel::AccountAll(789), token.clone().into())
        .await
        .expect("subscribe_account");

    await_subscribe_count(&state, 5).await;

    // Drain events until Reconnected lands. The network layer reconnects
    // after `RECONNECT_BASE_BACKOFF` (250 ms) plus jitter, so a few seconds
    // is plenty of headroom.
    let mut reconnect_epoch = None;

    for _ in 0..20 {
        let Some(event) = next_event_within(&mut harness.client, Duration::from_secs(3)).await
        else {
            break;
        };

        if let NautilusWsMessage::Reconnected { connection_epoch } = event {
            reconnect_epoch = Some(connection_epoch);
            break;
        }
    }

    assert_eq!(
        reconnect_epoch,
        Some(1),
        "first replacement connection must own epoch 1",
    );

    await_subscribe_count(&state, 10).await;

    let subs = state.subscribes().await;
    assert_eq!(
        subs[5..],
        [
            json!({"type": "subscribe", "channel": "account_all/789", "auth": token}),
            json!({"type": "subscribe", "channel": "order_book/0"}),
            json!({"type": "subscribe", "channel": "ticker/0"}),
            json!({"type": "subscribe", "channel": format!("ticker/{SECOND_MARKET_INDEX}")}),
            json!({"type": "subscribe", "channel": "trade/0"}),
        ],
        "every topic must replay once in topic order with its auth token",
    );

    harness.client.disconnect().await.expect("disconnect");
}

#[tokio::test]
#[ignore = "connects to public Lighter mainnet and injects a shutdown notice through a local proxy"]
async fn shutdown_mainnet_public_book_reconnect() {
    let injected = Arc::new(AtomicBool::new(false));
    let connections = Arc::new(AtomicUsize::new(0));
    let snapshots = Arc::new(Mutex::new(Vec::new()));
    let observations = Arc::clone(&snapshots);

    let router = Router::new().route("/stream", get(move |upgrade: WebSocketUpgrade| {
        let injected = Arc::clone(&injected);
        let connections = Arc::clone(&connections);
        let observations = Arc::clone(&observations);

        async move {
            upgrade.on_upgrade(move |mut downstream| async move {
                let url = nautilus_lighter::common::urls::lighter_ws_url(LighterEnvironment::Mainnet);
                let (mut upstream, _) = tokio_tungstenite::connect_async(url)
                    .await
                    .expect("public mainnet WebSocket");
                let index = connections.fetch_add(1, Ordering::SeqCst);

                loop {
                    tokio::select! {
                        message = upstream.next() => match message {
                            Some(Ok(tokio_tungstenite::tungstenite::Message::Text(text))) => {
                                let frame: Value = serde_json::from_str(&text).unwrap();
                                let snapshot = frame["type"] == "subscribed/order_book";
                                if snapshot {
                                    observations.lock().push(index);
                                }

                                if downstream.send(Message::Text(text.to_string().into())).await.is_err() {
                                    break;
                                }

                                if snapshot && !injected.swap(true, Ordering::SeqCst) {
                                    let notice = json!({"type":"shutdown", "close_in_ms":30000});
                                    if downstream.send(Message::Text(notice.to_string().into())).await.is_err() {
                                        break;
                                    }
                                }
                            }
                            Some(Ok(tokio_tungstenite::tungstenite::Message::Ping(payload))) => {
                                let _ = upstream.send(tokio_tungstenite::tungstenite::Message::Pong(payload)).await;
                            }
                            Some(Ok(tokio_tungstenite::tungstenite::Message::Close(_)) | Err(_)) | None => break,
                            _ => {},
                        },
                        message = downstream.recv() => match message {
                            Some(Ok(Message::Text(text))) => {
                                let message = tokio_tungstenite::tungstenite::Message::Text(text.to_string().into());
                                if upstream.send(message).await.is_err() {
                                    break;
                                }
                            }
                            Some(Ok(Message::Ping(payload))) => {
                                let _ = downstream.send(Message::Pong(payload)).await;
                            }
                            Some(Ok(Message::Close(_)) | Err(_)) | None => break,
                            _ => {},
                        },
                    }
                }

                let _ = upstream.close(None).await;
            })
        }
    }));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();

    tokio::spawn(async move {
        axum::serve(listener, router).await.unwrap();
    });

    let mut harness = ClientHarness::build(address).await;
    tokio::time::timeout(
        Duration::from_secs(15),
        harness
            .client
            .subscribe_book(harness.instrument(PERP_MARKET_INDEX)),
    )
    .await
    .expect("mainnet initial subscription deadline")
    .unwrap();
    let mut saw_reconnect = false;
    let mut saw_snapshot = false;
    tokio::time::timeout(Duration::from_secs(45), async {
        while let Some(event) = harness.client.next_event().await {
            match event {
                NautilusWsMessage::Reconnected { connection_epoch } => {
                    assert_eq!(connection_epoch, 1);
                    saw_reconnect = true;
                }
                NautilusWsMessage::Deltas(deltas)
                    if saw_reconnect && deltas.deltas[0].action == BookAction::Clear =>
                {
                    saw_snapshot = true;
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("mainnet replacement readiness deadline");

    assert_eq!((saw_reconnect, saw_snapshot), (true, true));
    assert_eq!(*snapshots.lock(), vec![0, 1]);
    harness.client.disconnect().await.unwrap();
}

#[rstest]
#[case::immediate(0, 0)]
#[case::advance_notice(7500, 0)]
#[case::large_deadline(u64::MAX, 0)]
#[case::replacement_retry(7500, 1)]
#[tokio::test]
async fn shutdown_notice_reconnects_and_replays_subscriptions(
    #[case] close_in_ms: u64,
    #[case] failed_upgrades: usize,
) {
    let state = Arc::new(TestServerState::default());
    let addr = start_ws_server(state.clone()).await;
    let mut harness = ClientHarness::build(addr).await;
    let instrument = harness.instrument(PERP_MARKET_INDEX);
    harness.client.subscribe_book(instrument).await.unwrap();
    state
        .transient_upgrade_failures
        .store(failed_upgrades, Ordering::SeqCst);
    state
        .enqueue_push(json!({"type":"shutdown", "close_in_ms":close_in_ms}))
        .await;
    harness
        .client
        .subscribe_account(LighterWsChannel::AccountAll(789), "shutdown-token".into())
        .await
        .unwrap();

    let reconnect = next_event_matching(&mut harness.client, Duration::from_secs(5), |event| {
        matches!(event, NautilusWsMessage::Reconnected { .. })
    })
    .await
    .unwrap();

    assert!(matches!(
        reconnect,
        NautilusWsMessage::Reconnected {
            connection_epoch: 1
        }
    ));
    await_subscribe_count(&state, 4).await;
    let mut subscriptions = state.subscribes().await;
    subscriptions.sort_by_key(|request| request["channel"].as_str().unwrap().to_owned());
    assert_eq!(
        subscriptions,
        vec![
            json!({"type":"subscribe", "channel":"account_all/789", "auth":"shutdown-token"}),
            json!({"type":"subscribe", "channel":"account_all/789", "auth":"shutdown-token"}),
            json!({"type":"subscribe", "channel":"order_book/0"}),
            json!({"type":"subscribe", "channel":"order_book/0"}),
        ]
    );
    assert_eq!(
        state.upgrade_attempts.load(Ordering::SeqCst),
        2 + failed_upgrades
    );
    harness.client.disconnect().await.unwrap();
}
