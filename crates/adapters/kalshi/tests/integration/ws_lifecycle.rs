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

use std::{collections::BTreeMap, time::Duration};

use futures_util::{SinkExt, StreamExt, poll};
use nautilus_common::live::dst::{task, time};
use nautilus_core::time::get_atomic_clock_realtime;
use nautilus_kalshi::{
    config::KalshiDataClientConfig,
    websocket::{
        client::{KalshiWebSocketClient, KalshiWsEvent},
        messages::{
            KalshiChannel, KalshiDataMessage, KalshiSubscription, KalshiUpdateAction,
            KalshiUpdated, KalshiWsMessage,
        },
        parse::decode_frame,
    },
};
use nautilus_network::dst::net::{TcpListener, TcpStream};
use rstest::rstest;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_tungstenite::{
    WebSocketStream, accept_async, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server,
        protocol::{CloseFrame, frame::coding::CloseCode},
    },
};

use super::{
    http::{assert_auth_request, assert_no_connection, bind_peer, read_headers},
    keys,
};

fn frame(name: &str) -> String {
    let frames: BTreeMap<String, String> =
        serde_json::from_str(include_str!("../../test_data/websocket.json")).unwrap();
    frames[name].clone()
}

fn replayed_data() -> KalshiWsMessage {
    let wire: serde_json::Value = serde_json::from_str(&frame("replayed_data")).unwrap();
    KalshiWsMessage::OrderbookDelta(KalshiDataMessage {
        id: None,
        sid: 21,
        seq: Some(1),
        sending_ts_ms: Some(1_570_000_000_789),
        msg: wire["msg"].clone(),
    })
}

fn book() -> KalshiSubscription {
    KalshiSubscription {
        channel: KalshiChannel::OrderbookDelta,
        market_tickers: vec!["MARKET-A".into()],
    }
}

fn config(address: std::net::SocketAddr) -> KalshiDataClientConfig {
    KalshiDataClientConfig {
        api_key_id: Some("auth-test-id".into()),
        private_key: Some(keys::rsa_pkcs8().into()),
        base_url_ws: Some(format!("ws://{address}/custom/ws/v3").into()),
        ws_timeout_secs: 2,
        ..Default::default()
    }
}

async fn receive(ws_client: &mut WebSocketStream<TcpStream>) -> Message {
    time::timeout(Duration::from_secs(5), ws_client.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap()
}

async fn expect_command(ws_client: &mut WebSocketStream<TcpStream>, name: &str) {
    assert_eq!(receive(ws_client).await, Message::text(frame(name)));
}

async fn expect_command_at_id(ws_client: &mut WebSocketStream<TcpStream>, name: &str, id: u64) {
    let Message::Text(actual) = receive(ws_client).await else {
        panic!("Expected text command");
    };

    let actual: serde_json::Value = serde_json::from_str(&actual).unwrap();
    let expected: serde_json::Value = serde_json::from_str(&frame_at_id(name, id)).unwrap();
    assert_eq!(actual, expected);
}

async fn send_frame(ws_client: &mut WebSocketStream<TcpStream>, name: &str) {
    ws_client.send(Message::text(frame(name))).await.unwrap();
}

async fn send_frame_at_id(ws_client: &mut WebSocketStream<TcpStream>, name: &str, id: u64) {
    ws_client
        .send(Message::text(frame_at_id(name, id)))
        .await
        .unwrap();
}

async fn event(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
) -> KalshiWsEvent {
    time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .unwrap()
        .unwrap()
}

async fn until_ready(
    receiver: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
    generation: u64,
) {
    loop {
        if matches!(event(receiver).await, KalshiWsEvent::Ready { generation: current } if current == generation)
        {
            return;
        }
    }
}

async fn connect_book_peer(
    client: &KalshiWebSocketClient,
    listener: &TcpListener,
    acknowledgment: &str,
) -> WebSocketStream<TcpStream> {
    let (connected, socket) = tokio::join!(client.connect(), async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        expect_command_at_id(&mut socket, "book_subscribe", 1).await;
        send_frame_at_id(&mut socket, acknowledgment, 1).await;
        socket
    });
    connected.unwrap();
    socket
}

async fn expect_heartbeat_pong(socket: &mut WebSocketStream<TcpStream>) {
    let payload = b"heartbeat".to_vec();
    socket
        .send(Message::Ping(payload.clone().into()))
        .await
        .unwrap();
    assert_eq!(receive(socket).await, Message::Pong(payload.into()));
}

async fn elapse_until(deadline: time::Instant) {
    tokio::time::pause();
    time::sleep_until(deadline).await;
    tokio::time::resume();
}

#[rstest]
#[case::control_only(true)]
#[case::data_only(false)]
#[tokio::test]
async fn inbound_frames_keep_websocket_active(#[case] send_ping: bool) {
    time::timeout(Duration::from_secs(50), async {
        let (listener, address) = bind_peer(0).await;
        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();
        let mut socket = connect_book_peer(&client, &listener, "book_subscribed").await;
        until_ready(&mut events, 0).await;

        let start = time::Instant::now();

        for cycle in 1..=4 {
            elapse_until(start + Duration::from_secs(10 * cycle)).await;
            assert!(client.is_active());

            if send_ping {
                expect_heartbeat_pong(&mut socket).await;
            } else {
                let wire = frame_at_sequence("valid_data", cycle);
                let message = decode_frame(wire.as_bytes()).unwrap();
                socket.send(Message::text(wire)).await.unwrap();
                assert_eq!(
                    event(&mut events).await,
                    KalshiWsEvent::Message {
                        generation: 0,
                        message,
                    }
                );
            }

            assert!(client.is_active());
        }

        client.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn replacement_delivers_after_original_receive_deadline() {
    time::timeout(Duration::from_secs(45), async {
        let (listener, address) = bind_peer(0).await;
        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();
        let original = connect_book_peer(&client, &listener, "book_subscribed").await;
        until_ready(&mut events, 0).await;

        let start = time::Instant::now();
        elapse_until(start + Duration::from_secs(10)).await;
        assert!(client.is_active());
        client.stop().await.unwrap();
        assert!(!client.is_active());
        drop(original);

        let mut replacement = connect_book_peer(&client, &listener, "book_resubscribed_3").await;
        until_ready(&mut events, 1).await;
        assert!(time::Instant::now() < start + Duration::from_secs(30));

        for seconds in [20, 30] {
            elapse_until(start + Duration::from_secs(seconds)).await;
            expect_heartbeat_pong(&mut replacement).await;
            assert!(client.is_active());
        }

        elapse_until(start + Duration::from_secs(31)).await;
        send_frame(&mut replacement, "replayed_data").await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Message {
                generation: 1,
                message: replayed_data(),
            }
        );
        assert!(client.is_active());
        client.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn initialization_authentication_control_and_duplicate_references() {
    time::timeout(Duration::from_secs(10), async {
        let (listener, address) = bind_peer(18260).await;
        let (handshake_tx, handshake_rx) = tokio::sync::oneshot::channel();
        let (commands_tx, commands_rx) = tokio::sync::oneshot::channel();

        let peer = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut handshake_tx = Some(handshake_tx);

            #[allow(
                clippy::result_large_err,
                reason = "Tungstenite callback requires this error type"
            )]
            let callback = move |request: &server::Request, response: server::Response| {
                let raw = request
                    .headers()
                    .iter()
                    .map(|(name, value)| format!("{name}: {}\r\n", value.to_str().unwrap()))
                    .collect::<String>();
                assert_auth_request(&raw, "/custom/ws/v3", true);
                handshake_tx.take().unwrap().send(()).unwrap();
                Ok(response)
            };

            let mut ws_client = accept_hdr_async(stream, callback).await.unwrap();
            commands_rx.await.unwrap();
            expect_command(&mut ws_client, "book_subscribe").await;
            ws_client
                .send(Message::Ping(b"heartbeat".to_vec().into()))
                .await
                .unwrap();
            let frames = [receive(&mut ws_client).await, receive(&mut ws_client).await];
            assert!(frames.contains(&Message::Pong(b"heartbeat".to_vec().into())));
            assert!(frames.contains(&Message::text(frame("ticker_subscribe"))));
            send_frame(&mut ws_client, "book_subscribed").await;
            send_frame(&mut ws_client, "ticker_subscribed").await;
            assert_eq!(
                receive(&mut ws_client).await,
                Message::text(frame("book_unsubscribe_3"))
            );
            ws_client
                .send(Message::text(frame("book_unsubscribed_3")))
                .await
                .unwrap();
            let _ = ws_client.next().await;
        });

        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();
        client.subscribe(book()).unwrap();
        let connecting = client.clone();
        let connect = task::spawn(async move { connecting.connect().await });
        handshake_rx.await.unwrap();
        assert!(!client.is_active());
        client
            .subscribe(KalshiSubscription {
                channel: KalshiChannel::Ticker,
                market_tickers: vec!["MARKET-B".into()],
            })
            .unwrap();

        commands_tx.send(()).unwrap();
        connect.await.unwrap().unwrap();
        assert!(client.is_active());
        until_ready(&mut events, 0).await;
        client.unsubscribe(&book()).unwrap();
        assert!(client.is_active());
        client.unsubscribe(&book()).unwrap();

        loop {
            if let KalshiWsEvent::Message {
                message: KalshiWsMessage::Unsubscribed { sid: 11, .. },
                ..
            } = event(&mut events).await
            {
                break;
            }
        }

        client.stop().await.unwrap();
        client.stop().await.unwrap();
        client.reset().await.unwrap();
        client.dispose().await.unwrap();
        client.dispose().await.unwrap();
        assert!(!client.is_active());
        assert_eq!(
            client.subscribe(book()).unwrap_err().to_string(),
            "Kalshi WebSocket client is disposed"
        );
        assert_eq!(
            client.connect().await.unwrap_err().to_string(),
            "Kalshi WebSocket client is disposed"
        );
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn removal_while_subscribing_and_resubscribe_during_unsubscribe() {
    time::timeout(Duration::from_secs(10), async {
        let (listener, address) = bind_peer(18261).await;
        let (subscribing_tx, subscribing_rx) = tokio::sync::oneshot::channel();
        let (removed_tx, removed_rx) = tokio::sync::oneshot::channel();
        let (unsubscribing_tx, unsubscribing_rx) = tokio::sync::oneshot::channel();
        let (resubscribe_tx, resubscribe_rx) = tokio::sync::oneshot::channel();

        let peer = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            expect_command(&mut ws_client, "book_subscribe").await;
            send_frame(&mut ws_client, "wrong_channel").await;
            send_frame(&mut ws_client, "wrong_id").await;
            subscribing_tx.send(()).unwrap();
            removed_rx.await.unwrap();
            send_frame(&mut ws_client, "book_subscribed").await;
            expect_command(&mut ws_client, "book_unsubscribe_2").await;
            unsubscribing_tx.send(()).unwrap();
            resubscribe_rx.await.unwrap();
            send_frame(&mut ws_client, "unsubscribed_without_id").await;
            send_frame(&mut ws_client, "book_subscribed").await;
            expect_command(&mut ws_client, "book_resubscribe_3").await;
            send_frame(&mut ws_client, "book_resubscribed_3").await;
            send_frame(&mut ws_client, "replayed_data").await;
            let _ = ws_client.next().await;
        });

        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();
        let connecting = client.clone();
        let connect = task::spawn(async move { connecting.connect().await });
        subscribing_rx.await.unwrap();
        client.unsubscribe(&book()).unwrap();
        removed_tx.send(()).unwrap();
        unsubscribing_rx.await.unwrap();
        assert!(!client.is_active());
        client.subscribe(book()).unwrap();
        resubscribe_tx.send(()).unwrap();
        connect.await.unwrap().unwrap();
        until_ready(&mut events, 0).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Message {
                generation: 0,
                message: replayed_data()
            }
        );
        client.stop().await.unwrap();
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn updates_correlate_sid_filter_snapshot_and_malformed_recovery() {
    time::timeout(Duration::from_secs(10), async {
        let (listener, address) = bind_peer(18262).await;
        let peer = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            expect_command(&mut ws_client, "book_subscribe").await;
            send_frame(&mut ws_client, "book_subscribed").await;
            expect_command(&mut ws_client, "add_market").await;
            send_frame(&mut ws_client, "stale_terminal_id").await;
            send_frame(&mut ws_client, "stale_terminal_sid").await;
            send_frame(&mut ws_client, "mismatched_terminal_sid").await;
            send_frame(&mut ws_client, "wrong_update_sid").await;
            ws_client
                .send(Message::text(frame_at_sequence("wrong_update_markets", 1)))
                .await
                .unwrap();
            send_frame(&mut ws_client, "added_market").await;
            expect_command(&mut ws_client, "delete_market").await;
            send_frame(&mut ws_client, "deleted_market").await;
            expect_command(&mut ws_client, "snapshot").await;
            send_frame(&mut ws_client, "malformed").await;
            send_frame(&mut ws_client, "stale_data").await;
            send_frame(&mut ws_client, "snapshot_ok").await;
            send_frame(&mut ws_client, "snapshot_wrong_id").await;
            send_frame(&mut ws_client, "snapshot_wrong_sid").await;
            ws_client
                .send(Message::text(frame_at_sequence("snapshot_wrong_market", 6)))
                .await
                .unwrap();
            ws_client
                .send(Message::text(frame_at_sequence("snapshot_data", 7)))
                .await
                .unwrap();
            expect_command(&mut ws_client, "add_after_snapshot").await;
            send_frame(&mut ws_client, "added_after_snapshot").await;
            let _ = ws_client.next().await;
        });

        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();
        client.connect().await.unwrap();
        until_ready(&mut events, 0).await;
        client
            .update_subscription(
                &book(),
                KalshiUpdateAction::AddMarkets,
                vec!["MARKET-C".into()],
            )
            .unwrap();
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Message {
                generation: 0,
                message: KalshiWsMessage::Ok {
                    id: Some(2),
                    sid: Some(11),
                    seq: Some(2),
                    sending_ts_ms: Some(1_570_000_000_321),
                    msg: Some(KalshiUpdated {
                        market_tickers: vec!["MARKET-A".into(), "MARKET-C".into()],
                    }),
                },
            }
        );
        until_ready(&mut events, 0).await;
        client
            .update_subscription(
                &book(),
                KalshiUpdateAction::DeleteMarkets,
                vec!["MARKET-A".into()],
            )
            .unwrap();
        until_ready(&mut events, 0).await;
        client
            .update_subscription(
                &book(),
                KalshiUpdateAction::GetSnapshot,
                vec!["MARKET-C".into()],
            )
            .unwrap();

        loop {
            match event(&mut events).await {
                KalshiWsEvent::Message {
                    generation,
                    message,
                } if message
                    == decode_frame(frame_at_sequence("snapshot_data", 7).as_bytes()).unwrap() =>
                {
                    assert_eq!(generation, 0);
                    break;
                }
                KalshiWsEvent::Error { message, .. } => {
                    assert_eq!(message, "Malformed Kalshi WebSocket frame");
                }
                KalshiWsEvent::Message {
                    message: KalshiWsMessage::Ok { .. },
                    ..
                } => {}
                other => panic!("unexpected event: {other:?}"),
            }
        }

        client
            .update_subscription(
                &book(),
                KalshiUpdateAction::AddMarkets,
                vec!["MARKET-A".into()],
            )
            .unwrap();
        until_ready(&mut events, 0).await;
        client.stop().await.unwrap();
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

fn frame_at_id(name: &str, id: u64) -> String {
    let mut value: serde_json::Value = serde_json::from_str(&frame(name)).unwrap();
    value["id"] = id.into();
    value.to_string()
}

fn frame_at_sequence(name: &str, sequence: u64) -> String {
    let mut value: serde_json::Value = serde_json::from_str(&frame(name)).unwrap();
    value["seq"] = sequence.into();
    value.to_string()
}

#[rstest]
#[case("overflow", true)]
#[case("channel_error", true)]
#[case("overflow", false)]
#[tokio::test]
async fn reconnect_replays_active_and_pending_except_removed_intent(
    #[case] error: &str,
    #[case] remove_pending: bool,
) {
    time::timeout(Duration::from_secs(12), async {
        let (listener, address) = bind_peer(18263).await;
        let code = if error == "overflow" { 25 } else { 10 };
        let error = error.to_owned();
        let (pending_tx, pending_rx) = tokio::sync::oneshot::channel();
        let (removed_tx, removed_rx) = tokio::sync::oneshot::channel();

        let peer = task::spawn(async move {
            let mut timestamps = Vec::new();
            let mut pending_tx = Some(pending_tx);
            let mut removed_rx = Some(removed_rx);
            let mut original = None;

            for attempt in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();

                #[allow(
                    clippy::result_large_err,
                    reason = "Tungstenite callback requires this error type"
                )]
                let callback = |request: &server::Request, response: server::Response| {
                    let raw = request
                        .headers()
                        .iter()
                        .map(|(name, value)| format!("{name}: {}\r\n", value.to_str().unwrap()))
                        .collect::<String>();
                    timestamps.push(assert_auth_request(&raw, "/custom/ws/v3", true));
                    Ok(response)
                };

                let mut ws_client = accept_hdr_async(stream, callback).await.unwrap();
                if attempt == 0 {
                    expect_command(&mut ws_client, "book_subscribe").await;
                    send_frame(&mut ws_client, "book_subscribed").await;
                    expect_command(&mut ws_client, "ticker_subscribe").await;
                    pending_tx.take().unwrap().send(()).unwrap();
                    removed_rx.take().unwrap().await.unwrap();

                    while nautilus_core::time::get_atomic_clock_realtime().get_time_ms()
                        <= timestamps[0]
                    {
                        task::yield_now().await;
                    }

                    send_frame(&mut ws_client, &error).await;
                    original = Some(ws_client);
                } else {
                    expect_command_at_id(&mut ws_client, "replayed_book_3", 3).await;
                    drop(original.take());
                    send_frame(&mut ws_client, "wrong_id").await;
                    send_frame_at_id(&mut ws_client, "book_resubscribed_3", 3).await;
                    send_frame(&mut ws_client, "valid_data").await;
                    if !remove_pending {
                        expect_command_at_id(&mut ws_client, "ticker_replay", 4).await;
                        send_frame_at_id(&mut ws_client, "ticker_replayed", 4).await;
                    }

                    send_frame(&mut ws_client, "replayed_data").await;
                    let _ = ws_client.next().await;
                }
            }

            assert!(timestamps[1] > timestamps[0]);
        });

        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();

        let ticker = KalshiSubscription {
            channel: KalshiChannel::Ticker,
            market_tickers: vec!["MARKET-B".into()],
        };

        client.subscribe(ticker.clone()).unwrap();
        let connecting = client.clone();
        let connect = task::spawn(async move { connecting.connect().await });
        pending_rx.await.unwrap();
        expect_decoded(&mut events, 0, &frame("book_subscribed")).await;

        if remove_pending {
            client.unsubscribe(&ticker).unwrap();
        }

        removed_tx.send(()).unwrap();
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Error {
                generation: 0,
                message: format!("Kalshi WebSocket protocol error {code}"),
            }
        );
        connect.await.unwrap().unwrap();
        until_ready(&mut events, 1).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Message {
                generation: 1,
                message: replayed_data()
            }
        );
        client.stop().await.unwrap();
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case(26)]
#[case(27)]
#[tokio::test]
async fn rejected_subscribe_retains_intent_without_immediate_retry(#[case] code: u32) {
    time::timeout(Duration::from_secs(10), async {
        let (listener, address) = bind_peer(18264).await;
        let (rejected_tx, rejected_rx) = tokio::sync::oneshot::channel();
        let (checked_tx, checked_rx) = tokio::sync::oneshot::channel();

        let peer = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            expect_command(&mut ws_client, "book_subscribe").await;
            send_frame(&mut ws_client, &format!("limit_{code}")).await;
            assert_no_connection(&listener, address, async {
                tokio::select! {
                    biased;
                    () = async {
                        while let Some(Ok(message)) = ws_client.next().await {
                            assert!(!message.is_text(), "unexpected subscription retry");
                        }
                        std::future::pending::<()>().await;
                    } => {},
                    result = rejected_rx => result.unwrap(),
                }
            })
            .await;
            checked_tx.send(()).unwrap();
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            expect_command_at_id(&mut ws_client, "replay_after_rejection", 1).await;
            send_frame_at_id(&mut ws_client, "ack_after_rejection", 1).await;
            send_frame(&mut ws_client, "replayed_data").await;
            let _ = ws_client.next().await;
        });

        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();
        let connecting = client.clone();
        let connect = task::spawn(async move { connecting.connect().await });
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Error {
                generation: 0,
                message: format!("Kalshi WebSocket protocol error {code}")
            }
        );
        assert!(!client.is_active());
        let error = connect.await.unwrap().unwrap_err();
        assert_eq!(
            error.to_string(),
            "Kalshi WebSocket subscription restoration timed out"
        );
        rejected_tx.send(()).unwrap();
        checked_rx.await.unwrap();
        client.connect().await.unwrap();
        until_ready(&mut events, 1).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Message {
                generation: 1,
                message: replayed_data()
            }
        );
        client.stop().await.unwrap();
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn update_timeout_recovers_despite_continuous_frames() {
    time::timeout(Duration::from_secs(10), async {
        let (listener, address) = bind_peer(18265).await;
        let peer = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            expect_command(&mut ws_client, "book_subscribe").await;
            send_frame(&mut ws_client, "book_subscribed").await;
            expect_command(&mut ws_client, "add_market").await;
            let data = frame("valid_data");
            let traffic = task::spawn(async move {
                while ws_client.send(Message::text(data.clone())).await.is_ok() {
                    task::yield_now().await;
                }
            });

            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            traffic.abort();
            let _ = traffic.await;
            expect_command_at_id(&mut ws_client, "replay_updated_filter", 3).await;
            send_frame_at_id(&mut ws_client, "book_resubscribed_3", 3).await;
            let _ = ws_client.next().await;
        });

        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();
        client.connect().await.unwrap();
        until_ready(&mut events, 0).await;
        client
            .update_subscription(
                &book(),
                KalshiUpdateAction::AddMarkets,
                vec!["MARKET-C".into()],
            )
            .unwrap();

        loop {
            if let KalshiWsEvent::Error {
                generation,
                message,
            } = event(&mut events).await
            {
                assert_eq!(generation, 0);
                assert_eq!(
                    message,
                    "Kalshi WebSocket command acknowledgement timed out"
                );
                break;
            }
        }

        until_ready(&mut events, 1).await;
        assert!(client.is_active());
        client.stop().await.unwrap();
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reset_clears_references_and_consumer_close_stops_transport() {
    time::timeout(Duration::from_secs(10), async {
        let (listener, address) = bind_peer(18266).await;

        let peer = task::spawn(async move {
            for attempt in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut ws_client = accept_async(stream).await.unwrap();
                expect_command(&mut ws_client, "book_subscribe").await;
                send_frame(&mut ws_client, "book_subscribed").await;
                if attempt == 1 {
                    expect_command(&mut ws_client, "book_unsubscribe_2").await;
                    send_frame(&mut ws_client, "book_unsubscribed_2").await;
                }

                assert!(matches!(
                    ws_client.next().await,
                    None | Some(Err(_) | Ok(Message::Close(_)))
                ));
            }
        });

        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();
        client.subscribe(book()).unwrap();
        client.connect().await.unwrap();
        client.reset().await.unwrap();

        while events.try_recv().is_ok() {}
        client.connect().await.unwrap();
        until_ready(&mut events, 1).await;
        client.subscribe(book()).unwrap();
        until_ready(&mut events, 1).await;
        client.unsubscribe(&book()).unwrap();

        loop {
            if matches!(
                event(&mut events).await,
                KalshiWsEvent::Message {
                    message: KalshiWsMessage::Unsubscribed { sid: 11, .. },
                    ..
                }
            ) {
                break;
            }
        }

        drop(events);
        peer.await.unwrap();
        client.stop().await.unwrap();
        client.dispose().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case(KalshiChannel::OrderbookDelta, vec![], "order books require market tickers")]
#[case(KalshiChannel::Ticker, vec![String::new()], "market tickers must not be empty")]
#[case(KalshiChannel::Ticker, vec!["A".into(),"A".into()], "duplicate market ticker")]
#[case(KalshiChannel::MarketLifecycleV2, vec!["A".into()], "channel does not support market filters")]
fn invalid_subscription_arguments_are_rejected(
    #[case] channel: KalshiChannel,
    #[case] market_tickers: Vec<String>,
    #[case] expected: &str,
) {
    let (client, _) = KalshiWebSocketClient::new(KalshiDataClientConfig::default()).unwrap();

    let subscription = KalshiSubscription {
        channel,
        market_tickers,
    };

    assert_eq!(
        client.subscribe(subscription).unwrap_err().to_string(),
        expected
    );
}

#[rstest]
fn positions_accept_documented_market_filters() {
    let (client, _receiver) =
        KalshiWebSocketClient::new(KalshiDataClientConfig::default()).unwrap();

    let subscription = KalshiSubscription {
        channel: KalshiChannel::MarketPositions,
        market_tickers: vec!["MARKET-A".into()],
    };

    assert_eq!(
        client.subscribe(subscription).map_err(|e| e.to_string()),
        Ok(())
    );
}

#[tokio::test]
async fn ticker_updates_request_snapshots_only_for_added_markets() {
    time::timeout(Duration::from_secs(10), async {
        let (listener, address) = bind_peer(18270).await;
        let peer = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            expect_command(&mut ws_client, "ticker_subscribe_1").await;
            send_frame(&mut ws_client, "ticker_subscribed_1").await;
            expect_command(&mut ws_client, "ticker_add").await;
            send_frame(&mut ws_client, "ticker_added").await;
            expect_command(&mut ws_client, "ticker_delete").await;
            send_frame(&mut ws_client, "ticker_deleted").await;
            let _ = ws_client.next().await;
        });

        let original = KalshiSubscription {
            channel: KalshiChannel::Ticker,
            market_tickers: vec!["MARKET-B".into()],
        };

        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(original.clone()).unwrap();
        client.connect().await.unwrap();
        until_ready(&mut events, 0).await;
        client
            .update_subscription(
                &original,
                KalshiUpdateAction::AddMarkets,
                vec!["MARKET-C".into()],
            )
            .unwrap();
        until_ready(&mut events, 0).await;
        client
            .update_subscription(
                &original,
                KalshiUpdateAction::DeleteMarkets,
                vec!["MARKET-B".into()],
            )
            .unwrap();
        until_ready(&mut events, 0).await;
        client.stop().await.unwrap();
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn lifecycle_event_fee_updates_require_subscription_ownership() {
    time::timeout(Duration::from_secs(10), async {
        let (listener, address) = bind_peer(18271).await;
        let peer = task::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws_client = accept_async(stream).await.unwrap();
            expect_command(&mut ws_client, "lifecycle_subscribe").await;
            send_frame(&mut ws_client, "lifecycle_subscribed").await;
            send_frame(&mut ws_client, "event_fee_wrong_sid").await;
            send_frame(&mut ws_client, "event_fee_update").await;
            let _ = ws_client.next().await;
        });

        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client
            .subscribe(KalshiSubscription {
                channel: KalshiChannel::MarketLifecycleV2,
                market_tickers: vec![],
            })
            .unwrap();

        client.connect().await.unwrap();
        until_ready(&mut events, 0).await;
        let expected_msg = serde_json::from_str::<serde_json::Value>(&frame("event_fee_update"))
            .unwrap()["msg"]
            .clone();
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Message {
                generation: 0,
                message: KalshiWsMessage::EventFeeUpdate(KalshiDataMessage {
                    id: None,
                    sid: 31,
                    seq: Some(17),
                    sending_ts_ms: Some(1_570_000_000_654),
                    msg: expected_msg,
                }),
            }
        );
        client.stop().await.unwrap();
        peer.await.unwrap();
    })
    .await
    .unwrap();
}

const MANAGED_PATH: &str = "/custom/ws/v3";
const ACCESS_HEADERS: [&str; 3] = [
    "KALSHI-ACCESS-KEY",
    "KALSHI-ACCESS-TIMESTAMP",
    "KALSHI-ACCESS-SIGNATURE",
];

struct SignedUpgrade {
    timestamp: u64,
    signature: String,
}

impl SignedUpgrade {
    fn inspect(raw: &str, rsa: bool) -> Self {
        let received = get_atomic_clock_realtime().get_time_ms();
        let timestamp = assert_auth_request(raw, MANAGED_PATH, rsa);
        assert!(timestamp <= received);
        assert!(received - timestamp < 30_000);
        let signature = raw
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(": ")?;
                name.eq_ignore_ascii_case(ACCESS_HEADERS[2])
                    .then(|| value.to_owned())
            })
            .unwrap();
        Self {
            timestamp,
            signature,
        }
    }

    async fn after_timestamp(&self) -> u64 {
        let clock = get_atomic_clock_realtime();
        loop {
            let now = clock.get_time_ms();
            if now > self.timestamp {
                return now;
            }
            task::yield_now().await;
        }
    }

    fn check_fresh(&self, previous: &Self, earliest: u64) {
        assert!(self.timestamp >= earliest);
        assert!(self.signature != previous.signature);
    }
}

async fn accept_signed(
    stream: TcpStream,
    rsa: bool,
) -> (WebSocketStream<TcpStream>, SignedUpgrade) {
    let mut signed = None;

    #[allow(
        clippy::result_large_err,
        reason = "Tungstenite callback requires this error type"
    )]
    let callback = |request: &server::Request, response: server::Response| {
        assert_eq!(request.method().as_str(), "GET");
        assert_eq!(
            request.uri().path_and_query().unwrap().as_str(),
            MANAGED_PATH
        );

        for name in ACCESS_HEADERS {
            assert_eq!(request.headers().get_all(name).iter().count(), 1);
        }
        let raw = request
            .headers()
            .iter()
            .map(|(name, value)| format!("{name}: {}\r\n", value.to_str().unwrap()))
            .collect::<String>();
        signed = Some(SignedUpgrade::inspect(&raw, rsa));
        Ok(response)
    };

    let socket = accept_hdr_async(stream, callback).await.unwrap();
    (socket, signed.unwrap())
}

fn assert_raw_upgrade(raw: &str, rsa: bool) -> SignedUpgrade {
    assert_eq!(raw.lines().next(), Some("GET /custom/ws/v3 HTTP/1.1"));

    for name in ACCESS_HEADERS {
        assert_eq!(
            raw.lines()
                .filter_map(|line| line.split_once(": "))
                .filter(|(key, _)| key.eq_ignore_ascii_case(name))
                .count(),
            1
        );
    }
    SignedUpgrade::inspect(raw, rsa)
}

async fn expect_decoded(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
    generation: u64,
    wire: &str,
) {
    assert_eq!(
        event(events).await,
        KalshiWsEvent::Message {
            generation,
            message: decode_frame(wire.as_bytes()).unwrap(),
        }
    );
}

async fn confirm_subscription(
    socket: &mut WebSocketStream<TcpStream>,
    events: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
    generation: u64,
    channel: &str,
    id: u64,
    sid: u64,
) {
    let ack = serde_json::json!({
        "type": "subscribed", "id": id, "msg": {"channel": channel, "sid": sid}
    })
    .to_string();
    socket.send(Message::text(ack.clone())).await.unwrap();
    expect_decoded(events, generation, &ack).await;
}

fn subscribe_rejection(code: u32, id: u64) -> String {
    if code == 18 {
        let mut wire: serde_json::Value =
            serde_json::from_str(&frame_at_id("limit_27", id)).unwrap();
        wire["msg"]["code"] = 18.into();
        wire["msg"]["msg"] = "Command timeout".into();
        wire.to_string()
    } else {
        frame_at_id(&format!("limit_{code}"), id)
    }
}

async fn expect_rejection(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<KalshiWsEvent>,
    generation: u64,
    code: u32,
    wire: &str,
) {
    assert_eq!(
        event(events).await,
        KalshiWsEvent::Error {
            generation,
            message: format!("Kalshi WebSocket protocol error {code}"),
        }
    );
    expect_decoded(events, generation, wire).await;
}

#[rstest]
#[case::rate_limited(27)]
#[case::command_timeout(18)]
#[tokio::test]
async fn managed_reconnect_retries_transient_replay_under_backoff(#[case] code: u32) {
    let mut waiting_after_rejection = None;
    time::timeout(Duration::from_secs(8), async {
        let (listener, address) = bind_peer(0).await;
        let (client, mut events) = KalshiWebSocketClient::new(KalshiDataClientConfig {
            ws_timeout_secs: 15,
            ..config(address)
        })
        .unwrap();
        let book = book();
        client.subscribe(book.clone()).unwrap();
        let initial = connect_book_peer(&client, &listener, "book_subscribed").await;
        expect_decoded(&mut events, 0, &frame("book_subscribed")).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 0 }
        );
        assert!(client.is_active());
        drop(initial);

        let (mut replacement, _) = listener.accept().await.unwrap();
        for generation in 1..=2 {
            let mut socket = accept_async(replacement).await.unwrap();
            let id = generation + 1;
            expect_command_at_id(&mut socket, "book_subscribe", id).await;
            expect_heartbeat_pong(&mut socket).await;

            if code == 18 && generation == 2 {
                client
                    .update_subscription(
                        &book,
                        KalshiUpdateAction::AddMarkets,
                        vec!["MARKET-C".into()],
                    )
                    .unwrap();
            }

            let wire = subscribe_rejection(code, id);
            let rejected_at = (generation == 2).then(time::Instant::now);
            socket.send(Message::text(wire.clone())).await.unwrap();
            expect_rejection(&mut events, generation, code, &wire).await;
            assert!(!client.is_active());
            assert!(events.try_recv().is_err());

            waiting_after_rejection = Some(generation);
            replacement = tokio::select! {
                biased;
                () = async {
                    while let Some(Ok(message)) = socket.next().await {
                        assert!(!message.is_text(), "unexpected command on rejecting socket");
                    }
                    std::future::pending::<()>().await;
                } => unreachable!(),
                accepted = listener.accept() => accepted.unwrap().0,
            };
            waiting_after_rejection = None;

            if let Some(rejected_at) = rejected_at {
                assert!(rejected_at.elapsed() >= Duration::from_millis(250));
            }
        }

        let mut socket = accept_async(replacement).await.unwrap();
        let subscribe = if code == 18 {
            "replay_updated_filter"
        } else {
            "book_subscribe"
        };
        expect_command_at_id(&mut socket, subscribe, 4).await;
        assert!(!client.is_active());
        assert!(events.try_recv().is_err());
        confirm_subscription(&mut socket, &mut events, 3, "orderbook_delta", 4, 21).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 3 }
        );
        assert!(client.is_active());
        send_frame(&mut socket, "replayed_data").await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Message {
                generation: 3,
                message: replayed_data(),
            }
        );
        client.stop().await.unwrap();
    })
    .await
    .unwrap_or_else(|_| {
        if let Some(generation) = waiting_after_rejection {
            panic!("no replacement after code {code} rejected generation {generation} replay");
        }
        panic!("managed replay test timed out for code {code}");
    });
}

#[rstest]
#[case::market_limit(26)]
#[case::removed_demand(18)]
#[tokio::test]
async fn managed_replay_skips_recovery_for_market_limit_or_removed_demand(#[case] code: u32) {
    time::timeout(Duration::from_secs(8), async {
        let (listener, address) = bind_peer(0).await;
        let (client, mut events) = KalshiWebSocketClient::new(KalshiDataClientConfig {
            ws_timeout_secs: 15,
            ..config(address)
        })
        .unwrap();
        let book = book();
        client.subscribe(book.clone()).unwrap();
        let initial = connect_book_peer(&client, &listener, "book_subscribed").await;
        expect_decoded(&mut events, 0, &frame("book_subscribed")).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 0 }
        );
        assert!(client.is_active());
        drop(initial);

        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        expect_command_at_id(&mut socket, "book_subscribe", 2).await;
        assert_no_connection(&listener, address, async {
            if code == 18 {
                client.unsubscribe(&book).unwrap();
            }

            let wire = subscribe_rejection(code, 2);
            socket.send(Message::text(wire.clone())).await.unwrap();
            expect_rejection(&mut events, 1, code, &wire).await;
            if code == 26 {
                assert!(!client.is_active());
                expect_heartbeat_pong(&mut socket).await;
                client.unsubscribe(&book).unwrap();
            }

            assert_eq!(
                event(&mut events).await,
                KalshiWsEvent::Ready { generation: 1 }
            );
            assert!(client.is_active());
        })
        .await;
        assert_no_connection(&listener, address, async {
            client.stop().await.unwrap();
        })
        .await;
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn ticker_timeout_reconnects_only_for_automatic_replay() {
    time::timeout(Duration::from_secs(8), async {
        let (listener, address) = bind_peer(0).await;
        let (client, mut events) = KalshiWebSocketClient::new(KalshiDataClientConfig {
            ws_timeout_secs: 15,
            ..config(address)
        })
        .unwrap();
        client.subscribe(book()).unwrap();
        let initial = connect_book_peer(&client, &listener, "book_subscribed").await;
        expect_decoded(&mut events, 0, &frame("book_subscribed")).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 0 }
        );
        assert!(client.is_active());
        drop(initial);

        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        expect_command_at_id(&mut socket, "book_subscribe", 2).await;
        confirm_subscription(&mut socket, &mut events, 1, "orderbook_delta", 2, 21).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 1 }
        );
        assert!(client.is_active());

        client
            .subscribe(KalshiSubscription {
                channel: KalshiChannel::Ticker,
                market_tickers: vec!["MARKET-B".into()],
            })
            .unwrap();
        expect_command_at_id(&mut socket, "ticker_subscribe", 3).await;
        let wire = subscribe_rejection(18, 3);
        socket.send(Message::text(wire.clone())).await.unwrap();
        expect_decoded(&mut events, 1, &wire).await;
        send_frame(&mut socket, "replayed_data").await;
        expect_decoded(&mut events, 1, &frame("replayed_data")).await;
        drop(socket);

        let (stream, _) = listener.accept().await.unwrap();
        let mut rejecting = accept_async(stream).await.unwrap();
        expect_command_at_id(&mut rejecting, "book_subscribe", 4).await;
        expect_command_at_id(&mut rejecting, "ticker_subscribe", 5).await;
        confirm_subscription(&mut rejecting, &mut events, 2, "orderbook_delta", 4, 31).await;
        let wire = subscribe_rejection(18, 5);
        rejecting.send(Message::text(wire.clone())).await.unwrap();
        expect_rejection(&mut events, 2, 18, &wire).await;
        assert!(!client.is_active());

        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        expect_command_at_id(&mut socket, "book_subscribe", 6).await;
        expect_command_at_id(&mut socket, "ticker_subscribe", 7).await;
        confirm_subscription(&mut socket, &mut events, 3, "orderbook_delta", 6, 41).await;
        assert!(!client.is_active());
        assert!(events.try_recv().is_err());
        confirm_subscription(&mut socket, &mut events, 3, "ticker", 7, 42).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 3 }
        );
        assert!(client.is_active());
        client.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case::rsa(&keys::rsa_pkcs8(), true)]
#[case::ed25519(&keys::ed25519_pkcs8(), false)]
#[tokio::test]
async fn managed_reconnect_resigns_and_replays_retained_intent(
    #[case] pem: &str,
    #[case] rsa: bool,
) {
    time::timeout(Duration::from_secs(25), async {
        let (listener, address) = bind_peer(18267).await;
        let (client, mut events) = KalshiWebSocketClient::new(KalshiDataClientConfig {
            private_key: Some(pem.into()),
            base_url_ws: Some(format!("ws://{address}/custom/extra/../ws/v3").into()),
            ws_timeout_secs: 5,
            ..config(address)
        }).unwrap();
        let ticker = KalshiSubscription {
            channel: KalshiChannel::Ticker,
            market_tickers: vec!["MARKET-B".into()],
        };
        client.subscribe(book()).unwrap();
        client.subscribe(ticker.clone()).unwrap();
        let startup = client.clone();
        let connect = task::spawn(async move { startup.connect().await.unwrap() });
        let (stream, _) = listener.accept().await.unwrap();
        let (mut socket, mut signed) = accept_signed(stream, rsa).await;
        expect_command(&mut socket, "book_subscribe").await;
        expect_command(&mut socket, "ticker_subscribe").await;
        confirm_subscription(&mut socket, &mut events, 0, "orderbook_delta", 1, 11).await;
        confirm_subscription(&mut socket, &mut events, 0, "ticker", 2, 12).await;
        assert_eq!(event(&mut events).await, KalshiWsEvent::Ready { generation: 0 });
        connect.await.unwrap();
        let initial_data = frame_at_sequence("valid_data", 1);
        socket.send(Message::text(initial_data.clone())).await.unwrap();
        expect_decoded(&mut events, 0, &initial_data).await;

        for (generation, id, sid) in [(1, 3, 21), (2, 5, 31), (3, 6, 41)] {
            assert!(client.is_active());
            let mut earliest = signed.after_timestamp().await;

            if generation == 1 {
                socket.close(Some(CloseFrame { code: CloseCode::Normal, reason: "".into() }))
                    .await.unwrap();
            }
            drop(socket);

            if generation == 1 {
                let (mut rejected, _) = listener.accept().await.unwrap();
                let raw = read_headers(&mut rejected).await;
                let failed = assert_raw_upgrade(&raw, rsa);
                failed.check_fresh(&signed, earliest);
                earliest = failed.after_timestamp().await;
                rejected.write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ).await.unwrap();
                signed = failed;
            }

            let (stream, _) = listener.accept().await.unwrap();
            assert!(!client.is_active());
            assert!(events.try_recv().is_err());

            match generation {
                1 => client.update_subscription(
                    &book(), KalshiUpdateAction::AddMarkets, vec!["MARKET-C".into()],
                ).unwrap(),
                2 => client.unsubscribe(&ticker).unwrap(),
                _ => {},
            }

            let (replacement, next) = accept_signed(stream, rsa).await;
            socket = replacement;
            next.check_fresh(&signed, earliest);
            signed = next;
            expect_command_at_id(&mut socket, "replay_updated_filter", id).await;

            // A stale acknowledgment and data on the original SID must not be forwarded
            send_frame(&mut socket, "wrong_id").await;
            send_frame(&mut socket, "valid_data").await;
            if generation == 1 {
                expect_command_at_id(&mut socket, "ticker_replay", id + 1).await;
                confirm_subscription(&mut socket, &mut events, generation, "ticker", id + 1, 22).await;
            }
            expect_heartbeat_pong(&mut socket).await;
            assert!(!client.is_active());
            assert!(events.try_recv().is_err());
            confirm_subscription(&mut socket, &mut events, generation, "orderbook_delta", id, sid).await;
            assert_eq!(event(&mut events).await, KalshiWsEvent::Ready { generation });
            let mut data: serde_json::Value = serde_json::from_str(&frame("replayed_data")).unwrap();
            data["sid"] = sid.into();
            let wire = data.to_string();
            socket.send(Message::text(wire.clone())).await.unwrap();
            expect_decoded(&mut events, generation, &wire).await;
            assert!(events.try_recv().is_err());
        }

        client.stop().await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn managed_reconnect_waits_for_the_retained_book_ack() {
    time::timeout(Duration::from_secs(15), async {
        let (listener, address) = bind_peer(18269).await;
        let (client, mut events) = KalshiWebSocketClient::new(KalshiDataClientConfig {
            ws_timeout_secs: 5,
            ..config(address)
        })
        .unwrap();
        let book = book();
        client.subscribe(book.clone()).unwrap();
        let initial = connect_book_peer(&client, &listener, "book_subscribed").await;
        expect_decoded(&mut events, 0, &frame("book_subscribed")).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 0 }
        );
        assert!(client.is_active());
        drop(initial);

        let (stream, _) = listener.accept().await.unwrap();
        let clone = client.clone();
        let connect = clone.connect();
        tokio::pin!(connect);
        let reject_snapshot = || {
            let e = client
                .update_subscription(
                    &book,
                    KalshiUpdateAction::GetSnapshot,
                    vec!["MARKET-A".into()],
                )
                .unwrap_err();
            assert_eq!(e.to_string(), "snapshot requires a ready connection");
        };

        assert!(!client.is_active());
        assert!(events.try_recv().is_err());
        reject_snapshot();
        assert!(poll!(&mut connect).is_pending());

        let mut replacement = accept_async(stream).await.unwrap();
        expect_command_at_id(&mut replacement, "book_subscribe", 2).await;
        expect_heartbeat_pong(&mut replacement).await;
        assert!(!client.is_active());
        assert!(events.try_recv().is_err());
        reject_snapshot();
        assert!(poll!(&mut connect).is_pending());

        confirm_subscription(&mut replacement, &mut events, 1, "orderbook_delta", 2, 21).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 1 }
        );
        connect.await.unwrap();
        assert!(client.is_active());
        send_frame(&mut replacement, "replayed_data").await;
        expect_decoded(&mut events, 1, &frame("replayed_data")).await;
        expect_heartbeat_pong(&mut replacement).await;
        assert!(events.try_recv().is_err());
        client.stop().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest]
#[case::stop_active("stop", false)]
#[case::stop_reconnecting("stop", true)]
#[case::reset_active("reset", false)]
#[case::reset_reconnecting("reset", true)]
#[case::dispose_active("dispose", false)]
#[case::dispose_reconnecting("dispose", true)]
#[tokio::test]
async fn managed_shutdown_prevents_redial_and_respects_intent(
    #[case] operation: &str,
    #[case] reconnecting: bool,
) {
    time::timeout(Duration::from_secs(20), async {
        let (listener, address) = bind_peer(18268).await;
        let (client, mut events) = KalshiWebSocketClient::new(config(address)).unwrap();
        client.subscribe(book()).unwrap();
        let (connected, (mut socket, mut signed)) = tokio::join!(client.connect(), async {
            let (stream, _) = listener.accept().await.unwrap();
            let (mut socket, signed) = accept_signed(stream, true).await;
            expect_command(&mut socket, "book_subscribe").await;
            send_frame(&mut socket, "book_subscribed").await;
            (socket, signed)
        });
        connected.unwrap();
        expect_decoded(&mut events, 0, &frame("book_subscribed")).await;
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 0 }
        );
        let clone = client.clone();
        assert_no_connection(&listener, address, async {
            clone.connect().await.unwrap();
        })
        .await;

        let mut held = None;
        let mut active_peer = None;

        if reconnecting {
            let earliest = signed.after_timestamp().await;
            socket.close(None).await.unwrap();
            drop(socket);
            let (mut stream, _) = listener.accept().await.unwrap();
            let replacement = assert_raw_upgrade(&read_headers(&mut stream).await, true);
            replacement.check_fresh(&signed, earliest);
            signed = replacement;
            assert!(!client.is_active());
            held = Some(stream);
        } else {
            active_peer = Some(socket);
        }
        assert!(events.try_recv().is_err());

        for _ in 0..2 {
            match operation {
                "stop" => clone.stop().await.unwrap(),
                "reset" => clone.reset().await.unwrap(),
                "dispose" => clone.dispose().await.unwrap(),
                _ => unreachable!(),
            }
        }
        assert!(!client.is_active());

        if let Some(mut stream) = held {
            assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
        }
        drop(active_peer);

        tokio::time::pause();
        tokio::time::sleep(Duration::from_secs(7)).await;
        tokio::time::resume();
        assert_no_connection(&listener, address, std::future::ready(())).await;
        assert!(events.try_recv().is_err());

        if operation == "dispose" {
            assert_eq!(
                client.connect().await.unwrap_err().to_string(),
                "Kalshi WebSocket client is disposed"
            );
            assert_eq!(
                client.subscribe(book()).unwrap_err().to_string(),
                "Kalshi WebSocket client is disposed"
            );
            assert_no_connection(&listener, address, std::future::ready(())).await;
            return;
        }

        let earliest = signed.after_timestamp().await;
        let (connected, mut socket) = tokio::join!(client.connect(), async {
            let (stream, _) = listener.accept().await.unwrap();
            let (mut socket, restarted) = accept_signed(stream, true).await;
            restarted.check_fresh(&signed, earliest);

            if operation == "stop" {
                expect_command(&mut socket, "book_subscribe").await;
                send_frame(&mut socket, "book_subscribed").await;
            }
            socket
        });
        connected.unwrap();

        if operation == "stop" {
            expect_decoded(&mut events, 1, &frame("book_subscribed")).await;
        }
        assert_eq!(
            event(&mut events).await,
            KalshiWsEvent::Ready { generation: 1 }
        );
        expect_heartbeat_pong(&mut socket).await;
        assert!(events.try_recv().is_err());
        client.stop().await.unwrap();
    })
    .await
    .unwrap();
}
