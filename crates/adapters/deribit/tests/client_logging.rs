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
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use nautilus_core::AtomicSet;
use nautilus_deribit::{
    common::enums::DeribitEnvironment,
    websocket::{
        client::DeribitWebSocketClient, handler::DeribitWsFeedHandler, messages::NautilusWsMessage,
    },
};
use nautilus_model::identifiers::AccountId;
use nautilus_network::{
    RECONNECTED,
    websocket::{AuthTracker, SubscriptionState},
};
use parking_lot::Mutex;
use rstest::rstest;
#[path = "../../../network/tests/integration/common/client_logging.rs"]
mod client_logging;
use client_logging::{REQUEST_TARGET, capture_logs, messages, start_server};
use tokio_tungstenite::tungstenite::Message;

#[tokio::test]
async fn test_deribit_connection_logging() {
    let _capture = capture_logs().await;
    let server = start_server(1, None).await;
    let mut client = DeribitWebSocketClient::new_unauthenticated(
        Some(server.url.clone()),
        30,
        DeribitEnvironment::Testnet,
    )
    .unwrap();
    let debug = format!("{client:?}");
    tokio::time::timeout(Duration::from_secs(5), client.connect())
        .await
        .unwrap()
        .unwrap();
    let requests = tokio::time::timeout(Duration::from_secs(5), server.requests)
        .await
        .unwrap()
        .unwrap();
    let logs = messages();
    client.close().await.unwrap();
    server.task.abort();
    assert_eq!(requests, vec![REQUEST_TARGET.to_string()]);
    assert!(debug.contains(&format!("url: {:?}", server.origin)));
    assert!(!debug.contains("URL_SECRET"));
    assert!(logs.contains(&(
        log::Level::Debug,
        format!("Connecting to WebSocket: {}", server.origin)
    )));
    assert!(
        !logs
            .iter()
            .any(|(_, message)| message.contains("URL_SECRET")),
        "logs: {logs:?}"
    );
}

#[rstest]
#[case::short(0)]
#[case::truncated(5_000)]
#[tokio::test]
async fn test_unreadable_private_trade_warning_omits_account_data(#[case] padding: usize) {
    let _capture = capture_logs().await;
    let (_cmd_tx, cmd_rx) = tokio::sync::mpsc::unbounded_channel();
    let (raw_tx, raw_rx) = tokio::sync::mpsc::unbounded_channel();
    let (out_tx, _out_rx) = tokio::sync::mpsc::unbounded_channel();

    let mut handler = DeribitWsFeedHandler::new(
        Arc::new(AtomicBool::new(false)),
        cmd_rx,
        raw_rx,
        out_tx,
        AuthTracker::new(),
        SubscriptionState::new('.'),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        Arc::new(AtomicSet::new()),
        Some(AccountId::from("DERIBIT-001")),
        true,
        Arc::new(Mutex::new(Vec::new())),
    );

    let mut frame: serde_json::Value =
        serde_json::from_str(include_str!("../test_data/ws_user_trades_replay.json")).unwrap();
    let trade = &mut frame["params"]["data"];
    trade["label"] = "PRIVATE_LABEL".into();
    trade["user_id"] = "PRIVATE_USER".into();
    trade["tick_direction"] = format!("bad\ndirection{}", "0".repeat(padding)).into();
    raw_tx
        .send(Message::Text(frame.to_string().into()))
        .unwrap();
    raw_tx.send(Message::Text(RECONNECTED.into())).unwrap();

    let last = tokio::time::timeout(Duration::from_secs(5), handler.next())
        .await
        .unwrap();

    let warnings: Vec<String> = messages()
        .into_iter()
        .filter(|(level, _)| *level == log::Level::Warn)
        .map(|(_, message)| message)
        .collect();

    let [warning] = warnings.as_slice() else {
        panic!("expected one warning, was {warnings:?}");
    };

    assert!(matches!(last, Some(NautilusWsMessage::Reconnected)));
    assert!(
        warning.contains(
            r#"trade_id="307519302", order_id="BTC-104817402701", instrument_name="BTC-PERPETUAL""#
        ),
        "warning was {warning}"
    );
    assert!(warning.contains(r"bad\ndirection"), "warning was {warning}");
    assert!(!warning.contains("PRIVATE_"), "warning was {warning}");
    assert!(!warning.contains('\n'), "warning was {warning}");
    assert!(warning.len() < 600, "length was {}", warning.len());
}
