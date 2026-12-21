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

//! Integration tests for Tardis Machine WebSocket client using mock servers.

use std::{
    net::SocketAddr,
    path::{Path, PathBuf},
    process::{Command, Output},
    sync::Arc,
};

use axum::{
    Router,
    extract::{
        State,
        ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code},
    },
    response::IntoResponse,
    routing::get,
};
use futures_util::{SinkExt, StreamExt, TryStreamExt};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{Data, TradeTick},
    enums::{AggressorSide, BookType},
    identifiers::{InstrumentId, TradeId},
    orderbook::OrderBook,
    types::{Price, Quantity},
};
use nautilus_tardis::{
    common::enums::TardisExchange,
    config::BookSnapshotOutput,
    machine::{
        message::WsMessage,
        parse::parse_tardis_ws_message_data,
        types::{ReplayNormalizedRequestOptions, TardisInstrumentMiniInfo, TardisMachineClient},
    },
};
use rstest::rstest;
use rust_decimal_macros::dec;
use ustr::Ustr;

const TRADE_FIXTURE: &str = include_str!("../../test_data/trade.json");
const BOOK_CHANGE_FIXTURE: &str = include_str!("../../test_data/book_change.json");
const BAR_FIXTURE: &str = include_str!("../../test_data/bar.json");
const DISCONNECT_FIXTURE: &str = include_str!("../../test_data/disconnect.json");
const OPTION_SUMMARY_FIXTURE: &str = include_str!("../../test_data/option_summary.json");

#[rstest]
#[ignore = "Requires Node.js and TARDIS_NODE_MODULE pointing to an installed tardis-dev package"]
fn test_deribit_snapshot_queued_updates_with_tardis_node() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    let output = run_tardis_node_script(
        "normalize_deribit.mjs",
        &[root.join("test_data/deribit_queued_book_updates.json")],
    );
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );

    let instrument_id = InstrumentId::from("BTC-PERPETUAL.DERIBIT");

    let info = Arc::new(TardisInstrumentMiniInfo::new(
        instrument_id,
        Some(Ustr::from("BTC-PERPETUAL")),
        TardisExchange::Deribit,
        1,
        0,
    ));
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    let normalized = String::from_utf8(output.stdout).unwrap();
    let mut batches = 0;

    for line in normalized.lines() {
        let message: WsMessage = serde_json::from_str(line).unwrap();
        for data in parse_tardis_ws_message_data(message, &info, &BookSnapshotOutput::Deltas, false)
        {
            let Data::BookDeltas(deltas) = data else {
                panic!("Expected book deltas, received {data:?}");
            };

            book.apply_deltas(&deltas).unwrap();
            batches += 1;
        }
    }

    assert_eq!(
        book.bids_as_map(None).into_iter().collect::<Vec<_>>(),
        vec![(dec!(100), dec!(7)), (dec!(99), dec!(2))],
    );
    assert_eq!(
        book.asks_as_map(None).into_iter().collect::<Vec<_>>(),
        vec![(dec!(102), dec!(5))],
    );
    assert_eq!(batches, 2);
}

#[rstest]
#[ignore = "Requires Node.js and TARDIS_NODE_MODULE pointing to an installed tardis-dev package"]
fn test_okx_public_websocket_uses_port_443_with_tardis_node() {
    let output = run_tardis_node_script("okx_public_websocket_url.mjs", &[]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

fn run_tardis_node_script(script: &str, args: &[PathBuf]) -> Output {
    let package = std::env::var("TARDIS_NODE_MODULE").expect("TARDIS_NODE_MODULE must be set");
    let root = Path::new(env!("CARGO_MANIFEST_DIR"));
    Command::new("node")
        .arg(root.join("tests/integration").join(script))
        .arg(package)
        .args(args)
        .output()
        .expect("Node.js must be installed")
}

async fn start_mock_ws_server(app: Router) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (addr, handle)
}

async fn handle_replay_ws(ws: WebSocketUpgrade, State(trade): State<String>) -> impl IntoResponse {
    ws.on_upgrade(move |mut socket: WebSocket| async move {
        let _ = socket.send(Message::Text(trade.into())).await;

        let _ = socket
            .send(Message::Close(Some(CloseFrame {
                code: close_code::NORMAL,
                reason: "".into(),
            })))
            .await;
    })
}

async fn handle_disconnect_then_trade_ws(ws: WebSocketUpgrade) -> impl IntoResponse {
    ws.on_upgrade(|mut socket: WebSocket| async move {
        // Send a disconnect message (should be skipped) then a trade
        let _ = socket.send(Message::Text(DISCONNECT_FIXTURE.into())).await;
        let _ = socket.send(Message::Text(TRADE_FIXTURE.into())).await;
        let _ = socket.close().await;
    })
}

fn create_machine_client(addr: SocketAddr) -> TardisMachineClient {
    let base_url = format!("ws://{addr}");
    let mut client =
        TardisMachineClient::new(Some(&base_url), true, BookSnapshotOutput::Deltas).unwrap();

    let info = TardisInstrumentMiniInfo::new(
        InstrumentId::from("BTC-PERPETUAL.DERIBIT"),
        Some(Ustr::from("BTC-PERPETUAL")),
        TardisExchange::Deribit,
        1,
        0,
    );
    client.add_instrument_info(info);
    client
}

#[rstest]
#[case::deribit(TardisExchange::Deribit, "BTC-PERPETUAL", "BTC-PERPETUAL.DERIBIT")]
#[case::historical_bitmex(TardisExchange::Bitmex, "XBTUSD", "XBTUSD.BITMEX")]
#[tokio::test]
async fn test_replay_stream_receives_trade(
    #[case] exchange: TardisExchange,
    #[case] symbol: &str,
    #[case] instrument_id: &str,
) {
    let mut trade: serde_json::Value = serde_json::from_str(TRADE_FIXTURE).unwrap();
    trade["exchange"] = exchange.to_string().into();
    trade["symbol"] = symbol.into();
    let app = Router::new()
        .route("/ws-replay-normalized", get(handle_replay_ws))
        .with_state(trade.to_string());
    let (addr, _handle) = start_mock_ws_server(app).await;
    let base_url = format!("ws://{addr}");
    let mut client =
        TardisMachineClient::new(Some(&base_url), true, BookSnapshotOutput::Deltas).unwrap();
    let instrument_id = InstrumentId::from(instrument_id);
    let info =
        TardisInstrumentMiniInfo::new(instrument_id, Some(Ustr::from(symbol)), exchange, 1, 0);
    client.add_instrument_info(info);

    let options = vec![ReplayNormalizedRequestOptions {
        exchange,
        symbols: Some(vec![symbol.to_string()]),
        from: jiff::civil::Date::new(2024, 1, 1).unwrap(),
        to: jiff::civil::Date::new(2024, 1, 2).unwrap(),
        data_types: vec!["trade".to_string()],
        with_disconnect_messages: Some(false),
    }];

    let stream = client.replay(options).await.unwrap();
    let received: Vec<_> = stream.try_collect().await.unwrap();

    let expected = TradeTick::new(
        instrument_id,
        Price::from("7996.0"),
        Quantity::from(50),
        AggressorSide::Sell,
        TradeId::new("282a0445-0e3a-abeb-f403-11003204ea1b"),
        UnixNanos::from("2019-10-23T10:32:49.669Z"),
        UnixNanos::from("2019-10-23T10:32:49.740Z"),
    );

    assert_eq!(received, [Data::Trade(expected)]);
}

#[rstest]
#[tokio::test]
async fn test_disconnect_message_skipped() {
    let app = Router::new().route(
        "/ws-replay-normalized",
        get(handle_disconnect_then_trade_ws),
    );
    let (addr, _handle) = start_mock_ws_server(app).await;
    let client = create_machine_client(addr);

    let options = vec![ReplayNormalizedRequestOptions {
        exchange: TardisExchange::Deribit,
        symbols: Some(vec!["BTC-PERPETUAL".to_string()]),
        from: jiff::civil::Date::new(2024, 1, 1).unwrap(),
        to: jiff::civil::Date::new(2024, 1, 2).unwrap(),
        data_types: vec!["trade".to_string()],
        with_disconnect_messages: Some(true),
    }];

    let stream = client.replay(options).await.unwrap();
    futures_util::pin_mut!(stream);

    let mut received = Vec::new();

    while let Some(result) = stream.next().await {
        if let Ok(data) = result {
            received.push(data);
        }
    }

    // The disconnect message is filtered; only the trade should arrive
    assert_eq!(
        received.len(),
        1,
        "Expected exactly one trade after disconnect skip"
    );
}

#[rstest]
#[tokio::test]
async fn test_machine_client_close() {
    let app = Router::new()
        .route("/ws-replay-normalized", get(handle_replay_ws))
        .with_state(TRADE_FIXTURE.to_string());
    let (addr, _handle) = start_mock_ws_server(app).await;
    let mut client = create_machine_client(addr);

    assert!(!client.is_closed());
    client.close();
    assert!(client.is_closed());
}

#[rstest]
#[tokio::test]
async fn test_replay_stream_receives_book_deltas() {
    let app = Router::new().route(
        "/ws-replay-normalized",
        get(|ws: WebSocketUpgrade| async {
            ws.on_upgrade(|mut socket: WebSocket| async move {
                let _ = socket.send(Message::Text(BOOK_CHANGE_FIXTURE.into())).await;
                let _ = socket.close().await;
            })
        }),
    );
    let (addr, _handle) = start_mock_ws_server(app).await;
    let client = create_machine_client(addr);

    let options = vec![ReplayNormalizedRequestOptions {
        exchange: TardisExchange::Deribit,
        symbols: Some(vec!["BTC-PERPETUAL".to_string()]),
        from: jiff::civil::Date::new(2024, 1, 1).unwrap(),
        to: jiff::civil::Date::new(2024, 1, 2).unwrap(),
        data_types: vec!["book_change".to_string()],
        with_disconnect_messages: Some(false),
    }];

    let stream = client.replay(options).await.unwrap();
    futures_util::pin_mut!(stream);

    let mut received = Vec::new();

    while let Some(result) = stream.next().await {
        if let Ok(data) = result {
            received.push(data);
        }
    }

    assert!(!received.is_empty(), "Expected at least one book delta");
    assert!(
        matches!(received[0], Data::BookDeltas(_)),
        "Expected Deltas variant"
    );
}

#[rstest]
#[tokio::test]
async fn test_replay_stream_receives_bar() {
    let app = Router::new().route(
        "/ws-replay-normalized",
        get(|ws: WebSocketUpgrade| async {
            ws.on_upgrade(|mut socket: WebSocket| async move {
                let _ = socket.send(Message::Text(BAR_FIXTURE.into())).await;
                let _ = socket.close().await;
            })
        }),
    );
    let (addr, _handle) = start_mock_ws_server(app).await;
    let client = create_machine_client(addr);

    let options = vec![ReplayNormalizedRequestOptions {
        exchange: TardisExchange::Deribit,
        symbols: Some(vec!["BTC-PERPETUAL".to_string()]),
        from: jiff::civil::Date::new(2024, 1, 1).unwrap(),
        to: jiff::civil::Date::new(2024, 1, 2).unwrap(),
        data_types: vec!["trade_bar_1m".to_string()],
        with_disconnect_messages: Some(false),
    }];

    let stream = client.replay(options).await.unwrap();
    futures_util::pin_mut!(stream);

    let mut received = Vec::new();

    while let Some(result) = stream.next().await {
        if let Ok(data) = result {
            received.push(data);
        }
    }

    assert!(!received.is_empty(), "Expected at least one bar");
    assert!(matches!(received[0], Data::Bar(_)), "Expected Bar variant");
}

#[rstest]
#[tokio::test]
async fn test_replay_stream_extracts_option_summary_bbo_as_quote() {
    let app = Router::new().route(
        "/ws-replay-normalized",
        get(|ws: WebSocketUpgrade| async {
            ws.on_upgrade(|mut socket: WebSocket| async move {
                let _ = socket
                    .send(Message::Text(OPTION_SUMMARY_FIXTURE.into()))
                    .await;
                let _ = socket.close().await;
            })
        }),
    );
    let (addr, _handle) = start_mock_ws_server(app).await;
    let base_url = format!("ws://{addr}");
    let mut client =
        TardisMachineClient::new(Some(&base_url), true, BookSnapshotOutput::Deltas).unwrap();
    client.extract_bbo_as_quotes = true;
    client.add_instrument_info(TardisInstrumentMiniInfo::new(
        InstrumentId::from("BTC-28JUN24-70000-C.DERIBIT"),
        Some(Ustr::from("BTC-28JUN24-70000-C")),
        TardisExchange::Deribit,
        4,
        1,
    ));

    let options = vec![ReplayNormalizedRequestOptions {
        exchange: TardisExchange::Deribit,
        symbols: Some(vec!["BTC-28JUN24-70000-C".to_string()]),
        from: jiff::civil::Date::new(2024, 1, 1).unwrap(),
        to: jiff::civil::Date::new(2024, 1, 2).unwrap(),
        data_types: vec!["option_summary".to_string()],
        with_disconnect_messages: Some(false),
    }];

    let stream = client.replay(options).await.unwrap();
    futures_util::pin_mut!(stream);

    let mut received = Vec::new();

    while let Some(result) = stream.next().await {
        if let Ok(data) = result {
            received.push(data);
        }
    }

    assert_eq!(received.len(), 2, "Expected quote and option greeks");
    assert!(
        matches!(received[0], Data::Quote(_)),
        "Expected first item to be QuoteTick"
    );
    assert!(
        matches!(received[1], Data::OptionGreeks(_)),
        "Expected second item to be OptionGreeks"
    );
}

#[rstest]
#[tokio::test]
async fn test_replay_stream_multiple_message_types() {
    let app = Router::new().route(
        "/ws-replay-normalized",
        get(|ws: WebSocketUpgrade| async {
            ws.on_upgrade(|mut socket: WebSocket| async move {
                let _ = socket.send(Message::Text(TRADE_FIXTURE.into())).await;
                let _ = socket.send(Message::Text(BOOK_CHANGE_FIXTURE.into())).await;
                let _ = socket.send(Message::Text(BAR_FIXTURE.into())).await;
                let _ = socket.close().await;
            })
        }),
    );
    let (addr, _handle) = start_mock_ws_server(app).await;
    let client = create_machine_client(addr);

    let options = vec![ReplayNormalizedRequestOptions {
        exchange: TardisExchange::Deribit,
        symbols: Some(vec!["BTC-PERPETUAL".to_string()]),
        from: jiff::civil::Date::new(2024, 1, 1).unwrap(),
        to: jiff::civil::Date::new(2024, 1, 2).unwrap(),
        data_types: vec![
            "trade".to_string(),
            "book_change".to_string(),
            "trade_bar_1m".to_string(),
        ],
        with_disconnect_messages: Some(false),
    }];

    let stream = client.replay(options).await.unwrap();
    futures_util::pin_mut!(stream);

    let mut received = Vec::new();

    while let Some(result) = stream.next().await {
        if let Ok(data) = result {
            received.push(data);
        }
    }

    assert_eq!(received.len(), 3, "Expected trade + deltas + bar");
}

#[rstest]
#[tokio::test]
async fn test_replay_stream_malformed_message_continues() {
    let app = Router::new().route(
        "/ws-replay-normalized",
        get(|ws: WebSocketUpgrade| async {
            ws.on_upgrade(|mut socket: WebSocket| async move {
                // Send malformed JSON (should be logged and skipped)
                let _ = socket.send(Message::Text("not valid json".into())).await;
                // Then send a valid trade (should still arrive)
                let _ = socket.send(Message::Text(TRADE_FIXTURE.into())).await;
                let _ = socket.close().await;
            })
        }),
    );
    let (addr, _handle) = start_mock_ws_server(app).await;
    let client = create_machine_client(addr);

    let options = vec![ReplayNormalizedRequestOptions {
        exchange: TardisExchange::Deribit,
        symbols: Some(vec!["BTC-PERPETUAL".to_string()]),
        from: jiff::civil::Date::new(2024, 1, 1).unwrap(),
        to: jiff::civil::Date::new(2024, 1, 2).unwrap(),
        data_types: vec!["trade".to_string()],
        with_disconnect_messages: Some(false),
    }];

    let stream = client.replay(options).await.unwrap();
    futures_util::pin_mut!(stream);

    let mut data_count = 0;
    let mut error_count = 0;

    while let Some(result) = stream.next().await {
        match result {
            Ok(_) => data_count += 1,
            Err(_) => error_count += 1,
        }
    }

    // Malformed JSON produces a deserialization error that terminates the
    // machine client stream (yield error, then break)
    assert_eq!(error_count, 1, "Expected one error for malformed JSON");
    assert_eq!(data_count, 0, "Stream ends after deserialization error");
}
