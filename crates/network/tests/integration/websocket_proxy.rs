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

//! End-to-end tests for the WebSocket client's HTTP `CONNECT` proxy path.
//!
//! Spins up a tiny in-process proxy and a tiny WebSocket echo server on
//! distinct localhost ports. The proxy parses a single `CONNECT` request,
//! returns `200`, then bidirectionally pipes bytes between the client and
//! the upstream server. This exercises the same code path the production
//! `WebSocketConfig.proxy_url` follows for plain `ws://` upstreams.

#![cfg(not(feature = "turmoil"))]
// Proxy I/O is outside the DST transport scope (see docs/concepts/dst.md
// "Transport scope limits"); these proxy/integration tests rely
// on real localhost sockets and panic when madsim's time primitives are
// reached outside a runtime.
#![cfg(not(all(feature = "simulation", madsim)))]

use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use futures_util::{FutureExt, SinkExt, StreamExt};
use nautilus_network::{
    mode::ConnectionMode,
    transport::{Message, TransportError},
    websocket::{TransportBackend, WebSocketClient, WebSocketConfig, types::MessageHandler},
};
use rstest::rstest;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::Mutex,
};
use tokio_tungstenite::{
    accept_async,
    tungstenite::{
        self,
        protocol::frame::{
            Frame,
            coding::{Data, OpCode},
        },
    },
};

/// Captured state from the in-process CONNECT proxy: how many CONNECT
/// requests it served and the headers seen on the most recent one.
#[derive(Default)]
struct ProxyCapture {
    connect_count: AtomicUsize,
    last_headers: Mutex<Vec<String>>,
}

/// Spawn a tiny HTTP `CONNECT` proxy that tunnels arbitrarily many clients
/// to the supplied upstream address. Returns the proxy's bound address and a
/// shared capture handle so tests can assert on what the proxy observed.
async fn spawn_connect_proxy(upstream: SocketAddr) -> (SocketAddr, Arc<ProxyCapture>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let capture = Arc::new(ProxyCapture::default());
    let capture_loop = Arc::clone(&capture);

    tokio::spawn(async move {
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => break,
            };

            let cap = Arc::clone(&capture_loop);
            tokio::spawn(async move {
                if let Err(e) = handle_connect(stream, upstream, cap).await {
                    eprintln!("proxy hop error: {e}");
                }
            });
        }
    });

    (addr, capture)
}

async fn handle_connect(
    stream: TcpStream,
    upstream: SocketAddr,
    capture: Arc<ProxyCapture>,
) -> std::io::Result<()> {
    let (read_half, mut write_half) = stream.into_split();
    let mut reader = BufReader::new(read_half);

    let mut request_line = String::new();
    reader.read_line(&mut request_line).await?;
    if !request_line.starts_with("CONNECT ") {
        write_half
            .write_all(b"HTTP/1.1 400 Bad Request\r\n\r\n")
            .await?;
        return Ok(());
    }

    let mut headers = Vec::new();

    loop {
        let mut line = String::new();
        let n = reader.read_line(&mut line).await?;
        if n == 0 || line == "\r\n" {
            break;
        }

        headers.push(line.trim_end_matches("\r\n").to_string());
    }

    *capture.last_headers.lock().await = headers;
    capture.connect_count.fetch_add(1, Ordering::SeqCst);

    write_half
        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
        .await?;
    write_half.flush().await?;

    let mut upstream_stream = TcpStream::connect(upstream).await?;
    let (mut up_read, mut up_write) = upstream_stream.split();
    let mut client_read = reader.into_inner();

    // Pipe both directions until either side closes
    let client_to_upstream = async {
        let mut buf = vec![0_u8; 8192];
        loop {
            let n = client_read.read(&mut buf).await?;
            if n == 0 {
                break;
            }

            up_write.write_all(&buf[..n]).await?;
        }

        Ok::<_, std::io::Error>(())
    };

    let upstream_to_client = async {
        let mut buf = vec![0_u8; 8192];
        loop {
            let n = up_read.read(&mut buf).await?;
            if n == 0 {
                break;
            }

            write_half.write_all(&buf[..n]).await?;
        }

        Ok::<_, std::io::Error>(())
    };

    tokio::select! {
        res = client_to_upstream => res?,
        res = upstream_to_client => res?,
    }
    Ok(())
}

#[rstest]
#[case(TransportBackend::Tungstenite, false)]
#[case(TransportBackend::Tungstenite, true)]
#[cfg_attr(feature = "transport-sockudo", case(TransportBackend::Sockudo, false))]
#[cfg_attr(feature = "transport-sockudo", case(TransportBackend::Sockudo, true))]
#[tokio::test]
async fn websocket_fragmented_heartbeat_on_native_transport(
    #[case] backend: TransportBackend,
    #[case] proxied: bool,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws_stream = accept_async(stream).await.unwrap();

        for index in 0..8 {
            let opcode = if index == 0 {
                Data::Text
            } else {
                Data::Continue
            };

            let frame = Frame::message(vec![b'a' + index], OpCode::Data(opcode), index == 7);
            ws_stream
                .send(tungstenite::Message::Frame(frame))
                .await
                .unwrap();
            tokio::time::sleep(Duration::from_millis(250)).await;
        }

        let close = ws_stream.next().await.unwrap().unwrap();
        assert!(matches!(close, tungstenite::Message::Close(_)));
    });

    let proxy_url = if proxied {
        let (proxy, _) = spawn_connect_proxy(address).await;
        Some(format!("http://{proxy}"))
    } else {
        None
    };

    let config = WebSocketConfig::builder()
        .url(format!("ws://{address}/"))
        .backend(backend)
        .maybe_proxy_url(proxy_url)
        .heartbeat_timeout_secs(1)
        .reconnect_max_attempts(0)
        .build()
        .unwrap();
    let (handler, mut receiver) = nautilus_network::websocket::channel_message_handler();
    let client = WebSocketClient::builder()
        .config(config)
        .message_handler(handler)
        .connect()
        .await
        .unwrap();
    let message = tokio::time::timeout(Duration::from_secs(4), receiver.recv())
        .await
        .unwrap();
    let mode = client.connection_mode();
    let epoch = client.connection_epoch();
    client.disconnect().await;
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .unwrap()
        .unwrap();

    assert_eq!(message, Some(tungstenite::Message::Text("abcdefgh".into())));
    assert_eq!(mode, ConnectionMode::Active);
    assert_eq!(epoch, 0);
}

/// Spawn a one-shot WebSocket echo server. Returns the bound address and
/// pushes received text frames into the supplied buffer.
async fn spawn_echo_server(received: Arc<Mutex<Vec<String>>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = accept_async(stream).await.expect("ws handshake");
        while let Some(msg) = ws.next().await {
            match msg {
                Ok(tungstenite::Message::Text(t)) => {
                    received.lock().await.push(t.to_string());

                    if ws
                        .send(tungstenite::Message::Text(t.clone()))
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
                Ok(tungstenite::Message::Close(_)) => break,
                Ok(_) => {}
                Err(_) => break,
            }
        }
    });

    addr
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn websocket_client_routes_through_http_connect_proxy(#[case] backend: TransportBackend) {
    let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let echo_addr = spawn_echo_server(Arc::clone(&received)).await;
    let (proxy_addr, _capture) = spawn_connect_proxy(echo_addr).await;

    let target_url = format!("ws://{echo_addr}/");
    let proxy_url = format!("http://{proxy_addr}");

    let echoes: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let echoes_clone = Arc::clone(&echoes);

    let handler: MessageHandler = Arc::new(move |msg: Message| {
        if let Message::Text(b) = msg {
            let s = String::from_utf8_lossy(&b).to_string();
            let echoes = Arc::clone(&echoes_clone);
            tokio::spawn(async move {
                echoes.lock().await.push(s);
            });
        }
    });

    let config = WebSocketConfig {
        url: target_url,
        headers: vec![],
        heartbeat_interval_secs: None,
        heartbeat_payload: None,
        connect_timeout_ms: Some(5_000),
        reconnect_delay_initial_ms: Some(50),
        reconnect_delay_max_ms: Some(200),
        reconnect_backoff_factor: Some(1.5),
        reconnect_jitter_ms: Some(10),
        reconnect_max_attempts: Some(0),
        heartbeat_timeout_secs: None,
        idle_timeout_ms: None,
        writer_capacity: None,
        backend,
        proxy_url: Some(proxy_url),
        max_message_size_bytes: None,
        max_frame_size_bytes: None,
    };

    let client = WebSocketClient::builder()
        .config(config)
        .message_handler(handler)
        .connect()
        .await
        .expect("connect through proxy");

    client
        .send_text("hello via proxy".to_string(), None)
        .await
        .unwrap();

    // Wait briefly for the round-trip.
    for _ in 0..40 {
        if !received.lock().await.is_empty() && !echoes.lock().await.is_empty() {
            break;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let received_msgs = received.lock().await.clone();
    let echoed_msgs = echoes.lock().await.clone();
    client.disconnect().await;

    assert_eq!(received_msgs, vec!["hello via proxy".to_string()]);
    assert_eq!(echoed_msgs, vec!["hello via proxy".to_string()]);
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn websocket_client_without_proxy_connects_directly(#[case] backend: TransportBackend) {
    let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let echo_addr = spawn_echo_server(Arc::clone(&received)).await;

    let config = WebSocketConfig {
        url: format!("ws://{echo_addr}/"),
        headers: vec![],
        heartbeat_interval_secs: None,
        heartbeat_payload: None,
        connect_timeout_ms: Some(2_000),
        reconnect_delay_initial_ms: Some(10),
        reconnect_delay_max_ms: Some(50),
        reconnect_backoff_factor: Some(1.5),
        reconnect_jitter_ms: Some(10),
        reconnect_max_attempts: Some(0),
        heartbeat_timeout_secs: None,
        idle_timeout_ms: None,
        writer_capacity: None,
        backend,
        proxy_url: None,
        max_message_size_bytes: None,
        max_frame_size_bytes: None,
    };

    let handler: MessageHandler = Arc::new(|_| {});
    let client = WebSocketClient::builder()
        .config(config)
        .message_handler(handler)
        .connect()
        .await
        .expect("direct WebSocket connection");
    client
        .send_text("direct fixture".to_string(), None)
        .await
        .unwrap();

    for _ in 0..40 {
        if !received.lock().await.is_empty() {
            break;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let messages = received.lock().await.clone();
    client.disconnect().await;

    assert_eq!(messages, vec!["direct fixture".to_string()]);
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn websocket_client_invalid_proxy_error_redacts_credentials(
    #[case] backend: TransportBackend,
) {
    const SECRET: &str = "invalid-websocket-proxy-secret";
    let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let echo_addr = spawn_echo_server(Arc::clone(&received)).await;

    let config = WebSocketConfig {
        url: format!("ws://{echo_addr}/"),
        headers: vec![],
        heartbeat_interval_secs: None,
        heartbeat_payload: None,
        connect_timeout_ms: Some(2_000),
        reconnect_delay_initial_ms: Some(10),
        reconnect_delay_max_ms: Some(50),
        reconnect_backoff_factor: Some(1.5),
        reconnect_jitter_ms: Some(10),
        reconnect_max_attempts: Some(0),
        heartbeat_timeout_secs: None,
        idle_timeout_ms: None,
        writer_capacity: None,
        backend,
        proxy_url: Some(format!("http://proxy-user:{SECRET}@[::1")),
        max_message_size_bytes: None,
        max_frame_size_bytes: None,
    };

    let handler: MessageHandler = Arc::new(|_| {});
    let error = WebSocketClient::builder()
        .config(config)
        .message_handler(handler)
        .connect()
        .await
        .expect_err("malformed proxy should fail");

    assert!(!error.to_string().contains(SECRET));
    assert!(!error.to_string().contains(&BASE64.encode(SECRET)));
    assert!(received.lock().await.is_empty());
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn websocket_client_unreachable_proxy_error_redacts_credentials(
    #[case] backend: TransportBackend,
) {
    const USERNAME: &str = "proxy-user";
    const SECRET: &str = "unreachable-websocket-proxy-secret";
    let proxy_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let proxy_addr = proxy_listener.local_addr().unwrap();
    drop(proxy_listener);
    let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let echo_addr = spawn_echo_server(Arc::clone(&received)).await;

    let config = WebSocketConfig {
        url: format!("ws://{echo_addr}/"),
        headers: vec![],
        heartbeat_interval_secs: None,
        heartbeat_payload: None,
        connect_timeout_ms: Some(1_000),
        reconnect_delay_initial_ms: Some(10),
        reconnect_delay_max_ms: Some(50),
        reconnect_backoff_factor: Some(1.5),
        reconnect_jitter_ms: Some(10),
        reconnect_max_attempts: Some(0),
        heartbeat_timeout_secs: None,
        idle_timeout_ms: None,
        writer_capacity: None,
        backend,
        proxy_url: Some(format!("http://{USERNAME}:{SECRET}@{proxy_addr}")),
        max_message_size_bytes: None,
        max_frame_size_bytes: None,
    };

    let handler: MessageHandler = Arc::new(|_| {});
    let error = WebSocketClient::builder()
        .config(config)
        .message_handler(handler)
        .connect()
        .await
        .expect_err("unreachable proxy should fail");

    assert!(!error.to_string().contains(SECRET));
    assert!(!error.to_string().contains(&BASE64.encode(SECRET)));
    assert!(
        !error
            .to_string()
            .contains(&BASE64.encode(format!("{USERNAME}:{SECRET}")))
    );
    assert!(received.lock().await.is_empty());
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn websocket_client_rejects_socks_proxy_without_connecting(
    #[case] backend: TransportBackend,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let config = WebSocketConfig {
        url: format!("ws://{addr}/"),
        headers: vec![],
        heartbeat_interval_secs: None,
        heartbeat_payload: None,
        connect_timeout_ms: Some(2_000),
        reconnect_delay_initial_ms: Some(10),
        reconnect_delay_max_ms: Some(50),
        reconnect_backoff_factor: Some(1.5),
        reconnect_jitter_ms: Some(10),
        reconnect_max_attempts: Some(0),
        heartbeat_timeout_secs: None,
        idle_timeout_ms: None,
        writer_capacity: None,
        backend,
        proxy_url: Some("socks5://127.0.0.1:1080".to_string()),
        max_message_size_bytes: None,
        max_frame_size_bytes: None,
    };

    let handler: MessageHandler = Arc::new(|_| {});
    let result = WebSocketClient::builder()
        .config(config)
        .message_handler(handler)
        .connect()
        .await;
    // The connect has already failed, so a direct connection would be queued
    let contacted = listener.accept().now_or_never().is_some();

    assert!(
        matches!(result, Err(TransportError::InvalidUrl(_))),
        "{:?}",
        result.err()
    );
    assert!(!contacted);
}

/// Spawn an echo server that drops the *first* incoming WebSocket
/// connection after the upgrade, then echoes for subsequent connects. Used
/// to drive a forced reconnect.
async fn spawn_one_drop_echo_server(received: Arc<Mutex<Vec<String>>>) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        // First client: complete the handshake then drop immediately
        if let Ok(mut ws) = accept_async(stream).await {
            let _ = ws.close(None).await;
        }

        // Subsequent clients: echo until close
        loop {
            let (stream, _) = match listener.accept().await {
                Ok(pair) => pair,
                Err(_) => break,
            };

            let received = Arc::clone(&received);

            tokio::spawn(async move {
                let mut ws = accept_async(stream).await.expect("ws handshake");
                while let Some(msg) = ws.next().await {
                    match msg {
                        Ok(tungstenite::Message::Text(t)) => {
                            received.lock().await.push(t.to_string());

                            if ws
                                .send(tungstenite::Message::Text(t.clone()))
                                .await
                                .is_err()
                            {
                                break;
                            }
                        }
                        Ok(tungstenite::Message::Close(_)) => break,
                        Ok(_) => {}
                        Err(_) => break,
                    }
                }
            });
        }
    });

    addr
}

/// The client must send `Proxy-Authorization` when `proxy_url` embeds basic
/// auth credentials. Without this assertion, a regression that drops the
/// header would only surface against a real authenticated proxy.
#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn websocket_client_emits_proxy_authorization_header(#[case] backend: TransportBackend) {
    let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let echo_addr = spawn_echo_server(Arc::clone(&received)).await;
    let (proxy_addr, capture) = spawn_connect_proxy(echo_addr).await;

    let proxy_url = format!("http://proxytest:fixture42@{proxy_addr}");

    let config = WebSocketConfig {
        url: format!("ws://{echo_addr}/"),
        headers: vec![],
        heartbeat_interval_secs: None,
        heartbeat_payload: None,
        connect_timeout_ms: Some(5_000),
        reconnect_delay_initial_ms: Some(50),
        reconnect_delay_max_ms: Some(200),
        reconnect_backoff_factor: Some(1.5),
        reconnect_jitter_ms: Some(10),
        reconnect_max_attempts: Some(0),
        heartbeat_timeout_secs: None,
        idle_timeout_ms: None,
        writer_capacity: None,
        backend,
        proxy_url: Some(proxy_url),
        max_message_size_bytes: None,
        max_frame_size_bytes: None,
    };

    let handler: MessageHandler = Arc::new(|_| {});
    let client = WebSocketClient::builder()
        .config(config)
        .message_handler(handler)
        .connect()
        .await
        .expect("connect through authenticated proxy");
    client.disconnect().await;

    let headers = capture.last_headers.lock().await.clone();
    let auth = headers
        .iter()
        .find(|h| h.to_ascii_lowercase().starts_with("proxy-authorization:"))
        .expect("expected Proxy-Authorization header on CONNECT");
    let expected = format!("Basic {}", BASE64.encode("proxytest:fixture42"));
    assert_eq!(
        auth.split_once(':').expect("authorization header").1.trim(),
        expected
    );
}

/// Reconnects must continue to use the configured proxy. The fixture's
/// first WS connection is dropped after the handshake, forcing the client
/// to reconnect; both connect attempts must be observed by the proxy.
#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn websocket_client_reuses_proxy_url_on_reconnect(#[case] backend: TransportBackend) {
    let received: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
    let echo_addr = spawn_one_drop_echo_server(Arc::clone(&received)).await;
    let (proxy_addr, capture) = spawn_connect_proxy(echo_addr).await;

    let config = WebSocketConfig {
        url: format!("ws://{echo_addr}/"),
        headers: vec![],
        heartbeat_interval_secs: None,
        heartbeat_payload: None,
        connect_timeout_ms: Some(5_000),
        reconnect_delay_initial_ms: Some(20),
        reconnect_delay_max_ms: Some(100),
        reconnect_backoff_factor: Some(1.5),
        reconnect_jitter_ms: Some(5),
        reconnect_max_attempts: Some(5),
        heartbeat_timeout_secs: None,
        idle_timeout_ms: None,
        writer_capacity: None,
        backend,
        proxy_url: Some(format!("http://{proxy_addr}")),
        max_message_size_bytes: None,
        max_frame_size_bytes: None,
    };

    let handler: MessageHandler = Arc::new(|_| {});
    let client = WebSocketClient::builder()
        .config(config)
        .message_handler(handler)
        .connect()
        .await
        .expect("initial connect through proxy");

    // Wait for the reconnect to land: the upstream drops the first session,
    // so the client should re-issue CONNECT through the proxy at least once.
    for _ in 0..100 {
        if capture.connect_count.load(Ordering::SeqCst) >= 2 {
            break;
        }

        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let connects = capture.connect_count.load(Ordering::SeqCst);
    client.disconnect().await;
    assert!(
        connects >= 2,
        "expected at least 2 CONNECT requests through proxy after reconnect, was {connects}"
    );
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn header_provider_runs_after_proxy_connect(#[case] backend: TransportBackend) {
    tokio::time::timeout(Duration::from_secs(10), async {
        let upstream = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let target = upstream.local_addr().unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let calls = Arc::new(AtomicUsize::new(0));
        let provider_calls = Arc::clone(&calls);
        let (handler, mut incoming) = nautilus_network::websocket::channel_epoch_message_handler();
        let config = WebSocketConfig::builder()
            .url(format!("ws://{target}/through-proxy"))
            .proxy_url(format!("http://{proxy_addr}"))
            .backend(backend)
            .build()
            .unwrap();

        let mut connect = tokio::spawn(
            WebSocketClient::epoch_builder()
                .config(config)
                .epoch_handler(handler)
                .header_provider(Arc::new(move || {
                    let attempt = provider_calls.fetch_add(1, Ordering::Relaxed) + 1;
                    Ok(vec![(
                        "x-upgrade-attempt".into(),
                        attempt.to_string().into(),
                    )])
                }))
                .connect(),
        );

        let mut client = None;

        for (attempt, reject) in [(1, false), (2, true), (2, false)] {
            let (stream, _) = proxy.accept().await.unwrap();
            let mut request = BufReader::new(stream);
            let mut line = String::new();
            request.read_line(&mut line).await.unwrap();
            assert_eq!(line, format!("CONNECT {target} HTTP/1.1\r\n"));
            loop {
                line.clear();
                assert!(request.read_line(&mut line).await.unwrap() > 0);
                if line == "\r\n" {
                    break;
                }
                assert!(!line.to_ascii_lowercase().starts_with("x-upgrade-attempt:"));
            }
            assert!(request.buffer().is_empty());
            let mut stream = request.into_inner();

            // The test controls release of the CONNECT response after these assertions
            assert_eq!(calls.load(Ordering::Relaxed), attempt - 1);

            if reject {
                stream
                    .write_all(b"HTTP/1.1 503 Unavailable\r\nContent-Length: 0\r\n\r\n")
                    .await
                    .unwrap();
                assert_eq!(stream.read(&mut [0]).await.unwrap(), 0);
                continue;
            }

            stream
                .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                .await
                .unwrap();
            let tunnel = tokio::spawn(async move {
                let mut target = TcpStream::connect(target).await.unwrap();
                let _ = tokio::io::copy_bidirectional(&mut stream, &mut target).await;
            });
            let (stream, _) = upstream.accept().await.unwrap();
            let socket = tokio_tungstenite::accept_hdr_async(
                stream,
                |request: &tungstenite::handshake::server::Request, response| {
                    assert_eq!(request.uri().path(), "/through-proxy");
                    assert_eq!(request.headers()["x-upgrade-attempt"], attempt.to_string());
                    Ok(response)
                },
            )
            .await
            .unwrap();
            assert_eq!(calls.load(Ordering::Relaxed), attempt);

            if attempt == 1 {
                // Keep the first connection live until the startup builder has returned
                client = Some((&mut connect).await.unwrap().unwrap());
            } else {
                let (epoch, event) = incoming.recv().await.unwrap();
                assert_eq!(epoch, 1);
                assert_eq!(
                    event,
                    tungstenite::Message::text(nautilus_network::RECONNECTED)
                );
                client.as_ref().unwrap().disconnect().await;
            }
            drop(socket);
            tunnel.abort();
            let _ = tunnel.await;
        }
        assert_eq!(calls.load(Ordering::Relaxed), 2);
    })
    .await
    .unwrap();
}
