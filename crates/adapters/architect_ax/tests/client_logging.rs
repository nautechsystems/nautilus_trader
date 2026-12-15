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

use std::{
    convert::Infallible,
    pin::pin,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

use axum::{
    Json, Router,
    http::{
        HeaderMap, StatusCode,
        header::{AUTHORIZATION, CONTENT_ENCODING},
    },
    routing::{get, post},
};
use futures_util::poll;
use log::Level;
use nautilus_architect_ax::{
    common::{
        auth::run_auth_token_refresh, consts::AX_AUTH_TOKEN_REFRESH_INTERVAL,
        credential::Credential,
    },
    http::client::AxHttpClient,
    websocket::{
        data::{AxMdWebSocketClient, AxWsClientError},
        orders::{AxOrdersWebSocketClient, AxOrdersWsClientError},
    },
};
use nautilus_common::testing::wait_until_async;
use nautilus_model::identifiers::{AccountId, TraderId};
use nautilus_network::websocket::TransportBackend;
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::{Value, json};

#[path = "../../../network/tests/integration/common/client_logging.rs"]
mod client_logging;

use client_logging::{REQUEST_TARGET, capture_logs, messages, start_server};

const AUTH_RESPONSE: &str = include_str!("../test_data/http_authenticate.json");
const AUTH_TOKEN: &str = "test-token-3c90c3cc-0d44-4b50-8888-8dd25736052a";

#[rstest]
#[case(TransportBackend::Tungstenite)]
#[case(TransportBackend::Sockudo)]
#[tokio::test]
async fn test_data_connection_logging(#[case] backend: TransportBackend) {
    let _capture = capture_logs().await;
    let server = start_server(1, None).await;
    let mut client =
        AxMdWebSocketClient::new(server.url.clone(), "test-auth-token", 30, backend, None);
    let debug = format!("{client:?}");
    tokio::time::timeout(Duration::from_secs(5), async {
        client.connect().await.unwrap();
    })
    .await
    .unwrap();

    let requests = tokio::time::timeout(Duration::from_secs(5), server.requests)
        .await
        .unwrap()
        .unwrap();
    let logs = messages();
    client.close().await.unwrap();
    server.task.abort();
    assert_eq!(requests, vec![REQUEST_TARGET.to_string(); 1]);
    assert!(debug.contains(&format!("url: {:?}", server.origin)));
    assert!(!debug.contains("URL_SECRET"));
    assert!(
        !logs
            .iter()
            .any(|(_, message)| message.contains("URL_SECRET")),
        "logs: {logs:?}"
    );
}

#[rstest]
#[case(TransportBackend::Tungstenite)]
#[case(TransportBackend::Sockudo)]
#[tokio::test]
async fn test_orders_connection_logging(#[case] backend: TransportBackend) {
    let _capture = capture_logs().await;
    let server = start_server(1, None).await;

    let mut client = AxOrdersWebSocketClient::new(
        server.url.clone(),
        AccountId::from("AX-001"),
        TraderId::from("TRADER-001"),
        30,
        backend,
        None,
    );
    let debug = format!("{client:?}");
    tokio::time::timeout(Duration::from_secs(5), async {
        client.connect("test-auth-token").await.unwrap();
    })
    .await
    .unwrap();

    let requests = tokio::time::timeout(Duration::from_secs(5), server.requests)
        .await
        .unwrap()
        .unwrap();
    let logs = messages();
    client.close().await.unwrap();
    server.task.abort();
    assert_eq!(requests, vec![REQUEST_TARGET.to_string(); 1]);
    assert!(debug.contains(&format!("url: {:?}", server.origin)));
    assert!(!debug.contains("URL_SECRET"));
    assert!(
        !logs
            .iter()
            .any(|(_, message)| message.contains("URL_SECRET")),
        "logs: {logs:?}"
    );
}

#[rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn test_connection_error_retains_origin_and_status(#[case] orders: bool) {
    let _capture = capture_logs().await;
    let server = start_server(1, Some(401)).await;

    let message = if orders {
        let mut client = AxOrdersWebSocketClient::new(
            server.url.clone(),
            AccountId::from("AX-001"),
            TraderId::from("TRADER-001"),
            30,
            TransportBackend::Tungstenite,
            None,
        );
        let error = client.connect("test-auth-token").await.unwrap_err();

        let AxOrdersWsClientError::Transport(value) = error else {
            panic!("expected transport rejection")
        };

        value
    } else {
        let mut client = AxMdWebSocketClient::new(
            server.url.clone(),
            "test-auth-token",
            30,
            TransportBackend::Tungstenite,
            None,
        );
        let error = client.connect().await.unwrap_err();

        let AxWsClientError::Transport(value) = error else {
            panic!("expected transport rejection")
        };

        value
    };

    let requests = tokio::time::timeout(Duration::from_secs(5), server.requests)
        .await
        .unwrap()
        .unwrap();
    server.task.abort();
    assert_eq!(requests, vec![REQUEST_TARGET.to_string()]);
    assert_eq!(
        message,
        format!(
            "WebSocket connection failed: {}: WebSocket upgrade rejected with status 401",
            server.origin
        )
    );
    assert!(
        !messages()
            .iter()
            .any(|(_, message)| message.contains("URL_SECRET"))
    );
}

#[rstest]
#[case::status(
    StatusCode::SERVICE_UNAVAILABLE,
    "identity",
    AUTH_RESPONSE.to_string(),
    "Unexpected HTTP status code 503: <redacted>"
)]
#[case::incomplete_json(
    StatusCode::OK,
    "identity",
    AUTH_RESPONSE.trim_end_matches(['}', '\n']).to_string(),
    "JSON error: Failed to deserialize authentication response (HTTP 200)"
)]
#[case::invalid_schema(
    StatusCode::OK,
    "identity",
    json!(AUTH_TOKEN).to_string(),
    "JSON error: Failed to deserialize authentication response (HTTP 200)"
)]
#[case::invalid_encoding(
    StatusCode::OK,
    AUTH_TOKEN,
    String::new(),
    "Network error: Authentication HTTP request failed"
)]
#[tokio::test]
async fn test_authentication_failure_logs_omit_token(
    #[case] status: StatusCode,
    #[case] encoding: &'static str,
    #[case] body: String,
    #[case] expected: &str,
) {
    let _capture = capture_logs().await;
    let request_count = Arc::new(AtomicUsize::new(0));
    let server_request_count = Arc::clone(&request_count);

    let router = Router::new().route(
        "/authenticate",
        post(move || async move {
            server_request_count.fetch_add(1, Ordering::Relaxed);
            (status, [(CONTENT_ENCODING, encoding)], body)
        }),
    );

    let (client, server) = start_http_client(router).await;
    let error = client
        .authenticate("test-key", "test-secret", 300)
        .await
        .unwrap_err();

    tokio::time::pause();
    let credential = Credential::new("test-key", "test-secret");
    let mut refresh = pin!(run_auth_token_refresh(
        client,
        credential,
        |_| -> Result<(), Infallible> {
            panic!("Failed authentication must not propagate a token");
        }
    ));
    assert!(poll!(refresh.as_mut()).is_pending());
    tokio::time::advance(AX_AUTH_TOKEN_REFRESH_INTERVAL).await;
    tokio::time::resume();

    let warning = format!(
        "AX authentication token refresh failed: authentication request failed: {expected}"
    );
    tokio::select! {
        () = &mut refresh => panic!("Authentication refresh exited"),
        () = wait_until_async(
            || async { messages().iter().any(|(level, message)| *level == Level::Warn && message == &warning) },
            Duration::from_secs(5),
        ) => {}
    }
    server.abort();

    assert_eq!(request_count.load(Ordering::Relaxed), 2);
    assert_eq!(error.to_string(), expected);
    assert!(!format!("{error:?}").contains(AUTH_TOKEN));
    assert!(
        !messages()
            .iter()
            .any(|(_, message)| message.contains(AUTH_TOKEN))
    );
}

#[tokio::test]
async fn test_authentication_preserves_request_and_installs_token() {
    let router = Router::new()
        .route(
            "/authenticate",
            post(|Json(request): Json<Value>| async move {
                assert_eq!(
                    request,
                    json!({"api_key": "test-key", "api_secret": "test-secret", "expiration_seconds": 300})
                );
                AUTH_RESPONSE
            }),
        )
        .route(
            "/whoami",
            get(|headers: HeaderMap| async move {
                assert_eq!(headers[AUTHORIZATION], format!("Bearer {AUTH_TOKEN}"));
                include_str!("../test_data/http_get_whoami.json")
            }),
        );

    let (client, server) = start_http_client(router).await;

    let token = client
        .authenticate("test-key", "test-secret", 300)
        .await
        .unwrap();
    let fees = client.request_account_fees().await.unwrap();
    server.abort();

    assert_eq!(token.expose_secret(), AUTH_TOKEN);
    assert_eq!(fees, (dec!(0.0002), dec!(0.0025)));
}

async fn start_http_client(router: Router) -> (AxHttpClient, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
    let client = AxHttpClient::new(Some(format!("http://{addr}")), None, 5, 1, 1, 1, None).unwrap();
    (client, server)
}
