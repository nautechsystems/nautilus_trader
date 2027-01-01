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

use ahash::AHashMap;
use nautilus_databento::live::{DatabentoLiveClient, DatabentoMessage};
use nautilus_model::{
    data::Data,
    identifiers::InstrumentId,
    types::{Price, Quantity},
};
use rstest::rstest;

use crate::common::{
    TEST_DATASET, TEST_KEY, mock_server::MockLsgServer, publishers_path, symbol_mapping_msg,
    trade_msg,
};

const TIMEOUT: Duration = Duration::from_secs(5);

fn create_live_client() -> DatabentoLiveClient {
    DatabentoLiveClient::new(
        TEST_KEY.to_string(),
        TEST_DATASET.to_string(),
        publishers_path(),
        false,
        None,
        None,
    )
    .unwrap()
}

fn parse_lsg_fields(line: &str) -> AHashMap<String, String> {
    line.trim()
        .split('|')
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            Some((k.to_owned(), v.to_owned()))
        })
        .collect()
}

#[rstest]
#[tokio::test]
async fn test_subscribe_uses_explicit_parent_stype() {
    let server = MockLsgServer::new(TEST_DATASET).await;
    server.authenticate();
    let sub_line = server.expect_subscription_line();
    let started = server.start_notify();

    let mut client = create_live_client();
    client
        .subscribe(
            "definition".to_string(),
            vec![InstrumentId::from("ES.FUT.GLBX")],
            None,
            None,
            None,
            Some("parent".to_string()),
        )
        .unwrap();

    let (handler, _msg_rx) = client.start().unwrap();
    let mut handler = handler.with_gateway_addr(server.addr());

    let handle = tokio::spawn(async move { handler.run().await });

    let line = tokio::time::timeout(TIMEOUT, sub_line)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(TIMEOUT, started)
        .await
        .unwrap()
        .unwrap();

    let fields = parse_lsg_fields(&line);
    assert_eq!(fields["schema"], "definition");
    assert_eq!(fields["stype_in"], "parent");
    assert_eq!(fields["symbols"], "ES.FUT");

    client.close().unwrap();
    handle.await.unwrap().unwrap();
    server.stop().await;
}

#[rstest]
fn test_subscribe_rejects_invalid_stype() {
    let mut client = create_live_client();

    let err = client
        .subscribe(
            "definition".to_string(),
            vec![InstrumentId::from("ES.FUT.GLBX")],
            None,
            None,
            None,
            Some("not-a-stype".to_string()),
        )
        .unwrap_err();

    assert!(err.to_string().contains("not-a-stype"));
}

#[rstest]
fn test_close_after_handler_exit_marks_closed() {
    let mut client = create_live_client();
    let (handler, _msg_rx) = client.start().unwrap();
    drop(handler);

    client.close().unwrap();

    assert!(!client.is_running());
    assert!(client.is_closed());
}

#[rstest]
#[case(2, "CLZ29-CLF30.XNYM")]
#[case(1, "CLZ9-CLF0.XNYM")]
#[tokio::test]
async fn test_live_subscription_preserves_native_symbols_venue_and_precision(
    #[case] digits: u8,
    #[case] id: InstrumentId,
) {
    let server = MockLsgServer::new(TEST_DATASET).await;
    server.authenticate();
    let sub_line = server.expect_subscription_line();
    server.start();
    server.send_record(symbol_mapping_msg(1, "CLZ9-CLF0"));
    let mut trade = trade_msg(1, 75_125_000_000, 7);
    let ts = "2029-01-01T00:00:00Z"
        .parse::<jiff::Timestamp>()
        .unwrap()
        .as_nanosecond() as u64;
    trade.hd.ts_event = ts;
    trade.ts_recv = ts;
    server.send_record(trade);

    let mut client = create_live_client().with_futures_year_digits(digits.try_into().unwrap());
    client
        .subscribe(
            "trades".to_string(),
            vec![id],
            None,
            None,
            Some(vec![Some(3)]),
            None,
        )
        .unwrap();

    let (handler, mut msg_rx) = client.start().unwrap();
    let mut handler = handler.with_gateway_addr(server.addr());

    let handle = tokio::spawn(async move { handler.run().await });

    let line = tokio::time::timeout(TIMEOUT, sub_line)
        .await
        .unwrap()
        .unwrap();
    let fields = parse_lsg_fields(&line);
    assert_eq!(fields["schema"], "trades");
    assert_eq!(fields["symbols"], "CLZ9-CLF0");

    let msg = tokio::time::timeout(TIMEOUT, msg_rx.recv())
        .await
        .unwrap()
        .unwrap();

    let DatabentoMessage::Data(Data::Trade(trade)) = msg else {
        panic!("expected Data::Trade, was {msg:?}");
    };

    assert_eq!(trade.instrument_id, id);
    assert_eq!(trade.price.precision, 3);
    assert_eq!(trade.price, Price::from("75.125"));
    assert_eq!(trade.size, Quantity::from(7));
    assert_eq!(trade.ts_event, ts);

    client.close().unwrap();
    handle.await.unwrap().unwrap();
    server.stop().await;
}
