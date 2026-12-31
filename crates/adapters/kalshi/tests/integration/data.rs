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

use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    sync::{Arc, atomic::Ordering},
    task::{Context, Wake, Waker},
    time::Duration,
};

use futures_util::poll;
use nautilus_common::{
    clients::DataClient,
    messages::{
        DataEvent,
        data::{
            DataResponse, RequestBookSnapshot, RequestInstrument, RequestInstruments,
            SubscribeBookDeltas, SubscribeInstrumentClose, SubscribeInstrumentStatus,
            SubscribeMarkPrices, SubscribeQuotes, SubscribeTrades, SubscriptionError,
            UnsubscribeBookDeltas, UnsubscribeInstrumentClose, UnsubscribeInstrumentStatus,
            UnsubscribeQuotes, UnsubscribeTrades,
        },
    },
};
use nautilus_core::{UUID4, UnixNanos, params::Params};
use nautilus_kalshi::{
    common::{
        consts::{KALSHI_CLIENT_ID, KALSHI_VENUE},
        parse::parse_instrument_id,
    },
    data::KalshiDataClient,
};
use nautilus_live::book::conformance::BookStreamChecker;
use nautilus_model::{
    data::Data,
    enums::{BookType, InstrumentCloseType, MarketStatusAction, RecordFlag},
    identifiers::{ClientId, InstrumentId},
    instruments::{BinaryOption, Instrument, InstrumentAny},
};
use rust_decimal::Decimal;
use serde_json::Value;

use crate::data_peer::Peer;

#[tokio::test]
async fn silent_websocket_disconnects_data_client() {
    tokio::time::timeout(Duration::from_secs(40), async {
        let mut peer = Peer::new().await;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let id = ids()[0];
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        client.subscribe_trades(trades(id)).unwrap();
        client.connect().await.unwrap();
        assert!(client.is_connected());
        assert_eq!(definition(&mut events).await.id, id);

        let first = peer.command().await;
        let second = peer.command().await;
        let mut channels = [
            first["params"]["channels"][0].as_str().unwrap(),
            second["params"]["channels"][0].as_str().unwrap(),
        ];
        channels.sort_unstable();
        assert_eq!(channels, ["market_lifecycle_v2", "trade"]);

        peer.confirm.store(false, Ordering::SeqCst);
        tokio::time::pause();
        let silence = tokio::time::Instant::now();
        tokio::time::sleep_until(silence + Duration::from_secs(29)).await;
        assert!(
            client.is_connected(),
            "Disconnected before the receive timeout"
        );
        tokio::time::sleep_until(silence + Duration::from_secs(31)).await;
        assert!(
            client.is_disconnected(),
            "Data client stayed connected to a silent peer after 31 seconds"
        );
        tokio::time::resume();

        let mut replayed = [peer.command().await, peer.command().await];
        replayed.sort_by_key(|command| command["params"]["channels"][0].to_string());
        let mut initial = [first, second];
        initial.sort_by_key(|command| command["params"]["channels"][0].to_string());
        for (command, original) in replayed.iter().zip(&initial) {
            assert_eq!(command["cmd"], "subscribe");
            assert_eq!(command["params"], original["params"]);
            assert_ne!(command["id"], original["id"]);
        }

        let ack = |command: &Value, sid: u64| {
            peer.actions
                .send((
                    "raw".into(),
                    serde_json::json!({
                        "type": "subscribed", "id": command["id"],
                        "msg": {"channel": command["params"]["channels"][0], "sid": sid},
                    }),
                ))
                .unwrap();
        };
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/market_data.json")).unwrap();
        let mut trade = fixtures["trade"].clone();
        trade["market_ticker"] = id.symbol.as_str().into();
        let send_trade = |trade: &Value, seq: u64| {
            peer.actions
                .send((
                    "raw".into(),
                    serde_json::json!({
                        "type": "trade", "sid": 22, "seq": seq, "msg": trade,
                    }),
                ))
                .unwrap();
        };
        let mut next_trade = async || {
            loop {
                if let DataEvent::Data(Data::Trade(tick)) = events.recv().await.unwrap() {
                    break tick;
                }
            }
        };

        ack(&replayed[1], 22);
        let mut first_trade = trade.clone();
        first_trade["trade_id"] = "trade-before-lifecycle-ack".into();
        send_trade(&first_trade, 1);
        let first_tick = next_trade().await;
        assert_eq!(first_tick.instrument_id, id);
        assert_eq!(first_tick.trade_id.as_str(), "trade-before-lifecycle-ack");
        assert_eq!(first_tick.size.as_decimal(), "7.25".parse().unwrap());
        assert_eq!(
            first_tick.ts_event,
            UnixNanos::from(1_700_000_123_456_000_000)
        );
        assert!(client.is_disconnected());

        ack(&replayed[0], 21);
        send_trade(&trade, 2);
        let tick = next_trade().await;
        assert!(client.is_connected());
        assert_eq!(tick.instrument_id, id);
        assert_eq!(tick.trade_id.as_str(), trade["trade_id"].as_str().unwrap());
        assert_eq!(tick.size.as_decimal(), "7.25".parse().unwrap());
        assert_eq!(tick.ts_event, UnixNanos::from(1_700_000_123_456_000_000));
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn repeated_connect_preserves_recovering_session() {
    use futures_util::{SinkExt, StreamExt};
    use nautilus_network::dst::net::TcpStream;
    use serde_json::json;
    use tokio_tungstenite::{WebSocketStream, accept_async, tungstenite::Message};

    use crate::http::{assert_no_connection, bind_peer};

    async fn subscribe(socket: &mut WebSocketStream<TcpStream>) -> Value {
        let Message::Text(text) = socket.next().await.unwrap().unwrap() else {
            panic!("expected a subscribe command");
        };
        let command: Value = serde_json::from_str(&text).unwrap();
        assert_eq!(command["cmd"], "subscribe");
        command
    }

    let ack = |id: u64, channel: &str, sid: u64| {
        Message::text(
            json!({
                "type": "subscribed", "id": id, "msg": {"channel": channel, "sid": sid},
            })
            .to_string(),
        )
    };

    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new().await;
        let (listener, address) = bind_peer(0).await;
        let mut config = peer.config.clone();
        config.base_url_ws = Some(format!("ws://{address}/trade-api/ws/v2").into());
        config.ws_timeout_secs = 30;
        let id = ids()[0];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client =
            KalshiDataClient::new(*KALSHI_CLIENT_ID, config, vec![id], sender.into()).unwrap();

        let (connected, mut socket1) = tokio::join!(client.connect(), async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = accept_async(stream).await.unwrap();
            let command = subscribe(&mut socket).await;
            assert_eq!(
                command["params"],
                json!({"channels": ["market_lifecycle_v2"]})
            );
            let command_id = command["id"].as_u64().unwrap();
            assert_ne!(command_id, 0);
            socket
                .send(ack(command_id, "market_lifecycle_v2", 11))
                .await
                .unwrap();
            socket
        });
        connected.unwrap();
        assert!(client.is_connected());
        assert_eq!(definition(&mut events).await.id, id);
        socket1.close(None).await.unwrap();
        drop(socket1);

        let (stream, _) = listener.accept().await.unwrap();
        assert!(!client.is_connected());
        client.subscribe_quotes(quotes(id)).unwrap();
        client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                id,
                BookType::L2_MBP,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                true,
                None,
                None,
            ))
            .unwrap();
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                id,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
            ))
            .unwrap();
        let DataEvent::Data(Data::InstrumentStatus(status)) = next_data_event(&mut events).await
        else {
            panic!("expected instrument status before replacement upgrade");
        };
        assert_eq!(status.instrument_id, id);

        assert_no_connection(&listener, address, async {
            let mut socket2 = accept_async(stream).await.unwrap();
            let mut commands = BTreeMap::new();

            for _ in 0..3 {
                let command = subscribe(&mut socket2).await;
                let params = &command["params"];
                let channel = params["channels"][0].as_str().unwrap();
                let expected = match channel {
                    "market_lifecycle_v2" => json!({"channels": [channel]}),
                    "orderbook_delta" => json!({
                        "channels": [channel], "market_tickers": [id.symbol.as_str()],
                        "use_yes_price": true,
                    }),
                    "ticker" => json!({
                        "channels": [channel], "market_tickers": [id.symbol.as_str()],
                        "send_initial_snapshot": true,
                    }),
                    _ => panic!("unexpected subscription channel {channel}"),
                };
                assert_eq!(*params, expected);
                let command_id = command["id"].as_u64().unwrap();
                assert_ne!(command_id, 0);
                assert!(
                    !commands.values().any(|&id| id == command_id),
                    "duplicate subscribe ID {command_id}"
                );
                assert!(
                    commands.insert(channel.to_owned(), command_id).is_none(),
                    "duplicate subscription channel {channel}"
                );
            }

            peer.revision.store(1, Ordering::SeqCst);
            let lifecycle = "market_lifecycle_v2";
            let book = "orderbook_delta";
            socket2
                .send(ack(commands[lifecycle], lifecycle, 21))
                .await
                .unwrap();
            socket2.send(ack(commands[book], book, 22)).await.unwrap();
            let mut snapshot = fixture_books()["snapshot"].clone();
            snapshot["market_ticker"] = id.symbol.as_str().into();
            let frame = json!({
                "type": "orderbook_snapshot", "sid": 22, "seq": 1, "msg": snapshot,
            });
            socket2
                .send(Message::text(frame.to_string()))
                .await
                .unwrap();

            let mut recovered_definition = false;
            let mut recovered_book = false;
            while !(recovered_definition && recovered_book) {
                match next_data_event(&mut events).await {
                    DataEvent::Data(Data::Instrument(instrument)) => {
                        let InstrumentAny::BinaryOption(instrument) = *instrument else {
                            panic!("expected a binary option recovery definition");
                        };
                        assert_eq!(instrument.id, id);
                        assert_eq!(instrument.description.unwrap().as_str(), "revision-1");
                        recovered_definition = true;
                    }
                    DataEvent::Data(Data::BookDeltas(batch)) => {
                        assert_eq!(batch.instrument_id, id);
                        recovered_book = true;
                    }
                    DataEvent::Data(Data::InstrumentStatus(status)) => {
                        assert_eq!(status.instrument_id, id);
                    }
                    event => panic!("unexpected recovery event {event:?}"),
                }
            }
            let requests = peer.requests.load(Ordering::SeqCst);

            assert!(!client.is_connected());
            let result = tokio::time::timeout(Duration::from_secs(2), async {
                tokio::select! {
                    biased;
                    frame = socket2.next() => {
                        panic!("replacement socket changed during repeated connect: {frame:?}");
                    }
                    result = DataClient::connect(&mut client) => result,
                }
            })
            .await
            .expect("repeated connect did not return while ticker confirmation was withheld");
            let error = result.expect_err("repeated connect succeeded before ticker confirmation");
            assert!(
                error
                    .to_string()
                    .contains("Kalshi data client session is not ready"),
                "{error}"
            );
            assert!(!client.is_connected());
            assert_eq!(peer.requests.load(Ordering::SeqCst), requests);

            socket2
                .send(ack(commands["ticker"], "ticker", 23))
                .await
                .unwrap();
            let fixtures: Value =
                serde_json::from_str(include_str!("../../test_data/market_data.json")).unwrap();
            let mut ticker = fixtures["ticker"].clone();
            ticker["market_ticker"] = id.symbol.as_str().into();
            let frame = json!({
                "type": "ticker", "sid": 23, "seq": 1, "msg": ticker,
            });
            socket2
                .send(Message::text(frame.to_string()))
                .await
                .unwrap();

            tokio::select! {
                biased;
                frame = socket2.next() => {
                    panic!("unexpected frame before ready connect completed: {frame:?}");
                }
                () = async {
                    let DataEvent::Data(Data::Quote(tick)) = next_data_event(&mut events).await
                    else {
                        panic!("expected quote after ticker confirmation");
                    };
                    assert_eq!(tick.instrument_id, id);
                    assert_eq!(tick.bid_price.as_decimal(), "0.123456".parse().unwrap());
                    assert_eq!(tick.ask_price.as_decimal(), "0.789123".parse().unwrap());
                    assert_eq!(tick.bid_size.as_decimal(), "3.25".parse().unwrap());
                    assert_eq!(tick.ask_size.as_decimal(), "6.75".parse().unwrap());
                    assert!(client.is_connected());
                    DataClient::connect(&mut client).await.unwrap();
                } => {},
            }
            assert_eq!(peer.requests.load(Ordering::SeqCst), requests);

            let ping = Message::Ping(b"heartbeat".to_vec().into());
            socket2.send(ping).await.unwrap();
            assert_eq!(
                socket2.next().await.unwrap().unwrap(),
                Message::Pong(b"heartbeat".to_vec().into()),
            );

            client.disconnect().await.unwrap();
            assert!(!client.is_connected());
            let closure = socket2.next().await;
            assert!(
                matches!(closure, None | Some(Ok(Message::Close(_)))),
                "expected replacement socket closure, received {closure:?}"
            );
            assert_eq!(peer.requests.load(Ordering::SeqCst), requests);
        })
        .await;
    })
    .await
    .expect("timed out testing repeated connect during recovery");
}

#[tokio::test]
async fn lifecycle_streams_selected_types_and_shares_demand_across_reconnect() {
    let mut peer = Peer::new().await;
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let ids = ids();
    let mut client = KalshiDataClient::new(
        *KALSHI_CLIENT_ID,
        peer.config.clone(),
        ids.clone(),
        sender.into(),
    )
    .unwrap();
    client.subscribe_quotes(quotes(ids[0])).unwrap();
    client.subscribe_quotes(quotes(ids[0])).unwrap();
    client
        .subscribe_trades(trades(ids[0]).with_instrument_ids(ids.clone()))
        .unwrap();

    client.connect().await.unwrap();
    assert!(client.is_connected());
    client.connect().await.unwrap();
    assert_eq!(peer.requests.load(Ordering::SeqCst), 6);

    for id in &ids {
        assert_eq!(definition(&mut events).await.id, *id);
    }

    let mut channels = Vec::new();

    for _ in 0..3 {
        let command = peer.command().await;
        assert_eq!(command["cmd"], "subscribe");
        let channel = command["params"]["channels"][0]
            .as_str()
            .unwrap()
            .to_owned();

        if channel != "market_lifecycle_v2" {
            assert_eq!(
                command["params"]["market_tickers"],
                serde_json::json!([ids[0].symbol.as_str(), ids[1].symbol.as_str()])
            );
        }

        channels.push(channel);
    }

    channels.sort();
    assert_eq!(channels, vec!["market_lifecycle_v2", "ticker", "trade"]);

    peer.emit("ticker", ids[0], false);

    let DataEvent::Data(Data::Quote(tick)) = next_data_event(&mut events).await else {
        panic!("expected quote");
    };

    assert_eq!(tick.instrument_id, ids[0]);
    assert_eq!(tick.bid_price.as_decimal(), "0.123456".parse().unwrap());
    assert_eq!(tick.ask_price.as_decimal(), "0.789123".parse().unwrap());
    assert_eq!(tick.bid_size.as_decimal(), "3.25".parse().unwrap());
    assert_eq!(tick.ask_size.as_decimal(), "6.75".parse().unwrap());
    assert_eq!(tick.ts_event, UnixNanos::from(1_700_000_123_789_000_000));
    assert!(tick.ts_init > UnixNanos::from(1));
    peer.emit("ticker", ids[1], false);
    peer.emit("trade", ids[0], true);
    peer.emit("trade", ids[1], false);

    let DataEvent::Data(Data::Trade(tick)) = next_data_event(&mut events).await else {
        panic!("expected requested trade");
    };

    assert_eq!(tick.instrument_id, ids[1]);
    assert_eq!(tick.size.as_decimal(), "7.25".parse().unwrap());
    assert!(events.try_recv().is_err());

    client.subscribe_quotes(quotes(ids[1])).unwrap();
    peer.emit("ticker", ids[1], false);

    let DataEvent::Data(Data::Quote(tick)) = next_data_event(&mut events).await else {
        panic!("expected quote for later demand");
    };

    assert_eq!(tick.instrument_id, ids[1]);
    assert!(peer.commands.try_recv().is_err());

    let unsubscribe = UnsubscribeQuotes::new(
        ids[0],
        Some(*KALSHI_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::from(4),
        None,
        None,
    );

    client.unsubscribe_quotes(&unsubscribe).unwrap();
    peer.emit("ticker", ids[0], false);
    assert!(matches!(
        next_data_event(&mut events).await,
        DataEvent::Data(Data::Quote(_))
    ));
    assert!(peer.commands.try_recv().is_err());
    client.unsubscribe_quotes(&unsubscribe).unwrap();
    peer.emit("ticker", ids[1], false);

    let DataEvent::Data(Data::Quote(tick)) = next_data_event(&mut events).await else {
        panic!("expected remaining market demand");
    };

    assert_eq!(tick.instrument_id, ids[1]);
    assert!(peer.commands.try_recv().is_err());
    client
        .unsubscribe_quotes(&UnsubscribeQuotes::new(
            ids[1],
            Some(*KALSHI_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::from(5),
            None,
            None,
        ))
        .unwrap();
    assert_eq!(peer.command().await["cmd"], "unsubscribe");
    client.subscribe_quotes(quotes(ids[0])).unwrap();
    assert_eq!(peer.command().await["cmd"], "subscribe");
    peer.emit("ticker", ids[0], false);
    assert!(matches!(
        next_data_event(&mut events).await,
        DataEvent::Data(Data::Quote(_))
    ));

    peer.revision.store(1, Ordering::SeqCst);
    peer.early.store(true, Ordering::SeqCst);
    client.stop().unwrap();
    client.connect().await.unwrap();

    for _ in 0..3 {
        assert_eq!(peer.command().await["cmd"], "subscribe");
    }

    for id in &ids {
        let instrument = definition(&mut events).await;
        assert_eq!(instrument.id, *id);
        assert_eq!(instrument.description.unwrap().as_str(), "revision-1");
    }

    assert!(matches!(
        next_data_event(&mut events).await,
        DataEvent::Data(_)
    ));
    peer.emit("trade", ids[0], false);
    assert!(matches!(
        next_data_event(&mut events).await,
        DataEvent::Data(Data::Trade(_))
    ));
    client.stop().unwrap();
    client.stop().unwrap();
    assert!(client.is_disconnected());
    client.disconnect().await.unwrap();
    client.connect().await.unwrap();

    for id in &ids {
        assert_eq!(definition(&mut events).await.id, *id);
    }

    for _ in 0..3 {
        assert_eq!(peer.command().await["cmd"], "subscribe");
    }

    client.reset().unwrap();
    client.disconnect().await.unwrap();
    client.connect().await.unwrap();

    let command = peer.command().await;
    assert_eq!(command["cmd"], "subscribe");
    assert_eq!(command["params"]["channels"][0], "market_lifecycle_v2");
    assert!(peer.commands.try_recv().is_err());

    client.dispose().unwrap();
    client.disconnect().await.unwrap();
    assert!(client.connect().await.is_err());
    assert!(client.subscribe_quotes(quotes(ids[0])).is_err());
}

#[tokio::test]
async fn bounded_instrument_requests_preserve_correlation_filters_and_bounds() {
    tokio::time::timeout(Duration::from_secs(10), async {
        let peer = Peer::new().await;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let ids = ids();
        let client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            ids.clone(),
            sender.into(),
        )
        .unwrap();

        let params = Params::new(
            [
                ("status".into(), "open".into()),
                ("exchange_index".into(), 2.into()),
            ]
            .into(),
        );

        let start = jiff::Timestamp::from_second(0).unwrap();
        let end = jiff::Timestamp::from_second(2_000_000_000).unwrap();

        for revision in [7, 8] {
            peer.revision.store(revision, Ordering::SeqCst);
            let request_id = UUID4::new();

            let request = RequestInstrument::new(
                ids[0],
                Some(start),
                Some(end),
                Some("KALSHI-REQUEST".into()),
                request_id,
                UnixNanos::from(9),
                Some(params.clone()),
            );

            client.request_instrument(request).unwrap();

            let DataEvent::Response(DataResponse::Instrument(response)) =
                events.recv().await.unwrap()
            else {
                panic!("expected correlated instrument");
            };

            assert_eq!(response.correlation_id, request_id);
            assert_eq!(response.client_id, "KALSHI-REQUEST".into());
            assert_eq!(response.instrument_id, ids[0]);
            assert_eq!(response.start, Some(UnixNanos::from(0)));
            assert_eq!(
                response.end,
                Some(UnixNanos::from(2_000_000_000_000_000_000))
            );
            assert_eq!(response.params, Some(params.clone()));

            let InstrumentAny::BinaryOption(instrument) = response.data else {
                panic!("expected binary option");
            };

            assert_eq!(
                instrument.description.unwrap().as_str(),
                format!("revision-{revision}")
            );
        }

        let request_id = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                Some(start),
                Some(end),
                Some("KALSHI-REQUEST".into()),
                None,
                request_id,
                UnixNanos::from(10),
                Some(params.clone()),
            ))
            .unwrap();

        let DataEvent::Response(DataResponse::Instruments(response)) = events.recv().await.unwrap()
        else {
            panic!("expected correlated instruments");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.client_id, "KALSHI-REQUEST".into());
        assert_eq!(response.venue.as_str(), "KALSHI");
        assert_eq!(response.start, Some(UnixNanos::from(0)));
        assert_eq!(
            response.end,
            Some(UnixNanos::from(2_000_000_000_000_000_000))
        );
        assert_eq!(response.params, Some(params));
        assert_eq!(
            response
                .data
                .iter()
                .map(InstrumentAny::id)
                .collect::<Vec<_>>(),
            ids,
        );
        assert!(events.try_recv().is_err());
        assert_eq!(peer.requests.load(Ordering::SeqCst), 9);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failed_bootstrap_canceled_connect_and_idle_closed_consumer_release_sessions() {
    tokio::time::timeout(Duration::from_secs(12), async {
        let mut peer = Peer::new().await;
        let (sender, events) = tokio::sync::mpsc::unbounded_channel();
        let id = ids()[0];
        let mut client = KalshiDataClient::new(*KALSHI_CLIENT_ID, peer.config.clone(), vec![id], sender.into()).unwrap();
        peer.revision.store(99, Ordering::SeqCst);
        assert!(client.connect().await.is_err());
        assert!(client.is_disconnected());
        assert!(peer.commands.try_recv().is_err());
        peer.revision.store(0, Ordering::SeqCst);
        client.subscribe_trades(trades(id)).unwrap();
        peer.confirm.store(false, Ordering::SeqCst);
        {
            let connect = client.connect();
            tokio::pin!(connect);
            tokio::select! {
                result = &mut connect => panic!("connect finished before unconfirmed command: {result:?}"),
                command = peer.command() => { assert_eq!(command["cmd"], "subscribe"); },
            }
        }

        client.disconnect().await.unwrap();
        peer.confirm.store(true, Ordering::SeqCst);
        client.connect().await.unwrap();

        while peer.commands.try_recv().is_ok() {}
        drop(events);

        loop {
            if peer.commands.recv().await.unwrap()["cmd"] == "closed" { break; }
        }

        assert!(client.is_disconnected());
        client.disconnect().await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn connect_fails_if_session_stops_after_startup_confirmation() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut peer = Peer::new().await;
        peer.confirm.store(false, Ordering::SeqCst);
        let ids = ids();
        let id = ids[0];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        client.subscribe_quotes(quotes(id)).unwrap();

        let result = {
            let connect = client.connect();
            tokio::pin!(connect);
            let mut commands = tokio::select! {
                commands = async { [peer.command().await, peer.command().await] } => commands,
                result = &mut connect => panic!("connect completed before subscription acknowledgments: {result:?}"),
            };
            peer.response_gate.forget_permits(usize::MAX);
            let wake = Arc::new(ConnectWake::default());
            let waker = Waker::from(Arc::clone(&wake));
            assert!(connect.as_mut().poll(&mut Context::from_waker(&waker)).is_pending());

            if commands[0]["params"]["channels"][0] == "ticker" {
                commands.swap(0, 1);
            }

            for (command, channel, sid) in [
                (&commands[0], "market_lifecycle_v2", 1),
                (&commands[1], "ticker", 2),
            ] {
                assert_eq!(command["params"]["channels"][0], channel);
                let acknowledgment = serde_json::json!({
                    "type": "subscribed",
                    "id": command["id"],
                    "msg": {"channel": channel, "sid": sid},
                });
                peer.actions.send(("raw".into(), acknowledgment)).unwrap();
            }

            // Advance past transport readiness while the session's REST refresh is held
            wake.0.notified().await;
            peer.wait_requests(4).await;
            assert!(poll!(&mut connect).is_pending());

            let frames: Value =
                serde_json::from_str(include_str!("../../test_data/lifecycle.json")).unwrap();
            let mut malformed = frames["frames"][2].clone();
            malformed["type"] = "market_lifecycle_v2".into();
            malformed["sid"] = 1.into();
            malformed["seq"] = 1.into();
            malformed["msg"]["close_ts"] = "invalid".into();
            peer.actions.send(("raw".into(), malformed)).unwrap();
            peer.response_gate.add_permits(3);

            // Keep connect suspended until the session closes the socket
            assert_eq!(peer.commands.recv().await.unwrap()["cmd"], "closed");
            assert_eq!(peer.requests.load(Ordering::SeqCst), 6);
            connect.await
        };

        let error = result.expect_err("connect succeeded after the session closed");
        assert_eq!(
            error.to_string(),
            "Kalshi data client lost readiness during connect"
        );
        assert!(client.is_disconnected());

        while events.try_recv().is_ok() {}

        let request_id = UUID4::new();

        let request = RequestInstrument::new(
            ids[1], None, None, None, request_id, UnixNanos::from(1), None,
        );

        peer.response_gate.add_permits(3);
        client.request_instrument(request).unwrap();

        let DataEvent::Response(DataResponse::Instrument(response)) = events.recv().await.unwrap()
        else {
            panic!("expected instrument response after failed connect");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.data.id(), ids[1]);

        peer.confirm.store(true, Ordering::SeqCst);
        peer.response_gate.add_permits(6);
        client.connect().await.unwrap();
        assert!(client.is_connected());
        let command = std::iter::from_fn(|| peer.commands.try_recv().ok())
            .find(|command| command["params"]["channels"][0] == "ticker")
            .expect("quote subscription was not replayed");
        assert_eq!(command["params"]["market_tickers"][0], id.symbol.as_str());
        client.disconnect().await.unwrap();
        assert!(client.is_disconnected());
    })
    .await
    .unwrap();
}

#[derive(Default)]
struct ConnectWake(tokio::sync::Notify);

impl Wake for ConnectWake {
    fn wake(self: Arc<Self>) {
        self.0.notify_one();
    }
}

#[rstest::rstest]
#[case::ticker_count(3, 100)]
#[case::encoded_length(73, 86)]
#[tokio::test]
async fn connect_reads_each_event_and_series_once_per_pass(
    #[case] width: usize,
    #[case] split: usize,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new().await;
        let tickers: Vec<_> = (0..=100).map(|n| format!("MARKET-{n:0width$}")).collect();
        let ids = market_ids(&tickers);

        for (n, ticker) in tickers.iter().enumerate() {
            peer.set_event(ticker, ["EVENT-A", "EVENT-B", "EVENT-C"][n % 3]);
        }

        peer.set_series("EVENT-A", "SERIES-A");
        peer.set_series("EVENT-B", "SERIES-B");
        peer.set_series("EVENT-C", "SERIES-A");
        let (mut client, mut events) = startup_client(&peer, &ids);

        client.connect().await.unwrap();

        // Connect loads once before the WebSocket opens and once after the lifecycle subscription
        let per_pass = vec![
            format!(
                "/trade-api/v2/markets?tickers={}",
                tickers[..split].join("%2C")
            ),
            format!(
                "/trade-api/v2/markets?tickers={}",
                tickers[split..].join("%2C")
            ),
            "/trade-api/v2/events/EVENT-A?exclude_markets=true".into(),
            "/trade-api/v2/series/SERIES-A".into(),
            "/trade-api/v2/events/EVENT-B?exclude_markets=true".into(),
            "/trade-api/v2/series/SERIES-B".into(),
            "/trade-api/v2/events/EVENT-C?exclude_markets=true".into(),
        ];
        assert_eq!(
            *peer.request_paths.lock().unwrap(),
            [per_pass.clone(), per_pass].concat()
        );

        for (n, id) in ids.iter().enumerate() {
            let instrument = definition(&mut events).await;

            let series = if n % 3 == 1 { "SERIES-B" } else { "SERIES-A" };
            assert_eq!(instrument.id, *id);
            assert_eq!(
                instrument.info.as_ref().unwrap()["series"]["ticker"],
                series
            );
        }

        assert!(events.try_recv().is_err());
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connect_fails_naming_every_unloadable_market() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new().await;
        let ids = market_ids(&[
            "MARKET-OK",
            "NO-MARKET",
            "NO-EVENT-1",
            "NO-EVENT-2",
            "BAD-EVENT",
            "NO-SERIES",
            "WRONG-MARKET",
        ]);
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let another = serde_json::json!({"market": fixtures["definitions"]["live"]["market"]});

        peer.set_reply("markets/NO-MARKET", 404, Value::Null);
        peer.set_reply("historical/markets/NO-MARKET", 404, Value::Null);

        peer.set_event("NO-EVENT-1", "EVENT-GONE");
        peer.set_event("NO-EVENT-2", "EVENT-GONE");
        peer.set_reply("events/EVENT-GONE", 404, Value::Null);

        peer.set_event("BAD-EVENT", "EVENT-EMPTY");
        peer.set_reply("events/EVENT-EMPTY", 200, serde_json::json!({}));

        peer.set_event("NO-SERIES", "EVENT-OK");
        peer.set_series("EVENT-OK", "SERIES-GONE");
        peer.set_reply("series/SERIES-GONE", 404, Value::Null);

        peer.set_reply("markets/WRONG-MARKET", 200, another);

        let (mut client, mut events) = startup_client(&peer, &ids);

        assert_eq!(
            client.connect().await.unwrap_err().to_string(),
            "failed to load Kalshi markets: NO-MARKET.KALSHI (market not found), \
             NO-EVENT-1.KALSHI (event EVENT-GONE not found), \
             NO-EVENT-2.KALSHI (event EVENT-GONE not found), \
             BAD-EVENT.KALSHI (event EVENT-EMPTY read failed: response decoding failed, HTTP 200, line 1, column 2), \
             NO-SERIES.KALSHI (series SERIES-GONE not found), \
             WRONG-MARKET.KALSHI (requested market identity mismatch)"
        );
        assert!(events.try_recv().is_err());
        assert!(client.is_disconnected());

        let paths = peer.request_paths.lock().unwrap();
        let shared_event_reads = paths.iter().filter(|path| path.contains("/events/EVENT-GONE"));
        assert_eq!(shared_event_reads.count(), 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connect_names_unreadable_and_rejected_markets_together() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new().await;
        let ids = market_ids(&["MARKET-OK", "UNSETTLED", "NO-MARKET"]);
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut unsettled = fixtures["definitions"]["live"]["market"].clone();
        unsettled["ticker"] = "UNSETTLED".into();
        unsettled["status"] = "finalized".into();

        peer.set_reply(
            "markets/UNSETTLED",
            200,
            serde_json::json!({"market": unsettled}),
        );
        peer.set_reply("markets/NO-MARKET", 404, Value::Null);
        peer.set_reply("historical/markets/NO-MARKET", 404, Value::Null);

        let (mut client, mut events) = startup_client(&peer, &ids);

        assert_eq!(
            client.connect().await.unwrap_err().to_string(),
            "failed to load Kalshi markets: NO-MARKET.KALSHI (market not found), \
             UNSETTLED.KALSHI (finalized market has no settlement value)"
        );
        assert!(events.try_recv().is_err());
        assert!(client.is_disconnected());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn connect_names_markets_that_fail_in_the_second_pass() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut peer = Peer::new().await;
        peer.confirm.store(false, Ordering::SeqCst);
        let ids = market_ids(&["MARKET-A", "MARKET-B"]);
        let (mut client, mut events) = startup_client(&peer, &ids);

        let error = {
            let connect = client.connect();
            tokio::pin!(connect);
            let command = tokio::select! {
                biased;
                result = &mut connect => panic!("connect returned before subscription acknowledgment: {result:?}"),
                command = peer.command() => command,
            };
            assert_eq!(command["params"]["channels"][0], "market_lifecycle_v2");
            peer.revision.store(99, Ordering::SeqCst);
            let acknowledgment = serde_json::json!({
                "type": "subscribed",
                "id": command["id"],
                "msg": {"channel": "market_lifecycle_v2", "sid": 1},
            });
            peer.actions.send(("raw".into(), acknowledgment)).unwrap();
            connect.await.unwrap_err()
        };

        assert_eq!(
            error.to_string(),
            "failed to load Kalshi markets: \
             MARKET-A.KALSHI (unsupported market economics or family), \
             MARKET-B.KALSHI (unsupported market economics or family)"
        );

        for id in &ids {
            assert_eq!(definition(&mut events).await.id, *id);
        }

        assert!(events.try_recv().is_err());
        assert!(client.is_disconnected());
    })
    .await
    .unwrap();
}

#[rstest::rstest]
#[case::archived(false)]
#[case::undecodable_list(true)]
#[tokio::test]
async fn connect_loads_markets_missing_from_the_list_directly(#[case] undecodable: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new().await;
        let ids = market_ids(&["MARKET-A", "MARKET-B"]);
        let list = "/trade-api/v2/markets?tickers=MARKET-A%2CMARKET-B";
        let event = "/trade-api/v2/events/KXBTC15M-26OCT162345?exclude_markets=true";
        let series = "/trade-api/v2/series/KXBTC15M";
        let market_a = "/trade-api/v2/markets/MARKET-A";
        let market_b = "/trade-api/v2/markets/MARKET-B";
        let archived_b = "/trade-api/v2/historical/markets/MARKET-B";

        let per_pass = if undecodable {
            peer.set_reply("markets", 200, serde_json::json!({}));
            [list, market_a, event, series, market_b]
        } else {
            peer.set_reply("markets/MARKET-B", 404, Value::Null);
            [list, event, series, market_b, archived_b]
        };

        let (mut client, mut events) = startup_client(&peer, &ids);

        client.connect().await.unwrap();

        assert_eq!(*peer.request_paths.lock().unwrap(), per_pass.repeat(2));

        for id in &ids {
            assert_eq!(definition(&mut events).await.id, *id);
        }

        assert!(events.try_recv().is_err());
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest::rstest]
#[case::list("markets", "failed to list Kalshi markets: HTTP 403")]
#[case::record(
    "events/EVENT-B",
    "stopped loading Kalshi markets: NO-MARKET.KALSHI (market not found), \
     MARKET-B.KALSHI (event EVENT-B read failed: HTTP 403)"
)]
#[tokio::test]
async fn connect_stops_on_a_failure_not_specific_to_one_record(
    #[case] forbidden_route: &str,
    #[case] expected: &str,
) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let peer = Peer::new().await;
        let ids = market_ids(&["NO-MARKET", "MARKET-B", "MARKET-C"]);
        peer.set_reply("markets/NO-MARKET", 404, Value::Null);
        peer.set_reply("historical/markets/NO-MARKET", 404, Value::Null);
        peer.set_event("MARKET-B", "EVENT-B");
        peer.set_reply(forbidden_route, 403, Value::Null);
        let (mut client, mut events) = startup_client(&peer, &ids);

        assert_eq!(client.connect().await.unwrap_err().to_string(), expected);

        let last_path = peer.request_paths.lock().unwrap().last().cloned().unwrap();
        assert!(
            last_path.starts_with(&format!("/trade-api/v2/{forbidden_route}?")),
            "{last_path}"
        );
        assert!(events.try_recv().is_err());
        assert!(client.is_disconnected());
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn blocked_command_is_canceled_without_emitting_a_response() {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut peer = Peer::new().await;
        peer.config.http_timeout_secs = 10;
        peer.revision.store(100, Ordering::SeqCst);
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let id = ids()[0];
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        let request =
            RequestInstrument::new(id, None, None, None, UUID4::new(), UnixNanos::from(1), None);
        client.request_instrument(request.clone()).unwrap();

        while peer.requests.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }

        client.stop().unwrap();
        tokio::time::timeout(Duration::from_secs(5), client.disconnect())
            .await
            .unwrap()
            .unwrap();
        assert!(events.try_recv().is_err());
        assert!(client.request_instrument(request).is_err());
        assert_eq!(peer.requests.load(Ordering::SeqCst), 1);
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unsupported_subscriptions_and_invalid_bootstrap_selection_fail_explicitly() {
    let peer = Peer::new().await;
    let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
    let id = ids()[0];
    assert_eq!(
        KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![],
            sender.clone().into()
        )
        .unwrap_err()
        .to_string(),
        "bootstrap markets must not be empty"
    );
    assert_eq!(
        KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id, id],
            sender.clone().into()
        )
        .unwrap_err()
        .to_string(),
        "duplicate bootstrap market"
    );
    let mut client = KalshiDataClient::new(
        *KALSHI_CLIENT_ID,
        peer.config.clone(),
        vec![id],
        sender.into(),
    )
    .unwrap();
    assert_eq!(
        client
            .subscribe_quotes(quotes(ids()[1]))
            .unwrap_err()
            .to_string(),
        "instrument is not a selected bootstrap market"
    );

    let command = SubscribeMarkPrices::new(
        id,
        Some(*KALSHI_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::from(1),
        None,
        None,
    );

    assert_eq!(
        client
            .subscribe_mark_prices(command)
            .unwrap_err()
            .to_string(),
        "Kalshi does not support subscribe_mark_prices"
    );
    assert_eq!(peer.requests.load(Ordering::SeqCst), 0);
}

fn fixture_books() -> Value {
    serde_json::from_str(include_str!("../../test_data/books.json")).unwrap()
}

fn snapshot_oracle() -> (BTreeMap<Decimal, Decimal>, BTreeMap<Decimal, Decimal>) {
    let snapshot = fixture_books()["snapshot"].clone();
    let mut bids = BTreeMap::new();
    let mut asks = BTreeMap::new();

    for row in snapshot["yes_dollars_fp"].as_array().unwrap() {
        bids.insert(
            row[0].as_str().unwrap().parse().unwrap(),
            row[1].as_str().unwrap().parse().unwrap(),
        );
    }

    for row in snapshot["no_dollars_fp"].as_array().unwrap() {
        asks.insert(
            row[0].as_str().unwrap().parse().unwrap(),
            row[1].as_str().unwrap().parse().unwrap(),
        );
    }

    (bids, asks)
}

fn ids() -> Vec<InstrumentId> {
    vec![
        parse_instrument_id("KXBTC15M-26OCT162345-45").unwrap(),
        parse_instrument_id("MARKET-B").unwrap(),
    ]
}

fn market_ids<S: AsRef<str>>(tickers: &[S]) -> Vec<InstrumentId> {
    tickers
        .iter()
        .map(|ticker| parse_instrument_id(ticker.as_ref()).unwrap())
        .collect()
}

fn startup_client(
    peer: &Peer,
    ids: &[InstrumentId],
) -> (
    KalshiDataClient,
    tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) {
    let mut config = peer.config.clone();
    // The second pass must finish within this limit at four reads a second
    config.ws_timeout_secs = 5;
    let (sender, events) = tokio::sync::mpsc::unbounded_channel();

    let client =
        KalshiDataClient::new(*KALSHI_CLIENT_ID, config, ids.to_vec(), sender.into()).unwrap();
    (client, events)
}

fn quotes(id: InstrumentId) -> SubscribeQuotes {
    SubscribeQuotes::new(
        id,
        Some(*KALSHI_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::from(2),
        None,
        None,
    )
}

fn trades(id: InstrumentId) -> SubscribeTrades {
    SubscribeTrades::new(
        id,
        Some(*KALSHI_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::from(3),
        None,
        None,
    )
}

async fn next_data_event(
    events: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>,
) -> DataEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("Timed out waiting for a Kalshi data event")
        .expect("Kalshi data event channel closed")
}

async fn definition(events: &mut tokio::sync::mpsc::UnboundedReceiver<DataEvent>) -> BinaryOption {
    let DataEvent::Data(Data::Instrument(instrument)) = next_data_event(events).await else {
        panic!("expected bootstrap definition before streaming");
    };

    let InstrumentAny::BinaryOption(instrument) = *instrument else {
        panic!("expected bootstrap definition before streaming");
    };

    instrument
}

#[rstest::rstest]
#[case::configured(None, None, Some(0))]
#[case::explicit(Some(1), None, Some(1))]
#[case::min_updated(None, Some("min_updated_ts"), None)]
#[case::max_updated(None, Some("max_updated_ts"), None)]
#[case::page_limit(None, Some("max_pages"), Some(0))]
#[case::status(None, Some("status"), Some(0))]
#[case::historical(None, Some("historical"), Some(0))]
#[tokio::test]
async fn bulk_instrument_requests_respect_configured_and_explicit_selection(
    #[case] requested: Option<usize>,
    #[case] filter: Option<&str>,
    #[case] expected: Option<usize>,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let peer = Peer::new().await;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let instruments = ids();
        let client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![instruments[0]],
            sender.into(),
        )
        .unwrap();

        let params = requested
            .map(|index| {
                Params::new([("tickers".into(), instruments[index].symbol.as_str().into())].into())
            })
            .or_else(|| {
                filter.map(|filter| {
                    let value = match filter {
                        "min_updated_ts" => serde_json::json!(0),
                        "max_updated_ts" => serde_json::json!(2_000_000_000_i64),
                        "max_pages" => serde_json::json!(1),
                        "status" => serde_json::json!("open"),
                        "historical" => serde_json::json!(true),
                        _ => unreachable!(),
                    };

                    Params::new([(filter.into(), value)].into())
                })
            });

        let request_id = UUID4::new();
        client
            .request_instruments(RequestInstruments::new(
                None,
                None,
                None,
                Some(*KALSHI_VENUE),
                request_id,
                UnixNanos::from(1),
                params.clone(),
            ))
            .unwrap();

        let response = loop {
            match events.recv().await.unwrap() {
                DataEvent::Response(DataResponse::Instruments(response)) => break response,
                DataEvent::Data(Data::Instrument(_)) => {}
                event => panic!("unexpected instrument response event: {event:?}"),
            }
        };

        let paths = peer.request_paths.lock().unwrap();
        let path = paths
            .iter()
            .find(|path| path.contains("/markets?"))
            .unwrap();

        if let Some(index) = expected {
            assert!(path.contains(&format!("tickers={}", instruments[index].symbol)));
        } else {
            assert!(!path.contains("tickers="));
        }

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.params, params);
        let mut actual: Vec<_> = response.data.iter().map(InstrumentAny::id).collect();
        actual.sort();
        let mut expected = expected.map_or(instruments.clone(), |index| vec![instruments[index]]);
        expected.sort();
        assert_eq!(actual, expected);
    })
    .await
    .unwrap();
}

#[rstest::rstest]
#[tokio::test]
async fn bounded_instrument_requests_reply_without_live_publication(
    #[values(false, true)] bulk: bool,
) {
    let peer = Peer::new().await;
    let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
    let instrument_id = ids()[0];
    let client = KalshiDataClient::new(
        *KALSHI_CLIENT_ID,
        peer.config.clone(),
        vec![instrument_id],
        sender.into(),
    )
    .unwrap();
    let request_id = UUID4::new();
    let start = Some(UnixNanos::default().to_datetime_utc());

    if bulk {
        client
            .request_instruments(RequestInstruments::new(
                start,
                None,
                None,
                Some(*KALSHI_VENUE),
                request_id,
                UnixNanos::from(1),
                None,
            ))
            .unwrap();
    } else {
        client
            .request_instrument(RequestInstrument::new(
                instrument_id,
                start,
                None,
                None,
                request_id,
                UnixNanos::from(1),
                None,
            ))
            .unwrap();
    }

    let event = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .unwrap()
        .unwrap();

    let (correlation_id, instruments) = match event {
        DataEvent::Response(DataResponse::Instruments(response)) if bulk => (
            response.correlation_id,
            response.data.iter().map(InstrumentAny::id).collect(),
        ),
        DataEvent::Response(DataResponse::Instrument(response)) if !bulk => {
            (response.correlation_id, vec![response.data.id()])
        }
        event => panic!("expected correlated instrument response, received {event:?}"),
    };

    assert_eq!(correlation_id, request_id);
    assert_eq!(instruments, [instrument_id]);
}

#[rstest::rstest]
#[case(false)]
#[case(true)]
#[tokio::test]
async fn venue_routed_requests_survive_connect_and_use_configured_source(#[case] bulk: bool) {
    tokio::time::timeout(Duration::from_secs(15), async {
        let mut peer = Peer::new().await;
        // The held request must outlive quota-limited lifecycle recovery
        peer.config.http_timeout_secs = 10;
        peer.config.ws_timeout_secs = 5;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let selected = ids();
        let configured_id = "KALSHI-ALT".into();
        let mut client = KalshiDataClient::new(
            configured_id,
            peer.config.clone(),
            selected.clone(),
            sender.into(),
        )
        .unwrap();
        peer.revision.store(100, Ordering::SeqCst);
        let request_id = UUID4::new();

        if bulk {
            client
                .request_instruments(RequestInstruments::new(
                    None,
                    None,
                    None,
                    Some(*KALSHI_VENUE),
                    request_id,
                    UnixNanos::from(1),
                    None,
                ))
                .unwrap();
        } else {
            client
                .request_instrument(RequestInstrument::new(
                    selected[0],
                    None,
                    None,
                    None,
                    request_id,
                    UnixNanos::from(2),
                    None,
                ))
                .unwrap();
        }

        peer.wait_requests(1).await;

        peer.revision.store(0, Ordering::SeqCst);
        client.connect().await.unwrap();

        for id in &selected {
            assert_eq!(definition(&mut events).await.id, *id);
        }

        peer.release.notify_waiters();

        loop {
            match events.recv().await.unwrap() {
                DataEvent::Response(DataResponse::Instrument(response)) => {
                    assert!(!bulk);
                    assert_eq!(response.client_id, configured_id);
                    assert_eq!(response.correlation_id, request_id);
                    assert_eq!(response.instrument_id, selected[0]);
                    break;
                }
                DataEvent::Response(DataResponse::Instruments(response)) => {
                    assert!(bulk);
                    assert_eq!(response.client_id, configured_id);
                    assert_eq!(response.correlation_id, request_id);
                    assert_eq!(response.venue, *KALSHI_VENUE);
                    assert_eq!(response.data.len(), selected.len());
                    break;
                }
                DataEvent::Data(Data::Instrument(_)) => {}
                event => panic!("unexpected request event {event:?}"),
            }
        }

        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn failed_websocket_connect_leaves_instrument_request_admission_open() {
    tokio::time::timeout(Duration::from_secs(5), async {
        let mut peer = Peer::new().await;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        peer.config.private_key = Some("invalid-test-key".into());
        let id = ids()[0];
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        assert!(client.connect().await.is_err());
        assert_eq!(definition(&mut events).await.id, id);
        peer.revision.store(1, Ordering::SeqCst);
        let request_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                id,
                None,
                None,
                None,
                request_id,
                UnixNanos::from(1),
                None,
            ))
            .unwrap();
        assert_eq!(definition(&mut events).await.id, id);

        let DataEvent::Response(DataResponse::Instrument(response)) = events.recv().await.unwrap()
        else {
            panic!("expected instrument response after failed connect");
        };

        assert_eq!(response.correlation_id, request_id);
        assert_eq!(response.client_id, *KALSHI_CLIENT_ID);
        assert!(client.is_disconnected());
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn in_flight_instrument_request_survives_fatal_lifecycle_recovery() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let peer = Peer::new().await;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let id = ids()[0];
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        client.connect().await.unwrap();
        assert_eq!(definition(&mut events).await.id, id);
        let baseline = peer.requests.load(Ordering::SeqCst);

        peer.revision.store(100, Ordering::SeqCst);
        let correlation_id = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                id,
                None,
                None,
                None,
                correlation_id,
                UnixNanos::from(1),
                None,
            ))
            .unwrap();
        peer.wait_requests(baseline + 1).await;

        peer.revision.store(99, Ordering::SeqCst);
        peer.actions
            .send((
                "raw".into(),
                serde_json::json!({
                    "type": "market_lifecycle_v2",
                    "sid": 1,
                    "seq": 1,
                    "msg": {
                        "market_ticker": id.symbol.as_str(),
                        "event_type": "activated",
                    },
                }),
            ))
            .unwrap();
        nautilus_common::testing::wait_until_async(
            || async { client.is_disconnected() },
            Duration::from_secs(3),
        )
        .await;
        assert_eq!(peer.requests.load(Ordering::SeqCst), baseline + 4);
        assert!(events.try_recv().is_err());

        peer.revision.store(1, Ordering::SeqCst);
        peer.release.notify_waiters();
        let instrument = definition(&mut events).await;
        assert_eq!(instrument.id, id);
        assert_eq!(instrument.description.unwrap().as_str(), "revision-1");

        let DataEvent::Response(DataResponse::Instrument(response)) = events.recv().await.unwrap()
        else {
            panic!("expected correlated REST instrument response");
        };

        assert_eq!(response.correlation_id, correlation_id);
        assert_eq!(response.client_id, *KALSHI_CLIENT_ID);
        assert_eq!(response.data.id(), id);
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn book_stream_recovers_gaps_without_false_multi_market_or_control_gaps() {
    tokio::time::timeout(Duration::from_secs(12), async {
        let mut peer = Peer::new().await;
        let mut ids = ids();
        ids.reverse();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            ids.clone(),
            sender.into(),
        )
        .unwrap();
        let mut checker = BookStreamChecker::new(BookType::L2_MBP, true);

        let members = vec![
            ids[0],
            parse_instrument_id("UNKNOWN-MARKET").unwrap(),
            ids[1],
        ];
        let error = client
            .subscribe_book_deltas(SubscribeBookDeltas::new(
                members,
                BookType::L2_MBP,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                true,
                None,
                None,
            ))
            .unwrap_err()
            .downcast::<SubscriptionError>()
            .unwrap();
        assert_eq!(error.instrument_ids_accepted, ids);
        assert_eq!(error.bar_types_accepted, vec![]);
        assert_eq!(
            error.source.to_string(),
            "instrument is not a selected bootstrap market"
        );

        for id in &ids {
            checker.open(*id);
        }

        client.connect().await.unwrap();
        let lifecycle = peer.command().await;
        assert_eq!(lifecycle["params"]["channels"][0], "market_lifecycle_v2");
        let command = peer.command().await;
        assert_eq!(command["params"]["use_yes_price"], true);
        assert_eq!(
            command["params"]["market_tickers"]
                .as_array()
                .unwrap()
                .len(),
            2
        );
        let mut snapshots = 0;
        let (bids, asks) = snapshot_oracle();

        while snapshots < 2 {
            if let DataEvent::Data(Data::BookDeltas(batch)) = events.recv().await.unwrap() {
                checker.apply(&batch).unwrap();
                checker
                    .verify(batch.instrument_id, 100, &bids, &asks)
                    .unwrap();
                snapshots += 1;
            }
        }

        client.subscribe_quotes(quotes(ids[0])).unwrap();
        assert_eq!(peer.command().await["params"]["channels"][0], "ticker");
        let stale = fixture_books()["steps"][0].clone();
        peer.actions
            .send((
                "raw".into(),
                serde_json::json!({
                    "type": "orderbook_delta",
                    "sid": 99,
                    "seq": 1,
                    "msg": stale
                }),
            ))
            .unwrap();
        peer.emit("ticker", ids[0], false);

        let DataEvent::Data(Data::Quote(tick)) = events.recv().await.unwrap() else {
            panic!("expected quote after the ignored stale frame");
        };

        assert_eq!(tick.instrument_id, ids[0]);
        assert!(events.try_recv().is_err());
        assert!(peer.commands.try_recv().is_err());

        let frame =
            serde_json::from_str::<Value>(include_str!("../../test_data/websocket_messages.json"))
                .unwrap()["stale_market_update"]
                .clone();
        peer.actions.send(("raw".into(), frame)).unwrap();
        let fixture: Value =
            serde_json::from_str(include_str!("../../test_data/books.json")).unwrap();

        for seq in [2, 1, 4] {
            let mut payload = fixture["steps"][0].clone();
            payload["market_ticker"] = ids[0].symbol.as_str().into();
            peer.actions
                .send((
                    "raw".into(),
                    serde_json::json!({"type":"orderbook_delta","sid":2,"seq":seq,"msg":payload}),
                ))
                .unwrap();
        }

        let DataEvent::Data(Data::BookDeltas(batch)) = events.recv().await.unwrap() else {
            panic!("expected one incremental");
        };

        assert_eq!(batch.sequence, 4);
        checker.apply(&batch).unwrap();
        assert!(peer.commands.try_recv().is_err());
        let mut payload = fixture["steps"][1].clone();
        payload["market_ticker"] = ids[1].symbol.as_str().into();
        peer.actions
            .send((
                "raw".into(),
                serde_json::json!({"type":"orderbook_delta","sid":2,"seq":6,"msg":payload}),
            ))
            .unwrap();
        let mut replacements = 0;
        while replacements < 2 {
            let command = peer.command().await;
            assert_eq!(command["cmd"], "update_subscription");
            assert_eq!(command["params"]["action"], "get_snapshot");

            let DataEvent::Data(Data::BookDeltas(batch)) = events.recv().await.unwrap() else {
                panic!("expected replacement snapshot");
            };

            assert!(RecordFlag::F_SNAPSHOT.matches(batch.flags));
            checker.apply(&batch).unwrap();
            checker
                .verify(batch.instrument_id, 100, &bids, &asks)
                .unwrap();
            replacements += 1;
        }

        client
            .unsubscribe_book_deltas(&UnsubscribeBookDeltas::new(
                ids.clone(),
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(2),
                None,
                None,
            ))
            .unwrap();

        for id in ids {
            checker.close(id);
        }

        let command = peer.command().await;
        assert_eq!(command["cmd"], "unsubscribe");
        assert!(events.try_recv().is_err());
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn unsupported_book_options_fail_before_io() {
    let peer = Peer::new().await;
    let (sender, _events) = tokio::sync::mpsc::unbounded_channel();
    let id = ids()[0];
    let mut client = KalshiDataClient::new(
        *KALSHI_CLIENT_ID,
        peer.config.clone(),
        vec![id],
        sender.into(),
    )
    .unwrap();

    for (book_type, depth) in [
        (BookType::L1_MBP, None),
        (BookType::L3_MBO, None),
        (BookType::L2_MBP, NonZeroUsize::new(1)),
    ] {
        let command = SubscribeBookDeltas::new(
            id,
            book_type,
            Some(*KALSHI_CLIENT_ID),
            None,
            UUID4::new(),
            UnixNanos::from(1),
            depth,
            true,
            None,
            None,
        );

        assert_eq!(
            client
                .subscribe_book_deltas(command)
                .unwrap_err()
                .to_string(),
            "Kalshi streams full L2 market-by-price books only"
        );
    }

    let params = Params::new([("unsupported".into(), true.into())].into());

    let command = SubscribeBookDeltas::new(
        id,
        BookType::L2_MBP,
        Some(*KALSHI_CLIENT_ID),
        None,
        UUID4::new(),
        UnixNanos::from(1),
        None,
        true,
        None,
        Some(params.clone()),
    );

    assert_eq!(
        client
            .subscribe_book_deltas(command)
            .unwrap_err()
            .to_string(),
        "Kalshi book subscription parameters are unsupported"
    );

    let request = RequestBookSnapshot::new(
        id,
        NonZeroUsize::new(101),
        None,
        UUID4::new(),
        UnixNanos::from(2),
        None,
    );

    assert_eq!(
        client
            .request_book_snapshot(request)
            .unwrap_err()
            .to_string(),
        "Kalshi REST book depth exceeds 100"
    );

    let request = RequestBookSnapshot::new(
        id,
        None,
        None,
        UUID4::new(),
        UnixNanos::from(2),
        Some(params),
    );

    assert_eq!(
        client
            .request_book_snapshot(request)
            .unwrap_err()
            .to_string(),
        "Kalshi book request parameters are unsupported"
    );
    assert_eq!(peer.requests.load(Ordering::SeqCst), 0);
}

#[rstest::rstest]
#[case::full(None)]
#[case::maximum(NonZeroUsize::new(100))]
#[tokio::test]
async fn rest_book_is_an_exact_correlated_response_without_stream_output(
    #[case] depth: Option<NonZeroUsize>,
) {
    tokio::time::timeout(Duration::from_secs(5), async {
        let peer = Peer::new().await;
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let id = ids()[0];
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        let correlation = UUID4::new();
        let response_client = ClientId::new("RESPONSE-CLIENT");

        let request = RequestBookSnapshot::new(
            id,
            depth,
            Some(response_client),
            correlation,
            UnixNanos::from(17),
            Some(Params::default()),
        );

        client.request_book_snapshot(request).unwrap();

        let DataEvent::Response(DataResponse::Book(response)) = events.recv().await.unwrap() else {
            panic!("expected book response");
        };

        let bids: Vec<_> = response.data.bids_as_map(None).into_iter().collect();
        let asks: Vec<_> = response.data.asks_as_map(None).into_iter().collect();
        assert_eq!(response.correlation_id, correlation);
        assert_eq!(response.client_id, response_client);
        assert_eq!(response.instrument_id, id);
        assert_eq!(response.start, None);
        assert_eq!(response.end, None);
        assert_eq!(response.params, Some(Params::default()));
        assert_eq!(response.data.instrument_id, id);
        assert_eq!(response.data.book_type, BookType::L2_MBP);
        assert_eq!(response.data.sequence, 0);
        assert_eq!(response.data.ts_last, response.ts_init);
        assert_eq!(response.data.update_count, 3);
        assert_eq!(
            bids,
            vec![("0.123456".parse().unwrap(), "7.25".parse().unwrap())]
        );
        assert_eq!(
            asks,
            vec![("0.713456".parse().unwrap(), "9.75".parse().unwrap())]
        );
        let book_paths: Vec<_> = peer
            .request_paths
            .lock()
            .unwrap()
            .iter()
            .filter(|path| path.contains("/orderbook?"))
            .cloned()
            .collect();
        assert_eq!(
            book_paths,
            vec![format!(
                "/trade-api/v2/markets/{}/orderbook?depth={}",
                id.symbol,
                depth.map_or(0, NonZeroUsize::get)
            )]
        );
        assert!(events.try_recv().is_err());
        assert!(!client.is_connected());
        client.dispose().unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn lifecycle_acknowledgment_recovers_a_settlement_missed_during_bootstrap() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut peer = Peer::new().await;
        peer.confirm.store(false, Ordering::SeqCst);
        let id = ids()[0];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client = KalshiDataClient::new(*KALSHI_CLIENT_ID, peer.config.clone(), vec![id], sender.into()).unwrap();
        client.subscribe_instrument_status(SubscribeInstrumentStatus::new(id, Some(*KALSHI_CLIENT_ID), None, UUID4::new(), UnixNanos::from(1), None, None)).unwrap();
        client.subscribe_instrument_close(SubscribeInstrumentClose::new(id, Some(*KALSHI_CLIENT_ID), None, UUID4::new(), UnixNanos::from(1), None, None)).unwrap();
        {
            let connect = client.connect(); tokio::pin!(connect);
            let command = tokio::select! {
                result = &mut connect => panic!("connect returned before subscription acknowledgment: {result:?}"),
                command = peer.command() => command,
            };
            assert_eq!(command["params"]["channels"][0], "market_lifecycle_v2");
            let values: Value = serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
            let mut final_market = values["definitions"]["settled"]["market"].clone();
            final_market["event_ticker"] = values["definitions"]["live"]["market"]["event_ticker"].clone();
            final_market["updated_time"] = "2026-10-17T03:45:02.123456Z".into();
            final_market["settlement_value_dollars"] = "0.330001".into();
            final_market["settlement_ts"] = "2026-10-17T03:45:01.987654Z".into();
            *peer.market.lock().unwrap() = Some(final_market);
            peer.actions.send(("raw".into(), serde_json::json!({"type":"subscribed","id":command["id"],"msg":{"channel":"market_lifecycle_v2","sid":1}}))).unwrap();
            connect.await.unwrap();
        }

        let mut closes = Vec::new(); let mut statuses = Vec::new(); let mut definitions = Vec::new();

        while let Ok(event) = events.try_recv() {
            match event {
                DataEvent::Data(Data::InstrumentClose(close)) => closes.push(close),
                DataEvent::Data(Data::InstrumentStatus(status)) => statuses.push(status),
                DataEvent::Data(Data::Instrument(instrument)) => {
                    let InstrumentAny::BinaryOption(instrument) = *instrument else {
                        panic!("unexpected lifecycle output");
                    };

                    definitions.push(instrument);
                }
                _ => panic!("unexpected lifecycle output"),
            }
        }

        assert_eq!(definitions.len(), 2);
        assert_eq!(definitions[1].id, id);
        assert_eq!(definitions[1].info.as_ref().unwrap()["market"]["status"], "finalized");
        assert_eq!(closes.len(), 1);
        assert_eq!(closes[0].instrument_id, id);
        assert_eq!(closes[0].close_price.as_decimal(), "0.330001".parse().unwrap());
        assert_eq!(closes[0].close_type, InstrumentCloseType::ContractExpired);
        assert_eq!(closes[0].ts_event.as_u64(), 1_792_208_701_987_654_000);
        assert_eq!(statuses.last().unwrap().action, MarketStatusAction::NotAvailableForTrading);
        assert_eq!(statuses.last().unwrap().reason.unwrap().as_str(), "finalized");
        client.disconnect().await.unwrap();
    }).await.unwrap();
}

#[tokio::test]
async fn lifecycle_notifications_filter_global_markets_and_preserve_newer_stream_state() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut peer = Peer::new().await;
        let values: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = values["definitions"]["live"]["market"].clone();
        market["close_time"] = "2099-01-01T00:00:00Z".into();
        market["latest_expiration_time"] = "2099-01-02T00:00:00Z".into();
        *peer.market.lock().unwrap() = Some(market);
        let id = ids()[0];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                id,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
            ))
            .unwrap();
        client.connect().await.unwrap();
        assert_eq!(
            peer.command().await["params"]["channels"][0],
            "market_lifecycle_v2"
        );

        while events.try_recv().is_ok() {}
        let frames: Value =
            serde_json::from_str(include_str!("../../test_data/lifecycle.json")).unwrap();
        let mut ignored = frames["frames"][2].clone();
        ignored["msg"]["market_ticker"] = "KXMVE-EXCLUDED".into();
        ignored["sid"] = 1.into();
        ignored["seq"] = 1.into();
        ignored["type"] = "market_lifecycle_v2".into();
        peer.actions.send(("raw".into(), ignored)).unwrap();
        let mut pause = frames["frames"][2].clone();
        pause["seq"] = 2.into();
        pause["sid"] = 1.into();
        pause["type"] = "market_lifecycle_v2".into();
        peer.actions.send(("raw".into(), pause.clone())).unwrap();

        let DataEvent::Data(Data::Instrument(_)) = events.recv().await.unwrap() else {
            panic!()
        };

        let DataEvent::Data(Data::InstrumentStatus(status)) = events.recv().await.unwrap() else {
            panic!()
        };

        assert_eq!(status.instrument_id, id);
        assert_eq!(status.action, MarketStatusAction::Pause);
        assert_eq!(status.reason.unwrap().as_str(), "inactive");
        assert_eq!(status.is_trading, Some(false));
        assert_eq!(status.is_quoting, Some(false));
        assert_eq!(
            status.ts_event.as_u64(),
            pause["sending_ts_ms"].as_u64().unwrap() * 1_000_000
        );
        peer.actions.send(("raw".into(), pause)).unwrap();
        peer.market.lock().unwrap().as_mut().unwrap()["status"] = "inactive".into();
        let correlation = UUID4::new();
        client
            .request_instrument(RequestInstrument::new(
                id,
                None,
                None,
                None,
                correlation,
                UnixNanos::from(7),
                None,
            ))
            .unwrap();

        match events.recv().await.unwrap() {
            DataEvent::Response(DataResponse::Instrument(response)) => {
                assert_eq!(response.correlation_id, correlation);
            }
            event => panic!("duplicate or stale lifecycle evidence emitted: {event:?}"),
        }

        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest::rstest]
#[case::same_sid(Some(("event_finalized", 5)), 0)]
#[case::contiguous(Some(("market_lifecycle_v2", 5)), 0)]
#[case::genuine_gap(None, 1)]
#[case::wrong_channel_sid(Some(("event_finalized", 6)), 1)]
#[tokio::test]
async fn event_finalized_preserves_lifecycle_sequence(
    #[case] middle: Option<(&str, u64)>,
    #[case] expected_refreshes: usize,
) {
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut peer = Peer::new().await;
        peer.confirm.store(false, Ordering::SeqCst);
        let id = ids()[0];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        client.subscribe_quotes(quotes(id)).unwrap();

        {
            let connect = client.connect();
            tokio::pin!(connect);

            for _ in 0..2 {
                let command = tokio::select! {
                    result = &mut connect => panic!("connected before subscription acknowledgments: {result:?}"),
                    command = peer.command() => command,
                };
                let channel = command["params"]["channels"][0].as_str().unwrap();
                let sid = match channel {
                    "market_lifecycle_v2" => 5,
                    "ticker" => 6,
                    _ => panic!("unexpected subscription: {command}"),
                };
                let acknowledgment = serde_json::json!({
                    "type": "subscribed", "id": command["id"],
                    "msg": {"channel": channel, "sid": sid},
                });
                peer.actions.send(("raw".into(), acknowledgment)).unwrap();
            }
            connect.await.unwrap();
        }

        assert_eq!(definition(&mut events).await.id, id);
        while events.try_recv().is_ok() {}
        let baseline = peer.request_paths.lock().unwrap().len();

        let seed = serde_json::json!({
            "type": "market_lifecycle_v2", "sid": 5, "seq": 10,
            "msg": {
                "market_ticker": "KXBTCD-26MAY2018-T10000",
                "event_type": "settled", "settled_ts": 1_669_149_841,
            },
        });
        let next = serde_json::json!({
            "type": "market_lifecycle_v2", "sid": 5, "seq": 12,
            "msg": {"market_ticker": "KXBTCD-27MAY2018-T10000", "event_type": "activated"},
        });
        peer.actions.send(("raw".into(), seed)).unwrap();

        if let Some((kind, sid)) = middle {
            let frame = if kind == "event_finalized" {
                let mut frame: Value =
                    serde_json::from_str(include_str!("../../test_data/event_finalized.json"))
                        .unwrap();
                frame["sid"] = sid.into();
                frame
            } else {
                let mut frame = next.clone();
                frame["seq"] = 11.into();
                frame
            };
            peer.actions.send(("raw".into(), frame)).unwrap();
        }
        peer.actions.send(("raw".into(), next)).unwrap();

        let frames: Value =
            serde_json::from_str(include_str!("../../test_data/market_data.json")).unwrap();
        let ticker = serde_json::json!({
            "type": "ticker", "sid": 6, "seq": 1, "msg": frames["ticker"],
        });
        peer.actions.send(("raw".into(), ticker)).unwrap();
        loop {
            match events.recv().await.unwrap() {
                DataEvent::Data(Data::Quote(quote)) => {
                    assert_eq!(quote.instrument_id, id);
                    break;
                }
                DataEvent::Data(Data::Instrument(_)) => {}
                event => panic!("unexpected event before quote: {event:?}"),
            }
        }

        // The REST request can arrive after the quote because recovery runs asynchronously
        let _ = tokio::time::timeout(Duration::from_secs(1), peer.wait_requests(baseline + 1)).await;
        let market_path = format!("/trade-api/v2/markets/{}", id.symbol);
        let refreshes = peer.request_paths.lock().unwrap()[baseline..]
            .iter()
            .filter(|path| path.as_str() == market_path)
            .count();
        client.disconnect().await.unwrap();
        assert_eq!(refreshes, expected_refreshes, "lifecycle recovery refreshes");
    })
    .await
    .unwrap();
}

#[rstest::rstest]
#[case::sequence_gap(false)]
#[case::reconnect(true)]
#[tokio::test]
async fn missed_lifecycle_settlement_recovers_from_rest(#[case] reconnect: bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        let mut peer = Peer::new().await;
        let values: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = values["definitions"]["live"]["market"].clone();
        market["close_time"] = "2099-01-01T00:00:00Z".into();
        market["latest_expiration_time"] = "2099-01-02T00:00:00Z".into();
        *peer.market.lock().unwrap() = Some(market.clone());
        let id = ids()[0];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id],
            sender.into(),
        )
        .unwrap();
        client
            .subscribe_instrument_close(SubscribeInstrumentClose::new(
                id,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
            ))
            .unwrap();
        client.connect().await.unwrap();
        assert_eq!(
            peer.command().await["params"]["channels"][0],
            "market_lifecycle_v2"
        );
        assert!(matches!(
            events.try_recv().unwrap(),
            DataEvent::Data(Data::Instrument(_))
        ));
        assert!(events.try_recv().is_err());
        market["status"] = "finalized".into();
        market["updated_time"] = "2026-10-17T03:45:02.123456Z".into();
        market["settlement_value_dollars"] = "0.67".into();
        market["settlement_ts"] = "2026-10-17T03:45:01.987654Z".into();
        *peer.market.lock().unwrap() = Some(market);

        if reconnect {
            client.stop().unwrap();
            client.connect().await.unwrap();
            assert_eq!(
                peer.command().await["params"]["channels"][0],
                "market_lifecycle_v2"
            );
        } else {
            let frames: Value =
                serde_json::from_str(include_str!("../../test_data/lifecycle.json")).unwrap();

            for seq in [1, 3] {
                let mut frame = frames["frames"][2].clone();
                frame["sid"] = 1.into();
                frame["seq"] = seq.into();
                frame["type"] = "market_lifecycle_v2".into();
                frame["msg"]["market_ticker"] = "UNSELECTED-MARKET".into();
                peer.actions.send(("raw".into(), frame)).unwrap();
            }
        }

        let definition = definition(&mut events).await;

        let DataEvent::Data(Data::InstrumentClose(close)) = events.recv().await.unwrap() else {
            panic!()
        };

        assert_eq!(definition.id, id);
        assert_eq!(
            definition.info.as_ref().unwrap()["market"]["status"],
            "finalized"
        );
        assert_eq!(close.instrument_id, id);
        assert_eq!(close.close_price.as_decimal(), "0.67".parse().unwrap());
        assert_eq!(close.close_type, InstrumentCloseType::ContractExpired);
        assert_eq!(close.ts_event.as_u64(), 1_792_208_701_987_654_000);
        assert!(events.try_recv().is_err());
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reconnect_fails_explicitly_when_fresh_metadata_is_unavailable() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let peer = Peer::new().await;
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = fixtures["definitions"]["live"]["market"].clone();
        market["updated_time"] = "2026-10-17T03:45:02Z".into();
        *peer.market.lock().unwrap() = Some(market.clone());
        let id = parse_instrument_id("KXBTC15M-26OCT170345-45").unwrap();
        let other = parse_instrument_id("MARKET-B").unwrap();
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            vec![id, other],
            sender.into(),
        )
        .unwrap();
        client.connect().await.unwrap();
        client.disconnect().await.unwrap();
        assert_eq!(definition(&mut events).await.id, id);
        assert_eq!(definition(&mut events).await.id, other);
        assert!(events.try_recv().is_err());
        market["updated_time"] = "2026-10-17T03:45:01Z".into();
        *peer.market.lock().unwrap() = Some(market);
        assert_eq!(
            client.connect().await.unwrap_err().to_string(),
            "failed to load Kalshi markets: \
             KXBTC15M-26OCT170345-45.KALSHI (fresh instrument metadata is unavailable during recovery), \
             MARKET-B.KALSHI (fresh instrument metadata is unavailable during recovery)"
        );
        assert!(client.is_disconnected());
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                id,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(2),
                None,
                None,
            ))
            .unwrap();
        assert!(
            events.try_recv().is_err(),
            "failed recovery must not retain metadata for immediate status publication"
        );
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn reconnect_with_one_stale_market_publishes_nothing() {
    tokio::time::timeout(Duration::from_secs(8), async {
        let peer = Peer::new().await;
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = fixtures["definitions"]["live"]["market"].clone();
        market["updated_time"] = "2026-10-17T03:45:02Z".into();
        *peer.market.lock().unwrap() = Some(market.clone());
        let mut current = market.clone();
        current["ticker"] = "MARKET-A".into();
        peer.set_reply(
            "markets/MARKET-A",
            200,
            serde_json::json!({"market": current}),
        );
        let ids = market_ids(&["MARKET-A", "MARKET-B"]);
        let (mut client, mut events) = startup_client(&peer, &ids);
        client.connect().await.unwrap();
        client.disconnect().await.unwrap();

        for id in &ids {
            assert_eq!(definition(&mut events).await.id, *id);
        }

        assert!(events.try_recv().is_err());
        market["updated_time"] = "2026-10-17T03:45:01Z".into();
        *peer.market.lock().unwrap() = Some(market);

        assert_eq!(
            client.connect().await.unwrap_err().to_string(),
            "failed to load Kalshi markets: \
             MARKET-B.KALSHI (fresh instrument metadata is unavailable during recovery)"
        );
        assert!(events.try_recv().is_err());
        assert!(client.is_disconnected());
        client
            .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                ids[0],
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(2),
                None,
                None,
            ))
            .unwrap();
        assert!(events.try_recv().is_err());
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest::rstest]
#[case::quotes(true)]
#[case::trades(false)]
#[tokio::test]
async fn market_batches_preserve_demand_and_report_partial_acceptance(#[case] quotes: bool) {
    tokio::time::timeout(Duration::from_secs(8), async {
        let peer = Peer::new().await;
        let selected = ids();
        let first = selected[0];
        let second = selected[1];
        let unknown = parse_instrument_id("MARKET-C").unwrap();
        let members = vec![first, unknown, second, first];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            selected.clone(),
            sender.into(),
        )
        .unwrap();

        let result = if quotes {
            client.subscribe_trades(trades(second)).unwrap();
            client.subscribe_quotes(SubscribeQuotes::new(
                members,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
            ))
        } else {
            client.subscribe_quotes(self::quotes(second)).unwrap();
            client.subscribe_trades(SubscribeTrades::new(
                members,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
            ))
        };

        let error = result.unwrap_err().downcast::<SubscriptionError>().unwrap();
        assert_eq!(error.instrument_ids_accepted, selected);
        assert_eq!(error.bar_types_accepted, vec![]);
        assert_eq!(
            error.source.to_string(),
            "instrument is not a selected bootstrap market"
        );

        client.connect().await.unwrap();

        for id in &selected {
            assert_eq!(definition(&mut events).await.id, *id);
        }

        let channel = if quotes { "ticker" } else { "trade" };
        let other_channel = if quotes { "trade" } else { "ticker" };

        for id in &selected {
            peer.emit(channel, *id, false);

            match events.recv().await.unwrap() {
                DataEvent::Data(Data::Quote(tick)) if quotes => assert_eq!(tick.instrument_id, *id),
                DataEvent::Data(Data::Trade(tick)) if !quotes => {
                    assert_eq!(tick.instrument_id, *id);
                }
                event => panic!("unexpected event: {event:?}"),
            }
        }

        peer.emit(other_channel, first, false);
        peer.emit(other_channel, second, false);

        match events.recv().await.unwrap() {
            DataEvent::Data(Data::Trade(tick)) if quotes => assert_eq!(tick.instrument_id, second),
            DataEvent::Data(Data::Quote(tick)) if !quotes => assert_eq!(tick.instrument_id, second),
            event => panic!("unexpected event: {event:?}"),
        }

        if quotes {
            client
                .unsubscribe_quotes(&UnsubscribeQuotes::new(
                    selected.clone(),
                    Some(*KALSHI_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::from(2),
                    None,
                    None,
                ))
                .unwrap();
        } else {
            client
                .unsubscribe_trades(&UnsubscribeTrades::new(
                    selected.clone(),
                    Some(*KALSHI_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::from(2),
                    None,
                    None,
                ))
                .unwrap();
        }

        for id in &selected {
            peer.emit(channel, *id, false);
        }

        // The other channel proves that all preceding frames were consumed without publication
        peer.emit(other_channel, second, false);

        match events.recv().await.unwrap() {
            DataEvent::Data(Data::Trade(tick)) if quotes => assert_eq!(tick.instrument_id, second),
            DataEvent::Data(Data::Quote(tick)) if !quotes => assert_eq!(tick.instrument_id, second),
            event => panic!("unexpected event after unsubscribe: {event:?}"),
        }

        assert!(events.try_recv().is_err());
        client.disconnect().await.unwrap();
    })
    .await
    .unwrap();
}

#[rstest::rstest]
#[case::status_subscribe(false, false)]
#[case::status_unsubscribe(false, true)]
#[case::close_subscribe(true, false)]
#[case::close_unsubscribe(true, true)]
#[tokio::test]
async fn lifecycle_batches_report_partial_acceptance_and_preserve_demand(
    #[case] close: bool,
    #[case] unsubscribe: bool,
) {
    tokio::time::timeout(Duration::from_secs(8), async {
        let peer = Peer::new().await;
        let fixtures: Value =
            serde_json::from_str(include_str!("../../test_data/instruments.json")).unwrap();
        let mut market = fixtures["definitions"]["settled"]["market"].clone();
        market["event_ticker"] = fixtures["definitions"]["live"]["event"]["event_ticker"].clone();
        *peer.market.lock().unwrap() = Some(market);
        let selected = vec![
            parse_instrument_id("MARKET-A").unwrap(),
            parse_instrument_id("MARKET-B").unwrap(),
        ];
        let unknown = parse_instrument_id("MARKET-C").unwrap();
        let members = vec![selected[0], unknown, selected[1]];
        let (sender, mut events) = tokio::sync::mpsc::unbounded_channel();
        let mut client = KalshiDataClient::new(
            *KALSHI_CLIENT_ID,
            peer.config.clone(),
            selected.clone(),
            sender.into(),
        )
        .unwrap();

        if unsubscribe {
            if close {
                client
                    .subscribe_instrument_close(SubscribeInstrumentClose::new(
                        selected.clone(),
                        Some(*KALSHI_CLIENT_ID),
                        None,
                        UUID4::new(),
                        UnixNanos::from(1),
                        None,
                        None,
                    ))
                    .unwrap();
            } else {
                client
                    .subscribe_instrument_status(SubscribeInstrumentStatus::new(
                        selected.clone(),
                        Some(*KALSHI_CLIENT_ID),
                        None,
                        UUID4::new(),
                        UnixNanos::from(1),
                        None,
                        None,
                    ))
                    .unwrap();
            }
        }

        let result = match (close, unsubscribe) {
            (false, false) => client.subscribe_instrument_status(SubscribeInstrumentStatus::new(
                members,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
            )),
            (true, false) => client.subscribe_instrument_close(SubscribeInstrumentClose::new(
                members,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(1),
                None,
                None,
            )),
            (false, true) => {
                client.unsubscribe_instrument_status(&UnsubscribeInstrumentStatus::new(
                    members,
                    Some(*KALSHI_CLIENT_ID),
                    None,
                    UUID4::new(),
                    UnixNanos::from(2),
                    None,
                    None,
                ))
            }
            (true, true) => client.unsubscribe_instrument_close(&UnsubscribeInstrumentClose::new(
                members,
                Some(*KALSHI_CLIENT_ID),
                None,
                UUID4::new(),
                UnixNanos::from(2),
                None,
                None,
            )),
        };

        let error = result.unwrap_err().downcast::<SubscriptionError>().unwrap();
        client.connect().await.unwrap();
        client.disconnect().await.unwrap();

        let mut received = Vec::new();

        while let Ok(event) = events.try_recv() {
            match event {
                DataEvent::Data(Data::InstrumentStatus(status)) => {
                    assert!(!close);
                    received.push(status.instrument_id);
                }
                DataEvent::Data(Data::InstrumentClose(value)) => {
                    assert!(close);
                    received.push(value.instrument_id);
                }
                DataEvent::Data(Data::Instrument(_)) => {}
                event => panic!("unexpected event: {event:?}"),
            }
        }

        assert_eq!(error.instrument_ids_accepted, selected);
        assert_eq!(error.bar_types_accepted, vec![]);
        assert_eq!(
            error.source.to_string(),
            "instrument is not a selected bootstrap market"
        );
        assert_eq!(received, if unsubscribe { vec![] } else { selected });
    })
    .await
    .unwrap();
}
