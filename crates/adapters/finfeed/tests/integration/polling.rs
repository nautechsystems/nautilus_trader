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

//! Shared polling test fixtures and log capture.

use std::time::Duration;

use nautilus_common::{clients::DataClient, messages::DataEvent};
use nautilus_core::string::secret::SecretString;
use nautilus_finfeed::{
    config::FinFeedDataClientConfig, data::FinFeedDataClient, http::client::FinFeedHttpConfig,
    instruments::FinFeedInstrumentSelection, websocket::client::FinFeedWsConfig,
};
use nautilus_model::{data::Data, identifiers::ClientId};
use nautilus_network::{
    dst::{task, time},
    retry::RetryConfig,
};
use serde_json::Value;
use tokio::io::AsyncWriteExt;

use super::dst::{HttpPeer, POLL_SILENCE, bind_peer, wait_for_http_idle};

const MARKET: &str = include_str!("../../test_data/polymarket-market.json");

pub(super) fn capture_diagnostics() -> &'static std::sync::Mutex<Vec<(log::Level, String)>> {
    static INSTALL_LOGGER: std::sync::Once = std::sync::Once::new();
    INSTALL_LOGGER.call_once(|| {
        log::set_logger(&SATURATION_LOGS).unwrap();
        log::set_max_level(log::LevelFilter::Debug);
    });

    &SATURATION_LOGS.0
}

struct SaturationLogs(std::sync::Mutex<Vec<(log::Level, String)>>);

static SATURATION_LOGS: SaturationLogs = SaturationLogs(std::sync::Mutex::new(Vec::new()));

impl log::Log for SaturationLogs {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() <= log::Level::Debug
            && matches!(
                metadata.target(),
                "nautilus_finfeed::data"
                    | "nautilus_finfeed::data::poll"
                    | "nautilus_finfeed::parse"
                    | "nautilus_finfeed::http::parse"
                    | "nautilus_finfeed::http::client"
                    | "nautilus_finfeed::websocket::client"
                    | "nautilus_finfeed::websocket::parse"
            )
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            self.0
                .lock()
                .unwrap()
                .push((record.level(), record.args().to_string()));
        }
    }

    fn flush(&self) {}
}

pub(super) async fn wait_for_retry_backoff(client: &FinFeedDataClient) {
    wait_for_http_idle(client).await;
}

pub(super) fn second_definition(second_id: &str) -> String {
    let mut second: Value = serde_json::from_str(MARKET).unwrap();
    second["market_id"] = Value::String(second_id.into());
    let mut tokens: Value =
        serde_json::from_str(second["source_specific_data"]["Tokens"].as_str().unwrap()).unwrap();
    tokens[1]["token_id"] = Value::String("12345".into());
    second["source_specific_data"]["Tokens"] = Value::String(tokens.to_string());
    second.to_string()
}

pub(super) async fn connected_selection(
    http: FinFeedHttpConfig,
    market_ids: Vec<String>,
    poll_interval_ms: u64,
) -> (
    FinFeedDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    connected_selection_ws(
        http,
        FinFeedWsConfig::default(),
        market_ids,
        poll_interval_ms,
    )
    .await
}

pub(super) async fn connected_selection_ws(
    http: FinFeedHttpConfig,
    ws: FinFeedWsConfig,
    market_ids: Vec<String>,
    poll_interval_ms: u64,
) -> (
    FinFeedDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let count = market_ids.len();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

    let config = FinFeedDataClientConfig {
        api_key: Some(SecretString::from("test-api-key")),
        http,
        ws,
        instruments: vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: market_ids.iter().map(|id| id.as_str().into()).collect(),
        }],
        poll_interval_ms,
        poll_limit: 100,
        ..Default::default()
    };

    let mut client =
        FinFeedDataClient::new(ClientId::from("FINFEED"), config, sender.into()).unwrap();
    client.connect().await.unwrap();

    for _ in 0..count {
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DataEvent::Data(Data::Instrument(_))
        ));
    }

    (client, receiver)
}

pub(super) async fn event(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> Data {
    let DataEvent::Data(data) = time::timeout(Duration::from_secs(3), receiver.recv())
        .await
        .unwrap()
        .unwrap()
    else {
        panic!("expected data tick")
    };

    match data {
        Data::Quote(tick) => {
            assert_eq!(tick.bid_price.precision, 4);
            assert_eq!(tick.ask_price.precision, 4);
            assert_eq!(tick.bid_size.precision, 6);
            assert_eq!(tick.ask_size.precision, 6);
        }
        Data::Trade(tick) => {
            assert_eq!(tick.price.precision, 4);
            assert_eq!(tick.size.precision, 6);
        }
        _ => panic!("expected quote or trade tick"),
    }

    data
}

pub(super) async fn timed_peer(
    responses: Vec<(u16, impl Into<String> + Send + 'static, Duration)>,
) -> (
    HttpPeer,
    FinFeedHttpConfig,
    tokio::sync::mpsc::UnboundedReceiver<(usize, time::Instant)>,
) {
    let (listener, address) = bind_peer().await;
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel();

    let config = FinFeedHttpConfig {
        base_url: format!("http://{address}/v1/").into(),
        min_request_interval_ms: 1,
        retry: RetryConfig {
            initial_delay_ms: 10,
            max_delay_ms: 1000,
            jitter_ms: 0,
            max_retries: 2,
            max_elapsed_ms: Some(5000),
            ..Default::default()
        },
        ..Default::default()
    };

    let peer = HttpPeer::spawn(move |mut cancellations| async move {
        let mut requests = Vec::new();
        let mut delayed = Vec::new();

        for (i, (status, body, delay)) in responses.into_iter().enumerate() {
            let body = body.into();
            let (mut stream, request) = cancellations.accept(&listener).await;
            requests.push(request);
            let _ = sender.send((i, time::Instant::now()));

            let headers = if status == 429 {
                "Retry-After: 1\r\n"
            } else {
                ""
            };

            let response = format!(
                "HTTP/1.1 {status} Response\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n{body}",
                body.len()
            );

            if delay.is_zero() {
                stream.write_all(response.as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
            } else {
                delayed.push(task::spawn(async move {
                    time::sleep(delay).await;
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.flush().await;
                }));
            }
        }

        assert!(
            time::timeout(POLL_SILENCE, listener.accept())
                .await
                .is_err(),
            "unexpected overlapping or queued poll"
        );

        for response in delayed {
            response.await.unwrap();
        }

        requests
    });

    (peer, config, receiver)
}
