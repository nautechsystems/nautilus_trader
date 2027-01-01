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

//! Standalone WebSocket trace-logging redaction test with its own process-global logger.

#![cfg(not(all(feature = "simulation", madsim)))]

use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use nautilus_common::{
    clients::DataClient,
    messages::{DataEvent, data::SubscribeQuotes},
};
use nautilus_core::{UUID4, UnixNanos, string::secret::SecretString};
use nautilus_finfeed::{
    common::symbol::to_instrument_id, config::FinFeedDataClientConfig, data::FinFeedDataClient,
    http::client::FinFeedHttpConfig, instruments::FinFeedInstrumentSelection,
    websocket::client::FinFeedWsConfig,
};
use nautilus_model::{data::Data, identifiers::ClientId};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::TcpListener,
};
use tokio_tungstenite::{
    accept_hdr_async,
    tungstenite::{
        Message as TgMessage,
        handshake::server::{Request as UpgradeRequest, Response as UpgradeResponse},
    },
};

const EXCHANGES: &str = include_str!("../test_data/exchanges.json");
const POLY_MARKET: &str = include_str!("../test_data/polymarket-market.json");
const MARKET_ID: &str = "TEST-OUTCOME_NO";

struct TraceCapture(Arc<Mutex<Vec<(log::Level, String, String)>>>);

impl log::Log for TraceCapture {
    fn enabled(&self, _metadata: &log::Metadata<'_>) -> bool {
        true
    }

    fn log(&self, record: &log::Record<'_>) {
        // Exclude the test-only mock server's own tungstenite server-side handshake log
        if record.target() == "tungstenite::handshake::server" {
            return;
        }

        self.0.lock().unwrap().push((
            record.level(),
            record.target().to_owned(),
            format!("{}", record.args()),
        ));
    }

    fn flush(&self) {}
}

#[tokio::test]
async fn ws_upgrade_redacts_api_key_at_trace_log_level() {
    let captured = Arc::new(Mutex::new(Vec::new()));
    log::set_boxed_logger(Box::new(TraceCapture(Arc::clone(&captured))))
        .expect("standalone logging test owns the global logger");
    log::set_max_level(log::LevelFilter::Trace);

    let http_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let http_addr = http_listener.local_addr().unwrap();

    let http_server = tokio::spawn(async move {
        for body in [EXCHANGES, POLY_MARKET] {
            let (mut stream, _) = http_listener.accept().await.unwrap();
            let mut buf = [0_u8; 4096];
            let _ = stream.read(&mut buf).await.unwrap();
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len(),
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.flush().await.unwrap();
        }
    });

    let ws_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let ws_addr = ws_listener.local_addr().unwrap();
    let (acked_tx, acked_rx) = tokio::sync::oneshot::channel();

    let ws_server = tokio::spawn(async move {
        let (stream, _) = ws_listener.accept().await.unwrap();
        // Hold the HTTP 101 upgrade past the initial 2-cell/s refill window so the post-drop
        // backoff assertion proves the SocketState::Connected burst clamp rather than initial refill
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        let mut headers = BTreeMap::new();

        let ws_stream = accept_hdr_async(stream, |req: &UpgradeRequest, resp: UpgradeResponse| {
            for (name, value) in req.headers() {
                if let Ok(v) = value.to_str() {
                    headers.insert(name.as_str().to_ascii_lowercase(), v.to_owned());
                }
            }

            Ok(resp)
        })
        .await
        .unwrap();

        assert_eq!(
            headers.get("authorization").map(String::as_str),
            Some("test-api-key")
        );

        // Drop TCP immediately after upgrade (before hello) to verify the reconnect quota
        // is already clamped before transport tasks start, with zero ERROR logs or early dials
        let dropped_at = tokio::time::Instant::now();
        drop(ws_stream);
        let (stream2, _) = ws_listener.accept().await.unwrap();
        assert!(
            dropped_at.elapsed() >= Duration::from_millis(800),
            "shared controller dialed before FinFeed backoff elapsed: {:?}",
            dropped_at.elapsed()
        );

        let mut headers2 = BTreeMap::new();

        let mut ws_stream2 =
            accept_hdr_async(stream2, |req: &UpgradeRequest, resp: UpgradeResponse| {
                for (name, value) in req.headers() {
                    if let Ok(v) = value.to_str() {
                        headers2.insert(name.as_str().to_ascii_lowercase(), v.to_owned());
                    }
                }

                Ok(resp)
            })
            .await
            .unwrap();

        assert_eq!(
            headers2.get("authorization").map(String::as_str),
            Some("test-api-key")
        );

        let TgMessage::Text(hello2) =
            tokio::time::timeout(Duration::from_secs(5), ws_stream2.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap()
        else {
            panic!("expected reconnect hello frame");
        };

        ws_stream2.send(TgMessage::Text(hello2)).await.unwrap();
        let _ = acked_tx.send(());

        while let Some(Ok(frame)) = ws_stream2.next().await {
            if matches!(frame, TgMessage::Close(_)) {
                break;
            }
        }
    });

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

    let config = FinFeedDataClientConfig {
        api_key: Some(SecretString::from("test-api-key")),
        http: FinFeedHttpConfig {
            base_url: format!("http://{http_addr}/v1/").into(),
            min_request_interval_ms: 1,
            ..Default::default()
        },
        ws: FinFeedWsConfig {
            polymarket_url: format!("ws://{ws_addr}/").into(),
            ..Default::default()
        },
        instruments: vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
        poll_interval_ms: 100,
        poll_limit: 100,
        connect_timeout_secs: 10,
    };

    let mut client =
        FinFeedDataClient::new(ClientId::from("FINFEED"), config, sender.into()).unwrap();
    client.connect().await.unwrap();
    assert!(matches!(
        receiver.try_recv().unwrap(),
        DataEvent::Data(Data::Instrument(_))
    ));

    let poly_id = to_instrument_id("POLYMARKET", MARKET_ID).unwrap();
    client
        .subscribe_quotes(SubscribeQuotes::new(
            poly_id,
            Some(client.client_id()),
            None,
            UUID4::new(),
            UnixNanos::from(0),
            None,
            None,
        ))
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), http_server)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), acked_rx)
        .await
        .unwrap()
        .unwrap();
    client.disconnect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), ws_server)
        .await
        .unwrap()
        .unwrap();

    let logs = captured.lock().unwrap();
    assert!(!logs.is_empty(), "expected trace logs to be captured");
    assert!(
        !logs.iter().any(|(_, _, msg)| msg.contains("test-api-key")),
        "API key leaked into TRACE logs: {:?}",
        logs.iter()
            .filter(|(_, _, msg)| msg.contains("test-api-key"))
            .map(|(_, target, _)| target)
            .collect::<Vec<_>>()
    );
    assert!(
        !logs.iter().any(|(level, _, _)| *level == log::Level::Error),
        "routine WebSocket connect, drop, and reconnect emitted ERROR logs: {:?}",
        logs.iter()
            .filter(|(level, _, _)| *level == log::Level::Error)
            .collect::<Vec<_>>()
    );
}
