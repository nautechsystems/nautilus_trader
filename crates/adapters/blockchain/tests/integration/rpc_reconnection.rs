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

//! Integration tests for blockchain RPC reconnection logic.
//!
//! These tests verify that subscriptions are properly re-established after
//! WebSocket reconnection events.

#![cfg(feature = "turmoil")]

use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use alloy::primitives::address;
use futures_util::{SinkExt, StreamExt};
use nautilus_blockchain::rpc::{
    core::CoreBlockchainRpcClient,
    types::{BlockchainMessage, RpcEventType},
};
use nautilus_common::{
    live::runner::replace_system_event_sender,
    messages::{SystemEvent, system::SocketState},
};
use nautilus_live::{SocketControl, SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    defi::{Blockchain, Chain, DexType},
    identifiers::{ClientId, Venue},
};
use rstest::rstest;
use serde_json::Value;
use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};
use turmoil::{Builder, net};
use ustr::Ustr;

const SUBSCRIPTION_FENCE_TOPIC: &str =
    "0x7a53080ba414158be7ec69b987b5fb7d07dee101fe85488f0853ae16239d0bde";
const SUBSCRIPTION_FENCE_ID: &str = "0xff";

/// Simulates a blockchain RPC node that handles `eth_subscribe` and sends block notifications.
async fn blockchain_rpc_server(
    counter: Arc<AtomicUsize>,
) -> Result<(), Box<dyn std::error::Error>> {
    let listener = net::TcpListener::bind("0.0.0.0:8545").await?;

    loop {
        let (stream, _) = listener.accept().await?;
        let counter = Arc::clone(&counter);

        tokio::spawn(async move {
            if let Ok(mut ws_stream) = accept_async(stream).await {
                let mut subscription_id = 0_u64;

                while let Some(msg) = ws_stream.next().await {
                    match msg {
                        Ok(Message::Text(text)) => {
                            // Parse RPC request
                            if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                                let method = json.get("method").and_then(|m| m.as_str());
                                match method {
                                    Some("eth_subscribe")
                                        if acknowledge_subscription_fence(
                                            &mut ws_stream,
                                            &json,
                                        )
                                        .await
                                        .unwrap() => {}
                                    Some("eth_subscribe") => {
                                        // Send subscription confirmation
                                        counter.fetch_add(1, Ordering::SeqCst);
                                        subscription_id += 1;
                                        let sid = format!("0x{subscription_id:x}");
                                        let response = subscribe_confirmation_json(
                                            json.get("id").unwrap(),
                                            &sid,
                                        );

                                        let _ = ws_stream
                                            .send(Message::Text(response.to_string().into()))
                                            .await;

                                        // Send a test block notification
                                        let notification = block_notification_json(&sid);

                                        let _ = ws_stream
                                            .send(Message::Text(notification.to_string().into()))
                                            .await;
                                    }
                                    Some("eth_unsubscribe") => {
                                        let response = serde_json::json!({
                                            "jsonrpc": "2.0",
                                            "id": json.get("id").unwrap(),
                                            "result": true
                                        });

                                        let _ = ws_stream
                                            .send(Message::Text(response.to_string().into()))
                                            .await;
                                    }
                                    _ => {}
                                }
                            }
                        }
                        Ok(Message::Ping(data)) => {
                            let _ = ws_stream.send(Message::Pong(data)).await;
                        }
                        Ok(Message::Close(_)) => {
                            let _ = ws_stream.close(None).await;
                            break;
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            }
        });
    }
}

/// Test client with its system event channel, reconnect registry, and endpoint.
struct TestRpcClient {
    rpc_client: CoreBlockchainRpcClient,
    system_rx: tokio::sync::mpsc::UnboundedReceiver<SystemEvent>,
    registry: SocketReconnectRegistry,
    endpoint: Ustr,
}

/// Builds a client wired to the sim `rpc-node` with socket state reporting.
async fn setup_test_client() -> TestRpcClient {
    let chain = Chain::new(Blockchain::Ethereum, 1);
    let mut rpc_client =
        CoreBlockchainRpcClient::new(chain, "ws://rpc-node:8545".to_string(), None);
    let (system_tx, system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);
    let registry = SocketReconnectRegistry::default();
    let endpoint = Ustr::from("ethereum-data-streams");
    rpc_client.set_socket_control(SocketControl::with_registry(
        ClientId::from("ETHEREUM"),
        Some(Venue::from("ETHEREUM")),
        endpoint,
        &registry,
    ));

    TestRpcClient {
        rpc_client,
        system_rx,
        registry,
        endpoint,
    }
}

/// Waits for a socket state on the expected endpoint.
async fn wait_for_socket_state(
    system_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SystemEvent>,
    endpoint: Ustr,
    state: SocketState,
    what: &str,
) {
    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what} socket state"))
        .expect("system event channel closed");
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, state);
}

/// Drives one reconnect and waits for the disconnect/reconnect states.
async fn drive_reconnect(
    registry: &SocketReconnectRegistry,
    endpoint: Ustr,
    system_rx: &mut tokio::sync::mpsc::UnboundedReceiver<SystemEvent>,
) {
    let handle = registry
        .handle(ClientId::from("ETHEREUM"), endpoint)
        .expect("reconnect handle should be registered");
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    wait_for_socket_state(
        system_rx,
        endpoint,
        SocketState::Disconnected,
        "disconnected",
    )
    .await;
    wait_for_socket_state(system_rx, endpoint, SocketState::Connected, "reconnected").await;
}

/// Builds an `eth_subscribe` confirmation for a request id and subscription id.
fn subscribe_confirmation_json(id: &serde_json::Value, sid: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": sid
    })
}

fn block_notification_json(sid: &str) -> serde_json::Value {
    serde_json::json!({
        "jsonrpc": "2.0",
        "method": "eth_subscription",
        "params": {
            "subscription": sid,
            "result": {
                "hash": "0xabc",
                "number": "0x1",
                "parentHash": "0xdef",
                "miner": "0x0000000000000000000000000000000000000001",
                "gasLimit": "0x1c9c380",
                "gasUsed": "0x5208",
                "timestamp": "0x6553f100"
            }
        }
    })
}

#[rstest]
fn test_rpc_basic_subscription() {
    let subscribes_seen = Arc::new(AtomicUsize::new(0));
    let server_count = Arc::clone(&subscribes_seen);
    let mut sim = Builder::new().build();

    sim.host("rpc-node", move || {
        let server_count = Arc::clone(&server_count);
        blockchain_rpc_server(server_count)
    });

    sim.client("client", async move {
        let TestRpcClient {
            mut rpc_client,
            mut system_rx,
            registry,
            endpoint,
        } = setup_test_client().await;

        // Connect to RPC node
        rpc_client.connect().await.expect("Should connect");
        let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
            .await
            .expect("timed out waiting for connected socket state")
            .expect("system event channel closed");
        let SystemEvent::SocketState(change) = event;
        let handle = registry
            .handle(ClientId::from("ETHEREUM"), endpoint)
            .expect("reconnect handle should be registered");

        assert_eq!(change.client_id, ClientId::from("ETHEREUM"));
        assert_eq!(change.venue, Some(Venue::from("ETHEREUM")));
        assert_eq!(change.endpoint, endpoint);
        assert_eq!(change.state, SocketState::Connected);
        assert_eq!(
            handle.request_reconnect(),
            SocketReconnectRequestOutcome::Accepted
        );
        let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
            .await
            .expect("timed out waiting for disconnected socket state")
            .expect("system event channel closed");
        let SystemEvent::SocketState(change) = event;
        assert_eq!(change.endpoint, endpoint);
        assert_eq!(change.state, SocketState::Disconnected);
        let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
            .await
            .expect("timed out waiting for reconnected socket state")
            .expect("system event channel closed");
        let SystemEvent::SocketState(change) = event;
        assert_eq!(change.endpoint, endpoint);
        assert_eq!(change.state, SocketState::Connected);

        // Subscribe to new blocks
        rpc_client
            .subscribe_blocks()
            .await
            .expect("Should subscribe");

        expect_block(&mut rpc_client, 1).await;
        wait_for_subscription_fence(&mut rpc_client).await;

        drop(rpc_client);
        assert!(
            registry
                .handle(ClientId::from("ETHEREUM"), endpoint)
                .is_none()
        );

        Ok(())
    });

    sim.run().unwrap();
    assert_eq!(
        subscribes_seen.load(Ordering::SeqCst),
        1,
        "Recovery should not duplicate the fresh subscription"
    );
}

#[rstest]
fn test_rpc_reconnect_with_unconfirmed_subscription_creates_single_subscription() {
    let subscribes_seen = Arc::new(AtomicUsize::new(0));
    let server_count = Arc::clone(&subscribes_seen);
    let close_first = Arc::new(tokio::sync::Notify::new());
    let server_close_first = Arc::clone(&close_first);
    let mut sim = Builder::new().build();

    sim.host("rpc-node", move || {
        let server_count = Arc::clone(&server_count);
        let close_first = Arc::clone(&server_close_first);

        async move {
            let listener = net::TcpListener::bind("0.0.0.0:8545").await?;

            // First connection: wait for the client to observe Connected, then drop it
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(ws) = accept_async(stream).await
            {
                close_first.notified().await;
                drop(ws);
            }

            // Second connection: confirm every subscribe and notify per id
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                let mut sub_id = 0_u64;

                loop {
                    let Some(Ok(msg)) = ws.next().await else {
                        break;
                    };

                    if let Message::Text(text) = msg
                        && let Ok(json) = serde_json::from_str::<Value>(&text)
                        && json["method"] == "eth_subscribe"
                        && !acknowledge_subscription_fence(&mut ws, &json).await?
                    {
                        server_count.fetch_add(1, Ordering::SeqCst);
                        sub_id += 1;
                        let sid = format!("0x{sub_id:x}");
                        let response = subscribe_confirmation_json(json.get("id").unwrap(), &sid);
                        let _ = ws.send(Message::Text(response.to_string().into())).await;

                        let notification = block_notification_json(&sid);
                        let _ = ws
                            .send(Message::Text(notification.to_string().into()))
                            .await;
                    }
                }
            }

            Ok::<(), Box<dyn std::error::Error>>(())
        }
    });

    sim.client("client", async move {
        let TestRpcClient {
            mut rpc_client,
            mut system_rx,
            registry: _registry,
            endpoint,
        } = setup_test_client().await;

        rpc_client.connect().await.expect("Should connect");
        wait_for_socket_state(
            &mut system_rx,
            endpoint,
            SocketState::Connected,
            "connected",
        )
        .await;

        close_first.notify_one();
        wait_for_socket_state(
            &mut system_rx,
            endpoint,
            SocketState::Disconnected,
            "disconnected",
        )
        .await;

        rpc_client
            .subscribe_blocks()
            .await
            .expect("Should subscribe");

        expect_block(&mut rpc_client, 1).await;
        wait_for_subscription_fence(&mut rpc_client).await;

        Ok(())
    });

    sim.run().unwrap();
    assert_eq!(
        subscribes_seen.load(Ordering::SeqCst),
        1,
        "Reconnect recovery should create a single server subscription"
    );
}

#[rstest]
#[case::unconfirmed(false, 2)]
#[case::queued_data(true, 1)]
fn test_rpc_reconnect_drains_old_data_and_resends_subscription(
    #[case] queued_data: bool,
    #[case] first_block: u64,
) {
    let subscribes_seen = Arc::new(AtomicUsize::new(0));
    let server_count = Arc::clone(&subscribes_seen);
    let mut sim = Builder::new().build();

    sim.host("rpc-node", move || {
        let server_count = Arc::clone(&server_count);
        async move {
            let listener = net::TcpListener::bind("0.0.0.0:8545").await?;

            let (stream, _) = listener.accept().await?;
            let mut old_socket = accept_async(stream).await?;
            let request: serde_json::Value =
                serde_json::from_str(&old_socket.next().await.unwrap()?.into_text()?)?;

            if queued_data {
                let response = subscribe_confirmation_json(&request["id"], "0x1");
                let notification = block_notification_json("0x1");
                old_socket
                    .send(Message::Text(response.to_string().into()))
                    .await?;
                old_socket
                    .send(Message::Text(notification.to_string().into()))
                    .await?;
                await_client_pong(&mut old_socket).await?;
            }

            old_socket.close(None).await?;
            drop(old_socket);

            // Second connection: confirm every subscribe and notify per id
            if let Ok((stream, _)) = listener.accept().await
                && let Ok(mut ws) = accept_async(stream).await
            {
                let mut sub_id = 0_u64;

                loop {
                    let Some(Ok(msg)) = ws.next().await else {
                        break;
                    };

                    if let Message::Text(text) = msg
                        && let Ok(json) = serde_json::from_str::<Value>(&text)
                        && json["method"] == "eth_subscribe"
                        && !acknowledge_subscription_fence(&mut ws, &json).await?
                    {
                        server_count.fetch_add(1, Ordering::SeqCst);
                        sub_id += 1;
                        let sid = format!("0x{sub_id:x}");
                        let response = subscribe_confirmation_json(json.get("id").unwrap(), &sid);
                        let _ = ws.send(Message::Text(response.to_string().into())).await;

                        let mut notification = block_notification_json(&sid);
                        notification["params"]["result"]["number"] = serde_json::json!("0x2");
                        let _ = ws
                            .send(Message::Text(notification.to_string().into()))
                            .await;
                    }
                }
            }

            Ok::<(), Box<dyn std::error::Error>>(())
        }
    });

    sim.client("client", async move {
        let TestRpcClient {
            mut rpc_client,
            mut system_rx,
            registry: _registry,
            endpoint,
        } = setup_test_client().await;
        rpc_client.connect().await.expect("Should connect");
        wait_for_socket_state(
            &mut system_rx,
            endpoint,
            SocketState::Connected,
            "connected",
        )
        .await;
        rpc_client
            .subscribe_blocks()
            .await
            .expect("Should subscribe");

        wait_for_socket_state(
            &mut system_rx,
            endpoint,
            SocketState::Disconnected,
            "disconnected",
        )
        .await;
        wait_for_socket_state(
            &mut system_rx,
            endpoint,
            SocketState::Connected,
            "reconnected",
        )
        .await;

        for expected in first_block..=2 {
            expect_block(&mut rpc_client, expected).await;
        }

        wait_for_subscription_fence(&mut rpc_client).await;

        Ok(())
    });

    sim.run().unwrap();
    assert_eq!(
        subscribes_seen.load(Ordering::SeqCst),
        1,
        "Recovery should resend the stale pending request exactly once"
    );
}

#[rstest]
fn test_rpc_reconnect_mid_restore_cancel_recovers_both_types() {
    const SWAP_SIGNATURE: &str =
        "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67";

    let seen: Arc<Mutex<Vec<Vec<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let server_seen = Arc::clone(&seen);
    let client_seen = Arc::clone(&seen);
    let restored = Arc::new(tokio::sync::Notify::new());
    let server_restored = Arc::clone(&restored);
    let mut sim = Builder::new().build();

    sim.host("rpc-node", move || {
        let server_seen = Arc::clone(&server_seen);
        let restored = Arc::clone(&server_restored);

        async move {
            let listener = net::TcpListener::bind("0.0.0.0:8545").await?;
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };

                let Ok(ws) = accept_async(stream).await else {
                    continue;
                };

                let mut ws = ws;

                let conn_idx = {
                    let mut seen = server_seen.lock().expect("test lock poisoned");
                    seen.push(Vec::new());
                    seen.len() - 1
                };

                serve_restore_requests(&mut ws, &server_seen, conn_idx, &restored).await?;
                tokio::spawn(drain_socket(ws));
            }

            Ok::<(), Box<dyn std::error::Error>>(())
        }
    });

    sim.client("client", async move {
        let TestRpcClient {
            mut rpc_client,
            mut system_rx,
            registry,
            endpoint,
        } = setup_test_client().await;

        rpc_client.connect().await.expect("Should connect");
        wait_for_socket_state(
            &mut system_rx,
            endpoint,
            SocketState::Connected,
            "connected",
        )
        .await;

        rpc_client
            .subscribe_blocks()
            .await
            .expect("Should subscribe blocks");
        rpc_client
            .subscribe_pool_events(
                RpcEventType::PoolSwap(DexType::UniswapV3),
                &[address!("0x1111111111111111111111111111111111111111")],
                SWAP_SIGNATURE.to_string(),
            )
            .await
            .expect("Should subscribe pool logs");

        // Drain both confirmations so both ids are live
        expect_block(&mut rpc_client, 1).await;
        expect_block(&mut rpc_client, 1).await;
        wait_for_subscription_fence(&mut rpc_client).await;

        drive_reconnect(&registry, endpoint, &mut system_rx).await;

        // Drop the restore after exactly two polls: the first parks before the
        // first send and the second parks with one frame queued and recorded
        let mut restore = Box::pin(rpc_client.next_rpc_message());
        assert!(futures_util::poll!(&mut restore).is_pending());
        assert!(futures_util::poll!(&mut restore).is_pending());
        tokio::time::timeout(Duration::from_secs(5), restored.notified())
            .await
            .expect("server did not receive a restored subscription");
        assert_eq!(client_seen.lock().unwrap()[1].len(), 1);
        drop(restore);

        expect_block(&mut rpc_client, 1).await;
        wait_for_subscription_fence(&mut rpc_client).await;

        Ok(())
    });

    sim.run().unwrap();
    let seen = seen.lock().expect("test lock poisoned");
    assert_eq!(seen.len(), 2, "Should see exactly two connections");

    for (idx, names) in seen.iter().enumerate() {
        assert_eq!(
            names.len(),
            2,
            "Connection {idx} should see exactly two subscribes"
        );
        assert!(
            names.iter().any(|i: &String| i == "newHeads"),
            "Connection {idx} should subscribe blocks once"
        );
        assert!(
            names.iter().any(|i: &String| i == "logs"),
            "Connection {idx} should subscribe pool logs once"
        );
    }
}

#[rstest]
fn test_rpc_reconnect_replaced_request_ignores_stale_confirmation() {
    let subscribes_seen = Arc::new(AtomicUsize::new(0));
    let unsubscribes_seen = Arc::new(AtomicUsize::new(0));
    let server_subs = Arc::clone(&subscribes_seen);
    let server_unsubs = Arc::clone(&unsubscribes_seen);
    let confirmation = Arc::new(tokio::sync::Notify::new());
    let server_confirmation = Arc::clone(&confirmation);
    let mut sim = Builder::new().build();

    sim.host("rpc-node", move || {
        let server_subs = Arc::clone(&server_subs);
        let server_unsubs = Arc::clone(&server_unsubs);
        let confirmation = Arc::clone(&server_confirmation);

        async move {
            let listener = net::TcpListener::bind("0.0.0.0:8545").await?;

            queue_old_confirmation(&listener, &confirmation).await?;
            observe_recovery(&listener, &server_subs, &server_unsubs).await?;

            Ok::<(), Box<dyn std::error::Error>>(())
        }
    });

    sim.client("client", async move {
        let TestRpcClient {
            mut rpc_client,
            mut system_rx,
            registry,
            endpoint,
        } = setup_test_client().await;

        rpc_client.connect().await.expect("Should connect");
        wait_for_socket_state(
            &mut system_rx,
            endpoint,
            SocketState::Connected,
            "connected",
        )
        .await;

        rpc_client
            .subscribe_blocks()
            .await
            .expect("Should subscribe");
        tokio::time::timeout(Duration::from_secs(5), confirmation.notified())
            .await
            .expect("old subscription confirmation did not reach the client");

        // Replace the subscription on the new connection before draining
        drive_reconnect(&registry, endpoint, &mut system_rx).await;

        rpc_client
            .unsubscribe_blocks()
            .await
            .expect("Should unsubscribe");
        rpc_client
            .subscribe_blocks()
            .await
            .expect("Should resubscribe");

        // The replacement stays live: no stale unsubscribe may cancel it
        expect_block(&mut rpc_client, 1).await;
        wait_for_subscription_fence(&mut rpc_client).await;

        Ok(())
    });

    sim.run().unwrap();
    assert_eq!(
        subscribes_seen.load(Ordering::SeqCst),
        1,
        "Replacement connection should see exactly one subscribe"
    );
    assert_eq!(
        unsubscribes_seen.load(Ordering::SeqCst),
        0,
        "Stale confirmation must not unsubscribe on the new connection"
    );
}

#[rstest]
fn test_rpc_reconnect_pruned_request_ignores_stale_confirmation() {
    let subscribes_seen = Arc::new(AtomicUsize::new(0));
    let unsubscribes_seen = Arc::new(AtomicUsize::new(0));
    let server_subs = Arc::clone(&subscribes_seen);
    let server_unsubs = Arc::clone(&unsubscribes_seen);
    let confirmation = Arc::new(tokio::sync::Notify::new());
    let server_confirmation = Arc::clone(&confirmation);
    let mut sim = Builder::new().build();

    sim.host("rpc-node", move || {
        let server_subs = Arc::clone(&server_subs);
        let server_unsubs = Arc::clone(&server_unsubs);
        let confirmation = Arc::clone(&server_confirmation);

        async move {
            let listener = net::TcpListener::bind("0.0.0.0:8545").await?;

            // The first connection carries no subscriptions
            let (stream, _) = listener.accept().await?;
            let socket = accept_async(stream).await?;
            tokio::spawn(drain_socket(socket));

            queue_old_confirmation(&listener, &confirmation).await?;
            observe_recovery(&listener, &server_subs, &server_unsubs).await?;

            Ok::<(), Box<dyn std::error::Error>>(())
        }
    });

    sim.client("client", async move {
        let TestRpcClient {
            mut rpc_client,
            mut system_rx,
            registry,
            endpoint,
        } = setup_test_client().await;

        rpc_client.connect().await.expect("Should connect");
        wait_for_socket_state(
            &mut system_rx,
            endpoint,
            SocketState::Connected,
            "connected",
        )
        .await;

        // Move to the second connection and subscribe there without draining
        drive_reconnect(&registry, endpoint, &mut system_rx).await;

        rpc_client
            .subscribe_blocks()
            .await
            .expect("Should subscribe");
        tokio::time::timeout(Duration::from_secs(5), confirmation.notified())
            .await
            .expect("old subscription confirmation did not reach the client");

        // Move to the third connection, then drain the backlog
        drive_reconnect(&registry, endpoint, &mut system_rx).await;

        expect_block(&mut rpc_client, 1).await;
        wait_for_subscription_fence(&mut rpc_client).await;

        Ok(())
    });

    sim.run().unwrap();
    assert_eq!(
        subscribes_seen.load(Ordering::SeqCst),
        1,
        "Replacement connection should see exactly one subscribe"
    );
    assert_eq!(
        unsubscribes_seen.load(Ordering::SeqCst),
        0,
        "Pruned confirmation must not unsubscribe on the new connection"
    );
}

async fn serve_restore_requests(
    socket: &mut WebSocketStream<net::TcpStream>,
    server_seen: &Mutex<Vec<Vec<String>>>,
    conn_idx: usize,
    restored: &tokio::sync::Notify,
) -> Result<(), tokio_tungstenite::tungstenite::Error> {
    let mut sub_id = 0_u64;
    let mut head_sid: Option<String> = None;

    loop {
        let Some(Ok(msg)) = socket.next().await else {
            break;
        };

        let Message::Text(text) = msg else { continue };

        let Ok(json) = serde_json::from_str::<Value>(&text) else {
            continue;
        };

        if acknowledge_subscription_fence(socket, &json).await? {
            break;
        }

        if json["method"] != "eth_subscribe" {
            continue;
        }

        let name = json
            .get("params")
            .and_then(|p| p.get(0))
            .and_then(|n| n.as_str())
            .unwrap_or("unknown")
            .to_string();
        server_seen
            .lock()
            .expect("test lock poisoned")
            .get_mut(conn_idx)
            .expect("connection slot exists")
            .push(name.clone());
        sub_id += 1;
        let sid = format!("0x{sub_id:x}");
        let response = subscribe_confirmation_json(json.get("id").unwrap(), &sid);
        let _ = socket
            .send(Message::Text(response.to_string().into()))
            .await;

        if name == "newHeads" {
            head_sid = Some(sid);
        }

        if conn_idx == 1 && sub_id == 1 {
            restored.notify_one();
        }

        // On recovery, the block follows both confirmations regardless of restore order
        if let Some(head_sid) = head_sid.as_deref()
            && (conn_idx == 0 || sub_id == 2)
        {
            let notification = block_notification_json(head_sid);
            let _ = socket
                .send(Message::Text(notification.to_string().into()))
                .await;
        }
    }

    Ok(())
}

async fn expect_block(rpc_client: &mut CoreBlockchainRpcClient, number: u64) {
    let message = tokio::time::timeout(Duration::from_secs(5), rpc_client.next_rpc_message())
        .await
        .expect("timed out waiting for block")
        .unwrap();

    let BlockchainMessage::Block(block) = message else {
        panic!("expected a block notification, received {message:?}");
    };

    assert_eq!(block.number, number);
}

async fn wait_for_subscription_fence(rpc_client: &mut CoreBlockchainRpcClient) {
    let fence_event = RpcEventType::PoolMint(DexType::UniswapV3);
    rpc_client
        .subscribe_pool_events(
            fence_event,
            &[address!("0x2222222222222222222222222222222222222222")],
            SUBSCRIPTION_FENCE_TOPIC.to_owned(),
        )
        .await
        .unwrap();

    // The ordered reply proves the server has processed every earlier request
    let reply = tokio::time::timeout(Duration::from_secs(5), rpc_client.wait_on_rpc_channel())
        .await
        .expect("timed out waiting for the subscription fence")
        .expect("RPC channel closed before the subscription fence")
        .into_text()
        .unwrap();
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(reply["result"], SUBSCRIPTION_FENCE_ID);

    // The confirmation was read directly, so clear the pending request before any reconnect
    rpc_client
        .subscribe_pool_events(fence_event, &[], SUBSCRIPTION_FENCE_TOPIC.to_owned())
        .await
        .unwrap();
}

async fn acknowledge_subscription_fence(
    socket: &mut WebSocketStream<net::TcpStream>,
    request: &Value,
) -> Result<bool, tokio_tungstenite::tungstenite::Error> {
    if request["method"] != "eth_subscribe"
        || request["params"][1]["topics"][0] != SUBSCRIPTION_FENCE_TOPIC
    {
        return Ok(false);
    }

    let response = subscribe_confirmation_json(&request["id"], SUBSCRIPTION_FENCE_ID);
    socket
        .send(Message::Text(response.to_string().into()))
        .await?;
    Ok(true)
}

async fn queue_old_confirmation(
    listener: &net::TcpListener,
    confirmation: &tokio::sync::Notify,
) -> Result<(), Box<dyn std::error::Error>> {
    let (stream, _) = listener.accept().await?;
    let mut socket = accept_async(stream).await?;
    let request: Value = serde_json::from_str(&socket.next().await.unwrap()?.into_text()?)?;
    assert_eq!(request["method"], "eth_subscribe");
    let response = subscribe_confirmation_json(&request["id"], "0x1");
    socket
        .send(Message::Text(response.to_string().into()))
        .await?;

    await_client_pong(&mut socket).await?;
    confirmation.notify_one();

    tokio::spawn(drain_socket(socket));
    Ok(())
}

async fn await_client_pong(
    socket: &mut WebSocketStream<net::TcpStream>,
) -> Result<(), Box<dyn std::error::Error>> {
    // A pong proves the client reader has handled the preceding frames
    let payload = b"queued".to_vec();
    socket.send(Message::Ping(payload.clone().into())).await?;
    while let Some(message) = socket.next().await {
        if let Message::Pong(received) = message? {
            assert_eq!(received.as_ref(), payload.as_slice());
            return Ok(());
        }
    }

    Err("socket closed before acknowledging queued frames".into())
}

async fn drain_socket(mut socket: WebSocketStream<net::TcpStream>) {
    while let Some(Ok(message)) = socket.next().await {
        if message.is_close() {
            break;
        }
    }
}

async fn observe_recovery(
    listener: &net::TcpListener,
    subscribes: &AtomicUsize,
    unsubscribes: &AtomicUsize,
) -> Result<(), Box<dyn std::error::Error>> {
    let (stream, _) = listener.accept().await?;
    let mut socket = accept_async(stream).await?;
    let mut next_id = 0;

    while let Some(Ok(message)) = socket.next().await {
        let Message::Text(text) = message else {
            continue;
        };

        let request: Value = serde_json::from_str(&text)?;
        if acknowledge_subscription_fence(&mut socket, &request).await? {
            continue;
        }

        match request["method"].as_str() {
            Some("eth_subscribe") => {
                subscribes.fetch_add(1, Ordering::SeqCst);
                next_id += 1;
                let sid = format!("0x{next_id:x}");
                let response = subscribe_confirmation_json(&request["id"], &sid);
                socket
                    .send(Message::Text(response.to_string().into()))
                    .await?;
                let notification = block_notification_json(&sid);
                socket
                    .send(Message::Text(notification.to_string().into()))
                    .await?;
            }
            Some("eth_unsubscribe") => {
                unsubscribes.fetch_add(1, Ordering::SeqCst);
            }
            method => panic!("unexpected RPC method: {method:?}"),
        }
    }

    Ok(())
}
