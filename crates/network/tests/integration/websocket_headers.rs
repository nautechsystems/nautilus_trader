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

#![cfg(not(feature = "turmoil"))]
#![cfg(not(all(feature = "simulation", madsim)))]
#![cfg(target_os = "linux")]

use std::{
    collections::BTreeMap,
    net::SocketAddr,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use futures_util::StreamExt;
use nautilus_common::testing::wait_until_async;
use nautilus_core::string::secret::SecretString;
use nautilus_network::{
    ratelimiter::{RateLimiter, clock::MonotonicClock, quota::Quota},
    transport::TransportError,
    websocket::{
        AuthTracker, HeaderProvider, InitialConnectRetryPolicy, TransportBackend, WebSocketClient,
        WebSocketConfig, auth::AuthState,
    },
};
use rstest::rstest;
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    sync::{Notify, mpsc},
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{Message as WsMessage, handshake::server},
};
use ustr::Ustr;

type HeaderMap = BTreeMap<String, Vec<String>>;

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

fn test_config(
    url: String,
    backend: TransportBackend,
    headers: Vec<(String, String)>,
    proxy_url: Option<String>,
    reconnect_max_attempts: Option<u32>,
) -> WebSocketConfig {
    WebSocketConfig {
        url,
        headers,
        heartbeat_interval_secs: None,
        heartbeat_payload: None,
        connect_timeout_ms: Some(2_000),
        reconnect_delay_initial_ms: Some(25),
        reconnect_delay_max_ms: Some(50),
        reconnect_backoff_factor: Some(1.0),
        reconnect_jitter_ms: Some(0),
        reconnect_max_attempts,
        heartbeat_timeout_secs: None,
        idle_timeout_ms: None,
        writer_capacity: None,
        backend,
        proxy_url,
        max_message_size_bytes: None,
        max_frame_size_bytes: None,
    }
}

fn capture_request_headers(request: &server::Request) -> HeaderMap {
    let mut map: HeaderMap = BTreeMap::new();

    for (name, value) in request.headers() {
        let key = name.as_str().to_ascii_lowercase();
        let val = std::str::from_utf8(value.as_bytes()).unwrap().to_string();
        map.entry(key).or_default().push(val);
    }

    map
}

async fn spawn_header_capturing_ws_server() -> (
    SocketAddr,
    mpsc::UnboundedReceiver<HeaderMap>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (header_tx, header_rx) = mpsc::unbounded_channel();

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };

            let header_tx = header_tx.clone();

            tokio::spawn(async move {
                let Ok(mut ws) = accept_hdr_async(
                    stream,
                    move |request: &server::Request, response: server::Response| {
                        let _ = header_tx.send(capture_request_headers(request));
                        Ok(response)
                    },
                )
                .await
                else {
                    return;
                };

                while let Some(Ok(msg)) = ws.next().await {
                    if matches!(&msg, WsMessage::Text(text) if text.as_str() == "close-now") {
                        let _ = ws.close(None).await;
                        break;
                    }
                }
            });
        }
    });

    (addr, header_rx, handle)
}

async fn spawn_gated_connect_proxy(
    upstream: SocketAddr,
    reject_status: Option<u16>,
) -> (
    SocketAddr,
    mpsc::UnboundedReceiver<()>,
    Arc<Notify>,
    tokio::task::JoinHandle<()>,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (connect_seen_tx, connect_seen_rx) = mpsc::unbounded_channel();
    let release_gate = Arc::new(Notify::new());
    let release_loop = Arc::clone(&release_gate);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                break;
            };

            let connect_seen_tx = connect_seen_tx.clone();
            let release = Arc::clone(&release_loop);

            tokio::spawn(async move {
                let (read_half, mut write_half) = stream.into_split();
                let mut reader = BufReader::new(read_half);

                let mut line = String::new();
                if reader.read_line(&mut line).await.unwrap_or(0) == 0 {
                    return;
                }

                loop {
                    line.clear();
                    let n = reader.read_line(&mut line).await.unwrap_or(0);
                    if n == 0 || line == "\r\n" {
                        break;
                    }
                }

                let _ = connect_seen_tx.send(());
                release.notified().await;

                if let Some(status) = reject_status {
                    let response = format!("HTTP/1.1 {status} Proxy Rejected\r\n\r\n");
                    let _ = write_half.write_all(response.as_bytes()).await;
                    let _ = write_half.flush().await;
                    return;
                }

                let Ok(mut upstream_stream) = TcpStream::connect(upstream).await else {
                    return;
                };

                if write_half
                    .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                    .await
                    .is_err()
                {
                    return;
                }

                let _ = write_half.flush().await;

                let (mut up_read, mut up_write) = upstream_stream.split();
                let mut client_read = reader.into_inner();

                let c2u = async {
                    let mut buf = [0_u8; 4096];
                    loop {
                        let n = client_read.read(&mut buf).await?;
                        if n == 0 {
                            break;
                        }

                        up_write.write_all(&buf[..n]).await?;
                    }

                    Ok::<_, std::io::Error>(())
                };

                let u2c = async {
                    let mut buf = [0_u8; 4096];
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
                    _ = c2u => {}
                    _ = u2c => {}
                }
            });
        }
    });

    (addr, connect_seen_rx, release_gate, handle)
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn test_header_provider_waits_for_proxy_connect_and_skips_on_rejection(
    #[case] backend: TransportBackend,
) {
    let (ws_addr, mut header_rx, ws_task) = spawn_header_capturing_ws_server().await;
    let (proxy_addr, mut connect_seen_rx, release_gate, proxy_task) =
        spawn_gated_connect_proxy(ws_addr, None).await;

    let provider_calls = Arc::new(AtomicUsize::new(0));
    let provider_calls_cb = Arc::clone(&provider_calls);
    let provider: HeaderProvider = Arc::new(move || {
        let n = provider_calls_cb.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(vec![(
            "X-Signed-Attempt".to_string(),
            SecretString::from(format!("attempt-{n}")),
        )])
    });

    let config = test_config(
        format!("ws://{ws_addr}/ws"),
        backend,
        vec![("X-Static".into(), "keep".into())],
        Some(format!("http://{proxy_addr}")),
        None,
    );

    let connect_task = tokio::spawn(async move {
        WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .header_provider(provider)
            .connect()
            .await
    });

    tokio::time::timeout(TEST_TIMEOUT, connect_seen_rx.recv())
        .await
        .expect("proxy should receive CONNECT")
        .expect("proxy channel open");

    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        0,
        "provider must not run before proxy CONNECT completes"
    );

    release_gate.notify_one();

    let client = tokio::time::timeout(TEST_TIMEOUT, connect_task)
        .await
        .expect("connect should finish after proxy release")
        .unwrap()
        .unwrap();

    let headers = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
    assert_eq!(headers.get("x-static"), Some(&vec!["keep".to_string()]));
    assert_eq!(
        headers.get("x-signed-attempt"),
        Some(&vec!["attempt-1".to_string()])
    );

    client.disconnect().await;
    proxy_task.abort();

    // Proxy rejection must fail before calling the provider
    let (reject_proxy_addr, mut reject_seen_rx, reject_release, reject_proxy_task) =
        spawn_gated_connect_proxy(ws_addr, Some(407)).await;
    let reject_calls = Arc::new(AtomicUsize::new(0));
    let reject_calls_cb = Arc::clone(&reject_calls);
    let reject_provider: HeaderProvider = Arc::new(move || {
        reject_calls_cb.fetch_add(1, Ordering::SeqCst);
        Ok(vec![("X-Never".to_string(), SecretString::from("unused"))])
    });

    let reject_config = test_config(
        format!("ws://{ws_addr}/ws"),
        backend,
        vec![],
        Some(format!("http://{reject_proxy_addr}")),
        None,
    );

    let reject_task = tokio::spawn(async move {
        WebSocketClient::builder()
            .config(reject_config)
            .message_handler(Arc::new(|_| {}))
            .header_provider(reject_provider)
            .connect()
            .await
    });

    tokio::time::timeout(TEST_TIMEOUT, reject_seen_rx.recv())
        .await
        .unwrap()
        .unwrap();
    reject_release.notify_one();

    let err = tokio::time::timeout(TEST_TIMEOUT, reject_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap_err();
    assert!(
        matches!(err, TransportError::ProxyConnectRejected(407)),
        "expected ProxyConnectRejected(407), was {err:?}"
    );
    assert_eq!(
        reject_calls.load(Ordering::SeqCst),
        0,
        "provider must not run when proxy CONNECT fails"
    );

    reject_proxy_task.abort();
    ws_task.abort();
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test(start_paused = true)]
async fn test_header_provider_runs_after_connection_rate_limit(#[case] backend: TransportBackend) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = listener.local_addr().unwrap();
    let accepted = Arc::new(AtomicUsize::new(0));
    let accepted_server = Arc::clone(&accepted);
    let (header_tx, mut header_rx) = mpsc::unbounded_channel();

    let ws_task = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();
        accepted_server.fetch_add(1, Ordering::SeqCst);

        let _ws = accept_hdr_async(
            stream,
            move |request: &server::Request, response: server::Response| {
                let _ = header_tx.send(capture_request_headers(request));
                Ok(response)
            },
        )
        .await
        .unwrap();

        std::future::pending::<()>().await;
    });

    let key = Ustr::from("ws-connect");
    let quota = Quota::with_period(Duration::from_secs(1)).unwrap();

    let limiter = Arc::new(RateLimiter::<Ustr, MonotonicClock>::new_with_quota(
        None,
        vec![(key, quota)],
    ));

    limiter.await_keys_ready(Some(&[key])).await.unwrap();

    let started = tokio::time::Instant::now();
    let provider_calls = Arc::new(AtomicUsize::new(0));
    let provider_calls_cb = Arc::clone(&provider_calls);
    let elapsed_at_provider_ms = Arc::new(AtomicUsize::new(0));
    let elapsed_at_provider_ms_cb = Arc::clone(&elapsed_at_provider_ms);

    let provider: HeaderProvider = Arc::new(move || {
        let elapsed_ms = usize::try_from(started.elapsed().as_millis()).unwrap_or(usize::MAX);
        elapsed_at_provider_ms_cb.store(elapsed_ms, Ordering::SeqCst);
        let n = provider_calls_cb.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(vec![(
            "X-Quota-Call".to_string(),
            SecretString::from(n.to_string()),
        )])
    });

    let config = test_config(format!("ws://{ws_addr}/ws"), backend, vec![], None, None);
    let connect = WebSocketClient::builder()
        .config(config)
        .message_handler(Arc::new(|_| {}))
        .connection_rate_limiter(Arc::clone(&limiter))
        .connection_rate_keys(Arc::from([key]))
        .header_provider(provider)
        .connect();
    tokio::pin!(connect);

    assert!(futures_util::poll!(&mut connect).is_pending());
    tokio::time::advance(Duration::from_millis(900)).await;
    tokio::task::yield_now().await;
    assert!(futures_util::poll!(&mut connect).is_pending());
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        0,
        "TCP connect must not start while awaiting connection quota"
    );
    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        0,
        "provider must not run while awaiting connection quota"
    );

    tokio::time::advance(Duration::from_millis(100)).await;
    tokio::task::yield_now().await;

    // Poll once on the paused clock so connect consumes the replenished permit before resuming time
    let post_refill = futures_util::poll!(&mut connect);
    let keys = [key];
    let next_permit = limiter.await_keys_ready(Some(&keys));
    tokio::pin!(next_permit);
    assert!(
        futures_util::poll!(&mut next_permit).is_pending(),
        "connection attempt must consume the replenished rate-limit permit"
    );

    tokio::time::resume();

    let client = match post_refill {
        std::task::Poll::Ready(result) => result.unwrap(),
        std::task::Poll::Pending => tokio::time::timeout(TEST_TIMEOUT, connect)
            .await
            .unwrap()
            .unwrap(),
    };

    let headers = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(accepted.load(Ordering::SeqCst), 1);
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);
    assert!(
        elapsed_at_provider_ms.load(Ordering::SeqCst) >= 1_000,
        "provider ran before the 1s connection quota elapsed"
    );
    assert_eq!(headers.get("x-quota-call"), Some(&vec!["1".to_string()]));

    client.disconnect().await;
    ws_task.abort();
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn test_header_provider_refreshes_on_startup_retries(#[case] backend: TransportBackend) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (header_tx, mut header_rx) = mpsc::unbounded_channel();

    let server_task = tokio::spawn(async move {
        // Attempt 1: capture raw HTTP upgrade headers and reply with retryable 503
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buf = Vec::new();
        let mut chunk = [0_u8; 1024];
        while !buf.windows(4).any(|w| w == b"\r\n\r\n") {
            let n = stream.read(&mut chunk).await.unwrap();
            if n == 0 {
                break;
            }

            buf.extend_from_slice(&chunk[..n]);
        }

        let mut first_headers: HeaderMap = BTreeMap::new();
        let req_text = String::from_utf8_lossy(&buf);
        for line in req_text.lines().skip(1) {
            if let Some((name, value)) = line.split_once(':') {
                first_headers
                    .entry(name.trim().to_ascii_lowercase())
                    .or_default()
                    .push(value.trim().to_string());
            }
        }

        let _ = header_tx.send(first_headers);
        let _ = stream
            .write_all(b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n")
            .await;
        drop(stream);

        // Attempt 2: accept upgrade and capture headers
        let (stream, _) = listener.accept().await.unwrap();

        let _ws = accept_hdr_async(
            stream,
            move |request: &server::Request, response: server::Response| {
                let _ = header_tx.send(capture_request_headers(request));
                Ok(response)
            },
        )
        .await
        .unwrap();

        std::future::pending::<()>().await;
    });

    let attempt = Arc::new(AtomicUsize::new(0));
    let attempt_cb = Arc::clone(&attempt);
    let provider: HeaderProvider = Arc::new(move || {
        let n = attempt_cb.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(vec![
            ("X-Attempt".to_string(), SecretString::from(n.to_string())),
            ("X-Sig".to_string(), SecretString::from(format!("sig-{n}"))),
        ])
    });

    let policy = InitialConnectRetryPolicy {
        max_attempts: NonZeroU32::new(2).unwrap(),
        delay_initial: Duration::from_millis(10),
        delay_max: Duration::from_millis(10),
        backoff_factor: 1.0,
        jitter_ms: 0,
    };

    let config = test_config(format!("ws://{addr}/ws"), backend, vec![], None, None);
    let client = WebSocketClient::builder()
        .config(config)
        .message_handler(Arc::new(|_| {}))
        .initial_connect_retry_policy(policy)
        .header_provider(provider)
        .connect()
        .await
        .unwrap();

    let first = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let second = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(attempt.load(Ordering::SeqCst), 2);
    assert_eq!(first.get("x-attempt"), Some(&vec!["1".to_string()]));
    assert_eq!(first.get("x-sig"), Some(&vec!["sig-1".to_string()]));
    assert_eq!(second.get("x-attempt"), Some(&vec!["2".to_string()]));
    assert_eq!(second.get("x-sig"), Some(&vec!["sig-2".to_string()]));

    client.disconnect().await;
    server_task.abort();
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn test_header_provider_reconnect_precedence_shadowing_and_ephemerality(
    #[case] backend: TransportBackend,
) {
    let (ws_addr, mut header_rx, ws_task) = spawn_header_capturing_ws_server().await;
    let call_count = Arc::new(AtomicUsize::new(0));
    let call_count_cb = Arc::clone(&call_count);
    let provider: HeaderProvider = Arc::new(move || {
        let n = call_count_cb.fetch_add(1, Ordering::SeqCst) + 1;
        if n <= 2 {
            Ok(vec![
                (
                    "x-auth".to_string(),
                    SecretString::from(format!("fresh-{n}")),
                ),
                ("X-Sig".to_string(), SecretString::from(format!("sig-{n}"))),
            ])
        } else {
            Ok(Vec::new())
        }
    });

    let config = test_config(
        format!("ws://{ws_addr}/ws"),
        backend,
        vec![
            ("X-Static".into(), "initial-static".into()),
            ("X-Auth".into(), "stale-base".into()),
        ],
        None,
        None,
    );

    let client = WebSocketClient::epoch_builder()
        .config(config)
        .epoch_handler(Arc::new(|_, _| {}))
        .header_provider(provider)
        .connect()
        .await
        .unwrap();

    let initial = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        initial.get("x-static"),
        Some(&vec!["initial-static".to_string()])
    );
    assert_eq!(initial.get("x-auth"), Some(&vec!["fresh-1".to_string()]));
    assert_eq!(initial.get("x-sig"), Some(&vec!["sig-1".to_string()]));

    let reconnect_headers = client.reconnect_headers();
    reconnect_headers
        .update("X-Static", "updated-static")
        .unwrap();
    reconnect_headers.update("X-Auth", "shadowed-auth").unwrap();

    client.send_text("close-now".into(), None).await.unwrap();
    let reconnect_1 = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reconnect_1.get("x-static"),
        Some(&vec!["updated-static".to_string()])
    );
    assert_eq!(
        reconnect_1.get("x-auth"),
        Some(&vec!["fresh-2".to_string()])
    );
    assert_eq!(reconnect_1.get("x-sig"), Some(&vec!["sig-2".to_string()]));

    wait_until_async(
        || async { client.is_active() && client.connection_epoch() >= 1 },
        TEST_TIMEOUT,
    )
    .await;

    // Third attempt returns empty batch: prior provider headers must not have been persisted
    client.send_text("close-now".into(), None).await.unwrap();
    let reconnect_2 = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        reconnect_2.get("x-static"),
        Some(&vec!["updated-static".to_string()])
    );
    assert_eq!(
        reconnect_2.get("x-auth"),
        Some(&vec!["shadowed-auth".to_string()])
    );
    assert_eq!(reconnect_2.get("x-sig"), None);

    client.disconnect().await;
    ws_task.abort();
}

#[rstest]
#[case::tungstenite_invalid_name(
    TransportBackend::Tungstenite,
    "invalid name",
    "value",
    false,
    false
)]
#[case::tungstenite_invalid_value(
    TransportBackend::Tungstenite,
    "X-Auth",
    "bad\r\nvalue",
    false,
    false
)]
#[case::tungstenite_reserved_host(
    TransportBackend::Tungstenite,
    "Host",
    "evil.example",
    false,
    false
)]
#[case::tungstenite_reserved_key(
    TransportBackend::Tungstenite,
    "Sec-WebSocket-Key",
    "abc",
    false,
    false
)]
#[case::tungstenite_reserved_cl(TransportBackend::Tungstenite, "Content-Length", "0", false, false)]
#[case::tungstenite_reserved_te(
    TransportBackend::Tungstenite,
    "Transfer-Encoding",
    "chunked",
    false,
    false
)]
#[case::tungstenite_duplicate(TransportBackend::Tungstenite, "X-Auth", "one", true, false)]
#[case::tungstenite_provider_err(TransportBackend::Tungstenite, "", "", false, true)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo_invalid_name(TransportBackend::Sockudo, "invalid name", "value", false, false)
)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo_invalid_value(TransportBackend::Sockudo, "X-Auth", "bad\r\nvalue", false, false)
)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo_reserved_host(TransportBackend::Sockudo, "Host", "evil.example", false, false)
)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo_reserved_key(
        TransportBackend::Sockudo,
        "Sec-WebSocket-Key",
        "abc",
        false,
        false
    )
)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo_reserved_cl(TransportBackend::Sockudo, "Content-Length", "0", false, false)
)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo_reserved_te(
        TransportBackend::Sockudo,
        "Transfer-Encoding",
        "chunked",
        false,
        false
    )
)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo_duplicate(TransportBackend::Sockudo, "X-Auth", "one", true, false)
)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo_provider_err(TransportBackend::Sockudo, "", "", false, true)
)]
#[tokio::test]
async fn test_header_provider_validation_and_failure_send_no_bytes(
    #[case] backend: TransportBackend,
    #[case] name: &'static str,
    #[case] value: &'static str,
    #[case] duplicate: bool,
    #[case] return_err: bool,
) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (bytes_tx, mut bytes_rx) = mpsc::unbounded_channel();

    let server_task = tokio::spawn(async move {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };

        let mut buf = Vec::new();
        let _ = stream.read_to_end(&mut buf).await;
        let _ = bytes_tx.send(buf.len());
    });

    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let provider: HeaderProvider = Arc::new(move || {
        calls_cb.fetch_add(1, Ordering::SeqCst);

        if return_err {
            return Err("synthetic provider failure");
        }

        let mut batch = vec![(name.to_string(), SecretString::from(value))];
        if duplicate {
            batch.push((name.to_ascii_lowercase(), SecretString::from("two")));
        }

        Ok(batch)
    });

    let policy = InitialConnectRetryPolicy {
        max_attempts: NonZeroU32::new(3).unwrap(),
        delay_initial: Duration::from_millis(10),
        delay_max: Duration::from_millis(10),
        backoff_factor: 1.0,
        jitter_ms: 0,
    };

    let config = test_config(format!("ws://{addr}/ws"), backend, vec![], None, None);
    let err = WebSocketClient::builder()
        .config(config)
        .message_handler(Arc::new(|_| {}))
        .initial_connect_retry_policy(policy)
        .header_provider(provider)
        .connect()
        .await
        .unwrap_err();

    let received_bytes = tokio::time::timeout(TEST_TIMEOUT, bytes_rx.recv())
        .await
        .unwrap()
        .unwrap();

    assert_eq!(received_bytes, 0, "no HTTP upgrade bytes may be written");
    assert_eq!(
        calls.load(Ordering::SeqCst),
        1,
        "provider failure or validation error must not retry initial connect"
    );
    assert!(
        matches!(err, TransportError::Handshake(_)),
        "expected Handshake error, was {err:?}"
    );
    assert_eq!(err.redacted_message(), "handshake failed");

    server_task.abort();
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn test_header_provider_reconnect_accounting_and_contract_violation_close(
    #[case] backend: TransportBackend,
) {
    let (ws_addr, mut header_rx, ws_task) = spawn_header_capturing_ws_server().await;

    // 1. reconnect_max_attempts: Some(2) with provider Err on reconnect runs 2 attempts then closes
    let calls = Arc::new(AtomicUsize::new(0));
    let calls_cb = Arc::clone(&calls);
    let provider: HeaderProvider = Arc::new(move || {
        let n = calls_cb.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            Ok(vec![("X-Auth".to_string(), SecretString::from("ok-1"))])
        } else {
            Err("transient provider failure")
        }
    });

    let config = test_config(format!("ws://{ws_addr}/ws"), backend, vec![], None, Some(2));
    let client = WebSocketClient::builder()
        .config(config)
        .message_handler(Arc::new(|_| {}))
        .header_provider(provider)
        .connect()
        .await
        .unwrap();
    let tracker = AuthTracker::new();
    let _rx = tracker.begin();
    tracker.succeed();
    client.set_auth_tracker(tracker.clone(), false);

    let _ = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();
    client.send_text("close-now".into(), None).await.unwrap();

    wait_until_async(|| async { client.is_closed() }, TEST_TIMEOUT).await;
    assert_eq!(calls.load(Ordering::SeqCst), 3);
    assert_eq!(tracker.auth_state(), AuthState::Failed);
    client.disconnect().await;

    // 2. reconnect_max_attempts: Some(0) closes without invoking provider on reconnect
    let zero_calls = Arc::new(AtomicUsize::new(0));
    let zero_calls_cb = Arc::clone(&zero_calls);
    let zero_provider: HeaderProvider = Arc::new(move || {
        zero_calls_cb.fetch_add(1, Ordering::SeqCst);
        Ok(vec![("X-Auth".to_string(), SecretString::from("ok-zero"))])
    });

    let zero_config = test_config(format!("ws://{ws_addr}/ws"), backend, vec![], None, Some(0));
    let zero_client = WebSocketClient::builder()
        .config(zero_config)
        .message_handler(Arc::new(|_| {}))
        .header_provider(zero_provider)
        .connect()
        .await
        .unwrap();
    let _ = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();
    zero_client
        .send_text("close-now".into(), None)
        .await
        .unwrap();

    wait_until_async(|| async { zero_client.is_closed() }, TEST_TIMEOUT).await;
    assert_eq!(zero_calls.load(Ordering::SeqCst), 1);
    zero_client.disconnect().await;

    // 3. Invalid/reserved provider header on reconnect closes immediately even with unlimited attempts
    let bad_calls = Arc::new(AtomicUsize::new(0));
    let bad_calls_cb = Arc::clone(&bad_calls);
    let bad_provider: HeaderProvider = Arc::new(move || {
        let n = bad_calls_cb.fetch_add(1, Ordering::SeqCst) + 1;
        if n == 1 {
            Ok(vec![("X-Auth".to_string(), SecretString::from("ok-bad"))])
        } else {
            Ok(vec![("Host".to_string(), SecretString::from("forbidden"))])
        }
    });

    let bad_config = test_config(format!("ws://{ws_addr}/ws"), backend, vec![], None, None);
    let bad_client = WebSocketClient::builder()
        .config(bad_config)
        .message_handler(Arc::new(|_| {}))
        .header_provider(bad_provider)
        .connect()
        .await
        .unwrap();
    let bad_tracker = AuthTracker::new();
    let _rx = bad_tracker.begin();
    bad_tracker.succeed();
    bad_client.set_auth_tracker(bad_tracker.clone(), false);

    let _ = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();
    bad_client
        .send_text("close-now".into(), None)
        .await
        .unwrap();

    wait_until_async(|| async { bad_client.is_closed() }, TEST_TIMEOUT).await;
    assert_eq!(bad_calls.load(Ordering::SeqCst), 2);
    assert_eq!(bad_tracker.auth_state(), AuthState::Failed);
    bad_client.disconnect().await;

    ws_task.abort();
}

#[rstest]
#[case::tungstenite(TransportBackend::Tungstenite)]
#[cfg_attr(
    feature = "transport-sockudo",
    case::sockudo(TransportBackend::Sockudo)
)]
#[tokio::test]
async fn test_header_provider_disconnect_during_proxy_reconnect_aborts_cleanly(
    #[case] backend: TransportBackend,
) {
    let (ws_addr, mut header_rx, ws_task) = spawn_header_capturing_ws_server().await;
    let (proxy_addr, mut connect_seen_rx, release_gate, proxy_task) =
        spawn_gated_connect_proxy(ws_addr, None).await;

    let provider_calls = Arc::new(AtomicUsize::new(0));
    let provider_calls_cb = Arc::clone(&provider_calls);
    let provider: HeaderProvider = Arc::new(move || {
        let n = provider_calls_cb.fetch_add(1, Ordering::SeqCst) + 1;
        Ok(vec![(
            "X-Auth".to_string(),
            SecretString::from(format!("tok-{n}")),
        )])
    });

    let config = test_config(
        format!("ws://{ws_addr}/ws"),
        backend,
        vec![],
        Some(format!("http://{proxy_addr}")),
        None,
    );

    let connect_task = tokio::spawn(async move {
        WebSocketClient::builder()
            .config(config)
            .message_handler(Arc::new(|_| {}))
            .header_provider(provider)
            .connect()
            .await
    });

    tokio::time::timeout(TEST_TIMEOUT, connect_seen_rx.recv())
        .await
        .unwrap()
        .unwrap();
    release_gate.notify_one();

    let client = tokio::time::timeout(TEST_TIMEOUT, connect_task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    let _ = tokio::time::timeout(TEST_TIMEOUT, header_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(provider_calls.load(Ordering::SeqCst), 1);

    // Trigger reconnect; hold the proxy CONNECT gate while disconnecting
    client.send_text("close-now".into(), None).await.unwrap();
    tokio::time::timeout(TEST_TIMEOUT, connect_seen_rx.recv())
        .await
        .unwrap()
        .unwrap();

    client.disconnect().await;
    release_gate.notify_one();

    assert!(client.is_disconnected());
    assert_eq!(
        provider_calls.load(Ordering::SeqCst),
        1,
        "provider must not run for a reconnect aborted by disconnect"
    );

    proxy_task.abort();
    ws_task.abort();
}
