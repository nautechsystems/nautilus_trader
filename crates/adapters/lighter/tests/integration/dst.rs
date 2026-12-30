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

//! Deterministic simulation tests for the public quote, trade, and order book paths.
//!
//! Lighter data and execution clients use local HTTP and WebSocket peers.
//! The printed `DST_TRACE` and `DST_DOMAIN` lines let separate processes compare complete runs.

#![cfg(all(feature = "simulation", madsim))]

use std::{
    cell::RefCell,
    rc::Rc,
    sync::{
        Arc,
        atomic::{AtomicU16, Ordering},
    },
    time::Duration,
};

use futures_util::{SinkExt, StreamExt};
use nautilus_common::{
    cache::Cache,
    clients::{DataClient, ExecutionClient},
    live::runner::{replace_data_event_sender, replace_system_event_sender},
    messages::{
        DataEvent, ExecutionEvent, SystemEvent,
        data::{
            DataResponse, RequestInstruments, SubscribeBookDeltas, SubscribeQuotes,
            SubscribeTrades, UnsubscribeBookDeltas, UnsubscribeQuotes, UnsubscribeTrades,
        },
        execution::CancelOrder,
        system::SocketState,
    },
};
use nautilus_core::{
    UUID4, UnixNanos,
    consts::NAUTILUS_USER_AGENT,
    time::{get_atomic_clock_realtime, nanos_since_unix_epoch},
};
use nautilus_lighter::{
    common::{
        consts::LIGHTER_VENUE, credential::Credential, enums::LighterEnvironment,
        symbol::MarketRegistry,
    },
    config::LighterDataClientConfig,
    data::LighterDataClient,
    execution::LighterExecutionClient,
    http::{client::LighterHttpClient, query::LighterAccountActiveOrdersQuery},
    signing::{
        auth_token::build_auth_token_for,
        tx::{CancelOrderTxInfo, TxContext, TxInfoJson},
    },
    websocket::{
        NautilusWsMessage,
        client::LighterWebSocketClient,
        messages::{AccountStream, LighterMarketSelection, LighterWsChannel},
    },
};
use nautilus_model::{
    data::{
        Bar, BarType, Data, FundingRateUpdate, HasTsInit, OrderBookDelta, OrderBookDeltas,
        QuoteTick, TradeTick, order::BookOrder,
    },
    enums::{AggressorSide, BookAction, BookType, OrderSide, RecordFlag},
    events::{OrderAccepted, OrderEventAny},
    identifiers::{AccountId, ClientId, ClientOrderId, InstrumentId, TradeId},
    instruments::Instrument,
    types::{Money, Price, Quantity},
};
use nautilus_network::{dst::net::TcpListener, websocket::TransportBackend};
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel},
};
use tokio_tungstenite::{accept_async, tungstenite::Message};

// The index order differs from the topic order, where `ticker:10` precedes `ticker:2`
const MARKETS: [(i64, &str); 4] = [(0, "ETH"), (1, "BTC"), (2, "SOL"), (10, "XRP")];

// Virtual-time failure deadline, since heartbeats keep an unanswered wait running
const DEADLINE: Duration = Duration::from_secs(120);

const CLOSED: &str = "closed";

enum HttpFailure {
    Unavailable,
    Disconnect,
}

struct Peer {
    commands: UnboundedSender<Option<Value>>,
    fail_request: UnboundedSender<HttpFailure>,
    received: UnboundedReceiver<String>,
}

impl Peer {
    async fn start(port: u16) -> Self {
        // Repeated seeds share the process-wide clock, so restart it at this run's virtual time
        let clock = get_atomic_clock_realtime();
        clock.make_static();
        clock.make_realtime();

        let http = TcpListener::bind(("127.0.0.1", port)).await.unwrap();
        let ws = TcpListener::bind(("127.0.0.1", port + 1)).await.unwrap();
        let (commands, commands_rx) = unbounded_channel();
        let (received_tx, received) = unbounded_channel();

        let (fail_request, failures) = unbounded_channel();

        madsim::task::spawn(serve_http(http, received_tx.clone(), failures));

        madsim::task::spawn(serve_ws(ws, commands_rx, received_tx));

        Self {
            commands,
            fail_request,
            received,
        }
    }

    async fn transaction(&mut self, tx_type: u8, nonce: i64) -> (String, Value) {
        let frame = madsim::time::timeout(DEADLINE, self.received.recv())
            .await
            .unwrap()
            .unwrap();
        println!("DST_TRACE={frame:?}");
        let mut request: Value = serde_json::from_str(&frame).unwrap();
        assert_eq!(request["type"], "jsonapi/sendtx");
        assert_eq!(request["data"]["tx_type"], tx_type);
        let info = request["data"]["tx_info"].take();
        assert_eq!(info["AccountIndex"], 1234);
        assert_eq!(info["ApiKeyIndex"], 5);
        assert_eq!(info["MarketIndex"], 0);
        assert_eq!(info["Nonce"], nonce);
        let hash = request["data"]["id"]
            .as_str()
            .unwrap()
            .strip_prefix("tx:")
            .unwrap();
        (hash.to_owned(), info)
    }

    fn send(&self, frame: Value) {
        self.commands.send(Some(frame)).unwrap();
    }

    fn close(&self) {
        self.commands.send(None).unwrap();
    }
}

async fn connect_websocket(port: u16) -> LighterWebSocketClient {
    let mut client = LighterWebSocketClient::new(
        Some(format!("ws://127.0.0.1:{}/stream", port + 1)),
        LighterEnvironment::Testnet,
        Arc::new(MarketRegistry::new()),
        TransportBackend::Tungstenite,
        10,
        Duration::from_secs(5),
        None,
    );

    client.connect().await.unwrap();
    client
}

async fn serve_http(
    listener: TcpListener,
    received: UnboundedSender<String>,
    mut failures: UnboundedReceiver<HttpFailure>,
) {
    loop {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut request = Vec::new();
        while !request.ends_with(b"\r\n\r\n") {
            request.push(stream.read_u8().await.unwrap());
        }

        let request = String::from_utf8(request).unwrap();
        let failure = failures.try_recv();

        if matches!(failure, Ok(HttpFailure::Disconnect)) {
            received.send(request).unwrap();
            continue;
        }

        let mut status = "200 OK";
        let body = if failure.is_ok() {
            status = "503 Service Unavailable";
            "busy".to_string()
        } else if request.starts_with("GET /api/v1/nextNonce?") {
            json!({"code":200,"nonce":47}).to_string()
        } else if request.starts_with("GET /api/v1/tx?") {
            json!({"code":21500, "message":"transaction not found"}).to_string()
        } else if request.starts_with("GET /api/v1/account?") {
            include_str!("../../test_data/http_account.json").to_string()
        } else if request.starts_with("GET /api/v1/accountActiveOrders?") {
            json!({"code": 200, "orders": []}).to_string()
        } else if request.starts_with("GET /api/v1/candles?") {
            include_str!("../../test_data/http_candles.json").to_string()
        } else if request.starts_with("GET /api/v1/fundings?") {
            include_str!("../../test_data/http_fundings.json").to_string()
        } else {
            assert!(request.starts_with("GET /api/v1/orderBookDetails "));
            order_book_details().to_string()
        };

        received.send(request).unwrap();
        let response = format!(
            "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
            body.len(),
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.flush().await.unwrap();
    }
}

async fn serve_ws(
    listener: TcpListener,
    mut commands: UnboundedReceiver<Option<Value>>,
    received: UnboundedSender<String>,
) {
    loop {
        let (stream, _) = listener.accept().await.unwrap();
        let mut socket = accept_async(stream).await.unwrap();
        socket
            .send(Message::text(json!({"type": "connected"}).to_string()))
            .await
            .unwrap();

        loop {
            tokio::select! {
                biased;
                command = commands.recv() => match command {
                    Some(Some(frame)) => {
                        socket.send(Message::text(frame.to_string())).await.unwrap();
                    }
                    Some(None) => {
                        socket.close(None).await.unwrap();
                        break;
                    }
                    None => return,
                },
                message = socket.next() => match message {
                    Some(Ok(Message::Text(text))) => received.send(text.to_string()).unwrap(),
                    Some(Ok(Message::Close(_)) | Err(_)) | None => {
                        received.send(CLOSED.to_string()).unwrap();
                        break;
                    }
                    Some(Ok(message)) => received.send(format!("{message:?}")).unwrap(),
                },
            }
        }
    }
}

struct Session {
    client: LighterDataClient,
    events: UnboundedReceiver<DataEvent>,
    peer: Peer,
    started: madsim::time::Instant,
    ts_init_last: UnixNanos,
    senders_idle: usize,
}

impl Session {
    async fn connect(port: u16, update_instruments_interval_mins: u64) -> Self {
        let peer = Peer::start(port).await;
        let (events_tx, events) = unbounded_channel();
        replace_data_event_sender(events_tx);

        let config = LighterDataClientConfig {
            base_url_http: Some(format!("http://127.0.0.1:{port}")),
            base_url_ws: Some(format!("ws://127.0.0.1:{}/stream", port + 1)),
            update_instruments_interval_mins,
            transport_backend: TransportBackend::Tungstenite,
            ..LighterDataClientConfig::default()
        };

        let client = LighterDataClient::new(client_id(), config).unwrap();

        let mut session = Self {
            client,
            senders_idle: events.sender_strong_count(),
            events,
            peer,
            started: madsim::time::Instant::now(),
            ts_init_last: get_atomic_clock_realtime().get_time_ns(),
        };

        session.client.connect().await.unwrap();
        assert_eq!(session.received().await, instruments_request(port));
        session.instruments().await;
        session
    }

    fn request_instruments(&self) -> UUID4 {
        let request_id = UUID4::new();
        self.client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                Some(client_id()),
                Some(*LIGHTER_VENUE),
                request_id,
                UnixNanos::default(),
                None,
            ))
            .unwrap();

        request_id
    }

    async fn instruments(&mut self) {
        for (_, symbol) in MARKETS {
            let Data::Instrument(instrument) = self.data().await else {
                panic!("expected an instrument");
            };

            assert_eq!(instrument.id(), instrument_id(symbol));
        }
    }

    async fn received(&mut self) -> String {
        let received = madsim::time::timeout(DEADLINE, self.peer.received.recv())
            .await
            .expect("no frame before the deadline")
            .unwrap();
        println!(
            "DST_TRACE={} {received:?}",
            self.started.elapsed().as_nanos()
        );
        received
    }

    async fn data(&mut self) -> Data {
        let event = madsim::time::timeout(DEADLINE, self.events.recv())
            .await
            .expect("no data before the deadline")
            .unwrap();

        let DataEvent::Data(data) = event else {
            panic!("expected data");
        };

        println!("DST_DOMAIN={} {data:?}", self.started.elapsed().as_nanos());
        let now = get_atomic_clock_realtime().get_time_ns();
        assert!((self.ts_init_last..=now).contains(&data.ts_init()));
        self.ts_init_last = data.ts_init();
        data
    }

    async fn quote(&mut self, symbol: &str) {
        let Data::Quote(quote) = self.data().await else {
            panic!("expected a quote");
        };

        assert_eq!(quote, expected_quote(symbol, quote.ts_init));
    }

    async fn trade(&mut self, symbol: &str) {
        let Data::Trade(trade) = self.data().await else {
            panic!("expected a trade");
        };

        assert_eq!(trade, expected_trade(symbol, trade.ts_init));
    }

    async fn snapshot(&mut self, symbol: &str, sequence: u64) {
        let deltas = self.deltas().await;
        let expected = expected_snapshot(symbol, sequence, deltas.ts_init);
        assert_deltas(&deltas, &expected);
    }

    async fn update(&mut self, symbol: &str, sequence: u64) {
        let deltas = self.deltas().await;
        let expected = expected_update(symbol, sequence, deltas.ts_init);
        assert_deltas(&deltas, &expected);
    }

    async fn deltas(&mut self) -> OrderBookDeltas {
        let Data::BookDeltas(deltas) = self.data().await else {
            panic!("expected book deltas");
        };

        *deltas
    }

    fn subscribe_quotes(&mut self, symbol: &str) {
        self.client
            .subscribe_quotes(SubscribeQuotes::new(
                instrument_id(symbol),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    }

    fn subscribe_trades(&mut self, symbol: &str) {
        self.client
            .subscribe_trades(SubscribeTrades::new(
                instrument_id(symbol),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    }

    fn subscribe_book(&mut self, symbol: &str) {
        self.client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                instrument_id(symbol),
                BookType::L2_MBP,
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                false,
                None,
                None,
            ))
            .unwrap();
    }

    fn unsubscribe_quotes(&mut self, symbol: &str) {
        self.client
            .unsubscribe_quotes(&UnsubscribeQuotes::new(
                instrument_id(symbol),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    }

    fn unsubscribe_trades(&mut self, symbol: &str) {
        self.client
            .unsubscribe_trades(&UnsubscribeTrades::new(
                instrument_id(symbol),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    }

    fn unsubscribe_book(&mut self, symbol: &str) {
        self.client
            .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
                instrument_id(symbol),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            ))
            .unwrap();
    }

    async fn disconnect(mut self) {
        assert!(self.events.sender_strong_count() > self.senders_idle);
        self.client.disconnect().await.unwrap();

        assert!(!self.client.is_connected());
        assert_eq!(self.events.sender_strong_count(), self.senders_idle);
        assert_eq!(self.received().await, CLOSED);
        madsim::time::sleep(DEADLINE).await;
        assert!(self.events.try_recv().is_err());
        assert!(self.peer.received.try_recv().is_err());
    }
}

fn client_id() -> ClientId {
    ClientId::from("LIGHTER")
}

fn instrument_id(symbol: &str) -> InstrumentId {
    InstrumentId::from(format!("{symbol}-PERP.LIGHTER").as_str())
}

fn instruments_request(port: u16) -> String {
    get_request(port, "orderBookDetails")
}

fn get_request(port: u16, path: &str) -> String {
    format!(
        "GET /api/v1/{path} HTTP/1.1\r\n\
         accept: */*\r\n\
         accept-encoding: gzip\r\n\
         host: 127.0.0.1:{port}\r\n\
         user-agent: {NAUTILUS_USER_AGENT}\r\n\r\n"
    )
}

fn subscribe_frame(topic: &str) -> String {
    format!(r#"{{"type":"subscribe","channel":"{topic}"}}"#)
}

fn unsubscribe_frame(topic: &str) -> String {
    format!(r#"{{"type":"unsubscribe","channel":"{topic}"}}"#)
}

fn unsubscribed(topic: &str) -> Value {
    json!({"type": "unsubscribed", "channel": topic})
}

fn order_book_details() -> Value {
    let mut response: Value =
        serde_json::from_str(include_str!("../../test_data/http_order_book_details.json")).unwrap();
    let template = response["order_book_details"][0].clone();
    response["order_book_details"] = MARKETS
        .iter()
        .map(|(market_index, symbol)| {
            let mut detail = template.clone();
            detail["market_id"] = json!(market_index);
            detail["symbol"] = json!(symbol);
            detail
        })
        .collect();

    response
}

fn ticker_update(market_index: i64) -> Value {
    let mut frame: Value =
        serde_json::from_str(include_str!("../../test_data/ws_ticker_update.json")).unwrap();
    frame["channel"] = json!(format!("ticker:{market_index}"));
    frame
}

fn trade_update(market_index: i64) -> Value {
    let mut frame: Value =
        serde_json::from_str(include_str!("../../test_data/ws_trade_update.json")).unwrap();
    frame["channel"] = json!(format!("trade:{market_index}"));
    frame["trades"][0]["market_id"] = json!(market_index);
    frame
}

fn subscribed(mut frame: Value, channel: &str) -> Value {
    frame["type"] = json!(format!("subscribed/{channel}"));
    frame
}

fn book_snapshot(market_index: i64, nonce: u64) -> Value {
    let mut frame: Value = serde_json::from_str(include_str!(
        "../../test_data/ws_order_book_subscribed.json"
    ))
    .unwrap();
    frame["channel"] = json!(format!("order_book:{market_index}"));
    frame["order_book"]["nonce"] = json!(nonce);
    frame
}

fn book_update(market_index: i64, begin_nonce: u64, nonce: u64) -> Value {
    let mut frame: Value =
        serde_json::from_str(include_str!("../../test_data/ws_order_book_update.json")).unwrap();
    frame["channel"] = json!(format!("order_book:{market_index}"));
    frame["order_book"]["begin_nonce"] = json!(begin_nonce);
    frame["order_book"]["nonce"] = json!(nonce);
    frame
}

fn expected_quote(symbol: &str, ts_init: UnixNanos) -> QuoteTick {
    QuoteTick::new(
        instrument_id(symbol),
        Price::from("2064.30"),
        Price::from("2064.48"),
        Quantity::from("1.0392"),
        Quantity::from("0.4950"),
        UnixNanos::from(1_774_883_844_933_000_000),
        ts_init,
    )
}

fn expected_trade(symbol: &str, ts_init: UnixNanos) -> TradeTick {
    TradeTick::new(
        instrument_id(symbol),
        Price::from("2181.83"),
        Quantity::from("0.1336"),
        AggressorSide::Sell,
        TradeId::from("16164557907"),
        UnixNanos::from(1_773_854_156_654_000_000),
        ts_init,
    )
}

fn expected_snapshot(symbol: &str, sequence: u64, ts_init: UnixNanos) -> OrderBookDeltas {
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let last = snapshot | RecordFlag::F_LAST as u8;
    let ts_event = UnixNanos::from(1_778_138_582_602_000_000);

    let level = |side, price, size, flags| {
        OrderBookDelta::new(
            instrument_id(symbol),
            BookAction::Add,
            BookOrder::new(side, Price::from(price), Quantity::from(size), 0),
            flags,
            sequence,
            ts_event,
            ts_init,
        )
    };

    OrderBookDeltas::new(
        instrument_id(symbol),
        vec![
            OrderBookDelta::clear(instrument_id(symbol), sequence, ts_event, ts_init),
            level(OrderSide::Buy, "2000.00", "0.0200", snapshot),
            level(OrderSide::Sell, "2325.00", "99.0000", snapshot),
            level(OrderSide::Sell, "2341.25", "340.1028", last),
        ],
    )
}

fn expected_update(symbol: &str, sequence: u64, ts_init: UnixNanos) -> OrderBookDeltas {
    OrderBookDeltas::new(
        instrument_id(symbol),
        vec![OrderBookDelta::new(
            instrument_id(symbol),
            BookAction::Update,
            BookOrder::new(
                OrderSide::Sell,
                Price::from("2064.54"),
                Quantity::from("0.3285"),
                0,
            ),
            RecordFlag::F_LAST as u8,
            sequence,
            UnixNanos::from(1_774_884_082_326_000_000),
            ts_init,
        )],
    )
}

// Equality on `BookOrder` covers only the order ID, so compare the complete debug output
fn assert_deltas(actual: &OrderBookDeltas, expected: &OrderBookDeltas) {
    assert_eq!(format!("{actual:?}"), format!("{expected:?}"));
}

// Rate limiters are process-wide and keyed by URL, so repeated seeds need their own ports
fn next_port(ports: &AtomicU16) -> u16 {
    ports.fetch_add(2, Ordering::Relaxed)
}

#[madsim::test]
async fn public_streams_pin_frames_and_domain_output() {
    static PORTS: AtomicU16 = AtomicU16::new(20_100);
    let mut session = Session::connect(next_port(&PORTS), 0).await;

    session.subscribe_quotes("ETH");
    assert_eq!(session.received().await, subscribe_frame("ticker/0"));
    session.peer.send(subscribed(ticker_update(0), "ticker"));
    session.quote("ETH").await;
    session.peer.send(ticker_update(0));
    session.quote("ETH").await;

    session.subscribe_trades("ETH");
    assert_eq!(session.received().await, subscribe_frame("trade/0"));
    session.peer.send(subscribed(trade_update(0), "trade"));
    session.trade("ETH").await;
    session.peer.send(trade_update(0));
    session.trade("ETH").await;

    session.subscribe_book("ETH");
    assert_eq!(session.received().await, subscribe_frame("order_book/0"));
    session.peer.send(book_snapshot(0, 100));
    session.snapshot("ETH", 100).await;
    session.peer.send(book_update(0, 100, 101));
    session.update("ETH", 101).await;

    session.unsubscribe_quotes("ETH");
    assert_eq!(session.received().await, unsubscribe_frame("ticker/0"));
    session.peer.send(unsubscribed("ticker:0"));
    session.unsubscribe_trades("ETH");
    assert_eq!(session.received().await, unsubscribe_frame("trade/0"));
    session.peer.send(unsubscribed("trade:0"));
    session.unsubscribe_book("ETH");
    assert_eq!(session.received().await, unsubscribe_frame("order_book/0"));
    session.peer.send(unsubscribed("order_book:0"));

    // A late update for a book without a consumer publishes nothing before the disconnect
    session.peer.send(book_update(0, 101, 102));
    madsim::time::sleep(Duration::from_secs(1)).await;
    session.disconnect().await;
}

#[madsim::test]
async fn reconnect_replays_subscriptions_in_topic_order() {
    static PORTS: AtomicU16 = AtomicU16::new(20_200);
    let mut session = Session::connect(next_port(&PORTS), 0).await;
    for (_, symbol) in MARKETS {
        session.subscribe_book(symbol);
        session.subscribe_trades(symbol);
        session.subscribe_quotes(symbol);
    }

    // The seed decides which concurrent subscribe reaches the socket first
    let mut frames = Vec::new();
    for _ in 0..12 {
        frames.push(session.received().await);
    }

    frames.sort_unstable();

    let mut expected: Vec<_> = ["order_book", "ticker", "trade"]
        .iter()
        .flat_map(|channel| {
            MARKETS.map(|(index, _)| subscribe_frame(&format!("{channel}/{index}")))
        })
        .collect();

    expected.sort_unstable();
    assert_eq!(frames, expected);

    for (market_index, symbol) in MARKETS {
        session
            .peer
            .send(subscribed(ticker_update(market_index), "ticker"));
        session.quote(symbol).await;
        session
            .peer
            .send(subscribed(trade_update(market_index), "trade"));
        session.trade(symbol).await;
        session.peer.send(book_snapshot(market_index, 100));
        session.snapshot(symbol, 100).await;
    }

    session.peer.close();

    let replay = [
        "order_book/0",
        "order_book/1",
        "order_book/10",
        "order_book/2",
        "ticker/0",
        "ticker/1",
        "ticker/10",
        "ticker/2",
        "trade/0",
        "trade/1",
        "trade/10",
        "trade/2",
    ];

    for topic in replay {
        assert_eq!(session.received().await, subscribe_frame(topic));
    }

    for (market_index, symbol) in MARKETS {
        session
            .peer
            .send(subscribed(ticker_update(market_index), "ticker"));
        session.quote(symbol).await;
        session
            .peer
            .send(subscribed(trade_update(market_index), "trade"));
        session.trade(symbol).await;
        session.peer.send(book_snapshot(market_index, 200));
        session.snapshot(symbol, 200).await;
        session.peer.send(book_update(market_index, 200, 201));
        session.update(symbol, 201).await;
    }

    session.disconnect().await;
}

#[madsim::test]
async fn reconnect_replays_unacknowledged_subscriptions_first() {
    static PORTS: AtomicU16 = AtomicU16::new(20_600);
    let mut session = Session::connect(next_port(&PORTS), 0).await;
    for symbol in ["SOL", "ETH", "BTC"] {
        session.subscribe_trades(symbol);
        session.subscribe_quotes(symbol);
    }

    for _ in 0..6 {
        session.received().await;
    }

    for (market_index, symbol) in [(1, "BTC"), (0, "ETH"), (2, "SOL")] {
        session
            .peer
            .send(subscribed(ticker_update(market_index), "ticker"));
        session.quote(symbol).await;
    }

    session.peer.close();

    for topic in [
        "trade/0", "trade/1", "trade/2", "ticker/0", "ticker/1", "ticker/2",
    ] {
        assert_eq!(session.received().await, subscribe_frame(topic));
    }

    session.disconnect().await;
}

#[madsim::test]
async fn book_gap_replaces_the_subscription_and_restores_the_book() {
    static PORTS: AtomicU16 = AtomicU16::new(20_300);
    let mut session = Session::connect(next_port(&PORTS), 0).await;

    session.subscribe_book("ETH");
    assert_eq!(session.received().await, subscribe_frame("order_book/0"));
    session.peer.send(book_snapshot(0, 100));
    session.snapshot("ETH", 100).await;

    session.peer.send(book_update(0, 102, 103));
    assert_eq!(session.received().await, unsubscribe_frame("order_book/0"));
    assert_eq!(session.received().await, subscribe_frame("order_book/0"));

    // The old stream continues until the venue handles the unsubscribe
    session.peer.send(book_update(0, 103, 104));
    session.peer.send(unsubscribed("order_book:0"));
    session.peer.send(book_snapshot(0, 200));
    session.snapshot("ETH", 200).await;
    session.peer.send(book_update(0, 200, 201));
    session.update("ETH", 201).await;

    session.disconnect().await;
}

#[madsim::test]
async fn reconnect_during_book_recovery_resumes_in_market_order() {
    static PORTS: AtomicU16 = AtomicU16::new(20_400);
    let mut session = Session::connect(next_port(&PORTS), 0).await;
    for (market_index, symbol) in MARKETS {
        session.subscribe_book(symbol);
        let topic = format!("order_book/{market_index}");
        assert_eq!(session.received().await, subscribe_frame(&topic));
        session.peer.send(book_snapshot(market_index, 100));
        session.snapshot(symbol, 100).await;
    }

    // Start the recoveries in an order that differs from the market order
    for (market_index, _) in MARKETS.into_iter().rev() {
        session.peer.send(book_update(market_index, 102, 103));
        let topic = format!("order_book/{market_index}");
        assert_eq!(session.received().await, unsubscribe_frame(&topic));
        assert_eq!(session.received().await, subscribe_frame(&topic));
    }

    session.peer.close();

    // Interrupted recoveries restart in market order, whichever began first
    for frame in [unsubscribe_frame, subscribe_frame] {
        for (market_index, _) in MARKETS {
            let expected = frame(&format!("order_book/{market_index}"));
            assert_eq!(session.received().await, expected);
        }
    }

    for (market_index, symbol) in MARKETS {
        session.peer.send(book_snapshot(market_index, 200));
        session.snapshot(symbol, 200).await;
    }

    session.disconnect().await;
}

#[madsim::test]
async fn instrument_request_retries_before_publishing_a_single_response() {
    static PORTS: AtomicU16 = AtomicU16::new(21_300);
    let port = next_port(&PORTS);
    let mut session = Session::connect(port, 0).await;
    session
        .peer
        .fail_request
        .send(HttpFailure::Unavailable)
        .unwrap();
    let request_id = session.request_instruments();

    for _ in 0..2 {
        assert_eq!(session.received().await, instruments_request(port));
    }

    session.instruments().await;

    let Some(DataEvent::Response(DataResponse::Instruments(response))) =
        madsim::time::timeout(DEADLINE, session.events.recv())
            .await
            .unwrap()
    else {
        panic!("expected the instruments response");
    };

    println!("DST_DOMAIN={response:?}");
    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id());
    assert_eq!(response.venue, *LIGHTER_VENUE);
    assert_eq!(
        response.data.iter().map(Instrument::id).collect::<Vec<_>>(),
        MARKETS.map(|(_, symbol)| instrument_id(symbol))
    );
    assert_eq!(
        (response.start, response.end, response.params),
        (None, None, None)
    );
    session.disconnect().await;
}

#[madsim::test]
async fn instrument_request_reports_failure_after_disconnected_retries() {
    static PORTS: AtomicU16 = AtomicU16::new(21_700);
    let port = next_port(&PORTS);
    let mut session = Session::connect(port, 0).await;
    for _ in 0..4 {
        session
            .peer
            .fail_request
            .send(HttpFailure::Disconnect)
            .unwrap();
    }

    let request_id = session.request_instruments();

    for _ in 0..4 {
        assert_eq!(session.received().await, instruments_request(port));
    }

    let Some(DataEvent::RequestFailed(failure)) =
        madsim::time::timeout(DEADLINE, session.events.recv())
            .await
            .unwrap()
    else {
        panic!("expected a failed request");
    };

    println!("DST_DOMAIN={failure:?}");
    assert_eq!(failure.request_id, request_id);
    assert!(
        failure
            .reason
            .starts_with("failed to request Lighter instruments: ")
    );
    assert!(failure.response.is_none());
    assert!(session.client.is_connected());
    session.disconnect().await;
}

#[madsim::test]
async fn instrument_refresh_follows_virtual_time() {
    static PORTS: AtomicU16 = AtomicU16::new(20_500);
    let port = next_port(&PORTS);
    let mut session = Session::connect(port, 1).await;
    let connected = madsim::time::Instant::now();

    // Two heartbeats pass before the refresh, and the second can arrive on either side of it
    let mut received = Vec::new();
    for _ in 0..3 {
        received.push(session.received().await);
    }

    received.sort_unstable();
    let ping = r#"Ping(b"")"#.to_string();
    assert_eq!(received, [instruments_request(port), ping.clone(), ping]);
    session.instruments().await;
    let elapsed = connected.elapsed();
    assert!((Duration::from_secs(60)..Duration::from_secs(61)).contains(&elapsed));

    session.disconnect().await;
}

#[rstest]
fn history_windows_follow_the_simulated_clock() {
    let builder = madsim::runtime::Builder::from_env();
    let runtime = madsim::runtime::Runtime::with_seed_and_config(builder.seed, builder.config);
    nautilus_core::time::block_on_simulation(&runtime, async {
        let port = 20_700;
        let mut peer = Peer::start(port).await;
        let client = LighterHttpClient::new(
            LighterEnvironment::Testnet,
            Some(format!("http://127.0.0.1:{port}")),
            10,
            None,
        )
        .unwrap();
        let instrument = client
            .request_instrument(instrument_id("ETH"))
            .await
            .unwrap();
        assert_eq!(
            peer.received.recv().await.unwrap(),
            instruments_request(port)
        );

        let clock = get_atomic_clock_realtime();
        clock.make_static();
        let close = UnixNanos::from_millis(1_700_000_060_000);
        clock.set_time(close);
        let bar_type: BarType = "ETH-PERP.LIGHTER-1-MINUTE-LAST-EXTERNAL".parse().unwrap();
        let bars = client
            .request_bars(&instrument, bar_type, None, None, Some(1))
            .await
            .unwrap();
        let request = peer.received.recv().await.unwrap();
        println!("DST_TRACE={request:?}");
        println!("DST_DOMAIN={bars:?}");
        assert_eq!(
            request,
            get_request(
                port,
                "candles?market_id=0&resolution=1m&start_timestamp=1699999940000&end_timestamp=1700000001000&count_back=500&set_timestamp_to_end=false"
            )
        );
        assert_eq!(
            bars,
            [Bar::new(
                bar_type,
                Price::from("2361.11"),
                Price::from("2362.22"),
                Price::from("2360.00"),
                Price::from("2361.31"),
                Quantity::from("1.2345"),
                UnixNanos::from_millis(1_700_000_000_000),
                close,
            )]
        );
        assert_eq!(bars[0].ts_init, close);

        let end = UnixNanos::from_millis(1_778_706_000_000);
        clock.set_time(end);
        let rates = client
            .request_funding_rates(&instrument, None, None, Some(1))
            .await
            .unwrap();
        let request = peer.received.recv().await.unwrap();
        println!("DST_TRACE={request:?}");
        println!("DST_DOMAIN={rates:?}");
        assert_eq!(
            request,
            get_request(
                port,
                "fundings?market_id=0&resolution=1h&start_timestamp=1778698800000&end_timestamp=1778706001000&count_back=100"
            )
        );
        assert_eq!(
            rates,
            [FundingRateUpdate::new(
                instrument_id("ETH"),
                Decimal::new(-2, 6),
                Some(60),
                None,
                end,
                end
            )]
        );
        assert_eq!(rates[0].ts_event, end);
        assert_eq!(rates[0].ts_init, end);
    });
}

#[madsim::test]
async fn private_replay_preserves_auth_and_balance_order() {
    static PORTS: AtomicU16 = AtomicU16::new(20_800);
    let port = next_port(&PORTS);
    let started = nanos_since_unix_epoch();
    let mut peer = Peer::start(port).await;
    let mut client = connect_websocket(port).await;
    let account = AccountId::from("LIGHTER-1234");
    let credential = Credential::new(5, "01".repeat(40), 1234).unwrap();
    let token = build_auth_token_for(&credential).unwrap();
    let deadline = nautilus_core::time::duration_since_unix_epoch().as_secs() + 25_200;
    assert!(
        token
            .expose_secret()
            .starts_with(&format!("{deadline}:1234:5:"))
    );
    client.set_execution_context(account, 1234).await.unwrap();
    let mut assets: Value = serde_json::from_str(include_str!(
        "../../test_data/ws_account_all_assets_update.json"
    ))
    .unwrap();
    assets["assets"]["1"] = json!({"symbol":"ETH","asset_id":1,"balance":"2.5","locked_balance":"0.25","margin_mode":"disabled"});
    let stats: Value =
        serde_json::from_str(include_str!("../../test_data/ws_user_stats_update.json")).unwrap();

    for epoch in 0..=1 {
        if epoch == 1 {
            peer.close();
            assert!(matches!(
                madsim::time::timeout(DEADLINE, client.next_event())
                    .await
                    .unwrap(),
                Some(NautilusWsMessage::Reconnected {
                    connection_epoch: 1
                })
            ));
        }

        for (channel, topic, snapshot) in [
            (
                LighterWsChannel::AccountAllAssets(1234),
                "account_all_assets/1234",
                &assets,
            ),
            (LighterWsChannel::UserStats(1234), "user_stats/1234", &stats),
        ] {
            let subscribe = async {
                if epoch == 0 {
                    client
                        .subscribe_account(channel, token.clone())
                        .await
                        .unwrap();
                }
            };

            let acknowledge = async {
                let frame = peer.received.recv().await.unwrap();
                println!("DST_TRACE={frame:?}");
                assert_eq!(
                    frame,
                    format!(
                        r#"{{"type":"subscribe","channel":"{topic}","auth":"{}"}}"#,
                        token.expose_secret()
                    )
                );
                peer.send(snapshot.clone());
            };

            madsim::time::timeout(DEADLINE, async { tokio::join!(subscribe, acknowledge) })
                .await
                .unwrap();
        }

        assert!(matches!(
            madsim::time::timeout(DEADLINE, client.next_event())
                .await
                .unwrap(),
            Some(NautilusWsMessage::AccountStreamFirstFrame(
                AccountStream::Assets
            ))
        ));

        let Some(NautilusWsMessage::AccountState(state)) =
            madsim::time::timeout(DEADLINE, client.next_event())
                .await
                .unwrap()
        else {
            panic!("expected account state");
        };

        println!("DST_DOMAIN={state:?}");
        assert_eq!(state.account_id, account);
        assert!((started..=nanos_since_unix_epoch()).contains(&state.ts_init.as_u64()));
        assert_eq!(state.ts_event, UnixNanos::from_millis(1_781_161_199_649));
        assert_eq!(state.balances.len(), 2);
        assert_eq!(state.balances[0].total, Money::from("2.5 ETH"));
        assert_eq!(state.balances[0].free, Money::from("2.25 ETH"));
        assert_eq!(state.balances[1].total, Money::from("50 USDC"));
        assert_eq!(state.balances[1].free, Money::from("40 USDC"));
        assert!(matches!(
            madsim::time::timeout(DEADLINE, client.next_event())
                .await
                .unwrap(),
            Some(NautilusWsMessage::AccountStreamFirstFrame(
                AccountStream::UserStats
            ))
        ));
    }

    client.disconnect().await.unwrap();
}

#[madsim::test]
async fn signed_cancel_preserves_transaction_fields() {
    static PORTS: AtomicU16 = AtomicU16::new(20_900);
    let port = next_port(&PORTS);
    let mut peer = Peer::start(port).await;
    let mut client = connect_websocket(port).await;

    for (nonce, size) in [(47, 40), (48, 32)] {
        let credential = Credential::new(5, "01".repeat(size), 1234).unwrap();

        let tx = CancelOrderTxInfo {
            context: TxContext {
                account_index: 1234,
                api_key_index: 5,
                nonce,
                expired_at: 1_800_000_000_000,
            },
            market_index: 7,
            index: 321,
            skip_nonce: 0,
        };

        let signed = credential.tx_signer().unwrap().sign(&tx, 304).unwrap();
        let info = TxInfoJson::cancel_order(&tx, &signed).unwrap();
        client
            .send_tx(15, serde_json::value::RawValue::from_string(info).unwrap())
            .await
            .unwrap();
        let frame = madsim::time::timeout(DEADLINE, peer.received.recv())
            .await
            .unwrap()
            .unwrap();
        println!("DST_TRACE={frame:?}");
        println!("DST_DOMAIN={signed:?}");
        let wire: Value = serde_json::from_str(&frame).unwrap();
        let signature =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, signed.as_ref());
        assert_eq!(
            wire,
            json!({"type":"jsonapi/sendtx","data":{"tx_type":15,"tx_info":{
                "AccountIndex":1234,"ApiKeyIndex":5,"MarketIndex":7,"Index":321,
                "ExpiredAt":1_800_000_000_000_i64,"Nonce":nonce,"Sig":signature,"L2TxAttributes":null
            }}})
        );
    }

    client.disconnect().await.unwrap();
}

#[madsim::test]
async fn authenticated_read_retries_the_same_request() {
    static PORTS: AtomicU16 = AtomicU16::new(21_000);
    let port = next_port(&PORTS);
    let mut peer = Peer::start(port).await;
    let client = LighterHttpClient::new(
        LighterEnvironment::Testnet,
        Some(format!("http://127.0.0.1:{port}")),
        10,
        None,
    )
    .unwrap();
    let credential = Credential::new(5, "01".repeat(40), 1234).unwrap();
    let token = build_auth_token_for(&credential).unwrap();

    let query = LighterAccountActiveOrdersQuery {
        authorization: Some(token.clone()),
        auth: None,
        account_index: 1234,
        market_id: 7,
        market_type: None,
    };

    peer.fail_request.send(HttpFailure::Unavailable).unwrap();
    let result = client.get_account_active_orders(&query).await.unwrap();
    println!("DST_DOMAIN={result:?}");
    assert_eq!(result.code, 200);
    assert!(result.orders.is_empty());
    let first = peer.received.try_recv().unwrap();
    let retry = peer.received.try_recv().unwrap();
    println!("DST_TRACE={first:?} {retry:?}");
    assert!(first.starts_with(
        "GET /api/v1/accountActiveOrders?account_index=1234&market_id=7 HTTP/1.1\r\n"
    ));
    assert!(
        first
            .lines()
            .any(|line| line == format!("authorization: {}", token.expose_secret()))
    );
    assert_eq!(first, retry);
    assert!(peer.received.is_empty());
}

#[madsim::test]
async fn binary_option_stats_follow_market_order() {
    static PORTS: AtomicU16 = AtomicU16::new(21_100);
    let port = next_port(&PORTS);
    let mut peer = Peer::start(port).await;
    let mut client = connect_websocket(port).await;
    let events: Value = serde_json::from_str(include_str!(
        "../../test_data/http_binary_option_events.json"
    ))
    .unwrap();
    let books = &events["events"][0]["order_books"];
    let subscribe = client.subscribe_binary_option_market_stats(LighterMarketSelection::All);

    let acknowledge = async {
        let frame = peer.received.recv().await.unwrap();
        println!("DST_TRACE={frame:?}");
        assert_eq!(frame, subscribe_frame("bo_market_stats/all"));
        peer.send(json!({
            "type":"subscribed/bo_market_stats",
            "channel":"bo_market_stats:all",
            "bo_market_stats":{"4332":books[1]["stats"], "4331":books[0]["stats"]},
            "timestamp":1_797_643_200_123_u64
        }));
    };

    let (result, ()) =
        madsim::time::timeout(DEADLINE, async { tokio::join!(subscribe, acknowledge) })
            .await
            .unwrap();
    result.unwrap();

    for book in books.as_array().unwrap() {
        let event = madsim::time::timeout(DEADLINE, client.next_event())
            .await
            .unwrap()
            .unwrap();
        println!("DST_DOMAIN={event:?}");

        let NautilusWsMessage::BinaryOptionMarketStats {
            stats,
            timestamp_ms,
        } = event
        else {
            panic!("expected binary option market stats");
        };

        assert_eq!(timestamp_ms, 1_797_643_200_123);
        assert_eq!(
            stats,
            serde_json::from_value(book["stats"].clone()).unwrap()
        );
    }

    client.disconnect().await.unwrap();
}

async fn expect_socket_state(events: &mut UnboundedReceiver<SystemEvent>, expected: SocketState) {
    let SystemEvent::SocketState(change) = madsim::time::timeout(DEADLINE, events.recv())
        .await
        .unwrap()
        .unwrap();
    println!("DST_DOMAIN={change:?}");
    assert_eq!(change.client_id, client_id());
    assert_eq!(change.endpoint.as_str(), "lighter-user-streams");
    assert_eq!(change.state, expected);
}

async fn next_order(exec: &mut UnboundedReceiver<ExecutionEvent>) -> OrderEventAny {
    madsim::time::timeout(DEADLINE, async {
        loop {
            let event = exec.recv().await.unwrap();
            println!("DST_DOMAIN={event:?}");

            if let ExecutionEvent::Order(event) = event {
                return event;
            }
        }
    })
    .await
    .unwrap()
}

const ACCOUNT_CHANNELS: [&str; 6] = [
    "account_all_orders",
    "account_all_trades",
    "account_all_positions",
    "account_all_assets",
    "account_tx",
    "user_stats",
];

struct ExecutionSession {
    client: LighterExecutionClient,
    peer: Peer,
    exec: UnboundedReceiver<ExecutionEvent>,
    events: UnboundedReceiver<SystemEvent>,
    cache: Rc<RefCell<Cache>>,
}

struct SubmittedOrder {
    nonce: i64,
    client_order_id: ClientOrderId,
    index: i64,
    tx_hash: String,
}

impl ExecutionSession {
    async fn connect(port: u16) -> Self {
        use super::exec_client::{
            account_subscribed_frame, build_client_with_data_rx, build_config,
        };

        let started = nanos_since_unix_epoch();
        let mut peer = Peer::start(port).await;
        let mut config = build_config(([127, 0, 0, 1], port).into());
        config.account_index = Some(1234);
        config.api_key_index = Some(5);
        config.private_key = Some("01".repeat(40).into());
        config.transport_backend = TransportBackend::Tungstenite;
        config.base_url_ws = Some(format!("ws://127.0.0.1:{}/stream", port + 1));
        let (sender, mut events) = unbounded_channel();
        replace_system_event_sender(sender);
        let (mut client, mut exec, _data, cache) = build_client_with_data_rx(config);

        let acknowledge = async {
            for path in ["orderBookDetails", "nextNonce", "account", "nextNonce"] {
                let request = peer.received.recv().await.unwrap();
                println!("DST_TRACE={request:?}");
                assert!(request.starts_with(&format!("GET /api/v1/{path}")));
            }

            let mut auth = None;

            for channel in ACCOUNT_CHANNELS {
                let frame = peer.received.recv().await.unwrap();
                println!("DST_TRACE={frame:?}");
                let request: Value = serde_json::from_str(&frame).unwrap();
                let token = request["auth"].as_str().unwrap().to_owned();
                assert!(token.contains(":1234:5:"));
                let expected = auth.get_or_insert(token);
                assert_eq!(
                    request,
                    json!({"type":"subscribe","channel":format!("{channel}/1234"),"auth":expected})
                );
                peer.send(account_subscribed_frame(&format!("{channel}:1234")).unwrap());
            }
        };

        let (result, ()) = madsim::time::timeout(DEADLINE, async {
            tokio::join!(client.connect(), acknowledge)
        })
        .await
        .unwrap();

        result.unwrap();
        assert!(client.is_connected());
        expect_socket_state(&mut events, SocketState::Connected).await;

        let account = madsim::time::timeout(DEADLINE, exec.recv())
            .await
            .unwrap()
            .unwrap();
        println!("DST_DOMAIN={account:?}");

        let ExecutionEvent::Account(state) = account else {
            panic!("expected startup account state");
        };

        assert_eq!(state.account_id, AccountId::from("LIGHTER-001"));
        assert!(state.is_reported);
        assert!((started..=nanos_since_unix_epoch()).contains(&state.ts_init.as_u64()));
        assert_eq!(state.ts_event, UnixNanos::from_millis(1_700_000_000_000));

        Self {
            client,
            peer,
            exec,
            events,
            cache,
        }
    }

    async fn submit_limit_order(&mut self, nonce: i64) -> SubmittedOrder {
        use nautilus_model::{enums::TimeInForce, orders::Order};

        use super::exec_client::{cache_order, make_limit_order, submit_command};

        let order = make_limit_order(
            &format!("O-SIM-{nonce}"),
            OrderSide::Buy,
            Quantity::from("0.0050"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            false,
            false,
        );
        cache_order(&self.cache, order.clone());
        self.client.submit_order(submit_command(&order)).unwrap();

        let event = next_order(&mut self.exec).await;

        let OrderEventAny::Submitted(submitted) = &event else {
            panic!("expected submitted order");
        };

        assert_eq!(submitted.client_order_id, order.client_order_id());
        self.cache.borrow_mut().update_order(&event).unwrap();
        let (tx_hash, info) = self.peer.transaction(14, nonce).await;
        assert_eq!(info["Price"], 236_131);
        assert_eq!(info["BaseAmount"], 50);

        SubmittedOrder {
            nonce,
            client_order_id: order.client_order_id(),
            index: info["ClientOrderIndex"].as_i64().unwrap(),
            tx_hash,
        }
    }

    async fn accept(
        &mut self,
        submitted: &SubmittedOrder,
        venue_id: &str,
    ) -> (OrderAccepted, Value) {
        let mut order = super::exec_client::http_order_fixture(
            venue_id,
            &submitted.index.to_string(),
            "open",
            "0.0000",
        );
        order["owner_account_index"] = json!(1234);
        order["order_version"] = json!(1);
        order["nonce"] = json!(submitted.nonce);
        let open = json!({
            "type":"update/account_all_orders", "channel":"account_all_orders:1234",
            "orders":{"0":[order]}
        });

        self.peer.send(open.clone());
        let event = next_order(&mut self.exec).await;
        self.cache.borrow_mut().update_order(&event).unwrap();

        let OrderEventAny::Accepted(accepted) = event else {
            panic!("expected order acceptance");
        };

        assert_eq!(accepted.client_order_id, submitted.client_order_id);
        assert_eq!(accepted.venue_order_id.as_str(), venue_id);
        (accepted, open)
    }

    fn assert_drained(&mut self) {
        while let Ok(event) = self.exec.try_recv() {
            println!("DST_DOMAIN={event:?}");
            assert!(matches!(event, ExecutionEvent::Account(_)), "{event:?}");
        }

        assert!(self.events.try_recv().is_err());
    }
}

#[madsim::test]
async fn execution_startup_and_order_rejection_preserve_identity() {
    static PORTS: AtomicU16 = AtomicU16::new(21_200);
    let mut session = ExecutionSession::connect(next_port(&PORTS)).await;
    let submitted = session.submit_limit_order(47).await;
    session
        .peer
        .send(json!({"type":"jsonapi/sendtx","code":21029,"message":"insufficient margin"}));

    let OrderEventAny::Rejected(rejected) = next_order(&mut session.exec).await else {
        panic!("expected rejected order");
    };

    assert_eq!(rejected.client_order_id, submitted.client_order_id);
    assert_eq!(
        rejected.reason.as_str(),
        "LIGHTER_21029: insufficient margin"
    );

    session.client.disconnect().await.unwrap();
    assert!(!session.client.is_connected());
    session.assert_drained();
}

#[madsim::test]
async fn filled_order_ignores_duplicate_trade_and_stale_open() {
    static PORTS: AtomicU16 = AtomicU16::new(21_400);
    let mut session = ExecutionSession::connect(next_port(&PORTS)).await;
    let submitted = session.submit_limit_order(47).await;
    let (accepted, open) = session.accept(&submitted, "562947905631053").await;
    let mut trade = super::exec_client::http_trade_fixture(19_209_006_902, submitted.index);
    trade["bid_account_id"] = json!(1234);
    trade["size"] = json!("0.0050");
    trade["price"] = json!("2361.31");
    trade["usd_amount"] = json!("11.806550");
    let fill = json!({
        "type":"update/account_all_trades", "channel":"account_all_trades:1234",
        "trades":{"0":[trade]}
    });

    session.peer.send(fill.clone());

    let OrderEventAny::Filled(filled) = next_order(&mut session.exec).await else {
        panic!("expected order fill");
    };

    assert_eq!(filled.client_order_id, submitted.client_order_id);
    assert_eq!(filled.venue_order_id, accepted.venue_order_id);
    assert_eq!(filled.trade_id, TradeId::new("19209006902"));
    assert_eq!(filled.instrument_id, instrument_id("ETH"));
    assert_eq!(filled.order_side, OrderSide::Buy);
    assert_eq!(filled.last_qty, Quantity::from("0.0050"));
    assert_eq!(filled.last_px, Price::from("2361.31"));

    session.peer.send(fill);
    session.peer.send(open);
    madsim::time::sleep(Duration::from_secs(1)).await;
    session.client.disconnect().await.unwrap();
    assert!(!session.client.is_connected());
    assert_eq!(
        madsim::time::timeout(DEADLINE, session.peer.received.recv())
            .await
            .unwrap()
            .unwrap(),
        CLOSED
    );

    session.assert_drained();
}

#[madsim::test]
async fn modify_and_cancel_keep_venue_id_and_advance_nonce() {
    static PORTS: AtomicU16 = AtomicU16::new(21_500);
    let mut session = ExecutionSession::connect(next_port(&PORTS)).await;
    let submitted = session.submit_limit_order(47).await;
    let (accepted, mut update) = session.accept(&submitted, "562947905631053").await;
    let mut siblings = Vec::new();

    for (nonce, venue_id) in [(48, "562947905631054"), (49, "562947905631055")] {
        let sibling = session.submit_limit_order(nonce).await;
        let (accepted, mut open) = session.accept(&sibling, venue_id).await;
        open["orders"]["0"][0]["status"] = json!("canceled");
        open["orders"]["0"][0]["order_version"] = json!(2);
        siblings.push((accepted, open));
    }

    let command = super::exec_client::modify_command(
        submitted.client_order_id,
        accepted.venue_order_id,
        "2400.00",
    );
    let command_id = command.command_id;
    session.client.modify_order(command).unwrap();
    let (hash, info) = session.peer.transaction(17, 50).await;
    assert_eq!(info["Index"], 562_947_905_631_053_i64);
    assert_eq!(info["Price"], 240_000);
    assert_eq!(info["BaseAmount"], 100);

    // The pending modify holds both cancellations until its outcome is known
    for (_, canceled) in siblings.iter().rev() {
        session.peer.send(canceled.clone());
    }

    session.peer.send(json!({
        "type": "update/account_tx",
        "channel":"account_tx:1234",
        "txs":[{"hash":hash, "type":17, "info":info.to_string(), "event_info":"{}", "status":2,
            "account_index":1234, "api_key_index":5, "nonce":50}]
    }));
    let order = &mut update["orders"]["0"][0];
    order["order_version"] = json!(2);
    order["price"] = json!("2400.00");
    order["base_price"] = json!(240_000);
    order["initial_base_amount"] = json!("0.0100");
    order["remaining_base_amount"] = json!("0.0100");
    order["base_size"] = json!(100);
    session.peer.send(update.clone());
    let event = next_order(&mut session.exec).await;

    let OrderEventAny::Updated(updated) = &event else {
        panic!("expected order update");
    };

    assert_eq!(updated.client_order_id, submitted.client_order_id);
    assert_eq!(updated.venue_order_id, Some(accepted.venue_order_id));
    assert_eq!(updated.causation_id, Some(command_id));
    assert_eq!(updated.price, Some(Price::from("2400.00")));
    assert_eq!(updated.quantity, Quantity::from("0.0100"));
    session.cache.borrow_mut().update_order(&event).unwrap();

    for (sibling, _) in siblings {
        let OrderEventAny::Canceled(canceled) = next_order(&mut session.exec).await else {
            panic!("expected deferred cancellation");
        };

        assert_eq!(canceled.client_order_id, sibling.client_order_id);
        assert_eq!(canceled.venue_order_id, Some(sibling.venue_order_id));
    }

    session
        .client
        .cancel_order(CancelOrder::new(
            accepted.trader_id,
            Some(client_id()),
            accepted.strategy_id,
            accepted.instrument_id,
            submitted.client_order_id,
            Some(accepted.venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        ))
        .unwrap();

    let (_, info) = session.peer.transaction(15, 51).await;
    assert_eq!(info["Index"], 562_947_905_631_053_i64);

    update["orders"]["0"][0]["status"] = json!("canceled");
    update["orders"]["0"][0]["order_version"] = json!(3);
    session.peer.send(update);

    let OrderEventAny::Canceled(canceled) = next_order(&mut session.exec).await else {
        panic!("expected order cancellation");
    };

    assert_eq!(canceled.client_order_id, submitted.client_order_id);
    assert_eq!(canceled.venue_order_id, Some(accepted.venue_order_id));
    session.client.disconnect().await.unwrap();
    session.assert_drained();
}

#[madsim::test]
async fn repeated_stop_closes_the_user_stream_once() {
    static PORTS: AtomicU16 = AtomicU16::new(21_600);
    let mut session = ExecutionSession::connect(next_port(&PORTS)).await;
    let submitted = session.submit_limit_order(47).await;
    session.accept(&submitted, "562947905631053").await;
    session.client.stop().unwrap();
    session.client.stop().unwrap();
    session.client.dispose().unwrap();
    assert!(!session.client.is_connected());
    let close = madsim::time::timeout(DEADLINE, session.peer.received.recv())
        .await
        .unwrap()
        .unwrap();
    println!("DST_TRACE={close:?}");
    assert_eq!(close, CLOSED);
    madsim::time::sleep(DEADLINE).await;
    assert!(session.exec.try_recv().is_err());
    assert!(session.peer.received.try_recv().is_err());
    session.client.disconnect().await.unwrap();
    session.assert_drained();
}

#[madsim::test]
async fn unanswered_submission_probes_original_hash_without_replay() {
    static PORTS: AtomicU16 = AtomicU16::new(21_800);
    let port = next_port(&PORTS);
    let mut session = ExecutionSession::connect(port).await;
    let submitted = session.submit_limit_order(47).await;
    let lookup = get_request(port, &format!("tx?by=hash&value={}", submitted.tx_hash));
    session.peer.close();
    expect_socket_state(&mut session.events, SocketState::Disconnected).await;
    expect_socket_state(&mut session.events, SocketState::Connected).await;

    let nonce = get_request(port, "nextNonce?account_index=1234&api_key_index=5");
    let mut replay = ACCOUNT_CHANNELS;
    replay.sort_unstable();
    let mut channels = replay.into_iter().chain(ACCOUNT_CHANNELS);
    let mut probes = 0;
    let mut refreshes = 0;
    madsim::time::timeout(DEADLINE, async {
        while probes < 3 {
            let frame = session.peer.received.recv().await.unwrap();
            println!("DST_TRACE={frame:?}");

            if frame == lookup {
                probes += 1;
            } else if frame == nonce {
                refreshes += 1;
            } else {
                let message: Value = serde_json::from_str(&frame).unwrap();
                assert_eq!(message["type"], "subscribe");
                let channel = channels.next().expect("unexpected subscription");
                assert_eq!(message["channel"], format!("{channel}/1234"));
                session.peer.send(
                    super::exec_client::account_subscribed_frame(&format!("{channel}:1234"))
                        .unwrap(),
                );
            }
        }
    })
    .await
    .unwrap();

    assert_eq!(channels.next(), None);
    assert!(refreshes > 0);
    assert!(session.client.is_connected());

    // The venue still reports nonce 47, so nonce refreshes may continue until shutdown
    madsim::time::sleep(Duration::from_secs(3)).await;
    session.client.disconnect().await.unwrap();
    madsim::time::timeout(DEADLINE, async {
        loop {
            let frame = session.peer.received.recv().await.unwrap();
            println!("DST_TRACE={frame:?}");

            if frame == CLOSED {
                break;
            }

            assert_eq!(frame, nonce);
        }
    })
    .await
    .unwrap();

    session.assert_drained();
}
