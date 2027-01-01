// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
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

use std::time::Duration;

use nautilus_coinbase::{
    http::parse::{parse_instrument, parse_order_status_report},
    websocket::client::CoinbaseWebSocketClient,
};
use nautilus_core::UnixNanos;
use nautilus_model::identifiers::AccountId;
use nautilus_network::websocket::TransportBackend;
use rstest::rstest;
use serde_json::Value;

#[path = "../../../network/tests/integration/common/client_logging.rs"]
mod client_logging;

use client_logging::{REQUEST_TARGET, capture_logs, messages, start_server};

#[rstest]
#[case(TransportBackend::Tungstenite)]
#[case(TransportBackend::Sockudo)]
#[tokio::test]
async fn test_coinbase_connection_logging(#[case] backend: TransportBackend) {
    let _capture = capture_logs().await;
    let server = start_server(1, None).await;
    let mut client = CoinbaseWebSocketClient::new(&server.url, backend, None);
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
#[case::whitespace(" ")]
#[case::non_ascii("client-é\n")]
#[tokio::test]
async fn test_invalid_client_order_id_warning_names_order(#[case] client_order_id: &str) {
    let product = serde_json::from_str(include_str!("../test_data/http_product.json")).unwrap();
    let instrument = parse_instrument(&product, UnixNanos::default()).unwrap();
    let mut response: Value =
        serde_json::from_str(include_str!("../test_data/http_order.json")).unwrap();
    response["order"]["order_id"] = "venue\n1".into();
    response["order"]["client_order_id"] = client_order_id.into();
    let order = serde_json::from_value(response["order"].clone()).unwrap();
    let _capture = capture_logs().await;

    parse_order_status_report(
        &order,
        &instrument,
        AccountId::from("COINBASE-001"),
        UnixNanos::default(),
    )
    .unwrap();

    let warnings: Vec<_> = messages()
        .into_iter()
        .filter(|(level, _)| *level == log::Level::Warn)
        .map(|(_, message)| message)
        .collect();

    let [warning] = warnings.as_slice() else {
        panic!("expected one warning, was {warnings:?}");
    };

    let expected = format!(
        "Reporting order \"venue\\n1\" without its invalid client order ID {client_order_id:?}"
    );
    assert_eq!(warning, &expected);
}
