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

use std::{cell::RefCell, rc::Rc, time::Duration};

use axum::{Router, http::StatusCode, routing::post};
use nautilus_common::{cache::Cache, clients::ExecutionClient, clock::VirtualClock};
use nautilus_execution::{client::core::ExecutionClientCore, engine::ExecutionEngine};
use nautilus_hyperliquid::{
    common::{
        consts::{HYPERLIQUID_CLIENT_ID, HYPERLIQUID_VENUE},
        enums::HyperliquidEnvironment,
    },
    config::HyperliquidExecutionClientConfig,
    execution::HyperliquidExecutionClient,
    websocket::client::HyperliquidWebSocketClient,
};
use nautilus_model::{
    enums::{AccountType, OmsType},
    identifiers::{AccountId, TraderId},
};
use nautilus_network::websocket::TransportBackend;
use rstest::rstest;

#[path = "../../../network/tests/integration/common/client_logging.rs"]
mod client_logging;

use client_logging::{REQUEST_TARGET, capture_logs, messages, start_server};

#[rstest]
#[case(TransportBackend::Tungstenite)]
#[case(TransportBackend::Sockudo)]
#[tokio::test]
async fn test_hyperliquid_connection_logging(#[case] backend: TransportBackend) {
    let _capture = capture_logs().await;
    let server = start_server(1, None).await;

    let mut client = HyperliquidWebSocketClient::new(
        Some(server.url.clone()),
        HyperliquidEnvironment::Testnet,
        None,
        backend,
        None,
    );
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
    client.disconnect().await.unwrap();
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
    assert!(
        logs.iter()
            .any(|(level, message)| *level == log::Level::Debug
                && message.contains(&server.origin)
                && message.contains("connected"))
    );
}

#[rstest]
#[case::unknown_dex(
    StatusCode::OK,
    "[null]",
    "Unknown Hyperliquid builder dex in execution perp_dexes. Names are case-sensitive"
)]
#[case::unavailable_list(
    StatusCode::BAD_REQUEST,
    "PROVIDER_RESPONSE_SENTINEL",
    "Failed to validate Hyperliquid execution perp_dexes using perpDexs"
)]
#[case::invalid_response(
    StatusCode::OK,
    r#""PROVIDER_RESPONSE_SENTINEL""#,
    "Failed to validate Hyperliquid execution perp_dexes using perpDexs"
)]
#[tokio::test]
async fn test_hyperliquid_logs_perp_dex_validation_failure(
    #[case] status: StatusCode,
    #[case] body: &'static str,
    #[case] diagnostic: &str,
) {
    let _capture = capture_logs().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = Router::new().route("/info", post(move || async move { (status, body) }));
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    let cache = Rc::new(RefCell::new(Cache::default()));

    let core = ExecutionClientCore::new(
        TraderId::new("TESTER-001"),
        *HYPERLIQUID_CLIENT_ID,
        *HYPERLIQUID_VENUE,
        OmsType::Netting,
        AccountId::new("HYPERLIQUID-001"),
        AccountType::Margin,
        None,
        cache.clone(),
    );

    let wallet = alloy::signers::local::PrivateKeySigner::random();
    let config = HyperliquidExecutionClientConfig::builder()
        .private_key(format!("{:#x}", wallet.to_bytes()).into())
        .environment(HyperliquidEnvironment::Testnet)
        .base_url_http(format!("http://{addr}/info"))
        .base_url_exchange(format!("http://{addr}/exchange"))
        .base_url_ws(format!("ws://{addr}/ws"))
        .max_retries(0)
        .perp_dexes(vec!["CONFIG_VALUE_SENTINEL".to_owned()])
        .build();
    let mut client = HyperliquidExecutionClient::new(core, config).unwrap();
    let direct_error = client.connect().await.unwrap_err();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = ExecutionEngine::new(clock, cache, None);
    engine.register_client(Box::new(client)).unwrap();

    let error = engine.connect().await.unwrap_err();
    let logs = messages();
    server.abort();

    assert_eq!(
        error.to_string(),
        format!(
            "Failed to connect execution clients: {}",
            *HYPERLIQUID_CLIENT_ID
        ),
    );
    assert!(
        logs.iter()
            .any(|(level, message)| *level == log::Level::Error && message == diagnostic)
    );
    assert!(!format!("{direct_error:#}").contains("PROVIDER_RESPONSE_SENTINEL"));
    assert!(!format!("{direct_error:?}").contains("PROVIDER_RESPONSE_SENTINEL"));
    assert!(logs.iter().all(|(_, message)| {
        !message.contains("CONFIG_VALUE_SENTINEL")
            && !message.contains("PROVIDER_RESPONSE_SENTINEL")
    }));
}
