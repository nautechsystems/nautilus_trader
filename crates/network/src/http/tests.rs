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

//! HTTP wire behavior and connection lifecycle regressions.

use std::{
    collections::HashMap,
    io::{self, ErrorKind},
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use bytes::Bytes;
use futures_util::FutureExt;
use http::Method;
use nautilus_cryptography::providers::cryptographic_provider;
use rstest::rstest;
use socket2::{Domain, Protocol, Socket, Type};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    HttpClient, HttpClientError, HttpRedirectPolicy, HttpResponse,
    client::content_encoding_tests::gzip,
};

#[rstest]
#[case(301)]
#[case(302)]
#[case(303)]
#[case(307)]
#[case(308)]
#[tokio::test]
async fn rejected_redirect_preserves_response_without_contacting_destination(#[case] status: u16) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = destination.local_addr().unwrap();
    let destination_requests = Arc::new(AtomicUsize::new(0));
    let requests = Arc::clone(&destination_requests);

    let destination_task = tokio::spawn(async move {
        let (mut stream, _) = destination.accept().await.unwrap();
        requests.fetch_add(1, Ordering::SeqCst);
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    });

    let origin_task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let headers = read_headers(&mut stream).await;
        let mut body = [0; 7];
        stream.read_exact(&mut body).await.unwrap();
        stream
            .write_all(format!("HTTP/1.1 {status} Redirect\r\nContent-Length: 4\r\nLocation: http://{target}/next\r\n\r\nstop").as_bytes())
            .await
            .unwrap();
        (headers, body)
    });

    let client = HttpClient::builder()
        .redirect_policy(HttpRedirectPolicy::Reject)
        .headers(HashMap::from([("x-api-key".into(), "test-key".into())]))
        .header_keys(vec!["location".into()])
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    let response = send(
        &client,
        Method::POST,
        format!("http://{addr}/start"),
        Some(b"payload".to_vec()),
    )
    .await
    .unwrap();
    let (headers, body) = origin_task.await.unwrap();
    destination_task.abort();

    assert_eq!(response.status.as_u16(), status);
    assert_eq!(response.body.as_ref(), b"stop");
    assert_eq!(
        response.headers,
        HashMap::from([("location".into(), format!("http://{target}/next"))])
    );
    assert!(headers.starts_with("POST /start HTTP/1.1\r\n"));
    assert!(headers.contains("\r\nx-api-key: test-key\r\n"));
    assert_eq!(&body, b"payload");
    assert_eq!(destination_requests.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn pooled_requests_consume_complete_bodies() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        for _ in 0..3 {
            let request = read_headers(&mut stream).await;
            assert!(request.starts_with("GET /pool?asset=BTC HTTP/1.1\r\n"));
            stream.write_all(b"HTTP/1.1 206 Partial Content\r\nTransfer-Encoding: chunked\r\nX-Receipt: receipt-53\r\n\r\n3\r\nabc\r\n4\r\ndefg\r\n0\r\n\r\n").await.unwrap();
        }
    });

    let client = HttpClient::builder()
        .header_keys(vec!["x-receipt".into()])
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    for _ in 0..3 {
        let response = send(
            &client,
            Method::GET,
            format!("http://{addr}/pool?asset=BTC"),
            None,
        )
        .await
        .unwrap();
        assert_eq!(response.status.as_u16(), 206);
        assert_eq!(
            response.headers,
            HashMap::from([("x-receipt".into(), "receipt-53".into())])
        );
        assert_eq!(response.body, Bytes::from_static(b"abcdefg"));
    }

    peer.await.unwrap();
}

#[rstest]
#[case::moved(301, "POST", "GET", false)]
#[case::found(302, "POST", "GET", false)]
#[case::see_other(303, "PUT", "GET", false)]
#[case::temporary(307, "POST", "POST", true)]
#[case::permanent(308, "PUT", "PUT", true)]
#[case::put_found(302, "PUT", "PUT", true)]
#[tokio::test]
async fn same_origin_redirect_method_body_and_credentials_match(
    #[case] status: u16,
    #[case] initial: &str,
    #[case] redirected: &str,
    #[case] retained: bool,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        let mut body = [0; 7];
        stream.read_exact(&mut body).await.unwrap();
        assert_eq!(&body, b"payload");
        stream.write_all(format!("HTTP/1.1 {status} Redirect\r\nContent-Length: 0\r\nConnection: close\r\nLocation: /next\r\n\r\n").as_bytes()).await.unwrap();
        let (mut stream, _) = listener.accept().await.unwrap();
        let headers = read_headers(&mut stream).await;
        let mut body = Vec::new();
        if retained {
            body.resize(7, 0);
            stream.read_exact(&mut body).await.unwrap();
        }

        stream
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        (headers, body)
    });

    let defaults = HashMap::from([
        ("authorization".into(), "Bearer private-27".into()),
        ("cookie".into(), "session=private-91".into()),
        ("x-venue-apikey".into(), "private-53".into()),
        ("content-type".into(), "application/octet-stream".into()),
    ]);
    let client = HttpClient::builder()
        .headers(defaults)
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    let response = send(
        &client,
        initial.parse().unwrap(),
        format!("http://{addr}/start#fragment"),
        Some(b"payload".to_vec()),
    )
    .await
    .unwrap();
    let (headers, body) = peer.await.unwrap();

    assert_eq!(response.status.as_u16(), 201);
    assert_eq!(response.body, Bytes::from_static(b"ok"));
    assert_eq!(response.headers, HashMap::new());
    assert!(
        headers.starts_with(&format!("{redirected} /next HTTP/1.1\r\n")),
        "{headers}"
    );
    assert_eq!(
        header_value(&headers, "authorization"),
        Some("Bearer private-27")
    );
    assert_eq!(header_value(&headers, "cookie"), Some("session=private-91"));
    assert_eq!(header_value(&headers, "x-venue-apikey"), Some("private-53"));
    assert_eq!(
        header_value(&headers, "content-type"),
        retained.then_some("application/octet-stream")
    );
    assert_eq!(
        body,
        if retained {
            b"payload".to_vec()
        } else {
            vec![]
        }
    );
}

#[rstest]
#[case(301)]
#[case(302)]
#[case(303)]
#[case(307)]
#[case(308)]
#[tokio::test]
async fn cross_origin_redirect_with_body_fails_without_contacting_destination(#[case] status: u16) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = destination.local_addr().unwrap();

    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        let mut body = [0; 7];
        stream.read_exact(&mut body).await.unwrap();
        stream.write_all(format!("HTTP/1.1 {status} Redirect\r\nContent-Length: 0\r\nLocation: http://{target}/next\r\n\r\n").as_bytes()).await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    let result = send(
        &client,
        Method::POST,
        format!("http://{addr}/start"),
        Some(b"payload".to_vec()),
    )
    .await;
    peer.await.unwrap();
    // The request has already failed, so a connection to the destination would be queued
    let contacted = destination.accept().now_or_never().is_some();

    assert!(
        matches!(result, Err(HttpClientError::Error(ref message)) if message == "cross-origin redirect of a request with a body"),
        "{result:?}"
    );
    assert!(!contacted);
}

#[tokio::test]
async fn cross_origin_redirect_retains_only_allowed_headers() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let target = destination.local_addr().unwrap();

    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream.write_all(format!("HTTP/1.1 302 Found\r\nContent-Length: 0\r\nLocation: http://{target}/next\r\n\r\n").as_bytes()).await.unwrap();
        // A later same-origin hop must not restore what the cross-origin hop removed
        let (mut stream, _) = destination.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream.write_all(b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\nLocation: /final\r\n\r\n").await.unwrap();
        let (mut stream, _) = destination.accept().await.unwrap();
        let headers = read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        headers
    });

    let defaults = HashMap::from([
        ("authorization".into(), "Bearer private-27".into()),
        ("cookie".into(), "session=private-91".into()),
        ("x-venue-apikey".into(), "private-53".into()),
        ("x-venue-signature".into(), "private-67".into()),
        ("user-agent".into(), "client-41".into()),
    ]);
    let client = HttpClient::builder()
        .headers(defaults)
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    let response = send(&client, Method::GET, format!("http://{addr}/start"), None)
        .await
        .unwrap();
    let headers = peer.await.unwrap();
    let mut sent: Vec<_> = headers
        .lines()
        .skip(1)
        .filter_map(|line| line.split_once(':'))
        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim().to_string()))
        .collect();
    sent.sort();

    assert_eq!(response.status.as_u16(), 200);
    assert!(headers.starts_with("GET /final HTTP/1.1\r\n"), "{headers}");
    assert_eq!(
        sent,
        vec![
            ("accept".to_string(), "*/*".to_string()),
            ("accept-encoding".to_string(), "gzip".to_string()),
            ("host".to_string(), target.to_string()),
            ("referer".to_string(), format!("http://{target}/next")),
            ("user-agent".to_string(), "client-41".to_string()),
        ]
    );
}

#[rstest]
#[case::same_origin(true)]
#[case::cross_origin(false)]
#[tokio::test]
async fn redirect_referer_matches_origin(
    #[case] same_origin: bool,
    #[values(false, true)] initial_referer: bool,
    #[values(false, true)] intermediate: bool,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let destination = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();

    let target = if same_origin {
        addr
    } else {
        destination.local_addr().unwrap()
    };

    let peer = tokio::spawn(async move {
        let mut origin_headers = Vec::new();

        for step in 0..=usize::from(intermediate) {
            let (mut stream, _) = listener.accept().await.unwrap();
            origin_headers.push(read_headers(&mut stream).await);

            let location = if intermediate && step == 0 {
                "/continue?signature=SECRET".to_string()
            } else {
                format!("http://{target}/next")
            };

            stream.write_all(format!("HTTP/1.1 302 Found\r\nContent-Length: 0\r\nConnection: close\r\nLocation: {location}\r\n\r\n").as_bytes()).await.unwrap();
        }

        let destination = if same_origin { listener } else { destination };
        let (mut stream, _) = destination.accept().await.unwrap();
        let headers = read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 201 Created\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        (origin_headers, headers)
    });

    let mut headers = HashMap::new();
    if initial_referer {
        headers.insert(
            "referer".into(),
            "https://private.example/signed?token=PRIOR_SECRET".into(),
        );
    }

    let client = HttpClient::builder()
        .headers(headers)
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    let response = send(
        &client,
        Method::GET,
        format!("http://{addr}/start?signature=SECRET#fragment"),
        None,
    )
    .await
    .unwrap();
    let (origin_headers, headers) = peer.await.unwrap();

    assert_eq!(response.status.as_u16(), 201);
    assert_eq!(response.body, Bytes::from_static(b"ok"));
    assert_eq!(response.headers, HashMap::new());
    assert_eq!(origin_headers.len(), 1 + usize::from(intermediate));
    assert!(origin_headers[0].starts_with("GET /start?signature=SECRET HTTP/1.1\r\n"));
    assert_eq!(
        origin_headers[0]
            .contains("\r\nreferer: https://private.example/signed?token=PRIOR_SECRET\r\n"),
        initial_referer
    );

    if intermediate {
        assert!(origin_headers[1].starts_with("GET /continue?signature=SECRET HTTP/1.1\r\n"));
        assert!(origin_headers[1].contains(&format!(
            "\r\nreferer: http://{addr}/start?signature=SECRET\r\n"
        )));
    }

    assert!(headers.starts_with("GET /next HTTP/1.1\r\n"));
    let referrers: Vec<_> = headers
        .lines()
        .filter(|line| line.to_ascii_lowercase().starts_with("referer:"))
        .collect();

    let path = if intermediate { "continue" } else { "start" };

    let expected = if same_origin {
        vec![format!("referer: http://{addr}/{path}?signature=SECRET")]
    } else {
        vec![]
    };

    assert_eq!(referrers, expected);
}

#[rstest]
#[case::ten_redirects(10, true)]
#[case::eleven_redirects(11, false)]
#[tokio::test]
async fn redirect_limit_preserves_same_origin_credentials(
    #[case] redirects: usize,
    #[case] success: bool,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        for step in 0..=redirects.min(10) {
            let headers = read_headers(&mut stream).await;
            assert!(
                headers.starts_with(&format!("GET /{step} HTTP/1.1\r\n")),
                "{headers}"
            );
            assert!(
                headers.contains("authorization: Bearer token-37\r\n"),
                "{headers}"
            );
            assert!(headers.contains("cookie: session=91\r\n"), "{headers}");

            let response = if step == redirects {
                "HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\ndone".to_string()
            } else {
                format!(
                    "HTTP/1.1 302 Found\r\nContent-Length: 0\r\nLocation: /{}\r\n\r\n",
                    step + 1
                )
            };

            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });

    let client = HttpClient::builder()
        .headers(HashMap::from([
            ("authorization".into(), "Bearer token-37".into()),
            ("cookie".into(), "session=91".into()),
        ]))
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let result = send(&client, Method::GET, format!("http://{addr}/0"), None).await;
    tokio::time::timeout(Duration::from_secs(3), peer)
        .await
        .unwrap()
        .unwrap();

    if success {
        let response = result.unwrap();
        assert_eq!(response.status.as_u16(), 200);
        assert_eq!(response.headers, HashMap::new());
        assert_eq!(response.body.as_ref(), b"done");
    } else {
        assert!(
            matches!(result, Err(HttpClientError::Error(ref message)) if message == "too many redirects"),
            "{result:?}"
        );
    }
}

#[tokio::test]
async fn redirect_rejects_unsupported_scheme() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream.write_all(b"HTTP/1.1 302 Found\r\nContent-Length: 0\r\nLocation: ftp://127.0.0.1/file\r\n\r\n").await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let result = send(&client, Method::GET, format!("http://{addr}/start"), None).await;
    peer.await.unwrap();

    assert!(
        matches!(result, Err(HttpClientError::Error(ref message)) if message == "unsupported redirect URL scheme"),
        "{result:?}"
    );
}

#[rstest]
#[case::buffered(false)]
#[case::streamed(true)]
#[tokio::test]
async fn truncated_body_returns_transport_error(
    #[case] streamed: bool,
    #[values(false, true)] redact_url: bool,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nshort")
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
    });

    let client = HttpClient::builder()
        .redact_url(redact_url)
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    let url = format!("http://{addr}/truncated");
    let error = if streamed {
        let mut response = client.get_stream(url).await.unwrap();
        loop {
            match response.chunk().await {
                Ok(Some(_)) => {}
                Ok(None) => panic!("truncated body must not end successfully"),
                Err(e) => break e,
            }
        }
    } else {
        send(&client, Method::GET, url, None).await.unwrap_err()
    };

    peer.await.unwrap();

    let HttpClientError::TransportError(message) = error else {
        panic!("expected transport error, was {error:?}");
    };

    assert!(
        message.contains("end of file before message length reached"),
        "{message}"
    );
    assert_eq!(
        message.contains(&format!(" for origin (http://{addr})")),
        !redact_url,
        "{message}"
    );
    assert_eq!(
        message.contains(&addr.to_string()),
        !redact_url,
        "{message}"
    );
    assert!(!message.contains("/truncated"), "{message}");
}

#[rstest]
#[tokio::test]
async fn streamed_response_url_policy_redacts_debug_and_body_errors(
    #[values(false, true)] redact_url: bool,
) {
    const USERINFO_SECRET: &str = "stream-userinfo-secret";
    const PATH_SECRET: &str = "stream-path-secret";
    const FRAGMENT_SECRET: &str = "stream-fragment-secret";
    const QUERY_SECRET: &str = "stream-query-secret";
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nshort")
            .await
            .unwrap();
        stream.shutdown().await.unwrap();
        request
    });

    let client = HttpClient::builder()
        .redact_url(redact_url)
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let mut response = client
        .get_stream(format!("http://stream-user:{USERINFO_SECRET}@{addr}/{PATH_SECRET}?api_key={QUERY_SECRET}#{FRAGMENT_SECRET}"))
        .await
        .unwrap();

    let debug = format!("{response:?}");

    let error = loop {
        match response.chunk().await {
            Ok(Some(_)) => {}
            Ok(None) => panic!("truncated body must not end successfully"),
            Err(e) => break e,
        }
    };

    let request = peer.await.unwrap();

    assert!(request.starts_with(&format!(
        "GET /{PATH_SECRET}?api_key={QUERY_SECRET} HTTP/1.1\r\n"
    )));

    let authorization = request
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.eq_ignore_ascii_case("authorization")
                .then_some(value.trim())
        })
        .unwrap();

    let expected_authorization = format!(
        "Basic {}",
        BASE64.encode(format!("stream-user:{USERINFO_SECRET}"))
    );
    assert_eq!(authorization, expected_authorization);
    assert!(
        matches!(error, HttpClientError::TransportError(_)),
        "{error:?}"
    );

    for rendered in [debug, error.to_string(), format!("{error:?}")] {
        assert_eq!(
            rendered.contains(&format!("http://{addr}")),
            !redact_url,
            "{rendered}"
        );

        for secret in [USERINFO_SECRET, PATH_SECRET, QUERY_SECRET, FRAGMENT_SECRET] {
            assert!(!rendered.contains(secret), "{rendered}");
        }
    }
}

#[tokio::test]
async fn body_deadline_overrides_default_and_closes_connection() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nx")
            .await
            .unwrap();
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(4), stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    });

    let client = HttpClient::builder()
        .timeout_secs(20)
        .use_system_proxy(false)
        .build()
        .unwrap();
    let result = client
        .get(format!("http://{addr}/slow"), None, None, Some(1), None)
        .await;
    assert!(
        matches!(result, Err(HttpClientError::TimeoutError(_))),
        "{result:?}"
    );
    peer.await.unwrap();
}

#[tokio::test]
async fn http_proxy_preserves_absolute_target_and_authentication() {
    const USERNAME: &str = "user";
    const PASSWORD: &str = "secret";

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let headers = read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 202 Accepted\r\nContent-Length: 7\r\n\r\nproxied")
            .await
            .unwrap();
        headers
    });

    let proxy = format!("http://{USERNAME}:{PASSWORD}@{addr}");
    let client = HttpClient::builder()
        .proxy_url(proxy.clone())
        .timeout_secs(3)
        .build()
        .unwrap();
    let response = send(
        &client,
        Method::GET,
        "http://127.0.0.1:9/target?asset=BTC".into(),
        None,
    )
    .await
    .unwrap();
    let headers = peer.await.unwrap();
    assert!(
        headers.starts_with("GET http://127.0.0.1:9/target?asset=BTC HTTP/1.1\r\n"),
        "{headers}"
    );
    assert!(headers.contains("host: 127.0.0.1:9\r\n"), "{headers}");
    let expected_auth = format!(
        "proxy-authorization: Basic {}\r\n",
        BASE64.encode(format!("{USERNAME}:{PASSWORD}"))
    );
    assert!(headers.contains(&expected_auth), "{headers}");
    assert_eq!(response.status.as_u16(), 202);
    assert_eq!(response.headers, HashMap::new());
    assert_eq!(response.body, Bytes::from_static(b"proxied"));
}

#[tokio::test]
async fn canceled_request_releases_partial_response() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (ready, received) = tokio::sync::oneshot::channel();

    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nx")
            .await
            .unwrap();
        ready.send(()).unwrap();
        let mut byte = [0];
        let read = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut byte))
            .await
            .unwrap();

        // Closing a socket with unread received bytes sends a reset instead of EOF on some
        // platforms; both mean the canceled request released the connection
        assert!(
            matches!(
                read.as_ref().map_err(io::Error::kind),
                Ok(0) | Err(ErrorKind::ConnectionReset)
            ),
            "connection was not released: {read:?}"
        );
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .build()
        .unwrap();

    let request = tokio::spawn(async move {
        client
            .get(format!("http://{addr}/body"), None, None, None, None)
            .await
    });

    received.await.unwrap();
    request.abort();
    assert!(request.await.unwrap_err().is_cancelled());
    peer.await.unwrap();
}

#[tokio::test]
async fn streamed_response_exceeds_buffered_limit() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 206 Partial Content\r\nContent-Length: 8\r\n\r\nabcdefgh")
            .await
            .unwrap();
    });

    let mut client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    client.client.max_response_bytes = 4;
    let mut response = client
        .get_stream(format!("http://{addr}/large"))
        .await
        .unwrap();
    let status = response.status();
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.unwrap() {
        body.extend_from_slice(&chunk);
    }

    peer.await.unwrap();
    assert_eq!(status, http::StatusCode::PARTIAL_CONTENT);
    assert_eq!(body, b"abcdefgh");
}

#[rstest]
#[case::drop(false)]
#[case::timeout(true)]
#[tokio::test]
async fn streamed_response_releases_partial_body(#[case] timeout: bool) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\n\r\nx")
            .await
            .unwrap();
        let mut byte = [0];
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(4), stream.read(&mut byte))
                .await
                .unwrap()
                .unwrap(),
            0
        );
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(1)
        .build()
        .unwrap();
    let mut response = client
        .get_stream(format!("http://{addr}/slow"))
        .await
        .unwrap();
    assert_eq!(
        response.chunk().await.unwrap(),
        Some(Bytes::from_static(b"x"))
    );

    if timeout {
        tokio::time::sleep(Duration::from_millis(1050)).await;
        assert!(matches!(
            response.chunk().await,
            Err(HttpClientError::TimeoutError(_))
        ));
    }

    drop(response);
    peer.await.unwrap();
}

#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
#[rstest]
fn platform_tls_http2_and_protocol_retries() {
    use http::StatusCode;

    let Some(config) = tls_server_config() else {
        run_tls_child("http::tests::platform_tls_http2_and_protocol_retries", &[]);
        return;
    };

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            {
                for (reason, refused, expected_requests, success) in [
                    (h2::Reason::REFUSED_STREAM, 2, 3, true),
                    (h2::Reason::REFUSED_STREAM, 3, 3, false),
                    (h2::Reason::INTERNAL_ERROR, 1, 1, false),
                ] {
                    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                    let addr = listener.local_addr().unwrap();
                    let attempts = Arc::new(AtomicUsize::new(0));
                    let count = Arc::clone(&attempts);
                    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::clone(&config));

                    let peer = tokio::spawn(async move {
                        let (stream, _) = listener.accept().await.unwrap();
                        let stream = acceptor.accept(stream).await.unwrap();
                        assert_eq!(stream.get_ref().1.alpn_protocol(), Some(b"h2".as_slice()));
                        let mut connection = h2::server::handshake(stream).await.unwrap();
                        while let Some(request) = connection.accept().await {
                            let (request, mut respond) = request.unwrap();
                            assert_eq!(request.method(), Method::POST);
                            assert_eq!(request.uri().path(), "/order");

                            if count.fetch_add(1, Ordering::SeqCst) < refused {
                                respond.send_reset(reason);
                            } else {
                                let response = http::Response::builder()
                                    .status(StatusCode::CREATED)
                                    .body(())
                                    .unwrap();
                                respond
                                    .send_response(response, false)
                                    .unwrap()
                                    .send_data(Bytes::from_static(b"accepted-73"), true)
                                    .unwrap();
                            }
                        }
                    });

                    let client = HttpClient::builder()
                        .use_system_proxy(false)
                        .timeout_secs(3)
                        .build()
                        .unwrap();
                    let result = send(
                        &client,
                        Method::POST,
                        format!("https://localhost:{}/order", addr.port()),
                        Some(b"order-83".to_vec()),
                    )
                    .await;
                    assert_eq!(
                        attempts.load(Ordering::SeqCst),
                        expected_requests,
                        "{result:?}"
                    );

                    if success {
                        let response = result.unwrap();
                        assert_eq!(response.status.as_u16(), 201);
                        assert_eq!(response.headers, HashMap::new());
                        assert_eq!(response.body, Bytes::from_static(b"accepted-73"));
                    } else {
                        assert!(
                            matches!(result, Err(HttpClientError::TransportError(_))),
                            "{result:?}"
                        );
                    }

                    peer.abort();
                    assert!(peer.await.unwrap_err().is_cancelled());
                }
            }
        });
}

#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
#[rstest]
fn proxy_authentication_survives_tls_redirects_without_reaching_origin() {
    let Some(config) = tls_server_config() else {
        run_tls_child(
            "http::tests::proxy_authentication_survives_tls_redirects_without_reaching_origin",
            &[("RUST_TEST_THREADS", Some("1"))],
        );
        return;
    };

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let mut config = (*config).clone();
                config.alpn_protocols.clear();
                let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

                let peer = tokio::spawn(async move {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let initial = read_headers(&mut stream).await;
                    stream
                        .write_all(b"HTTP/1.1 302 Found\r\nLocation: https://localhost:443/secure\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                    drop(stream);

                    let (mut stream, _) = listener.accept().await.unwrap();
                    let connect = read_headers(&mut stream).await;
                    stream
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await
                        .unwrap();
                    let mut stream = acceptor.accept(stream).await.unwrap();
                    let origin = read_headers(&mut stream).await;
                    stream
                        .write_all(b"HTTP/1.1 302 Found\r\nLocation: http://localhost:2/final\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                    drop(stream);
                    [initial, connect, origin]
                });

                let client = HttpClient::builder()
                    .use_system_proxy(false)
                    .proxy_url(format!("http://user:secret@{addr}"))
                    .timeout_secs(3)
                    .build()
                    .unwrap();
                let headers = HashMap::from([
                    ("authorization".into(), "Bearer origin-19".into()),
                    ("cookie".into(), "session=origin-23".into()),
                ]);
                let result = client
                    .request(
                        Method::GET,
                        "http://localhost:1/start".into(),
                        None,
                        Some(headers),
                        None,
                        None,
                        None,
                    )
                    .await;
                let requests = peer.await.unwrap();
                let expected_auth = format!("Basic {}", BASE64.encode("user:secret"));

                for (index, (request, target)) in requests
                    .iter()
                    .zip([
                        "GET http://localhost:1/start HTTP/1.1\r\n",
                        "CONNECT localhost:443 HTTP/1.1\r\n",
                        "GET /secure HTTP/1.1\r\n",
                    ])
                    .enumerate()
                {
                    let headers: HashMap<_, _> = request
                        .lines()
                        .skip(1)
                        .filter_map(|line| line.split_once(':'))
                        .map(|(name, value)| (name.to_ascii_lowercase(), value.trim()))
                        .collect();
                    assert!(request.starts_with(target), "{request}");
                    assert_eq!(headers.get("proxy-authorization").copied(), (index != 2).then_some(expected_auth.as_str()), "{request}");
                    assert_eq!(headers.get("authorization").copied(), (index == 0).then_some("Bearer origin-19"), "{request}");
                    assert_eq!(headers.get("cookie").copied(), (index == 0).then_some("session=origin-23"), "{request}");
                }

                // The origin answers over TLS with a redirect to plaintext HTTP
                assert!(
                    matches!(result, Err(HttpClientError::Error(ref message)) if message.starts_with("redirect downgrades HTTPS to HTTP")),
                    "{result:?}"
                );
            })
            .await
            .unwrap();
        });
}

#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
#[rstest]
fn http2_initial_window_follows_environment() {
    let Some(config) = tls_server_config() else {
        for (value, expected) in [
            (None, "windows=16777216/33554432"),
            (Some("false"), "windows=16777216/33554432"),
            (Some("true"), "windows=65535/65535"),
            (
                Some("1"),
                "error=Failed to build HTTP client: NAUTILUS_HTTP2_ADAPTIVE_WINDOW must be 'true' or 'false', was '1'",
            ),
        ] {
            let stdout = run_tls_child(
                "http::tests::http2_initial_window_follows_environment",
                &[("NAUTILUS_HTTP2_ADAPTIVE_WINDOW", value)],
            );
            assert!(stdout.contains(expected), "{value:?}: {stdout}");
        }

        return;
    };

    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let client = match HttpClient::builder()
                .use_system_proxy(false)
                .timeout_secs(3)
                .build()
            {
                Ok(client) => client,
                Err(e) => {
                    println!("error={e}");
                    return;
                }
            };

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let url = format!("https://localhost:{port}/");
            let mut task = tokio::spawn(async move { send(&client, Method::GET, url, None).await });

            let (stream, _) = tokio::select! {
                accepted = listener.accept() => accepted.unwrap(),
                result = &mut task => panic!("request ended before connecting: {result:?}"),
            };
            let mut stream = tokio_rustls::TlsAcceptor::from(config)
                .accept(stream)
                .await
                .unwrap();

            let mut preface = [0; 24];
            stream.read_exact(&mut preface).await.unwrap();
            assert_eq!(&preface, b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n");

            // Both windows start at 65,535 bytes until SETTINGS or WINDOW_UPDATE frames change them
            let mut stream_window = 65_535;
            let mut connection_window = 65_535;

            loop {
                let mut header = [0; 9];
                stream.read_exact(&mut header).await.unwrap();
                let length = u32::from_be_bytes([0, header[0], header[1], header[2]]);
                let id = u32::from_be_bytes([header[5], header[6], header[7], header[8]]);
                let mut payload = vec![0; length as usize];
                stream.read_exact(&mut payload).await.unwrap();

                match header[3] {
                    0x1 => break,
                    0x4 => {
                        for setting in payload.as_chunks::<6>().0 {
                            if let [0, 0x4, a, b, c, d] = *setting {
                                stream_window = u32::from_be_bytes([a, b, c, d]);
                            }
                        }
                    }
                    0x8 if id == 0 => {
                        connection_window +=
                            u32::from_be_bytes([payload[0], payload[1], payload[2], payload[3]]);
                    }
                    _ => {}
                }
            }

            println!("windows={stream_window}/{connection_window}");
            task.abort();
        });
}

#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
#[rstest]
fn platform_roots_load_once_per_process() {
    let Some(config) = tls_server_config() else {
        // Cargo exports the system `SSL_CERT_DIR`, which would still supply roots without the file
        run_tls_child(
            "http::tests::platform_roots_load_once_per_process",
            &[("SSL_CERT_DIR", None)],
        );
        return;
    };

    let roots = std::path::PathBuf::from(std::env::var_os("SSL_CERT_FILE").unwrap());
    let parked = roots.with_extension("parked");
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            std::fs::rename(&roots, &parked).unwrap();
            let error = HttpClient::builder()
                .use_system_proxy(false)
                .build()
                .unwrap_err();

            std::fs::rename(&parked, &roots).unwrap();
            HttpClient::builder()
                .use_system_proxy(false)
                .build()
                .unwrap();

            std::fs::remove_file(&roots).unwrap();
            let client = HttpClient::builder()
                .use_system_proxy(false)
                .timeout_secs(3)
                .build()
                .unwrap();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            let acceptor = tokio_rustls::TlsAcceptor::from(config);

            let peer = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let stream = acceptor.accept(stream).await.unwrap();
                let mut connection = h2::server::handshake(stream).await.unwrap();
                while let Some(request) = connection.accept().await {
                    let (_, mut respond) = request.unwrap();
                    respond
                        .send_response(http::Response::new(()), true)
                        .unwrap();
                }
            });

            let response = send(
                &client,
                Method::GET,
                format!("https://localhost:{port}/"),
                None,
            )
            .await
            .unwrap();
            peer.abort();

            assert_eq!(
                error.to_string(),
                "Failed to build HTTP client: unexpected error: No CA certificates were loaded from the system"
            );
            assert_eq!(response.status.as_u16(), 200);
            assert_eq!(response.body, Bytes::new());
        });
}

// SSL_CERT_FILE supplies isolated trust on the Unix verifier, not native Apple/Windows stores
#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
const TLS_CHILD: &str = "NAUTILUS_HTTP_TLS_PARITY_CHILD";

#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
fn run_tls_child(test: &str, envs: &[(&str, Option<&str>)]) -> String {
    let directory = tempfile::tempdir().unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".into()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    std::fs::write(directory.path().join("cert.pem"), cert.pem()).unwrap();
    std::fs::write(directory.path().join("cert.der"), cert.der()).unwrap();
    std::fs::write(directory.path().join("key.der"), key.serialize_der()).unwrap();
    let mut command = std::process::Command::new(std::env::current_exe().unwrap());
    command
        .args(["--exact", test, "--nocapture"])
        .env(TLS_CHILD, directory.path())
        .env("SSL_CERT_FILE", directory.path().join("cert.pem"));

    for (key, value) in envs {
        match value {
            Some(value) => command.env(key, value),
            None => command.env_remove(key),
        };
    }

    let output = command.output().unwrap();
    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    assert!(
        output.status.success(),
        "{stdout}\n{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(stdout.contains("1 passed"));
    stdout
}

#[cfg(all(unix, not(target_os = "android"), not(target_vendor = "apple")))]
fn tls_server_config() -> Option<Arc<rustls::ServerConfig>> {
    let directory = std::path::PathBuf::from(std::env::var_os(TLS_CHILD)?);
    let cert =
        rustls::pki_types::CertificateDer::from(std::fs::read(directory.join("cert.der")).unwrap());
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(
        std::fs::read(directory.join("key.der")).unwrap(),
    );
    let mut config = rustls::ServerConfig::builder_with_provider(cryptographic_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![cert], key.into())
        .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec()];
    Some(Arc::new(config))
}

/// Returns a loopback listener that accepts IPv6 connections only, where available.
fn ipv6_only_loopback_listener() -> Option<tokio::net::TcpListener> {
    let socket = Socket::new(Domain::IPV6, Type::STREAM, Some(Protocol::TCP)).ok()?;
    socket.set_only_v6(true).ok()?;
    let addr = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 0);
    socket.bind(&socket2::SockAddr::from(addr)).ok()?;
    socket.listen(16).ok()?;
    socket.set_nonblocking(true).ok()?;
    tokio::net::TcpListener::from_std(socket.into()).ok()
}

/// On a dual-stack host the OS may otherwise pick IPv6 for an IPv4-only venue allowlist.
#[tokio::test]
async fn local_address_ipv4_binds_outgoing_source_address() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, peer) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        peer
    });

    let client = HttpClient::builder()
        .local_address("0.0.0.0".parse().unwrap())
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let response = send(&client, Method::GET, format!("http://{addr}/"), None)
        .await
        .unwrap();
    let peer = server.await.unwrap();

    assert_eq!(response.status.as_u16(), 200);
    assert_eq!(
        peer.ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "expected the IPv4 loopback source address at the server, was {peer}"
    );
}

/// A specific local address becomes the source address instead of the route default.
#[tokio::test]
async fn local_address_binds_the_configured_address() {
    // 127.0.0.2 is only a loopback address on platforms that route all of 127.0.0.0/8.
    if std::net::TcpListener::bind("127.0.0.2:0").is_err() {
        return;
    }

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, peer) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        peer
    });

    let client = HttpClient::builder()
        .local_address("127.0.0.2".parse().unwrap())
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let response = send(&client, Method::GET, format!("http://{addr}/"), None)
        .await
        .unwrap();
    let peer = server.await.unwrap();

    assert_eq!(response.status.as_u16(), 200);
    assert_eq!(
        peer.ip(),
        IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2)),
        "expected the configured local address at the server, was {peer}"
    );
}

/// An IPv4 bind must fail instead of falling back to IPv6 for an IPv6-only listener.
#[tokio::test]
async fn local_address_ipv4_fails_against_ipv6_only_listener() {
    let Some(listener) = ipv6_only_loopback_listener() else {
        return;
    };
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}/");
    let server = tokio::spawn(async move {
        let (mut stream, peer) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        drop(stream);
        let unexpected = tokio::time::timeout(Duration::from_millis(300), listener.accept()).await;
        (peer, unexpected.is_ok())
    });

    // Control: the listener accepts IPv6 connections when no address family is pinned
    let default_client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    let response = send(&default_client, Method::GET, url.clone(), None)
        .await
        .unwrap();
    assert_eq!(response.status.as_u16(), 200);

    let client = HttpClient::builder()
        .local_address("0.0.0.0".parse().unwrap())
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    let error = send(&client, Method::GET, url, None).await.unwrap_err();

    assert!(
        matches!(error, HttpClientError::TransportError(_)),
        "expected a transport error from an IPv4 bind against an IPv6-only listener, was {error:?}"
    );

    let (peer, accepted_unexpected) = server.await.unwrap();
    assert!(
        peer.is_ipv6(),
        "expected an IPv6 source address at the listener, was {peer}"
    );
    assert!(
        !accepted_unexpected,
        "an IPv4-bound client must not reach an IPv6-only listener"
    );
}

/// An IPv6 bind must fail instead of falling back to IPv4 for an IPv4 listener.
#[tokio::test]
async fn local_address_ipv6_fails_against_ipv4_listener() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let client = HttpClient::builder()
        .local_address("::1".parse().unwrap())
        .use_system_proxy(false)
        .timeout_secs(1)
        .build()
        .unwrap();
    let error = send(&client, Method::GET, format!("http://{addr}/"), None)
        .await
        .unwrap_err();

    assert!(
        matches!(error, HttpClientError::TransportError(_)),
        "expected a transport error from an IPv6 bind against an IPv4 listener, was {error:?}"
    );
}

/// The bind applies to the connection to a proxy, not only to direct connections.
#[tokio::test]
async fn local_address_applies_to_proxy_connections() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, peer) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\n\r\nok")
            .await
            .unwrap();
        peer
    });

    let client = HttpClient::builder()
        .proxy_url(format!("http://{addr}"))
        .local_address("0.0.0.0".parse().unwrap())
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();
    let response = send(
        &client,
        Method::GET,
        "http://127.0.0.1:9/target".into(),
        None,
    )
    .await
    .unwrap();
    let peer = server.await.unwrap();

    assert_eq!(response.status.as_u16(), 200);
    assert_eq!(
        peer.ip(),
        IpAddr::V4(Ipv4Addr::LOCALHOST),
        "expected the IPv4 loopback source address at the proxy, was {peer}"
    );
}

/// An IPv4 bind must fail when the only route to the proxy is IPv6.
#[tokio::test]
async fn local_address_ipv4_fails_against_ipv6_only_proxy() {
    let Some(listener) = ipv6_only_loopback_listener() else {
        return;
    };
    let addr = listener.local_addr().unwrap();
    let client = HttpClient::builder()
        .proxy_url(format!("http://{addr}"))
        .local_address("0.0.0.0".parse().unwrap())
        .use_system_proxy(false)
        .timeout_secs(2)
        .build()
        .unwrap();
    let error = send(
        &client,
        Method::GET,
        "http://127.0.0.1:9/target".into(),
        None,
    )
    .await
    .unwrap_err();

    assert!(
        matches!(error, HttpClientError::TransportError(_)),
        "expected a transport error from an IPv4 bind against an IPv6-only proxy, was {error:?}"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(200), listener.accept())
            .await
            .is_err(),
        "an IPv4-bound client must not reach an IPv6-only proxy"
    );
}

async fn send(
    client: &HttpClient,
    method: Method,
    url: String,
    body: Option<Vec<u8>>,
) -> Result<HttpResponse, HttpClientError> {
    client
        .request(method, url, None, None, body, None, None)
        .await
}

async fn read_headers(stream: &mut (impl tokio::io::AsyncRead + Unpin)) -> String {
    let mut bytes = Vec::new();
    while !bytes.ends_with(b"\r\n\r\n") {
        bytes.push(stream.read_u8().await.unwrap());
    }

    String::from_utf8(bytes).unwrap()
}

fn header_value<'a>(request: &'a str, name: &str) -> Option<&'a str> {
    request.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name).then(|| value.trim())
    })
}

#[tokio::test]
async fn buffered_request_asks_for_gzip_and_decodes_body() {
    let payload = "x".repeat(64 * 1024);
    let compressed = gzip(payload.as_bytes());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = compressed.clone();

    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_headers(&mut stream).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        request
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let response = send(&client, Method::GET, format!("http://{addr}/gzip"), None)
        .await
        .unwrap();

    assert_eq!(
        header_value(&peer.await.unwrap(), "accept-encoding"),
        Some("gzip")
    );
    assert_eq!(response.body.as_ref(), payload.as_bytes());
}

#[rstest]
#[case::per_request(None, true)]
#[case::default(Some("identity"), false)]
#[case::override_default(Some("gzip"), true)]
#[tokio::test]
async fn buffered_request_respects_caller_encoding_and_skips_decoding(
    #[case] default_encoding: Option<&str>,
    #[case] override_encoding: bool,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_headers(&mut stream).await;
        stream
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nraw!")
            .await
            .unwrap();
        request
    });

    let defaults = default_encoding
        .map_or_default(|value| HashMap::from([("Accept-Encoding".into(), value.into())]));
    let headers =
        override_encoding.then(|| HashMap::from([("AcCePt-EnCoDiNg".into(), "identity".into())]));
    let client = HttpClient::builder()
        .headers(defaults)
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let response = client
        .request(
            Method::GET,
            format!("http://{addr}/identity"),
            None,
            headers,
            None,
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(
        header_value(&peer.await.unwrap(), "accept-encoding"),
        Some("identity")
    );
    assert_eq!(response.body, Bytes::from_static(b"raw!"));
}

#[tokio::test]
async fn streamed_response_does_not_negotiate_encoding() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let body = gzip(b"streamed");
    let peer_body = body.clone();

    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_headers(&mut stream).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            peer_body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&peer_body).await.unwrap();
        request
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let mut response = client
        .get_stream(format!("http://{addr}/stream-gzip"))
        .await
        .unwrap();
    assert_eq!(response.headers()["content-encoding"], "gzip");
    assert_eq!(response.headers()["content-length"], body.len().to_string());
    let mut got = Vec::new();
    while let Some(chunk) = response.chunk().await.unwrap() {
        got.extend_from_slice(&chunk);
    }

    assert_eq!(header_value(&peer.await.unwrap(), "accept-encoding"), None);
    assert_eq!(got, body, "streams must hand back wire bytes unchanged");
}

#[rstest]
#[case::nonempty(b"abc".as_slice())]
#[case::empty(b"".as_slice())]
#[tokio::test]
async fn unsupported_content_encoding_is_an_error(#[case] body: &'static [u8]) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: br\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(body).await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let error = send(&client, Method::GET, format!("http://{addr}/brotli"), None)
        .await
        .unwrap_err();
    peer.await.unwrap();

    assert!(
        matches!(error, HttpClientError::Error(ref message) if message.contains("unsupported HTTP content-encoding 'br'")),
        "{error:?}"
    );
}

#[rstest]
#[case::ok(200)]
#[case::rate_limited(429)]
#[case::unavailable(503)]
#[tokio::test]
async fn empty_gzip_response_preserves_status_and_headers(
    #[case] status: u16,
    #[values(
        "Content-Length: 0\r\n\r\n",
        "Transfer-Encoding: chunked\r\n\r\n0\r\n\r\n",
        "Connection: close\r\n\r\n"
    )]
    framing: &str,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let head = format!(
        "HTTP/1.1 {status} Response\r\nContent-Encoding: gzip\r\nRetry-After: 7\r\n{framing}"
    );

    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream.write_all(head.as_bytes()).await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .header_keys(vec![
            "Content-Encoding".into(),
            "Content-Length".into(),
            "Retry-After".into(),
        ])
        .build()
        .unwrap();

    let response = send(&client, Method::GET, format!("http://{addr}/empty"), None)
        .await
        .unwrap();
    peer.await.unwrap();

    let mut headers = HashMap::from([
        ("Content-Encoding".into(), "gzip".into()),
        ("Retry-After".into(), "7".into()),
    ]);

    if framing.starts_with("Content-Length:") {
        headers.insert("Content-Length".into(), "0".into());
    }

    assert_eq!(response.status.as_u16(), status);
    assert_eq!(response.headers, headers);
    assert_eq!(response.body, Bytes::new());
}

#[rstest]
#[case::invalid(b"nope".to_vec())]
#[case::truncated({
    let mut body = gzip(b"payload");
    body.truncate(body.len() - 8);
    body
})]
#[tokio::test]
async fn corrupt_gzip_body_is_an_error(
    #[case] body: Vec<u8>,
    #[values(200, 429, 503)] status: u16,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        let head = format!(
            "HTTP/1.1 {status} Response\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let error = send(&client, Method::GET, format!("http://{addr}/corrupt"), None)
        .await
        .unwrap_err();
    peer.await.unwrap();

    assert!(
        matches!(error, HttpClientError::Error(ref message) if message.contains("failed to decode gzip response body")),
        "{error:?}"
    );
}

#[tokio::test]
async fn header_observer_runs_before_a_body_decode_error() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let (observed, body_ready) = tokio::sync::oneshot::channel();

    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let request = read_headers(&mut stream).await.to_ascii_lowercase();
        assert!(request.starts_with("get /corrupt?limit=1 http/1.1\r\n"));
        assert!(request.contains("\r\nx-referrer: test-client\r\n"));
        stream
            .write_all(b"HTTP/1.1 429 Too Many Requests\r\nRetry-After: 2\r\nContent-Encoding: gzip\r\nContent-Length: 4\r\n\r\n")
            .await
            .unwrap();
        body_ready.await.unwrap();
        stream.write_all(b"nope").await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let error = client
        .get_with_params_on_headers(
            &format!("http://{addr}/corrupt"),
            &[("limit", 1)],
            Some(HashMap::from([("X-Referrer".into(), "test-client".into())])),
            |status, headers| {
                assert_eq!(status.as_u16(), 429);
                assert_eq!(headers["retry-after"], "2");
                observed.send(()).unwrap();
            },
        )
        .await
        .unwrap_err();

    peer.await.unwrap();

    assert!(
        matches!(error, HttpClientError::Error(ref message) if message.contains("failed to decode gzip response body")),
        "{error:?}"
    );
}

#[rstest]
#[case::nonempty(b"decoded-payload".as_slice())]
#[case::empty(b"".as_slice())]
#[tokio::test]
async fn decoded_body_drops_encoding_and_wire_length_headers(#[case] payload: &'static [u8]) {
    let body = gzip(payload);
    let served = body.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            served.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&served).await.unwrap();
    });

    let client = HttpClient::builder()
        .headers(HashMap::from([(
            "accept-encoding".to_string(),
            "gzip".to_string(),
        )]))
        .header_keys(vec!["Content-Encoding".into(), "Content-Length".into()])
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let response = send(&client, Method::GET, format!("http://{addr}/tardis"), None)
        .await
        .unwrap();
    peer.await.unwrap();

    assert_eq!(response.body.as_ref(), payload);
    assert_eq!(response.headers, HashMap::new());
}

#[rstest]
#[case::at_decompressed_cap(Some(4096), true)]
#[case::above_decompressed_cap(Some(4095), false)]
#[case::inherits_wire_cap(None, false)]
#[tokio::test]
async fn decompression_enforces_configured_or_inherited_limit(
    #[case] max_decompressed_bytes: Option<usize>,
    #[case] accepted: bool,
) {
    // A compressed body within the wire limit can legitimately decode beyond it (Tardis serves
    // all-symbol instrument lists of hundreds of MB this way) when an explicit decoded cap permits it
    let max_response_bytes = 1024;
    let payload = vec![b'x'; 4096];
    let body = gzip(&payload);
    assert!(body.len() < max_response_bytes);
    assert!(payload.len() > max_response_bytes);
    let served = body.clone();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            served.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&served).await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .max_response_bytes(max_response_bytes)
        .maybe_max_decompressed_bytes(max_decompressed_bytes)
        .build()
        .unwrap();

    let result = send(&client, Method::GET, format!("http://{addr}/large"), None).await;
    peer.await.unwrap();

    if accepted {
        assert_eq!(result.unwrap().body.as_ref(), payload.as_slice());
    } else {
        let error = result.unwrap_err();
        let decompressed_limit = max_decompressed_bytes.unwrap_or(max_response_bytes);
        assert!(
            matches!(error, HttpClientError::Error(ref message) if message.contains(&format!("decompressed HTTP response body exceeds maximum of {decompressed_limit} bytes"))),
            "{error:?}"
        );
    }
}

#[tokio::test]
async fn decompression_defaults_to_response_body_limit() {
    let client = HttpClient::builder()
        .use_system_proxy(false)
        .build()
        .unwrap();

    assert_eq!(
        client.client.max_decompressed_bytes,
        client.client.max_response_bytes
    );
}

#[rstest]
#[case::head_ok(Method::HEAD, 200)]
#[case::head_error(Method::HEAD, 404)]
#[case::no_content(Method::GET, 204)]
#[case::reset_content(Method::GET, 205)]
#[case::not_modified(Method::GET, 304)]
#[tokio::test]
async fn bodyless_response_preserves_encoding_metadata(
    #[case] method: Method,
    #[case] status: u16,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        let head = format!(
            "HTTP/1.1 {status} Response\r\nContent-Encoding: gzip\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .header_keys(vec!["content-encoding".into()])
        .build()
        .unwrap();

    let response = send(&client, method, format!("http://{addr}/empty"), None)
        .await
        .unwrap();
    peer.await.unwrap();

    assert_eq!(response.status.as_u16(), status);
    assert_eq!(
        response.headers,
        HashMap::from([("content-encoding".into(), "gzip".into())])
    );
    assert_eq!(response.body, Bytes::new());
}

#[rstest]
#[case::complete(usize::MAX, false, true)]
#[case::at_cap(12, false, true)]
#[case::above_cap(11, false, false)]
#[case::corrupt_second_member(12, true, false)]
#[tokio::test]
async fn gzip_members_are_decoded_and_bounded(
    #[case] max_decompressed_bytes: usize,
    #[case] corrupt: bool,
    #[case] accepted: bool,
) {
    let mut body = gzip(b"first-");
    let mut second = gzip(b"second");
    if corrupt {
        let crc_offset = second.len() - 8;
        second[crc_offset] ^= 1;
    }

    body.extend(second);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Encoding: gzip\r\nContent-Length: {}\r\n\r\n",
            body.len()
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .max_decompressed_bytes(max_decompressed_bytes)
        .build()
        .unwrap();

    let result = send(&client, Method::GET, format!("http://{addr}/members"), None).await;
    peer.await.unwrap();

    if accepted {
        assert_eq!(result.unwrap().body, Bytes::from_static(b"first-second"));
    } else {
        let HttpClientError::Error(message) = result.unwrap_err() else {
            panic!("expected decoding error");
        };

        if corrupt {
            assert!(
                message.starts_with("failed to decode gzip response body:"),
                "{message}"
            );
        } else {
            assert_eq!(
                message,
                "decompressed HTTP response body exceeds maximum of 11 bytes"
            );
        }
    }
}

#[rstest]
#[case::repeated(
    "Content-Encoding: gzip\r\nContent-Encoding: gzip",
    "unsupported multiple HTTP content-encoding fields"
)]
#[case::combined(
    "Content-Encoding: gzip, gzip",
    "unsupported HTTP content-encoding 'gzip, gzip'"
)]
#[case::invalid("Content-Encoding: ÿ", "invalid HTTP content-encoding value")]
#[tokio::test]
async fn unsupported_encoding_chains_are_rejected(
    #[case] encoding_headers: &str,
    #[case] expected: &str,
    #[values(false, true)] empty_body: bool,
) {
    let body = if empty_body {
        Vec::new()
    } else {
        gzip(&gzip(b"decoded-payload"))
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let head = format!(
        "HTTP/1.1 200 OK\r\n{encoding_headers}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );

    let peer = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        read_headers(&mut stream).await;
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
    });

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(3)
        .build()
        .unwrap();

    let result = send(
        &client,
        Method::GET,
        format!("http://{addr}/encodings"),
        None,
    )
    .await;
    peer.await.unwrap();

    let HttpClientError::Error(message) = result.unwrap_err() else {
        panic!("expected encoding error");
    };

    assert_eq!(message, expected);
}

#[rstest]
#[case(true, true)]
#[case(false, false)]
#[case(true, false)]
fn certs_dir_requires_matching_client_key(#[case] include_key: bool, #[case] matching_key: bool) {
    let directory = tempfile::tempdir().unwrap();
    let key = rcgen::KeyPair::generate().unwrap();
    let cert = rcgen::CertificateParams::new(vec!["localhost".to_string()])
        .unwrap()
        .self_signed(&key)
        .unwrap();
    std::fs::write(directory.path().join("client.crt"), cert.pem()).unwrap();

    if include_key {
        let key = if matching_key {
            key
        } else {
            rcgen::KeyPair::generate().unwrap()
        };

        std::fs::write(directory.path().join("client.key"), key.serialize_pem()).unwrap();
    }

    let result = HttpClient::builder()
        .use_system_proxy(false)
        .certs_dir(directory.path().to_str().unwrap().to_string())
        .build();

    if matching_key {
        result.unwrap();
    } else {
        assert!(
            matches!(result, Err(HttpClientError::ClientBuildError(message))
            if message.contains("client auth required"))
        );
    }
}

#[rstest]
#[case(true, "localhost", None)]
#[case(false, "localhost", Some("UnknownIssuer"))]
#[case(true, "wrong-host", Some("certificate not valid for name"))]
#[tokio::test]
async fn certs_dir_presents_client_certificate_over_https(
    #[case] trust_server: bool,
    #[case] server_name: &str,
    #[case] expected_error: Option<&str>,
) {
    nautilus_cryptography::providers::install_cryptographic_provider();
    let directory = tempfile::tempdir().unwrap();
    let client_key = rcgen::KeyPair::generate().unwrap();
    let client_cert = rcgen::CertificateParams::new(vec!["client".to_string()])
        .unwrap()
        .self_signed(&client_key)
        .unwrap();
    let server_key = rcgen::KeyPair::generate().unwrap();
    let server_cert = rcgen::CertificateParams::new(vec![server_name.to_string()])
        .unwrap()
        .self_signed(&server_key)
        .unwrap();
    std::fs::write(directory.path().join("client.crt"), client_cert.pem()).unwrap();
    std::fs::write(
        directory.path().join("client.key"),
        client_key.serialize_pem(),
    )
    .unwrap();

    if trust_server {
        std::fs::write(directory.path().join("server.crt"), server_cert.pem()).unwrap();
    }

    let client = HttpClient::builder()
        .use_system_proxy(false)
        .timeout_secs(5)
        .certs_dir(directory.path().to_str().unwrap().to_string())
        .build()
        .unwrap();
    let mut roots = rustls::RootCertStore::empty();
    roots.add(client_cert.der().clone()).unwrap();
    let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
        Arc::new(roots),
        cryptographic_provider(),
    )
    .build()
    .unwrap();
    let key = rustls::pki_types::PrivatePkcs8KeyDer::from(server_key.serialize_der());
    let mut config = rustls::ServerConfig::builder_with_provider(cryptographic_provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![server_cert.der().clone()], key.into())
        .unwrap();
    config.alpn_protocols = vec![b"h2".to_vec()];
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));

    let reject_server = expected_error.is_some();

    let peer = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.unwrap();

        let stream = match acceptor.accept(stream).await {
            Ok(stream) => stream,
            Err(_) if reject_server => return,
            Err(e) => panic!("mutual TLS handshake failed: {e}"),
        };

        assert_eq!(
            stream.get_ref().1.peer_certificates().unwrap(),
            &[client_cert.der().clone()]
        );
        let mut connection = h2::server::handshake(stream).await.unwrap();
        while let Some(request) = connection.accept().await {
            let (_, mut respond) = request.unwrap();
            respond
                .send_response(http::Response::new(()), true)
                .unwrap();
        }
    });

    let result = send(
        &client,
        Method::GET,
        format!("https://localhost:{port}/"),
        None,
    )
    .await;
    peer.abort();

    match expected_error {
        Some(expected) => {
            let message = result.unwrap_err().to_string();
            assert!(message.contains(expected), "{message}");
        }
        None => assert_eq!(result.unwrap().status.as_u16(), 200),
    }
}
