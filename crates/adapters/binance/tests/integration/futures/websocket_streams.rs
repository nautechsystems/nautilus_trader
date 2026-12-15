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

//! Integration tests for the Binance Futures WebSocket client using a mock server.

use std::{
    collections::BTreeSet,
    net::SocketAddr,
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
use futures_util::{FutureExt, SinkExt, StreamExt, pin_mut, poll};
use nautilus_binance::{
    common::{
        consts::{
            BINANCE_CLIENT_ID, BINANCE_RATE_LIMIT_KEY_SUBSCRIPTION, BINANCE_VENUE,
            BINANCE_WS_SUBSCRIPTION_QUOTA,
        },
        enums::{BinanceEnvironment, BinanceProductType},
    },
    futures::websocket::streams::{
        client::BinanceFuturesWebSocketClient,
        handler::BinanceFuturesDataWsFeedHandler,
        messages::{
            AccountUpdateReason, BinanceFuturesWsStreamsCommand as Command,
            BinanceFuturesWsStreamsMessage,
        },
    },
};
use nautilus_common::{
    live::runner::replace_system_event_sender,
    messages::{SystemEvent, system::SocketState},
    testing::wait_until_async,
};
use nautilus_live::{SocketControlFactory, SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_network::{
    RECONNECTED, SocketState as TransportState, SocketStateSink,
    mode::{ConnectionMode, ReconnectRequestOutcome},
    ratelimiter::{RateLimiter, clock::MonotonicClock, quota::Quota},
    websocket::{
        SubscriptionState, TransportBackend, WebSocketClient, WebSocketConfig,
        WebSocketReconnectHandle,
    },
};
use rstest::rstest;
use serde_json::json;
use tokio_tungstenite::{WebSocketStream, tungstenite::Message as WireMessage};

#[derive(Clone)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    total_connections: Arc<AtomicUsize>,
    subscribed_streams: Arc<tokio::sync::Mutex<Vec<String>>>,
    received_messages: Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
    disconnect_trigger: Arc<AtomicBool>,
    drop_next_connection: Arc<AtomicBool>,
    fail_next_subscriptions: Arc<tokio::sync::Mutex<Vec<String>>>,
    delay_next_subscription_response: Arc<AtomicBool>,
    ping_count: Arc<AtomicUsize>,
}

impl Default for TestServerState {
    fn default() -> Self {
        Self {
            connection_count: Arc::new(tokio::sync::Mutex::new(0)),
            total_connections: Arc::new(AtomicUsize::new(0)),
            subscribed_streams: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            received_messages: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            disconnect_trigger: Arc::new(AtomicBool::new(false)),
            drop_next_connection: Arc::new(AtomicBool::new(false)),
            fail_next_subscriptions: Arc::new(tokio::sync::Mutex::new(Vec::new())),
            delay_next_subscription_response: Arc::new(AtomicBool::new(false)),
            ping_count: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl TestServerState {
    async fn subscribed_streams(&self) -> Vec<String> {
        self.subscribed_streams.lock().await.clone()
    }

    async fn received_messages(&self) -> Vec<serde_json::Value> {
        self.received_messages.lock().await.clone()
    }

    fn total_connections(&self) -> usize {
        self.total_connections.load(Ordering::Relaxed)
    }
}

async fn handle_websocket(ws: WebSocketUpgrade, State(state): State<TestServerState>) -> Response {
    ws.on_upgrade(|socket| handle_socket(socket, state))
}

async fn handle_socket(mut socket: WebSocket, state: TestServerState) {
    {
        let mut count = state.connection_count.lock().await;
        *count += 1;
    }
    state.total_connections.fetch_add(1, Ordering::Relaxed);
    let mut delayed_subscription_response = None;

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

                state.received_messages.lock().await.push(value.clone());

                let method = value.get("method").and_then(|v| v.as_str());
                let id = value.get("id").and_then(|v| v.as_u64()).unwrap_or(0);

                match method {
                    Some("SUBSCRIBE") => {
                        let params = value
                            .get("params")
                            .and_then(|v| v.as_array())
                            .map_or_default(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(String::from))
                                    .collect::<Vec<_>>()
                            });

                        {
                            let mut fail_list = state.fail_next_subscriptions.lock().await;
                            if !fail_list.is_empty() {
                                fail_list.clear();

                                let error_response = json!({
                                    "code": -1,
                                    "msg": "Forced subscription failure",
                                    "id": id
                                });
                                let _result = socket
                                    .send(Message::Text(error_response.to_string().into()))
                                    .await;
                                break;
                            }
                        }

                        state.subscribed_streams.lock().await.extend(params);

                        let response = json!({
                            "result": null,
                            "id": id
                        });

                        if state
                            .delay_next_subscription_response
                            .swap(false, Ordering::Relaxed)
                        {
                            delayed_subscription_response = Some(response);
                        } else if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        if state.drop_next_connection.swap(false, Ordering::Relaxed) {
                            break;
                        }
                    }
                    Some("UNSUBSCRIBE") => {
                        let params = value
                            .get("params")
                            .and_then(|v| v.as_array())
                            .map_or_default(|arr| {
                                arr.iter()
                                    .filter_map(|v| v.as_str().map(String::from))
                                    .collect::<Vec<_>>()
                            });

                        let mut streams = state.subscribed_streams.lock().await;
                        streams.retain(|s| !params.contains(s));

                        let response = json!({
                            "result": null,
                            "id": id
                        });

                        if socket
                            .send(Message::Text(response.to_string().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }

                        if let Some(delayed_response) = delayed_subscription_response.take()
                            && socket
                                .send(Message::Text(delayed_response.to_string().into()))
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                    Some("LIST_SUBSCRIPTIONS") => {
                        let streams = state.subscribed_streams.lock().await.clone();
                        let response = json!({
                            "result": streams,
                            "id": id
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
            Message::Pong(_) => {}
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

fn create_test_router(state: TestServerState) -> Router {
    Router::new()
        .route("/ws", get(handle_websocket))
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

    wait_until_async(
        || async { tokio::net::TcpStream::connect(addr).await.is_ok() },
        Duration::from_secs(5),
    )
    .await;

    Ok((addr, state))
}

fn create_test_client(addr: &SocketAddr) -> BinanceFuturesWebSocketClient {
    let ws_url = format!("ws://{addr}/ws");
    BinanceFuturesWebSocketClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        None,
        None,
        Some(ws_url),
        None,
        TransportBackend::default(),
    )
    .unwrap()
}

#[rstest]
fn test_client_accepts_demo_environment() {
    let result = BinanceFuturesWebSocketClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Demo,
        None,
        None,
        Some("ws://127.0.0.1:1/ws".to_string()),
        None,
        TransportBackend::default(),
    );

    assert!(result.is_ok());
}

#[rstest]
fn test_client_debug_redacts_url() {
    let client = BinanceFuturesWebSocketClient::new(
        BinanceProductType::CoinM,
        BinanceEnvironment::Testnet,
        None,
        None,
        Some("wss://dstream.binancefuture.com/ws/redacted".to_string()),
        None,
        TransportBackend::default(),
    )
    .unwrap();

    let output = format!("{client:?}");

    assert!(output.contains("url: \"<redacted>\""));
    assert!(!output.contains("dstream.binancefuture.com"));
}

#[rstest]
#[case(
    BinanceProductType::UsdM,
    include_str!("../../../test_data/futures/user_data_json/account_update_funding_fee_usdm.json"),
    "BTCUSDT"
)]
#[case(
    BinanceProductType::CoinM,
    include_str!("../../../test_data/futures/user_data_json/account_update_funding_fee_coinm.json"),
    "BTCUSD_PERP"
)]
#[tokio::test]
async fn test_account_update_funding_fee_symbol_reaches_consumer(
    #[case] product_type: BinanceProductType,
    #[case] payload: &'static str,
    #[case] symbol: &str,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let router = Router::new().route(
        "/ws",
        get(move |upgrade: WebSocketUpgrade| async move {
            upgrade.on_upgrade(move |mut socket| async move {
                socket.send(Message::Text(payload.into())).await.unwrap();
                let _ = socket.recv().await;
            })
        }),
    );

    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let mut client = BinanceFuturesWebSocketClient::new(
        product_type,
        BinanceEnvironment::Testnet,
        None,
        None,
        Some(format!("ws://{addr}/ws")),
        None,
        TransportBackend::default(),
    )
    .unwrap();
    client.connect().await.unwrap();
    let stream = client.stream();
    pin_mut!(stream);

    let message = tokio::time::timeout(Duration::from_secs(5), stream.next())
        .await
        .unwrap()
        .unwrap();
    client.close().await.unwrap();
    server.abort();

    let BinanceFuturesWsStreamsMessage::AccountUpdate(msg) = message else {
        panic!("Expected account update, received {message:?}");
    };

    assert_eq!(msg.account.reason, AccountUpdateReason::FundingFee);
    assert_eq!(
        msg.account.symbol.as_ref().map(|value| value.as_str()),
        Some(symbol)
    );
}

#[rstest]
fn test_stream_handler_is_sync() {
    fn require_sync<T: Sync>() {}

    require_sync::<BinanceFuturesDataWsFeedHandler>();
}

type Peer = WebSocketStream<tokio::net::TcpStream>;

// A real deadline also inhibits Tokio's automatic time jumps while awaiting socket I/O
async fn within<T>(event: &str, future: impl Future<Output = T>) -> T {
    let (stop, guard) = std::sync::mpsc::channel::<()>();
    let deadline = tokio::task::spawn_blocking(move || guard.recv_timeout(Duration::from_secs(5)));
    tokio::select! {
        biased;
        _ = deadline => panic!("Timed out waiting for {event}"),
        value = future => { drop(stop); value }
    }
}

async fn accept_peer(listener: &tokio::net::TcpListener) -> Peer {
    within("WebSocket handshake", async {
        let (socket, _) = listener.accept().await.unwrap();
        tokio_tungstenite::accept_async(socket).await.unwrap()
    })
    .await
}

async fn read_command(peer: &mut Peer) -> serde_json::Value {
    let frame = peer.next().await.unwrap().unwrap();
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

struct HandlerPeer {
    handler: BinanceFuturesDataWsFeedHandler,
    commands: tokio::sync::mpsc::UnboundedSender<Command>,
    subscriptions: SubscriptionState,
    raw: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    limiter: Arc<RateLimiter<ustr::Ustr, MonotonicClock>>,
}

impl HandlerPeer {
    fn new(quota: Quota) -> Self {
        let (commands, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
        let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
        let (out_tx, _) = tokio::sync::mpsc::unbounded_channel();
        let subscriptions = SubscriptionState::new('@');
        let handler = BinanceFuturesDataWsFeedHandler::new(
            Arc::default(),
            cmd_rx,
            raw_rx,
            out_tx,
            subscriptions.clone(),
            Arc::default(),
        );
        let limiter = Arc::new(RateLimiter::new_with_quota(
            None,
            vec![(BINANCE_RATE_LIMIT_KEY_SUBSCRIPTION[0], quota)],
        ));
        Self {
            handler,
            commands,
            subscriptions,
            raw: raw_tx,
            limiter,
        }
    }

    async fn attach(
        &self,
        listener: &tokio::net::TcpListener,
        raw_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
    ) -> (WebSocketReconnectHandle, Peer) {
        let (client, peer) = self.connect(listener, raw_tx, None, |_| {}).await;
        let reconnect = client.reconnect_handle();
        self.commands.send(Command::SetClient(client)).unwrap();
        (reconnect, peer)
    }

    async fn connect(
        &self,
        listener: &tokio::net::TcpListener,
        raw_tx: tokio::sync::mpsc::UnboundedSender<Vec<u8>>,
        state_sink: Option<SocketStateSink>,
        configure: impl FnOnce(&mut WebSocketConfig),
    ) -> (WebSocketClient, Peer) {
        let mut config = WebSocketConfig::builder()
            .url(format!("ws://{}", listener.local_addr().unwrap()))
            .build()
            .unwrap();
        configure(&mut config);
        let connect = WebSocketClient::builder()
            .config(config)
            .maybe_state_sink(state_sink)
            .message_handler(Arc::new(move |msg| {
                let _ = raw_tx.send(msg.as_bytes().to_vec());
            }))
            .rate_limiter(self.limiter.clone())
            .connect();
        let (client, peer) = tokio::join!(connect, accept_peer(listener));
        (client.unwrap(), peer)
    }

    async fn command(&mut self, peer: &mut Peer, event: &str) -> serde_json::Value {
        within(event, async {
            tokio::select! {
                msg = self.handler.next() => panic!("Unexpected handler message: {msg:?}"),
                cmd = read_command(peer) => cmd,
            }
        })
        .await
    }

    fn send_marker(&self, marker: Vec<u8>) {
        assert_eq!(marker, RECONNECTED.as_bytes());
        self.raw.send(marker).unwrap();
    }

    async fn deliver_marker(&mut self, marker: Vec<u8>) -> Vec<u64> {
        self.send_marker(marker);

        match within("handler reconnect notification", self.handler.next()).await {
            Some(BinanceFuturesWsStreamsMessage::Reconnected(ids)) => ids,
            other => panic!("Expected reconnect notification, received {other:?}"),
        }
    }

    async fn paced_command(
        &mut self,
        peer: &mut Peer,
        event: &str,
    ) -> (tokio::time::Instant, serde_json::Value) {
        let cmd = self.command(peer, event).await;
        // A fresh token must have been consumed by the write, even if the peer
        // was scheduled late. An unpaced frame buffered before release fails here.
        assert!(
            self.limiter
                .check_key(&BINANCE_RATE_LIMIT_KEY_SUBSCRIPTION[0])
                .is_err(),
            "{event} did not consume its quota"
        );
        (tokio::time::Instant::now(), cmd)
    }
}

#[rstest]
#[case::idle(None)]
#[case::subscribe_wait(Some(1))]
#[case::unsubscribe_wait(Some(2))]
#[tokio::test]
async fn test_trade_delivery_during_subscription_changes(#[case] inject_after: Option<usize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut feed = HandlerPeer::new(*BINANCE_WS_SUBSCRIPTION_QUOTA);
    let (_, mut peer) = feed.attach(&listener, feed.raw.clone()).await;
    let interval = BINANCE_WS_SUBSCRIPTION_QUOTA.replenish_interval();
    let tick = interval + Duration::from_millis(1);
    tokio::time::pause();
    let btc = "btcusdt@trade";
    let eth = "ethusdt@trade";
    feed.commands
        .send(Command::Subscribe {
            streams: vec![btc.into()],
        })
        .unwrap();

    if inject_after.is_some() {
        feed.commands
            .send(Command::Subscribe {
                streams: vec![eth.into()],
            })
            .unwrap();

        if inject_after == Some(2) {
            feed.commands
                .send(Command::Unsubscribe {
                    streams: vec![eth.into()],
                    correlation: None,
                })
                .unwrap();
        }
    }

    let initial = feed.command(&mut peer, "initial BTC SUBSCRIBE").await;
    let mut commands = vec![(tokio::time::Instant::now(), initial)];

    if inject_after == Some(2) {
        tokio::time::advance(tick).await;
        commands.push(feed.paced_command(&mut peer, "ETH SUBSCRIBE").await);
    }

    let before_trade = tokio::time::Instant::now();
    let mut receive = Box::pin(feed.handler.next());
    assert!(poll!(&mut receive).is_pending());

    match inject_after {
        Some(1) => assert!(
            feed.subscriptions
                .pending_subscribe_topics()
                .contains(&eth.into())
        ),
        Some(2) => assert_eq!(feed.subscriptions.pending_unsubscribe_topics(), [eth]),
        _ => {}
    }

    let trade = include_str!("../../../test_data/futures/market_data_json/trade_stream.json");
    within("trade write", peer.send(WireMessage::text(trade)))
        .await
        .unwrap();
    let msg = within("inbound trade", receive).await.unwrap();
    assert!(matches!(msg, BinanceFuturesWsStreamsMessage::Trade(_)));
    assert_eq!(before_trade.elapsed(), Duration::ZERO);

    if inject_after.is_some() {
        tokio::time::advance(tick).await;
        let event = if inject_after == Some(1) {
            "released ETH SUBSCRIBE"
        } else {
            "released ETH UNSUBSCRIBE"
        };
        commands.push(feed.paced_command(&mut peer, event).await);

        if inject_after == Some(1) {
            feed.commands
                .send(Command::Unsubscribe {
                    streams: vec![eth.into()],
                    correlation: None,
                })
                .unwrap();
            assert!(feed.handler.next().now_or_never().is_none());
            tokio::time::advance(tick).await;
            commands.push(feed.paced_command(&mut peer, "final ETH UNSUBSCRIBE").await);
        }
        assert!(
            commands
                .windows(2)
                .all(|pair| pair[1].0 - pair[0].0 >= interval)
        );
    }

    let observed: Vec<_> = commands
        .iter()
        .map(|(_, cmd)| json!([cmd["method"], cmd["params"]]))
        .collect();
    let expected = [
        json!(["SUBSCRIBE", [btc]]),
        json!(["SUBSCRIBE", [eth]]),
        json!(["UNSUBSCRIBE", [eth]]),
    ];
    assert_eq!(
        observed,
        expected[..if inject_after.is_some() { 3 } else { 1 }]
    );
}

async fn topics_at_barrier(
    peer: &mut Peer,
    barrier: &str,
    never_subscribe: &[&str],
) -> BTreeSet<String> {
    let mut topics = BTreeSet::new();

    loop {
        let cmd = read_command(peer).await;

        for topic in cmd["params"].as_array().unwrap() {
            let topic = topic.as_str().unwrap();

            match cmd["method"].as_str().unwrap() {
                "SUBSCRIBE" => {
                    assert!(
                        !never_subscribe.contains(&topic),
                        "Replacement subscribed to removed topic {topic}: {cmd}"
                    );
                    topics.insert(topic.to_owned());
                }
                "UNSUBSCRIBE" => {
                    topics.remove(topic);
                }
                method => panic!("Unexpected method: {method}"),
            }
        }

        if topics.contains(barrier) {
            return topics;
        }
    }
}

#[tokio::test]
async fn test_replacement_topics_after_delayed_markers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut feed = HandlerPeer::new(*BINANCE_WS_SUBSCRIPTION_QUOTA);
    let (hold, mut held) = tokio::sync::mpsc::unbounded_channel();
    let (reconnect, _first) = feed.attach(&listener, hold).await;
    assert!(feed.handler.next().now_or_never().is_none());
    assert_eq!(
        reconnect.request_reconnect(),
        ReconnectRequestOutcome::Accepted
    );
    let _second = accept_peer(&listener).await;
    let earlier = within("first transport marker", held.recv()).await.unwrap();
    assert_eq!(
        reconnect.request_reconnect(),
        ReconnectRequestOutcome::Accepted
    );
    let mut last = accept_peer(&listener).await;
    let later = within("second transport marker", held.recv())
        .await
        .unwrap();
    assert!(feed.deliver_marker(earlier).await.is_empty());
    let eth = "ethusdt@trade";
    let btc = "btcusdt@trade";
    tokio::time::pause();
    feed.commands
        .send(Command::Subscribe {
            streams: vec![eth.into()],
        })
        .unwrap();
    feed.commands
        .send(Command::Unsubscribe {
            streams: vec![eth.into()],
            correlation: None,
        })
        .unwrap();
    let state = feed.subscriptions.clone();
    let unsubscribe_pending = async {
        while state.pending_unsubscribe_topics() != [eth] {
            tokio::task::yield_now().await;
        }
    };
    within("ETH unsubscribe to enter the handler", async {
        tokio::select! {
            msg = feed.handler.next() => panic!("Unexpected handler message: {msg:?}"),
            () = unsubscribe_pending => {}
        }
    })
    .await;

    feed.send_marker(later);
    assert!(feed.handler.next().now_or_never().is_none());
    tokio::time::resume();
    feed.commands
        .send(Command::Subscribe {
            streams: vec![btc.into()],
        })
        .unwrap();
    let topics = tokio::select! {
        msg = feed.handler.next() => panic!("Unexpected handler message: {msg:?}"),
        topics = within("BTC wire barrier", topics_at_barrier(&mut last, btc, &[])) => topics,
    };
    assert_eq!(topics, BTreeSet::from([btc.into()]));
}

#[tokio::test]
async fn test_replacement_topics_after_marker_before_active() {
    check_marker_before_active(false).await;
}

#[tokio::test]
async fn test_set_client_before_active_restores_topics() {
    check_marker_before_active(true).await;
}

async fn check_marker_before_active(install_during_handoff: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut feed = HandlerPeer::new(Quota::with_period(Duration::from_millis(1)).unwrap());
    let (hold, mut held) = tokio::sync::mpsc::unbounded_channel();
    let gate = Arc::new(parking_lot::Mutex::new(
        None::<tokio::sync::oneshot::Receiver<()>>,
    ));
    let callback_gate = Arc::clone(&gate);
    let sink = SocketStateSink::new(move |state| {
        if state == TransportState::Disconnected
            && let Some(release) = callback_gate.lock().take()
        {
            let _ = release.blocking_recv();
        }
    });
    let timeout_ms = 10_000;
    let (client, first) = feed
        .connect(&listener, hold, Some(sink), |config| {
            config.connect_timeout_ms = Some(timeout_ms);
        })
        .await;
    let reconnect = client.reconnect_handle();
    let epoch = client.connection_epoch_atomic();
    let mode = client.connection_mode_atomic();
    let (replacement, mut original) = if install_during_handoff {
        let (_, original) = feed.attach(&listener, feed.raw.clone()).await;
        (Some(client), original)
    } else {
        feed.commands.send(Command::SetClient(client)).unwrap();
        (None, first)
    };
    let keep = "ethusdt@trade";
    feed.commands
        .send(Command::Subscribe {
            streams: vec![keep.into()],
        })
        .unwrap();
    let initial = feed.command(&mut original, "initial subscription").await;
    assert_eq!(initial["params"], json!([keep]));

    let old_unsubscribe_id = if install_during_handoff {
        feed.raw
            .send(
                json!({"result": null, "id": initial["id"]})
                    .to_string()
                    .into_bytes(),
            )
            .unwrap();
        assert!(feed.handler.next().now_or_never().is_none());
        assert_eq!(feed.subscriptions.len(), 1);

        feed.commands
            .send(Command::Unsubscribe {
                streams: vec!["solusdt@trade".into()],
                correlation: Some(41),
            })
            .unwrap();
        let removal = feed
            .command(&mut original, "unacknowledged unsubscribe")
            .await;
        assert_eq!(removal["method"], "UNSUBSCRIBE");
        Some(removal["id"].as_u64().unwrap())
    } else {
        None
    };

    assert_eq!(
        reconnect.request_reconnect(),
        ReconnectRequestOutcome::Accepted
    );
    let _second = accept_peer(&listener).await;
    let earlier = within("delayed marker", held.recv()).await.unwrap();
    let previous = epoch.load(Ordering::Acquire);
    // Loss publication is synchronous. Hold it on another thread: the writer can
    // still be installed, but this reconnect cannot become active until release.
    let (release, wait) = tokio::sync::oneshot::channel();
    *gate.lock() = Some(wait);

    let request = tokio::task::spawn_blocking(move || reconnect.request_reconnect());
    let mut last = accept_peer(&listener).await;
    within("replacement writer installation", async {
        while epoch.load(Ordering::Acquire) == previous {
            tokio::task::yield_now().await;
        }
    })
    .await;

    // Deliver the old bytes after the writer swap but before activation. Drive any
    // premature replay past its active-wait deadline while still in that window.
    tokio::time::pause();
    assert!(ConnectionMode::from_atomic(&mode).is_reconnect());

    if let Some(client) = replacement {
        feed.commands.send(Command::SetClient(client)).unwrap();
        assert!(feed.handler.next().now_or_never().is_none());
        assert!(feed.subscriptions.confirmed().is_empty());
        assert_eq!(feed.subscriptions.pending_subscribe_topics(), [keep]);
    }

    if let Some(id) = old_unsubscribe_id {
        feed.raw
            .send(json!({"result": null, "id": id}).to_string().into_bytes())
            .unwrap();
        assert!(feed.handler.next().now_or_never().is_none());
    }

    feed.send_marker(earlier);
    assert!(feed.handler.next().now_or_never().is_none());
    tokio::time::advance(Duration::from_millis(timeout_ms + 1)).await;
    assert!(feed.handler.next().now_or_never().is_none());
    assert!(ConnectionMode::from_atomic(&mode).is_reconnect());
    tokio::time::resume();

    release.send(()).unwrap();
    assert_eq!(request.await.unwrap(), ReconnectRequestOutcome::Accepted);
    let genuine = within("replacement active marker", held.recv())
        .await
        .unwrap();

    let abandoned = if install_during_handoff {
        vec![41]
    } else {
        Vec::new()
    };

    assert_eq!(feed.deliver_marker(genuine.clone()).await, abandoned);
    feed.send_marker(genuine);
    assert!(feed.handler.next().now_or_never().is_none());
    let barrier = "bnbusdt@trade";
    feed.commands
        .send(Command::Subscribe {
            streams: vec![barrier.into()],
        })
        .unwrap();
    let topics = tokio::select! {
        msg = feed.handler.next() => panic!("Unexpected handler message: {msg:?}"),
        topics = within("wire barrier after activation", topics_at_barrier(&mut last, barrier, &[])) => topics,
    };
    assert_eq!(topics, BTreeSet::from([keep.into(), barrier.into()]));
}

#[tokio::test]
async fn test_replacement_topics_after_set_client() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut feed = HandlerPeer::new(*BINANCE_WS_SUBSCRIPTION_QUOTA);
    let (hold, mut held) = tokio::sync::mpsc::unbounded_channel();
    let (reconnect, _first) = feed.attach(&listener, hold).await;
    assert!(feed.handler.next().now_or_never().is_none());
    assert_eq!(
        reconnect.request_reconnect(),
        ReconnectRequestOutcome::Accepted
    );
    let mut second = accept_peer(&listener).await;
    assert!(
        feed.deliver_marker(within("A's reconnect marker", held.recv()).await.unwrap())
            .await
            .is_empty()
    );
    let eth = "ethusdt@trade";
    feed.commands
        .send(Command::Unsubscribe {
            streams: vec![eth.into()],
            correlation: Some(41),
        })
        .unwrap();
    let old_request = feed
        .command(&mut second, "A's unacknowledged unsubscribe")
        .await;
    assert_eq!(old_request["method"], "UNSUBSCRIBE");
    assert_eq!(old_request["params"], json!([eth]));
    assert_eq!(
        reconnect.request_reconnect(),
        ReconnectRequestOutcome::Accepted
    );
    let _third = accept_peer(&listener).await;
    let late = within("A's delayed marker", held.recv()).await.unwrap();
    let (_, mut peer) = feed.attach(&listener, feed.raw.clone()).await;
    let btc = "btcusdt@trade";
    assert!(
        matches!(within("A's abandoned unsubscribe on client replacement", feed.handler.next()).await, Some(BinanceFuturesWsStreamsMessage::Reconnected(ids)) if ids == [41])
    );
    feed.commands
        .send(Command::Subscribe {
            streams: vec![btc.into()],
        })
        .unwrap();
    let first = feed.command(&mut peer, "B's first subscribe").await;
    assert_eq!(first["method"], "SUBSCRIBE");
    assert_eq!(first["params"], json!([btc]));
    feed.commands
        .send(Command::Unsubscribe {
            streams: vec![btc.into()],
            correlation: Some(7),
        })
        .unwrap();
    assert!(feed.handler.next().now_or_never().is_none());
    feed.send_marker(late);
    assert!(feed.handler.next().now_or_never().is_none());
    let next = feed
        .command(&mut peer, "B's unsubscribe after A's delayed marker")
        .await;
    assert_eq!(next["method"], "UNSUBSCRIBE");
    assert_eq!(next["params"], json!([btc]));
    peer.send(WireMessage::text(
        json!({"result": null, "id": next["id"]}).to_string(),
    ))
    .await
    .unwrap();
    assert!(
        matches!(within("B's unsubscribe confirmation", feed.handler.next()).await, Some(BinanceFuturesWsStreamsMessage::Unsubscribed { correlation: Some(7), streams }) if streams == [btc])
    );
}

#[tokio::test]
async fn test_replacement_topics_after_busy_control() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut feed = HandlerPeer::new(*BINANCE_WS_SUBSCRIPTION_QUOTA);
    let (client, mut peer) = feed
        .connect(&listener, feed.raw.clone(), None, |config| {
            config.writer_capacity = Some(1);
        })
        .await;
    tokio::time::pause();
    // No yield between filling the only control slot and polling the first subscription.
    client
        .send_pong_on_connection(vec![1], client.connection_epoch())
        .await
        .unwrap();
    feed.commands.send(Command::SetClient(client)).unwrap();
    let btc = "btcusdt@trade";
    let ada = "adausdt@trade";
    for topic in [btc, ada] {
        feed.commands
            .send(Command::Subscribe {
                streams: vec![topic.into()],
            })
            .unwrap();
    }
    assert!(feed.handler.next().now_or_never().is_none());
    assert_eq!(
        within("queued pong", peer.next()).await.unwrap().unwrap(),
        WireMessage::Pong(vec![1].into())
    );
    let trade = include_str!("../../../test_data/futures/market_data_json/trade_stream.json");
    within("trade write", peer.send(WireMessage::text(trade)))
        .await
        .unwrap();
    assert!(matches!(
        within("trade during writer admission wait", feed.handler.next()).await,
        Some(BinanceFuturesWsStreamsMessage::Trade(_))
    ));
    tokio::time::resume();

    for topic in [btc, ada] {
        let cmd = feed
            .command(&mut peer, "subscription after busy writer")
            .await;
        assert_eq!(cmd["method"], "SUBSCRIBE");
        assert_eq!(cmd["params"], json!([topic]));
    }
}

#[tokio::test]
async fn test_replacement_topics_after_disconnect_then_set_client() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut feed = HandlerPeer::new(*BINANCE_WS_SUBSCRIPTION_QUOTA);
    let (_, mut first) = feed.attach(&listener, feed.raw.clone()).await;
    let btc = "btcusdt@trade";
    let eth = "ethusdt@trade";
    let ada = "adausdt@trade";
    feed.commands
        .send(Command::Subscribe {
            streams: vec![btc.into(), eth.into()],
        })
        .unwrap();
    let initial = feed.command(&mut first, "initial topics").await;
    assert_eq!(initial["params"], json!([btc, eth]));
    feed.commands
        .send(Command::Unsubscribe {
            streams: vec![eth.into()],
            correlation: Some(41),
        })
        .unwrap();
    let removed = feed
        .command(&mut first, "unacknowledged ETH unsubscribe")
        .await;
    assert_eq!(removed["method"], "UNSUBSCRIBE");
    assert_eq!(removed["params"], json!([eth]));
    feed.commands.send(Command::Disconnect).unwrap();
    let (_, mut last) = feed.attach(&listener, feed.raw.clone()).await;
    feed.commands
        .send(Command::Subscribe {
            streams: vec![ada.into()],
        })
        .unwrap();
    let mut abandoned = Vec::new();
    let topics = within("ADA on the replacement socket", async {
        let barrier = topics_at_barrier(&mut last, ada, &[]);
        pin_mut!(barrier);

        loop {
            tokio::select! {
                result = &mut barrier => break result,
                msg = feed.handler.next() => match msg {
                    Some(BinanceFuturesWsStreamsMessage::Reconnected(ids)) => abandoned.extend(ids),
                    other => panic!("Unexpected handler message: {other:?}"),
                }
            }
        }
    })
    .await;
    assert_eq!(topics, BTreeSet::from([btc.into(), ada.into()]));
    assert_eq!(abandoned, [41]);
    feed.send_marker(RECONNECTED.as_bytes().to_vec());
    assert!(feed.handler.next().now_or_never().is_none());
}

#[tokio::test]
async fn test_replacement_topics_after_buffered_subscribe() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let period = Duration::from_secs(60);
    let mut feed = HandlerPeer::new(Quota::with_period(period).unwrap());
    let (reconnect, _old) = feed.attach(&listener, feed.raw.clone()).await;
    let dropped = "ethusdt@trade";
    let barrier = "btcusdt@trade";
    feed.commands
        .send(Command::Subscribe {
            streams: vec![dropped.into()],
        })
        .unwrap();
    feed.commands
        .send(Command::Unsubscribe {
            streams: vec![dropped.into()],
            correlation: Some(7),
        })
        .unwrap();

    // Enqueue the subscribe, then switch modes before the writer gets a turn
    assert!(feed.handler.next().now_or_never().is_none());
    assert_eq!(
        reconnect.request_reconnect(),
        ReconnectRequestOutcome::Accepted
    );
    let limit = Duration::from_secs(5);
    let subscriptions = feed.subscriptions.clone();
    tokio::select! {
        msg = feed.handler.next() => panic!("Unexpected handler message: {msg:?}"),
        () = wait_until_async(|| async { subscriptions.pending_unsubscribe_topics() == [dropped] }, limit) => {}
    }

    let mut replacement = accept_peer(&listener).await;
    let marker = tokio::time::timeout(limit, feed.handler.next())
        .await
        .unwrap();
    assert!(matches!(marker, Some(BinanceFuturesWsStreamsMessage::Reconnected(ids)) if ids == [7]));
    feed.commands
        .send(Command::Subscribe {
            streams: vec![barrier.into()],
        })
        .unwrap();
    tokio::time::pause();
    tokio::time::advance(period).await;
    tokio::time::resume();
    let topics = tokio::select! {
        msg = feed.handler.next() => panic!("Unexpected handler message: {msg:?}"),
        result = tokio::time::timeout(limit, topics_at_barrier(&mut replacement, barrier, &[])) => result.unwrap(),
    };
    assert_eq!(topics, BTreeSet::from([barrier.into()]));
}

#[tokio::test]
async fn test_replacement_topics_after_queued_unsubscribe() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let registry = SocketReconnectRegistry::default();
    let endpoint = ustr::Ustr::from("queued-unsubscribe");
    let factory =
        SocketControlFactory::with_registry(*BINANCE_CLIENT_ID, Some(*BINANCE_VENUE), &registry);
    let mut client = create_test_client(&listener.local_addr().unwrap())
        .with_socket_control(factory, endpoint.as_str());
    let (connected, mut old) = tokio::join!(client.connect(), accept_peer(&listener));
    connected.unwrap();
    let stream = client.stream();
    pin_mut!(stream);
    let keep = "btcusdt@trade";
    let dropped = "ethusdt@trade";
    let barrier = "bnbusdt@trade";
    client
        .subscribe(vec![keep.into(), dropped.into()])
        .await
        .unwrap();
    let initial = within("initial pooled subscribe", read_command(&mut old)).await;
    old.send(WireMessage::text(
        json!({"id": initial["id"], "result": null}).to_string(),
    ))
    .await
    .unwrap();
    let limit = Duration::from_secs(5);
    wait_until_async(|| async { client.subscription_count() == 2 }, limit).await;

    let control = registry.handle(*BINANCE_CLIENT_ID, endpoint).unwrap();
    assert_eq!(
        control.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    // Withhold the replacement handshake while queuing changes behind the blocked send
    let queued = ["adausdt@trade", "ltcusdt@trade"];

    for topic in queued {
        client.subscribe(vec![topic.into()]).await.unwrap();
    }

    client.unsubscribe(vec![dropped.into()]).await.unwrap();
    let survivor = "solusdt@trade";
    client
        .subscribe(vec![dropped.into(), survivor.into()])
        .await
        .unwrap();
    client.unsubscribe(vec![dropped.into()]).await.unwrap();
    let mut replacement = accept_peer(&listener).await;
    let marker = tokio::time::timeout(limit, stream.next()).await.unwrap();
    assert!(matches!(
        marker,
        Some(BinanceFuturesWsStreamsMessage::Reconnected(_))
    ));
    client.subscribe(vec![barrier.into()]).await.unwrap();
    let topics = tokio::time::timeout(
        limit,
        topics_at_barrier(&mut replacement, barrier, &[dropped]),
    )
    .await
    .unwrap();
    assert_eq!(
        topics,
        BTreeSet::from([
            keep.into(),
            queued[0].into(),
            queued[1].into(),
            survivor.into(),
            barrier.into()
        ])
    );
    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_client_connection() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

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
async fn test_client_disconnect() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    assert!(client.is_active());

    client.close().await.unwrap();

    tokio::time::sleep(Duration::from_millis(100)).await;
}

#[rstest]
#[tokio::test]
async fn test_subscribe_single_stream() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe(vec!["btcusdt@aggTrade".to_string()])
        .await
        .unwrap();

    wait_until_async(
        || async { !state.subscribed_streams().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let streams = state.subscribed_streams().await;
    assert!(streams.iter().any(|i: &String| i == "btcusdt@aggTrade"));

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscribe_multiple_streams() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    let streams_to_subscribe = vec![
        "btcusdt@aggTrade".to_string(),
        "ethusdt@aggTrade".to_string(),
        "btcusdt@depth@100ms".to_string(),
    ];

    client
        .subscribe(streams_to_subscribe.clone())
        .await
        .unwrap();

    wait_until_async(
        || async { state.subscribed_streams().await.len() >= 3 },
        Duration::from_secs(5),
    )
    .await;

    let streams = state.subscribed_streams().await;
    assert!(streams.iter().any(|i: &String| i == "btcusdt@aggTrade"));
    assert!(streams.iter().any(|i: &String| i == "ethusdt@aggTrade"));
    assert!(streams.iter().any(|i: &String| i == "btcusdt@depth@100ms"));

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_stream() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe(vec![
            "btcusdt@aggTrade".to_string(),
            "ethusdt@aggTrade".to_string(),
        ])
        .await
        .unwrap();

    wait_until_async(
        || async { state.subscribed_streams().await.len() >= 2 },
        Duration::from_secs(5),
    )
    .await;

    client
        .unsubscribe(vec!["btcusdt@aggTrade".to_string()])
        .await
        .unwrap();

    wait_until_async(
        || async {
            let streams = state.subscribed_streams().await;
            !streams.iter().any(|i: &String| i == "btcusdt@aggTrade")
        },
        Duration::from_secs(5),
    )
    .await;

    let streams = state.subscribed_streams().await;
    assert!(!streams.iter().any(|i: &String| i == "btcusdt@aggTrade"));
    assert!(streams.iter().any(|i: &String| i == "ethusdt@aggTrade"));

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_delayed_subscribe_response_does_not_restore_unsubscribed_stream() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();
    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    state
        .delay_next_subscription_response
        .store(true, Ordering::Relaxed);

    client
        .subscribe(vec!["btcusdt@aggTrade".to_string()])
        .await
        .unwrap();
    wait_until_async(
        || async { state.received_messages().await.len() == 1 },
        Duration::from_secs(5),
    )
    .await;

    client
        .unsubscribe(vec!["btcusdt@aggTrade".to_string()])
        .await
        .unwrap();
    client
        .subscribe(vec!["ethusdt@aggTrade".to_string()])
        .await
        .unwrap();

    wait_until_async(
        || async { state.received_messages().await.len() == 3 },
        Duration::from_secs(5),
    )
    .await;
    wait_until_async(
        || async { client.subscription_count() == 1 },
        Duration::from_secs(5),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;

    let messages = state.received_messages().await;
    let methods: Vec<_> = messages
        .iter()
        .map(|message| message["method"].as_str().unwrap())
        .collect();
    assert_eq!(methods, ["SUBSCRIBE", "UNSUBSCRIBE", "SUBSCRIBE"]);
    assert_eq!(state.subscribed_streams().await, ["ethusdt@aggTrade"]);
    assert_eq!(client.subscription_count(), 1);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscription_count() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(client.subscription_count(), 0);

    client
        .subscribe(vec![
            "btcusdt@aggTrade".to_string(),
            "ethusdt@aggTrade".to_string(),
        ])
        .await
        .unwrap();

    wait_until_async(
        || async { !state.received_messages().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let messages = state.received_messages().await;
    assert!(!messages.is_empty());

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_is_active_false_before_connect() {
    let (addr, _state) = start_test_server().await.unwrap();
    let client = create_test_client(&addr);

    assert!(!client.is_active());
    assert!(client.is_closed());
}

#[rstest]
#[tokio::test]
async fn test_subscribe_request_format() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe(vec!["btcusdt@aggTrade".to_string()])
        .await
        .unwrap();

    wait_until_async(
        || async { !state.received_messages().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let messages = state.received_messages().await;
    assert!(!messages.is_empty());

    let subscribe_msg = &messages[0];
    assert_eq!(
        subscribe_msg.get("method").and_then(|v| v.as_str()),
        Some("SUBSCRIBE")
    );
    assert!(subscribe_msg.get("id").is_some());
    assert!(subscribe_msg.get("params").is_some());

    let params = subscribe_msg.get("params").and_then(|v| v.as_array());
    assert!(params.is_some());
    let params = params.unwrap();
    assert!(
        params
            .iter()
            .any(|v| v.as_str() == Some("btcusdt@aggTrade"))
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_unsubscribe_request_format() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe(vec!["btcusdt@aggTrade".to_string()])
        .await
        .unwrap();

    wait_until_async(
        || async { !state.received_messages().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    client
        .unsubscribe(vec!["btcusdt@aggTrade".to_string()])
        .await
        .unwrap();

    wait_until_async(
        || async { state.received_messages().await.len() >= 2 },
        Duration::from_secs(5),
    )
    .await;

    let messages = state.received_messages().await;
    let unsubscribe_msg = &messages[1];

    assert_eq!(
        unsubscribe_msg.get("method").and_then(|v| v.as_str()),
        Some("UNSUBSCRIBE")
    );
    assert!(unsubscribe_msg.get("id").is_some());

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_connection_failure_invalid_url() {
    let result = BinanceFuturesWebSocketClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        None,
        None,
        Some("ws://127.0.0.1:9999/invalid".to_string()),
        None,
        TransportBackend::default(),
    );

    let mut client = result.unwrap();

    let connect_result = client.connect().await;
    connect_result.unwrap_err();
}

#[rstest]
#[tokio::test]
async fn test_default_client_creation_usdm() {
    let client = BinanceFuturesWebSocketClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Live,
        None,
        None,
        None,
        None,
        TransportBackend::default(),
    )
    .unwrap();

    assert!(!client.is_active());
    assert!(client.is_closed());
    assert_eq!(client.product_type(), BinanceProductType::UsdM);
}

#[rstest]
#[tokio::test]
async fn test_default_client_creation_coinm() {
    let client = BinanceFuturesWebSocketClient::new(
        BinanceProductType::CoinM,
        BinanceEnvironment::Live,
        None,
        None,
        None,
        None,
        TransportBackend::default(),
    )
    .unwrap();

    assert!(!client.is_active());
    assert!(client.is_closed());
    assert_eq!(client.product_type(), BinanceProductType::CoinM);
}

#[rstest]
#[tokio::test]
async fn test_invalid_product_type_rejected() {
    let result = BinanceFuturesWebSocketClient::new(
        BinanceProductType::Spot,
        BinanceEnvironment::Live,
        None,
        None,
        None,
        None,
        TransportBackend::default(),
    );

    let err_msg = result.unwrap_err().to_string();
    assert!(err_msg.contains("UsdM or CoinM"));
}

#[rstest]
#[tokio::test]
async fn test_pool_creates_second_connection_on_overflow() {
    let (addr, state) = start_test_server().await.unwrap();
    let registry = SocketReconnectRegistry::default();
    let endpoint = "binance-futures-pool-streams";
    let factory =
        SocketControlFactory::with_registry(*BINANCE_CLIENT_ID, Some(*BINANCE_VENUE), &registry);
    let mut client = create_test_client(&addr).with_socket_control(factory, endpoint);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // 201 streams exceeds the 200-per-connection limit, so the pool
    // should create a second connection automatically
    let streams: Vec<String> = (0..201).map(|i| format!("stream{i}@aggTrade")).collect();

    let result = client.subscribe(streams).await;
    result.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await >= 2 },
        Duration::from_secs(5),
    )
    .await;

    let primary = registry
        .handle(*BINANCE_CLIENT_ID, ustr::Ustr::from(endpoint))
        .unwrap();
    let secondary = registry
        .handle(
            *BINANCE_CLIENT_ID,
            ustr::Ustr::from("binance-futures-pool-streams-1"),
        )
        .unwrap();

    assert_eq!(*state.connection_count.lock().await, 2);
    assert_eq!(
        primary.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    assert_eq!(
        secondary.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    client.close().await.unwrap();
    assert!(
        registry
            .handle(*BINANCE_CLIENT_ID, ustr::Ustr::from(endpoint))
            .is_none()
    );
    assert!(
        registry
            .handle(
                *BINANCE_CLIENT_ID,
                ustr::Ustr::from("binance-futures-pool-streams-1"),
            )
            .is_none()
    );
}

#[rstest]
#[tokio::test]
async fn test_pool_streams_distributed_across_slots() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Subscribe 150 streams (fits in slot 0)
    let batch1: Vec<String> = (0..150).map(|i| format!("sym{i}@aggTrade")).collect();
    client.subscribe(batch1).await.unwrap();

    // Subscribe another 100 (50 fit in slot 0, 50 overflow to slot 1)
    let batch2: Vec<String> = (150..250).map(|i| format!("sym{i}@aggTrade")).collect();
    client.subscribe(batch2).await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await >= 2 },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(*state.connection_count.lock().await, 2);

    // All 250 streams should be subscribed across the two connections
    wait_until_async(
        || async { state.subscribed_streams().await.len() >= 250 },
        Duration::from_secs(5),
    )
    .await;

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_pool_duplicate_subscribe_ignored() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    let streams = vec!["btcusdt@aggTrade".to_string()];
    client.subscribe(streams.clone()).await.unwrap();

    wait_until_async(
        || async { !state.subscribed_streams().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    // Subscribing the same stream again should be a no-op
    client.subscribe(streams).await.unwrap();

    // Still only one connection
    assert_eq!(*state.connection_count.lock().await, 1);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_pool_unsubscribe_frees_capacity() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // Fill slot 0 to exactly 200 streams
    let streams: Vec<String> = (0..200).map(|i| format!("sym{i}@aggTrade")).collect();
    client.subscribe(streams).await.unwrap();

    wait_until_async(
        || async { state.subscribed_streams().await.len() >= 200 },
        Duration::from_secs(5),
    )
    .await;

    // Unsubscribe 10 streams from slot 0
    let unsub: Vec<String> = (0..10).map(|i| format!("sym{i}@aggTrade")).collect();
    client.unsubscribe(unsub).await.unwrap();

    // Now subscribing 10 new streams should fit in slot 0 (no new connection)
    let new_streams: Vec<String> = (200..210).map(|i| format!("sym{i}@aggTrade")).collect();
    client.subscribe(new_streams).await.unwrap();

    // Should still be just 1 connection
    assert_eq!(*state.connection_count.lock().await, 1);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_pool_single_batch_under_limit_uses_one_connection() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    // 200 streams exactly fits in one connection
    let streams: Vec<String> = (0..200).map(|i| format!("sym{i}@aggTrade")).collect();
    client.subscribe(streams).await.unwrap();

    wait_until_async(
        || async { state.subscribed_streams().await.len() >= 200 },
        Duration::from_secs(5),
    )
    .await;

    assert_eq!(*state.connection_count.lock().await, 1);

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_subscribe_futures_specific_streams() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    let streams = vec![
        "btcusdt@markPrice".to_string(),
        "btcusdt@kline_1m".to_string(),
        "btcusdt@bookTicker".to_string(),
    ];

    client.subscribe(streams.clone()).await.unwrap();

    wait_until_async(
        || async { state.subscribed_streams().await.len() >= 3 },
        Duration::from_secs(5),
    )
    .await;

    let subscribed = state.subscribed_streams().await;
    assert!(subscribed.iter().any(|i: &String| i == "btcusdt@markPrice"));
    assert!(subscribed.iter().any(|i: &String| i == "btcusdt@kline_1m"));
    assert!(
        subscribed
            .iter()
            .any(|i: &String| i == "btcusdt@bookTicker")
    );

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_reconnection_after_server_drop() {
    let (addr, state) = start_test_server().await.unwrap();
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let endpoint = ustr::Ustr::from("binance-futures-test-streams");
    let factory =
        SocketControlFactory::with_registry(*BINANCE_CLIENT_ID, Some(*BINANCE_VENUE), &registry);

    let mut client = create_test_client(&addr).with_socket_control(factory, endpoint.as_str());

    client.connect().await.unwrap();

    wait_until_async(
        || async { *state.connection_count.lock().await > 0 },
        Duration::from_secs(5),
    )
    .await;

    client
        .subscribe(vec!["btcusdt@aggTrade".to_string()])
        .await
        .unwrap();

    wait_until_async(
        || async { !state.subscribed_streams().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    let initial_total = state.total_connections();

    // Drop the connection after the next subscribe
    state.drop_next_connection.store(true, Ordering::Relaxed);
    let _result = client.subscribe(vec!["ethusdt@aggTrade".to_string()]).await;

    // Client should reconnect (total connections increases)
    wait_until_async(
        || async { state.total_connections() > initial_total },
        Duration::from_secs(10),
    )
    .await;

    assert!(
        state.total_connections() > initial_total,
        "Expected at least one reconnection"
    );
    let mut socket_states = Vec::new();
    wait_until_async(
        || {
            while let Ok(event) = system_rx.try_recv() {
                let SystemEvent::SocketState(change) = event;
                assert_eq!(change.client_id, *BINANCE_CLIENT_ID);
                assert_eq!(change.venue, Some(*BINANCE_VENUE));
                assert_eq!(change.endpoint, endpoint);
                socket_states.push(change.state);
            }
            let done = socket_states.len() == 3;
            async move { done }
        },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(
        socket_states,
        vec![
            SocketState::Connected,
            SocketState::Disconnected,
            SocketState::Connected,
        ]
    );
    assert!(registry.handle(*BINANCE_CLIENT_ID, endpoint).is_some());

    client.close().await.unwrap();
    assert!(system_rx.try_recv().is_err());
    assert!(registry.handle(*BINANCE_CLIENT_ID, endpoint).is_none());
}

#[rstest]
#[tokio::test]
async fn test_is_active_lifecycle() {
    let (addr, _state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    assert!(!client.is_active(), "Should not be active before connect");
    assert!(client.is_closed(), "Should be closed before connect");

    client.connect().await.unwrap();

    wait_until_async(|| async { client.is_active() }, Duration::from_secs(5)).await;

    assert!(client.is_active(), "Should be active after connect");
    assert!(!client.is_closed(), "Should not be closed after connect");

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_is_active_false_during_reconnection() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(|| async { client.is_active() }, Duration::from_secs(5)).await;

    // Subscribe to establish baseline
    client
        .subscribe(vec!["btcusdt@aggTrade".to_string()])
        .await
        .unwrap();

    wait_until_async(
        || async { !state.subscribed_streams().await.is_empty() },
        Duration::from_secs(5),
    )
    .await;

    // Trigger disconnect after next subscription
    state.drop_next_connection.store(true, Ordering::Relaxed);
    let _result = client.subscribe(vec!["ethusdt@aggTrade".to_string()]).await;

    // Client should become inactive during reconnection
    wait_until_async(|| async { !client.is_active() }, Duration::from_secs(5)).await;

    // Then become active again after reconnection
    wait_until_async(|| async { client.is_active() }, Duration::from_secs(10)).await;

    assert!(client.is_active(), "Should be active after reconnection");

    client.close().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_rapid_consecutive_reconnections() {
    let (addr, state) = start_test_server().await.unwrap();
    let mut client = create_test_client(&addr);

    client.connect().await.unwrap();

    wait_until_async(|| async { client.is_active() }, Duration::from_secs(5)).await;

    let initial_total = state.total_connections();

    // Trigger 3 rapid reconnection cycles
    for i in 0..3 {
        state.drop_next_connection.store(true, Ordering::Relaxed);
        let _result = client.subscribe(vec![format!("stream{i}@aggTrade")]).await;

        let expected = initial_total + i + 1;
        wait_until_async(
            || async { state.total_connections() >= expected },
            Duration::from_secs(10),
        )
        .await;

        // Wait for client to become active again before next cycle
        wait_until_async(|| async { client.is_active() }, Duration::from_secs(10)).await;
    }

    assert!(
        state.total_connections() >= initial_total + 3,
        "Expected at least 3 reconnections, total={}",
        state.total_connections()
    );

    client.close().await.unwrap();
}
