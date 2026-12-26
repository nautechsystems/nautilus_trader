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

// Installs a global TRACE logger, so it runs in its own test binary. Only simulation builds use
// the Tungstenite transport, which traces the upgrade request headers.
#![cfg(all(feature = "simulation", madsim))]

use std::{cell::RefCell, rc::Rc, time::Duration};

use futures_util::FutureExt;
use nautilus_common::{
    cache::{Cache, CacheView},
    clock::VirtualClock,
    factories::DataClientFactory,
    live::runner::set_data_event_sender,
    messages::data::SubscribeCustomData,
    testing::wait_until_async,
};
use nautilus_core::{Params, UUID4, string::secret::SecretString, time::get_atomic_clock_realtime};
use nautilus_gridnews::{
    config::GridNewsDataClientConfig, factories::GridNewsDataClientFactory, news::GridNewsEvent,
};
use nautilus_model::{
    data::{CustomDataTrait, DataType},
    identifiers::ClientId,
};
use nautilus_network::dst::net::TcpListener;
use serde_json::json;

const STREAM_ADDR: &str = "127.0.0.1:19370";
const CLIENT_NAME: &str = "NEWS";

struct TraceLogger;

impl log::Log for TraceLogger {
    fn enabled(&self, _metadata: &log::Metadata) -> bool {
        true
    }

    fn log(&self, _record: &log::Record) {}

    fn flush(&self) {}
}

#[madsim::test]
async fn test_stream_refuses_to_connect_with_handshake_tracing() {
    let _ = log::set_logger(&TraceLogger);
    log::set_max_level(log::LevelFilter::Trace);

    let listener = TcpListener::bind(STREAM_ADDR).await.unwrap();
    let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(sender);

    let config = GridNewsDataClientConfig::builder()
        .api_key(SecretString::from("gridnews-test-key"))
        .base_url_ws(format!("ws://{STREAM_ADDR}"))
        .build();
    let cache = CacheView::new(Rc::new(RefCell::new(Cache::default())));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let mut client = GridNewsDataClientFactory
        .create(CLIENT_NAME, &config, cache, clock)
        .unwrap();
    client.connect().await.unwrap();

    let mut error = None;
    wait_until_async(
        || {
            error = client.subscribe(subscribe()).err();
            std::future::ready(error.is_some())
        },
        Duration::from_secs(10),
    )
    .await;

    assert_eq!(
        error.unwrap().to_string(),
        "GridNews stream stopped, reconnect the client"
    );
    assert!(listener.accept().now_or_never().is_none());
}

fn subscribe() -> SubscribeCustomData {
    let params: Params = serde_json::from_value(json!({"symbol": "NBAY"})).unwrap();

    SubscribeCustomData::new(
        Some(ClientId::new(CLIENT_NAME)),
        None,
        DataType::new(GridNewsEvent::type_name_static(), None, None),
        UUID4::new(),
        get_atomic_clock_realtime().get_time_ns(),
        None,
        Some(params),
    )
}
