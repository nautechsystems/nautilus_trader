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

//! Integration tests for data client handlers.
//!
//! These tests verify the end-to-end flow from WebSocket messages through handlers
//! to parsed Nautilus data types. Handler-level tests use the WebSocket stream directly,
//! while full client tests use the event sender channel.

#[path = "../stress/initial_replacements.rs"]
mod initial_replacements;

use std::{net::SocketAddr, sync::atomic::Ordering, time::Duration};

use futures_util::StreamExt;
use nautilus_architect_ax::{
    common::{
        credential::Credential,
        enums::{AxCandleWidth, AxEnvironment, AxMarketDataLevel},
    },
    config::AxDataClientConfig,
    data::AxDataClient,
    http::client::AxHttpClient,
    websocket::{
        data::client::AxMdWebSocketClient,
        messages::{AxDataWsMessage, AxMdMessage},
    },
};
use nautilus_common::{
    clients::DataClient as DataClientTrait,
    live::runner::{replace_system_event_sender, set_data_event_sender},
    messages::{
        DataEvent, DataResponse, SystemEvent,
        data::{
            RequestFundingRates, RequestInstrument, RequestInstruments, SubscribeBars,
            SubscribeBookDeltas, SubscribeFundingRates, SubscribeIndexPrices,
            SubscribeInstrumentStatus, SubscribeQuotes, SubscribeTrades, UnsubscribeBookDeltas,
            UnsubscribeIndexPrices, UnsubscribeQuotes,
        },
        system::SocketState,
    },
    testing::wait_until_async,
};
use nautilus_core::{UUID4, UnixNanos, time::get_atomic_clock_realtime};
use nautilus_live::{SocketReconnectRegistry, SocketReconnectRequestOutcome};
use nautilus_model::{
    data::{BarType, Data, IndexPriceUpdate, InstrumentStatus, OrderBookDeltas, QuoteTick},
    enums::{BookAction, BookType, RecordFlag},
    identifiers::{ClientId, InstrumentId},
    instruments::Instrument,
    types::Price,
};
use nautilus_network::websocket::TransportBackend;
use rstest::rstest;
use rust_decimal_macros::dec;
use serde_json::Value;
use ustr::Ustr;

use crate::common::server::{
    TestServerState, load_test_data, start_test_server, wait_for_connection,
};

fn setup_data_channel() -> tokio::sync::mpsc::UnboundedReceiver<DataEvent> {
    let (sender, receiver) = tokio::sync::mpsc::unbounded_channel::<DataEvent>();
    set_data_event_sender(sender);
    receiver
}

fn test_data_config() -> AxDataClientConfig {
    AxDataClientConfig {
        api_key: Some("test_api_key".into()),
        api_secret: Some("test_api_secret".into()),
        ..Default::default()
    }
}

#[rstest]
fn test_data_client_new_rejects_socks_proxy() {
    let config = AxDataClientConfig {
        proxy_url: Some("socks5://127.0.0.1:1080".into()),
        ..test_data_config()
    };

    let http_client = AxHttpClient::new(
        Some("http://127.0.0.1:9".to_string()),
        None,
        60,
        0,
        1_000,
        10_000,
        None,
    )
    .unwrap();
    let ws_client = AxMdWebSocketClient::without_auth(
        "ws://127.0.0.1:9".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    let Err(e) = AxDataClient::new(ClientId::from("AX-TEST"), config, http_client, ws_client)
    else {
        panic!("Expected direct data client construction to reject SOCKS proxy");
    };

    assert!(e.to_string().contains("Invalid AX proxy URL"));
}

#[rstest]
#[case::missing(None, None)]
#[case::key_only(Some("test_api_key"), None)]
#[case::secret_only(None, Some("test_api_secret"))]
#[tokio::test]
async fn test_data_client_connect_requires_complete_credentials(
    #[case] api_key: Option<&str>,
    #[case] api_secret: Option<&str>,
) {
    if std::env::var("AX_API_KEY").is_ok() || std::env::var("AX_API_SECRET").is_ok() {
        let case = match (api_key, api_secret) {
            (None, None) => "case_1_missing",
            (Some(_), None) => "case_2_key_only",
            (None, Some(_)) => "case_3_secret_only",
            (Some(_), Some(_)) => unreachable!(),
        };

        let status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg(format!(
                "data_client::test_data_client_connect_requires_complete_credentials::{case}"
            ))
            .arg("--exact")
            .env_remove("AX_API_KEY")
            .env_remove("AX_API_SECRET")
            .status()
            .unwrap();
        assert!(status.success());
        return;
    }

    let _rx = setup_data_channel();

    let config = AxDataClientConfig {
        api_key: api_key.map(Into::into),
        api_secret: api_secret.map(Into::into),
        ..Default::default()
    };

    let http_client = AxHttpClient::new(
        Some("http://127.0.0.1:9".to_string()),
        None,
        60,
        0,
        1_000,
        10_000,
        None,
    )
    .unwrap();
    let ws_client = AxMdWebSocketClient::without_auth(
        "ws://127.0.0.1:9".to_string(),
        30,
        TransportBackend::default(),
        None,
    );
    let mut client =
        AxDataClient::new(ClientId::from("AX-TEST"), config, http_client, ws_client).unwrap();

    let error = client.connect().await.unwrap_err();

    assert!(
        error.to_string().contains("API credentials not configured"),
        "unexpected error: {error:#}"
    );
}

#[rstest]
#[tokio::test]
async fn test_handler_emits_l1_md_message() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/md/ws");
    let mut client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    client
        .subscribe_quotes("EURUSD-PERP")
        .await
        .expect("Subscribe failed");

    let stream = client.stream();
    tokio::pin!(stream);

    let result = tokio::time::timeout(Duration::from_secs(3), stream.next()).await;

    match result {
        Ok(Some(AxDataWsMessage::MdMessage(AxMdMessage::BookL1(book)))) => {
            assert_eq!(book.s, "EURUSD-PERP");
        }
        Ok(Some(other)) => panic!("Expected MdMessage::BookL1, was {other:?}"),
        Ok(None) => panic!("Stream ended unexpectedly"),
        Err(_) => panic!("Timeout waiting for L1 message"),
    }

    client.close().await.expect("close WebSocket client");
}

#[rstest]
#[tokio::test]
async fn test_handler_emits_trade_md_message() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/md/ws");
    let mut client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    client
        .subscribe_trades("EURUSD-PERP")
        .await
        .expect("Subscribe failed");

    let stream = client.stream();
    tokio::pin!(stream);

    let trade = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match stream.next().await {
                Some(AxDataWsMessage::MdMessage(AxMdMessage::Trade(trade))) => {
                    return trade;
                }
                Some(_) => {}
                None => panic!("Stream closed without receiving a trade"),
            }
        }
    })
    .await
    .expect("Timeout waiting for trade message");

    assert_eq!(trade.s, "EURUSD-PERP");
    client.close().await.expect("close WebSocket client");
}

#[rstest]
#[tokio::test]
async fn test_handler_emits_l2_md_message() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/md/ws");
    let mut client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    client
        .subscribe_book_deltas("EURUSD-PERP", AxMarketDataLevel::Level2)
        .await
        .expect("Subscribe failed");

    let stream = client.stream();
    tokio::pin!(stream);

    let result = tokio::time::timeout(Duration::from_secs(3), stream.next()).await;

    match result {
        Ok(Some(AxDataWsMessage::MdMessage(AxMdMessage::BookL2(book)))) => {
            assert_eq!(book.s, "EURUSD-PERP");
        }
        Ok(Some(other)) => panic!("Expected MdMessage::BookL2, was {other:?}"),
        Ok(None) => panic!("Stream ended unexpectedly"),
        Err(_) => panic!("Timeout waiting for order book message"),
    }

    client.close().await.expect("close WebSocket client");
}

#[rstest]
#[tokio::test]
async fn test_handler_emits_candle_md_message() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/md/ws");
    let mut client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    client
        .subscribe_candles("EURUSD-PERP", AxCandleWidth::Minutes1)
        .await
        .expect("Subscribe candles failed");

    let stream = client.stream();
    tokio::pin!(stream);

    let candle = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match stream.next().await {
                Some(AxDataWsMessage::MdMessage(AxMdMessage::Candle(candle))) => return candle,
                Some(_) => {}
                None => panic!("Stream closed without receiving a candle"),
            }
        }
    })
    .await
    .expect("Timeout waiting for candle message");

    assert_eq!(candle.symbol, "EURUSD-PERP");

    client.close().await.expect("close WebSocket client");
}

#[rstest]
#[tokio::test]
async fn test_handler_forwards_raw_message_even_when_instrument_missing() {
    let (addr, state) = start_test_server().await.unwrap();
    let ws_url = format!("ws://{addr}/md/ws");
    let mut client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    client
        .subscribe_book_deltas("EURUSD-PERP", AxMarketDataLevel::Level1)
        .await
        .expect("Subscribe failed");

    let stream = client.stream();
    tokio::pin!(stream);

    // The handler forwards raw venue messages. Downstream consumers filter by
    // symbol, so an MD message should arrive even if the caller had not cached
    // the instrument yet. Verify the first message is the expected L1 book.
    let msg = tokio::time::timeout(Duration::from_secs(3), stream.next())
        .await
        .expect("timeout waiting for WS message")
        .expect("stream ended");

    match msg {
        AxDataWsMessage::MdMessage(AxMdMessage::BookL1(book)) => {
            assert_eq!(book.s, "EURUSD-PERP");
        }
        other => panic!("expected BookL1, was {other:?}"),
    }

    client.close().await.expect("close WebSocket client");
}

#[rstest]
#[tokio::test]
async fn test_data_client_emits_quote_tick_via_channel() {
    let mut rx = setup_data_channel();

    let (addr, state) = start_test_server().await.unwrap();
    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/md/ws");

    let http_client = AxHttpClient::new(Some(http_url), None, 60, 3, 1000, 10_000, None).unwrap();
    let ws_client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    let config = test_data_config();
    let client_id = ClientId::from("AX-TEST");
    let mut client = AxDataClient::new(client_id, config, http_client, ws_client)
        .expect("Failed to create data client");

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    // Use first instrument from HTTP fixture (EURUSD-PERP)
    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    let subscribe_cmd = SubscribeQuotes {
        instrument_ids: vec![instrument_id],
        client_id: Some(client_id),
        venue: None,
        command_id: UUID4::new(),
        ts_init: 0.into(),
        correlation_id: None,
        params: None,
    };
    client
        .subscribe_quotes(subscribe_cmd)
        .expect("Subscribe failed");

    // Wait for quote event (skip instrument events emitted during connect)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    loop {
        let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!timeout.is_zero(), "Timeout waiting for quote event");

        match tokio::time::timeout(timeout, rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::Quote(quote)))) => {
                assert_eq!(quote.instrument_id.symbol.as_str(), "EURUSD-PERP");
                assert!(quote.bid_price.as_f64() > 0.0);
                assert!(quote.ask_price.as_f64() > 0.0);
                break;
            }
            Ok(Some(DataEvent::Data(Data::Instrument(_)))) => {}
            Ok(Some(other)) => panic!("Expected Quote data event, was {other:?}"),
            Ok(None) => panic!("Channel closed unexpectedly"),
            Err(_) => panic!("Timeout waiting for quote event"),
        }
    }

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_l2_book_emits_quote_when_quotes_subscribed() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");

    let subscribe_cmd = SubscribeQuotes {
        instrument_ids: vec![instrument_id],
        client_id: Some(client_id),
        venue: None,
        command_id: UUID4::new(),
        ts_init: 0.into(),
        correlation_id: None,
        params: None,
    };

    client
        .subscribe_quotes(subscribe_cmd)
        .expect("Subscribe quotes failed");
    let first_quote = wait_for_quote(&mut rx).await;
    assert_eq!(first_quote.ts_event.as_u64(), 1_609_459_200_123_456_789);
    state
        .l2_book_timestamp_nanos
        .store(123_456_790, std::sync::atomic::Ordering::Relaxed);
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Subscribe book deltas failed");
    let quote = wait_for_quote(&mut rx).await;

    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.ts_event.as_u64(), 1_609_459_200_123_456_790);
    assert_eq!(quote.bid_price.as_decimal(), dec!(49999.50));
    assert_eq!(quote.ask_price.as_decimal(), dec!(50000.50));
    assert_eq!(quote.bid_size.as_decimal(), dec!(500));
    assert_eq!(quote.ask_size.as_decimal(), dec!(300));

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_quotes_reset_deduplication_after_resubscribe_and_reconnect() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let registry = SocketReconnectRegistry::default();
    let mut client = registry.scope(|| create_data_client(addr, client_id, test_data_config()));
    client.connect().await.unwrap();
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");

    let subscribe = SubscribeQuotes {
        instrument_ids: vec![instrument_id],
        client_id: Some(client_id),
        venue: None,
        command_id: UUID4::new(),
        ts_init: 0.into(),
        correlation_id: None,
        params: None,
    };

    client.subscribe_quotes(subscribe.clone()).unwrap();
    let first = wait_for_quote(&mut rx).await;

    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .unwrap();
    wait_for_book_deltas(&mut rx).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), wait_for_quote(&mut rx))
            .await
            .is_err()
    );

    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(client_id),
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
        ))
        .unwrap();
    client
        .unsubscribe_quotes(&UnsubscribeQuotes {
            instrument_ids: vec![instrument_id],
            client_id: Some(client_id),
            venue: None,
            command_id: UUID4::new(),
            ts_init: 0.into(),
            correlation_id: None,
            params: None,
        })
        .unwrap();

    client.subscribe_quotes(subscribe).unwrap();
    let resubscribed = wait_for_quote(&mut rx).await;
    assert_eq!(resubscribed.ts_event, first.ts_event);
    assert!(resubscribed.has_same_bid_ask(&first));

    let handle = registry
        .handle(client_id, Ustr::from("architect-ax-data-streams"))
        .unwrap();
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let reconnected = wait_for_quote(&mut rx).await;
    assert_eq!(reconnected.ts_event, first.ts_event);
    assert!(reconnected.has_same_bid_ask(&first));
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_ticker_instrument_status_emitted_once_when_state_unchanged() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    *state.md_ticker_states.lock().await = vec!["OPEN".to_string(), "OPEN".to_string()];
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_instrument_status(instrument_status_subscription(instrument_id, client_id))
        .expect("Subscribe instrument status failed");
    let statuses = collect_instrument_statuses(&mut client, &state, &mut rx, client_id).await;

    assert_eq!(statuses.len(), 1);
    assert_eq!(statuses[0].instrument_id, instrument_id);
    assert_eq!(statuses[0].is_trading, Some(true));

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ticker_instrument_status_emitted_on_transition() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    *state.md_ticker_states.lock().await = vec!["OPEN".to_string(), "CLOSED".to_string()];
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_instrument_status(instrument_status_subscription(instrument_id, client_id))
        .expect("Subscribe instrument status failed");
    let statuses = collect_instrument_statuses(&mut client, &state, &mut rx, client_id).await;

    assert_eq!(statuses.len(), 2);
    assert_eq!(statuses[0].instrument_id, instrument_id);
    assert_eq!(statuses[0].is_trading, Some(true));
    assert_eq!(statuses[1].instrument_id, instrument_id);
    assert_eq!(statuses[1].is_trading, Some(false));

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_ticker_instrument_status_skipped_when_not_subscribed() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    *state.md_ticker_states.lock().await = vec!["OPEN".to_string()];
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let subscribe_cmd = SubscribeTrades {
        instrument_ids: vec![InstrumentId::from("EURUSD-PERP.AX")],
        client_id: Some(client_id),
        venue: None,
        command_id: UUID4::new(),
        ts_init: 0.into(),
        correlation_id: None,
        params: None,
    };

    client
        .subscribe_trades(subscribe_cmd)
        .expect("Subscribe trades failed");
    let statuses = collect_instrument_statuses(&mut client, &state, &mut rx, client_id).await;

    assert!(statuses.is_empty());

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_emits_trade_tick_via_channel() {
    let mut rx = setup_data_channel();

    let (addr, state) = start_test_server().await.unwrap();
    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/md/ws");

    let http_client = AxHttpClient::new(Some(http_url), None, 60, 3, 1000, 10_000, None).unwrap();
    let ws_client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    let config = test_data_config();
    let client_id = ClientId::from("AX-TEST");
    let mut client = AxDataClient::new(client_id, config, http_client, ws_client)
        .expect("Failed to create data client");

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    // Use first instrument from HTTP fixture (EURUSD-PERP)
    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    let subscribe_cmd = SubscribeTrades {
        instrument_ids: vec![instrument_id],
        client_id: Some(client_id),
        venue: None,
        command_id: UUID4::new(),
        ts_init: 0.into(),
        correlation_id: None,
        params: None,
    };
    client
        .subscribe_trades(subscribe_cmd)
        .expect("Subscribe failed");

    let trade = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let event = rx.recv().await.expect("Data event channel open");
            if let DataEvent::Data(Data::Trade(trade)) = event {
                break trade;
            }
        }
    })
    .await
    .expect("Expected to receive a trade tick event");

    assert_eq!(trade.instrument_id, instrument_id);
    assert_eq!(trade.price.as_decimal(), dec!(50000.00));
    assert_eq!(trade.size.as_decimal(), dec!(100));
    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_connect_disconnect() {
    let _rx = setup_data_channel();
    let (system_tx, mut system_rx) = tokio::sync::mpsc::unbounded_channel();
    replace_system_event_sender(system_tx);

    let (addr, state) = start_test_server().await.unwrap();
    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/md/ws");

    let http_client = AxHttpClient::new(Some(http_url), None, 60, 3, 1000, 10_000, None).unwrap();
    let ws_client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    let config = test_data_config();
    let client_id = ClientId::from("AX-TEST");
    let registry = SocketReconnectRegistry::default();
    let mut client = registry
        .scope(|| AxDataClient::new(client_id, config, http_client, ws_client))
        .expect("Failed to create data client");

    assert!(!client.is_connected());

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;
    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    let endpoint = Ustr::from("architect-ax-data-streams");
    let handle = registry.handle(client_id, endpoint).unwrap();

    assert!(client.is_connected());
    assert_eq!(change.client_id, client_id);
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Connected);
    assert_eq!(
        handle.request_reconnect(),
        SocketReconnectRequestOutcome::Accepted
    );
    let event = tokio::time::timeout(Duration::from_secs(2), system_rx.recv())
        .await
        .unwrap()
        .unwrap();
    let SystemEvent::SocketState(change) = event;
    assert_eq!(change.endpoint, endpoint);
    assert_eq!(change.state, SocketState::Disconnected);

    client.disconnect().await.expect("Failed to disconnect");
    assert!(!client.is_connected());
    assert!(registry.handle(client_id, endpoint).is_none());
}

#[rstest]
#[tokio::test]
#[ignore = "requires AX sandbox credentials and network access; streams live market data"]
async fn test_live_data_client_connect_sandbox() {
    let credential = Credential::resolve(None, None).expect("AX sandbox credentials");
    let environment = AxEnvironment::Sandbox;
    let http_client = AxHttpClient::with_credentials(
        credential.api_key().to_owned(),
        credential.api_secret().to_owned(),
        Some(environment.http_url().to_string()),
        None,
        30,
        0,
        1,
        1,
        None,
    )
    .unwrap();
    let ws_client = AxMdWebSocketClient::without_auth(
        environment.ws_md_url().to_string(),
        20,
        TransportBackend::default(),
        None,
    );

    let config = AxDataClientConfig {
        api_key: Some(credential.api_key().to_owned().into()),
        api_secret: Some(credential.api_secret().to_owned().into()),
        environment,
        ..Default::default()
    };

    let mut rx = setup_data_channel();
    let mut client =
        AxDataClient::new(ClientId::from("AX-LIVE"), config, http_client, ws_client).unwrap();

    client.connect().await.unwrap();
    let instrument_id = InstrumentId::from("XAG-PERP.AX");
    client
        .subscribe_quotes(SubscribeQuotes {
            instrument_ids: vec![instrument_id],
            client_id: Some(ClientId::from("AX-LIVE")),
            venue: None,
            command_id: UUID4::new(),
            ts_init: 0.into(),
            correlation_id: None,
            params: None,
        })
        .unwrap();

    let quote = tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            match rx.recv().await {
                Some(DataEvent::Data(Data::Quote(quote))) => break quote,
                Some(_) => {}
                None => panic!("Data event channel closed"),
            }
        }
    })
    .await
    .expect("Timed out waiting for sandbox quote");

    assert_eq!(quote.instrument_id, instrument_id);
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_emits_instruments_on_connect() {
    let mut rx = setup_data_channel();

    let (addr, state) = start_test_server().await.unwrap();
    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/md/ws");

    let http_client = AxHttpClient::new(Some(http_url), None, 60, 3, 1000, 10_000, None).unwrap();
    let ws_client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    let config = test_data_config();
    let client_id = ClientId::from("AX-TEST");
    let mut client = AxDataClient::new(client_id, config, http_client, ws_client)
        .expect("Failed to create data client");

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let mut instrument_count = 0;

    while let Ok(event) = rx.try_recv() {
        if matches!(event, DataEvent::Data(Data::Instrument(_))) {
            instrument_count += 1;
        }
    }

    assert!(
        instrument_count > 0,
        "Expected instrument events on connect"
    );

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_book_deltas_via_channel() {
    let mut rx = setup_data_channel();

    let (addr, state) = start_test_server().await.unwrap();
    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/md/ws");

    let http_client = AxHttpClient::new(Some(http_url), None, 60, 3, 1000, 10_000, None).unwrap();
    let ws_client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    let config = test_data_config();
    let client_id = ClientId::from("AX-TEST");
    let mut client = AxDataClient::new(client_id, config, http_client, ws_client)
        .expect("Failed to create data client");

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    let subscribe_cmd = SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(client_id),
        None,
        UUID4::new(),
        0.into(),
        None,
        false,
        None,
        None,
    );
    client
        .subscribe_book_deltas(subscribe_cmd)
        .expect("Subscribe failed");

    // Wait for a Deltas event (skip instrument events from connect)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!timeout.is_zero(), "Timeout waiting for book deltas event");

        match tokio::time::timeout(timeout, rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::BookDeltas(deltas)))) => {
                assert_eq!(deltas.instrument_id.symbol.as_str(), "EURUSD-PERP");
                break;
            }
            Ok(Some(DataEvent::Data(Data::Instrument(_)))) => {}
            Ok(Some(_)) => {}
            Ok(None) => panic!("Channel closed unexpectedly"),
            Err(_) => panic!("Timeout waiting for book deltas event"),
        }
    }

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_subscribe_bars_via_channel() {
    let mut rx = setup_data_channel();

    let (addr, state) = start_test_server().await.unwrap();
    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/md/ws");

    let http_client = AxHttpClient::new(Some(http_url), None, 60, 3, 1000, 10_000, None).unwrap();
    let ws_client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    let config = test_data_config();
    let client_id = ClientId::from("AX-TEST");
    let mut client = AxDataClient::new(client_id, config, http_client, ws_client)
        .expect("Failed to create data client");

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let bar_type = BarType::from("EURUSD-PERP.AX-1-MINUTE-LAST-EXTERNAL");
    let subscribe_cmd = SubscribeBars::new(
        bar_type,
        Some(client_id),
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
    );
    client
        .subscribe_bars(subscribe_cmd)
        .expect("Subscribe failed");

    // Wait for a Bar event (mock server sends 2 candles with different
    // timestamps so the handler emits the first as a closed bar)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let timeout = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!timeout.is_zero(), "Timeout waiting for bar event");

        match tokio::time::timeout(timeout, rx.recv()).await {
            Ok(Some(DataEvent::Data(Data::Bar(bar)))) => {
                assert_eq!(bar.bar_type.instrument_id().symbol.as_str(), "EURUSD-PERP");
                break;
            }
            Ok(Some(DataEvent::Data(Data::Instrument(_)))) => {}
            Ok(Some(_)) => {}
            Ok(None) => panic!("Channel closed unexpectedly"),
            Err(_) => panic!("Timeout waiting for bar event"),
        }
    }

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_reset_clears_state() {
    let _rx = setup_data_channel();

    let (addr, state) = start_test_server().await.unwrap();
    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/md/ws");

    let http_client = AxHttpClient::new(Some(http_url), None, 60, 3, 1000, 10_000, None).unwrap();
    let ws_client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    let config = test_data_config();
    let client_id = ClientId::from("AX-TEST");
    let mut client = AxDataClient::new(client_id, config, http_client, ws_client)
        .expect("Failed to create data client");

    // Reset before connect should succeed
    client.reset().expect("Reset failed");
    assert!(!client.is_connected());

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;
    assert!(client.is_connected());

    // Reset after connect should clear state
    client.reset().expect("Reset failed");
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_instrument_publishes_before_response() {
    let mut rx = setup_data_channel();

    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    while rx.try_recv().is_ok() {}

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    let request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(client_id),
            request_id,
            0.into(),
            None,
        ))
        .expect("Instrument request failed");

    let Some(DataEvent::Data(Data::Instrument(published))) =
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
    else {
        panic!("Expected instrument update before the response");
    };

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("Timeout waiting for instrument response")
        .expect("Channel closed unexpectedly");
    let DataEvent::Response(DataResponse::Instrument(response)) = event else {
        panic!("Expected instrument response, was {event:?}");
    };

    assert_eq!(response.correlation_id, request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.data.id(), instrument_id);
    assert_eq!(published.id(), instrument_id);
    assert_eq!(published.ts_init(), response.data.ts_init());
    assert_eq!(published.price_increment(), response.data.price_increment());
    assert_eq!(published.size_increment(), response.data.size_increment());

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_late_instrument_response_keeps_newer_definition() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.unwrap();

    while rx.try_recv().is_ok() {}

    let id = InstrumentId::from("EURUSD-PERP.AX");
    let older_request = UUID4::new();
    let newer_request = UUID4::new();
    let mut older = load_test_data("http_get_instruments.json")["instruments"][0].clone();
    older["tick_size"] = serde_json::json!("0.01");
    *state.instrument_payload.lock().await = Some(older);
    state
        .instrument_response_delay
        .store(true, Ordering::Relaxed);

    client
        .request_instrument(RequestInstrument::new(
            id,
            None,
            None,
            Some(client_id),
            older_request,
            0.into(),
            None,
        ))
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(5),
        state.instrument_response_entered.notified(),
    )
    .await
    .expect("older request reached the server");

    client
        .request_instruments(RequestInstruments::new(
            None,
            None,
            Some(client_id),
            Some(client.venue()),
            newer_request,
            0.into(),
            None,
        ))
        .unwrap();
    let events = nautilus_testkit::events::collect_data_events_until_response(
        &mut rx,
        newer_request,
        Duration::from_secs(5),
    )
    .await;

    let published = events
        .iter()
        .find_map(|event| match event {
            DataEvent::Data(Data::Instrument(instrument)) if instrument.id() == id => {
                Some(instrument)
            }
            _ => None,
        })
        .expect("newer definition published while the older request is held");

    state.instrument_response_release.notify_one();
    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .unwrap()
        .unwrap();

    let DataEvent::Response(DataResponse::Instrument(response)) = event else {
        panic!("expected the older response without a live update, was {event:?}");
    };

    let cached = client.instruments().get_cloned(&id.symbol.inner()).unwrap();

    assert_eq!(response.correlation_id, older_request);
    assert_eq!(response.data.price_increment(), Price::from("0.01"));
    assert!(response.data.ts_init() < published.ts_init());
    assert_eq!(published.price_increment(), Price::from("0.0001"));
    assert_eq!(cached.ts_init(), published.ts_init());
    assert_eq!(cached.price_increment(), published.price_increment());
    client.disconnect().await.unwrap();
}

#[rstest]
#[tokio::test]
async fn test_data_client_publishes_latest_index_price() {
    let mut rx = setup_data_channel();
    let (addr, _) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_index_prices(SubscribeIndexPrices::new(
            instrument_id,
            Some(client_id),
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
        ))
        .unwrap();

    let update = wait_for_index_price(&mut rx).await;

    client.disconnect().await.unwrap();

    assert_eq!(update.instrument_id, instrument_id);
    assert_eq!(update.value, Price::from("739.1600"));
    assert_eq!(update.ts_event.as_u64(), 1_796_160_840_000_000_000);
}

#[rstest]
#[case::unsubscribe(false)]
#[case::reconnect(true)]
#[tokio::test]
async fn test_data_client_index_price_resubscribe_emits_again(#[case] reconnect: bool) {
    let mut rx = setup_data_channel();
    let (addr, _) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");

    let subscribe = || {
        SubscribeIndexPrices::new(
            instrument_id,
            Some(client_id),
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
        )
    };

    client.subscribe_index_prices(subscribe()).unwrap();
    let first = wait_for_index_price(&mut rx).await;

    if reconnect {
        client.disconnect().await.unwrap();
        client.connect().await.unwrap();
    } else {
        client
            .unsubscribe_index_prices(&UnsubscribeIndexPrices::new(
                instrument_id,
                Some(client_id),
                None,
                UUID4::new(),
                0.into(),
                None,
                None,
            ))
            .unwrap();
    }

    client.subscribe_index_prices(subscribe()).unwrap();
    let second = wait_for_index_price(&mut rx).await;

    client.disconnect().await.unwrap();

    assert_eq!(
        (second.instrument_id, second.value, second.ts_event),
        (first.instrument_id, first.value, first.ts_event)
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_index_price_disconnect_aborts_inflight_poll() {
    let _rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.unwrap();

    state
        .underlying_prices_response_delay
        .store(true, Ordering::Relaxed);
    let entered = state.underlying_prices_response_entered.notified();
    client
        .subscribe_index_prices(subscribe_index_prices_cmd("EURUSD-PERP.AX", client_id))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("Index price poll did not enter the server");

    let dropped = state.underlying_prices_response_dropped.notified();
    client.disconnect().await.unwrap();
    let request_aborted = tokio::time::timeout(Duration::from_secs(5), dropped)
        .await
        .is_ok();
    state.underlying_prices_response_release.notify_one();

    assert!(
        request_aborted,
        "Index price poll remained active after disconnect"
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_index_price_unsubscribe_drops_inflight_result() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.unwrap();

    let unsubscribed = InstrumentId::from("EURUSD-PERP.AX");
    let subscribed = InstrumentId::from("NVDA-PERP.AX");
    state
        .underlying_prices_response_delay
        .store(true, Ordering::Relaxed);
    let entered = state.underlying_prices_response_entered.notified();
    client
        .subscribe_index_prices(subscribe_index_prices_cmd("EURUSD-PERP.AX", client_id))
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("Index price poll did not enter the server");

    client
        .unsubscribe_index_prices(&UnsubscribeIndexPrices::new(
            unsubscribed,
            Some(client_id),
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
        ))
        .unwrap();
    client
        .subscribe_index_prices(subscribe_index_prices_cmd("NVDA-PERP.AX", client_id))
        .unwrap();
    state
        .underlying_prices_response_delay
        .store(false, Ordering::Relaxed);
    state.underlying_prices_response_release.notify_one();

    // One task polls in turn, so the held result is handled before the next subscription
    let update = wait_for_index_price(&mut rx).await;
    client.disconnect().await.unwrap();

    assert_eq!(update.instrument_id, subscribed);
}

#[rstest]
#[tokio::test]
async fn test_data_client_publishes_latest_settled_funding_rate() {
    let mut rx = setup_data_channel();
    let (addr, _) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.unwrap();

    let instrument_id = InstrumentId::from("JPYUSD-PERP.AX");
    let before = get_atomic_clock_realtime().get_time_ns();
    client
        .subscribe_funding_rates(SubscribeFundingRates::new(
            instrument_id,
            Some(client_id),
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
        ))
        .unwrap();

    let update = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Data(Data::FundingRate(update)) = rx.recv().await.unwrap() {
                break update;
            }
        }
    })
    .await
    .expect("Funding rate subscription did not emit");

    client.disconnect().await.unwrap();

    assert_eq!(update.instrument_id, instrument_id);
    assert_eq!(update.ts_event.as_u64(), 1_770_393_600_000_000_000);
    assert!(update.ts_init >= before);
    assert_eq!(update.rate, dec!(0.003558290026));
}

#[rstest]
#[tokio::test]
async fn test_data_client_request_funding_rates_responds_in_ascending_order() {
    let mut rx = setup_data_channel();
    let (addr, _) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());
    client.connect().await.unwrap();

    let end = UnixNanos::from(1_770_393_600_000_000_000);
    client
        .request_funding_rates(RequestFundingRates::new(
            InstrumentId::from("JPYUSD-PERP.AX"),
            None,
            Some(end.to_datetime_utc()),
            None,
            Some(client_id),
            UUID4::new(),
            0.into(),
            None,
        ))
        .unwrap();

    let mut response = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let DataEvent::Response(response) = rx.recv().await.unwrap() {
                break response;
            }
        }
    })
    .await
    .expect("Funding rate request did not respond");

    client.disconnect().await.unwrap();

    // Rows carry their own time, so the data engine's trim keeps them
    response.trim_to_bounds();
    let DataResponse::FundingRates(response) = response else {
        panic!("expected funding rates response");
    };
    let times: Vec<_> = response
        .data
        .iter()
        .map(|rate| (rate.ts_event, rate.ts_init))
        .collect();
    assert_eq!(
        times,
        [1_770_307_200_000_000_000, 1_770_393_600_000_000_000]
            .map(|ts: u64| (UnixNanos::from(ts), UnixNanos::from(ts)))
    );
}

#[rstest]
#[tokio::test]
async fn test_data_client_disconnect_aborts_instrument_request() {
    let mut rx = setup_data_channel();

    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, test_data_config());

    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    while rx.try_recv().is_ok() {}

    state
        .instrument_response_delay
        .store(true, std::sync::atomic::Ordering::Relaxed);
    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    let request_id = UUID4::new();
    let entered = state.instrument_response_entered.notified();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(client_id),
            request_id,
            0.into(),
            None,
        ))
        .expect("Instrument request failed");
    tokio::time::timeout(Duration::from_secs(5), entered)
        .await
        .expect("Instrument request did not enter the server");

    let dropped = state.instrument_response_dropped.notified();
    client.disconnect().await.expect("Failed to disconnect");
    let request_aborted = tokio::time::timeout(Duration::from_secs(5), dropped)
        .await
        .is_ok();
    state.instrument_response_release.notify_one();

    assert!(
        request_aborted,
        "Instrument request remained active after disconnect"
    );

    while let Ok(event) = rx.try_recv() {
        if let DataEvent::Response(DataResponse::Instrument(response)) = event {
            assert_ne!(
                response.correlation_id, request_id,
                "Disconnected request emitted a late response"
            );
        }
    }

    state
        .instrument_response_delay
        .store(false, std::sync::atomic::Ordering::Relaxed);
    client.connect().await.expect("Failed to reconnect");
    wait_for_connection(&state).await;

    while rx.try_recv().is_ok() {}

    let reconnect_request_id = UUID4::new();
    client
        .request_instrument(RequestInstrument::new(
            instrument_id,
            None,
            None,
            Some(client_id),
            reconnect_request_id,
            0.into(),
            None,
        ))
        .expect("Instrument request after reconnect failed");

    let Some(DataEvent::Data(Data::Instrument(published))) =
        tokio::time::timeout(Duration::from_secs(5), rx.recv())
            .await
            .unwrap()
    else {
        panic!("Expected instrument update before the response");
    };

    let event = tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("Timeout waiting for instrument response after reconnect")
        .expect("Channel closed unexpectedly");
    let DataEvent::Response(DataResponse::Instrument(response)) = event else {
        panic!("Expected instrument response after reconnect, was {event:?}");
    };

    assert_eq!(response.correlation_id, reconnect_request_id);
    assert_eq!(response.client_id, client_id);
    assert_eq!(response.instrument_id, instrument_id);
    assert_eq!(response.data.id(), instrument_id);
    assert_eq!(published.id(), instrument_id);
    assert_eq!(published.ts_init(), response.data.ts_init());
    assert_eq!(published.price_increment(), response.data.price_increment());
    assert_eq!(published.size_increment(), response.data.size_increment());

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_recovers_missing_initial_book_snapshot() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    state.withhold_book.store(true, Ordering::Relaxed);
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, book_config(1));
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Subscribe failed");
    wait_for_requests(&state, "unsubscribe", 1, Duration::from_secs(10)).await;

    state.withhold_book.store(false, Ordering::Relaxed);
    let recovered = wait_for_book_deltas(&mut rx).await;

    let subscribes = count_requests(&state, "subscribe").await;
    let unsubscribes = count_requests(&state, "unsubscribe").await;
    assert_snapshot(&recovered, instrument_id);
    assert_eq!(
        subscribes,
        unsubscribes + 1,
        "each replacement follows the initial subscribe with one unsubscribe",
    );

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_recovers_book_after_invalid_frame() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    state.invalid_book.store(true, Ordering::Relaxed);
    let client_id = ClientId::from("AX-TEST");

    // Far beyond the test's wait, so only invalid frames can start recovery and fail its attempts
    let mut client = create_data_client(addr, client_id, book_config(30));
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Subscribe failed");
    wait_for_requests(&state, "unsubscribe", 2, Duration::from_secs(8)).await;

    state.invalid_book.store(false, Ordering::Relaxed);
    let recovered = wait_for_book_deltas(&mut rx).await;

    let subscribes = count_requests(&state, "subscribe").await;
    let unsubscribes = count_requests(&state, "unsubscribe").await;
    assert_snapshot(&recovered, instrument_id);
    assert_eq!(subscribes, unsubscribes + 1);

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_recovers_book_snapshot_missing_after_reconnect() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let registry = SocketReconnectRegistry::default();
    let mut client = registry.scope(|| create_data_client(addr, client_id, book_config(1)));
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Subscribe failed");
    wait_for_book_deltas(&mut rx).await;

    // The reconnect replays the subscription, which now delivers no snapshot
    state.withhold_book.store(true, Ordering::Relaxed);
    let handle = registry
        .handle(client_id, Ustr::from("architect-ax-data-streams"))
        .unwrap();
    let reconnect = handle.request_reconnect();
    wait_for_requests(&state, "unsubscribe", 1, Duration::from_secs(15)).await;

    state.withhold_book.store(false, Ordering::Relaxed);
    let recovered = wait_for_book_deltas(&mut rx).await;

    let subscribes = count_requests(&state, "subscribe").await;
    let unsubscribes = count_requests(&state, "unsubscribe").await;
    assert_eq!(reconnect, SocketReconnectRequestOutcome::Accepted);
    assert_snapshot(&recovered, instrument_id);
    assert_eq!(
        subscribes,
        unsubscribes + 2,
        "the initial subscribe and the reconnect replay precede each replacement",
    );

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_recovers_book_snapshot_missing_after_client_reconnect() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, book_config(1));
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Subscribe failed");
    wait_for_book_deltas(&mut rx).await;

    // The client keeps its book across the reconnect, and the replay delivers no snapshot
    state.withhold_book.store(true, Ordering::Relaxed);
    client.disconnect().await.expect("Failed to disconnect");
    client.connect().await.expect("Failed to reconnect");
    wait_for_requests(&state, "unsubscribe", 1, Duration::from_secs(15)).await;

    state.withhold_book.store(false, Ordering::Relaxed);
    let recovered = wait_for_book_deltas(&mut rx).await;

    let subscribes = count_requests(&state, "subscribe").await;
    let unsubscribes = count_requests(&state, "unsubscribe").await;
    assert_snapshot(&recovered, instrument_id);
    assert_eq!(
        subscribes,
        unsubscribes + 2,
        "the initial subscribe and the connect replay precede each replacement",
    );

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_reconnect_replays_book_after_recovery() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    state.withhold_book.store(true, Ordering::Relaxed);
    let client_id = ClientId::from("AX-TEST");
    let registry = SocketReconnectRegistry::default();
    let mut client = registry.scope(|| create_data_client(addr, client_id, book_config(1)));
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Subscribe failed");
    wait_for_requests(&state, "unsubscribe", 1, Duration::from_secs(10)).await;

    state.withhold_book.store(false, Ordering::Relaxed);
    wait_for_book_deltas(&mut rx).await;
    let subscribes = count_requests(&state, "subscribe").await;
    let unsubscribes = count_requests(&state, "unsubscribe").await;

    // A replacement keeps the subscription in replay, so the reconnect alone restores the book
    let handle = registry
        .handle(client_id, Ustr::from("architect-ax-data-streams"))
        .unwrap();
    let reconnect = handle.request_reconnect();
    let replayed = wait_for_book_deltas(&mut rx).await;

    assert_eq!(reconnect, SocketReconnectRequestOutcome::Accepted);
    assert_snapshot(&replayed, instrument_id);
    assert_eq!(count_requests(&state, "subscribe").await, subscribes + 1);
    assert_eq!(count_requests(&state, "unsubscribe").await, unsubscribes);

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_suppresses_book_frames_after_unsubscribe() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, book_config(30));
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Subscribe failed");
    wait_for_book_deltas(&mut rx).await;

    // The venue answers the unsubscribe with a frame it sent before processing it
    state.trailing_book.store(true, Ordering::Relaxed);
    client
        .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
            instrument_id,
            Some(client_id),
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
        ))
        .expect("Unsubscribe failed");
    wait_for_requests(&state, "unsubscribe", 1, Duration::from_secs(5)).await;

    // A later trade subscription fences the trailing book frame on the same socket
    let marker = InstrumentId::from("XAU-PERP.AX");
    client
        .subscribe_trades(SubscribeTrades {
            instrument_ids: vec![marker],
            client_id: Some(client_id),
            venue: None,
            command_id: UUID4::new(),
            ts_init: 0.into(),
            correlation_id: None,
            params: None,
        })
        .unwrap();

    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match rx.recv().await.expect("Data event channel open") {
                DataEvent::Data(Data::BookDeltas(deltas)) => panic!("late book deltas: {deltas:?}"),
                DataEvent::Data(Data::Trade(trade)) if trade.instrument_id == marker => {
                    break;
                }
                _ => {}
            }
        }
    })
    .await
    .expect("Trade marker should arrive");

    client.disconnect().await.expect("Failed to disconnect");
}

// Each resubscribe races the unsubscribe before it across worker threads
#[rstest]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn test_data_client_applies_book_resubscribe_after_unsubscribe() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, book_config(30));
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Subscribe failed");
    wait_for_book_deltas(&mut rx).await;

    for _ in 0..10 {
        state.messages_received.lock().await.clear();
        client
            .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
                instrument_id,
                Some(client_id),
                None,
                UUID4::new(),
                0.into(),
                None,
                None,
            ))
            .expect("Unsubscribe failed");
        client
            .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
            .expect("Resubscribe failed");
        let resubscribed = wait_for_book_deltas(&mut rx).await;

        let requests: Vec<String> = state
            .get_messages()
            .await
            .iter()
            .filter_map(|message| message.get("type").and_then(Value::as_str))
            .map(ToString::to_string)
            .collect();

        assert_snapshot(&resubscribed, instrument_id);
        assert_eq!(requests, ["unsubscribe", "subscribe"]);
        assert_eq!(
            *state.subscriptions.lock().await,
            ["EURUSD-PERP:LEVEL_2".to_string()]
        );
    }

    client.disconnect().await.expect("Failed to disconnect");
}

#[rstest]
#[tokio::test]
async fn test_data_client_book_resubscribe_starts_from_fresh_snapshot() {
    let mut rx = setup_data_channel();
    let (addr, state) = start_test_server().await.unwrap();
    let client_id = ClientId::from("AX-TEST");
    let mut client = create_data_client(addr, client_id, book_config(30));
    client.connect().await.expect("Failed to connect");
    wait_for_connection(&state).await;

    let instrument_id = InstrumentId::from("EURUSD-PERP.AX");
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Subscribe failed");
    let initial = wait_for_book_deltas(&mut rx).await;
    client
        .subscribe_book_deltas(book_deltas_subscription(instrument_id, client_id))
        .expect("Resubscribe failed");
    let replaced = wait_for_book_deltas(&mut rx).await;

    assert_snapshot(&initial, instrument_id);
    assert_snapshot(&replaced, instrument_id);
    assert_eq!(count_requests(&state, "subscribe").await, 2);
    assert_eq!(count_requests(&state, "unsubscribe").await, 1);

    client.disconnect().await.expect("Failed to disconnect");
}

fn create_data_client(
    addr: SocketAddr,
    client_id: ClientId,
    config: AxDataClientConfig,
) -> AxDataClient {
    let http_url = format!("http://{addr}");
    let ws_url = format!("ws://{addr}/md/ws");
    let http_client = AxHttpClient::new(Some(http_url), None, 60, 3, 1000, 10_000, None).unwrap();
    let ws_client = AxMdWebSocketClient::new(
        ws_url,
        "test_token".to_string(),
        30,
        TransportBackend::default(),
        None,
    );

    AxDataClient::new(client_id, config, http_client, ws_client)
        .expect("Failed to create data client")
}

fn instrument_status_subscription(
    instrument_id: InstrumentId,
    client_id: ClientId,
) -> SubscribeInstrumentStatus {
    SubscribeInstrumentStatus::new(
        instrument_id,
        Some(client_id),
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
    )
}

fn book_config(book_snapshot_timeout_secs: u64) -> AxDataClientConfig {
    AxDataClientConfig {
        book_snapshot_timeout_secs,
        ..test_data_config()
    }
}

fn book_deltas_subscription(
    instrument_id: InstrumentId,
    client_id: ClientId,
) -> SubscribeBookDeltas {
    SubscribeBookDeltas::new(
        instrument_id,
        BookType::L2_MBP,
        Some(client_id),
        None,
        UUID4::new(),
        0.into(),
        None,
        false,
        None,
        None,
    )
}

async fn count_requests(state: &TestServerState, request_type: &str) -> usize {
    state
        .get_messages()
        .await
        .iter()
        .filter(|message| message.get("type").and_then(Value::as_str) == Some(request_type))
        .filter(|message| message.get("symbol").and_then(Value::as_str) == Some("EURUSD-PERP"))
        .count()
}

async fn wait_for_requests(
    state: &TestServerState,
    request_type: &str,
    count: usize,
    timeout: Duration,
) {
    wait_until_async(
        || async { count_requests(state, request_type).await >= count },
        timeout,
    )
    .await;
}

async fn collect_instrument_statuses(
    client: &mut AxDataClient,
    state: &TestServerState,
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
    client_id: ClientId,
) -> Vec<InstrumentStatus> {
    wait_for_requests(state, "subscribe", 1, Duration::from_secs(5)).await;
    let marker = InstrumentId::from("XAU-PERP.AX");
    client
        .subscribe_instrument_status(instrument_status_subscription(marker, client_id))
        .unwrap();

    // The second symbol's status follows all frames for the first subscription
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut statuses = Vec::new();

        loop {
            let event = rx.recv().await.expect("Data event channel open");
            if let DataEvent::Data(Data::InstrumentStatus(status)) = event {
                if status.instrument_id == marker {
                    return statuses;
                }

                statuses.push(status);
            }
        }
    })
    .await
    .expect("Instrument status marker should arrive")
}

async fn wait_for_quote(rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> QuoteTick {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("Timeout waiting for quote")
            .expect("Data event channel closed");

        if let DataEvent::Data(Data::Quote(quote)) = event {
            return quote;
        }
    }
}

fn subscribe_index_prices_cmd(instrument_id: &str, client_id: ClientId) -> SubscribeIndexPrices {
    SubscribeIndexPrices::new(
        InstrumentId::from(instrument_id),
        Some(client_id),
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
    )
}

async fn wait_for_index_price(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> IndexPriceUpdate {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("Timeout waiting for index price")
            .expect("Data event channel closed");

        if let DataEvent::Data(Data::IndexPrice(update)) = event {
            return update;
        }
    }
}

async fn wait_for_book_deltas(
    rx: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> OrderBookDeltas {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(15);

    loop {
        let event = tokio::time::timeout_at(deadline, rx.recv())
            .await
            .expect("Timeout waiting for book deltas")
            .expect("Data event channel closed");

        if let DataEvent::Data(Data::BookDeltas(deltas)) = event {
            return *deltas;
        }
    }
}

// Asserts the `ws_md_book_l2.json` snapshot as one event group closed by `F_LAST` once
fn assert_snapshot(deltas: &OrderBookDeltas, instrument_id: InstrumentId) {
    let snapshot = RecordFlag::F_SNAPSHOT as u8;
    let level = RecordFlag::F_MBP as u8 | snapshot;
    let last = RecordFlag::F_LAST as u8;
    let flags: Vec<u8> = deltas.deltas.iter().map(|delta| delta.flags).collect();
    let actions: Vec<BookAction> = deltas.deltas.iter().map(|delta| delta.action).collect();

    assert_eq!(deltas.instrument_id, instrument_id);
    assert_eq!(
        actions,
        [vec![BookAction::Clear], vec![BookAction::Add; 6],].concat()
    );
    assert_eq!(
        flags,
        vec![snapshot, level, level, level, level, level, level | last]
    );
}
