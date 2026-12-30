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

//! Test stubs shared by the data and execution tests.

use futures_util::Stream;
use ibapi::{
    Error,
    contracts::{Contract, Exchange, SecurityType, Symbol as IbSymbol},
    subscriptions::SubscriptionItem,
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    identifiers::{InstrumentId, Symbol},
    instruments::{CurrencyPair, InstrumentAny},
    types::{Currency, Price, Quantity},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use crate::{
    config::InteractiveBrokersInstrumentProviderConfig,
    providers::instruments::InteractiveBrokersInstrumentProvider,
};

/// Channel-backed stand-in for an ibapi subscription; items arrive as data.
pub(crate) struct ChannelSubscription<T>(tokio::sync::mpsc::UnboundedReceiver<Result<T, Error>>);

impl<T> ChannelSubscription<T> {
    pub(crate) const fn new(
        receiver: tokio::sync::mpsc::UnboundedReceiver<Result<T, Error>>,
    ) -> Self {
        Self(receiver)
    }
}

impl<T> Stream for ChannelSubscription<T> {
    type Item = Result<SubscriptionItem<T>, Error>;

    fn poll_next(
        mut self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Option<Self::Item>> {
        self.0
            .poll_recv(cx)
            .map(|item| item.map(|result| result.map(SubscriptionItem::Data)))
    }
}

/// Builds an instrument provider with the default config.
pub(crate) fn default_provider() -> InteractiveBrokersInstrumentProvider {
    InteractiveBrokersInstrumentProvider::new(InteractiveBrokersInstrumentProviderConfig::default())
        .unwrap()
}

/// Builds a stock contract in USD, routed by SMART.
pub(crate) fn stock_contract(contract_id: i32, symbol: &str) -> Contract {
    Contract {
        contract_id,
        ..Contract::stock(symbol).build()
    }
}

/// Builds a futures contract in USD.
pub(crate) fn future_contract(contract_id: i32, symbol: &str, exchange: &str) -> Contract {
    Contract {
        contract_id,
        symbol: IbSymbol::from(symbol),
        security_type: Some(SecurityType::Future),
        exchange: Exchange::from(exchange),
        ..Default::default()
    }
}

/// Builds an option contract in USD, routed by SMART, that has no underlying symbol.
pub(crate) fn option_contract(contract_id: i32, local_symbol: &str) -> Contract {
    Contract {
        contract_id,
        security_type: Some(SecurityType::Option),
        local_symbol: local_symbol.to_string(),
        ..Default::default()
    }
}

/// Builds a spot currency pair for tests, FX or crypto by its currencies.
pub(crate) fn currency_pair(
    base: &str,
    quote: &str,
    price_precision: u8,
    price_increment: &str,
) -> InstrumentAny {
    let instrument_id = InstrumentId::from(format!("{base}/{quote}.IDEALPRO").as_str());
    let pair = CurrencyPair::builder()
        .instrument_id(instrument_id)
        .raw_symbol(Symbol::from(format!("{base}.{quote}").as_str()))
        .base_currency(Currency::from(base))
        .quote_currency(Currency::from(quote))
        .price_precision(price_precision)
        .size_precision(0)
        .price_increment(Price::from(price_increment))
        .size_increment(Quantity::from("1"))
        .ts_event(UnixNanos::default())
        .ts_init(UnixNanos::default())
        .build()
        .unwrap();
    InstrumentAny::from(pair)
}

#[derive(serde::Deserialize)]
pub(crate) struct IbExchange {
    #[serde(skip)]
    pub(crate) request_body: Option<Vec<u8>>,
    pub(crate) request: i32,
    pub(crate) responses: Vec<Vec<u8>>,
}

pub(crate) fn check_ib_request_bodies(exchanges: &mut [IbExchange], scenario: &str) {
    let mut expectations: std::collections::HashMap<String, Vec<Vec<u8>>> =
        serde_json::from_str(include_str!("../test_data/chain_and_bar_requests.json")).unwrap();
    let bodies = expectations.remove(scenario).unwrap();

    // Start API is common to all replay scenarios
    let (start, requests) = exchanges.split_first_mut().unwrap();
    assert_eq!(start.request, 271);
    assert_eq!(requests.len(), bodies.len());
    for (exchange, body) in requests.iter_mut().zip(bodies) {
        exchange.request_body = Some(body);
    }
}

pub(crate) async fn with_ib_replay<R>(
    exchanges: Vec<IbExchange>,
    run: impl AsyncFnOnce(std::sync::Arc<ibapi::Client>) -> R,
) -> R {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let (done_tx, done_rx) = tokio::sync::oneshot::channel();
    let server = serve_ib_exchanges(listener, exchanges, done_rx);
    let request = async {
        let client = std::sync::Arc::new(
            ibapi::Client::connect(&address.to_string(), 7)
                .await
                .unwrap(),
        );
        let result = run(std::sync::Arc::clone(&client)).await;
        client.disconnect().await;
        done_tx.send(()).unwrap();
        result
    };

    tokio::time::timeout(std::time::Duration::from_secs(10), async {
        let (result, ()) = tokio::join!(request, server);
        result
    })
    .await
    .unwrap()
}

pub(crate) async fn serve_ib_exchanges(
    listener: tokio::net::TcpListener,
    exchanges: Vec<IbExchange>,
    done: tokio::sync::oneshot::Receiver<()>,
) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut magic = [0_u8; 4];
    socket.read_exact(&mut magic).await.unwrap();
    assert_eq!(magic, *b"API\0");
    let _version = read_ib_frame(&mut socket).await.unwrap();
    let handshake = b"213\x0020260924 12:03:00 UTC\0";
    socket.write_u32(handshake.len() as u32).await.unwrap();
    socket.write_all(handshake).await.unwrap();
    for exchange in exchanges {
        let request = read_ib_frame(&mut socket).await.unwrap();
        let message_id = i32::from_be_bytes(request[..4].try_into().unwrap());
        assert_eq!(message_id, exchange.request);
        if let Some(expected) = exchange.request_body {
            assert_eq!(request[4..], expected, "IB request {message_id}");
        }

        for response in exchange.responses {
            socket.write_all(&response).await.unwrap();
        }
    }

    done.await.unwrap();
}

// Protobuf field and frame encoders for fake TWS servers, as TWS frames messages from server
// version 201
fn proto_varint(buffer: &mut Vec<u8>, mut value: u64) {
    while value >= 0x80 {
        buffer.push((value as u8) | 0x80);
        value >>= 7;
    }
    buffer.push(value as u8);
}

pub(crate) fn proto_varint_value(bytes: &[u8]) -> i32 {
    let mut value = 0_u64;
    for (index, byte) in bytes.iter().enumerate() {
        value |= u64::from(byte & 0x7f) << (7 * index);
        if byte & 0x80 == 0 {
            break;
        }
    }
    value as i32
}

pub(crate) fn proto_varint_field(buffer: &mut Vec<u8>, field: u64, value: u64) {
    proto_varint(buffer, field << 3);
    proto_varint(buffer, value);
}

pub(crate) fn proto_bytes_field(buffer: &mut Vec<u8>, field: u64, value: &[u8]) {
    proto_varint(buffer, (field << 3) | 2);
    proto_varint(buffer, value.len() as u64);
    buffer.extend_from_slice(value);
}

pub(crate) fn proto_double_field(buffer: &mut Vec<u8>, field: u64, value: f64) {
    proto_varint(buffer, (field << 3) | 1);
    buffer.extend_from_slice(&value.to_le_bytes());
}

pub(crate) fn proto_frame(message_id: u32, body: &[u8]) -> Vec<u8> {
    let mut frame = Vec::with_capacity(body.len() + 8);
    frame.extend_from_slice(&(body.len() as u32 + 4).to_be_bytes());
    frame.extend_from_slice(&message_id.to_be_bytes());
    frame.extend_from_slice(body);
    frame
}

// One ContractData row of request `request_id`, from an encoded contract and its details
pub(crate) fn contract_data_frame(request_id: u64, contract: &[u8], details: &[u8]) -> Vec<u8> {
    let mut row = Vec::new();
    proto_varint_field(&mut row, 1, request_id);
    proto_bytes_field(&mut row, 2, contract);
    proto_bytes_field(&mut row, 3, details);
    proto_frame(210, &row)
}

// The ContractData row of the one match of request `request_id`, and the end marker
pub(crate) fn contract_data_frames(
    request_id: u64,
    contract: &[u8],
    details: &[u8],
) -> [Vec<u8>; 2] {
    let mut end = Vec::new();
    proto_varint_field(&mut end, 1, request_id);
    [
        contract_data_frame(request_id, contract, details),
        proto_frame(252, &end),
    ]
}

// One historical bars batch and its end marker. Each bar takes its open time and price.
pub(crate) fn historical_batch_frames(request_id: i32, bars: &[(i64, f64)]) -> Vec<Vec<u8>> {
    let mut body = Vec::new();
    proto_varint_field(&mut body, 1, request_id as u64);

    for (open, close) in bars {
        proto_bytes_field(&mut body, 2, &historical_bar_proto(*open, *close));
    }
    let mut end = Vec::new();
    proto_varint_field(&mut end, 1, request_id as u64);
    proto_bytes_field(&mut end, 2, b"20261125 14:00:00 UTC");
    proto_bytes_field(&mut end, 3, b"20261125 15:00:00 UTC");
    vec![proto_frame(217, &body), proto_frame(308, &end)]
}

pub(crate) fn historical_update_frame(request_id: i32, open: i64, close: f64) -> Vec<u8> {
    let mut body = Vec::new();
    proto_varint_field(&mut body, 1, request_id as u64);
    proto_bytes_field(&mut body, 2, &historical_bar_proto(open, close));
    proto_frame(290, &body)
}

fn historical_bar_proto(open: i64, close: f64) -> Vec<u8> {
    let mut bar = Vec::new();
    proto_bytes_field(&mut bar, 1, open.to_string().as_bytes());
    proto_double_field(&mut bar, 2, close);
    proto_double_field(&mut bar, 3, close);
    proto_double_field(&mut bar, 4, close);
    proto_double_field(&mut bar, 5, close);
    proto_bytes_field(&mut bar, 6, b"100");
    proto_bytes_field(&mut bar, 7, b"1.1");
    proto_varint_field(&mut bar, 8, 1);
    bar
}

pub(crate) async fn read_ib_frame(socket: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    use tokio::io::AsyncReadExt;

    let length = socket.read_u32().await.ok()?;
    let mut frame = vec![0; length as usize];
    socket.read_exact(&mut frame).await.ok()?;
    Some(frame)
}

pub(crate) fn frame_message_id(frame: &[u8]) -> i32 {
    i32::from_be_bytes(frame[..4].try_into().unwrap())
}

// Answers the handshake and StartApi as paper TWS does, then returns the socket
pub(crate) async fn accept_fake_tws(listener: &tokio::net::TcpListener) -> tokio::net::TcpStream {
    accept_fake_tws_with_accounts(listener, b"DU123").await
}

pub(crate) async fn accept_fake_tws_with_accounts(
    listener: &tokio::net::TcpListener,
    accounts: &[u8],
) -> tokio::net::TcpStream {
    accept_fake_tws_with_startup_frames(listener, accounts, &[]).await
}

pub(crate) async fn accept_fake_tws_with_startup_frames(
    listener: &tokio::net::TcpListener,
    accounts: &[u8],
    startup_frames: &[u8],
) -> tokio::net::TcpStream {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    #[derive(serde::Deserialize)]
    struct RecordedExchange {
        request: i32,
        responses: Vec<Vec<u8>>,
    }

    let exchanges: Vec<RecordedExchange> =
        serde_json::from_str(include_str!("../test_data/order_report_responses.json")).unwrap();
    let start_api = exchanges.into_iter().next().unwrap();
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut magic = [0_u8; 4];
    socket.read_exact(&mut magic).await.unwrap();
    read_ib_frame(&mut socket).await.unwrap();
    let handshake = b"213\x0020260924 12:03:00 UTC\0";
    socket.write_u32(handshake.len() as u32).await.unwrap();
    socket.write_all(handshake).await.unwrap();
    let frame = read_ib_frame(&mut socket).await.unwrap();
    assert_eq!(frame_message_id(&frame), start_api.request);
    socket.write_all(startup_frames).await.unwrap();

    for response in start_api.responses {
        if frame_message_id(&response[4..]) == 215 {
            let mut payload = Vec::new();
            proto_bytes_field(&mut payload, 1, accounts);
            socket.write_all(&proto_frame(215, &payload)).await.unwrap();
        } else {
            socket.write_all(&response).await.unwrap();
        }
    }
    socket
}

// One market depth row: `side` 1 is the bid, 0 the ask
pub(crate) fn depth_frame(request_id: i32, side: u64, price: f64, size: &str) -> Vec<u8> {
    let mut row = Vec::new();
    proto_varint_field(&mut row, 1, 0);
    proto_varint_field(&mut row, 2, 0);
    proto_varint_field(&mut row, 3, side);
    proto_double_field(&mut row, 4, price);
    proto_bytes_field(&mut row, 5, size.as_bytes());
    let mut body = Vec::new();
    proto_varint_field(&mut body, 1, request_id as u64);
    proto_bytes_field(&mut body, 2, &row);
    proto_frame(212, &body)
}

// A TWS error or notice frame; `request_id` -1 for a notice of no request
pub(crate) fn error_frame(request_id: i32, code: i32, message: &str) -> Vec<u8> {
    let mut body = Vec::new();
    proto_varint_field(&mut body, 1, request_id as i64 as u64);
    proto_varint_field(&mut body, 3, code as u64);
    proto_bytes_field(&mut body, 4, message.as_bytes());
    proto_frame(204, &body)
}

// One row of an account ledger request for `account`, as its key, value, and currency
pub(crate) fn account_ledger_row(
    request_id: i32,
    account: &str,
    (key, value, currency): (&str, &str, &str),
) -> Vec<u8> {
    let mut row = Vec::new();
    proto_varint_field(&mut row, 1, request_id as u64);
    proto_bytes_field(&mut row, 2, account.as_bytes());
    proto_bytes_field(&mut row, 4, key.as_bytes());
    proto_bytes_field(&mut row, 5, value.as_bytes());
    proto_bytes_field(&mut row, 6, currency.as_bytes());
    proto_frame(273, &row)
}

// The rows of an account ledger request and its end marker
pub(crate) fn account_ledger_frames(
    request_id: i32,
    account: &str,
    rows: &[(&str, &str, &str)],
) -> Vec<Vec<u8>> {
    let mut frames: Vec<Vec<u8>> = rows
        .iter()
        .map(|&row| account_ledger_row(request_id, account, row))
        .collect();
    let mut end = Vec::new();
    proto_varint_field(&mut end, 1, request_id as u64);
    frames.push(proto_frame(274, &end));
    frames
}

// Answers the handshake, then sends `notice`, if any, at the first request and nothing else, as
// TWS does with requests sent during an internet outage
pub(crate) async fn serve_unanswering_venue(
    listener: tokio::net::TcpListener,
    done: tokio::sync::oneshot::Receiver<()>,
    notice: Option<Vec<u8>>,
) {
    use tokio::io::AsyncWriteExt;

    let mut socket = accept_fake_tws(&listener).await;
    let mut notice = notice;
    let mut done = done;

    loop {
        tokio::select! {
            _ = &mut done => return,
            frame = read_ib_frame(&mut socket) => {
                if frame.is_none() {
                    let _ = done.await;
                    return;
                }
                if let Some(notice) = notice.take() {
                    socket.write_all(&notice).await.unwrap();
                }
            }
        }
    }
}

/// A fake TWS that serves one test on a port of its own.
pub(crate) struct FakeTws<T> {
    pub(crate) address: std::net::SocketAddr,
    pub(crate) done: tokio::sync::oneshot::Sender<()>,
    pub(crate) server: tokio::task::JoinHandle<T>,
}

impl<T: Send + 'static> FakeTws<T> {
    /// Spawns `serve` on a new listener, with the signal `close` sends it.
    pub(crate) async fn start<F>(
        serve: impl FnOnce(tokio::net::TcpListener, tokio::sync::oneshot::Receiver<()>) -> F,
    ) -> Self
    where
        F: Future<Output = T> + Send + 'static,
    {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (done, done_rx) = tokio::sync::oneshot::channel();
        let server = tokio::spawn(serve(listener, done_rx)); // tokio-import-ok
        Self {
            address,
            done,
            server,
        }
    }

    /// Connects a client as `client_id`.
    pub(crate) async fn connect(&self, client_id: i32) -> std::sync::Arc<ibapi::Client> {
        let address = self.address.to_string();
        std::sync::Arc::new(ibapi::Client::connect(&address, client_id).await.unwrap())
    }

    /// Disconnects `client`, then closes.
    pub(crate) async fn close_after(self, client: &ibapi::Client) -> T {
        client.disconnect().await;
        self.close().await
    }

    /// Lets the server return, and returns what it returned.
    pub(crate) async fn close(self) -> T {
        self.done.send(()).unwrap();
        self.server.await.unwrap()
    }
}

/// The warnings and errors logged since a test installed this logger.
pub(crate) struct WarningCapture(pub(crate) std::sync::Mutex<Vec<String>>);

impl log::Log for WarningCapture {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            self.0.lock().unwrap().push(record.args().to_string());
        }
    }

    fn flush(&self) {}
}

pub(crate) static WARNINGS: WarningCapture = WarningCapture(std::sync::Mutex::new(Vec::new()));
