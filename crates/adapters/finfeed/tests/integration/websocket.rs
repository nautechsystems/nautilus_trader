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

//! Prediction-market WebSocket streaming, subscription lifecycle, and error recovery tests.

use std::{collections::BTreeMap, time::Duration};

use futures_util::{SinkExt, StreamExt};
use nautilus_common::{
    clients::DataClient,
    messages::{DataEvent, DataResponse, data::*},
};
use nautilus_core::{
    UUID4, UnixNanos, consts::NAUTILUS_USER_AGENT, string::secret::SecretString,
    time::get_atomic_clock_realtime,
};
use nautilus_finfeed::{
    common::symbol::to_instrument_id, config::FinFeedDataClientConfig, data::FinFeedDataClient,
    http::client::FinFeedHttpConfig, instruments::FinFeedInstrumentSelection,
    websocket::client::FinFeedWsConfig,
};
use nautilus_model::{
    data::{BarType, Data, QuoteTick, TradeTick},
    enums::{AggressorSide, BookType},
    identifiers::{ClientId, InstrumentId, TradeId},
    types::{Price, Quantity},
};
use nautilus_network::dst::{
    net::TcpStream,
    task::{self, JoinHandle},
    time,
};
use rstest::rstest;
use serde_json::{Value, json};
use tokio::io::AsyncWriteExt;
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message as TgMessage,
        handshake::server::{Request as UpgradeRequest, Response as UpgradeResponse},
    },
};

use super::{
    data::response,
    dst::{bind_peer, start_peer},
    polling::{capture_diagnostics, second_definition},
};

const EXCHANGES: &str = include_str!("../../test_data/exchanges.json");
const POLY_MARKET: &str = include_str!("../../test_data/polymarket-market.json");
const KALSHI_MARKET: &str = include_str!("../../test_data/kalshi-market.json");
const NATIVE_KALSHI_MARKET: &str = include_str!("../../test_data/kalshi-native-market.json");
const NATIVE_KALSHI_EVENT: &str = include_str!("../../test_data/kalshi-native-event.json");
const BOOK: &str = include_str!("../../test_data/poll-book.json");
const PERIODS: &str = include_str!("../../test_data/periods.json");
const MARKET_ID: &str = "TEST-OUTCOME_NO";
const KALSHI_MARKET_ID: &str = "TEST-KALSHI-30_YES";

pub(super) struct WsUpgrade {
    pub uri: String,
    pub headers: BTreeMap<String, String>,
}

pub(super) struct WsPeerConn {
    pub upgrade: WsUpgrade,
    stream: WebSocketStream<TcpStream>,
}

impl WsPeerConn {
    pub(super) async fn recv_hello(&mut self) -> Value {
        let message = time::timeout(Duration::from_secs(5), self.stream.next())
            .await
            .expect("timed out waiting for client hello")
            .expect("client closed before sending hello")
            .expect("failed reading client hello");

        let TgMessage::Text(text) = message else {
            panic!("expected text hello frame, received {message:?}");
        };

        serde_json::from_str(&text).unwrap()
    }

    pub(super) async fn ack_hello(&mut self, hello: &Value) {
        self.send_json(hello).await;
    }

    pub(super) async fn send_json(&mut self, value: &Value) {
        self.stream
            .send(TgMessage::Text(value.to_string().into()))
            .await
            .unwrap();
    }

    pub(super) async fn send_text(&mut self, text: &str) {
        self.stream
            .send(TgMessage::Text(text.to_owned().into()))
            .await
            .unwrap();
    }

    pub(super) async fn close(mut self) {
        let _ = self.stream.close(None).await;
    }

    pub(super) async fn wait_closed(&mut self) {
        let result = time::timeout(Duration::from_secs(5), async {
            while let Some(frame) = self.stream.next().await {
                match frame {
                    Ok(TgMessage::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        })
        .await;

        assert!(result.is_ok(), "expected client to close WebSocket");
    }
}

pub(super) struct WsPeerServer {
    pub url: String,
    connections: tokio::sync::mpsc::UnboundedReceiver<WsPeerConn>,
    handle: JoinHandle<()>,
}

impl WsPeerServer {
    pub(super) async fn start() -> Self {
        let (listener, address) = bind_peer().await;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();

        let handle = task::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    break;
                };

                let tx = tx.clone();

                task::spawn(async move {
                    let mut captured_uri = String::new();
                    let mut captured_headers = BTreeMap::new();

                    let result =
                        accept_hdr_async(stream, |req: &UpgradeRequest, resp: UpgradeResponse| {
                            captured_uri = req.uri().to_string();

                            for (name, value) in req.headers() {
                                if let Ok(v) = value.to_str() {
                                    captured_headers
                                        .insert(name.as_str().to_ascii_lowercase(), v.to_owned());
                                }
                            }

                            Ok(resp)
                        })
                        .await;

                    if let Ok(ws_stream) = result {
                        let _ = tx.send(WsPeerConn {
                            upgrade: WsUpgrade {
                                uri: captured_uri,
                                headers: captured_headers,
                            },
                            stream: ws_stream,
                        });
                    }
                });
            }
        });

        Self {
            url: format!("ws://{address}/"),
            connections: rx,
            handle,
        }
    }

    pub(super) async fn accept(&mut self) -> WsPeerConn {
        time::timeout(Duration::from_secs(5), self.connections.recv())
            .await
            .expect("timed out waiting for WebSocket connection")
            .expect("WebSocket peer listener closed")
    }

    pub(super) async fn expect_no_connection(&mut self, duration: Duration) {
        assert!(
            time::timeout(duration, self.connections.recv())
                .await
                .is_err(),
            "unexpected WebSocket connection"
        );
    }
}

impl Drop for WsPeerServer {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

fn poly_id() -> InstrumentId {
    to_instrument_id("POLYMARKET", MARKET_ID).unwrap()
}

fn kalshi_id() -> InstrumentId {
    to_instrument_id("KALSHI", KALSHI_MARKET_ID).unwrap()
}

async fn connected_ws_client(
    http: FinFeedHttpConfig,
    ws: FinFeedWsConfig,
    instruments: Vec<FinFeedInstrumentSelection>,
) -> (
    FinFeedDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let expected_count: usize = instruments.iter().map(|s| s.market_ids.len()).sum();
    let (sender, mut receiver) = tokio::sync::mpsc::unbounded_channel();

    let config = FinFeedDataClientConfig {
        api_key: Some(SecretString::from("test-api-key")),
        http,
        ws,
        instruments,
        poll_interval_ms: 100,
        poll_limit: 100,
        connect_timeout_secs: 10,
    };

    let mut client =
        FinFeedDataClient::new(ClientId::from("FINFEED"), config, sender.into()).unwrap();
    client.connect().await.unwrap();

    for _ in 0..expected_count {
        assert!(matches!(
            receiver.try_recv().unwrap(),
            DataEvent::Data(Data::Instrument(_))
        ));
    }

    (client, receiver)
}

async fn next_data(receiver: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> Data {
    let DataEvent::Data(data) = time::timeout(Duration::from_secs(5), receiver.recv())
        .await
        .expect("timed out waiting for data event")
        .expect("data channel closed")
    else {
        panic!("expected DataEvent::Data");
    };

    data
}

fn subscribe_quotes(client: &mut FinFeedDataClient, id: InstrumentId) {
    client
        .subscribe_quotes(SubscribeQuotes::new(
            id,
            Some(client.client_id()),
            None,
            UUID4::new(),
            UnixNanos::from(0),
            None,
            None,
        ))
        .unwrap();
}

fn subscribe_trades(client: &mut FinFeedDataClient, id: InstrumentId) {
    client
        .subscribe_trades(SubscribeTrades::new(
            id,
            Some(client.client_id()),
            None,
            UUID4::new(),
            UnixNanos::from(0),
            None,
            None,
        ))
        .unwrap();
}

fn unsubscribe_quotes(client: &mut FinFeedDataClient, id: InstrumentId) {
    client
        .unsubscribe_quotes(&UnsubscribeQuotes::new(
            id,
            Some(client.client_id()),
            None,
            UUID4::new(),
            UnixNanos::from(0),
            None,
            None,
        ))
        .unwrap();
}

fn unsubscribe_trades(client: &mut FinFeedDataClient, id: InstrumentId) {
    client
        .unsubscribe_trades(&UnsubscribeTrades::new(
            id,
            Some(client.client_id()),
            None,
            UUID4::new(),
            UnixNanos::from(0),
            None,
            None,
        ))
        .unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_upgrade_headers_hello_and_quote_trade_streaming() {
    let logs = capture_diagnostics();
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    // Lazy connect: no WS socket opened before subscribing
    ws_peer
        .expect_no_connection(Duration::from_millis(100))
        .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn = ws_peer.accept().await;
    assert_eq!(conn.upgrade.uri, "/");
    assert!(!conn.upgrade.uri.contains("apikey"));
    assert_eq!(
        conn.upgrade
            .headers
            .get("authorization")
            .map(String::as_str),
        Some("test-api-key")
    );
    assert_eq!(
        conn.upgrade.headers.get("x-referrer").map(String::as_str),
        Some("nautilus")
    );
    assert_eq!(
        conn.upgrade.headers.get("user-agent").map(String::as_str),
        Some(NAUTILUS_USER_AGENT)
    );

    let hello = conn.recv_hello().await;
    assert_eq!(
        hello,
        json!({
            "type": "hello",
            "heartbeat": true,
            "subscribe_data_type": ["quote"],
            "subscribe_filter_exchange_id": ["POLYMARKET"],
            "subscribe_filter_market_id": [MARKET_ID],
        })
    );
    conn.ack_hello(&hello).await;

    subscribe_trades(&mut client, poly_id());
    let hello2 = conn.recv_hello().await;
    assert_eq!(
        hello2,
        json!({
            "type": "hello",
            "heartbeat": true,
            "subscribe_data_type": ["quote", "trade"],
            "subscribe_filter_exchange_id": ["POLYMARKET"],
            "subscribe_filter_market_id": [MARKET_ID],
        })
    );
    conn.ack_hello(&hello2).await;

    let before_ticks = get_atomic_clock_realtime().get_time_ns();
    // Send malformed frame, unknown type, cross-exchange frame, invalid market ID, crossed two-sided quote, valid quote, one-sided zero-ask quote, and trade with unknown side
    conn.send_text("not-json").await;
    conn.send_json(&json!({
        "type": "PEER-UNKNOWN-TYPE-SENTINEL"
    }))
    .await;
    conn.send_json(&json!({
        "type": "quote",
        "exchange_id": "KALSHI-PEER-SENTINEL",
        "market_id": MARKET_ID,
        "bid": 0.30,
        "ask": 0.40,
        "bid_size": 10,
        "ask_size": 10,
        "timestamp": "2026-10-11T00:00:01Z",
        "time_received": "2026-10-11T00:00:02Z"
    }))
    .await;
    conn.send_json(&json!({
        "type": "quote",
        "exchange_id": "POLYMARKET",
        "market_id": "..",
        "bid": 0.30,
        "ask": 0.40,
        "bid_size": 10,
        "ask_size": 10,
        "timestamp": "2026-10-11T00:00:01Z",
        "time_received": "2026-10-11T00:00:02Z"
    }))
    .await;
    conn.send_json(&json!({
        "type": "quote",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "bid": 0.50,
        "ask": 0.40,
        "bid_size": 10,
        "ask_size": 10,
        "timestamp": "2026-10-11T00:00:01Z",
        "time_received": "2026-10-11T00:00:02Z"
    }))
    .await;
    conn.send_json(&json!({
        "type": "quote",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "bid": 0.30,
        "ask": 0.40,
        "bid_size": 3.000003,
        "ask_size": 4.000004,
        "timestamp": "2026-10-11T00:00:01Z",
        "time_received": "2026-10-11T00:00:02Z"
    }))
    .await;
    conn.send_json(&json!({
        "type": "quote",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "bid": 0.64,
        "ask": 0,
        "bid_size": 12.5,
        "ask_size": 0,
        "timestamp": "2026-10-11T00:00:03Z"
    }))
    .await;
    conn.send_json(&json!({
        "type": "trade",
        "id": "ws-trade-1",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "price": 0.31,
        "quantity": 2.000002,
        "side": "FutureSide",
        "timestamp": "2026-10-11T00:00:04Z",
        "time_finfeed": "2026-10-11T00:00:05Z"
    }))
    .await;

    let q1 = next_data(&mut receiver).await;
    let q2 = next_data(&mut receiver).await;
    let t1 = next_data(&mut receiver).await;
    let after_ticks = get_atomic_clock_realtime().get_time_ns();

    let Data::Quote(q1) = q1 else {
        panic!("expected first quote");
    };

    assert!(q1.ts_init >= before_ticks && q1.ts_init <= after_ticks);
    assert_eq!(
        q1,
        QuoteTick::new_checked(
            poly_id(),
            Price::from("0.3000"),
            Price::from("0.4000"),
            Quantity::from("3.000003"),
            Quantity::from("4.000004"),
            UnixNanos::from(1_791_676_801_000_000_000),
            q1.ts_init,
        )
        .unwrap()
    );

    let Data::Quote(q2) = q2 else {
        panic!("expected second quote");
    };

    assert!(q2.ts_init >= q1.ts_init && q2.ts_init <= after_ticks);
    assert_eq!(
        q2,
        QuoteTick::new_checked(
            poly_id(),
            Price::from("0.6400"),
            Price::from("0.0000"),
            Quantity::from("12.500000"),
            Quantity::from("0.000000"),
            UnixNanos::from(1_791_676_803_000_000_000),
            q2.ts_init,
        )
        .unwrap()
    );

    let Data::Trade(t1) = t1 else {
        panic!("expected trade");
    };

    assert!(t1.ts_init >= q2.ts_init && t1.ts_init <= after_ticks);
    assert_eq!(
        t1,
        TradeTick::new_checked(
            poly_id(),
            Price::from("0.3100"),
            Quantity::from("2.000002"),
            AggressorSide::NoAggressor,
            TradeId::from("ws-trade-1"),
            UnixNanos::from(1_791_676_804_000_000_000),
            t1.ts_init,
        )
        .unwrap()
    );

    client.disconnect().await.unwrap();
    conn.wait_closed().await;

    // Only bootstrap HTTP requests ran; zero REST /activity/.../latest polls
    let requests = time::timeout(Duration::from_secs(5), http_peer)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(requests.len(), 2);
    assert!(receiver.try_recv().is_err());

    let messages = logs.lock().unwrap();
    assert!(messages.iter().any(|(level, msg)| {
        *level == log::Level::Warn && msg == "Invalid FinFeed WebSocket frame for POLYMARKET"
    }));
    assert!(messages.iter().any(|(level, msg)| {
        *level == log::Level::Warn
            && msg == "FinFeed WebSocket quote exchange mismatch for POLYMARKET"
    }));
    assert!(messages.iter().any(|(level, msg)| {
        *level == log::Level::Warn
            && msg == "Invalid FinFeed WebSocket quote market ID for POLYMARKET"
    }));
    assert!(messages.iter().any(|(level, msg)| {
        *level == log::Level::Warn
            && msg == "Unknown FinFeed trade side for TEST-OUTCOME_NO.FINFEED_POLYMARKET, no aggressor-side inference"
    }));
    assert!(
        !messages.iter().any(|(_, msg)| {
            msg.contains("PEER-UNKNOWN-TYPE-SENTINEL")
                || msg.contains("KALSHI-PEER-SENTINEL")
                || msg.contains("ws-trade-1")
        }),
        "raw peer strings must not leak into warnings"
    );
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_local_filtering_separates_quote_and_trade_subscriptions_per_market() {
    let other_market = "OTHER_NO";
    let other_id = to_instrument_id("POLYMARKET", other_market).unwrap();
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
        (200, "", second_definition(other_market)),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into(), other_market.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    subscribe_trades(&mut client, other_id);

    let mut conn = ws_peer.accept().await;
    let mut hello = conn.recv_hello().await;
    if hello["subscribe_filter_market_id"]
        .as_array()
        .unwrap()
        .len()
        == 1
    {
        conn.ack_hello(&hello).await;
        hello = conn.recv_hello().await;
    }

    assert_eq!(
        hello,
        json!({
            "type": "hello",
            "heartbeat": true,
            "subscribe_data_type": ["quote", "trade"],
            "subscribe_filter_exchange_id": ["POLYMARKET"],
            "subscribe_filter_market_id": [other_market, MARKET_ID],
        })
    );
    conn.ack_hello(&hello).await;

    // Server sends both quote and trade for both markets plus an unsubscribed market
    for market in ["UNSUBSCRIBED_NO", other_market, MARKET_ID] {
        conn.send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": market,
            "bid": 0.30,
            "ask": 0.40,
            "bid_size": 1,
            "ask_size": 1,
            "timestamp": "2026-10-11T00:00:01Z",
            "time_received": "2026-10-11T00:00:02Z"
        }))
        .await;
        conn.send_json(&json!({
            "type": "trade",
            "id": format!("trade-{market}"),
            "exchange_id": "POLYMARKET",
            "market_id": market,
            "price": 0.35,
            "quantity": 2,
            "timestamp": "2026-10-11T00:00:03Z",
            "time_finfeed": "2026-10-11T00:00:04Z"
        }))
        .await;
    }

    let first = next_data(&mut receiver).await;
    let second = next_data(&mut receiver).await;

    let Data::Trade(trade) = first else {
        panic!("expected trade for OTHER_NO first, received {first:?}");
    };

    assert_eq!(trade.instrument_id, other_id);
    assert_eq!(trade.trade_id.as_str(), "trade-OTHER_NO");

    let Data::Quote(quote) = second else {
        panic!("expected quote for TEST-OUTCOME_NO second, received {second:?}");
    };

    assert_eq!(quote.instrument_id, poly_id());

    client.disconnect().await.unwrap();
    conn.wait_closed().await;
    assert!(receiver.try_recv().is_err());
    assert_eq!(http_peer.await.unwrap().len(), 3);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_dynamic_unsubscribe_closes_socket_and_resubscribe_reopens() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = ws_peer.accept().await;
    let hello1 = conn1.recv_hello().await;
    conn1.ack_hello(&hello1).await;

    unsubscribe_quotes(&mut client, poly_id());
    conn1.wait_closed().await;

    subscribe_trades(&mut client, poly_id());
    let mut conn2 = ws_peer.accept().await;
    let hello2 = conn2.recv_hello().await;
    assert_eq!(hello2["subscribe_data_type"], json!(["trade"]));
    conn2.ack_hello(&hello2).await;

    conn2
        .send_json(&json!({
            "type": "trade",
            "id": "reopened-trade",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "price": 0.45,
            "quantity": 5,
            "timestamp": "2026-10-11T00:00:05Z",
            "time_finfeed": "2026-10-11T00:00:06Z"
        }))
        .await;

    let Data::Trade(tick) = next_data(&mut receiver).await else {
        panic!("expected trade tick");
    };

    assert_eq!(tick.trade_id.as_str(), "reopened-trade");

    unsubscribe_trades(&mut client, poly_id());
    conn2.wait_closed().await;
    client.disconnect().await.unwrap();
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_multi_venue_uses_independent_polymarket_and_kalshi_sockets() {
    let (native_peer, native_http) = start_peer(vec![
        (200, "", NATIVE_KALSHI_MARKET.to_owned()),
        (200, "", NATIVE_KALSHI_EVENT.to_owned()),
    ])
    .await;
    let (http_peer, mut http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
        (200, "", KALSHI_MARKET.to_owned()),
    ])
    .await;
    http.kalshi_metadata_url = Some(native_http.base_url);

    let mut poly_ws = WsPeerServer::start().await;
    let mut kalshi_ws = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: poly_ws.url.clone().into(),
        kalshi_url: kalshi_ws.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![
            FinFeedInstrumentSelection {
                exchange_id: "POLYMARKET".into(),
                market_ids: vec![MARKET_ID.into()],
            },
            FinFeedInstrumentSelection {
                exchange_id: "KALSHI".into(),
                market_ids: vec![KALSHI_MARKET_ID.into()],
            },
        ],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    subscribe_quotes(&mut client, kalshi_id());

    let mut poly_conn = poly_ws.accept().await;
    let mut kalshi_conn = kalshi_ws.accept().await;
    let poly_hello = poly_conn.recv_hello().await;
    let kalshi_hello = kalshi_conn.recv_hello().await;
    assert_eq!(
        poly_hello["subscribe_filter_exchange_id"],
        json!(["POLYMARKET"])
    );
    assert_eq!(
        kalshi_hello["subscribe_filter_exchange_id"],
        json!(["KALSHI"])
    );
    poly_conn.ack_hello(&poly_hello).await;
    kalshi_conn.ack_hello(&kalshi_hello).await;

    kalshi_conn
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "KALSHI",
            "market_id": KALSHI_MARKET_ID,
            "bid": 0.27,
            "ask": 0.39,
            "bid_size": 17.25,
            "ask_size": 23.75,
            "timestamp": "2026-09-30T01:23:04.0000003Z",
            "time_received": "2026-09-30T01:23:04.0000004Z"
        }))
        .await;

    let Data::Quote(kq) = next_data(&mut receiver).await else {
        panic!("expected Kalshi quote");
    };

    assert_eq!(kq.instrument_id, kalshi_id());
    assert_eq!(kq.bid_price.precision, 6);
    assert_eq!(kq.bid_size.precision, 2);

    // Unsubscribing Kalshi closes only Kalshi socket; Polymarket stays live
    unsubscribe_quotes(&mut client, kalshi_id());
    kalshi_conn.wait_closed().await;

    poly_conn
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "bid": 0.31,
            "ask": 0.41,
            "bid_size": 5,
            "ask_size": 6,
            "timestamp": "2026-10-11T00:00:01Z",
            "time_received": "2026-10-11T00:00:02Z"
        }))
        .await;

    let Data::Quote(pq) = next_data(&mut receiver).await else {
        panic!("expected Polymarket quote");
    };

    assert_eq!(pq.instrument_id, poly_id());

    client.disconnect().await.unwrap();
    poly_conn.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 3);
    assert_eq!(native_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_reconnect_notice_reauthenticates_and_resumes_streaming() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = ws_peer.accept().await;
    let hello1 = conn1.recv_hello().await;
    conn1.ack_hello(&hello1).await;

    conn1.send_json(&json!({"type": "heartbeat"})).await;
    conn1
        .send_json(&json!({
            "type": "reconnect",
            "within_seconds": 10,
            "before_time": "2026-10-11T00:00:10Z"
        }))
        .await;

    let mut conn2 = ws_peer.accept().await;
    assert_eq!(
        conn2
            .upgrade
            .headers
            .get("authorization")
            .map(String::as_str),
        Some("test-api-key")
    );
    let hello2 = conn2.recv_hello().await;
    assert_eq!(hello2, hello1);
    conn2.ack_hello(&hello2).await;

    conn2
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "bid": 0.42,
            "ask": 0.44,
            "bid_size": 7,
            "ask_size": 8,
            "timestamp": "2026-10-11T00:00:11Z",
            "time_received": "2026-10-11T00:00:12Z"
        }))
        .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected resumed quote");
    };

    assert_eq!(quote.bid_price.to_string(), "0.4200");

    client.disconnect().await.unwrap();
    conn1.close().await;
    conn2.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_hello_ack_timeout_reconnects_and_recovers() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        timeout_secs: 1,
        heartbeat_timeout_secs: 15,
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = ws_peer.accept().await;
    let _hello1 = conn1.recv_hello().await;
    // Deliberately withhold hello ack to trigger timeout reconnect

    let mut conn2 = ws_peer.accept().await;
    let hello2 = conn2.recv_hello().await;
    conn2.ack_hello(&hello2).await;
    conn2
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "bid": 0.51,
            "ask": 0.52,
            "bid_size": 3,
            "ask_size": 4,
            "timestamp": "2026-10-11T00:00:20Z",
            "time_received": "2026-10-11T00:00:21Z"
        }))
        .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected quote after ack-timeout recovery");
    };

    assert_eq!(quote.bid_price.to_string(), "0.5100");

    client.disconnect().await.unwrap();
    conn1.close().await;
    conn2.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_permanent_error_suspends_venue_until_reconnect() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = ws_peer.accept().await;
    let _hello1 = conn1.recv_hello().await;
    conn1
        .send_json(&json!({
            "type": "error",
            "error_code": "InvalidFilter",
            "message": "bad filter"
        }))
        .await;
    conn1.wait_closed().await;

    // Venue stays suspended without spinning reconnects
    ws_peer
        .expect_no_connection(Duration::from_millis(300))
        .await;

    // Client disconnect + connect clears suspension and restores retained intent
    client.disconnect().await.unwrap();
    client.connect().await.unwrap();
    assert!(matches!(
        receiver.try_recv().unwrap(),
        DataEvent::Data(Data::Instrument(_))
    ));

    let mut conn2 = ws_peer.accept().await;
    let hello2 = conn2.recv_hello().await;
    conn2.ack_hello(&hello2).await;
    conn2
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "bid": 0.60,
            "ask": 0.61,
            "bid_size": 9,
            "ask_size": 10,
            "timestamp": "2026-10-11T00:00:30Z",
            "time_received": "2026-10-11T00:00:31Z"
        }))
        .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected restored quote");
    };

    assert_eq!(quote.bid_price.to_string(), "0.6000");

    // Reset clears intent so subsequent connect opens no socket
    client.reset().unwrap();
    conn2.wait_closed().await;
    client.connect().await.unwrap();
    assert!(matches!(
        receiver.try_recv().unwrap(),
        DataEvent::Data(Data::Instrument(_))
    ));
    ws_peer
        .expect_no_connection(Duration::from_millis(200))
        .await;
    client.disconnect().await.unwrap();
    assert_eq!(http_peer.await.unwrap().len(), 6);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_http_401_upgrade_rejection_suspends_without_spinning() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let (listener, address) = bind_peer().await;
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

    let reject_handle = task::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let _ = tx.send(());
            let _ = stream
                .write_all(
                    b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = stream.flush().await;
        }
    });

    let ws = FinFeedWsConfig {
        polymarket_url: format!("ws://{address}/").into(),
        ..Default::default()
    };

    let (mut client, _receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(
        time::timeout(Duration::from_millis(1_500), rx.recv())
            .await
            .is_err(),
        "HTTP 401 must suspend without retrying past initial backoff"
    );

    client.disconnect().await.unwrap();
    reject_handle.abort();
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[rstest]
#[case("Closed")]
#[case("Resolved")]
#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_terminal_refresh_closes_socket_and_rejects_new_subscriptions(#[case] status: &str) {
    let mut terminal_market: Value = serde_json::from_str(POLY_MARKET).unwrap();
    terminal_market["status"] = status.into();

    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
        (200, "", terminal_market.to_string()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn = ws_peer.accept().await;
    let hello = conn.recv_hello().await;
    conn.ack_hello(&hello).await;

    client
        .request_instrument(RequestInstrument::new(
            poly_id(),
            None,
            None,
            Some(client.client_id()),
            UUID4::new(),
            UnixNanos::from(1),
            None,
        ))
        .unwrap();

    let DataResponse::Instrument(_) = response(&mut receiver).await else {
        panic!("expected refreshed definition");
    };

    conn.wait_closed().await;
    assert_eq!(
        client
            .subscribe_quotes(SubscribeQuotes::new(
                poly_id(),
                Some(client.client_id()),
                None,
                UUID4::new(),
                UnixNanos::from(2),
                None,
                None,
            ))
            .unwrap_err()
            .to_string(),
        format!("FinFeed instrument {} is inactive or resolved", poly_id())
    );

    client.disconnect().await.unwrap();
    assert_eq!(http_peer.await.unwrap().len(), 3);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_hybrid_streams_quotes_while_rest_polls_books_and_bars() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
        (200, "", BOOK.to_owned()),
        (200, "", PERIODS.to_owned()),
        (200, "", "[]".to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            poly_id(),
            BookType::L2_MBP,
            Some(client.client_id()),
            None,
            UUID4::new(),
            UnixNanos::from(0),
            None,
            false,
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_bars(SubscribeBars::new(
            BarType::from(format!("{}-1-SECOND-LAST-EXTERNAL", poly_id()).as_str()),
            Some(client.client_id()),
            None,
            UUID4::new(),
            UnixNanos::from(0),
            None,
            None,
        ))
        .unwrap();

    let mut conn = ws_peer.accept().await;
    let hello = conn.recv_hello().await;
    conn.ack_hello(&hello).await;
    conn.send_json(&json!({
        "type": "quote",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "bid": 0.33,
        "ask": 0.34,
        "bid_size": 10,
        "ask_size": 11,
        "timestamp": "2026-10-11T00:00:01Z",
        "time_received": "2026-10-11T00:00:02Z"
    }))
    .await;

    let mut saw_quote = false;
    let mut saw_deltas = false;
    while !(saw_quote && saw_deltas) {
        match next_data(&mut receiver).await {
            Data::Quote(q) => {
                assert_eq!(q.bid_price.to_string(), "0.3300");
                saw_quote = true;
            }
            Data::BookDeltas(_) => saw_deltas = true,
            other => panic!("unexpected event {other:?}"),
        }
    }

    let requests = time::timeout(Duration::from_secs(5), http_peer)
        .await
        .unwrap()
        .unwrap();
    client.disconnect().await.unwrap();
    conn.wait_closed().await;

    assert_eq!(requests.len(), 5);
    assert!(requests.iter().all(|req| !req.contains("/activity/")));
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_transient_error_reconnects_and_resumes_streaming() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = ws_peer.accept().await;
    let hello1 = conn1.recv_hello().await;
    conn1.ack_hello(&hello1).await;

    conn1
        .send_json(&json!({
            "type": "error",
            "error_code": "QueueOverflow",
            "message": "consumer fell behind"
        }))
        .await;

    let mut conn2 = ws_peer.accept().await;
    let hello2 = conn2.recv_hello().await;
    assert_eq!(hello2, hello1);
    conn2.ack_hello(&hello2).await;

    conn2
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "bid": 0.48,
            "ask": 0.49,
            "bid_size": 12,
            "ask_size": 13,
            "timestamp": "2026-10-11T00:00:40Z",
            "time_received": "2026-10-11T00:00:41Z"
        }))
        .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected quote after transient error reconnect");
    };

    assert_eq!(quote.bid_price.to_string(), "0.4800");

    client.disconnect().await.unwrap();
    conn1.close().await;
    conn2.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_unexpected_server_close_reconnects_reauthenticates_and_resumes() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = ws_peer.accept().await;
    let hello1 = conn1.recv_hello().await;
    conn1.ack_hello(&hello1).await;

    // Drop the server socket abruptly without a planned reconnect frame
    conn1.close().await;

    let mut conn2 = ws_peer.accept().await;
    assert_eq!(
        conn2
            .upgrade
            .headers
            .get("authorization")
            .map(String::as_str),
        Some("test-api-key")
    );
    assert_eq!(
        conn2.upgrade.headers.get("x-referrer").map(String::as_str),
        Some("nautilus")
    );
    let hello2 = conn2.recv_hello().await;
    assert_eq!(hello2, hello1);
    conn2.ack_hello(&hello2).await;

    conn2
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "bid": 0.55,
            "ask": 0.56,
            "bid_size": 4,
            "ask_size": 5,
            "timestamp": "2026-10-11T00:00:50Z",
            "time_received": "2026-10-11T00:00:51Z"
        }))
        .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected quote after abrupt server close");
    };

    assert_eq!(quote.bid_price.to_string(), "0.5500");

    client.disconnect().await.unwrap();
    conn2.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_partial_unsubscribe_updates_hello_in_place_and_filters_locally() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn = ws_peer.accept().await;
    let hello1 = conn.recv_hello().await;
    conn.ack_hello(&hello1).await;

    subscribe_trades(&mut client, poly_id());
    let hello2 = conn.recv_hello().await;
    assert_eq!(hello2["subscribe_data_type"], json!(["quote", "trade"]));
    conn.ack_hello(&hello2).await;

    // Downgrade in place: unsubscribe trades while keeping quotes active on the same socket
    unsubscribe_trades(&mut client, poly_id());
    let hello3 = conn.recv_hello().await;
    assert_eq!(hello3["subscribe_data_type"], json!(["quote"]));
    conn.ack_hello(&hello3).await;

    // Even if a trade arrives in flight, local filtering drops it and publishes the quote
    conn.send_json(&json!({
        "type": "trade",
        "id": "dropped-after-unsub",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "price": 0.45,
        "quantity": 5,
        "timestamp": "2026-10-11T00:01:00Z",
        "time_finfeed": "2026-10-11T00:01:01Z"
    }))
    .await;
    conn.send_json(&json!({
        "type": "quote",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "bid": 0.46,
        "ask": 0.47,
        "bid_size": 8,
        "ask_size": 9,
        "timestamp": "2026-10-11T00:01:02Z",
        "time_received": "2026-10-11T00:01:03Z"
    }))
    .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected quote after trade unsubscribe");
    };

    assert_eq!(quote.bid_price.to_string(), "0.4600");
    assert!(receiver.try_recv().is_err());

    client.disconnect().await.unwrap();
    conn.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_post_connect_401_reconnect_suspends_without_retrying() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let (listener, address) = bind_peer().await;
    let (conn_tx, mut conn_rx) = tokio::sync::mpsc::unbounded_channel();
    let (reject_tx, mut reject_rx) = tokio::sync::mpsc::unbounded_channel();

    let server_handle = task::spawn(async move {
        let mut attempt = 0_usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            attempt += 1;

            if attempt == 1 {
                if let Ok(ws_stream) =
                    accept_hdr_async(stream, |_req: &UpgradeRequest, resp: UpgradeResponse| {
                        Ok(resp)
                    })
                    .await
                {
                    let _ = conn_tx.send(WsPeerConn {
                        upgrade: WsUpgrade {
                            uri: "/".to_owned(),
                            headers: BTreeMap::new(),
                        },
                        stream: ws_stream,
                    });
                }
            } else {
                let _ = reject_tx.send(attempt);
                let _ = stream
                    .write_all(
                        b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    )
                    .await;
                let _ = stream.flush().await;
            }
        }
    });

    let ws = FinFeedWsConfig {
        polymarket_url: format!("ws://{address}/").into(),
        ..Default::default()
    };

    let (mut client, _receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = time::timeout(Duration::from_secs(5), conn_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let hello1 = conn1.recv_hello().await;
    conn1.ack_hello(&hello1).await;

    // Drop the established socket; the replacement upgrade receives HTTP 401
    conn1.close().await;
    assert_eq!(
        time::timeout(Duration::from_secs(5), reject_rx.recv())
            .await
            .unwrap()
            .unwrap(),
        2
    );
    assert!(
        time::timeout(Duration::from_millis(2_500), reject_rx.recv())
            .await
            .is_err(),
        "post-connect HTTP 401 must suspend without retrying past second backoff"
    );

    // A deliberate subscription change clears the suspension and triggers a new attempt
    subscribe_trades(&mut client, poly_id());
    assert_eq!(
        time::timeout(Duration::from_secs(5), reject_rx.recv())
            .await
            .unwrap()
            .unwrap(),
        3
    );

    client.disconnect().await.unwrap();
    server_handle.abort();
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_permanent_suspension_stays_isolated_per_venue() {
    let (native_peer, native_http) = start_peer(vec![
        (200, "", NATIVE_KALSHI_MARKET.to_owned()),
        (200, "", NATIVE_KALSHI_EVENT.to_owned()),
    ])
    .await;
    let (http_peer, mut http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
        (200, "", KALSHI_MARKET.to_owned()),
    ])
    .await;
    http.kalshi_metadata_url = Some(native_http.base_url);

    let mut poly_ws = WsPeerServer::start().await;
    let (kalshi_listener, kalshi_addr) = bind_peer().await;
    let (kalshi_tx, mut kalshi_rx) = tokio::sync::mpsc::unbounded_channel();

    let kalshi_reject = task::spawn(async move {
        while let Ok((mut stream, _)) = kalshi_listener.accept().await {
            let _ = kalshi_tx.send(());
            let _ = stream
                .write_all(
                    b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = stream.flush().await;
        }
    });

    let ws = FinFeedWsConfig {
        polymarket_url: poly_ws.url.clone().into(),
        kalshi_url: format!("ws://{kalshi_addr}/").into(),
        ..Default::default()
    };

    let (mut client, _receiver) = connected_ws_client(
        http,
        ws,
        vec![
            FinFeedInstrumentSelection {
                exchange_id: "POLYMARKET".into(),
                market_ids: vec![MARKET_ID.into()],
            },
            FinFeedInstrumentSelection {
                exchange_id: "KALSHI".into(),
                market_ids: vec![KALSHI_MARKET_ID.into()],
            },
        ],
    )
    .await;

    subscribe_quotes(&mut client, kalshi_id());
    time::timeout(Duration::from_secs(5), kalshi_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Polymarket churn must not wake suspended Kalshi
    subscribe_quotes(&mut client, poly_id());
    let mut poly_conn = poly_ws.accept().await;
    let poly_hello = poly_conn.recv_hello().await;
    poly_conn.ack_hello(&poly_hello).await;
    subscribe_trades(&mut client, poly_id());
    let poly_hello2 = poly_conn.recv_hello().await;
    poly_conn.ack_hello(&poly_hello2).await;
    unsubscribe_trades(&mut client, poly_id());
    let poly_hello3 = poly_conn.recv_hello().await;
    poly_conn.ack_hello(&poly_hello3).await;

    assert!(
        time::timeout(Duration::from_millis(250), kalshi_rx.recv())
            .await
            .is_err(),
        "Polymarket subscription churn must not unsuspend Kalshi"
    );

    client.disconnect().await.unwrap();
    poly_conn.wait_closed().await;
    kalshi_reject.abort();
    assert_eq!(http_peer.await.unwrap().len(), 3);
    assert_eq!(native_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_hello_correlation_and_sanitized_error_logging() {
    let logs = capture_diagnostics();
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        timeout_secs: 1,
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = ws_peer.accept().await;
    let hello1 = conn1.recv_hello().await;

    // Send a stale hello ack for a different feed type: must not satisfy hello1's deadline
    conn1
        .send_json(&json!({
            "type": "hello",
            "heartbeat": true,
            "subscribe_data_type": ["trade"],
            "subscribe_filter_exchange_id": ["POLYMARKET"],
            "subscribe_filter_market_id": [MARKET_ID],
        }))
        .await;

    // Because stale ack did not clear ack_deadline, client reconnects after timeout
    let mut conn2 = ws_peer.accept().await;
    let hello2 = conn2.recv_hello().await;
    assert_eq!(hello2, hello1);

    // Send permanent error containing sensitive peer message text; message must never appear in logs
    conn2
        .send_json(&json!({
            "type": "error",
            "error_code": "ApiKeyNotAllowed",
            "message": "SECRET-ECHO-SENTINEL-999"
        }))
        .await;
    conn2.wait_closed().await;

    {
        let messages = logs.lock().unwrap();
        assert!(messages.iter().any(|(level, msg)| {
            *level == log::Level::Error && msg.contains("error_code=ApiKeyNotAllowed")
        }));
        assert!(
            !messages
                .iter()
                .any(|(_, msg)| msg.contains("SECRET-ECHO-SENTINEL-999"))
        );
    }

    // Subscribing trades clears suspension and resumes streaming
    subscribe_trades(&mut client, poly_id());
    let mut conn3 = ws_peer.accept().await;
    let hello3 = conn3.recv_hello().await;
    assert_eq!(hello3["subscribe_data_type"], json!(["quote", "trade"]));
    conn3.ack_hello(&hello3).await;
    conn3
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "bid": 0.44,
            "ask": 0.45,
            "bid_size": 2,
            "ask_size": 3,
            "timestamp": "2026-10-11T00:01:10Z"
        }))
        .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected recovered quote");
    };

    assert_eq!(quote.bid_price.to_string(), "0.4400");

    client.disconnect().await.unwrap();
    conn1.close().await;
    conn3.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_pending_upgrade_cancels_on_final_unsubscribe() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let (listener, address) = bind_peer().await;
    let (accepted_tx, mut accepted_rx) = tokio::sync::mpsc::unbounded_channel();
    let (closed_tx, mut closed_rx) = tokio::sync::mpsc::unbounded_channel();

    // Accept TCP and stall the HTTP upgrade indefinitely until client cancels
    let stall_handle = task::spawn(async move {
        if let Ok((mut stream, _)) = listener.accept().await {
            let _ = accepted_tx.send(());
            let mut buf = [0_u8; 256];
            loop {
                match tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await {
                    Ok(0) | Err(_) => {
                        let _ = closed_tx.send(());
                        break;
                    }
                    Ok(_) => {}
                }
            }
        }
    });

    let ws = FinFeedWsConfig {
        polymarket_url: format!("ws://{address}/").into(),
        timeout_secs: 60,
        ..Default::default()
    };

    let (mut client, _receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    time::timeout(Duration::from_secs(5), accepted_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Unsubscribing cancels the stalled upgrade well before the 60-second connect timeout
    unsubscribe_quotes(&mut client, poly_id());
    time::timeout(Duration::from_secs(2), closed_rx.recv())
        .await
        .expect("stalled upgrade should cancel promptly on final unsubscribe")
        .unwrap();

    client.disconnect().await.unwrap();
    stall_handle.abort();
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_serializes_in_flight_hello_so_late_permanent_error_does_not_suspend_replacement() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = ws_peer.accept().await;
    let hello1 = conn1.recv_hello().await;
    assert_eq!(hello1["subscribe_data_type"], json!(["quote"]));

    // While hello1 is still unacknowledged, change subscriptions to also include trades
    subscribe_trades(&mut client, poly_id());

    // Client must NOT send a second overlapping hello before hello1 resolves
    assert!(
        time::timeout(Duration::from_millis(150), conn1.stream.next())
            .await
            .is_err(),
        "client must serialize hello requests with at most one in flight"
    );

    // Late permanent error for hello1 must NOT suspend the newer quote+trade subscription
    conn1
        .send_json(&json!({
            "type": "error",
            "error_code": "InvalidFilter",
            "message": "bad initial filter"
        }))
        .await;
    conn1.wait_closed().await;

    let mut conn2 = ws_peer.accept().await;
    let hello2 = conn2.recv_hello().await;
    assert_eq!(hello2["subscribe_data_type"], json!(["quote", "trade"]));
    conn2.ack_hello(&hello2).await;

    conn2
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "bid": 0.47,
            "ask": 0.48,
            "bid_size": 5,
            "ask_size": 6,
            "timestamp": "2026-10-11T00:02:00Z"
        }))
        .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected quote on replacement subscription");
    };

    assert_eq!(quote.bid_price.to_string(), "0.4700");

    client.disconnect().await.unwrap();
    conn2.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_permanent_error_followed_immediately_by_server_close_suspends_venue() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, _receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn = ws_peer.accept().await;
    let _hello = conn.recv_hello().await;

    // Send permanent error and immediately close the socket without waiting
    conn.send_json(&json!({
        "type": "error",
        "error_code": "InvalidFilter",
        "message": "bad filter"
    }))
    .await;
    conn.close().await;

    // Client must process the queued permanent error before close and stay suspended past initial backoff
    ws_peer
        .expect_no_connection(Duration::from_millis(1_500))
        .await;

    client.disconnect().await.unwrap();
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_ping_frames_keep_quiet_connection_alive_past_heartbeat_timeout() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        heartbeat_timeout_secs: 1,
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn = ws_peer.accept().await;
    let hello = conn.recv_hello().await;
    conn.ack_hello(&hello).await;

    // Exchange Ping control frames for 1.6s (> 1s heartbeat_timeout_secs) with no text frames
    for _ in 0..4 {
        time::sleep(Duration::from_millis(400)).await;
        conn.stream
            .send(TgMessage::Ping(Vec::new().into()))
            .await
            .unwrap();
        let frame = time::timeout(Duration::from_secs(2), conn.stream.next())
            .await
            .expect("expected pong reply")
            .expect("stream closed unexpectedly")
            .unwrap();
        assert!(matches!(frame, TgMessage::Pong(_)));
    }

    // Same connection must remain active with no reconnect and still publish quotes
    ws_peer
        .expect_no_connection(Duration::from_millis(100))
        .await;
    conn.send_json(&json!({
        "type": "quote",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "bid": 0.52,
        "ask": 0.53,
        "bid_size": 6,
        "ask_size": 7,
        "timestamp": "2026-10-11T00:03:00Z"
    }))
    .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected quote on ping-kept-alive connection");
    };

    assert_eq!(quote.bid_price.to_string(), "0.5200");

    client.disconnect().await.unwrap();
    conn.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_subscription_change_and_ack_timeout_are_not_starved_by_frame_burst() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        timeout_secs: 1,
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let mut conn1 = ws_peer.accept().await;
    let hello1 = conn1.recv_hello().await;
    conn1.ack_hello(&hello1).await;

    // Queue a burst of frames while changing subscriptions to verify changed.changed() runs promptly
    for idx in 0..32_u32 {
        conn1
            .send_json(&json!({
                "type": "quote",
                "exchange_id": "POLYMARKET",
                "market_id": MARKET_ID,
                "bid": 0.41,
                "ask": 0.42,
                "bid_size": idx + 1,
                "ask_size": idx + 2,
                "timestamp": "2026-10-11T00:04:00Z"
            }))
            .await;
    }

    subscribe_trades(&mut client, poly_id());
    let hello2 = conn1.recv_hello().await;
    assert_eq!(hello2["subscribe_data_type"], json!(["quote", "trade"]));

    // Keep feeding quotes and hold conn1 open until conn2 connects so only ack_deadline can trigger reconnect
    let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel::<()>();

    let feeder = task::spawn(async move {
        let mut idx = 0_u64;

        loop {
            tokio::select! {
                _ = &mut stop_rx => break,
                () = time::sleep(Duration::from_millis(50)) => {
                    idx += 1;
                    let _ = conn1
                        .stream
                        .send(TgMessage::Text(
                            json!({
                                "type": "quote",
                                "exchange_id": "POLYMARKET",
                                "market_id": MARKET_ID,
                                "bid": 0.41,
                                "ask": 0.42,
                                "bid_size": idx,
                                "ask_size": idx + 1,
                                "timestamp": "2026-10-11T00:04:01Z"
                            })
                            .to_string()
                            .into(),
                        ))
                        .await;
                }
            }
        }
    });

    let mut conn2 = ws_peer.accept().await;
    assert!(
        !feeder.is_finished(),
        "conn1 feeder must stay active until ack_deadline triggers reconnect"
    );
    let _ = stop_tx.send(());
    let _ = feeder.await;

    let hello3 = conn2.recv_hello().await;
    assert_eq!(hello3["subscribe_data_type"], json!(["quote", "trade"]));
    conn2.ack_hello(&hello3).await;

    // Drain any buffered quotes from conn1, then confirm conn2 delivers new trades
    while receiver.try_recv().is_ok() {}
    conn2
        .send_json(&json!({
            "type": "trade",
            "id": "after-ack-timeout",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "price": 0.43,
            "quantity": 9,
            "timestamp": "2026-10-11T00:04:05Z"
        }))
        .await;

    let Data::Trade(trade) = next_data(&mut receiver).await else {
        panic!("expected trade after ack-timeout reconnect");
    };

    assert_eq!(trade.price.to_string(), "0.4300");

    client.disconnect().await.unwrap();
    conn2.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_rapid_unsubscribe_and_resubscribe_cancels_stalled_upgrade_and_replaces_socket() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let (listener, address) = bind_peer().await;
    let (stalled_tx, mut stalled_rx) = tokio::sync::mpsc::unbounded_channel();
    let (stalled_closed_tx, mut stalled_closed_rx) = tokio::sync::mpsc::unbounded_channel();
    let (conn_tx, mut conn_rx) = tokio::sync::mpsc::unbounded_channel();

    // Attempt 1 stalls the HTTP upgrade; attempts 2 and 3 complete normal WebSocket upgrades
    let server_handle = task::spawn(async move {
        let mut attempt = 0_usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            attempt += 1;

            if attempt == 1 {
                let _ = stalled_tx.send(());
                let closed_tx = stalled_closed_tx.clone();

                task::spawn(async move {
                    let mut buf = [0_u8; 256];
                    loop {
                        match tokio::io::AsyncReadExt::read(&mut stream, &mut buf).await {
                            Ok(0) | Err(_) => {
                                let _ = closed_tx.send(());
                                break;
                            }
                            Ok(_) => {}
                        }
                    }
                });
            } else if let Ok(ws_stream) =
                accept_hdr_async(stream, |_req: &UpgradeRequest, resp: UpgradeResponse| {
                    Ok(resp)
                })
                .await
            {
                let _ = conn_tx.send(WsPeerConn {
                    upgrade: WsUpgrade {
                        uri: "/".to_owned(),
                        headers: BTreeMap::new(),
                    },
                    stream: ws_stream,
                });
            }
        }
    });

    let ws = FinFeedWsConfig {
        polymarket_url: format!("ws://{address}/").into(),
        timeout_secs: 60,
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    time::timeout(Duration::from_secs(5), stalled_rx.recv())
        .await
        .unwrap()
        .unwrap();

    // Rapid unsubscribe + resubscribe without waiting must cancel the stalled upgrade immediately
    unsubscribe_quotes(&mut client, poly_id());
    subscribe_quotes(&mut client, poly_id());

    time::timeout(Duration::from_secs(2), stalled_closed_rx.recv())
        .await
        .expect("rapid unsubscribe+resubscribe must cancel stalled upgrade before 60s timeout")
        .unwrap();

    let mut conn2 = time::timeout(Duration::from_secs(5), conn_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let hello2 = conn2.recv_hello().await;
    conn2.ack_hello(&hello2).await;

    // Rapid unsubscribe + resubscribe on an established socket must also replace the socket
    unsubscribe_quotes(&mut client, poly_id());
    subscribe_quotes(&mut client, poly_id());

    conn2.wait_closed().await;
    let mut conn3 = time::timeout(Duration::from_secs(5), conn_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let hello3 = conn3.recv_hello().await;
    conn3.ack_hello(&hello3).await;
    conn3
        .send_json(&json!({
            "type": "quote",
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "bid": 0.58,
            "ask": 0.59,
            "bid_size": 7,
            "ask_size": 8,
            "timestamp": "2026-10-11T00:05:00Z"
        }))
        .await;

    let Data::Quote(quote) = next_data(&mut receiver).await else {
        panic!("expected quote on replacement socket");
    };

    assert_eq!(quote.bid_price.to_string(), "0.5800");

    client.disconnect().await.unwrap();
    conn3.wait_closed().await;
    server_handle.abort();
    assert_eq!(http_peer.await.unwrap().len(), 2);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_queued_frames_do_not_cross_subscription_boundaries() {
    let second = second_definition("TEST-SECOND_NO");
    let second_id = to_instrument_id("POLYMARKET", "TEST-SECOND_NO").unwrap();
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
        (200, "", second),
    ])
    .await;
    let mut ws_peer = WsPeerServer::start().await;

    let ws = FinFeedWsConfig {
        polymarket_url: ws_peer.url.clone().into(),
        ..Default::default()
    };

    let (mut client, mut receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into(), "TEST-SECOND_NO".into()],
        }],
    )
    .await;

    // Subscribe quotes for MARKET_ID and trades for TEST-SECOND_NO so server sends both types
    subscribe_quotes(&mut client, poly_id());
    subscribe_trades(&mut client, second_id);

    let mut conn = ws_peer.accept().await;
    let hello = conn.recv_hello().await;
    conn.ack_hello(&hello).await;

    // Send a backlog of trades for MARKET_ID (unsubscribed) plus a quote sentinel proving ingress
    for idx in 0..16_u32 {
        conn.send_json(&json!({
            "type": "trade",
            "id": format!("pre-subscribe-{idx}"),
            "exchange_id": "POLYMARKET",
            "market_id": MARKET_ID,
            "price": 0.40,
            "quantity": 1,
            "timestamp": "2026-10-11T00:06:00Z"
        }))
        .await;
    }

    conn.send_json(&json!({
        "type": "quote",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "bid": 0.40,
        "ask": 0.41,
        "bid_size": 3,
        "ask_size": 4,
        "timestamp": "2026-10-11T00:06:01Z"
    }))
    .await;

    let Data::Quote(_) = next_data(&mut receiver).await else {
        panic!("expected sentinel quote");
    };

    // Now activate trades on MARKET_ID and emit a post-subscription trade
    subscribe_trades(&mut client, poly_id());
    conn.send_json(&json!({
        "type": "trade",
        "id": "post-subscribe",
        "exchange_id": "POLYMARKET",
        "market_id": MARKET_ID,
        "price": 0.42,
        "quantity": 5,
        "timestamp": "2026-10-11T00:06:02Z"
    }))
    .await;

    let Data::Trade(trade) = next_data(&mut receiver).await else {
        panic!("expected post-subscribe trade");
    };

    assert_eq!(trade.trade_id.as_str(), "post-subscribe");

    client.disconnect().await.unwrap();
    conn.wait_closed().await;
    assert_eq!(http_peer.await.unwrap().len(), 3);
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn ws_subscription_churn_does_not_bypass_reconnect_backoff() {
    let (http_peer, http) = start_peer(vec![
        (200, "", EXCHANGES.to_owned()),
        (200, "", POLY_MARKET.to_owned()),
    ])
    .await;
    let (listener, address) = bind_peer().await;
    let (attempt_tx, mut attempt_rx) = tokio::sync::mpsc::unbounded_channel();

    let server_handle = task::spawn(async move {
        let mut attempt = 0_usize;
        while let Ok((mut stream, _)) = listener.accept().await {
            attempt += 1;
            let _ = attempt_tx.send((attempt, time::Instant::now()));
            let _ = stream
                .write_all(
                    b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                )
                .await;
            let _ = stream.flush().await;
        }
    });

    let ws = FinFeedWsConfig {
        polymarket_url: format!("ws://{address}/").into(),
        ..Default::default()
    };

    let (mut client, _receiver) = connected_ws_client(
        http,
        ws,
        vec![FinFeedInstrumentSelection {
            exchange_id: "POLYMARKET".into(),
            market_ids: vec![MARKET_ID.into()],
        }],
    )
    .await;

    subscribe_quotes(&mut client, poly_id());
    let (attempt1, t1) = time::timeout(Duration::from_secs(5), attempt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attempt1, 1);

    // Churn subscriptions during transient backoff; retry must still respect initial 1s backoff
    subscribe_trades(&mut client, poly_id());
    unsubscribe_trades(&mut client, poly_id());
    subscribe_trades(&mut client, poly_id());

    let (attempt2, t2) = time::timeout(Duration::from_secs(5), attempt_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(attempt2, 2);
    assert!(
        t2.saturating_duration_since(t1) >= Duration::from_millis(800),
        "subscription churn bypassed transient reconnect backoff: {:?}",
        t2.saturating_duration_since(t1)
    );

    client.disconnect().await.unwrap();
    server_handle.abort();
    assert_eq!(http_peer.await.unwrap().len(), 2);
}
