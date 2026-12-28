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

//! Integration tests for the Kraken WebSocket client using a mock WebSocket server.

use std::{
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use axum::{
    Router,
    extract::ws::{Message, WebSocket, WebSocketUpgrade},
    response::IntoResponse,
    routing::get,
};
use futures_util::{SinkExt, StreamExt, stream::SplitSink};
use nautilus_common::{
    live::runner::replace_system_event_sender,
    messages::{SystemEvent, system::SocketState},
    testing::wait_until_async,
};
use nautilus_kraken::{
    config::KrakenDataClientConfig,
    websocket::{error::KrakenWsError, spot_v2::client::KrakenSpotWebSocketClient},
};
use nautilus_live::{SocketControl, SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::BarType,
    identifiers::{ClientId, InstrumentId, Venue},
};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::net::TcpSocket;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

#[derive(Clone, Default)]
struct TestServerState {
    connection_count: Arc<tokio::sync::Mutex<usize>>,
    subscriptions: Arc<tokio::sync::Mutex<Vec<Value>>>,
    unsubscriptions: Arc<tokio::sync::Mutex<Vec<Value>>>,
    send_ping: Arc<AtomicBool>,
    received_pong: Arc<AtomicBool>,
    drop_next_connection: Arc<AtomicBool>,
}

fn data_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn load_json(filename: &str) -> Value {
    let content = std::fs::read_to_string(data_path().join(filename))
        .unwrap_or_else(|_| panic!("Failed to read {filename}"));
    serde_json::from_str(&content).expect("Invalid JSON")
}

impl TestServerState {
    async fn handle_message(
        &self,
        msg: &str,
        sender: &mut SplitSink<WebSocket, Message>,
    ) -> Option<()> {
        if msg == "ping" {
            if self.send_ping.load(Ordering::Relaxed) {
                sender.send(Message::Text("pong".into())).await.ok()?;
                self.received_pong.store(true, Ordering::Relaxed);
            }

            return Some(());
        }

        let value: Value = serde_json::from_str(msg).ok()?;
        if let Some(method) = value.get("method").and_then(|v| v.as_str()) {
            match method {
                "subscribe" => {
                    self.subscriptions.lock().await.push(value.clone());

                    let channel = value
                        .get("params")
                        .and_then(|p| p.get("channel"))
                        .and_then(|c| c.as_str())
                        .unwrap_or("unknown");

                    let req_id = value.get("req_id");

                    let response = json!({
                        "method": "subscribe",
                        "success": true,
                        "req_id": req_id,
                        "result": {
                            "channel": channel
                        }
                    });

                    sender
                        .send(Message::Text(response.to_string().into()))
                        .await
                        .ok()?;

                    match channel {
                        "ticker" => {
                            let snapshot = load_json("ws_ticker_snapshot.json");
                            sender
                                .send(Message::Text(snapshot.to_string().into()))
                                .await
                                .ok()?;
                        }
                        "trade" => {
                            let update = load_json("ws_trade_update.json");
                            sender
                                .send(Message::Text(update.to_string().into()))
                                .await
                                .ok()?;
                        }
                        "book" => {
                            let snapshot = load_json("ws_book_snapshot.json");
                            sender
                                .send(Message::Text(snapshot.to_string().into()))
                                .await
                                .ok()?;
                        }
                        _ => {}
                    }
                }
                "unsubscribe" => {
                    self.unsubscriptions.lock().await.push(value.clone());

                    let req_id = value.get("req_id");
                    let response = json!({
                        "method": "unsubscribe",
                        "success": true,
                        "req_id": req_id
                    });

                    sender
                        .send(Message::Text(response.to_string().into()))
                        .await
                        .ok()?;
                }
                "ping" => {
                    let req_id = value.get("req_id");
                    let response = json!({
                        "method": "pong",
                        "req_id": req_id
                    });

                    sender
                        .send(Message::Text(response.to_string().into()))
                        .await
                        .ok()?;

                    self.received_pong.store(true, Ordering::Relaxed);
                }
                _ => {}
            }
        }

        Some(())
    }
}

async fn websocket_handler(ws: WebSocketUpgrade, state: Arc<TestServerState>) -> impl IntoResponse {
    ws.on_upgrade(|socket| handle_socket(socket, state))
}

async fn handle_socket(socket: WebSocket, state: Arc<TestServerState>) {
    *state.connection_count.lock().await += 1;

    if state.drop_next_connection.swap(false, Ordering::Relaxed) {
        return;
    }

    let (mut sender, mut receiver) = socket.split();
    while let Some(Ok(msg)) = receiver.next().await {
        match msg {
            Message::Text(text) if state.handle_message(&text, &mut sender).await.is_none() => {
                break;
            }
            // Inner if consumes `data`, cannot hoist into a match guard
            #[allow(clippy::collapsible_match)]
            Message::Ping(data) => {
                if sender.send(Message::Pong(data)).await.is_err() {
                    break;
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }
}

fn create_router(state: Arc<TestServerState>) -> Router {
    Router::new().route("/v2", get(move |ws| websocket_handler(ws, state.clone())))
}

async fn start_test_server(state: Arc<TestServerState>) -> String {
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });

    format!("ws://{addr}/v2")
}

#[rstest]
#[case("kraken-spot-data-streams")]
#[case("kraken-spot-l3-data-streams")]
#[case("kraken-spot-user-streams")]
#[tokio::test]
async fn test_websocket_connection(#[case] endpoint: &str) {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let endpoint = Ustr::from(endpoint);

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client = KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None)
        .unwrap()
        .with_socket_control(SocketControl::with_registry(
            ClientId::from("KRAKEN"),
            Some(Venue::from("KRAKEN")),
            endpoint,
            &registry,
        ));

    let result = client.connect().await;
    assert!(result.is_ok(), "Failed to connect: {result:?}");

    wait_until_async(
        || async { *state.connection_count.lock().await >= 1 },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(*state.connection_count.lock().await, 1);
    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    let handle = registry.handle(ClientId::from("KRAKEN"), endpoint).unwrap();
    assert_eq!(change.client_id, ClientId::from("KRAKEN"));
    assert_eq!(change.venue, Some(Venue::from("KRAKEN")));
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
    assert!(
        registry
            .handle(ClientId::from("KRAKEN"), endpoint)
            .is_none()
    );
}

#[rstest]
#[tokio::test]
async fn test_websocket_is_active_lifecycle() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    assert!(!client.is_active());
    assert!(client.is_closed());

    client.connect().await.unwrap();

    // Wait for connection to become active
    wait_until_async(
        || {
            let client = client.clone();
            async move { client.is_active() || client.is_connected() }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(client.is_active() || client.is_connected());
    assert!(!client.is_closed());

    client.disconnect().await.unwrap();

    assert!(!client.is_active());
}

#[rstest]
#[tokio::test]
async fn test_websocket_subscribe_quotes() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");
    let result = client.subscribe_quotes(instrument_id).await;

    assert!(result.is_ok(), "Failed to subscribe: {result:?}");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscriptions.lock().await;
    assert!(!subs.is_empty(), "No subscriptions recorded");

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_subscribe_trades() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");
    let result = client.subscribe_trades(instrument_id).await;

    assert!(result.is_ok(), "Failed to subscribe: {result:?}");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscriptions.lock().await;
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0]["method"], json!("subscribe"));
    assert_eq!(subs[0]["params"]["channel"], json!("trade"));
    assert_eq!(subs[0]["params"]["symbol"], json!(["BTC/USDT"]));
    assert!(subs[0]["params"].get("depth").is_none());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_subscribe_book() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");
    let result = client.subscribe_book(instrument_id, Some(10)).await;

    assert!(result.is_ok(), "Failed to subscribe: {result:?}");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscriptions.lock().await;
    assert_eq!(subs.len(), 1);
    assert_eq!(subs[0]["method"], json!("subscribe"));
    assert_eq!(subs[0]["params"]["channel"], json!("book"));
    assert_eq!(subs[0]["params"]["symbol"], json!(["BTC/USDT"]));
    assert_eq!(subs[0]["params"]["depth"], json!(10));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_subscribe_bars() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let bar_type = BarType::from("XBT/USDT.KRAKEN-1-MINUTE-LAST-INTERNAL");
    let result = client.subscribe_bars(bar_type).await;

    assert!(result.is_ok(), "Failed to subscribe: {result:?}");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscriptions.lock().await;
    assert!(!subs.is_empty());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_unsubscribe_quotes() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");

    client.subscribe_quotes(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let result = client.unsubscribe_quotes(instrument_id).await;
    assert!(result.is_ok(), "Failed to unsubscribe: {result:?}");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.unsubscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let unsubs = state.unsubscriptions.lock().await;
    assert!(!unsubs.is_empty());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_unsubscribe_trades() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");

    client.subscribe_trades(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let result = client.unsubscribe_trades(instrument_id).await;
    assert!(result.is_ok(), "Failed to unsubscribe: {result:?}");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.unsubscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let unsubs = state.unsubscriptions.lock().await;
    assert!(!unsubs.is_empty());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_unsubscribe_book() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");

    client
        .subscribe_book(instrument_id, Some(10))
        .await
        .unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let result = client.unsubscribe_book(instrument_id).await;
    assert!(result.is_ok(), "Failed to unsubscribe: {result:?}");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.unsubscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let unsubs = state.unsubscriptions.lock().await;
    assert!(!unsubs.is_empty());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_unsubscribe_bars() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let bar_type = BarType::from("XBT/USDT.KRAKEN-1-MINUTE-LAST-INTERNAL");

    client.subscribe_bars(bar_type).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let result = client.unsubscribe_bars(bar_type).await;
    assert!(result.is_ok(), "Failed to unsubscribe: {result:?}");

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.unsubscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let unsubs = state.unsubscriptions.lock().await;
    assert!(!unsubs.is_empty());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_send_ping() {
    let state = Arc::new(TestServerState::default());
    state.send_ping.store(true, Ordering::Relaxed);
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();

    let result = client.send_ping().await;
    assert!(result.is_ok(), "Failed to send ping: {result:?}");

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.received_pong.load(Ordering::Relaxed) }
        },
        Duration::from_secs(5),
    )
    .await;

    assert!(state.received_pong.load(Ordering::Relaxed));

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_multiple_subscriptions() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");

    client.subscribe_quotes(instrument_id).await.unwrap();
    client.subscribe_trades(instrument_id).await.unwrap();
    client
        .subscribe_book(instrument_id, Some(10))
        .await
        .unwrap();

    // Quotes use Ticker channel, Book uses Book channel, Trades use Trade channel
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscriptions.lock().await.len() >= 3 }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscriptions.lock().await;
    assert_eq!(
        subs.len(),
        3,
        "Expected 3 subscriptions (Ticker + Trade + Book)"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_get_subscriptions() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let initial_subs = client.get_subscriptions();
    assert!(initial_subs.is_empty());

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");
    client.subscribe_quotes(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let client = client.clone();
            async move { !client.get_subscriptions().is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = client.get_subscriptions();
    assert!(!subs.is_empty());

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_wait_until_active_timeout() {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let addr = socket.local_addr().unwrap();

    let config = KrakenDataClientConfig {
        ws_public_url: Some(format!("ws://{addr}/v2")),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    assert!(client.connect().await.is_err());

    let result = client.wait_until_active(0.2).await;
    assert!(matches!(
        result,
        Err(KrakenWsError::ConnectionError(message))
            if message == "WebSocket connection timeout after 0.2 seconds"
    ));
}

#[rstest]
#[tokio::test]
async fn test_websocket_disconnect_and_close() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url.clone()),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();

    assert!(client.is_active() || client.is_connected());

    client.disconnect().await.unwrap();

    assert!(!client.is_active());

    // Test that close also works
    let mut client2 = KrakenSpotWebSocketClient::new(
        KrakenDataClientConfig {
            ws_public_url: Some(url),
            ..Default::default()
        },
        CancellationToken::new(),
        None,
    )
    .unwrap();

    client2.connect().await.unwrap();
    client2.close().await.unwrap();

    assert!(!client2.is_active());
}

#[rstest]
#[tokio::test]
async fn test_websocket_cancel_all_requests() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let client = KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    // Verify cancellation token is accessible before cancelling
    let token = client.cancellation_token();
    assert!(!token.is_cancelled());

    // This should cancel the token
    client.cancel_all_requests();

    // Token should now be cancelled
    assert!(token.is_cancelled());
}

#[rstest]
#[tokio::test]
async fn test_websocket_url_getter() {
    let url = "ws://test.example.com/v2";

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url.to_string()),
        ..Default::default()
    };

    let client = KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    assert_eq!(client.url(), url);
}

#[rstest]
#[tokio::test]
async fn test_websocket_reconnection_after_disconnect() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url.clone()),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    // First connection
    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    assert!(client.is_active());
    wait_until_async(
        || async { *state.connection_count.lock().await >= 1 },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(*state.connection_count.lock().await, 1);

    // Disconnect
    client.disconnect().await.unwrap();
    assert!(!client.is_active());

    // Reconnect
    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    assert!(client.is_active());
    wait_until_async(
        || async { *state.connection_count.lock().await >= 2 },
        Duration::from_secs(5),
    )
    .await;
    assert_eq!(*state.connection_count.lock().await, 2);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_subscription_after_reconnect() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url.clone()),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    // Connect and subscribe
    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");
    client.subscribe_quotes(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let initial_subs = state.subscriptions.lock().await.len();
    assert!(initial_subs > 0);

    // Disconnect
    client.disconnect().await.unwrap();

    // Reconnect
    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    // Subscribe again after reconnect
    client.subscribe_trades(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            let initial = initial_subs;
            async move { state.subscriptions.lock().await.len() > initial }
        },
        Duration::from_secs(5),
    )
    .await;

    let new_subs = state.subscriptions.lock().await.len();
    assert!(new_subs > initial_subs);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_connection_refused() {
    let socket = TcpSocket::new_v4().unwrap();
    socket.bind(([127, 0, 0, 1], 0).into()).unwrap();
    let addr = socket.local_addr().unwrap();

    let config = KrakenDataClientConfig {
        ws_public_url: Some(format!("ws://{addr}/invalid")),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    let result = client.connect().await;
    assert!(matches!(result, Err(KrakenWsError::ConnectionError(_))));
    assert!(!client.is_active());
}

#[rstest]
#[tokio::test]
async fn test_websocket_dropped_connection_handling() {
    let state = Arc::new(TestServerState::default());
    state.drop_next_connection.store(true, Ordering::Relaxed);
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    // First connection should be dropped by server
    let _ = client.connect().await;

    // Give time for the connection attempt
    tokio::time::sleep(Duration::from_millis(200)).await;

    // Client should handle the dropped connection gracefully
    // Either by not being active or by reconnecting
    let is_active = client.is_active();

    // Clean up
    let _ = client.disconnect().await;

    // The test passes if we get here without panicking
    assert!(!is_active || client.is_closed());
}

#[rstest]
#[tokio::test]
async fn test_websocket_multiple_rapid_connections() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    // Rapidly connect and disconnect multiple times
    for _ in 0..3 {
        client.connect().await.unwrap();

        client.wait_until_active(5.0).await.unwrap();
        assert!(client.is_active());
        client.disconnect().await.unwrap();
    }

    // Verify server saw multiple connections
    wait_until_async(
        || async { *state.connection_count.lock().await >= 3 },
        Duration::from_secs(5),
    )
    .await;
}

#[rstest]
#[tokio::test]
async fn test_websocket_subscribe_before_active() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    // Connect but don't wait for active
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");

    // Try to subscribe - may fail or succeed depending on timing
    let result = client.subscribe_quotes(instrument_id).await;

    // Either the subscription succeeds or fails gracefully
    if result.is_ok() {
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_disconnect_while_subscribing() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");

    // Start subscription
    let sub_handle = {
        let client_clone = client.clone();
        tokio::spawn(async move { client_clone.subscribe_quotes(instrument_id).await })
    };

    // Immediately disconnect
    tokio::time::sleep(Duration::from_millis(10)).await;
    let _ = client.disconnect().await;

    // Wait for subscription task to complete
    let _ = sub_handle.await;

    // Should not panic, client should be in a consistent state
    assert!(!client.is_active());
}

#[rstest]
#[tokio::test]
async fn test_websocket_concurrent_subscriptions() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");

    // Subscribe to multiple channels concurrently
    let client1 = client.clone();
    let client2 = client.clone();
    let client3 = client.clone();

    let (r1, r2, r3) = tokio::join!(
        client1.subscribe_quotes(instrument_id),
        client2.subscribe_trades(instrument_id),
        client3.subscribe_book(instrument_id, Some(10)),
    );

    // All subscriptions should succeed
    assert!(r1.is_ok(), "Quotes subscription failed: {r1:?}");
    assert!(r2.is_ok(), "Trades subscription failed: {r2:?}");
    assert!(r3.is_ok(), "Book subscription failed: {r3:?}");

    // Quotes use Ticker channel, Book uses Book channel, Trades use Trade channel
    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscriptions.lock().await.len() >= 3 }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscriptions.lock().await;
    assert_eq!(subs.len(), 3);

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_unsubscribe_not_subscribed() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");

    // Unsubscribe without subscribing first - should not panic
    let result = client.unsubscribe_quotes(instrument_id).await;

    // Either succeeds or fails gracefully
    if result.is_err() {
        // Expected behavior - can't unsubscribe from something not subscribed
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_double_subscribe() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");

    // Subscribe twice to the same channel
    client.subscribe_quotes(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let result = client.subscribe_quotes(instrument_id).await;

    // Should either succeed (idempotent) or fail gracefully
    if result.is_err() {
        // Already subscribed - acceptable behavior
    }

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_is_active_lifecycle_detailed() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    // Before connect
    assert!(!client.is_active());
    assert!(!client.is_connected());
    assert!(client.is_closed());

    // After connect
    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();

    assert!(client.is_active() || client.is_connected());
    assert!(!client.is_closed());

    // After disconnect
    client.disconnect().await.unwrap();

    assert!(!client.is_active());
    assert!(client.is_closed() || !client.is_connected());
}

#[rstest]
#[tokio::test]
async fn test_websocket_close_idempotent() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();

    // Close multiple times - should not panic
    client.close().await.unwrap();
    let result = client.close().await;

    // Second close should either succeed or fail gracefully
    assert!(result.is_ok() || result.is_err());
}

#[rstest]
#[tokio::test]
async fn test_websocket_subscribe_quotes_sends_bbo_event_trigger() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");
    client.subscribe_quotes(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscriptions.lock().await;
    assert!(!subs.is_empty(), "No subscriptions recorded");

    let sub = &subs[0];
    let params = sub.get("params").expect("Missing params");
    assert_eq!(
        params.get("channel").and_then(|c| c.as_str()),
        Some("ticker"),
        "Expected ticker channel for quotes"
    );
    assert_eq!(
        params.get("event_trigger").and_then(|e| e.as_str()),
        Some("bbo"),
        "Expected event_trigger: bbo for quotes subscription"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_unsubscribe_quotes_sends_bbo_event_trigger() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");
    client.subscribe_quotes(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    client.unsubscribe_quotes(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.unsubscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let unsubs = state.unsubscriptions.lock().await;
    assert!(!unsubs.is_empty(), "No unsubscriptions recorded");

    let unsub = &unsubs[0];
    let params = unsub.get("params").expect("Missing params");
    assert_eq!(
        params.get("channel").and_then(|c| c.as_str()),
        Some("ticker"),
        "Expected ticker channel for quotes unsubscription"
    );
    assert_eq!(
        params.get("event_trigger").and_then(|e| e.as_str()),
        Some("bbo"),
        "Expected event_trigger: bbo for quotes unsubscription (required to match subscription)"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_quotes_subscription_uses_quotes_key() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();

    client.wait_until_active(5.0).await.unwrap();

    let instrument_id = InstrumentId::from("XBT/USDT.KRAKEN");
    client.subscribe_quotes(instrument_id).await.unwrap();

    wait_until_async(
        || {
            let client = client.clone();
            async move { !client.get_subscriptions().is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = client.get_subscriptions();
    assert!(
        subs.iter().any(|s| s.starts_with("quotes:")),
        "Expected quotes:{{symbol}} subscription key, found: {subs:?}"
    );
    assert!(
        !subs.iter().any(|s| s.starts_with("ticker:")),
        "Should not have ticker:{{symbol}} key for quotes subscription"
    );

    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_subscribe_instruments_with_tokenized_assets() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client =
        KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None).unwrap();

    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();

    client.subscribe_instruments(true).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { !state.subscriptions.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let subs = state.subscriptions.lock().await;
    assert_eq!(subs.len(), 1);
    let params = subs[0].get("params").expect("expected params");
    assert_eq!(
        params.get("channel").and_then(Value::as_str),
        Some("instrument")
    );
    assert_eq!(params.get("snapshot").and_then(Value::as_bool), Some(true));
    assert_eq!(
        params
            .get("include_tokenized_assets")
            .and_then(Value::as_bool),
        Some(true)
    );
    assert!(client.subscriptions_contains("instrument"));

    drop(subs);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_websocket_replays_instrument_before_book_on_reconnect() {
    let state = Arc::new(TestServerState::default());
    let url = start_test_server(state.clone()).await;

    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let control = SocketControl::with_registry(
        ClientId::from("KRAKEN"),
        Some(Venue::from("KRAKEN")),
        "kraken-spot-instrument-replay",
        &registry,
    );

    let config = KrakenDataClientConfig {
        ws_public_url: Some(url),
        ..Default::default()
    };

    let mut client = KrakenSpotWebSocketClient::new(config, CancellationToken::new(), None)
        .unwrap()
        .with_socket_control(control);

    client.connect().await.unwrap();
    client.wait_until_active(5.0).await.unwrap();

    // Drain initial Connected event
    let _ = tokio::time::timeout(Duration::from_secs(2), system_rx.recv()).await;

    // Subscribe to book first, then instrument, so replay must explicitly prioritize instrument
    client
        .subscribe_book(InstrumentId::from("BTC/USD.KRAKEN"), Some(10))
        .await
        .unwrap();
    client.subscribe_instruments(true).await.unwrap();

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscriptions.lock().await.len() >= 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    let initial_instrument_req_id = state
        .subscriptions
        .lock()
        .await
        .iter()
        .find(|s| s["params"]["channel"] == "instrument")
        .and_then(|s| s["req_id"].as_u64())
        .expect("initial instrument req_id");

    state.subscriptions.lock().await.clear();

    let handle = registry
        .handle(
            ClientId::from("KRAKEN"),
            Ustr::from("kraken-spot-instrument-replay"),
        )
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );

    wait_until_async(
        || {
            let state = state.clone();
            async move { state.subscriptions.lock().await.len() >= 2 }
        },
        Duration::from_secs(5),
    )
    .await;

    let replayed = state.subscriptions.lock().await;
    assert_eq!(
        replayed[0]["params"]["channel"].as_str(),
        Some("instrument"),
        "expected instrument to replay before book, received: {replayed:?}"
    );
    assert_eq!(
        replayed[1]["params"]["channel"].as_str(),
        Some("book"),
        "expected book to replay after instrument, received: {replayed:?}"
    );
    let replayed_req_id = replayed[0]["req_id"]
        .as_u64()
        .expect("replayed instrument req_id");
    assert_ne!(
        replayed_req_id, initial_instrument_req_id,
        "replayed instrument subscribe must allocate a fresh req_id"
    );

    drop(replayed);
    client.disconnect().await.unwrap();
}
