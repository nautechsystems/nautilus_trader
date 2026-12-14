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

//! Integration tests for `BetfairDataClient`.

use std::{net::SocketAddr, sync::Arc, time::Duration};

use nautilus_betfair::{
    common::consts::{BETFAIR_CLIENT_ID, BETFAIR_VENUE},
    config::BetfairDataClientConfig,
    data::BetfairDataClient,
    provider::NavigationFilter,
};
use nautilus_common::{
    clients::DataClient,
    config::ConfigError,
    live::runner::{replace_system_event_sender, set_data_event_sender},
    messages::{
        DataEvent,
        data::{
            SubscribeBookDeltas, SubscribeQuotes, SubscribeTrades, UnsubscribeQuotes,
            UnsubscribeTrades,
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::Data,
    enums::{BookType, MarketStatusAction, RecordFlag},
    identifiers::InstrumentId,
    types::Currency,
};
use rstest::rstest;
use serde_json::Value;
use ustr::Ustr;

use crate::common::*;

fn create_test_data_client(
    addr: SocketAddr,
    stream_port: u16,
) -> (
    BetfairDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    create_test_data_client_with_config(addr, stream_port, BetfairDataClientConfig::default())
}

fn create_test_data_client_with_config(
    addr: SocketAddr,
    stream_port: u16,
    config: BetfairDataClientConfig,
) -> (
    BetfairDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    set_data_event_sender(tx);

    let http_client = create_test_http_client(addr);
    let currency = Currency::GBP();

    let client = BetfairDataClient::new(
        *BETFAIR_CLIENT_ID,
        http_client,
        test_credential(),
        plain_stream_config(stream_port),
        config,
        NavigationFilter::default(),
        currency,
        None,
    )
    .unwrap();

    (client, rx)
}

const MARKET_ID: &str = "1.180294978";
const LIVE_MARKET_ID: &str = "1.176621195";
const RESUB_DELTA_MARKET_IDS: [&str; 3] = ["1.176621195", "1.167249195", "1.175776462"];

async fn connect_data_market_ready(client: &mut BetfairDataClient, market_ids: &[&str]) {
    client.connect().await.unwrap();

    for market_id in market_ids {
        let instrument_id = nautilus_betfair::common::parse::make_instrument_id(
            market_id,
            6_146_434,
            rust_decimal::Decimal::ZERO,
        );
        client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                instrument_id,
                BookType::L2_MBP,
                None,
                Some(*BETFAIR_VENUE),
                UUID4::new(),
                nautilus_core::UnixNanos::default(),
                None,
                false,
                None,
                None,
            ))
            .unwrap();
    }

    wait_until_async(|| async { client.is_connected() }, Duration::from_secs(2)).await;
    assert!(client.is_connected());
}

// Reads one subscription per market and answers the last with an image of every market, as each
// Betfair market subscription replaces the previous one
async fn accept_and_image(
    listener: &tokio::net::TcpListener,
    market_ids: &[&str],
) -> (
    tokio::io::BufReader<tokio::net::tcp::OwnedReadHalf>,
    tokio::net::tcp::OwnedWriteHalf,
    u64,
) {
    let (mut reader, mut write_half) = accept_and_auth(listener).await;
    let mut id = 0;

    for _ in market_ids {
        let subscription = read_subscription(&mut reader).await;
        assert_eq!(subscription["op"], "marketSubscription");
        id = subscription["id"].as_u64().unwrap();
    }

    write_image(&mut write_half, id, market_ids).await;
    (reader, write_half, id)
}

async fn read_subscription(
    reader: &mut tokio::io::BufReader<tokio::net::tcp::OwnedReadHalf>,
) -> Value {
    let mut line = String::new();
    tokio::io::AsyncBufReadExt::read_line(reader, &mut line)
        .await
        .unwrap();
    serde_json::from_str(line.trim()).unwrap()
}

async fn write_image(
    write_half: &mut tokio::net::tcp::OwnedWriteHalf,
    id: u64,
    market_ids: &[&str],
) {
    let changes: Vec<Value> = market_ids
        .iter()
        .map(|market_id| serde_json::json!({"id": market_id, "img": true}))
        .collect();
    let image = serde_json::json!({
        "op": "mcm",
        "id": id,
        "clk": "AAAA",
        "initialClk": "BBBB",
        "pt": 1000,
        "ct": "SUB_IMAGE",
        "mc": changes,
    });
    write_status(write_half, id).await;
    write_line(write_half, &image.to_string()).await;
}

async fn write_status(write_half: &mut tokio::net::tcp::OwnedWriteHalf, id: u64) {
    let status = serde_json::json!({
        "op": "status",
        "id": id,
        "statusCode": "SUCCESS",
        "connectionClosed": false,
    });
    write_line(write_half, &status.to_string()).await;
}

async fn write_line(write_half: &mut tokio::net::tcp::OwnedWriteHalf, line: &str) {
    tokio::io::AsyncWriteExt::write_all(write_half, format!("{}\r\n", line.trim()).as_bytes())
        .await
        .unwrap();
}

fn current_market_message(message: &str) -> String {
    market_message(message, 2)
}

fn market_message(message: &str, id: u64) -> String {
    let mut value: Value = serde_json::from_str(message).unwrap();
    value["id"] = Value::from(id);
    value.to_string()
}

fn without_id(mut subscription: Value) -> Value {
    subscription.as_object_mut().unwrap().remove("id");
    subscription
}

// Returns each book batch received within `timeout` as its instrument and whether it is a snapshot
async fn receive_books(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    count: usize,
    timeout: Duration,
) -> Vec<(InstrumentId, bool)> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut books = Vec::new();

    while books.len() < count {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::BookDeltas(deltas)))) => {
                let snapshot = deltas
                    .deltas
                    .iter()
                    .all(|delta| RecordFlag::F_SNAPSHOT.matches(delta.flags));
                books.push((deltas.instrument_id, snapshot));
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }

    books
}

fn live_runner(selection_id: u64) -> InstrumentId {
    nautilus_betfair::common::parse::make_instrument_id(
        LIVE_MARKET_ID,
        selection_id,
        rust_decimal::Decimal::ZERO,
    )
}

#[rstest]
#[case::single(1)]
#[case::batch(2)]
#[tokio::test]
async fn test_quote_and_trade_subscriptions_are_noops(
    #[case] count: usize,
    #[values(false, true)] trades: bool,
) {
    let (mut client, mut data_rx) = create_test_data_client("127.0.0.1:1".parse().unwrap(), 1);
    let ids = [
        InstrumentId::from("1-180294978-6146434-0.BETFAIR"),
        InstrumentId::from("1-180294978-6146435-0.BETFAIR"),
    ];

    let subscribe = SubscribeQuotes::new(
        &ids[..count],
        Some(*BETFAIR_CLIENT_ID),
        Some(*BETFAIR_VENUE),
        UUID4::new(),
        UnixNanos::from(11),
        None,
        None,
    );

    let unsubscribe = UnsubscribeQuotes::new(
        &ids[..count],
        Some(*BETFAIR_CLIENT_ID),
        Some(*BETFAIR_VENUE),
        UUID4::new(),
        UnixNanos::from(17),
        None,
        None,
    );

    if trades {
        let subscribe: SubscribeTrades =
            serde_json::from_value(serde_json::to_value(subscribe).unwrap()).unwrap();
        let unsubscribe: UnsubscribeTrades =
            serde_json::from_value(serde_json::to_value(unsubscribe).unwrap()).unwrap();
        client.subscribe_trades(subscribe).unwrap();
        client.unsubscribe_trades(&unsubscribe).unwrap();
    } else {
        client.subscribe_quotes(subscribe).unwrap();
        client.unsubscribe_quotes(&unsubscribe).unwrap();
    }

    assert!(!client.is_connected());
    assert!(matches!(
        data_rx.try_recv(),
        Err(tokio::sync::mpsc::error::TryRecvError::Empty)
    ));
}

#[rstest]
#[tokio::test]
async fn test_data_client_connect_disconnect() {
    let (addr, state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, _rx) = create_test_data_client(addr, stream_port);

    let (auth_done_tx, auth_done_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, write_half) = accept_and_auth(&listener).await;
        let _ = auth_done_tx.send(());
        let _ = server_done_rx.await;
        drop(write_half);
    });

    client.connect().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), auth_done_rx)
        .await
        .expect("stream authentication should complete")
        .expect("mock stream should remain available");
    wait_until_async(|| async { client.is_connected() }, Duration::from_secs(2)).await;
    assert!(client.is_connected());
    assert!(state.login_count.load(std::sync::atomic::Ordering::Relaxed) > 0);

    client.disconnect().await.unwrap();
    assert!(client.is_disconnected());

    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_publishes_socket_state_and_registers_reconnect() {
    const ENDPOINT: &str = "betfair-data-streams";

    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);

    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let registry = SocketReconnectRegistry::default();
    let (mut client, _rx) = registry.scope(|| create_test_data_client(addr, stream_port));
    let endpoint = Ustr::from(ENDPOINT);
    assert!(registry.handle(*BETFAIR_CLIENT_ID, endpoint).is_none());
    let (initial_tx, initial_rx) = tokio::sync::oneshot::channel();
    let (replacement_tx, replacement_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut initial_reader, _initial_write_half, auth) =
            accept_and_capture_auth(&listener).await;
        let mut subscription = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut initial_reader, &mut subscription)
            .await
            .unwrap();
        let _ = initial_tx.send((auth, subscription));

        let (mut replacement_reader, _replacement_write_half, auth) =
            tokio::time::timeout(Duration::from_secs(5), accept_and_capture_auth(&listener))
                .await
                .expect("controller reconnect must open a replacement data socket");
        let mut subscription = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut replacement_reader, &mut subscription)
            .await
            .unwrap();
        let _ = replacement_tx.send((auth, subscription));

        let _ = server_done_rx.await;
    });

    client.connect().await.unwrap();

    let connected = next_socket_state(&mut system_rx).await;
    assert_eq!(connected.client_id, *BETFAIR_CLIENT_ID);
    assert_eq!(connected.venue, Some(*BETFAIR_VENUE));
    assert_eq!(connected.endpoint, endpoint);
    assert_eq!(connected.state, SocketState::Connected);

    let instrument_id = nautilus_betfair::common::parse::make_instrument_id(
        "1.180294978",
        6_146_434,
        rust_decimal::Decimal::ZERO,
    );
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            instrument_id,
            BookType::L2_MBP,
            None,
            Some(*BETFAIR_VENUE),
            UUID4::new(),
            nautilus_core::UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();

    let (initial_auth, initial_subscription) = initial_rx.await.unwrap();
    let initial_auth: Value = serde_json::from_str(initial_auth.trim()).unwrap();
    let initial_subscription: Value = serde_json::from_str(initial_subscription.trim()).unwrap();
    assert_eq!(initial_auth["op"], "authentication");
    assert_eq!(initial_auth["session"], "SESSION_TOKEN");
    assert_eq!(initial_subscription["op"], "marketSubscription");

    let reconnect = registry
        .handle(*BETFAIR_CLIENT_ID, endpoint)
        .expect("active data socket must register reconnect control");
    assert_eq!(
        reconnect.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted,
    );
    assert_eq!(
        reconnect.request_reconnect(),
        SocketReconnectRequestOutcome::AlreadyReconnecting,
    );

    let lost = next_socket_state(&mut system_rx).await;
    assert_eq!(lost.client_id, *BETFAIR_CLIENT_ID);
    assert_eq!(lost.venue, Some(*BETFAIR_VENUE));
    assert_eq!(lost.endpoint, endpoint);
    assert_eq!(lost.state, SocketState::Disconnected);

    let recovered = next_socket_state(&mut system_rx).await;
    assert_eq!(recovered.client_id, *BETFAIR_CLIENT_ID);
    assert_eq!(recovered.venue, Some(*BETFAIR_VENUE));
    assert_eq!(recovered.endpoint, endpoint);
    assert_eq!(recovered.state, SocketState::Connected);

    let (replacement_auth, replacement_subscription) = replacement_rx.await.unwrap();
    let replacement_auth: Value = serde_json::from_str(replacement_auth.trim()).unwrap();
    let replacement_subscription: Value =
        serde_json::from_str(replacement_subscription.trim()).unwrap();
    assert_eq!(replacement_auth, initial_auth);
    assert_eq!(replacement_subscription, initial_subscription);

    client.disconnect().await.unwrap();
    assert!(registry.handle(*BETFAIR_CLIENT_ID, endpoint).is_none());
    assert_eq!(
        reconnect.request_reconnect(),
        SocketReconnectRequestOutcome::Closed,
    );

    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_stream_relogin_requests_one_follow_up_reconnect() {
    let (addr, state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, _rx) = create_test_data_client(addr, stream_port);
    let server_state = state.clone();
    let (verified_tx, verified_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (reader, write_half) = accept_and_auth(&listener).await;
        drop(reader);
        drop(write_half);

        let (socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("dropped data stream must reconnect")
            .unwrap();
        let (read_half, mut write_half) = socket.into_split();
        let mut reader = tokio::io::BufReader::new(read_half);
        let mut auth = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut auth)
            .await
            .unwrap();
        let auth_json: Value = serde_json::from_str(&auth).unwrap();
        assert_eq!(auth_json["session"], "SESSION_TOKEN");

        let mut login_response: Value =
            serde_json::from_str(&load_fixture("rest/login_success.json")).unwrap();
        login_response["token"] = Value::String("REFRESHED_SESSION_TOKEN".to_string());
        *server_state.login_response_override.lock() =
            Some(serde_json::to_string(&login_response).unwrap());
        *server_state.keep_alive_response_override.lock() =
            Some(load_fixture("rest/login_failure.json"));

        tokio::io::AsyncWriteExt::write_all(
            &mut write_half,
            b"{\"op\":\"connection\",\"connectionId\":\"replacement-1\"}\r\n",
        )
        .await
        .unwrap();

        let (socket, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("full re-login must request a replacement data stream")
            .unwrap();
        let (read_half, mut final_write_half) = socket.into_split();
        let mut final_reader = tokio::io::BufReader::new(read_half);
        let mut final_auth = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut final_reader, &mut final_auth)
            .await
            .unwrap();
        let final_auth_json: Value = serde_json::from_str(&final_auth).unwrap();
        assert_eq!(final_auth_json["session"], "REFRESHED_SESSION_TOKEN");

        *server_state.keep_alive_response_override.lock() = None;
        tokio::io::AsyncWriteExt::write_all(
            &mut final_write_half,
            b"{\"op\":\"connection\",\"connectionId\":\"replacement-2\"}\r\n",
        )
        .await
        .unwrap();

        wait_until_async(
            || {
                let state = server_state.clone();
                async move {
                    state
                        .keep_alive_count
                        .load(std::sync::atomic::Ordering::Relaxed)
                        >= 2
                }
            },
            Duration::from_secs(5),
        )
        .await;

        assert!(
            tokio::time::timeout(Duration::from_millis(300), listener.accept())
                .await
                .is_err(),
            "the successful post-reconnect keep-alive must not request another reconnect"
        );

        let _ = verified_tx.send(());
        let _ = server_done_rx.await;
    });

    client.connect().await.unwrap();
    verified_rx.await.unwrap();

    assert_eq!(
        state.login_count.load(std::sync::atomic::Ordering::Relaxed),
        2,
        "stream recovery must perform exactly one full re-login"
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_emits_instruments_on_connect() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, write_half) = accept_and_auth(&listener).await;
        let _ = server_done_rx.await;
        drop(write_half);
    });

    client.connect().await.unwrap();

    let mut instrument_count = 0;

    while let Ok(event) = rx.try_recv() {
        if matches!(event, DataEvent::Data(Data::Instrument(_))) {
            instrument_count += 1;
        }
    }

    assert!(
        instrument_count > 0,
        "Expected at least one Instrument event after connect, found 0"
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_sends_market_subscription() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, _rx) = create_test_data_client(addr, stream_port);

    let sub_received = Arc::new(tokio::sync::Mutex::new(String::new()));
    let sub_received2 = Arc::clone(&sub_received);

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut reader, write_half) = accept_and_auth(&listener).await;

        // Capture the marketSubscription sent after the initial auth handshake
        let mut line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line)
            .await
            .unwrap();

        *sub_received2.lock().await = line.trim().to_string();

        let _ = server_done_rx.await;
        drop(write_half);
    });

    client.connect().await.unwrap();

    let instrument_id = nautilus_betfair::common::parse::make_instrument_id(
        "1.180294978",
        6_146_434,
        rust_decimal::Decimal::ZERO,
    );

    let cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        None,
        Some(*BETFAIR_VENUE),
        UUID4::new(),
        nautilus_core::UnixNanos::default(),
        None,
        false,
        None,
        None,
    );
    client.subscribe_book_deltas(cmd).unwrap();

    wait_until_async(
        || {
            let s = Arc::clone(&sub_received);
            async move { !s.lock().await.is_empty() }
        },
        Duration::from_secs(5),
    )
    .await;

    let msg = sub_received.lock().await;
    let json: Value = serde_json::from_str(&msg).unwrap();
    assert_eq!(json["op"], "marketSubscription");

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_deduplicates_same_market_subscription() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, _rx) = create_test_data_client(addr, stream_port);
    let (observation_tx, observation_rx) = tokio::sync::oneshot::channel();
    let (teardown_tx, teardown_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut reader, write_half) = accept_and_auth(&listener).await;

        let mut first_line = String::new();
        tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut first_line)
            .await
            .unwrap();

        let mut second_line = String::new();
        let second_result = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut second_line),
        )
        .await;

        let observation = (
            first_line.trim().to_string(),
            matches!(second_result, Ok(Ok(bytes)) if bytes > 0),
        );
        let _ = observation_tx.send(observation);
        let _ = teardown_rx.await;
        drop(write_half);
    });

    client.connect().await.unwrap();

    let first_instrument_id = nautilus_betfair::common::parse::make_instrument_id(
        "1.180294978",
        6_146_434,
        rust_decimal::Decimal::ZERO,
    );
    let second_instrument_id = nautilus_betfair::common::parse::make_instrument_id(
        "1.180294978",
        40_273_293,
        rust_decimal::Decimal::ZERO,
    );

    let first_cmd = SubscribeBookDeltas::new(
        first_instrument_id,
        BookType::L2_MBP,
        None,
        Some(*BETFAIR_VENUE),
        UUID4::new(),
        nautilus_core::UnixNanos::default(),
        None,
        false,
        None,
        None,
    );
    let second_cmd = SubscribeBookDeltas::new(
        second_instrument_id,
        BookType::L2_MBP,
        None,
        Some(*BETFAIR_VENUE),
        UUID4::new(),
        nautilus_core::UnixNanos::default(),
        None,
        false,
        None,
        None,
    );

    client.subscribe_book_deltas(first_cmd).unwrap();
    client.subscribe_book_deltas(second_cmd).unwrap();

    let (first_msg, saw_second_message) = observation_rx.await.unwrap();
    client.disconnect().await.unwrap();
    let _ = teardown_tx.send(());
    server.await.unwrap();

    let json: Value = serde_json::from_str(&first_msg).unwrap();
    assert_eq!(json["op"], "marketSubscription");
    assert!(
        !saw_second_message,
        "Expected only one subscription for the same market"
    );
}

#[rstest]
#[tokio::test]
async fn test_mcm_handler_emits_book_deltas() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    let mcm_fixture = load_fixture("stream/mcm_UPDATE.json");

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, mut write_half, id) = accept_and_image(&listener, &["1.180727728"]).await;

        // Allow subscribe to complete before sending data
        tokio::time::sleep(Duration::from_millis(200)).await;

        write_line(&mut write_half, &market_message(&mcm_fixture, id)).await;

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &["1.180727728"]).await;

    while rx.try_recv().is_ok() {}

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timeout waiting for MCM event")
        .expect("channel closed");

    assert!(
        matches!(event, DataEvent::Data(Data::BookDeltas(_))),
        "Expected Deltas event from MCM, found: {event:?}"
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_mcm_handler_emits_trades() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    let mcm_fixture = current_market_message(&load_fixture("stream/mcm_UPDATE_tv.json"));

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, mut write_half) = accept_and_activate(&listener).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        tokio::io::AsyncWriteExt::write_all(
            &mut write_half,
            format!("{}\r\n", mcm_fixture.trim()).as_bytes(),
        )
        .await
        .unwrap();

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &[MARKET_ID]).await;

    while rx.try_recv().is_ok() {}

    let mut found_trade = false;

    for _ in 0..10 {
        match tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::Trade(_)))) => {
                found_trade = true;
                break;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }

    assert!(found_trade, "Expected Trade event from MCM with trd field");

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_handles_heartbeat_gracefully() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    let heartbeat_fixture = current_market_message(&load_fixture("stream/mcm_HEARTBEAT.json"));

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, mut write_half) = accept_and_activate(&listener).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        tokio::io::AsyncWriteExt::write_all(
            &mut write_half,
            format!("{}\r\n", heartbeat_fixture.trim()).as_bytes(),
        )
        .await
        .unwrap();

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &[MARKET_ID]).await;

    while rx.try_recv().is_ok() {}

    // Heartbeats should not produce data events
    let result = tokio::time::timeout(Duration::from_millis(500), rx.recv()).await;
    assert!(
        result.is_err(),
        "Expected no data events after heartbeat, found: {result:?}"
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_emits_instrument_before_status_on_market_definition() {
    // A single market-definition message must emit the `Instrument` event before
    // any `InstrumentStatus` so downstream consumers (e.g. the DataEngine)
    // cache the instrument before the status event references it. The status
    // action must match the fixture's market-level state (SUSPENDED → Pause,
    // with all-ACTIVE runners so the runner-level override does not fire).
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    let md_fixture = current_market_message(&load_fixture("stream/mcm_UPDATE_md.json"));

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, mut write_half) = accept_and_activate(&listener).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        tokio::io::AsyncWriteExt::write_all(
            &mut write_half,
            format!("{}\r\n", md_fixture.trim()).as_bytes(),
        )
        .await
        .unwrap();

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &[MARKET_ID]).await;

    while rx.try_recv().is_ok() {}

    let mut instrument_arrival: Option<usize> = None;
    let mut status_arrival: Option<usize> = None;
    let mut status_action: Option<MarketStatusAction> = None;
    let mut seen = 0;

    for _ in 0..30 {
        match tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::Instrument(_)))) => {
                if instrument_arrival.is_none() {
                    instrument_arrival = Some(seen);
                }
                seen += 1;
            }
            Ok(Some(DataEvent::Data(Data::InstrumentStatus(event)))) => {
                if status_arrival.is_none() {
                    status_arrival = Some(seen);
                    status_action = Some(event.action);
                }
                seen += 1;
            }
            Ok(Some(_)) => {
                seen += 1;
            }
            _ => break,
        }

        if instrument_arrival.is_some() && status_arrival.is_some() {
            break;
        }
    }

    let instr_idx = instrument_arrival.expect("expected an Instrument event");
    let status_idx = status_arrival.expect("expected an InstrumentStatus event");

    assert!(
        instr_idx < status_idx,
        "Instrument (arrival {instr_idx}) must precede InstrumentStatus (arrival {status_idx})"
    );
    assert_eq!(
        status_action,
        Some(MarketStatusAction::Pause),
        "SUSPENDED market must map to Pause status action"
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_handles_sub_image_snapshot() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    let sub_image_fixture = load_fixture("stream/mcm_SUB_IMAGE.json");

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, mut write_half, id) = accept_and_image(&listener, &["1.180737206"]).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        write_line(&mut write_half, &market_message(&sub_image_fixture, id)).await;

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &["1.180737206"]).await;

    while rx.try_recv().is_ok() {}

    let mut found_deltas = false;
    let mut found_instrument = false;

    for _ in 0..30 {
        match tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::BookDeltas(_)))) => {
                found_deltas = true;

                if found_instrument {
                    break;
                }
            }
            Ok(Some(DataEvent::Data(Data::Instrument(_)))) => {
                found_instrument = true;

                if found_deltas {
                    break;
                }
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }

    assert!(
        found_deltas,
        "Expected Deltas events from SUB_IMAGE snapshot"
    );
    assert!(
        found_instrument,
        "Expected Instrument events from SUB_IMAGE market definition"
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

/// `RESUB_DELTA` MCMs arrive when the venue replays buffered changes after a
/// reconnect. They must reach the parser and surface as Deltas events for the
/// affected markets, not be silently dropped.
#[rstest]
#[tokio::test]
async fn test_data_client_handles_resub_delta_emits_deltas() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    let resub_fixture = load_fixture("stream/mcm_RESUB_DELTA.json");

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, mut write_half, id) =
            accept_and_image(&listener, &RESUB_DELTA_MARKET_IDS).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        write_line(&mut write_half, &market_message(&resub_fixture, id)).await;

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &RESUB_DELTA_MARKET_IDS).await;

    while rx.try_recv().is_ok() {}

    // The fixture replays 3 markets, each with 3 runners (9 runner-deltas total).
    // Tracking distinct market ids (rather than a raw delta count) catches
    // regressions that drop entire markets while still emitting a few deltas.
    let expected_markets: std::collections::HashSet<&str> =
        RESUB_DELTA_MARKET_IDS.into_iter().collect();
    let mut markets_seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let mut delta_count = 0_usize;

    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::BookDeltas(d)))) => {
                delta_count += 1;
                let symbol = d.instrument_id.symbol.as_str();

                if let Some((market, _)) = symbol.split_once('-') {
                    markets_seen.insert(market.to_string());
                }

                if markets_seen.len() >= expected_markets.len() {
                    break;
                }
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }

    let seen_str: std::collections::HashSet<&str> =
        markets_seen.iter().map(String::as_str).collect();
    assert!(
        expected_markets.is_subset(&seen_str),
        "RESUB_DELTA replay must emit deltas for every market in the fixture, \
         expected {expected_markets:?}, was {markets_seen:?} (delta_count={delta_count})",
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

/// Live race-style MCMs reach the parser and emit one Deltas event per runner
/// in `rc`. Both the snapshot (`img: true`) and the delta update flavors must
/// behave the same way; the difference is only the snapshot flag, not the
/// dispatch path.
#[rstest]
#[case::image("stream/mcm_live_IMAGE.json", 2)]
#[case::update("stream/mcm_live_UPDATE.json", 1)]
#[tokio::test]
async fn test_data_client_handles_live_race_message_emits_deltas(
    #[case] fixture_path: &str,
    #[case] expected_min_deltas: usize,
) {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    let fixture = load_fixture(fixture_path);

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, mut write_half, id) = accept_and_image(&listener, &["1.176621195"]).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        write_line(&mut write_half, &market_message(&fixture, id)).await;

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &["1.176621195"]).await;

    while rx.try_recv().is_ok() {}

    let mut delta_count = 0;

    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::BookDeltas(_)))) => {
                delta_count += 1;
                if delta_count >= expected_min_deltas {
                    break;
                }
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }

    assert!(
        delta_count >= expected_min_deltas,
        "Expected >= {expected_min_deltas} Deltas events from {fixture_path}, was {delta_count}",
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

/// A BSP-settled MCM (`marketDefinition.status = CLOSED`, `bspReconciled =
/// true`) marks the market as finalized. Each runner must emit an
/// `InstrumentStatus` with `Close` action so strategies can wind down promptly.
#[rstest]
#[tokio::test]
async fn test_data_client_handles_bsp_settled_emits_close_status() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    let settled_fixture = current_market_message(&load_fixture("stream/mcm_BSP_settled.json"));

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, mut write_half) = accept_and_activate(&listener).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        tokio::io::AsyncWriteExt::write_all(
            &mut write_half,
            format!("{}\r\n", settled_fixture.trim()).as_bytes(),
        )
        .await
        .unwrap();

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &[MARKET_ID]).await;

    while rx.try_recv().is_ok() {}

    let mut close_status_seen = false;

    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::InstrumentStatus(event))))
                if event.action == MarketStatusAction::Close =>
            {
                close_status_seen = true;
                break;
            }
            Ok(Some(_)) => {}
            _ => break,
        }
    }

    assert!(
        close_status_seen,
        "BSP-settled MCM (CLOSED) must emit InstrumentStatus(Close)"
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

/// A BSP `SUB_IMAGE` frame carries both a market definition and runner-change
/// snapshots, so a single message must emit Instrument events ahead of the
/// Deltas events derived from `rc`.
#[rstest]
#[tokio::test]
async fn test_data_client_handles_bsp_sub_image_emits_instrument_and_deltas() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    // mcm_BSP.json is a 2-frame array; only frame[0] carries the market def
    // and the snapshot data we need to assert on.
    let bsp_body = load_fixture("stream/mcm_BSP.json");
    let bsp_value: Value = serde_json::from_str(&bsp_body).unwrap();
    let first_frame = bsp_value
        .as_array()
        .and_then(|arr| arr.first())
        .expect("expected at least one BSP frame")
        .to_string();

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, mut write_half, id) = accept_and_image(&listener, &["1.185781465"]).await;

        tokio::time::sleep(Duration::from_millis(200)).await;

        write_line(&mut write_half, &market_message(&first_frame, id)).await;

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &["1.185781465"]).await;

    while rx.try_recv().is_ok() {}

    let mut instrument_seen = false;
    let mut deltas_seen = false;
    let mut instrument_idx: Option<usize> = None;
    let mut deltas_idx: Option<usize> = None;
    let mut idx = 0;

    for _ in 0..40 {
        match tokio::time::timeout(Duration::from_secs(3), rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::Instrument(_)))) => {
                if !instrument_seen {
                    instrument_seen = true;
                    instrument_idx = Some(idx);
                }
                idx += 1;
            }
            Ok(Some(DataEvent::Data(Data::BookDeltas(_)))) => {
                if !deltas_seen {
                    deltas_seen = true;
                    deltas_idx = Some(idx);
                }
                idx += 1;
            }
            Ok(Some(_)) => {
                idx += 1;
            }
            _ => break,
        }

        if instrument_seen && deltas_seen {
            break;
        }
    }

    assert!(instrument_seen, "BSP SUB_IMAGE must emit Instrument events");
    assert!(deltas_seen, "BSP SUB_IMAGE must emit Deltas events");

    let instr = instrument_idx.unwrap();
    let deltas = deltas_idx.unwrap();
    assert!(
        instr <= deltas,
        "Instrument (idx {instr}) must be emitted no later than Deltas (idx {deltas}) so downstream caches see the instrument first",
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

/// `disconnect()` on a never-connected client is a no-op rather than an
/// error so caller cleanup paths can be unconditional.
#[rstest]
#[tokio::test]
async fn test_data_client_disconnect_when_never_connected_is_noop() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, _listener) = start_mock_stream().await;
    let (mut client, _rx) = create_test_data_client(addr, stream_port);

    assert!(client.is_disconnected());
    client.disconnect().await.unwrap();
    assert!(client.is_disconnected());
}

/// A second `connect()` on a live data client must short-circuit: no extra
/// login, no second instrument-provider load, no second stream socket.
/// Without the data-client-level guard a strategy that re-issues `connect()`
/// (eg. via a reconciliation hook) would re-flood the bus with Instrument
/// events and open a second stream socket, even though the HTTP client is
/// itself idempotent and the login count would still read 1.
#[rstest]
#[tokio::test]
async fn test_data_client_connect_is_idempotent() {
    let (addr, state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);

    // Track every accept on the mock stream socket. A non-idempotent data
    // client would open a second connection on the second connect() call.
    let stream_accepts = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let stream_accepts_server = Arc::clone(&stream_accepts);

    let (server_done_tx, mut server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        loop {
            tokio::select! {
                accepted = listener.accept() => {
                    let Ok((socket, _)) = accepted else { break };
                    // Count immediately, before any handshake.
                    stream_accepts_server
                        .fetch_add(1, std::sync::atomic::Ordering::Relaxed);

                    // Hand off the socket to a per-connection task that drives
                    // the auth handshake and then drains until EOF, so the
                    // accept loop is free to observe a second connect().
                    tokio::spawn(async move {
                        let (read_half, mut write_half) = socket.into_split();
                        let mut reader = tokio::io::BufReader::new(read_half);

                        let _ = tokio::io::AsyncWriteExt::write_all(
                            &mut write_half,
                            b"{\"op\":\"connection\",\"connectionId\":\"idempotent\"}\r\n",
                        )
                        .await;

                        let mut auth = String::new();
                        let _ =
                            tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut auth).await;

                        loop {
                            let mut buf = String::new();
                            match tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut buf).await
                            {
                                Ok(0) | Err(_) => break,
                                Ok(_) => {}
                            }
                        }
                    });
                }
                _ = &mut server_done_rx => break,
            }
        }
    });

    client.connect().await.unwrap();
    let after_first_login = state.login_count.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(after_first_login, 1, "first connect must login");

    // Drain instrument events emitted during connect-time provider load so
    // the second connect's behavior is observable in isolation.
    let mut first_instruments = 0_usize;

    while let Ok(event) = rx.try_recv() {
        if matches!(event, DataEvent::Data(Data::Instrument(_))) {
            first_instruments += 1;
        }
    }
    assert!(
        first_instruments > 0,
        "first connect must emit instrument events"
    );

    // The accept task records the count in a parallel future; poll until it
    // catches up rather than racing on a fixed delay.
    wait_until_async(
        || {
            let s = Arc::clone(&stream_accepts);
            async move { s.load(std::sync::atomic::Ordering::Relaxed) >= 1 }
        },
        Duration::from_secs(2),
    )
    .await;

    let stream_accepts_after_first = stream_accepts.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        stream_accepts_after_first, 1,
        "first connect must open one stream socket"
    );

    client.connect().await.unwrap();

    // Allow any erroneous second-connect plumbing time to land.
    tokio::time::sleep(Duration::from_millis(200)).await;

    let after_second_login = state.login_count.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        after_second_login, 1,
        "second connect on a live client must short-circuit (no extra login)",
    );

    let stream_accepts_after_second = stream_accepts.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(
        stream_accepts_after_second, 1,
        "second connect must not open a second stream socket",
    );

    let mut second_instruments = 0_usize;

    while let Ok(event) = rx.try_recv() {
        if matches!(event, DataEvent::Data(Data::Instrument(_))) {
            second_instruments += 1;
        }
    }
    assert_eq!(
        second_instruments, 0,
        "second connect must not re-flood the bus with instrument events"
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_reset_clears_state() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, _rx) = create_test_data_client(addr, stream_port);

    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (_reader, write_half) = accept_and_auth(&listener).await;
        let _ = server_done_rx.await;
        drop(write_half);
    });

    client.connect().await.unwrap();
    wait_until_async(|| async { client.is_connected() }, Duration::from_secs(2)).await;
    assert!(client.is_connected());

    client.reset().unwrap();
    assert!(client.is_disconnected());

    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_recovers_book_after_change_before_image() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);
    let image = load_fixture("stream/mcm_live_IMAGE.json");
    let update = load_fixture("stream/mcm_live_UPDATE.json");
    let (subscriptions_tx, subscriptions_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut reader, mut write_half) = accept_and_auth(&listener).await;
        let first = read_subscription(&mut reader).await;
        let first_id = first["id"].as_u64().unwrap();
        write_image(&mut write_half, first_id, &[]).await;
        write_line(&mut write_half, &market_message(&update, first_id)).await;

        let second = read_subscription(&mut reader).await;
        let second_id = second["id"].as_u64().unwrap();
        write_status(&mut write_half, second_id).await;
        write_line(&mut write_half, &market_message(&image, second_id)).await;
        write_line(&mut write_half, &market_message(&update, second_id)).await;
        let _ = subscriptions_tx.send((first, second));

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &[LIVE_MARKET_ID]).await;
    let books = receive_books(&mut rx, 3, Duration::from_secs(5)).await;
    let (first, second) = subscriptions_rx.await.unwrap();

    assert_eq!(
        books,
        vec![
            (live_runner(42_153), true),
            (live_runner(39_978), true),
            (live_runner(42_153), false),
        ],
    );
    assert_eq!(second["id"], first["id"].as_u64().unwrap() + 1);
    assert_eq!(second.get("clk"), None);
    assert_eq!(second.get("initialClk"), None);
    assert_eq!(without_id(second), without_id(first));

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_resubscribes_when_initial_image_missing() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;

    let config = BetfairDataClientConfig {
        book_snapshot_timeout_secs: 1,
        ..Default::default()
    };

    let (mut client, mut rx) = create_test_data_client_with_config(addr, stream_port, config);
    let image = load_fixture("stream/mcm_live_IMAGE.json");
    let (subscriptions_tx, subscriptions_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut reader, mut write_half) = accept_and_auth(&listener).await;
        let first = read_subscription(&mut reader).await;
        let first_id = first["id"].as_u64().unwrap();
        write_image(&mut write_half, first_id, &[]).await;
        let imaged = tokio::time::Instant::now();

        let second = read_subscription(&mut reader).await;
        let waited = imaged.elapsed();
        let second_id = second["id"].as_u64().unwrap();
        write_status(&mut write_half, second_id).await;
        write_line(&mut write_half, &market_message(&image, second_id)).await;
        let _ = subscriptions_tx.send((first, second, waited));

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &[LIVE_MARKET_ID]).await;
    let books = receive_books(&mut rx, 2, Duration::from_secs(5)).await;
    let (first, second, waited) = subscriptions_rx.await.unwrap();

    assert_eq!(
        books,
        vec![(live_runner(42_153), true), (live_runner(39_978), true)],
    );
    assert!(
        waited >= Duration::from_millis(500),
        "recovery must wait for the image deadline, waited {waited:?}",
    );
    assert_eq!(second["id"], first["id"].as_u64().unwrap() + 1);
    assert_eq!(without_id(second), without_id(first));

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_recovery_joins_pending_image() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);
    let image = load_fixture("stream/mcm_live_IMAGE.json");
    let update = load_fixture("stream/mcm_live_UPDATE.json");
    let (extra_tx, extra_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut reader, mut write_half) = accept_and_auth(&listener).await;
        let subscription = read_subscription(&mut reader).await;
        let id = subscription["id"].as_u64().unwrap();

        // The change precedes the image this subscription requested
        tokio::time::sleep(Duration::from_millis(100)).await;
        write_line(&mut write_half, &market_message(&update, id)).await;

        let mut line = String::new();
        let before_image = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line),
        )
        .await;

        write_status(&mut write_half, id).await;
        write_line(&mut write_half, &market_message(&image, id)).await;
        write_line(&mut write_half, &market_message(&update, id)).await;

        let after_image = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line),
        )
        .await;
        let _ = extra_tx.send((before_image.is_ok(), after_image.is_ok(), line));

        let _ = server_done_rx.await;
        drop(write_half);
    });

    client.connect().await.unwrap();
    client
        .subscribe_book_deltas(SubscribeBookDeltas::new(
            live_runner(42_153),
            BookType::L2_MBP,
            None,
            Some(*BETFAIR_VENUE),
            UUID4::new(),
            nautilus_core::UnixNanos::default(),
            None,
            false,
            None,
            None,
        ))
        .unwrap();
    let books = receive_books(&mut rx, 3, Duration::from_secs(5)).await;
    let (extra_before_image, extra_after_image, line) = extra_rx.await.unwrap();

    assert_eq!(
        books,
        vec![
            (live_runner(42_153), true),
            (live_runner(39_978), true),
            (live_runner(42_153), false),
        ],
    );
    assert!(!extra_before_image, "recovery wrote a subscription: {line}");
    assert!(!extra_after_image, "recovery wrote a subscription: {line}");

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_reconnect_resumes_synced_book_from_clock() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);
    let image = load_fixture("stream/mcm_live_IMAGE.json");
    let update = load_fixture("stream/mcm_live_UPDATE.json");
    let (imaged_tx, imaged_rx) = tokio::sync::oneshot::channel();
    let (replayed_tx, replayed_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut reader, mut write_half) = accept_and_auth(&listener).await;
        let subscription = read_subscription(&mut reader).await;
        let id = subscription["id"].as_u64().unwrap();
        write_status(&mut write_half, id).await;
        write_line(&mut write_half, &market_message(&image, id)).await;
        imaged_rx.await.unwrap();
        drop(reader);
        drop(write_half);

        let (mut reader, mut write_half) =
            tokio::time::timeout(Duration::from_secs(5), accept_and_auth(&listener))
                .await
                .expect("data stream must reconnect");
        let replayed = read_subscription(&mut reader).await;
        let mut resumed: Value = serde_json::from_str(&market_message(&update, id)).unwrap();
        resumed["ct"] = Value::from("RESUB_DELTA");
        write_status(&mut write_half, id).await;
        write_line(&mut write_half, &resumed.to_string()).await;

        let mut line = String::new();
        let extra = tokio::time::timeout(
            Duration::from_millis(500),
            tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line),
        )
        .await;
        let _ = replayed_tx.send((subscription, replayed, extra.is_ok(), line));

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &[LIVE_MARKET_ID]).await;
    let imaged = receive_books(&mut rx, 2, Duration::from_secs(5)).await;
    imaged_tx.send(()).unwrap();
    let resumed = receive_books(&mut rx, 1, Duration::from_secs(5)).await;
    let (subscription, replayed, extra, line) = replayed_rx.await.unwrap();

    assert_eq!(
        imaged,
        vec![(live_runner(42_153), true), (live_runner(39_978), true)],
    );
    assert_eq!(resumed, vec![(live_runner(42_153), false)]);
    assert_eq!(replayed["id"], subscription["id"]);
    assert_eq!(replayed["clk"], "AAAAAAAA");
    assert_eq!(replayed["initialClk"], "kxzLoPfJC6IcrbfQ1AuWHLCOxcsL");
    assert!(!extra, "reconnect must not request another image: {line}");

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_recovers_book_after_unparsable_runner_change() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);
    let image = load_fixture("stream/mcm_live_IMAGE.json");
    let update = load_fixture("stream/mcm_live_UPDATE.json");

    // A valid change for one runner precedes a negative size the adapter cannot parse
    let mut unparsable: Value = serde_json::from_str(&update).unwrap();
    unparsable["mc"][0]["rc"][0]["atl"][0][1] = Value::from(-1);
    let runners = unparsable["mc"][0]["rc"].as_array_mut().unwrap();
    runners.insert(0, serde_json::json!({"id": 39_978, "atb": [[1.7, 10.0]]}));
    let unparsable = unparsable.to_string();

    let (subscriptions_tx, subscriptions_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut reader, mut write_half) = accept_and_auth(&listener).await;
        let first = read_subscription(&mut reader).await;
        let first_id = first["id"].as_u64().unwrap();
        write_status(&mut write_half, first_id).await;
        write_line(&mut write_half, &market_message(&image, first_id)).await;
        write_line(&mut write_half, &market_message(&unparsable, first_id)).await;

        let second = tokio::time::timeout(Duration::from_secs(5), read_subscription(&mut reader))
            .await
            .expect("an unparsable runner change requests a fresh image");
        let second_id = second["id"].as_u64().unwrap();
        write_status(&mut write_half, second_id).await;
        write_line(&mut write_half, &market_message(&image, second_id)).await;
        write_line(&mut write_half, &market_message(&update, second_id)).await;
        let _ = subscriptions_tx.send((first, second));

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &[LIVE_MARKET_ID]).await;
    let books = receive_books(&mut rx, 5, Duration::from_secs(5)).await;
    let (first, second) = subscriptions_rx.await.unwrap();

    assert_eq!(
        books,
        vec![
            (live_runner(42_153), true),
            (live_runner(39_978), true),
            (live_runner(42_153), true),
            (live_runner(39_978), true),
            (live_runner(42_153), false),
        ],
    );
    assert_eq!(second["id"], first["id"].as_u64().unwrap() + 1);
    assert_eq!(without_id(second), without_id(first));

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscription_writes_keep_every_subscribed_market(
    #[values(1, RESUB_DELTA_MARKET_IDS.len())] chunk_size: usize,
) {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, _rx) = create_test_data_client(addr, stream_port);
    let (subscriptions_tx, subscriptions_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut reader, write_half) = accept_and_auth(&listener).await;
        let mut subscriptions = Vec::new();

        for _ in RESUB_DELTA_MARKET_IDS {
            subscriptions.push(read_subscription(&mut reader).await);
        }

        let _ = subscriptions_tx.send(subscriptions);

        let _ = server_done_rx.await;
        drop(write_half);
    });

    client.connect().await.unwrap();

    let ids: Vec<_> = RESUB_DELTA_MARKET_IDS
        .iter()
        .map(|market_id| {
            nautilus_betfair::common::parse::make_instrument_id(
                market_id,
                6_146_434,
                rust_decimal::Decimal::ZERO,
            )
        })
        .collect();

    for ids in ids.chunks(chunk_size) {
        client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                ids,
                BookType::L2_MBP,
                None,
                Some(*BETFAIR_VENUE),
                UUID4::new(),
                nautilus_core::UnixNanos::default(),
                None,
                false,
                None,
                None,
            ))
            .unwrap();
    }

    let subscriptions = subscriptions_rx.await.unwrap();

    let markets = subscriptions
        .iter()
        .map(|subscription| {
            let mut markets: Vec<String> =
                serde_json::from_value(subscription["marketFilter"]["marketIds"].clone()).unwrap();
            markets.sort();
            markets
        })
        .collect::<Vec<_>>();

    let expected = (1..=RESUB_DELTA_MARKET_IDS.len())
        .map(|count| {
            let mut markets = RESUB_DELTA_MARKET_IDS[..count]
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>();
            markets.sort();
            markets
        })
        .collect::<Vec<_>>();

    assert_eq!(markets, expected);

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_unparsable_recovery_image_fails_its_recovery() {
    let (addr, _state) = start_mock_http().await;
    let (stream_port, listener) = start_mock_stream().await;
    let (mut client, mut rx) = create_test_data_client(addr, stream_port);
    let image = load_fixture("stream/mcm_live_IMAGE.json");
    let update = load_fixture("stream/mcm_live_UPDATE.json");

    let mut unparsable_update: Value = serde_json::from_str(&update).unwrap();
    unparsable_update["mc"][0]["rc"][0]["atl"][0][1] = Value::from(-1);
    let unparsable_update = unparsable_update.to_string();

    // The first runner parses, so an image accepted before parsing would emit its snapshot
    let mut unparsable_image: Value = serde_json::from_str(&image).unwrap();
    unparsable_image["mc"][0]["rc"][1]["atb"][0][1] = Value::from(-1);
    let unparsable_image = unparsable_image.to_string();

    let (extra_tx, extra_rx) = tokio::sync::oneshot::channel();
    let (server_done_tx, server_done_rx) = tokio::sync::oneshot::channel();

    let server = tokio::spawn(async move {
        let (mut reader, mut write_half) = accept_and_auth(&listener).await;
        let first = read_subscription(&mut reader).await;
        let first_id = first["id"].as_u64().unwrap();
        write_status(&mut write_half, first_id).await;
        write_line(&mut write_half, &market_message(&image, first_id)).await;
        write_line(
            &mut write_half,
            &market_message(&unparsable_update, first_id),
        )
        .await;

        let second = tokio::time::timeout(Duration::from_secs(5), read_subscription(&mut reader))
            .await
            .expect("an unparsable update requests a fresh image");
        let second_id = second["id"].as_u64().unwrap();
        write_status(&mut write_half, second_id).await;
        write_line(
            &mut write_half,
            &market_message(&unparsable_image, second_id),
        )
        .await;

        let mut line = String::new();
        let extra = tokio::time::timeout(
            Duration::from_secs(2),
            tokio::io::AsyncBufReadExt::read_line(&mut reader, &mut line),
        )
        .await;
        let _ = extra_tx.send((extra.is_ok(), line));

        let _ = server_done_rx.await;
        drop(write_half);
    });

    connect_data_market_ready(&mut client, &[LIVE_MARKET_ID]).await;
    let (extra, line) = extra_rx.await.unwrap();
    let books = receive_books(&mut rx, 3, Duration::from_millis(500)).await;

    assert_eq!(
        books,
        vec![(live_runner(42_153), true), (live_runner(39_978), true)],
    );
    assert!(
        !extra,
        "an unparsable image restarted recovery with a fresh budget: {line}"
    );

    client.disconnect().await.unwrap();
    let _ = server_done_tx.send(());
    server.await.unwrap();
}

#[rstest]
#[case::client(false)]
#[case::stream(true)]
fn test_constructor_rejects_invalid_config(#[case] stream: bool) {
    let mut config = BetfairDataClientConfig {
        market_ids: Some(vec!["1.1".to_string(), "1.1".to_string()]),
        ..Default::default()
    };

    let mut stream_config = plain_stream_config(1);

    if stream {
        config.market_ids = None;
        stream_config.heartbeat_secs = Some(0);
    }

    let http_client = create_test_http_client("127.0.0.1:1".parse().unwrap());
    let error = BetfairDataClient::new(
        *BETFAIR_CLIENT_ID,
        http_client,
        test_credential(),
        stream_config,
        config,
        NavigationFilter::default(),
        Currency::GBP(),
        None,
    )
    .expect_err("invalid config must fail before client setup");

    if stream {
        assert_eq!(
            error.to_string(),
            "heartbeat_secs must be positive when set"
        );
    } else {
        assert_eq!(
            error.downcast_ref::<ConfigError>(),
            Some(&ConfigError::duplicate("market_ids", None)),
        );
    }
}
