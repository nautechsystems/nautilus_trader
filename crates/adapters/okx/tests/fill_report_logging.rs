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

use std::sync::Mutex;

use axum::{Json, Router, routing::get};
use nautilus_core::UnixNanos;
use nautilus_model::identifiers::AccountId;
use nautilus_okx::{
    common::{
        enums::{OKXEnvironment, OKXInstrumentType},
        parse::parse_instrument_any,
    },
    http::client::OKXHttpClient,
};
use rstest::rstest;
use serde_json::{Value, json};

struct FillReportLogger(Mutex<Vec<String>>);

impl log::Log for FillReportLogger {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.level() == log::Level::Warn && metadata.target() == "nautilus_okx::http::client"
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            self.0.lock().unwrap().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

#[rstest]
#[tokio::test]
async fn test_warns_for_orderless_fills_with_cached_and_uncached_instruments() {
    static WARNINGS: FillReportLogger = FillReportLogger(Mutex::new(Vec::new()));

    log::set_logger(&WARNINGS).unwrap();
    log::set_max_level(log::LevelFilter::Warn);

    let mut cached: Value =
        serde_json::from_str(include_str!("../test_data/http_transaction_detail.json")).unwrap();
    cached["instType"] = json!("SWAP");
    cached["instId"] = json!("BTC-USDT-SWAP");
    cached["fillSz"] = json!("2.04");
    cached["ordId"] = json!("");
    cached["clOrdId"] = json!("");
    cached["subType"] = json!("206");

    let mut uncached = cached.clone();
    uncached["instId"] = json!("ETH-USDT-SWAP");
    uncached["tradeId"] = json!("123456790");
    uncached["billId"] = json!("bill_455");

    let body = json!({"code": "0", "msg": "", "data": [cached, uncached]});
    let router = Router::new().route(
        "/api/v5/trade/fills",
        get(move || {
            let body = body.clone();
            async move { Json(body) }
        }),
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();

    let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let client = OKXHttpClient::with_credentials(
        Some("test_key".to_string()),
        Some("test_secret".to_string()),
        Some("test_passphrase".to_string()),
        Some(format!("http://{addr}")),
        5,
        0,
        1000,
        10_000,
        OKXEnvironment::Live,
        None,
    )
    .unwrap();

    let definitions: Value =
        serde_json::from_str(include_str!("../test_data/http_get_instruments_swap.json")).unwrap();
    let definition = definitions["data"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["instId"] == "BTC-USDT-SWAP")
        .unwrap();
    let definition = serde_json::from_value(definition.clone()).unwrap();
    let instrument = parse_instrument_any(&definition, None, None, UnixNanos::default())
        .unwrap()
        .unwrap();
    client.cache_instrument(instrument);

    let reports = client
        .request_fill_reports(
            AccountId::new("OKX-001"),
            Some(OKXInstrumentType::Swap),
            None,
            None,
            None,
            None,
        )
        .await
        .unwrap();
    server.abort();

    assert!(reports.is_empty());
    assert_eq!(
        *WARNINGS.0.lock().unwrap(),
        [
            "Skipping fill without an order ID: instrument=BTC-USDT-SWAP, trade_id=123456789",
            "Instrument ETH-USDT-SWAP missing from cache",
            "Skipping fill without an order ID: instrument=ETH-USDT-SWAP, trade_id=123456790",
        ],
    );
}
