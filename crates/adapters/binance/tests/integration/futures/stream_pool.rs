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

use std::{collections::BTreeSet, time::Duration};

use futures_util::{FutureExt, SinkExt, StreamExt, pin_mut, poll};
use nautilus_network::{RECONNECTED, mode::ReconnectRequestOutcome};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc::unbounded_channel,
};
use tokio_tungstenite::{WebSocketStream, tungstenite::Message};

use super::*;

type Peer = WebSocketStream<TcpStream>;

async fn accept(listener: &TcpListener) -> Peer {
    let (socket, _) = listener.accept().await.unwrap();
    tokio_tungstenite::accept_async(socket).await.unwrap()
}

async fn command(peer: &mut Peer) -> Value {
    let frame = peer.next().await.unwrap().unwrap();
    serde_json::from_str(frame.to_text().unwrap()).unwrap()
}

// The blocking guard both bounds missing I/O and prevents automatic quota-clock advances.
async fn within<T>(event: &str, f: impl Future<Output = T>) -> T {
    let (done, rx) = std::sync::mpsc::channel::<()>();
    let deadline = tokio::task::spawn_blocking(move || rx.recv_timeout(Duration::from_secs(5)));
    tokio::select! {
        _ = deadline => panic!("Timed out waiting for {event}"),
        value = f => { drop(done); value }
    }
}

#[rstest]
#[case::subscribe(false)]
#[case::unsubscribe(true)]
#[tokio::test]
async fn test_pool_trade_before_quota_release(#[case] unsubscribe: bool) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let client = BinanceFuturesWebSocketClient::new(
        BinanceProductType::UsdM,
        BinanceEnvironment::Testnet,
        None,
        None,
        Some(format!("ws://{}", listener.local_addr().unwrap())),
        None,
        TransportBackend::default(),
    )
    .unwrap();
    let (out_tx, out_rx) = unbounded_channel();
    *client.out_tx.lock() = Some(out_tx);
    *client.out_rx.lock() = Some(out_rx);
    let (connection, mut peer) = within("pool handshake", async {
        tokio::join!(client.prepare_connection(0), accept(&listener))
    })
    .await;
    let (slot, feed, transport) = connection.unwrap();
    let subscriptions = slot.subscriptions_state.clone();
    client.slots.lock().push(slot);
    let stream = client.stream();
    pin_mut!(feed, stream);
    let btc = "btcusdt@trade";
    let eth = "ethusdt@trade";
    tokio::time::pause();
    client.subscribe(vec![btc.into()]).await.unwrap();
    let initial = tokio::select! {
        () = &mut feed => panic!("pool feed stopped"),
        cmd = within("initial pool subscribe", command(&mut peer)) => cmd,
    };
    assert_eq!(initial["method"], "SUBSCRIBE");
    assert_eq!(initial["params"], json!([btc]));

    let (method, topic) = if unsubscribe {
        client.unsubscribe(vec![btc.into()]).await.unwrap();
        ("UNSUBSCRIBE", btc)
    } else {
        client.subscribe(vec![eth.into()]).await.unwrap();
        ("SUBSCRIBE", eth)
    };
    assert!(poll!(&mut feed).is_pending());
    let pending = if unsubscribe {
        subscriptions.pending_unsubscribe_topics()
    } else {
        subscriptions.pending_subscribe_topics()
    };
    assert!(pending.contains(&topic.to_owned()));

    let start = tokio::time::Instant::now();
    tokio::time::advance(Duration::from_millis(299)).await;
    let trade = include_str!("../../../test_data/futures/market_data_json/trade_stream.json");
    peer.send(Message::text(trade)).await.unwrap();
    let msg = tokio::select! {
        () = &mut feed => panic!("pool feed stopped"),
        msg = within("pooled consumer trade", stream.next()) => msg,
    };
    assert!(matches!(
        msg,
        Some(BinanceFuturesWsStreamsMessage::Trade(_))
    ));
    assert!(poll!(&mut feed).is_pending());
    // A FIFO writer fence: even an early text frame buffered in the socket is observable.
    transport
        .send_pong_on_connection(vec![7], transport.connection_epoch())
        .await
        .unwrap();
    assert_eq!(
        within("writer fence before quota release", peer.next())
            .await
            .unwrap()
            .unwrap(),
        Message::Pong(vec![7].into())
    );
    assert_eq!(start.elapsed(), Duration::from_millis(299));
    tokio::time::advance(Duration::from_millis(2)).await;
    let released = tokio::select! {
        () = &mut feed => panic!("pool feed stopped"),
        cmd = within("released pool command", command(&mut peer)) => cmd,
    };
    assert_eq!(released["method"], method);
    assert_eq!(released["params"], json!([topic]));
}

#[tokio::test]
async fn test_delayed_tagged_markers_restore_only_final_topics() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let (callback, mut held) = channel_epoch_message_handler();
    let connect = WebSocketClient::epoch_builder()
        .config(
            WebSocketConfig::builder()
                .url(format!("ws://{}", listener.local_addr().unwrap()))
                .build()
                .unwrap(),
        )
        .epoch_handler(callback)
        .keyed_quotas(vec![(
            BINANCE_RATE_LIMIT_KEY_SUBSCRIPTION[0].to_string(),
            *BINANCE_WS_SUBSCRIPTION_QUOTA,
        )])
        .connect();
    let (client, _first) = within("initial handshake", async {
        tokio::join!(Box::pin(connect), accept(&listener))
    })
    .await;
    let client = client.unwrap();
    let reconnect = client.reconnect_handle();
    let (commands, cmd_rx) = unbounded_channel();
    let (deliver, raw_rx) = unbounded_channel();
    let (out, _) = unbounded_channel();
    let state = SubscriptionState::new('@');
    let mut handler = BinanceFuturesDataWsFeedHandler::from_frames(
        Arc::default(),
        cmd_rx,
        RawFrames::WebSocket(raw_rx),
        out,
        state.clone(),
        Arc::default(),
    );
    commands
        .send(BinanceFuturesWsStreamsCommand::SetClient(client))
        .unwrap();
    assert!(handler.next().now_or_never().is_none());
    assert_eq!(
        reconnect.request_reconnect(),
        ReconnectRequestOutcome::Accepted
    );
    let _second = within("first replacement handshake", accept(&listener)).await;
    let first = within("first marker", held.recv()).await.unwrap();
    assert_eq!(
        reconnect.request_reconnect(),
        ReconnectRequestOutcome::Accepted
    );
    let mut last = within("final handshake", accept(&listener)).await;
    let second = within("second marker", held.recv()).await.unwrap();
    assert!(first.0 < second.0);
    assert_eq!(first.1.to_text().unwrap(), RECONNECTED);
    assert_eq!(second.1.to_text().unwrap(), RECONNECTED);
    deliver.send(first).unwrap();
    assert!(matches!(
        within("first notification", handler.next()).await,
        Some(BinanceFuturesWsStreamsMessage::Reconnected(_))
    ));

    let eth = "ethusdt@trade";
    let btc = "btcusdt@trade";
    tokio::time::pause();
    commands
        .send(BinanceFuturesWsStreamsCommand::Subscribe {
            streams: vec![eth.into()],
        })
        .unwrap();
    commands
        .send(BinanceFuturesWsStreamsCommand::Unsubscribe {
            streams: vec![eth.into()],
            correlation: Some(7),
        })
        .unwrap();
    let unsubscribe_pending = async {
        while state.pending_unsubscribe_topics() != [eth] {
            tokio::task::yield_now().await;
        }
    };
    tokio::select! {
        msg = handler.next() => panic!("unexpected message {msg:?}"),
        () = within("pending ETH unsubscribe", unsubscribe_pending) => {}
    }
    deliver.send(second).unwrap();
    assert!(
        matches!(within("second notification", handler.next()).await, Some(BinanceFuturesWsStreamsMessage::Reconnected(ids)) if ids == [7])
    );
    tokio::time::resume();
    commands
        .send(BinanceFuturesWsStreamsCommand::Subscribe {
            streams: vec![btc.into()],
        })
        .unwrap();
    let topics = tokio::select! {
        msg = handler.next() => panic!("unexpected message {msg:?}"),
        set = within("final BTC barrier", async {
            let mut set = BTreeSet::new();
            while !set.contains(btc) {
                let cmd = command(&mut last).await;
                for topic in cmd["params"].as_array().unwrap() {
                    let topic = topic.as_str().unwrap();
                    match cmd["method"].as_str().unwrap() {
                        "SUBSCRIBE" => { set.insert(topic.to_owned()); }
                        "UNSUBSCRIBE" => { set.remove(topic); }
                        other => panic!("unexpected method {other}"),
                    }
                }
            }
            set
        }) => set,
    };
    assert_eq!(topics, BTreeSet::from([btc.to_owned()]));
}
