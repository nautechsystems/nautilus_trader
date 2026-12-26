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

use std::{sync::mpsc, time::Duration};

use nautilus_coinbase::{
    CoinbaseDataClient, CoinbaseDataClientConfig, common::consts::COINBASE_CLIENT_ID,
};
use nautilus_common::{
    clients::DataClient,
    live::{runner::replace_data_event_sender, set_runtime},
    messages::{DataEvent, data::RequestInstrument},
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::identifiers::InstrumentId;
use rstest::rstest;

#[rstest]
#[tokio::test]
async fn test_drop_completes_request_before_first_poll() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let (started, worker_started) = tokio::sync::oneshot::channel();
    let (release, worker_release) = mpsc::channel();

    let blocker = runtime.spawn(async move {
        started.send(()).unwrap();

        // Hold the only worker so the accepted request cannot poll before drop
        let _ = worker_release.recv();
    });

    set_runtime(runtime).unwrap();
    tokio::time::timeout(Duration::from_secs(5), worker_started)
        .await
        .unwrap()
        .unwrap();

    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(sender);

    let config = CoinbaseDataClientConfig {
        base_url_rest: Some("http://127.0.0.1:1".to_string()),
        base_url_ws: Some("ws://127.0.0.1:1".to_string()),
        ..CoinbaseDataClientConfig::default()
    };

    let client = CoinbaseDataClient::new(*COINBASE_CLIENT_ID, config).unwrap();
    let (unused_sender, _unused_receiver) = tokio::sync::mpsc::unbounded_channel();
    replace_data_event_sender(unused_sender);

    let instrument_id = InstrumentId::from("BTC-USD.COINBASE");
    let request_id = UUID4::new();

    let request = RequestInstrument::new(
        instrument_id,
        None,
        None,
        Some(*COINBASE_CLIENT_ID),
        request_id,
        UnixNanos::default(),
        None,
    );

    client.request_instrument(request).unwrap();
    drop(client);
    release.send(()).unwrap();

    let (event, remaining) = tokio::time::timeout(Duration::from_secs(5), async {
        blocker.await.unwrap();
        let event = receiver.recv().await;
        let remaining = receiver.recv().await;
        (event, remaining)
    })
    .await
    .unwrap();

    let Some(DataEvent::RequestFailed(failure)) = event else {
        panic!("Expected cancellation failure, was: {event:?}");
    };

    assert_eq!(failure.request_id, request_id);
    assert_eq!(failure.reason, "instrument request cancelled");
    assert!(failure.response.is_none());
    assert!(remaining.is_none(), "unexpected second completion");
}
