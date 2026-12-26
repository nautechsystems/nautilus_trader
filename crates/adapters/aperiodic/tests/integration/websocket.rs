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

use std::{cell::RefCell, future::Future, rc::Rc, sync::Arc, time::Duration};

use futures_util::{SinkExt, StreamExt};
use jiff::tz::TimeZone;
use nautilus_aperiodic::{
    config::AperiodicDataClientConfig,
    data::AperiodicDataClient,
    data_types::{
        AperiodicAggregate, AperiodicDataset, AperiodicFlow, AperiodicOhlcv, AperiodicRowSource,
        AperiodicValue,
    },
    instruments::AperiodicInstrument,
    series::{AperiodicChannel, AperiodicClock, AperiodicInterval, AperiodicSeries},
};
use nautilus_common::{
    actor::{
        DataActor, DataActorConfig, DataActorCore,
        registry::{deregister_actor, get_actor_unchecked, register_actor},
    },
    cache::Cache,
    clients::DataClient,
    clock::{Clock, VirtualClock},
    component::Component,
    live::dst::time,
    messages::{
        DataEvent,
        data::{SubscribeCommand, SubscribeCustomData, UnsubscribeCustomData},
    },
    msgbus::{self, ShareableMessageHandler, switchboard::get_custom_topic},
    nautilus_actor,
    runner::{SyncDataCommandSender, drain_data_cmd_queue, set_data_cmd_sender},
};
use nautilus_core::{
    Params, UUID4, UnixNanos, consts::NAUTILUS_USER_AGENT, string::secret::SecretString,
    time::get_atomic_clock_realtime,
};
use nautilus_data::{client::DataClientAdapter, engine::DataEngine};
use nautilus_model::{
    data::{CustomData, Data, HasTsInit},
    identifiers::{ActorId, ClientId, TraderId},
};
use nautilus_network::dst::net::{TcpListener, TcpStream};
#[cfg(all(feature = "simulation", madsim))]
use rstest::rstest;
use rust_decimal::Decimal;
use serde_json::{Value, json, value::RawValue};
use tokio::io::AsyncReadExt;
use tokio_tungstenite::{
    WebSocketStream, accept_hdr_async,
    tungstenite::{
        Message,
        handshake::server::{Request, Response},
    },
};

use super::history;

const INSTRUMENT: AperiodicInstrument = AperiodicInstrument::BinanceBtcUsdt;
const OHLCV: AperiodicDataset = AperiodicDataset::Ohlcv;
const FLOW: AperiodicDataset = AperiodicDataset::Flow;
const OHLCV_CHANNEL: &str = "ohlcv.binance-futures.1m";
const FLOW_CHANNEL: &str = "flow.binance-futures.1m";
const START: u64 = 1_578_000_060_000_000;
const MINUTE: u64 = 60_000_000;
const TEST_TIMEOUT: Duration = Duration::from_secs(5);

type Socket = WebSocketStream<TcpStream>;
type Events = tokio::sync::mpsc::UnboundedReceiver<DataEvent>;

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_all_symbols_denial_preserves_existing_exact_grant() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let mut socket = accept(&listener).await;
    let exact = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &exact, &[OHLCV_CHANNEL], &[]).await;

    let (wide, _) = channel_commands(None);
    client.subscribe(wide).unwrap();
    let id = wide_command(&mut socket, None).await;
    let eth_symbol = "perpetual-ETH-USDT:USDT";
    let eth_type = AperiodicSeries::new(
        OHLCV,
        "binance-futures",
        eth_symbol,
        AperiodicInterval::Minute1,
        AperiodicClock::Arrival,
    )
    .unwrap()
    .data_type();
    let since = START / 1_000;
    let mut add_eth = subscription(OHLCV);
    add_eth.data_type = eth_type.clone();
    add_eth.params = Some(Params::new([("since".into(), json!(since))].into()));
    client.subscribe(add_eth).unwrap();
    send(
        &mut socket,
        &json!({
            "op": "subscribed", "id": id, "channels": [],
            "rejected": [{"channel": OHLCV_CHANNEL, "code": "limit_exceeded"}],
        })
        .to_string(),
    )
    .await;
    let frames = frames();
    let btc = frames[4].get();
    let eth = btc.replace("perpetual-BTC-USDT:USDT", eth_symbol);
    send(&mut socket, &eth).await;
    send(&mut socket, btc).await;
    assert_event(&mut events, OHLCV, START).await;
    let eth_id = wire_command(
        &mut socket,
        "subscribe",
        json!([{
            "dataset": "ohlcv", "exchange": "binance-futures", "interval": "1m",
            "symbols": [eth_symbol], "since": since,
        }]),
    )
    .await;
    reply(&mut socket, "subscribed", &eth_id, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &replay_frame(OHLCV_CHANNEL, START, &eth)).await;
    replay_finished(&mut socket, &eth_id, OHLCV_CHANNEL, since).await;
    let row = next_data(&mut events).await;
    assert_eq!(row.data_type, eth_type);
    assert_eq!(row.data.ts_event().as_u64(), (START + MINUTE) * 1_000);
    assert_eq!(
        row.data
            .as_any()
            .downcast_ref::<AperiodicAggregate>()
            .unwrap()
            .source,
        AperiodicRowSource::Replay,
    );

    client.unsubscribe(&unsubscription(OHLCV)).unwrap();
    let retire = command(&mut socket, "unsubscribe", &["ohlcv"]).await;
    reply(&mut socket, "unsubscribed", &retire, &[OHLCV_CHANNEL], &[]).await;
    let mut retry = subscription(OHLCV);
    retry.params = Some(Params::new([("since".into(), json!(since))].into()));
    client.subscribe(retry).unwrap();
    let id = replay_command(&mut socket, &[("ohlcv", since)]).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &replay_frame(OHLCV_CHANNEL, START, btc)).await;
    replay_finished(&mut socket, &id, OHLCV_CHANNEL, since).await;
    assert_event(&mut events, OHLCV, START).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_all_symbols_widen_replay_and_restore_exact_demand() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    let since = START / 1_000;
    let earlier = START - MINUTE;
    let wide_since = earlier / 1_000;
    let mut btc_subscription = subscription(OHLCV);
    btc_subscription.params = Some(Params::new([("since".into(), json!(since))].into()));
    client.subscribe(btc_subscription).unwrap();
    let (wide, drop_wide) = channel_commands(Some(wide_since));
    client.subscribe(wide).unwrap();
    let mut socket = accept(&listener).await;
    let exact = replay_command(&mut socket, &[("ohlcv", since)]).await;
    reply(&mut socket, "subscribed", &exact, &[OHLCV_CHANNEL], &[]).await;
    let frames = frames();
    let btc = frames[4].get();
    let eth_symbol = "perpetual-ETH-USDT:USDT";
    let eth = btc.replace("perpetual-BTC-USDT:USDT", eth_symbol);
    let next = START + MINUTE;
    let btc_next = candle_at(btc, next);
    let eth_next = candle_at(&eth, next);
    send(&mut socket, &replay_frame(OHLCV_CHANNEL, START, btc)).await;
    replay_finished(&mut socket, &exact, OHLCV_CHANNEL, since).await;
    assert_event(&mut events, OHLCV, START).await;

    let id = wide_command(&mut socket, Some(wide_since)).await;
    let eth_type = AperiodicSeries::new(
        OHLCV,
        "binance-futures",
        eth_symbol,
        AperiodicInterval::Minute1,
        AperiodicClock::Arrival,
    )
    .unwrap()
    .data_type();
    let mut add_eth = subscription(OHLCV);
    add_eth.data_type = eth_type.clone();
    add_eth.params = Some(Params::new([("since".into(), json!(since))].into()));
    client.subscribe(add_eth).unwrap();
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    send(
        &mut socket,
        &replay_frame(OHLCV_CHANNEL, earlier, &candle_at(btc, earlier)),
    )
    .await;
    send(&mut socket, &replay_frame(OHLCV_CHANNEL, START, btc)).await;
    send(&mut socket, &btc_next).await;
    for row in [&btc_next, &eth_next] {
        send(&mut socket, &replay_frame(OHLCV_CHANNEL, next, row)).await;
    }

    replay_finished(&mut socket, &id, OHLCV_CHANNEL, wide_since).await;

    let btc_row = next_data(&mut events).await;
    assert_eq!(btc_row.data_type, OHLCV.data_type(INSTRUMENT));
    assert_eq!(btc_row.data.ts_event().as_u64(), (next + MINUTE) * 1_000);
    assert_eq!(
        btc_row
            .data
            .as_any()
            .downcast_ref::<AperiodicOhlcv>()
            .unwrap()
            .source,
        AperiodicRowSource::Replay,
    );
    let eth_row = next_data(&mut events).await;
    assert_eq!(eth_row.data_type, eth_type);
    assert_eq!(eth_row.data.ts_event().as_u64(), (next + MINUTE) * 1_000);
    assert_eq!(
        eth_row
            .data
            .as_any()
            .downcast_ref::<AperiodicAggregate>()
            .unwrap()
            .source,
        AperiodicRowSource::Replay,
    );

    client.unsubscribe(&drop_wide).unwrap();
    let leave = wire_command(&mut socket, "unsubscribe", json!([OHLCV_CHANNEL])).await;
    let pending_open = next + MINUTE;
    send(&mut socket, &candle_at(btc, pending_open)).await;
    assert_event(&mut events, OHLCV, pending_open).await;
    reply(&mut socket, "unsubscribed", &leave, &[OHLCV_CHANNEL], &[]).await;

    let restored = pending_open + MINUTE;

    for (symbol, row, open) in [
        ("perpetual-BTC-USDT:USDT", btc, pending_open),
        (eth_symbol, eth.as_str(), next),
    ] {
        let id = wire_command(
            &mut socket,
            "subscribe",
            json!([{
                "dataset": "ohlcv", "exchange": "binance-futures", "interval": "1m",
                "symbols": [symbol], "since": open / 1_000,
            }]),
        )
        .await;
        reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
        send(
            &mut socket,
            &replay_frame(OHLCV_CHANNEL, restored, &candle_at(row, restored)),
        )
        .await;
        replay_finished(&mut socket, &id, OHLCV_CHANNEL, restored / 1_000).await;
    }

    assert_event(&mut events, OHLCV, restored).await;
    let restored_eth = next_data(&mut events).await;
    assert_eq!(restored_eth.data_type, eth_type);
    assert_eq!(
        restored_eth.data.ts_event().as_u64(),
        (restored + MINUTE) * 1_000
    );
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_all_symbols_reconnect_from_earliest_series_and_keep_buffered_rows() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    let (wide, _) = channel_commands(None);
    client.subscribe(wide).unwrap();
    let mut socket = accept(&listener).await;
    let id = wide_command(&mut socket, None).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    let frames = frames();
    let btc = frames[4].get();
    let eth_symbol = "perpetual-ETH-USDT:USDT";
    let eth = btc.replace("perpetual-BTC-USDT:USDT", eth_symbol);
    let next = START + MINUTE;
    let eth_next = candle_at(&eth, next);
    send(&mut socket, btc).await;
    send(&mut socket, &eth_next).await;
    assert_event(&mut events, OHLCV, START).await;
    let eth_type = next_data(&mut events).await.data_type;
    assert_eq!(
        eth_type.metadata().unwrap().get_str("symbol"),
        Some(eth_symbol)
    );
    socket.close(None).await.unwrap();
    drop(socket);

    let mut socket = accept(&listener).await;
    let id = wide_command(&mut socket, Some(START / 1_000)).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    send(
        &mut socket,
        &replay_frame(OHLCV_CHANNEL, next, &candle_at(btc, next)),
    )
    .await;
    socket.close(None).await.unwrap();
    drop(socket);

    let mut socket = accept(&listener).await;
    let id = wide_command(&mut socket, Some(START / 1_000)).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &replay_frame(OHLCV_CHANNEL, START, btc)).await;
    send(&mut socket, &replay_frame(OHLCV_CHANNEL, next, &eth_next)).await;
    let last = next + MINUTE;
    send(&mut socket, &candle_at(&eth, last)).await;
    replay_finished(&mut socket, &id, OHLCV_CHANNEL, START / 1_000).await;
    assert_event(&mut events, OHLCV, next).await;
    let row = next_data(&mut events).await;
    assert_eq!(row.data_type, eth_type);
    assert_eq!(row.data.ts_event().as_u64(), (last + MINUTE) * 1_000);
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_live_filters_two_atlas_symbols_on_one_channel() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    let symbols = ["perpetual-BTC-USDC:USDC", "perpetual-XYZ:TSLA-USDC:USDC"];

    let series = symbols.map(|symbol| {
        AperiodicSeries::new(
            AperiodicDataset::Vtwap,
            "hyperliquid-perps",
            symbol,
            AperiodicInterval::Seconds30,
            AperiodicClock::Arrival,
        )
        .unwrap()
    });

    let channel = "vtwap.hyperliquid-perps.30s";
    let mut first = subscription(OHLCV);
    first.data_type = series[0].data_type();
    first.venue = None;
    let mut second = first.clone();
    second.data_type = series[1].data_type();
    client.subscribe(first.clone()).unwrap();
    client.subscribe(second).unwrap();
    let mut socket = accept(&listener).await;
    for symbol in symbols {
        let Message::Text(text) = message(&mut socket).await else {
            panic!("expected subscription command");
        };

        let command: Value = serde_json::from_str(&text).unwrap();
        let id = command["id"].as_str().unwrap();
        assert_eq!(
            command,
            json!({
                "op": "subscribe", "id": id, "channels": [{
                    "dataset": "vtwap", "exchange": "hyperliquid-perps", "interval": "30s", "symbols": [symbol],
                }],
            })
        );
        reply(&mut socket, "subscribed", id, &[channel], &[]).await;
    }

    for symbol in symbols {
        send(&mut socket, &format!(
            r#"{{"channel":"{channel}","data":{{"exchange":31,"symbol":"{symbol}","interval":"30s","timestamp_type":"true","time":{START},"day":"2020-01-02","vwap":101.000000000000000001,"twap":null}}}}"#
        )).await;
    }

    for series in series {
        let data = next_data(&mut events).await;
        let payload = data
            .data
            .as_any()
            .downcast_ref::<AperiodicAggregate>()
            .unwrap();
        assert_eq!(data.data_type, series.data_type());
        assert_eq!(payload.ts_open, UnixNanos::from(START * 1_000));
        assert_eq!(
            payload.ts_event,
            UnixNanos::from((START + 30_000_000) * 1_000)
        );
        assert_eq!(
            payload.fields,
            [
                (
                    "vwap".into(),
                    Some(AperiodicValue::Decimal(
                        Decimal::from_str_exact("101.000000000000000001").unwrap(),
                    ))
                ),
                ("twap".into(), None),
            ]
            .into()
        );
    }

    drop(socket);
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_live_series_reach_custom_data_topics() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    let id = client.client_id();
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let mut engine = DataEngine::new(clock, Rc::new(RefCell::new(Cache::default())), None);
    engine.register_client(
        DataClientAdapter::new(id, None, true, true, Box::new(client)),
        None,
    );

    let delivered = Rc::new(RefCell::new(Vec::new()));
    for dataset in [OHLCV, FLOW] {
        let recorded = Rc::clone(&delivered);
        let topic = get_custom_topic(&dataset.data_type(INSTRUMENT));
        msgbus::subscribe_any(
            topic.into(),
            ShareableMessageHandler::from_typed(move |data: &CustomData| {
                recorded.borrow_mut().push(data.clone());
            }),
            None,
        );

        engine
            .execute_subscribe(SubscribeCommand::Data(subscription(dataset)))
            .unwrap();
    }

    let mut socket = accept(&listener).await;
    let request = command(&mut socket, "subscribe", &["ohlcv", "flow"]).await;
    let frames = frames();
    let before = get_atomic_clock_realtime().get_time_ns();
    send(&mut socket, frames[4].get()).await;
    reply(
        &mut socket,
        "subscribed",
        &request,
        &[OHLCV_CHANNEL, FLOW_CHANNEL],
        &[],
    )
    .await;
    socket
        .send(Message::Ping(b"aperiodic".as_slice().into()))
        .await
        .unwrap();
    assert_eq!(
        message(&mut socket).await,
        Message::Pong(b"aperiodic".as_slice().into())
    );

    for index in [1, 2, 3, 5, 6, 7, 9] {
        send(&mut socket, frames[index].get()).await;
    }

    send(&mut socket, r#"{"op":"unknown","data":[]}"#).await;
    send(&mut socket, r#"{"broken"#).await;
    for (from, to) in [
        ("perpetual-BTC-USDT:USDT", "perpetual-ETH-USDT:USDT"),
        (r#""exchange": 11"#, r#""exchange": 10"#),
        (r#""interval": "1m"#, r#""interval": "5m"#),
        (r#""timestamp_type": "true"#, r#""timestamp_type": true"#),
        (
            r#""timestamp_type": "true"#,
            r#""timestamp_type": "exchange"#,
        ),
        ("1578000060000000", "1578000000000"),
        ("2020-01-02", "2020-01-01"),
    ] {
        send(&mut socket, &frames[4].get().replace(from, to)).await;
    }

    let future =
        at_open(frames[4].get(), 4_200_000_000_000_000).replace("2020-01-02", "2103-02-04");
    send(&mut socket, &future).await;

    let exact = frames[4].get().replace("101.1", "101.10000000000000000001");
    send(&mut socket, &exact).await;
    send(&mut socket, &exact).await;
    send(&mut socket, &at_open(frames[4].get(), START - MINUTE)).await;
    send(&mut socket, &frames[8].get().replace("-0.625", "null")).await;

    let ohlcv = next_data(&mut events).await;
    let flow = next_data(&mut events).await;
    let after = get_atomic_clock_realtime().get_time_ns();
    engine.process_data(Data::Custom(ohlcv.clone()));
    engine.process_data(Data::Custom(flow.clone()));
    assert_eq!(*delivered.borrow(), [ohlcv.clone(), flow.clone()]);
    assert_eq!(ohlcv.data_type, OHLCV.data_type(INSTRUMENT));
    assert_eq!(flow.data_type, FLOW.data_type(INSTRUMENT));

    for row in [&ohlcv, &flow] {
        assert!((before..=after).contains(&row.ts_init()));
        assert_eq!(
            row.data.ts_event(),
            UnixNanos::from((START + MINUTE) * 1_000)
        );
    }

    let expected = AperiodicOhlcv {
        instrument_id: INSTRUMENT.instrument_id(),
        open: "101.10000000000000000001".parse().unwrap(),
        high: "103.4".parse().unwrap(),
        low: "99.6".parse().unwrap(),
        close: "102.3".parse().unwrap(),
        volume: "40000.00390625".parse().unwrap(),
        volume_notional: "4050200.25".parse().unwrap(),
        ts_event: UnixNanos::from((START + MINUTE) * 1_000),
        ts_init: ohlcv.ts_init(),
        source: AperiodicRowSource::Live,
    };

    assert_eq!(
        ohlcv.data.as_any().downcast_ref::<AperiodicOhlcv>(),
        Some(&expected)
    );
    let mut expected = serde_json::from_str::<Value>(frames[8].get()).unwrap()["data"].clone();
    expected["flow_toxicity_score"] = Value::Null;
    expected["instrument_id"] = json!(INSTRUMENT.instrument_id());
    expected["ts_event"] = json!(flow.data.ts_event());
    expected["ts_init"] = json!(flow.ts_init());
    expected["source"] = json!(AperiodicRowSource::Live);
    let expected = serde_json::from_value::<AperiodicFlow>(expected).unwrap();
    assert_eq!(
        flow.data.as_any().downcast_ref::<AperiodicFlow>(),
        Some(&expected)
    );
    revoke(&mut socket, OHLCV_CHANNEL).await;
    send(&mut socket, &at_open(frames[4].get(), START + MINUTE)).await;
    send(&mut socket, &at_open(frames[8].get(), START + MINUTE)).await;
    assert_event(&mut events, FLOW, START + MINUTE).await;
    assert!(events.try_recv().is_err());
    engine.stop();
    assert!(matches!(message(&mut socket).await, Message::Close(_)));
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_custom_actor_stop_and_retirement_release_live_demand() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    let client_id = client.client_id();
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));

    let engine = Rc::new(RefCell::new(DataEngine::new(
        Rc::clone(&clock),
        Rc::clone(&cache),
        None,
    )));

    engine.borrow_mut().register_client(
        DataClientAdapter::new(client_id, None, true, true, Box::new(client)),
        None,
    );
    set_data_cmd_sender(Arc::new(SyncDataCommandSender));
    DataEngine::register_msgbus_handlers(&engine);

    let stopped_id = ActorId::new("APERIODIC-STOP");
    let retired_id = ActorId::new("APERIODIC-RETIRE");
    let mut received = Vec::new();

    for (actor_id, stop_unsubscribes) in [(stopped_id, true), (retired_id, false)] {
        let config = DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        };

        let rows = Rc::new(RefCell::new(Vec::new()));

        let mut actor = SeriesActor {
            core: DataActorCore::new(config),
            client_id,
            stop_unsubscribes,
            rows: Rc::clone(&rows),
        };

        actor
            .register(
                TraderId::new("TESTER-001"),
                Rc::clone(&clock),
                Rc::clone(&cache),
            )
            .unwrap();
        register_actor(actor);
        get_actor_unchecked::<SeriesActor>(&actor_id.inner())
            .start()
            .unwrap();
        received.push(rows);
    }

    drain_data_cmd_queue();

    let mut socket = accept(&listener).await;
    let id = command(&mut socket, "subscribe", &["ohlcv", "flow"]).await;
    reply(
        &mut socket,
        "subscribed",
        &id,
        &[OHLCV_CHANNEL, FLOW_CHANNEL],
        &[],
    )
    .await;
    let frames = frames();
    send(&mut socket, frames[4].get()).await;
    send(&mut socket, frames[8].get()).await;
    let ohlcv = next_data(&mut events).await;
    let flow = next_data(&mut events).await;
    engine
        .borrow_mut()
        .process_data(Data::Custom(ohlcv.clone()));
    engine.borrow_mut().process_data(Data::Custom(flow.clone()));
    assert_eq!(*received[0].borrow(), [ohlcv.clone(), flow.clone()]);
    assert_eq!(received[1].borrow().as_slice(), std::slice::from_ref(&flow));

    get_actor_unchecked::<SeriesActor>(&stopped_id.inner())
        .stop()
        .unwrap();
    drain_data_cmd_queue();
    let id = command(&mut socket, "unsubscribe", &["ohlcv"]).await;
    reply(&mut socket, "unsubscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &at_open(frames[4].get(), START + MINUTE)).await;
    send(&mut socket, &at_open(frames[8].get(), START + MINUTE)).await;
    let remaining = next_data(&mut events).await;
    assert_eq!(remaining.data_type, FLOW.data_type(INSTRUMENT));
    assert_eq!(
        remaining.data.ts_event(),
        UnixNanos::from((START + 2 * MINUTE) * 1_000)
    );
    engine
        .borrow_mut()
        .process_data(Data::Custom(remaining.clone()));
    assert_eq!(*received[0].borrow(), [ohlcv, flow.clone()]);
    assert_eq!(*received[1].borrow(), [flow.clone(), remaining]);

    {
        let mut actor = get_actor_unchecked::<SeriesActor>(&retired_id.inner());
        actor.stop().unwrap();
        actor.dispose().unwrap();
    }

    deregister_actor(&retired_id.inner());
    deregister_actor(&stopped_id.inner());
    drain_data_cmd_queue();
    let id = command(&mut socket, "unsubscribe", &["flow"]).await;
    reply(&mut socket, "unsubscribed", &id, &[FLOW_CHANNEL], &[]).await;
    send(&mut socket, &at_open(frames[8].get(), START + 2 * MINUTE)).await;

    engine
        .borrow_mut()
        .execute_subscribe(SubscribeCommand::Data(subscription(OHLCV)))
        .unwrap();
    let id = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &at_open(frames[4].get(), START + 2 * MINUTE)).await;
    assert_event(&mut events, OHLCV, START + 2 * MINUTE).await;
    assert!(events.try_recv().is_err());

    for dataset in [OHLCV, FLOW] {
        let topic = get_custom_topic(&dataset.data_type(INSTRUMENT));
        assert_eq!(msgbus::subscriptions_count_any(topic).unwrap(), 0);
    }

    engine.borrow_mut().stop();
    assert!(matches!(message(&mut socket).await, Message::Close(_)));
}

#[derive(Debug)]
struct SeriesActor {
    core: DataActorCore,
    client_id: ClientId,
    stop_unsubscribes: bool,
    rows: Rc<RefCell<Vec<CustomData>>>,
}

nautilus_actor!(SeriesActor);

impl DataActor for SeriesActor {
    fn on_start(&mut self) -> anyhow::Result<()> {
        if self.stop_unsubscribes {
            self.subscribe_data(OHLCV.data_type(INSTRUMENT), Some(self.client_id), None);
        }

        self.subscribe_data(FLOW.data_type(INSTRUMENT), Some(self.client_id), None);
        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        if self.stop_unsubscribes {
            for dataset in [OHLCV, FLOW] {
                self.unsubscribe_data(dataset.data_type(INSTRUMENT), Some(self.client_id), None);
            }
        }

        Ok(())
    }

    fn on_data(&mut self, data: &CustomData) -> anyhow::Result<()> {
        self.rows.borrow_mut().push(data.clone());
        Ok(())
    }
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_partial_rejection_and_subscription_revisions() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    client.subscribe(subscription(FLOW)).unwrap();
    let mut socket = accept(&listener).await;
    let request = command(&mut socket, "subscribe", &["ohlcv", "flow"]).await;
    reply(
        &mut socket,
        "subscribed",
        &request,
        &[OHLCV_CHANNEL],
        &[FLOW_CHANNEL],
    )
    .await;
    client.unsubscribe(&unsubscription(OHLCV)).unwrap();
    let frames = frames();
    send(&mut socket, frames[8].get()).await;
    send(&mut socket, frames[4].get()).await;
    assert_event(&mut events, OHLCV, START).await;

    client.unsubscribe(&unsubscription(OHLCV)).unwrap();
    let retired = command(&mut socket, "unsubscribe", &["ohlcv"]).await;
    client.subscribe(subscription(OHLCV)).unwrap();
    let suppressed = at_open(frames[4].get(), START + 2 * MINUTE);
    send(&mut socket, &suppressed).await;
    reply(&mut socket, "subscribed", &request, &[OHLCV_CHANNEL], &[]).await;
    reply(&mut socket, "unsubscribed", &retired, &[OHLCV_CHANNEL], &[]).await;
    let renewed = command(&mut socket, "subscribe", &["ohlcv"]).await;
    assert_ne!(retired, renewed);
    reply(&mut socket, "subscribed", &retired, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &suppressed).await;
    reply(&mut socket, "subscribed", &renewed, &[OHLCV_CHANNEL], &[]).await;
    reply(&mut socket, "unsubscribed", &retired, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &at_open(frames[4].get(), START + MINUTE)).await;
    assert_event(&mut events, OHLCV, START + MINUTE).await;
    client.disconnect().await.unwrap();
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_slippage_replay_keeps_bar_with_unrepresentable_mean() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    let dataset = AperiodicDataset::Slippage;
    let symbol = "perpetual-CL-USDT:USDT";
    let series = AperiodicSeries::new(
        dataset,
        "binance-futures",
        symbol,
        AperiodicInterval::Minute1,
        AperiodicClock::Arrival,
    )
    .unwrap();
    let channel = "slippage.binance-futures.1m";
    let since = START / 1_000;
    let mut cmd = subscription(dataset);
    cmd.data_type = series.data_type();
    cmd.params = Some(Params::new([("since".into(), json!(since))].into()));
    client.subscribe(cmd).unwrap();

    let mut socket = accept(&listener).await;
    let filters = json!([{
        "dataset": "slippage", "exchange": "binance-futures", "interval": "1m",
        "symbols": [symbol], "since": since,
    }]);
    let id = wire_command(&mut socket, "subscribe", filters).await;
    reply(&mut socket, "subscribed", &id, &[channel], &[]).await;
    let frames: Vec<&RawValue> =
        serde_json::from_str(include_str!("../../test_data/slippage_replay.json")).unwrap();

    for frame in frames {
        send(&mut socket, frame.get()).await;
    }

    let coverage = json!({
        "op": "replayed", "id": id, "channel": channel,
        "from": since, "to": (START + 2 * MINUTE) / 1_000, "bars": 3, "rows": 3,
        "missing": [], "truncated": false,
    });
    send(&mut socket, &coverage.to_string()).await;

    let expected = [
        (Some("0.0123456789012345678901234567"), 1.25),
        (None, 2.5),
        (Some("-0.0000000000000000000000000025"), -0.75),
    ];

    for (index, (mean, bps_mean)) in expected.into_iter().enumerate() {
        let data = next_data(&mut events).await;
        let row = data
            .data
            .as_any()
            .downcast_ref::<AperiodicAggregate>()
            .unwrap();
        let open = (START + index as u64 * MINUTE) * 1_000;
        let mean =
            mean.map(|value| AperiodicValue::Decimal(Decimal::from_str_exact(value).unwrap()));
        assert_eq!(data.data_type, series.data_type());
        assert_eq!(row.instrument_id, None);
        assert_eq!(row.ts_open, UnixNanos::from(open));
        assert_eq!(row.ts_event, UnixNanos::from(open + MINUTE * 1_000));
        assert_eq!(row.source, AperiodicRowSource::Replay);
        assert_eq!(
            row.fields,
            [
                ("slippage_mean".to_string(), mean),
                (
                    "slippage_bps_mean".to_string(),
                    Some(AperiodicValue::Float(bps_mean))
                ),
            ]
            .into()
        );
    }

    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_truncated_replay_continues_from_covered_bar_open() {
    for wide in [false, true] {
        let (mut client, _, mut socket, mut events) = replay_session(wide).await;
        let frames = frames();
        let btc = frames[4].get();
        let opens = [START, START + 2 * MINUTE, START + 3 * MINUTE];
        let later = opens[2] + MINUTE;

        let first = replay_page_command(&mut socket, wide, opens[0]).await;
        reply(&mut socket, "subscribed", &first, &[OHLCV_CHANNEL], &[]).await;
        send(&mut socket, &candle_at(btc, opens[2])).await;
        send(&mut socket, &candle_at(btc, later)).await;
        send_ohlcv_replay(&mut socket, wide, btc, opens[0]).await;
        replay_truncated(&mut socket, &first, Some((opens[1] - MINUTE) / 1_000)).await;

        let second = replay_page_command(&mut socket, wide, opens[1]).await;
        assert_ne!(first, second);

        if wide {
            assert_replayed_ohlcv(&mut events, wide, opens[0]).await;
            assert!(events.try_recv().is_err());
        }

        reply(&mut socket, "subscribed", &second, &[OHLCV_CHANNEL], &[]).await;
        replay_finished(&mut socket, &first, OHLCV_CHANNEL, opens[1] / 1_000).await;
        send_ohlcv_replay(&mut socket, wide, btc, opens[1]).await;
        replay_truncated(&mut socket, &second, Some(opens[1] / 1_000)).await;

        let third = replay_page_command(&mut socket, wide, opens[2]).await;
        assert_ne!(second, third);
        reply(&mut socket, "subscribed", &third, &[OHLCV_CHANNEL], &[]).await;
        send_ohlcv_replay(&mut socket, wide, btc, opens[2]).await;
        replay_finished(&mut socket, &third, OHLCV_CHANNEL, opens[2] / 1_000).await;
        for open in opens.into_iter().skip(usize::from(wide)) {
            assert_replayed_ohlcv(&mut events, wide, open).await;
        }

        assert_ohlcv(
            &mut events,
            "perpetual-BTC-USDT:USDT",
            later,
            AperiodicRowSource::Live,
        )
        .await;
        client.disconnect().await.unwrap();
        assert!(events.try_recv().is_err());
    }
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_truncated_replay_stops_at_missing_or_repeated_cursor() {
    for (wide, omit_cursor) in [(false, false), (false, true), (true, false), (true, true)] {
        let (mut client, _, mut socket, mut events) = replay_session(wide).await;
        let since = START / 1_000;
        let id = replay_page_command(&mut socket, wide, START).await;
        reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
        replay_truncated(&mut socket, &id, Some(since)).await;

        let next = START + MINUTE;
        let id = replay_page_command(&mut socket, wide, next).await;
        reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;

        let frames = frames();
        let btc = frames[4].get();
        send(&mut socket, &candle_at(btc, next)).await;
        replay_truncated(&mut socket, &id, (!omit_cursor).then_some(since)).await;
        assert_ohlcv(
            &mut events,
            "perpetual-BTC-USDT:USDT",
            next,
            AperiodicRowSource::Live,
        )
        .await;

        let later = next + MINUTE;
        send(&mut socket, &candle_at(btc, later)).await;
        assert_ohlcv(
            &mut events,
            "perpetual-BTC-USDT:USDT",
            later,
            AperiodicRowSource::Live,
        )
        .await;
        client.disconnect().await.unwrap();
    }
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_rejected_replay_continuation_keeps_existing_live_grant() {
    for wide in [false, true] {
        let (mut client, _, mut socket, mut events) = replay_session(wide).await;
        let since = START / 1_000;
        let original = replay_page_command(&mut socket, wide, START).await;
        reply(&mut socket, "subscribed", &original, &[OHLCV_CHANNEL], &[]).await;
        let frames = frames();
        let btc = frames[4].get();
        let buffered = START + MINUTE;
        send(&mut socket, &candle_at(btc, buffered)).await;
        replay_truncated(&mut socket, &original, Some(since)).await;

        let continuation = replay_page_command(&mut socket, wide, buffered).await;
        reply(
            &mut socket,
            "subscribed",
            &continuation,
            &[],
            &[OHLCV_CHANNEL],
        )
        .await;
        assert_ohlcv(
            &mut events,
            "perpetual-BTC-USDT:USDT",
            buffered,
            AperiodicRowSource::Live,
        )
        .await;

        let later = buffered + MINUTE;
        send(&mut socket, &candle_at(btc, later)).await;
        assert_ohlcv(
            &mut events,
            "perpetual-BTC-USDT:USDT",
            later,
            AperiodicRowSource::Live,
        )
        .await;
        client.disconnect().await.unwrap();
    }
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_revoked_replay_continuation_unsubscribes_late_grant() {
    for wide in [false, true] {
        let (mut client, _, mut socket, mut events) = replay_session(wide).await;
        let first = replay_page_command(&mut socket, wide, START).await;
        reply(&mut socket, "subscribed", &first, &[OHLCV_CHANNEL], &[]).await;
        replay_truncated(&mut socket, &first, Some(START / 1_000)).await;
        let next = START + MINUTE;
        let continuation = replay_page_command(&mut socket, wide, next).await;
        if wide {
            client.subscribe(subscription(OHLCV)).unwrap();
        }

        revoke(&mut socket, OHLCV_CHANNEL).await;
        reply(
            &mut socket,
            "subscribed",
            &continuation,
            &[OHLCV_CHANNEL],
            &[],
        )
        .await;
        let frames = frames();
        send(&mut socket, frames[4].get()).await;
        let remove = if wide {
            wire_command(&mut socket, "unsubscribe", json!([OHLCV_CHANNEL])).await
        } else {
            command(&mut socket, "unsubscribe", &["ohlcv"]).await
        };

        replay_finished(&mut socket, &continuation, OHLCV_CHANNEL, next / 1_000).await;
        reply(&mut socket, "unsubscribed", &remove, &[OHLCV_CHANNEL], &[]).await;
        if wide {
            let restored = replay_page_command(&mut socket, false, next).await;
            reply(&mut socket, "subscribed", &restored, &[OHLCV_CHANNEL], &[]).await;
        }

        client.disconnect().await.unwrap();
        assert!(events.try_recv().is_err());
    }
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_reconnect_during_replay_continuation_keeps_buffered_rows() {
    for wide in [false, true] {
        let (mut client, listener, mut socket, mut events) = replay_session(wide).await;
        let frames = frames();
        let btc = frames[4].get();
        let next = START + MINUTE;
        let later = next + MINUTE;
        let id = replay_page_command(&mut socket, wide, START).await;
        reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
        send_ohlcv_replay(&mut socket, wide, btc, START).await;
        send(&mut socket, &candle_at(btc, later)).await;
        replay_truncated(&mut socket, &id, Some(START / 1_000)).await;
        replay_page_command(&mut socket, wide, next).await;
        if wide {
            assert_replayed_ohlcv(&mut events, wide, START).await;
            assert!(events.try_recv().is_err());
        }

        socket.close(None).await.unwrap();
        drop(socket);

        let mut socket = accept(&listener).await;

        let restored = replay_page_command(&mut socket, wide, next).await;
        reply(&mut socket, "subscribed", &restored, &[OHLCV_CHANNEL], &[]).await;
        send_ohlcv_replay(&mut socket, wide, btc, next).await;
        replay_finished(&mut socket, &restored, OHLCV_CHANNEL, next / 1_000).await;

        if !wide {
            assert_replayed_ohlcv(&mut events, wide, START).await;
        }

        assert_replayed_ohlcv(&mut events, wide, next).await;
        assert_ohlcv(
            &mut events,
            "perpetual-BTC-USDT:USDT",
            later,
            AperiodicRowSource::Live,
        )
        .await;
        client.disconnect().await.unwrap();
        assert!(events.try_recv().is_err());
    }
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_reconnect_after_revoking_resumed_exact_replay_replays_discarded_rows() {
    let (mut client, listener, mut socket, mut events) = replay_session(false).await;
    let frames = frames();
    let btc = frames[4].get();
    let next = START + MINUTE;
    let first = replay_page_command(&mut socket, false, START).await;
    reply(&mut socket, "subscribed", &first, &[OHLCV_CHANNEL], &[]).await;
    send_ohlcv_replay(&mut socket, false, btc, START).await;
    replay_truncated(&mut socket, &first, Some(START / 1_000)).await;
    replay_page_command(&mut socket, false, next).await;
    socket.close(None).await.unwrap();
    drop(socket);

    let mut socket = accept(&listener).await;
    let resumed = replay_page_command(&mut socket, false, next).await;
    reply(&mut socket, "subscribed", &resumed, &[OHLCV_CHANNEL], &[]).await;
    revoke(&mut socket, OHLCV_CHANNEL).await;
    socket.close(None).await.unwrap();
    drop(socket);

    let mut socket = accept(&listener).await;
    let restored = replay_page_command(&mut socket, false, START).await;
    reply(&mut socket, "subscribed", &restored, &[OHLCV_CHANNEL], &[]).await;
    send_ohlcv_replay(&mut socket, false, btc, START).await;
    send_ohlcv_replay(&mut socket, false, btc, next).await;
    replay_finished(&mut socket, &restored, OHLCV_CHANNEL, next / 1_000).await;

    assert_replayed_ohlcv(&mut events, false, START).await;
    assert_replayed_ohlcv(&mut events, false, next).await;
    client.disconnect().await.unwrap();
    assert!(events.try_recv().is_err());
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_replay_keeps_channel_order_and_row_sources() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    let since = (START - MINUTE) / 1_000;

    for dataset in [OHLCV, FLOW] {
        let mut cmd = subscription(dataset);
        cmd.params = Some(Params::new(
            [
                ("since".into(), json!(since)),
                ("snapshot".into(), json!(true)),
            ]
            .into(),
        ));
        client.subscribe(cmd).unwrap();
    }

    let mut socket = accept(&listener).await;
    let id = replay_command(&mut socket, &[("ohlcv", since), ("flow", since)]).await;
    reply(
        &mut socket,
        "subscribed",
        &id,
        &[OHLCV_CHANNEL, FLOW_CHANNEL],
        &[],
    )
    .await;

    let frames = frames();
    let snapshot = frames[1]
        .get()
        .replace(&(START - MINUTE).to_string(), &(START + MINUTE).to_string());
    send(&mut socket, &snapshot).await;
    send(&mut socket, frames[4].get()).await;
    send(&mut socket, frames[2].get()).await;
    send(&mut socket, frames[2].get()).await;
    send(&mut socket, frames[6].get()).await;
    replay_finished(&mut socket, &id, FLOW_CHANNEL, since).await;

    let flow = next_data(&mut events).await;
    assert_eq!(flow.data_type, FLOW.data_type(INSTRUMENT));
    assert_eq!(
        flow.data
            .as_any()
            .downcast_ref::<AperiodicFlow>()
            .unwrap()
            .source,
        AperiodicRowSource::Replay
    );

    replay_finished(&mut socket, &id, OHLCV_CHANNEL, since).await;

    for (index, source) in [
        AperiodicRowSource::Replay,
        AperiodicRowSource::Live,
        AperiodicRowSource::Snapshot,
    ]
    .into_iter()
    .enumerate()
    {
        let data = next_data(&mut events).await;
        assert_eq!(data.data_type, OHLCV.data_type(INSTRUMENT));
        assert_eq!(
            data.data.ts_event().as_u64(),
            (START + index as u64 * MINUTE) * 1_000
        );
        let row = data.data.as_any().downcast_ref::<AperiodicOhlcv>().unwrap();
        assert_eq!(row.source, source);
    }

    send(&mut socket, &at_open(frames[4].get(), START + MINUTE)).await;
    send(&mut socket, &at_open(frames[4].get(), START + 2 * MINUTE)).await;
    assert_event(&mut events, OHLCV, START + 2 * MINUTE).await;

    let symbol = "perpetual-ETH-USDT:USDT";
    let series = AperiodicSeries::new(
        OHLCV,
        "binance-futures",
        symbol,
        AperiodicInterval::Minute1,
        AperiodicClock::Arrival,
    )
    .unwrap();
    let mut cmd = subscription(OHLCV);
    cmd.data_type = series.data_type();
    cmd.params = Some(Params::new([("since".into(), json!(since))].into()));
    client.subscribe(cmd).unwrap();

    let Message::Text(text) = message(&mut socket).await else {
        panic!("expected symbol-specific replay command");
    };

    let request: Value = serde_json::from_str(&text).unwrap();
    let added = request["id"].as_str().unwrap();
    assert_eq!(
        request,
        json!({
            "op": "subscribe", "id": added,
            "channels": [{
                "dataset": "ohlcv", "exchange": "binance-futures", "interval": "1m",
                "symbols": [symbol], "since": since,
            }]
        })
    );
    reply(&mut socket, "subscribed", added, &[OHLCV_CHANNEL], &[]).await;
    let eth = frames[2].get().replace("perpetual-BTC-USDT:USDT", symbol);
    send(&mut socket, &eth).await;
    send(&mut socket, &at_open(frames[4].get(), START + 3 * MINUTE)).await;
    assert_event(&mut events, OHLCV, START + 3 * MINUTE).await;

    replay_finished(&mut socket, added, OHLCV_CHANNEL, since).await;
    let data = next_data(&mut events).await;
    assert_eq!(data.data_type, series.data_type());
    assert_eq!(data.data.ts_event().as_u64(), START * 1_000);
    let row = data
        .data
        .as_any()
        .downcast_ref::<AperiodicAggregate>()
        .unwrap();
    assert_eq!(row.source, AperiodicRowSource::Replay);
    assert_eq!(row.ts_open.as_u64(), (START - MINUTE) * 1_000);
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_fresh_snapshot_can_repeat_a_previously_delivered_interval() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();

    let mut socket = accept(&listener).await;
    let old = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &old, &[OHLCV_CHANNEL], &[]).await;
    let frames = frames();
    send(&mut socket, frames[4].get()).await;
    assert_event(&mut events, OHLCV, START).await;

    client.unsubscribe(&unsubscription(OHLCV)).unwrap();
    let leave = command(&mut socket, "unsubscribe", &["ohlcv"]).await;
    reply(&mut socket, "unsubscribed", &leave, &[OHLCV_CHANNEL], &[]).await;

    let mut cmd = subscription(OHLCV);
    cmd.params = Some(Params::new([("snapshot".into(), json!(true))].into()));
    client.subscribe(cmd).unwrap();
    let renewed = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &renewed, &[OHLCV_CHANNEL], &[]).await;

    let snapshot = frames[1]
        .get()
        .replace(&(START - MINUTE).to_string(), &START.to_string());
    send(&mut socket, &snapshot).await;
    send(&mut socket, frames[4].get()).await;
    send(&mut socket, &at_open(frames[4].get(), START + MINUTE)).await;

    let row = next_data(&mut events).await;
    assert_eq!(row.data_type, OHLCV.data_type(INSTRUMENT));
    assert_eq!(row.data.ts_event().as_u64(), (START + MINUTE) * 1_000);
    assert_eq!(
        row.data
            .as_any()
            .downcast_ref::<AperiodicOhlcv>()
            .unwrap()
            .source,
        AperiodicRowSource::Snapshot,
    );
    assert_event(&mut events, OHLCV, START + MINUTE).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_retired_replay_cannot_publish_under_replacement() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();

    let since = (START - MINUTE) / 1_000;
    let mut cmd = subscription(OHLCV);
    cmd.params = Some(Params::new([("since".into(), json!(since))].into()));
    client.subscribe(cmd.clone()).unwrap();
    let mut socket = accept(&listener).await;
    let retired = replay_command(&mut socket, &[("ohlcv", since)]).await;
    reply(&mut socket, "subscribed", &retired, &[OHLCV_CHANNEL], &[]).await;

    let frames = frames();
    send(&mut socket, frames[2].get()).await;
    client.unsubscribe(&unsubscription(OHLCV)).unwrap();
    let leave = command(&mut socket, "unsubscribe", &["ohlcv"]).await;
    client.subscribe(cmd).unwrap();
    reply(&mut socket, "unsubscribed", &leave, &[OHLCV_CHANNEL], &[]).await;
    replay_finished(&mut socket, &retired, OHLCV_CHANNEL, since).await;

    let replacement = replay_command(&mut socket, &[("ohlcv", since)]).await;
    assert_ne!(replacement, retired);
    reply(
        &mut socket,
        "subscribed",
        &replacement,
        &[OHLCV_CHANNEL],
        &[],
    )
    .await;
    let mut stale: Value = serde_json::from_str(frames[2].get()).unwrap();
    stale["id"] = json!(retired);
    send(&mut socket, &stale.to_string()).await;
    send(&mut socket, frames[4].get()).await;
    send(
        &mut socket,
        &json!({
            "op": "replayed", "id": replacement, "channel": OHLCV_CHANNEL, "unavailable": true,
        })
        .to_string(),
    )
    .await;

    let data = next_data(&mut events).await;
    assert_eq!(data.data_type, OHLCV.data_type(INSTRUMENT));
    assert_eq!(data.data.ts_event().as_u64(), (START + MINUTE) * 1_000);
    let row = data.data.as_any().downcast_ref::<AperiodicOhlcv>().unwrap();
    assert_eq!(row.source, AperiodicRowSource::Live);
    client.disconnect().await.unwrap();
    assert!(events.try_recv().is_err());
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_reconnect_replays_current_demand_and_fences_old_rows() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    client.subscribe(subscription(FLOW)).unwrap();
    let mut socket = accept(&listener).await;
    let old = command(&mut socket, "subscribe", &["ohlcv", "flow"]).await;
    reply(
        &mut socket,
        "subscribed",
        &old,
        &[OHLCV_CHANNEL, FLOW_CHANNEL],
        &[],
    )
    .await;
    let frames = frames();
    send(&mut socket, frames[4].get()).await;
    assert_event(&mut events, OHLCV, START).await;
    socket.close(None).await.unwrap();
    client.unsubscribe(&unsubscription(FLOW)).unwrap();
    drop(socket);

    let mut socket = accept(&listener).await;
    let new = replay_command(&mut socket, &[("ohlcv", START / 1_000)]).await;
    assert_ne!(new, old);
    reply(&mut socket, "subscribed", &old, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &at_open(frames[4].get(), START + 3 * MINUTE)).await;
    reply(&mut socket, "subscribed", &new, &[OHLCV_CHANNEL], &[]).await;
    send(
        &mut socket,
        &replay_frame(OHLCV_CHANNEL, START, frames[4].get()),
    )
    .await;
    send(&mut socket, frames[8].get()).await;
    send(&mut socket, &at_open(frames[4].get(), START + MINUTE)).await;
    socket.close(None).await.unwrap();
    drop(socket);

    let mut socket = accept(&listener).await;
    let resumed = replay_command(&mut socket, &[("ohlcv", START / 1_000)]).await;
    assert_ne!(resumed, new);
    reply(&mut socket, "subscribed", &resumed, &[OHLCV_CHANNEL], &[]).await;
    send(
        &mut socket,
        &json!({
            "op": "replayed", "id": resumed, "channel": OHLCV_CHANNEL, "unavailable": true,
        })
        .to_string(),
    )
    .await;
    let buffered = next_data(&mut events).await;
    assert_eq!(buffered.data_type, OHLCV.data_type(INSTRUMENT));
    assert_eq!(
        buffered.data.ts_event().as_u64(),
        (START + 2 * MINUTE) * 1_000
    );
    assert_eq!(
        buffered
            .data
            .as_any()
            .downcast_ref::<AperiodicOhlcv>()
            .unwrap()
            .source,
        AperiodicRowSource::Live,
    );

    client.disconnect().await.unwrap();
    assert!(matches!(message(&mut socket).await, Message::Close(_)));
    client.connect().await.unwrap();
    let mut socket = accept(&listener).await;
    let restarted = command(&mut socket, "subscribe", &["ohlcv"]).await;
    assert_ne!(restarted, resumed);
    reply(&mut socket, "subscribed", &restarted, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &at_open(frames[4].get(), START + MINUTE)).await;
    send(&mut socket, &at_open(frames[4].get(), START + 2 * MINUTE)).await;
    assert_event(&mut events, OHLCV, START + 2 * MINUTE).await;
    client.disconnect().await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[rstest]
fn test_reconnect_merges_parquet_before_buffered_live_rows() {
    run_scoped_simulation(reconnect_merges_parquet_before_buffered_live_rows());
}

#[cfg(not(all(feature = "simulation", madsim)))]
#[tokio::test]
async fn test_reconnect_merges_parquet_before_buffered_live_rows() {
    reconnect_merges_parquet_before_buffered_live_rows().await;
}

async fn reconnect_merges_parquet_before_buffered_live_rows() {
    let (listener, addr) = listener().await;
    let (history, base_url) = history::peer(18081).await;
    let (objects, object_url) = history::peer(18082).await;
    let (mut client, mut events) = configured_client(addr, format!("{base_url}/api/v1"));
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let mut socket = accept(&listener).await;
    let id = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;

    let anchor = get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000 / MINUTE * MINUTE;
    let before_gap = anchor - 4 * MINUTE;
    let gap = anchor - 3 * MINUTE;
    let retained = anchor - 2 * MINUTE;
    let live = anchor - MINUTE;
    let frames = frames();
    let fixture = frames[4].get();
    send(&mut socket, &candle_at(fixture, before_gap)).await;
    assert_event(&mut events, OHLCV, before_gap).await;
    socket.close(None).await.unwrap();
    drop(socket);

    let mut socket = accept(&listener).await;
    let id = replay_command(&mut socket, &[("ohlcv", before_gap / 1_000)]).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    let retained_row = candle_at(fixture, retained);
    send(
        &mut socket,
        &replay_frame(OHLCV_CHANNEL, retained, &retained_row),
    )
    .await;
    send(&mut socket, &candle_at(fixture, live)).await;
    send(
        &mut socket,
        &json!({
            "op": "replayed", "id": id, "channel": OHLCV_CHANNEL,
            "from": retained / 1_000, "to": retained / 1_000, "bars": 1, "rows": 1,
            "missing": [gap / 1_000], "truncated": true,
        })
        .to_string(),
    )
    .await;

    let continuation = replay_command(&mut socket, &[("ohlcv", live / 1_000)]).await;
    reply(
        &mut socket,
        "subscribed",
        &continuation,
        &[OHLCV_CHANNEL],
        &[],
    )
    .await;
    send(
        &mut socket,
        &json!({
            "op": "replayed", "id": continuation, "channel": OHLCV_CHANNEL, "unavailable": true,
        })
        .to_string(),
    )
    .await;

    let gap_open = UnixNanos::from(gap * 1_000).to_datetime_utc();
    let gap_day = gap_open.to_zoned(TimeZone::UTC).date();
    let (listing, request) = time::timeout(TEST_TIMEOUT, history::read(&history))
        .await
        .expect("expected reconnect history listing request");
    assert!(request.starts_with("GET /api/v1/data/ohlcv?"));
    assert!(request.contains("timestamp=true"));
    assert!(request.contains(&format!("start_date={gap_day}")));
    assert!(request.contains("x-api-key: local-stream-key"));
    assert!(events.try_recv().is_err());

    let files = json!([{
        "year": gap_day.year(), "month": gap_day.month(), "day": gap_day.day(),
        "url": format!("{object_url}/gap?sig=local-test"),
    }]);
    history::respond_listing(listing, files, "2099-12-31T00:00:00Z").await;
    let (object, request) = time::timeout(TEST_TIMEOUT, history::read(&objects))
        .await
        .expect("expected reconnect history object request");
    assert_eq!(
        request.lines().next(),
        Some("GET /gap?sig=local-test HTTP/1.1")
    );
    assert!(!request.to_ascii_lowercase().contains("x-api-key"));
    let payload = history::candle_file(&[(&gap_open.to_string(), 107.1)]);
    history::respond(object, "200 OK", "", &payload).await;

    for (open, source, price) in [
        (gap, AperiodicRowSource::RestRecovery, "107.1"),
        (retained, AperiodicRowSource::Replay, "101.1"),
        (live, AperiodicRowSource::Live, "101.1"),
    ] {
        let data = next_data(&mut events).await;
        assert_eq!(data.data_type, OHLCV.data_type(INSTRUMENT));
        assert_eq!(data.data.ts_event().as_u64(), (open + MINUTE) * 1_000);
        assert!(data.ts_init() > data.data.ts_event());
        let row = data.data.as_any().downcast_ref::<AperiodicOhlcv>().unwrap();
        assert_eq!(row.source, source);
        assert_eq!(row.open, price.parse::<Decimal>().unwrap());
    }

    client.disconnect().await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[rstest]
fn test_reconnect_releases_live_rows_when_retry_after_exceeds_recovery() {
    run_scoped_simulation(reconnect_releases_live_rows_when_retry_after_exceeds_recovery());
}

#[cfg(not(all(feature = "simulation", madsim)))]
#[tokio::test]
async fn test_reconnect_releases_live_rows_when_retry_after_exceeds_recovery() {
    reconnect_releases_live_rows_when_retry_after_exceeds_recovery().await;
}

async fn reconnect_releases_live_rows_when_retry_after_exceeds_recovery() {
    let (listener, addr) = listener().await;
    let (history, base_url) = history::peer(18081).await;
    let (mut client, mut events) = configured_client(addr, format!("{base_url}/api/v1"));
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let mut socket = accept(&listener).await;
    let id = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;

    let anchor = get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000 / MINUTE * MINUTE;
    let before_gap = anchor - 3 * MINUTE;
    let live = anchor - MINUTE;
    let frames = frames();
    let fixture = frames[4].get();
    send(&mut socket, &candle_at(fixture, before_gap)).await;
    assert_event(&mut events, OHLCV, before_gap).await;
    socket.close(None).await.unwrap();
    drop(socket);

    let mut socket = accept(&listener).await;
    let id = replay_command(&mut socket, &[("ohlcv", before_gap / 1_000)]).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &candle_at(fixture, live)).await;
    send(
        &mut socket,
        &json!({
            "op": "replayed", "id": id, "channel": OHLCV_CHANNEL, "unavailable": true,
        })
        .to_string(),
    )
    .await;

    let (listing, _) = time::timeout(TEST_TIMEOUT, history::read(&history))
        .await
        .expect("expected reconnect history listing request");
    assert!(events.try_recv().is_err());
    // Exceeds the recovery deadline but fits a standard history request
    history::respond(listing, "429 Too Many Requests", "retry-after: 10\r\n", b"").await;

    assert_event(&mut events, OHLCV, live).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_control_limit_preserves_unapplied_replay_demand() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    let mut cmd = subscription(OHLCV);
    let since = (START - MINUTE) / 1_000;
    cmd.params = Some(Params::new([("since".into(), json!(since))].into()));
    client.subscribe(cmd).unwrap();

    let mut socket = accept(&listener).await;
    let first = replay_command(&mut socket, &[("ohlcv", since)]).await;
    send(&mut socket, r#"{"op":"error","code":"limit_exceeded"}"#).await;

    let second = replay_command(&mut socket, &[("ohlcv", since)]).await;
    assert_eq!(first, second);
    reply(&mut socket, "subscribed", &second, &[OHLCV_CHANNEL], &[]).await;
    replay_finished(&mut socket, &second, OHLCV_CHANNEL, since).await;
    send(&mut socket, frames()[4].get()).await;
    assert_event(&mut events, OHLCV, START).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_repeated_wide_control_limit_preserves_exact_grant() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let mut socket = accept(&listener).await;
    let exact = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &exact, &[OHLCV_CHANNEL], &[]).await;

    let (wide, _) = channel_commands(None);
    client.subscribe(wide).unwrap();
    let id = wide_command(&mut socket, None).await;
    let denial = json!({"op": "error", "id": id, "code": "limit_exceeded"}).to_string();
    send(&mut socket, &denial).await;

    let frames = frames();
    let btc = frames[4].get();
    send(&mut socket, btc).await;
    assert_event(&mut events, OHLCV, START).await;

    let retry = wide_command(&mut socket, None).await;
    assert_eq!(retry, id);
    client.subscribe(subscription(FLOW)).unwrap();
    send(&mut socket, &denial).await;

    let flow = command(&mut socket, "subscribe", &["flow"]).await;
    reply(&mut socket, "subscribed", &flow, &[FLOW_CHANNEL], &[]).await;
    send(&mut socket, &candle_at(btc, START + MINUTE)).await;
    assert_event(&mut events, OHLCV, START + MINUTE).await;
    send(&mut socket, frames[8].get()).await;
    assert_event(&mut events, FLOW, START).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_control_limit_does_not_resend_released_wide_demand() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let mut socket = accept(&listener).await;
    let exact = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &exact, &[OHLCV_CHANNEL], &[]).await;

    let (wide, release) = channel_commands(None);
    client.subscribe(wide).unwrap();
    let id = wide_command(&mut socket, None).await;
    let denial = json!({"op": "error", "id": id, "code": "limit_exceeded"}).to_string();
    send(&mut socket, &denial).await;
    let frames = frames();
    send(&mut socket, frames[4].get()).await;
    assert_event(&mut events, OHLCV, START).await;

    client.unsubscribe(&release).unwrap();
    client.subscribe(subscription(FLOW)).unwrap();
    let flow = command(&mut socket, "subscribe", &["flow"]).await;
    reply(&mut socket, "subscribed", &flow, &[FLOW_CHANNEL], &[]).await;
    send(&mut socket, frames[8].get()).await;
    assert_event(&mut events, FLOW, START).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_control_limit_does_not_resend_revoked_wide_subscribe() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let mut socket = accept(&listener).await;
    let exact = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &exact, &[OHLCV_CHANNEL], &[]).await;

    let (wide, _) = channel_commands(None);
    client.subscribe(wide).unwrap();
    let id = wide_command(&mut socket, None).await;
    let denial = json!({"op": "error", "id": id, "code": "limit_exceeded"}).to_string();
    send(&mut socket, &denial).await;
    revoke(&mut socket, OHLCV_CHANNEL).await;

    client.subscribe(subscription(FLOW)).unwrap();
    let flow = command(&mut socket, "subscribe", &["flow"]).await;
    reply(&mut socket, "subscribed", &flow, &[FLOW_CHANNEL], &[]).await;
    let frames = frames();
    send(&mut socket, frames[4].get()).await;
    send(&mut socket, frames[8].get()).await;
    assert_event(&mut events, FLOW, START).await;
    assert!(events.try_recv().is_err());
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_control_limit_does_not_resend_revoked_unsubscribe() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let mut socket = accept(&listener).await;
    let exact = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &exact, &[OHLCV_CHANNEL], &[]).await;

    client.subscribe(subscription(FLOW)).unwrap();
    let flow = command(&mut socket, "subscribe", &["flow"]).await;
    reply(&mut socket, "subscribed", &flow, &[FLOW_CHANNEL], &[]).await;

    client.unsubscribe(&unsubscription(OHLCV)).unwrap();
    let leave = command(&mut socket, "unsubscribe", &["ohlcv"]).await;
    let denial = json!({"op": "error", "id": leave, "code": "limit_exceeded"}).to_string();
    send(&mut socket, &denial).await;
    revoke(&mut socket, OHLCV_CHANNEL).await;
    let frames = frames();
    send(&mut socket, frames[8].get()).await;
    assert_event(&mut events, FLOW, START).await;

    client.subscribe(subscription(OHLCV)).unwrap();
    let renewed = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &renewed, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, frames[4].get()).await;
    assert_event(&mut events, OHLCV, START).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_repeated_control_limit_retries_gap_recovery_on_new_socket() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let mut socket = accept(&listener).await;
    let exact = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &exact, &[OHLCV_CHANNEL], &[]).await;
    let frames = frames();
    let btc = frames[4].get();
    send(&mut socket, btc).await;
    assert_event(&mut events, OHLCV, START).await;
    socket.close(None).await.unwrap();
    drop(socket);

    let mut socket = accept(&listener).await;
    let since = START / 1_000;
    let id = replay_command(&mut socket, &[("ohlcv", since)]).await;
    let denial = json!({"op": "error", "id": id, "code": "limit_exceeded"}).to_string();
    send(&mut socket, &denial).await;
    assert_eq!(replay_command(&mut socket, &[("ohlcv", since)]).await, id);
    send(&mut socket, &denial).await;
    assert!(matches!(message(&mut socket).await, Message::Close(_)));

    let mut socket = accept(&listener).await;
    let resumed = replay_command(&mut socket, &[("ohlcv", since)]).await;
    assert_ne!(resumed, id);
    reply(&mut socket, "subscribed", &resumed, &[OHLCV_CHANNEL], &[]).await;
    let next = START + MINUTE;
    send(
        &mut socket,
        &replay_frame(OHLCV_CHANNEL, next, &candle_at(btc, next)),
    )
    .await;
    replay_finished(&mut socket, &resumed, OHLCV_CHANNEL, next / 1_000).await;
    assert_event(&mut events, OHLCV, next).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_disconnect_drains_pending_handshake_before_restart() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let (mut opening, _) = bounded(listener.accept()).await.unwrap();
    let mut byte = [0];
    bounded(opening.read_exact(&mut byte)).await.unwrap();
    client.disconnect().await.unwrap();
    client.disconnect().await.unwrap();
    let mut request = Vec::new();
    bounded(opening.read_to_end(&mut request)).await.unwrap();
    assert!(events.try_recv().is_err());

    client.connect().await.unwrap();
    let mut socket = accept(&listener).await;
    let request = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &request, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, frames()[4].get()).await;
    assert_event(&mut events, OHLCV, START).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_rejected_handshake_can_be_drained_and_restarted() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let (peer, _) = bounded(listener.accept()).await.unwrap();

    let upgraded = bounded(accept_hdr_async(peer, |req: &Request, _: Response| {
        assert_eq!(req.headers()["x-api-key"], "local-stream-key");
        Err(Response::builder()
            .status(401)
            .body(Some("local-stream-key".to_owned()))
            .unwrap())
    }))
    .await;

    assert!(matches!(
        upgraded,
        Err(tokio_tungstenite::tungstenite::Error::Http(_))
    ));

    bounded(async {
        loop {
            match client.subscribe(subscription(OHLCV)) {
                Ok(()) => client.unsubscribe(&unsubscription(OHLCV)).unwrap(),
                Err(e) => {
                    assert_eq!(e.to_string(), "Aperiodic WebSocket session is unavailable");
                    break;
                }
            }

            time::sleep(Duration::from_millis(1)).await;
        }
    })
    .await;

    assert!(events.try_recv().is_err());
    client.disconnect().await.unwrap();
    client.connect().await.unwrap();
    let mut socket = accept(&listener).await;
    let id = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, frames()[4].get()).await;
    assert_event(&mut events, OHLCV, START).await;
    client.disconnect().await.unwrap();
}

#[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
#[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
async fn test_retired_subscribe_ack_does_not_activate_new_demand() {
    let (listener, addr) = listener().await;
    let (mut client, mut events) = client(addr);
    client.connect().await.unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let mut socket = accept(&listener).await;
    let old = command(&mut socket, "subscribe", &["ohlcv"]).await;
    client.unsubscribe(&unsubscription(OHLCV)).unwrap();
    client.subscribe(subscription(OHLCV)).unwrap();
    let frames = frames();
    revoke(&mut socket, OHLCV_CHANNEL).await;
    reply(&mut socket, "subscribed", &old, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, &at_open(frames[4].get(), START + MINUTE)).await;
    let remove = command(&mut socket, "unsubscribe", &["ohlcv"]).await;
    reply(&mut socket, "unsubscribed", &remove, &[OHLCV_CHANNEL], &[]).await;
    let current = command(&mut socket, "subscribe", &["ohlcv"]).await;
    reply(&mut socket, "subscribed", &current, &[OHLCV_CHANNEL], &[]).await;
    send(&mut socket, frames[4].get()).await;
    assert_event(&mut events, OHLCV, START).await;
    client.disconnect().await.unwrap();
}

#[cfg(all(feature = "simulation", madsim))]
#[rstest]
#[case::missing_ack(false)]
#[case::invalid_traffic_after_ack(true)]
fn test_failed_sessions_exhaust_reconnect_budget(#[case] acknowledge: bool) {
    use nautilus_common::live::dst::task;

    run_scoped_simulation(async {
        let (listener, addr) = listener().await;
        let (history, base_url) = history::peer(18081).await;

        let archive = task::spawn(async move {
            loop {
                let (peer, _) = history::read(&history).await;
                history::respond_listing(peer, json!([]), "2099-12-31T00:00:00Z").await;
            }
        });

        let (mut client, mut events) = configured_client(addr, format!("{base_url}/api/v1"));
        client.connect().await.unwrap();
        client.subscribe(subscription(OHLCV)).unwrap();
        let mut last_id = String::new();
        let mut since = None;

        for _ in 0..6 {
            let (peer, _) = time::timeout(Duration::from_secs(45), listener.accept())
                .await
                .unwrap()
                .unwrap();
            let mut socket = upgrade(peer).await;
            let id = if let Some(open) = since {
                replay_command(&mut socket, &[("ohlcv", open)]).await
            } else {
                command(&mut socket, "subscribe", &["ohlcv"]).await
            };

            assert_ne!(id, last_id);

            if acknowledge {
                reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;

                if since.is_some() {
                    send(
                        &mut socket,
                        &json!({
                            "op": "replayed", "id": id, "channel": OHLCV_CHANNEL,
                            "unavailable": true,
                        })
                        .to_string(),
                    )
                    .await;
                }

                since = Some(
                    get_atomic_clock_realtime().get_time_ns().as_u64() / 1_000 / MINUTE
                        * (MINUTE / 1_000),
                );
                time::sleep(Duration::from_secs(60)).await;
                send(&mut socket, r#"{"broken"#).await;
                socket
                    .send(Message::Ping(b"control".as_slice().into()))
                    .await
                    .unwrap();
                assert_eq!(
                    message(&mut socket).await,
                    Message::Pong(b"control".as_slice().into())
                );
            }

            last_id = id;
            let close = time::timeout(Duration::from_secs(35), socket.next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(close, Message::Close(_)));
        }

        assert!(
            time::timeout(Duration::from_secs(45), listener.accept())
                .await
                .is_err()
        );
        assert_eq!(
            client
                .subscribe(subscription(FLOW))
                .unwrap_err()
                .to_string(),
            "Aperiodic WebSocket session is unavailable"
        );
        assert!(events.try_recv().is_err());
        client.disconnect().await.unwrap();
        archive.abort();
    });
}

#[cfg(all(feature = "simulation", madsim))]
#[rstest]
fn test_application_heartbeat_extends_stream_deadline() {
    run_scoped_simulation(async {
        let (listener, addr) = listener().await;
        let (mut client, mut events) = client(addr);
        client.connect().await.unwrap();
        client.subscribe(subscription(OHLCV)).unwrap();
        let mut socket = accept(&listener).await;
        let id = command(&mut socket, "subscribe", &["ohlcv"]).await;
        reply(&mut socket, "subscribed", &id, &[OHLCV_CHANNEL], &[]).await;
        time::sleep(Duration::from_secs(60)).await;
        send(&mut socket, frames()[9].get()).await;
        time::sleep(Duration::from_secs(30)).await;
        send(&mut socket, frames()[4].get()).await;
        assert_event(&mut events, OHLCV, START).await;
        client.disconnect().await.unwrap();
    });
}

#[cfg(all(feature = "simulation", madsim))]
fn run_scoped_simulation(future: impl Future<Output = ()>) {
    let runtime = madsim::runtime::Runtime::new();
    nautilus_core::time::block_on_simulation(&runtime, future);
}

async fn listener() -> (TcpListener, std::net::SocketAddr) {
    #[cfg(all(feature = "simulation", madsim))]
    let addr: std::net::SocketAddr = "127.0.0.1:18996".parse().unwrap();
    #[cfg(not(all(feature = "simulation", madsim)))]
    let addr: std::net::SocketAddr = "127.0.0.1:0".parse().unwrap();
    let listener = TcpListener::bind(addr).await.unwrap();
    #[cfg(not(all(feature = "simulation", madsim)))]
    let addr = listener.local_addr().unwrap();
    (listener, addr)
}

fn client(addr: std::net::SocketAddr) -> (AperiodicDataClient, Events) {
    // Reconnect can request REST history even when a test only drives WebSocket frames
    configured_client(addr, "http://127.0.0.1:1/api/v1".into())
}

fn configured_client(
    addr: std::net::SocketAddr,
    base_url_http: String,
) -> (AperiodicDataClient, Events) {
    let (sender, events) = tokio::sync::mpsc::unbounded_channel();
    let config = AperiodicDataClientConfig::builder()
        .base_url_http(base_url_http)
        .base_url_ws(format!("ws://{addr}/v1/stream"))
        .api_key(SecretString::from("local-stream-key"))
        .publish_instrument(false)
        .build();

    (
        AperiodicDataClient::new(ClientId::from("APERIODIC"), config, sender.into()).unwrap(),
        events,
    )
}

fn subscription(dataset: AperiodicDataset) -> SubscribeCustomData {
    SubscribeCustomData::new(
        Some(ClientId::from("APERIODIC")),
        None,
        dataset.data_type(INSTRUMENT),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn unsubscription(dataset: AperiodicDataset) -> UnsubscribeCustomData {
    UnsubscribeCustomData::new(
        Some(ClientId::from("APERIODIC")),
        None,
        dataset.data_type(INSTRUMENT),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn channel_commands(since: Option<u64>) -> (SubscribeCustomData, UnsubscribeCustomData) {
    let channel =
        AperiodicChannel::new(OHLCV, "binance-futures", AperiodicInterval::Minute1).unwrap();
    let mut subscribe = subscription(OHLCV);
    subscribe.data_type = channel.data_type();
    subscribe.params = since.map(|open| Params::new([("since".into(), json!(open))].into()));
    let mut unsubscribe = unsubscription(OHLCV);
    unsubscribe.data_type = channel.data_type();
    (subscribe, unsubscribe)
}

async fn wide_command(socket: &mut Socket, since: Option<u64>) -> String {
    let mut filter = json!({"dataset": "ohlcv", "exchange": "binance-futures", "interval": "1m"});
    if let Some(since) = since {
        filter["since"] = json!(since);
    }

    wire_command(socket, "subscribe", json!([filter])).await
}

async fn wire_command(socket: &mut Socket, op: &str, channels: Value) -> String {
    let Message::Text(text) = message(socket).await else {
        panic!("expected subscription command");
    };

    let frame: Value = serde_json::from_str(&text).unwrap();
    let id = frame["id"].as_str().unwrap();
    assert_eq!(frame, json!({"op": op, "id": id, "channels": channels}));
    id.to_owned()
}

async fn accept(listener: &TcpListener) -> Socket {
    let (peer, _) = bounded(listener.accept()).await.unwrap();
    upgrade(peer).await
}

async fn upgrade(peer: TcpStream) -> Socket {
    bounded(accept_hdr_async(peer, |req: &Request, reply: Response| {
        assert_eq!(req.uri().path_and_query().unwrap().as_str(), "/v1/stream");
        assert_eq!(req.headers()["x-api-key"], "local-stream-key");
        assert_eq!(req.headers()["user-agent"], NAUTILUS_USER_AGENT);
        Ok(reply)
    }))
    .await
    .unwrap()
}

async fn bounded<F: Future>(future: F) -> F::Output {
    time::timeout(TEST_TIMEOUT, future).await.unwrap()
}

async fn message(socket: &mut Socket) -> Message {
    bounded(socket.next()).await.unwrap().unwrap()
}

async fn command(socket: &mut Socket, op: &str, datasets: &[&str]) -> String {
    let Message::Text(text) = message(socket).await else {
        panic!("expected subscription command");
    };

    let frame: Value = serde_json::from_str(&text).unwrap();
    let id = frame["id"].as_str().unwrap();

    let channels: Vec<_> = datasets
        .iter()
        .map(|dataset| {
            json!({
                "dataset": dataset, "exchange": "binance-futures", "interval": "1m",
                "symbols": ["perpetual-BTC-USDT:USDT"],
            })
        })
        .collect();

    assert_eq!(frame, json!({"op": op, "id": id, "channels": channels}));
    id.to_owned()
}

async fn replay_command(socket: &mut Socket, filters: &[(&str, u64)]) -> String {
    let Message::Text(text) = message(socket).await else {
        panic!("expected replay subscription command");
    };

    let frame: Value = serde_json::from_str(&text).unwrap();
    let id = frame["id"].as_str().unwrap();

    let channels: Vec<_> = filters
        .iter()
        .map(|(dataset, since)| {
            json!({
                "dataset": dataset, "exchange": "binance-futures", "interval": "1m",
                "symbols": ["perpetual-BTC-USDT:USDT"], "since": since,
            })
        })
        .collect();

    assert_eq!(
        frame,
        json!({"op": "subscribe", "id": id, "channels": channels})
    );
    id.to_owned()
}

fn candle_at(fixture: &str, open: u64) -> String {
    let mut row: Value = serde_json::from_str(fixture).unwrap();
    row["data"]["time"] = json!(open);
    row["data"]["day"] = json!(
        UnixNanos::from(open * 1_000)
            .to_datetime_utc()
            .to_zoned(TimeZone::UTC)
            .date()
            .to_string()
    );
    row.to_string()
}

fn replay_frame(channel: &str, open: u64, frame: &str) -> String {
    let frame: Value = serde_json::from_str(frame).unwrap();
    json!({"channel": channel, "replay": true, "time": open / 1_000, "data": [&frame["data"]]})
        .to_string()
}

async fn replay_finished(socket: &mut Socket, id: &str, channel: &str, open: u64) {
    send(
        socket,
        &json!({
            "op": "replayed", "id": id, "channel": channel,
            "from": open, "to": open, "bars": 1, "rows": 1, "missing": [], "truncated": false,
        })
        .to_string(),
    )
    .await;
}

async fn replay_session(wide: bool) -> (AperiodicDataClient, TcpListener, Socket, Events) {
    let (listener, addr) = listener().await;
    let (mut client, events) = client(addr);
    client.connect().await.unwrap();
    let since = START / 1_000;
    let stream = if wide {
        channel_commands(Some(since)).0
    } else {
        let mut stream = subscription(OHLCV);
        stream.params = Some(Params::new([("since".into(), json!(since))].into()));
        stream
    };

    client.subscribe(stream).unwrap();

    let socket = accept(&listener).await;
    (client, listener, socket, events)
}

async fn replay_page_command(socket: &mut Socket, wide: bool, open: u64) -> String {
    let since = open / 1_000;
    if wide {
        wide_command(socket, Some(since)).await
    } else {
        replay_command(socket, &[("ohlcv", since)]).await
    }
}

async fn send_ohlcv_replay(socket: &mut Socket, wide: bool, btc: &str, open: u64) {
    let btc = candle_at(btc, open);
    send(socket, &replay_frame(OHLCV_CHANNEL, open, &btc)).await;
    if wide {
        let eth = btc.replace("perpetual-BTC-USDT:USDT", "perpetual-ETH-USDT:USDT");
        send(socket, &replay_frame(OHLCV_CHANNEL, open, &eth)).await;
    }
}

async fn assert_replayed_ohlcv(events: &mut Events, wide: bool, open: u64) {
    assert_ohlcv(
        events,
        "perpetual-BTC-USDT:USDT",
        open,
        AperiodicRowSource::Replay,
    )
    .await;

    if wide {
        assert_ohlcv(
            events,
            "perpetual-ETH-USDT:USDT",
            open,
            AperiodicRowSource::Replay,
        )
        .await;
    }
}

async fn replay_truncated(socket: &mut Socket, id: &str, to: Option<u64>) {
    let mut frame =
        json!({"op": "replayed", "id": id, "channel": OHLCV_CHANNEL, "truncated": true});

    if let Some(to) = to {
        frame["to"] = json!(to);
    }

    send(socket, &frame.to_string()).await;
}

async fn assert_ohlcv(events: &mut Events, symbol: &str, open: u64, source: AperiodicRowSource) {
    let data = next_data(events).await;
    let series = AperiodicSeries::new(
        OHLCV,
        "binance-futures",
        symbol,
        AperiodicInterval::Minute1,
        AperiodicClock::Arrival,
    )
    .unwrap();
    assert_eq!(data.data_type, series.data_type());
    assert_eq!(data.data.ts_event().as_u64(), (open + MINUTE) * 1_000);
    let row = data.data.as_any();
    let actual_source = if let Some(bar) = row.downcast_ref::<AperiodicOhlcv>() {
        bar.source
    } else {
        row.downcast_ref::<AperiodicAggregate>().unwrap().source
    };

    assert_eq!(actual_source, source);
}

async fn reply(socket: &mut Socket, op: &str, id: &str, channels: &[&str], rejected: &[&str]) {
    let rejected: Vec<_> = rejected.iter().map(|channel| json!({"channel": channel, "code": "not_entitled", "message": "test rejection"})).collect();
    send(
        socket,
        &json!({"op": op, "id": id, "channels": channels, "rejected": rejected}).to_string(),
    )
    .await;
}

async fn revoke(socket: &mut Socket, channel: &str) {
    send(
        socket,
        &json!({"op": "unsubscribed", "channels": [channel], "rejected": []}).to_string(),
    )
    .await;
}

async fn send(socket: &mut Socket, text: &str) {
    bounded(socket.send(Message::text(text))).await.unwrap();
}

fn frames() -> Vec<Box<RawValue>> {
    // Keep fixture intervals in the past on both the native and simulated clocks
    let frames = include_str!("../../test_data/stream.json")
        .replace("2026-08-02", "2020-01-02")
        .replace("1785628860000000", &START.to_string())
        .replace("1785628800000000", &(START - MINUTE).to_string())
        .replace("1785628800000", &((START - MINUTE) / 1_000).to_string());
    serde_json::from_str(&frames).unwrap()
}

fn at_open(frame: &str, open: u64) -> String {
    frame.replace(&START.to_string(), &open.to_string())
}

async fn next_data(events: &mut Events) -> CustomData {
    let Some(DataEvent::Data(Data::Custom(data))) = bounded(events.recv()).await else {
        panic!("expected live custom data");
    };

    data
}

async fn assert_event(events: &mut Events, dataset: AperiodicDataset, open: u64) {
    let data = next_data(events).await;
    assert_eq!(data.data_type, dataset.data_type(INSTRUMENT));
    assert_eq!(
        data.data.ts_event(),
        UnixNanos::from((open + MINUTE) * 1_000)
    );
}
