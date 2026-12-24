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

use nautilus_model::{
    enums::BarIntervalType::{self, LeftOpen, RightOpen},
    instruments::stubs::equity_aapl,
};

use super::*;

#[rstest]
fn test_request_scoped_bar_aggregator_runs_alongside_live_subscription(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let live_subscribe = DataCommand::Subscribe(SubscribeCommand::Bars(SubscribeBars::new(
        bar_type,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )));
    data_engine.execute(live_subscribe);

    let make_trade = |ts: u64, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from("0.65000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    data_engine.process_data(Data::Trade(make_trade(1_000, "live-1")));
    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(1_000)),
    );

    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": false,
    }))
    .unwrap();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params.clone()),
    );
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(
        request.clone(),
    )));

    assert_eq!(
        recorder.borrow().last(),
        Some(&DataCommand::Request(RequestCommand::Trades(request))),
    );

    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![make_trade(2_000, "historical-1")],
        None,
        None,
        UnixNanos::from(2_000),
        Some(params),
    )));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(2_000)),
        "request-scoped aggregator must process the historical response",
    );

    data_engine.process_data(Data::Trade(make_trade(3_000, "live-2")));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(3_000)),
        "live aggregator must remain subscribed after request cleanup",
    );
}

#[rstest]
fn test_request_scoped_quote_bar_aggregators_handle_multiple_bar_types(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let one_tick = BarType::from(format!("{instrument_id}-1-TICK-BID-INTERNAL").as_str());
    let two_tick = BarType::from(format!("{instrument_id}-2-TICK-BID-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [one_tick.to_string(), two_tick.to_string()],
        "update_subscriptions": false,
    }))
    .unwrap();

    let request = RequestQuotes::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params.clone()),
    );
    data_engine.execute(DataCommand::Request(RequestCommand::Quotes(request)));

    let make_quote = |ts: u64, bid: &str| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from("0.65010"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    data_engine.response(DataResponse::Quotes(QuotesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![make_quote(1_000, "0.65000"), make_quote(2_000, "0.65001")],
        None,
        None,
        UnixNanos::from(2_000),
        Some(params),
    )));

    assert_eq!(
        cache.borrow().bar(&one_tick).map(|bar| bar.ts_event),
        Some(UnixNanos::from(2_000)),
    );
    assert_eq!(
        cache.borrow().bar(&two_tick).map(|bar| bar.ts_event),
        Some(UnixNanos::from(2_000)),
    );
}

#[rstest]
fn test_request_scoped_bar_aggregation_deduplicates_bar_types(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-3-TICK-BID-INTERNAL").as_str());

    let params = || -> Params {
        serde_json::from_value(json!({
        "bar_types": [bar_type.to_string(), bar_type.to_string()],
        "update_subscriptions": false,
        }))
        .unwrap()
    };

    let request_id = UUID4::new();

    let request = RequestQuotes::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params()),
    );
    data_engine.execute(DataCommand::Request(RequestCommand::Quotes(request)));

    let make_quote = |ts: u64, bid: &str| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from("0.65010"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    data_engine.response(DataResponse::Quotes(QuotesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![make_quote(1_000, "0.65000"), make_quote(2_000, "0.65001")],
        None,
        None,
        UnixNanos::from(2_000),
        Some(params()),
    )));

    assert_eq!(cache.borrow().bar(&bar_type), None);

    let request_id = UUID4::new();

    let request = RequestQuotes::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params()),
    );
    data_engine.execute(DataCommand::Request(RequestCommand::Quotes(request)));

    data_engine.response(DataResponse::Quotes(QuotesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![
            make_quote(1_000, "0.65000"),
            make_quote(2_000, "0.65001"),
            make_quote(3_000, "0.65002"),
        ],
        None,
        None,
        UnixNanos::from(3_000),
        Some(params()),
    )));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(3_000)),
    );
}

#[rstest]
fn test_request_scoped_bar_aggregation_does_not_publish_to_live_topic(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let (handler, saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler, None);

    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": false,
    }))
    .unwrap();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params.clone()),
    );
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(request)));

    let trade = TradeTick::new(
        instrument_id,
        Price::from("0.65000"),
        Quantity::from("1000"),
        AggressorSide::Buy,
        TradeId::new("historical-1"),
        UnixNanos::from(1_000),
        UnixNanos::from(1_000),
    );
    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![trade],
        None,
        None,
        UnixNanos::from(1_000),
        Some(params),
    )));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(1_000)),
    );
    assert!(saver.get_messages().is_empty());
}

#[rstest]
fn test_request_scoped_time_bar_aggregation_handles_trade_response(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-SECOND-LAST-INTERNAL").as_str());
    let (handler, saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler, None);

    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": false,
    }))
    .unwrap();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params.clone()),
    );
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(request)));

    let make_trade = |ts: u64, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from("0.65000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![
            make_trade(0, "historical-1"),
            make_trade(1_000_000_000, "historical-2"),
        ],
        None,
        None,
        UnixNanos::from(1_000_000_000),
        Some(params),
    )));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(1_000_000_000)),
    );
    assert!(saver.get_messages().is_empty());
}

#[rstest]
#[case("1-TICK-LAST-INTERNAL@1-TICK-EXTERNAL", 1_000, "1000")]
#[case("2-SECOND-MARK-INTERNAL@1-SECOND-EXTERNAL", 2_000_000_000, "0")]
#[case("2-SECOND-INDEX-INTERNAL@1-SECOND-EXTERNAL", 2_000_000_000, "0")]
fn test_request_scoped_composite_bar_aggregator_handles_bar_response(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] specification: &str,
    #[case] ts: u64,
    #[case] volume: &str,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let composite = BarType::from(format!("{instrument_id}-{specification}").as_str());
    let source = composite.composite();
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [composite.to_string()],
        "update_subscriptions": false,
    }))
    .unwrap();

    let request = RequestBars::new(
        source,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params.clone()),
    );
    data_engine.execute(DataCommand::Request(RequestCommand::Bars(request)));

    let bar = Bar::new(
        source,
        Price::from("0.65000"),
        Price::from("0.65000"),
        Price::from("0.65000"),
        Price::from("0.65000"),
        Quantity::from(volume),
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    );
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        request_id,
        client_id,
        source,
        vec![bar],
        None,
        None,
        UnixNanos::from(ts),
        Some(params),
    )));

    let expected = Bar {
        bar_type: composite.standard(),
        ..bar
    };

    assert_eq!(cache.borrow().bar(&composite.standard()), Some(&expected),);
}

#[rstest]
#[case("MARK")]
#[case("INDEX")]
fn test_historical_reference_bar_rejects_quote_request(
    data_engine: Rc<RefCell<DataEngine>>,
    client_id: ClientId,
    #[case] source: &str,
    #[values("", "@1-SECOND-EXTERNAL")] composite: &str,
) {
    let mut engine = data_engine.borrow_mut();
    let id = InstrumentId::from("AUD/USD.SIM");
    let bar_type = format!("{id}-1-MINUTE-{source}-INTERNAL{composite}");
    let params: Params = serde_json::from_value(json!({"bar_types": [&bar_type]})).unwrap();

    let quotes = RequestQuotes::new(
        id,
        None,
        None,
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
    );

    let e = engine
        .execute_request(RequestCommand::Quotes(quotes))
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        format!(
            "Cannot request {bar_type}: historical MARK and INDEX aggregation requires source bars"
        ),
    );
    assert_eq!(engine.bar_aggregation_snapshots(id).count(), 0);
}

#[rstest]
fn test_historical_reference_bar_rejects_mismatched_bar_interval(
    data_engine: Rc<RefCell<DataEngine>>,
    client_id: ClientId,
) {
    let mut engine = data_engine.borrow_mut();
    let target = "AUD/USD.SIM-5-MINUTE-INDEX-INTERNAL@1-SECOND-EXTERNAL";
    let source = BarType::from("AUD/USD.SIM-1-MINUTE-INDEX-EXTERNAL");
    let params: Params = serde_json::from_value(json!({"bar_types": [target]})).unwrap();

    let request = RequestBars::new(
        source,
        None,
        None,
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
    );

    let e = engine
        .execute_request(RequestCommand::Bars(request))
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        format!(
            "Cannot aggregate {target} from {source}: the specified source bar chain is disconnected"
        ),
    );
    assert_eq!(
        engine
            .bar_aggregation_snapshots(source.instrument_id())
            .count(),
        0
    );
}

#[rstest]
fn test_update_subscriptions_request_aggregator_can_be_started_live_after_response(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let (handler, saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler, None);

    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params.clone()),
    );
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(request)));

    let make_trade = |ts: u64, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from("0.65000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![make_trade(1_000, "historical-1")],
        None,
        None,
        UnixNanos::from(1_000),
        Some(params),
    )));

    assert!(saver.get_messages().is_empty());

    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
        SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ),
    )));
    data_engine.process_data(Data::Trade(make_trade(2_000, "live-1")));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(2_000)),
    );
    let messages = saver.get_messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].ts_event, UnixNanos::from(2_000));
}

#[rstest]
fn test_update_subscriptions_request_aggregator_can_subscribe_before_response(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let (handler, saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler, None);

    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params.clone()),
    );
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(request)));

    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
        SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ),
    )));

    let make_trade = |ts: u64, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from("0.65000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![make_trade(1_000, "historical-1")],
        None,
        None,
        UnixNanos::from(1_000),
        Some(params),
    )));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(1_000)),
    );
    assert!(saver.get_messages().is_empty());

    data_engine.process_data(Data::Trade(make_trade(2_000, "live-1")));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(2_000)),
    );
    let messages = saver.get_messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].ts_event, UnixNanos::from(2_000));
}

#[rstest]
#[case::request_failed(true)]
#[case::late_response(false)]
fn test_update_subscriptions_request_after_stop_keeps_time_bar_timer_stopped(
    #[case] fail_request: bool,
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(Rc::clone(&clock), Rc::clone(&cache), None);
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-MINUTE-LAST-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    let (response_handler, response_saver) =
        get_typed_message_saving_handler::<DataResponseEnvelope>(None);
    msgbus::register_response_handler(&request_id, response_handler);

    data_engine.execute(DataCommand::Request(RequestCommand::Trades(
        RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ),
    )));
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
        SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ),
    )));

    data_engine.stop();

    if fail_request {
        data_engine.request_failed(DataRequestFailed {
            request_id,
            reason: "cancelled at shutdown".to_string(),
            response: None,
        });
    } else {
        data_engine.response(DataResponse::Trades(TradesResponse::new(
            request_id,
            client_id,
            instrument_id,
            vec![TradeTick::new(
                instrument_id,
                Price::from("0.65000"),
                Quantity::from("1000"),
                AggressorSide::Buy,
                TradeId::new("historical-1"),
                UnixNanos::from(1_000),
                UnixNanos::from(1_000),
            )],
            None,
            None,
            UnixNanos::from(1_000),
            Some(params),
        )));
    }

    let responses = response_saver.get_messages();
    assert_eq!(responses.len(), 1);
    assert!(responses[0].completed());
    assert_eq!(responses[0].failure_reason().is_some(), fail_request);
    assert_eq!(clock.borrow().timer_count(), 0);

    data_engine.start();

    assert_eq!(clock.borrow().timer_count(), 1);
}

#[rstest]
#[case::live_subscription_retained(false)]
#[case::live_subscription_released(true)]
fn test_request_bar_aggregation_after_unsubscribe(
    #[case] unsubscribe_before_response: bool,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    const SECOND: u64 = 1_000_000_000;

    // Zero timer starts mean now, so use a nonzero five-minute boundary
    let open_ns = 1_700_000_100 * SECOND;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument = equity_aapl();
    let venue = instrument.id().venue;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::Equity(instrument))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let source_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
    let composite = BarType::from("AAPL.XNAS-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [composite.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    let (response_handler, response_saver) =
        get_typed_message_saving_handler::<DataResponseEnvelope>(None);
    msgbus::register_response_handler(&request_id, response_handler);
    data_engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            source_type,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        )))
        .unwrap();

    let (handler, live_saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(composite.standard());
    msgbus::subscribe_bars(topic.into(), handler.clone(), None);
    data_engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            composite,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
        .unwrap();

    let unsubscribe = UnsubscribeCommand::Bars(UnsubscribeBars::new(
        composite,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    ));

    if unsubscribe_before_response {
        // Release the exact-topic handler before the command, as DataActorCore does
        msgbus::unsubscribe_bars(topic.into(), &handler);
        data_engine.execute_unsubscribe(&unsubscribe).unwrap();
    }

    let subscriptions_before_response = data_engine.subscribed_bars();
    let source_unsubscribed = recorder.borrow().iter().any(|command| {
        matches!(
            command,
            DataCommand::Unsubscribe(UnsubscribeCommand::Bars(cmd))
                if cmd.single_bar_type().ok() == Some(source_type)
        )
    });
    let source: Vec<_> = (0..5)
        .map(|minute| {
            let close_time = UnixNanos::from(open_ns + (minute + 1) * 60 * SECOND);
            Bar::new(
                source_type,
                Price::from(format!("{}.00", 100 + minute).as_str()),
                Price::from(format!("{}.00", 102 + minute).as_str()),
                Price::from(format!("{}.00", 99 + minute).as_str()),
                Price::from(format!("{}.00", 101 + minute).as_str()),
                Quantity::from("10"),
                close_time,
                close_time,
            )
        })
        .collect();
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        request_id,
        client_id,
        source_type,
        source.clone(),
        None,
        None,
        UnixNanos::from(open_ns + 300 * SECOND),
        Some(params),
    )));

    // Capture the results before normal teardown can affect their observability
    let cached_source = cache.borrow().bars(&source_type).unwrap_or_default();
    let aggregated = cache
        .borrow()
        .bars(&composite.standard())
        .unwrap_or_default();
    let responses = response_saver.get_messages();
    let handler_consumed = stub_msgbus
        .borrow()
        .get_response_handler(&request_id)
        .is_none();
    let subscriptions_after_response = data_engine.subscribed_bars();

    if !unsubscribe_before_response {
        msgbus::unsubscribe_bars(topic.into(), &handler);
        data_engine.execute_unsubscribe(&unsubscribe).unwrap();
    }
    data_engine.stop();
    data_engine.dispose();

    assert_eq!(source_unsubscribed, unsubscribe_before_response);
    assert_eq!(cached_source.len(), source.len());
    assert!(source.iter().all(|bar| cached_source.contains(bar)));
    assert_eq!(responses.len(), 1);
    assert!(responses[0].completed());
    assert!(responses[0].failure_reason().is_none());
    let Some(DataResponse::Bars(response)) = responses[0].response() else {
        panic!("Expected the original historical bars response");
    };
    assert_eq!(response.data.as_ref(), source.as_slice());
    assert!(handler_consumed);
    assert!(live_saver.get_messages().is_empty());

    if unsubscribe_before_response {
        assert!(subscriptions_before_response.is_empty());
        assert!(subscriptions_after_response.is_empty());
    } else {
        assert!(subscriptions_before_response.contains(&composite.standard()));
        assert!(subscriptions_after_response.contains(&composite.standard()));
    }

    assert_eq!(
        aggregated,
        vec![Bar::new(
            composite.standard(),
            Price::from("100.00"),
            Price::from("106.00"),
            Price::from("99.00"),
            Price::from("105.00"),
            Quantity::from("50"),
            UnixNanos::from(1_700_000_400_000_000_000),
            UnixNanos::from(1_700_000_400_000_000_000),
        )],
    );
}

#[rstest]
fn test_request_bar_aggregation_after_resubscribe(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    data_engine
        .execute_request(RequestCommand::Trades(RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        )))
        .unwrap();
    let subscribe = || {
        SubscribeCommand::Bars(SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
    };
    let unsubscribe = || {
        UnsubscribeCommand::Bars(UnsubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
    };
    let make_trade = |ts: u64, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from("0.65000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };
    let (handler, saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler.clone(), None);
    data_engine.execute_subscribe(subscribe()).unwrap();

    // The released subscription's buffered trade must not reappear after resubscribing
    data_engine.process_data(Data::Trade(make_trade(2_000, "released-live")));
    msgbus::unsubscribe_bars(topic.into(), &handler);
    data_engine.execute_unsubscribe(&unsubscribe()).unwrap();
    let released_subscriptions = data_engine.subscribed_bars();

    msgbus::subscribe_bars(topic.into(), handler.clone(), None);
    data_engine.execute_subscribe(subscribe()).unwrap();
    let resubscribed = data_engine.subscribed_bars();
    data_engine.process_data(Data::Trade(make_trade(2_500, "new-buffered-live")));
    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![make_trade(1_000, "historical")],
        None,
        None,
        UnixNanos::from(1_000),
        Some(params),
    )));
    let historical_bars = cache.borrow().bars(&bar_type).unwrap_or_default();
    let historical_messages = saver.get_messages();
    let active_after_response = data_engine.subscribed_bars();
    data_engine.process_data(Data::Trade(make_trade(3_000, "resubscribed-live")));
    let live_messages = saver.get_messages();

    msgbus::unsubscribe_bars(topic.into(), &handler);
    data_engine.execute_unsubscribe(&unsubscribe()).unwrap();
    data_engine.stop();
    data_engine.dispose();

    let historical_bar = Bar::new(
        bar_type,
        Price::from("0.65000"),
        Price::from("0.65000"),
        Price::from("0.65000"),
        Price::from("0.65000"),
        Quantity::from("1000"),
        UnixNanos::from(1_000),
        UnixNanos::from(1_000),
    );
    assert!(released_subscriptions.is_empty());
    assert!(resubscribed.contains(&bar_type));
    assert!(active_after_response.contains(&bar_type));
    assert_eq!(historical_bars.len(), 2);
    assert!(historical_bars.contains(&historical_bar));
    assert!(historical_bars.contains(&Bar {
        ts_event: UnixNanos::from(2_500),
        ts_init: UnixNanos::from(2_500),
        ..historical_bar
    }));
    assert!(historical_messages.is_empty());
    assert_eq!(
        live_messages,
        vec![Bar {
            ts_event: UnixNanos::from(3_000),
            ts_init: UnixNanos::from(3_000),
            ..historical_bar
        }]
    );
}

#[rstest]
fn test_request_bar_aggregation_failure_after_unsubscribe(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    let request = |request_id| {
        RequestCommand::Trades(RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ))
    };
    let failed_id = UUID4::new();
    let (response_handler, response_saver) =
        get_typed_message_saving_handler::<DataResponseEnvelope>(None);
    msgbus::register_response_handler(&failed_id, response_handler.clone());
    data_engine.execute_request(request(failed_id)).unwrap();
    let (handler, _) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler.clone(), None);
    data_engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
        .unwrap();
    msgbus::unsubscribe_bars(topic.into(), &handler);
    data_engine
        .execute_unsubscribe(&UnsubscribeCommand::Bars(UnsubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
        .unwrap();
    let subscriptions_before_failure = data_engine.subscribed_bars();
    data_engine.request_failed(DataRequestFailed {
        request_id: failed_id,
        reason: "Historical data unavailable".to_owned(),
        response: None,
    });
    let failed_responses = response_saver.get_messages();
    let subscriptions_after_failure = data_engine.subscribed_bars();
    let bars_after_failure = cache.borrow().bar_count(&bar_type);

    // A new request for the same bar type must still complete after the failure
    let next_id = UUID4::new();
    msgbus::register_response_handler(&next_id, response_handler);
    data_engine.execute_request(request(next_id)).unwrap();
    let trade = TradeTick::new(
        instrument_id,
        Price::from("0.65000"),
        Quantity::from("1000"),
        AggressorSide::Buy,
        TradeId::new("next-history"),
        UnixNanos::from(1_000),
        UnixNanos::from(1_000),
    );
    data_engine.response(DataResponse::Trades(TradesResponse::new(
        next_id,
        client_id,
        instrument_id,
        vec![trade],
        None,
        None,
        UnixNanos::from(1_000),
        Some(params),
    )));
    let responses = response_saver.get_messages();
    let bars = cache.borrow().bars(&bar_type).unwrap_or_default();
    data_engine.stop();
    data_engine.dispose();

    assert!(subscriptions_before_failure.is_empty());
    assert!(subscriptions_after_failure.is_empty());
    assert_eq!(bars_after_failure, 0);
    assert_eq!(failed_responses.len(), 1);
    assert_eq!(failed_responses[0].correlation_id(), &failed_id);
    assert!(failed_responses[0].completed());
    assert_eq!(
        failed_responses[0].failure_reason(),
        Some("Historical data unavailable")
    );
    assert!(failed_responses[0].response().is_none());
    assert_eq!(responses.len(), 2);
    assert_eq!(responses[1].correlation_id(), &next_id);
    assert!(responses[1].completed());
    assert!(responses[1].failure_reason().is_none());
    assert_eq!(
        bars,
        vec![Bar::new(
            bar_type,
            Price::from("0.65000"),
            Price::from("0.65000"),
            Price::from("0.65000"),
            Price::from("0.65000"),
            Quantity::from("1000"),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
        )]
    );
}

#[rstest]
fn test_request_bar_aggregation_chain_after_unsubscribe(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    const SECOND: u64 = 1_000_000_000;
    let _ = stub_msgbus;

    // Both historical intervals start at the same nonzero ten-minute boundary
    let open_ns = 1_700_000_400 * SECOND;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument = equity_aapl();
    let venue = instrument.id().venue;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::Equity(instrument))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let source_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
    let five_minute = BarType::from("AAPL.XNAS-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let ten_minute = BarType::from("AAPL.XNAS-10-MINUTE-LAST-INTERNAL@5-MINUTE-INTERNAL");
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [five_minute.to_string(), ten_minute.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    let (response_handler, response_saver) =
        get_typed_message_saving_handler::<DataResponseEnvelope>(None);
    msgbus::register_response_handler(&request_id, response_handler);
    data_engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            source_type,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        )))
        .unwrap();
    let (handler, live_saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(ten_minute.standard());
    msgbus::subscribe_bars(topic.into(), handler.clone(), None);

    for bar_type in [five_minute, ten_minute] {
        data_engine
            .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
                bar_type,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
            )))
            .unwrap();
    }

    // Releasing the only public consumer also releases its internal live source
    msgbus::unsubscribe_bars(topic.into(), &handler);
    data_engine
        .execute_unsubscribe(&UnsubscribeCommand::Bars(UnsubscribeBars::new(
            ten_minute,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
        .unwrap();
    let subscriptions_before_response = data_engine.subscribed_bars();
    let source_unsubscribed = recorder.borrow().iter().any(|command| {
        matches!(
            command,
            DataCommand::Unsubscribe(UnsubscribeCommand::Bars(cmd))
                if cmd.single_bar_type().ok() == Some(source_type)
        )
    });
    let source: Vec<_> = (0..10)
        .map(|minute| {
            let close_time = UnixNanos::from(open_ns + (minute + 1) * 60 * SECOND);
            Bar::new(
                source_type,
                Price::from(format!("{}.00", 100 + minute).as_str()),
                Price::from(format!("{}.00", 102 + minute).as_str()),
                Price::from(format!("{}.00", 99 + minute).as_str()),
                Price::from(format!("{}.00", 101 + minute).as_str()),
                Quantity::from("10"),
                close_time,
                close_time,
            )
        })
        .collect();
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        request_id,
        client_id,
        source_type,
        source.clone(),
        None,
        None,
        UnixNanos::from(open_ns + 600 * SECOND),
        Some(params),
    )));
    let cached_source = cache.borrow().bars(&source_type).unwrap_or_default();
    let five_minute_bars = cache
        .borrow()
        .bars(&five_minute.standard())
        .unwrap_or_default();
    let ten_minute_bars = cache
        .borrow()
        .bars(&ten_minute.standard())
        .unwrap_or_default();
    let subscriptions_after_response = data_engine.subscribed_bars();
    let responses = response_saver.get_messages();
    data_engine.stop();
    data_engine.dispose();

    let expected_bar = |bar_type, prices: [&str; 4], volume: &str, timestamp: u64| {
        Bar::new(
            bar_type,
            Price::from(prices[0]),
            Price::from(prices[1]),
            Price::from(prices[2]),
            Price::from(prices[3]),
            Quantity::from(volume),
            UnixNanos::from(timestamp),
            UnixNanos::from(timestamp),
        )
    };
    assert!(subscriptions_before_response.is_empty());
    assert!(subscriptions_after_response.is_empty());
    assert!(source_unsubscribed);
    assert_eq!(cached_source.len(), 10);
    assert!(source.iter().all(|bar| cached_source.contains(bar)));
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].correlation_id(), &request_id);
    assert!(responses[0].completed());
    assert!(responses[0].failure_reason().is_none());
    let Some(DataResponse::Bars(response)) = responses[0].response() else {
        panic!("Expected the original historical bars response");
    };
    assert_eq!(response.data.as_ref(), source.as_slice());
    assert!(live_saver.get_messages().is_empty());
    assert_eq!(five_minute_bars.len(), 2);
    assert!(five_minute_bars.contains(&expected_bar(
        five_minute.standard(),
        ["100.00", "106.00", "99.00", "105.00"],
        "50",
        1_700_000_700_000_000_000,
    )));
    assert!(five_minute_bars.contains(&expected_bar(
        five_minute.standard(),
        ["105.00", "111.00", "104.00", "110.00"],
        "50",
        1_700_001_000_000_000_000,
    )));
    assert_eq!(
        ten_minute_bars,
        vec![expected_bar(
            ten_minute.standard(),
            ["100.00", "111.00", "99.00", "110.00"],
            "100",
            1_700_001_000_000_000_000,
        )]
    );
}

#[rstest]
#[case::trades(PriceType::Last)]
#[case::quotes(PriceType::Bid)]
fn test_request_bar_aggregation_after_batch_unsubscribe(
    #[case] price_type: PriceType,
    #[values(false, true)] resubscribe_before_response: bool,
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let source = BarType::from(format!("{instrument_id}-1-TICK-{price_type}-INTERNAL").as_str());
    let composite = BarType::from(
        format!("{instrument_id}-2-TICK-{price_type}-INTERNAL@1-TICK-INTERNAL").as_str(),
    );
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [source.to_string(), composite.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    let (response_handler, response_saver) =
        get_typed_message_saving_handler::<DataResponseEnvelope>(None);
    msgbus::register_response_handler(&request_id, response_handler);
    let request = if price_type == PriceType::Last {
        RequestCommand::Trades(RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ))
    } else {
        RequestCommand::Quotes(RequestQuotes::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ))
    };
    data_engine.execute_request(request).unwrap();

    let (bar_handler, bar_saver) = get_typed_message_saving_handler::<Bar>(None);

    for bar_type in [source, composite] {
        let topic = switchboard::get_bars_topic(bar_type.standard());
        msgbus::subscribe_bars(topic.into(), bar_handler.clone(), None);
    }
    let subscribe_bars = || {
        SubscribeCommand::Bars(SubscribeBars::new(
            vec![source, composite],
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
    };
    data_engine.execute_subscribe(subscribe_bars()).unwrap();

    let (trade_handler, trade_saver) =
        get_typed_message_saving_handler::<TradeTick>(Some(Ustr::from("remaining-consumer")));
    let (quote_handler, quote_saver) =
        get_typed_message_saving_handler::<QuoteTick>(Some(Ustr::from("remaining-consumer")));
    let subscribe = if price_type == PriceType::Last {
        let topic = switchboard::get_trades_topic(instrument_id);
        msgbus::subscribe_trades(topic.into(), trade_handler.clone(), None);
        SubscribeCommand::Trades(SubscribeTrades::new(
            instrument_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
    } else {
        let topic = switchboard::get_quotes_topic(instrument_id);
        msgbus::subscribe_quotes(topic.into(), quote_handler.clone(), None);
        SubscribeCommand::Quotes(SubscribeQuotes::new(
            instrument_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
    };
    data_engine.execute_subscribe(subscribe).unwrap();
    let subscribe_count = recorder
        .borrow()
        .iter()
        .filter(|command| {
            matches!(
                command,
                DataCommand::Subscribe(SubscribeCommand::Trades(_) | SubscribeCommand::Quotes(_))
            )
        })
        .count();
    let unsubscribe_count = || {
        recorder
            .borrow()
            .iter()
            .filter(|command| {
                matches!(
                    command,
                    DataCommand::Unsubscribe(
                        UnsubscribeCommand::Trades(_) | UnsubscribeCommand::Quotes(_)
                    )
                )
            })
            .count()
    };

    // The actor releases both bar handlers before its composite-first batch command
    for bar_type in [composite, source] {
        let topic = switchboard::get_bars_topic(bar_type.standard());
        msgbus::unsubscribe_bars(topic.into(), &bar_handler);
    }
    let unsubscribe_bars = || {
        UnsubscribeCommand::Bars(UnsubscribeBars::new(
            vec![composite, source],
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
    };
    data_engine
        .execute_unsubscribe(&unsubscribe_bars())
        .unwrap();

    if resubscribe_before_response {
        for bar_type in [source, composite] {
            let topic = switchboard::get_bars_topic(bar_type.standard());
            msgbus::subscribe_bars(topic.into(), bar_handler.clone(), None);
        }
        data_engine.execute_subscribe(subscribe_bars()).unwrap();

        for bar_type in [composite, source] {
            let topic = switchboard::get_bars_topic(bar_type.standard());
            msgbus::unsubscribe_bars(topic.into(), &bar_handler);
        }
        data_engine
            .execute_unsubscribe(&unsubscribe_bars())
            .unwrap();
    }

    let releases_before_response = unsubscribe_count();
    let feed_before_response = if price_type == PriceType::Last {
        data_engine.subscribed_trades()
    } else {
        data_engine.subscribed_quotes()
    };
    let bars_before_response = data_engine.subscribed_bars();
    let make_trade = |ts: u64, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from("0.65000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };
    let make_quote = |ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from("0.65000"),
            Price::from("0.65020"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };
    let historical_trades = vec![
        make_trade(1_000, "history-1"),
        make_trade(2_000, "history-2"),
    ];
    let historical_quotes = vec![make_quote(1_000), make_quote(2_000)];
    let live_trade = make_trade(3_000, "remaining-live");
    let live_quote = make_quote(3_000);
    let response = if price_type == PriceType::Last {
        data_engine.process_data(Data::Trade(live_trade));
        DataResponse::Trades(TradesResponse::new(
            request_id,
            client_id,
            instrument_id,
            historical_trades.clone(),
            None,
            None,
            UnixNanos::from(2_000),
            Some(params),
        ))
    } else {
        data_engine.process_data(Data::Quote(live_quote));
        DataResponse::Quotes(QuotesResponse::new(
            request_id,
            client_id,
            instrument_id,
            historical_quotes.clone(),
            None,
            None,
            UnixNanos::from(2_000),
            Some(params),
        ))
    };
    data_engine.response(response);
    let source_bars = cache.borrow().bars(&source).unwrap_or_default();
    let composite_bars = cache
        .borrow()
        .bars(&composite.standard())
        .unwrap_or_default();
    let responses = response_saver.get_messages();
    let handler_consumed = stub_msgbus
        .borrow()
        .get_response_handler(&request_id)
        .is_none();
    let feed_after_response = if price_type == PriceType::Last {
        data_engine.subscribed_trades()
    } else {
        data_engine.subscribed_quotes()
    };
    let bars_after_response = data_engine.subscribed_bars();
    let releases_after_response = unsubscribe_count();
    let trades_received = trade_saver.get_messages();
    let quotes_received = quote_saver.get_messages();

    let unsubscribe = if price_type == PriceType::Last {
        let topic = switchboard::get_trades_topic(instrument_id);
        msgbus::unsubscribe_trades(topic.into(), &trade_handler);
        UnsubscribeCommand::Trades(UnsubscribeTrades::new(
            instrument_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
    } else {
        let topic = switchboard::get_quotes_topic(instrument_id);
        msgbus::unsubscribe_quotes(topic.into(), &quote_handler);
        UnsubscribeCommand::Quotes(UnsubscribeQuotes::new(
            instrument_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ))
    };
    data_engine.execute_unsubscribe(&unsubscribe).unwrap();
    let final_release_count = unsubscribe_count();
    let final_feed = if price_type == PriceType::Last {
        data_engine.subscribed_trades()
    } else {
        data_engine.subscribed_quotes()
    };
    data_engine.stop();
    data_engine.dispose();

    assert_eq!(subscribe_count, 1);
    assert_eq!(releases_before_response, 0);
    assert_eq!(releases_after_response, 0);
    assert_eq!(feed_before_response, vec![instrument_id]);
    assert_eq!(feed_after_response, vec![instrument_id]);
    assert!(bars_before_response.is_empty());
    assert!(bars_after_response.is_empty());

    if price_type == PriceType::Last {
        assert_eq!(trades_received, vec![live_trade]);
        assert!(quotes_received.is_empty());
    } else {
        assert_eq!(quotes_received, vec![live_quote]);
        assert!(trades_received.is_empty());
    }
    assert!(bar_saver.get_messages().is_empty());
    assert_eq!(responses.len(), 1);
    assert_eq!(responses[0].correlation_id(), &request_id);
    assert!(responses[0].completed());
    assert!(responses[0].failure_reason().is_none());
    assert!(handler_consumed);

    match responses[0].response() {
        Some(DataResponse::Trades(response)) if price_type == PriceType::Last => {
            assert_eq!(response.data.as_ref(), historical_trades.as_slice());
        }
        Some(DataResponse::Quotes(response)) if price_type == PriceType::Bid => {
            assert_eq!(response.data.as_ref(), historical_quotes.as_slice());
        }
        _ => panic!("Expected the original historical tick response"),
    }
    let historical_bar = Bar::new(
        source,
        Price::from("0.65000"),
        Price::from("0.65000"),
        Price::from("0.65000"),
        Price::from("0.65000"),
        Quantity::from("1000"),
        UnixNanos::from(1_000),
        UnixNanos::from(1_000),
    );
    assert_eq!(source_bars.len(), 2);
    assert!(source_bars.contains(&historical_bar));
    assert!(source_bars.contains(&Bar {
        ts_event: UnixNanos::from(2_000),
        ts_init: UnixNanos::from(2_000),
        ..historical_bar
    }));
    assert_eq!(
        composite_bars,
        vec![Bar {
            bar_type: composite.standard(),
            volume: Quantity::from("2000"),
            ts_event: UnixNanos::from(2_000),
            ts_init: UnixNanos::from(2_000),
            ..historical_bar
        }]
    );
    assert_eq!(final_release_count, 1);
    assert!(final_feed.is_empty());
}

#[rstest]
fn test_update_subscriptions_request_aggregator_replays_live_quotes_after_response(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    const SEC: u64 = 1_000_000_000;
    let t0 = 1_700_000_040 * SEC;

    let _ = stub_msgbus;
    let virtual_clock = Rc::new(RefCell::new(VirtualClock::new()));
    virtual_clock
        .borrow_mut()
        .set_time(UnixNanos::from(t0 + 30 * SEC));
    let clock: Rc<RefCell<dyn Clock>> = virtual_clock;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-MINUTE-MID-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();

    data_engine.execute(DataCommand::Request(RequestCommand::Quotes(
        RequestQuotes::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::from(t0 + 30 * SEC),
            Some(params.clone()),
        ),
    )));
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
        SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::from(t0 + 30 * SEC),
            None,
            None,
        ),
    )));

    let make_quote = |ts: u64, bid: &str, ask: &str| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    // A stale quote and a quote after the history end arrive while the response is in flight
    data_engine.process_data(Data::Quote(make_quote(t0 - 2 * SEC, "0.64000", "0.64010")));
    data_engine.process_data(Data::Quote(make_quote(t0 + 29 * SEC, "0.66000", "0.66010")));
    assert!(cache.borrow().bar(&bar_type).is_none());

    let history: Vec<QuoteTick> = (1..=30)
        .map(|i| make_quote(t0 - 300 * SEC + i * 10 * SEC - 1, "0.65000", "0.65010"))
        .collect();
    data_engine.response(DataResponse::Quotes(QuotesResponse::new(
        request_id,
        client_id,
        instrument_id,
        history,
        None,
        None,
        UnixNanos::from(t0 + 30 * SEC),
        Some(params),
    )));

    // The held quote closes the last historical bar and the stale quote is not applied
    let cache_ref = cache.borrow();
    let bars = cache_ref.bars(&bar_type).unwrap();
    assert_eq!(bars.len(), 5);
    assert_eq!(bars[0].ts_event, UnixNanos::from(t0));
    assert_eq!(bars[0].close, Price::from("0.65005"));
    assert_eq!(bars[0].low, Price::from("0.65005"));
}

#[rstest]
fn test_update_subscriptions_request_aggregator_replays_live_trades_after_response(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-2-TICK-LAST-INTERNAL").as_str());
    let (handler, saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler, None);

    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();

    data_engine.execute(DataCommand::Request(RequestCommand::Trades(
        RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ),
    )));
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
        SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ),
    )));

    let make_trade = |ts: u64, price: &str, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from(price),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    // A live trade arrives while the response is in flight and must not displace the history
    data_engine.process_data(Data::Trade(make_trade(5_000, "0.67000", "live-1")));
    assert!(cache.borrow().bar(&bar_type).is_none());
    assert!(saver.get_messages().is_empty());

    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![
            make_trade(1_000, "0.65000", "historical-1"),
            make_trade(2_000, "0.65010", "historical-2"),
            make_trade(3_000, "0.65020", "historical-3"),
            make_trade(4_000, "0.65030", "historical-4"),
        ],
        None,
        None,
        UnixNanos::from(5_000),
        Some(params),
    )));

    {
        let cache_ref = cache.borrow();
        let bars = cache_ref.bars(&bar_type).unwrap();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].close, Price::from("0.65030"));
        assert_eq!(bars[1].close, Price::from("0.65010"));
    }
    assert!(saver.get_messages().is_empty());

    // The held live trade opens the next bar, which completes with the next live trade
    data_engine.process_data(Data::Trade(make_trade(6_000, "0.67010", "live-2")));

    let messages = saver.get_messages();
    assert_eq!(messages.len(), 1);
    assert_eq!(messages[0].open, Price::from("0.67000"));
    assert_eq!(messages[0].close, Price::from("0.67010"));
    assert_eq!(messages[0].ts_event, UnixNanos::from(6_000));
}

#[rstest]
#[case::composite_first(true)]
#[case::source_first(false)]
fn test_update_subscriptions_request_chain_replays_live_quotes_before_dependents_go_live(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] composite_first: bool,
) {
    const SEC: u64 = 1_000_000_000;
    // Aligned to a 5-minute boundary
    let boundary = 1_700_000_100 * SEC;

    let _ = stub_msgbus;
    let virtual_clock = Rc::new(RefCell::new(VirtualClock::new()));
    virtual_clock
        .borrow_mut()
        .set_time(UnixNanos::from(boundary + 10 * SEC));
    let clock: Rc<RefCell<dyn Clock>> = virtual_clock;
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let source = BarType::from(format!("{instrument_id}-1-MINUTE-MID-INTERNAL").as_str());
    let composite =
        BarType::from(format!("{instrument_id}-5-MINUTE-MID-INTERNAL@1-MINUTE-INTERNAL").as_str());
    let bar_types = if composite_first {
        vec![composite, source]
    } else {
        vec![source, composite]
    };

    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": bar_types.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "update_subscriptions": true,
    }))
    .unwrap();

    data_engine.execute(DataCommand::Request(RequestCommand::Quotes(
        RequestQuotes::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::from(boundary + 10 * SEC),
            Some(params.clone()),
        ),
    )));

    for bar_type in bar_types {
        data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
            SubscribeBars::new(
                bar_type,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                UnixNanos::from(boundary + 10 * SEC),
                None,
                None,
            ),
        )));
    }

    let make_quote = |ts: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from("0.65000"),
            Price::from("0.65010"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    // Two live quotes straddling the 5-minute boundary arrive while the response is in flight
    data_engine.process_data(Data::Quote(make_quote(boundary - 30 * SEC)));
    data_engine.process_data(Data::Quote(make_quote(boundary + 5 * SEC)));
    assert!(cache.borrow().bar(&composite.standard()).is_none());

    data_engine.response(DataResponse::Quotes(QuotesResponse::new(
        request_id,
        client_id,
        instrument_id,
        Vec::new(),
        None,
        None,
        UnixNanos::from(boundary + 10 * SEC),
        Some(params),
    )));

    // The held quotes replay through the source before the composite goes live
    let cache_ref = cache.borrow();
    let source_bar = cache_ref.bar(&source.standard()).unwrap();
    assert_eq!(source_bar.ts_event, UnixNanos::from(boundary));
    let composite_bar = cache_ref.bar(&composite.standard()).unwrap();
    assert_eq!(composite_bar.ts_event, UnixNanos::from(boundary));
    assert_eq!(composite_bar.close, Price::from("0.65005"));
}

#[rstest]
fn test_request_bar_aggregation_rejects_running_update_subscription_aggregator(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
        SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ),
    )));

    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
    );

    let result = data_engine.execute_request(RequestCommand::Trades(request));

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("already running"));
}

#[rstest]
fn test_request_bar_aggregation_rejects_external_bar_type(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-EXTERNAL").as_str());
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
    }))
    .unwrap();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        Some(params),
    );

    let result = data_engine.execute_request(RequestCommand::Trades(request));

    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("must be internally aggregated")
    );
}

#[rstest]
fn test_request_bar_aggregation_cleans_up_after_dispatch_failure(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": false,
    }))
    .unwrap();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params.clone()),
    );

    let result = data_engine.execute_request(RequestCommand::Trades(request.clone()));

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("no client found"));

    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    data_engine
        .execute_request(RequestCommand::Trades(request))
        .unwrap();

    let trade = TradeTick::new(
        instrument_id,
        Price::from("0.65000"),
        Quantity::from("1000"),
        AggressorSide::Buy,
        TradeId::new("historical-1"),
        UnixNanos::from(1_000),
        UnixNanos::from(1_000),
    );
    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![trade],
        None,
        None,
        UnixNanos::from(1_000),
        Some(params),
    )));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(1_000)),
    );
}

#[rstest]
fn test_request_bar_aggregation_reset_clears_pending_aggregators(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let test_clock: Rc<RefCell<VirtualClock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        test_clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());

    let params = || -> Params {
        serde_json::from_value(json!({
            "bar_types": [bar_type.to_string()],
            "update_subscriptions": false,
        }))
        .unwrap()
    };

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        Some(params()),
    );
    data_engine
        .execute_request(RequestCommand::Trades(request))
        .unwrap();

    data_engine.reset();

    let request_id = UUID4::new();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params()),
    );
    data_engine
        .execute_request(RequestCommand::Trades(request))
        .unwrap();

    let trade = TradeTick::new(
        instrument_id,
        Price::from("0.65000"),
        Quantity::from("1000"),
        AggressorSide::Buy,
        TradeId::new("historical-1"),
        UnixNanos::from(1_000),
        UnixNanos::from(1_000),
    );
    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![trade],
        None,
        None,
        UnixNanos::from(1_000),
        Some(params()),
    )));

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(1_000)),
    );
}

#[rstest]
fn test_execute_request_data(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    data_engine: Rc<RefCell<DataEngine>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let req = RequestCustomData {
        client_id,
        data_type: DataType::new("X", None, None),
        start: None,
        end: None,
        limit: None,
        request_id: UUID4::new(),
        ts_init: UnixNanos::default(),
        params: None,
    };

    let cmd = DataCommand::Request(RequestCommand::Data(req));
    data_engine.execute(cmd.clone());

    assert_eq!(recorder.borrow()[0], cmd);
}

#[rstest]
fn test_execute_request_instrument(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    data_engine: Rc<RefCell<DataEngine>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let req = RequestInstrument::new(
        audusd_sim.id,
        None,
        None,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    let cmd = DataCommand::Request(RequestCommand::Instrument(req));
    data_engine.execute(cmd.clone());

    assert_eq!(recorder.borrow()[0], cmd);
}

#[rstest]
fn test_execute_request_instruments(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    data_engine: Rc<RefCell<DataEngine>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let req = RequestInstruments::new(
        None,
        None,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );
    let cmd = DataCommand::Request(RequestCommand::Instruments(req));
    data_engine.execute(cmd.clone());

    assert_eq!(recorder.borrow()[0], cmd);
}

#[rstest]
fn test_execute_request_book_snapshot(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    data_engine: Rc<RefCell<DataEngine>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let req = RequestBookSnapshot::new(
        audusd_sim.id,
        None, // depth
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None, // params
    );
    let cmd = DataCommand::Request(RequestCommand::BookSnapshot(req));
    data_engine.execute(cmd.clone());

    assert_eq!(recorder.borrow()[0], cmd);
}

#[rstest]
fn test_execute_request_quotes(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    data_engine: Rc<RefCell<DataEngine>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let req = RequestQuotes::new(
        audusd_sim.id,
        None, // start
        None, // end
        None, // limit
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None, // params
    );
    let cmd = DataCommand::Request(RequestCommand::Quotes(req));
    data_engine.execute(cmd.clone());

    assert_eq!(recorder.borrow()[0], cmd);
}

#[rstest]
fn test_execute_request_trades(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    data_engine: Rc<RefCell<DataEngine>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let req = RequestTrades::new(
        audusd_sim.id,
        None, // start
        None, // end
        None, // limit
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None, // params
    );
    let cmd = DataCommand::Request(RequestCommand::Trades(req));
    data_engine.execute(cmd.clone());

    assert_eq!(recorder.borrow()[0], cmd);
}

#[rstest]
fn test_execute_request_funding_rates(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    data_engine: Rc<RefCell<DataEngine>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let req = RequestFundingRates::new(
        audusd_sim.id,
        None, // start
        None, // end
        None, // limit
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None, // params
    );
    let cmd = DataCommand::Request(RequestCommand::FundingRates(req));
    data_engine.execute(cmd.clone());

    assert_eq!(recorder.borrow()[0], cmd);
}

#[rstest]
fn test_execute_request_bars(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    data_engine: Rc<RefCell<DataEngine>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let req = RequestBars::new(
        BarType::from("AUD/USD.SIM-1-MINUTE-LAST-INTERNAL"),
        None, // start
        None, // end
        None, // limit
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None, // params
    );
    let cmd = DataCommand::Request(RequestCommand::Bars(req));
    data_engine.execute(cmd.clone());

    assert_eq!(recorder.borrow()[0], cmd);
}

#[rstest]
fn test_execute_request_order_book_depth(
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    data_engine: Rc<RefCell<DataEngine>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let req = RequestBookDepth::new(
        audusd_sim.id,
        None,                                 // start
        None,                                 // end
        None,                                 // limit
        Some(NonZeroUsize::new(10).unwrap()), // depth
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None, // params
    );
    let cmd = DataCommand::Request(RequestCommand::BookDepth(req));
    data_engine.execute(cmd.clone());

    assert_eq!(recorder.borrow()[0], cmd);
}

#[cfg(feature = "defi")]
#[rstest]
fn test_execute_defi_request_pool_snapshot(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let instrument_id =
        InstrumentId::from("0x11b815efB8f581194ae79006d24E0d814B7697F6.Arbitrum:UniswapV3");

    let request = RequestPoolSnapshot::new(
        instrument_id,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let cmd = DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(request));
    data_engine.execute(cmd.clone());

    // Verify command was forwarded to the client
    assert_eq!(recorder.borrow().len(), 1);
    assert_eq!(recorder.borrow().as_slice(), std::slice::from_ref(&cmd));
}

#[cfg(feature = "defi")]
#[rstest]
fn test_setup_pool_updater_requests_snapshot(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let instrument_id =
        InstrumentId::from("0x11b815efB8f581194ae79006d24E0d814B7697F6.Arbitrum:UniswapV3");

    let subscribe_pool = SubscribePool::new(
        instrument_id,
        Some(client_id),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let cmd = DataCommand::DefiSubscribe(DefiSubscribeCommand::Pool(subscribe_pool));
    data_engine.execute(cmd.clone());

    // Verify two commands were recorded:
    // 1. The SubscribePool command (forwarded to client first)
    // 2. The RequestPoolSnapshot command (automatically sent by setup_pool_updater after)
    let recorded = recorder.borrow();
    assert_eq!(
        recorded.len(),
        2,
        "Expected 2 commands (SubscribePool and RequestPoolSnapshot)"
    );

    // First command should be the SubscribePool (forwarded before snapshot request)
    assert_eq!(recorded[0], cmd);

    // Second command should be RequestPoolSnapshot
    match &recorded[1] {
        DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(request)) => {
            assert_eq!(request.instrument_id, instrument_id);
            assert_eq!(request.client_id, Some(client_id));
        }
        _ => panic!(
            "Expected second command to be RequestPoolSnapshot, was: {:?}",
            recorded[1]
        ),
    }
}

#[cfg(feature = "defi")]
#[rstest]
fn test_pool_snapshot_request_routing_by_client_id(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
) {
    let mut data_engine = data_engine.borrow_mut();

    // Register two clients
    let client_id_1 = ClientId::from("CLIENT1");
    let venue_1 = Venue::from("VENUE1");
    let recorder_1: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id_1,
        venue_1,
        None,
        &recorder_1,
        &mut data_engine,
    );

    let client_id_2 = ClientId::from("CLIENT2");
    let venue_2 = Venue::from("VENUE2");
    let recorder_2: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        cache,
        client_id_2,
        venue_2,
        None,
        &recorder_2,
        &mut data_engine,
    );

    let instrument_id =
        InstrumentId::from("0x11b815efB8f581194ae79006d24E0d814B7697F6.Arbitrum:UniswapV3");

    // Request snapshot with specific client_id
    let request = RequestPoolSnapshot::new(
        instrument_id,
        Some(client_id_1),
        UUID4::new(),
        UnixNanos::default(),
        None,
    );

    let cmd = DataCommand::DefiRequest(DefiRequestCommand::PoolSnapshot(request));
    data_engine.execute(cmd.clone());

    // Verify request was routed to CLIENT1 only
    assert_eq!(recorder_1.borrow().len(), 1);
    assert_eq!(recorder_1.borrow()[0], cmd);
    assert_eq!(recorder_2.borrow().len(), 0);
}

#[rstest]
fn test_unsubscribe_book_snapshots_removes_only_requested_interval(
    audusd_sim: CurrencyPair,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let data_engine = create_snapshot_test_engine(Rc::clone(&clock), Rc::clone(&cache));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine.borrow_mut(),
    );

    let _ = cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim.clone()));

    let fast_interval_ms = NonZeroUsize::new(100).unwrap();
    let slow_interval_ms = NonZeroUsize::new(200).unwrap();
    let fast_topic = switchboard::get_book_snapshots_topic(audusd_sim.id, fast_interval_ms);
    let slow_topic = switchboard::get_book_snapshots_topic(audusd_sim.id, slow_interval_ms);
    let (fast_handler, fast_saver) = get_typed_message_saving_handler::<OrderBook>(None);
    let (slow_handler, slow_saver) = get_typed_message_saving_handler::<OrderBook>(None);
    msgbus::subscribe_book_snapshots(fast_topic.into(), fast_handler, None);
    msgbus::subscribe_book_snapshots(slow_topic.into(), slow_handler, None);

    execute_book_snapshot_subscribe(
        &data_engine,
        audusd_sim.id,
        client_id,
        venue,
        fast_interval_ms,
    );
    execute_book_snapshot_subscribe(
        &data_engine,
        audusd_sim.id,
        client_id,
        venue,
        slow_interval_ms,
    );
    process_book_delta(&data_engine, audusd_sim.id);
    advance_clock_and_dispatch(&clock, 500_000_000);

    let fast_count = fast_saver.get_messages().len();
    let slow_count = slow_saver.get_messages().len();

    execute_book_snapshot_unsubscribe(
        &data_engine,
        audusd_sim.id,
        client_id,
        venue,
        fast_interval_ms,
    );

    assert_eq!(recorder.borrow().len(), 1);

    process_book_delta(&data_engine, audusd_sim.id);
    advance_clock_and_dispatch(&clock, 500_000_000);

    assert_eq!(fast_saver.get_messages().len(), fast_count);
    assert!(slow_saver.get_messages().len() > slow_count);

    execute_book_snapshot_unsubscribe(
        &data_engine,
        audusd_sim.id,
        client_id,
        venue,
        slow_interval_ms,
    );

    let recorded = recorder.borrow();
    assert_eq!(recorded.len(), 2);
    assert!(matches!(
        &recorded[1],
        DataCommand::Unsubscribe(UnsubscribeCommand::BookDeltas(cmd)) if cmd.single_instrument_id().unwrap() == audusd_sim.id
    ));
    drop(recorded);

    let slow_count = slow_saver.get_messages().len();
    process_book_delta(&data_engine, audusd_sim.id);
    advance_clock_and_dispatch(&clock, 500_000_000);
    assert_eq!(slow_saver.get_messages().len(), slow_count);
}

#[cfg(feature = "streaming")]
#[rstest]
fn test_request_trades_with_bar_types_param_sets_up_aggregation_through_streaming_path(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let instrument_id = audusd_sim.id;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    advance_clock_to(&clock, 10_000_000_000);
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);

    let _catalog_dir = register_trade_catalog_with_trades(
        &mut data_engine,
        "agg-trades",
        &[split_trade(instrument_id, 2_000, "agg-1")],
        Some((1_000, 2_000)),
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": false,
    }))
    .unwrap();

    let parent_id = UUID4::new();
    let req = RequestCommand::Trades(RequestTrades::new(
        instrument_id,
        Some(UnixNanos::from(1_000).to_datetime_utc()),
        Some(UnixNanos::from(2_000).to_datetime_utc()),
        None,
        Some(client_id),
        parent_id,
        UnixNanos::default(),
        Some(params),
    ));
    data_engine.execute_request(req).unwrap();

    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(2_000)),
        "request-scoped aggregator must consume the catalog-sourced trade",
    );
    assert_eq!(data_engine.request_pipeline_count(), 0);
}

const TRADE_HISTORY: &[(u64, u64, &str)] = &[(1_000, 1_000, "trade-1"), (2_000, 2_000, "trade-2")];
const TIME_BAR_TRADE_HISTORY: &[(u64, u64, &str)] = &[
    (500_000_000, 500_000_000, "trade-1"),
    (1_000_000_000, 1_000_000_000, "trade-2"),
];
const LIVE_TRADES_AT_CLOSE: &[(u64, u64, &str)] = &[
    (1_000_000_000, 1_500_000_000, "trade-2"),
    (1_250_000_000, 1_500_000_000, "trade-3"),
    (1_700_000_000, 1_800_000_000, "trade-4"),
    (2_600_000_000, 2_600_000_000, "trade-5"),
];

#[rstest]
#[case::live_copy_of_history_end(("1-TICK", LeftOpen), TRADE_HISTORY, &[(2_000, 2_500, "trade-2")], &[(1_000, 1_000), (2_000, 1_000)])]
#[case::live_copy_of_earlier_history(("1-TICK", LeftOpen), TRADE_HISTORY, &[(1_000, 2_500, "trade-1")], &[(1_000, 1_000), (2_000, 1_000)])]
#[case::distinct_trade_at_history_end(
    ("1-TICK", LeftOpen),
    TRADE_HISTORY,
    &[(2_000, 2_500, "trade-3")],
    &[(1_000, 1_000), (2_000, 1_000), (2_500, 1_000)],
)]
#[case::late_print_before_history_end(
    ("1-TICK", LeftOpen),
    TRADE_HISTORY,
    &[(1_500, 2_500, "trade-0")],
    &[(1_000, 1_000), (2_000, 1_000), (2_500, 1_000)],
)]
#[case::stale_trade_after_live_copy(
    ("1-TICK", LeftOpen),
    TRADE_HISTORY,
    &[(2_000, 3_000, "trade-2"), (2_250, 2_500, "trade-3"), (3_500, 3_500, "trade-4")],
    &[(1_000, 1_000), (2_000, 1_000), (3_500, 1_000)],
)]
// The aggregator skips the history's trade-2 as stale, so its live copy is the one counted
#[case::live_copy_of_stale_history(
    ("1-TICK", LeftOpen),
    &[(1_000, 1_000, "trade-1"), (3_000, 3_000, "trade-3"), (2_000, 2_000, "trade-2")],
    &[(2_000, 3_500, "trade-2")],
    &[(1_000, 1_000), (3_000, 1_000), (3_500, 1_000)],
)]
// The bar opens at the history's first trade, and the copy of its second trade is the only update
// past the close.
#[case::live_copies_in_time_bar(
    ("1-SECOND", LeftOpen),
    TIME_BAR_TRADE_HISTORY,
    &[(500_000_000, 1_200_000_000, "trade-1"), (1_000_000_000, 1_700_000_000, "trade-2")],
    &[(1_500_000_000, 2_000)],
)]
#[case::live_copy_at_left_open_close(
    ("1-SECOND", LeftOpen), TIME_BAR_TRADE_HISTORY, LIVE_TRADES_AT_CLOSE,
    &[(1_500_000_000, 3_000), (2_500_000_000, 1_000)],
)]
#[case::live_copy_at_right_open_close(
    ("1-SECOND", RightOpen), TIME_BAR_TRADE_HISTORY, LIVE_TRADES_AT_CLOSE,
    &[(1_500_000_000, 2_000), (2_500_000_000, 2_000)],
)]
fn test_update_subscriptions_request_aggregator_skips_live_copies_of_counted_history(
    #[case] aggregation: (&str, BarIntervalType),
    #[case] history: &[(u64, u64, &str)],
    #[case] live: &[(u64, u64, &str)],
    #[case] expected_bars: &[(u64, u64)],
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let (bar_spec, interval_type) = aggregation;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let instrument_id = audusd_sim.id;
    let venue = instrument_id.venue;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let config = DataEngineConfig::builder()
        .time_bars_interval_type(interval_type)
        .build();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), Some(config));
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-{bar_spec}-LAST-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(
        RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ),
    )));
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
        SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ),
    )));

    let make_trade = |ts_event: u64, ts_init: u64, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from("0.65000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_init),
        )
    };

    for (ts_event, ts_init, trade_id) in live {
        data_engine.process_data(Data::Trade(make_trade(*ts_event, *ts_init, trade_id)));
    }
    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        history
            .iter()
            .map(|(ts_event, ts_init, trade_id)| make_trade(*ts_event, *ts_init, trade_id))
            .collect::<Vec<_>>(),
        None,
        None,
        UnixNanos::from(10_000),
        Some(params),
    )));

    let mut bars: Vec<(u64, Quantity)> = cache
        .borrow()
        .bars(&bar_type)
        .unwrap_or_default()
        .iter()
        .map(|bar| (bar.ts_event.as_u64(), bar.volume))
        .collect();
    bars.reverse();
    let expected_bars: Vec<(u64, Quantity)> = expected_bars
        .iter()
        .map(|(ts_event, volume)| (*ts_event, Quantity::from(*volume)))
        .collect();
    assert_eq!(bars, expected_bars);
}

#[rstest]
fn test_update_subscriptions_request_aggregator_skips_live_data_delivered_before_subscribe(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(
        RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ),
    )));

    let make_trade = |ts_event: u64, ts_init: u64, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from("0.65000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_init),
        )
    };

    // The history arrives before the live subscription, and the request completes with no more data
    data_engine.response_envelope(DataResponseEnvelope::new(
        DataResponse::Trades(TradesResponse::new(
            request_id,
            client_id,
            instrument_id,
            vec![
                make_trade(1_000, 1_000, "trade-1"),
                make_trade(2_000, 2_000, "trade-2"),
            ],
            None,
            None,
            UnixNanos::from(10_000),
            Some(params),
        )),
        false,
        None,
    ));
    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
        SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ),
    )));
    data_engine.process_data(Data::Trade(make_trade(1_000, 2_500, "trade-1")));
    data_engine.process_data(Data::Trade(make_trade(2_000, 2_500, "trade-2")));
    data_engine.process_data(Data::Trade(make_trade(3_000, 3_000, "trade-3")));
    data_engine.response_envelope(DataResponseEnvelope::terminal(request_id, None));

    let mut bar_times: Vec<u64> = cache
        .borrow()
        .bars(&bar_type)
        .unwrap_or_default()
        .iter()
        .map(|bar| bar.ts_event.as_u64())
        .collect();
    bar_times.reverse();
    assert_eq!(bar_times, [1_000, 2_000, 3_000]);
}

#[rstest]
fn test_update_subscriptions_request_aggregator_skips_copy_replayed_after_resubscribe(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-LAST-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(
        RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ),
    )));
    let subscribe = || {
        DataCommand::Subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
    };

    let make_trade = |ts_event: u64, ts_init: u64, trade_id: &str| {
        TradeTick::new(
            instrument_id,
            Price::from("0.65000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_init),
        )
    };

    // The stream replays trade-2 on each subscribe, before and after the history arrives
    data_engine.execute(subscribe());
    data_engine.process_data(Data::Trade(make_trade(2_000, 2_500, "trade-2")));
    data_engine.response_envelope(DataResponseEnvelope::new(
        DataResponse::Trades(TradesResponse::new(
            request_id,
            client_id,
            instrument_id,
            vec![
                make_trade(1_000, 1_000, "trade-1"),
                make_trade(2_000, 2_000, "trade-2"),
            ],
            None,
            None,
            UnixNanos::from(10_000),
            Some(params),
        )),
        false,
        None,
    ));
    data_engine.execute(DataCommand::Unsubscribe(UnsubscribeCommand::Bars(
        UnsubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ),
    )));
    data_engine.execute(subscribe());
    data_engine.process_data(Data::Trade(make_trade(2_000, 2_600, "trade-2")));
    data_engine.process_data(Data::Trade(make_trade(3_000, 3_000, "trade-3")));
    data_engine.response_envelope(DataResponseEnvelope::terminal(request_id, None));

    let mut bar_times: Vec<u64> = cache
        .borrow()
        .bars(&bar_type)
        .unwrap_or_default()
        .iter()
        .map(|bar| bar.ts_event.as_u64())
        .collect();
    bar_times.reverse();
    assert_eq!(bar_times, [1_000, 2_000, 3_000]);
}

#[rstest]
fn test_update_subscriptions_request_quote_aggregator_replays_held_quotes(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));
    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder: Rc<RefCell<Vec<DataCommand>>> = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-TICK-BID-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    data_engine.execute(DataCommand::Request(RequestCommand::Quotes(
        RequestQuotes::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        ),
    )));
    let subscribe = || {
        DataCommand::Subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
    };
    data_engine.execute(subscribe());

    let make_quote = |bid: &str, ts_event: u64, ts_init: u64| {
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from("0.65010"),
            Quantity::from("1000"),
            Quantity::from("1000"),
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_init),
        )
    };

    // A live quote with the fields of the history's last quote and a new quote arrive while the
    // request is pending, and neither is dropped, as quotes carry no venue identity.
    data_engine.process_data(Data::Quote(make_quote("0.65001", 2_000, 2_500)));
    data_engine.process_data(Data::Quote(make_quote("0.65002", 3_000, 3_000)));
    data_engine.response(DataResponse::Quotes(QuotesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![
            make_quote("0.65000", 1_000, 1_000),
            make_quote("0.65001", 2_000, 2_000),
        ],
        None,
        None,
        UnixNanos::from(10_000),
        Some(params),
    )));

    let mut bar_times: Vec<u64> = cache
        .borrow()
        .bars(&bar_type)
        .unwrap_or_default()
        .iter()
        .map(|bar| bar.ts_event.as_u64())
        .collect();
    bar_times.reverse();
    assert_eq!(bar_times, [1_000, 2_000, 2_500, 3_000]);
}

const MINUTE: u64 = 60_000_000_000;

#[rstest]
// A live copy of the history's last source bar, then a new one
#[case::live_copy_of_history_end(
    "2-TICK", &[1, 2, 3, 4], &[(4, 4 * MINUTE + 1), (5, 5 * MINUTE)],
    &[(2 * MINUTE, 6), (4 * MINUTE, 14)],
)]
// The composite skips the history's minute-3 bar as stale, so its live copy is the one counted
#[case::live_copy_of_stale_history(
    "2-TICK", &[1, 2, 4, 3], &[(3, 4 * MINUTE + 1)],
    &[(2 * MINUTE, 6), (4 * MINUTE + 1, 14)],
)]
#[case::live_copy_at_composite_close(
    "2-MINUTE", &[1], &[(1, 3 * MINUTE), (2, 3 * MINUTE), (3, 5 * MINUTE)],
    &[(3 * MINUTE, 2), (5 * MINUTE, 10)],
)]
fn test_update_subscriptions_request_composite_skips_live_copies_of_counted_history(
    #[case] bar_spec: &str,
    #[case] history_minutes: &[u64],
    #[case] live: &[(u64, u64)],
    #[case] expected_bars: &[(u64, u64)],
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument = equity_aapl();
    let venue = instrument.id().venue;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::Equity(instrument))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    let source_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
    let composite =
        BarType::from(format!("AAPL.XNAS-{bar_spec}-LAST-INTERNAL@1-MINUTE-EXTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [composite.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    data_engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            source_type,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        )))
        .unwrap();
    data_engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            composite,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
        .unwrap();

    let source_bar = |minute: u64, ts_init: u64| {
        Bar::new(
            source_type,
            Price::from("100.00"),
            Price::from("101.00"),
            Price::from("99.00"),
            Price::from("100.50"),
            Quantity::from(minute * 2),
            UnixNanos::from(minute * MINUTE),
            UnixNanos::from(ts_init),
        )
    };

    for (minute, ts_init) in live {
        data_engine.process_data(Data::Bar(source_bar(*minute, *ts_init)));
    }
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        request_id,
        client_id,
        source_type,
        history_minutes
            .iter()
            .map(|minute| source_bar(*minute, minute * MINUTE))
            .collect::<Vec<_>>(),
        None,
        None,
        UnixNanos::from(10 * MINUTE),
        Some(params),
    )));

    let mut bars: Vec<(u64, Quantity)> = cache
        .borrow()
        .bars(&composite.standard())
        .unwrap_or_default()
        .iter()
        .map(|bar| (bar.ts_event.as_u64(), bar.volume))
        .collect();
    bars.reverse();
    let expected_bars: Vec<(u64, Quantity)> = expected_bars
        .iter()
        .map(|(ts_event, volume)| (*ts_event, Quantity::from(*volume)))
        .collect();
    assert_eq!(bars, expected_bars);
}

#[rstest]
fn test_update_subscriptions_request_composite_holds_live_trades_of_plain_subscription(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument = equity_aapl();
    let instrument_id = instrument.id();
    let venue = instrument_id.venue;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::Equity(instrument))
        .unwrap();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), None);
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut data_engine,
    );

    // The request warms the bar type from source bars, the subscription feeds it trades
    let source_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
    let composite = BarType::from("AAPL.XNAS-2-TICK-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [composite.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    data_engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            source_type,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::default(),
            Some(params.clone()),
        )))
        .unwrap();
    data_engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            composite.standard(),
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        )))
        .unwrap();

    let source_bar = |minute: u64| {
        Bar::new(
            source_type,
            Price::from("100.00"),
            Price::from("101.00"),
            Price::from("99.00"),
            Price::from("100.50"),
            Quantity::from("10"),
            UnixNanos::from(minute * MINUTE),
            UnixNanos::from(minute * MINUTE),
        )
    };

    for minute in [5, 6] {
        data_engine.process_data(Data::Trade(TradeTick::new(
            instrument_id,
            Price::from("100.00"),
            Quantity::from("1"),
            AggressorSide::Buy,
            TradeId::new(format!("trade-{minute}")),
            UnixNanos::from(minute * MINUTE),
            UnixNanos::from(minute * MINUTE),
        )));
    }
    data_engine.response(DataResponse::Bars(BarsResponse::new(
        request_id,
        client_id,
        source_type,
        vec![source_bar(1), source_bar(2), source_bar(3), source_bar(4)],
        None,
        None,
        UnixNanos::from(10 * MINUTE),
        Some(params),
    )));

    let mut bar_times: Vec<u64> = cache
        .borrow()
        .bars(&composite.standard())
        .unwrap_or_default()
        .iter()
        .map(|bar| bar.ts_event.as_u64())
        .collect();
    bar_times.reverse();
    assert_eq!(bar_times, [2 * MINUTE, 4 * MINUTE, 6 * MINUTE]);
}

#[rstest]
fn test_time_bar_close_order_uses_subscription_source_after_warmup(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[values(false, true)] subscribe_to_ticks: bool,
) {
    let _ = stub_msgbus;
    let instrument = equity_aapl();
    let instrument_id = instrument.id();
    let venue = instrument_id.venue;
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::Equity(instrument))
        .unwrap();
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let now = UnixNanos::from(3_500_000_000);
    let close = UnixNanos::from(4_000_000_000);
    clock.borrow_mut().set_time(now);

    let config = DataEngineConfig {
        time_bars_interval_type: RightOpen,
        ..Default::default()
    };

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(config),
    );

    let recorder = Rc::default();
    register_mock_client(
        Rc::clone(&clock),
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );

    let source = BarType::from("AAPL.XNAS-1-SECOND-LAST-EXTERNAL");
    let composite = BarType::from("AAPL.XNAS-2-SECOND-LAST-INTERNAL@1-SECOND-EXTERNAL");
    let standard = composite.standard();
    let (requested, subscribed) = if subscribe_to_ticks {
        (composite, standard)
    } else {
        (standard, composite)
    };

    let request_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [requested.to_string()],
        "update_subscriptions": true,
    }));
    let history_time = UnixNanos::from(3_000_000_000);

    let (request, response) = if subscribe_to_ticks {
        (
            RequestCommand::Bars(RequestBars::new(
                source,
                None,
                None,
                None,
                Some(client_id),
                request_id,
                now,
                Some(params.clone()),
            )),
            DataResponse::Bars(BarsResponse::new(
                request_id,
                client_id,
                source,
                vec![Bar::new(
                    source,
                    Price::from("100.00"),
                    Price::from("101.00"),
                    Price::from("99.00"),
                    Price::from("100.50"),
                    Quantity::from(2),
                    history_time,
                    history_time,
                )],
                None,
                None,
                now,
                Some(params),
            )),
        )
    } else {
        (
            RequestCommand::Trades(RequestTrades::new(
                instrument_id,
                None,
                None,
                None,
                Some(client_id),
                request_id,
                now,
                Some(params.clone()),
            )),
            DataResponse::Trades(TradesResponse::new(
                request_id,
                client_id,
                instrument_id,
                vec![make_trade(
                    instrument_id,
                    "100.50",
                    2,
                    "history",
                    history_time.as_u64(),
                )],
                None,
                None,
                now,
                Some(params),
            )),
        )
    };

    engine.execute_request(request).unwrap();
    engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            subscribed,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            now,
            None,
            None,
        )))
        .unwrap();
    engine.response(response);

    let events = clock.borrow_mut().advance_time(close, true);
    let [handler]: [_; 1] = clock.borrow().match_handlers(events).try_into().unwrap();
    assert_eq!(handler.event.ts_event, close);
    assert_eq!(
        engine.is_time_bar_close_before_data(&handler, |_| false),
        subscribe_to_ticks,
    );
}

// Base at 15:00 UTC on 2024-01-01; minute offsets 46..=65 cover 15:46..=16:05 UTC
const WARMUP_BASE_NS: u64 = 1_704_121_200_000_000_000;

fn warmup_minute_ns(minute: u64) -> UnixNanos {
    UnixNanos::from(WARMUP_BASE_NS + minute * MINUTE)
}

fn make_source_bar(source_type: BarType, minute: u64, price: &str, volume: u64) -> Bar {
    let price = Price::from(price);
    let ts = warmup_minute_ns(minute);
    Bar::new(
        source_type,
        price,
        price,
        price,
        price,
        Quantity::from(volume),
        ts,
        ts,
    )
}

fn setup_aapl_warmup_engine(
    client_id: ClientId,
    now: UnixNanos,
    config: DataEngineConfig,
    target_bar_type: BarType,
) -> (
    DataEngine,
    Rc<RefCell<VirtualClock>>,
    TypedMessageSavingHandler<Bar>,
    InstrumentId,
    Venue,
) {
    let instrument = equity_aapl();
    let instrument_id = instrument.id();
    let venue = instrument_id.venue;
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::Equity(instrument))
        .unwrap();

    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(now);

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(config),
    );
    let recorder = Rc::default();
    register_mock_client(
        Rc::clone(&clock),
        cache,
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );

    let (handler, live_bars) = get_typed_message_saving_handler::<Bar>(None);
    msgbus::subscribe_bars(
        switchboard::get_bars_topic(target_bar_type.standard()).into(),
        handler,
        None,
    );

    (engine, clock, live_bars, instrument_id, venue)
}

fn advance_engine_clock(clock: &Rc<RefCell<VirtualClock>>, to: UnixNanos) {
    let events = clock.borrow_mut().advance_time(to, true);
    let handlers = clock.borrow().match_handlers(events);
    for handler in handlers {
        handler.callback.call(handler.event);
    }
}

#[rstest]
#[case::closed_previous_boundary(55, 7)]
#[case::expired_single_minute(56, 7)]
#[case::expired_four_minutes(59, 7)]
#[case::closed_current_open(60, 7)]
#[case::current_interval_one_minute(61, 107)]
#[case::current_interval_two_minutes(62, 207)]
fn test_update_subscriptions_composite_warmup_discards_expired_interval(
    #[case] last_history_minute: u64,
    #[case] expected_volume: u64,
    #[values(LeftOpen, RightOpen)] interval_type: BarIntervalType,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let now = UnixNanos::from(WARMUP_BASE_NS + 62 * MINUTE + NANOSECONDS_IN_SECOND);
    let source_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
    let composite = BarType::from("AAPL.XNAS-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let config = DataEngineConfig {
        time_bars_interval_type: interval_type,
        time_bars_build_with_no_updates: false,
        ..DataEngineConfig::default()
    };
    let (mut engine, clock, live_bars, instrument_id, venue) =
        setup_aapl_warmup_engine(client_id, now, config, composite);

    let request_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [composite.to_string()],
        "update_subscriptions": true,
    }));

    engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            source_type,
            Some(warmup_minute_ns(44).into()),
            Some(now.into()),
            None,
            Some(client_id),
            request_id,
            now,
            Some(params.clone()),
        )))
        .unwrap();
    engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            composite,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            now,
            None,
            None,
        )))
        .unwrap();

    let history: Vec<Bar> = (46..=last_history_minute)
        .map(|minute| {
            let price = if minute <= 60 { "100.00" } else { "104.00" };
            make_source_bar(source_type, minute, price, 100)
        })
        .collect();

    engine.response(DataResponse::Bars(BarsResponse::new(
        request_id,
        client_id,
        source_type,
        history,
        None,
        None,
        now,
        Some(params),
    )));

    // Verify forming snapshot immediately after warmup carries no expired state
    let snapshots: Vec<_> = engine.bar_aggregation_snapshots(instrument_id).collect();
    assert_eq!(snapshots.len(), 1);
    if last_history_minute <= 60 {
        assert_eq!(snapshots[0].forming, None);
    } else {
        let forming = snapshots[0].forming.unwrap();
        assert_eq!(forming.open, Price::from("104.00"));
        assert_eq!(
            forming.volume,
            Quantity::from((last_history_minute - 60) * 100)
        );
    }

    // Feed a late 16:00 bar (must be rejected) and a live 16:03 bar, then close at 16:05
    if last_history_minute < 60 {
        engine.process_data(Data::Bar(make_source_bar(source_type, 60, "101.00", 50)));
    }
    engine.process_data(Data::Bar(make_source_bar(source_type, 63, "104.00", 7)));

    let close = warmup_minute_ns(65);
    advance_engine_clock(&clock, close);

    let published = live_bars.get_messages();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].ts_init, close);
    assert_eq!(published[0].open, Price::from("104.00"));
    assert_eq!(published[0].close, Price::from("104.00"));
    assert_eq!(published[0].volume, Quantity::from(expected_volume));
}

#[rstest]
#[case::no_updates_disabled(false, 46, 0)]
#[case::no_updates_enabled_without_prior_close(true, 56, 1)]
fn test_update_subscriptions_composite_warmup_expired_interval_without_live_updates(
    #[case] build_with_no_updates: bool,
    #[case] first_history_minute: u64,
    #[case] expected_live_bars: usize,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let now = UnixNanos::from(WARMUP_BASE_NS + 62 * MINUTE + NANOSECONDS_IN_SECOND);
    let source_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
    let composite = BarType::from("AAPL.XNAS-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let config = DataEngineConfig {
        time_bars_build_with_no_updates: build_with_no_updates,
        ..DataEngineConfig::default()
    };
    let (mut engine, clock, live_bars, _, venue) =
        setup_aapl_warmup_engine(client_id, now, config, composite);

    let request_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [composite.to_string()],
        "update_subscriptions": true,
    }));

    engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            source_type,
            Some(warmup_minute_ns(44).into()),
            Some(now.into()),
            None,
            Some(client_id),
            request_id,
            now,
            Some(params.clone()),
        )))
        .unwrap();
    engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            composite,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            now,
            None,
            None,
        )))
        .unwrap();

    let history: Vec<Bar> = (first_history_minute..=59)
        .map(|minute| make_source_bar(source_type, minute, "100.00", 100))
        .collect();

    engine.response(DataResponse::Bars(BarsResponse::new(
        request_id,
        client_id,
        source_type,
        history,
        None,
        None,
        now,
        Some(params),
    )));

    advance_engine_clock(&clock, warmup_minute_ns(65));

    let published = live_bars.get_messages();
    assert_eq!(published.len(), expected_live_bars);
    if expected_live_bars == 1 {
        assert_eq!(published[0].open, Price::from("100.00"));
        assert_eq!(published[0].close, Price::from("100.00"));
        assert_eq!(published[0].volume, Quantity::from(0));
    }
}

#[rstest]
#[case::subscribe_after_response(false)]
#[case::response_while_stopped(true)]
fn test_update_subscriptions_composite_warmup_discards_expired_interval_deferred_activation(
    #[case] response_while_stopped: bool,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let now = UnixNanos::from(WARMUP_BASE_NS + 62 * MINUTE + NANOSECONDS_IN_SECOND);
    let source_type = BarType::from("AAPL.XNAS-1-MINUTE-LAST-EXTERNAL");
    let composite = BarType::from("AAPL.XNAS-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let config = DataEngineConfig {
        time_bars_build_with_no_updates: false,
        ..DataEngineConfig::default()
    };
    let (mut engine, clock, live_bars, _, venue) =
        setup_aapl_warmup_engine(client_id, now, config, composite);

    let request_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [composite.to_string()],
        "update_subscriptions": true,
    }));

    engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            source_type,
            Some(warmup_minute_ns(44).into()),
            Some(now.into()),
            None,
            Some(client_id),
            request_id,
            now,
            Some(params.clone()),
        )))
        .unwrap();

    let subscribe = || {
        SubscribeCommand::Bars(SubscribeBars::new(
            composite,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            now,
            None,
            None,
        ))
    };

    if response_while_stopped {
        engine.execute_subscribe(subscribe()).unwrap();
        engine.stop();
    }

    let history: Vec<Bar> = (46..=59)
        .map(|minute| make_source_bar(source_type, minute, "100.00", 100))
        .collect();

    engine.response(DataResponse::Bars(BarsResponse::new(
        request_id,
        client_id,
        source_type,
        history,
        None,
        None,
        now,
        Some(params),
    )));

    if response_while_stopped {
        assert_eq!(clock.borrow().timer_count(), 0);
        // Late expired-interval bars arriving before `start` must also be rejected
        engine.process_data(Data::Bar(make_source_bar(source_type, 60, "101.00", 50)));
        engine.process_data(Data::Bar(make_source_bar(source_type, 63, "104.00", 7)));
        engine.start();
    } else {
        engine.execute_subscribe(subscribe()).unwrap();
        engine.process_data(Data::Bar(make_source_bar(source_type, 60, "101.00", 50)));
        engine.process_data(Data::Bar(make_source_bar(source_type, 63, "104.00", 7)));
    }

    advance_engine_clock(&clock, warmup_minute_ns(65));

    let published = live_bars.get_messages();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].open, Price::from("104.00"));
    assert_eq!(published[0].volume, Quantity::from(7));
}

#[rstest]
#[case::left_open_running(LeftOpen, false, "104.00", 7)]
#[case::right_open_running(RightOpen, false, "102.00", 12)]
#[case::left_open_stopped(LeftOpen, true, "104.00", 7)]
fn test_update_subscriptions_trade_warmup_discards_expired_interval_and_guards_boundary(
    #[case] interval_type: BarIntervalType,
    #[case] response_while_stopped: bool,
    #[case] expected_open: &str,
    #[case] expected_volume: u64,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let now = UnixNanos::from(WARMUP_BASE_NS + 62 * MINUTE + NANOSECONDS_IN_SECOND);
    let bar_type = BarType::from("AAPL.XNAS-5-MINUTE-LAST-INTERNAL");
    let config = DataEngineConfig {
        time_bars_interval_type: interval_type,
        time_bars_build_with_no_updates: false,
        ..DataEngineConfig::default()
    };
    let (mut engine, clock, live_bars, instrument_id, venue) =
        setup_aapl_warmup_engine(client_id, now, config, bar_type);

    let request_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }));

    engine
        .execute_request(RequestCommand::Trades(RequestTrades::new(
            instrument_id,
            Some(warmup_minute_ns(55).into()),
            Some(now.into()),
            None,
            Some(client_id),
            request_id,
            now,
            Some(params.clone()),
        )))
        .unwrap();
    engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            now,
            None,
            None,
        )))
        .unwrap();

    if response_while_stopped {
        engine.stop();
    }

    let history = vec![
        make_trade(
            instrument_id,
            "100.00",
            100,
            "hist-1",
            warmup_minute_ns(58).as_u64(),
        ),
        make_trade(
            instrument_id,
            "100.00",
            100,
            "hist-2",
            warmup_minute_ns(59).as_u64(),
        ),
    ];

    engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        history,
        None,
        None,
        now,
        Some(params),
    )));

    // A late 15:59:30 trade belongs to the expired interval, while 16:00:00 belongs to expired
    // (15:55, 16:00] for LeftOpen and to live [16:00, 16:05) for RightOpen.
    engine.process_data(Data::Trade(make_trade(
        instrument_id,
        "101.00",
        3,
        "late",
        warmup_minute_ns(59).as_u64() + 30 * NANOSECONDS_IN_SECOND,
    )));
    engine.process_data(Data::Trade(make_trade(
        instrument_id,
        "102.00",
        5,
        "boundary",
        warmup_minute_ns(60).as_u64(),
    )));
    engine.process_data(Data::Trade(make_trade(
        instrument_id,
        "104.00",
        7,
        "live",
        warmup_minute_ns(63).as_u64(),
    )));

    if response_while_stopped {
        engine.start();
    }

    advance_engine_clock(&clock, warmup_minute_ns(65));

    let published = live_bars.get_messages();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].open, Price::from(expected_open));
    assert_eq!(published[0].close, Price::from("104.00"));
    assert_eq!(published[0].volume, Quantity::from(expected_volume));
}

#[rstest]
fn test_update_subscriptions_chain_warmup_discards_expired_source_and_composite(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
) {
    let _ = stub_msgbus;
    let now = UnixNanos::from(WARMUP_BASE_NS + 62 * MINUTE + NANOSECONDS_IN_SECOND);
    let source = BarType::from("AAPL.XNAS-1-MINUTE-LAST-INTERNAL");
    let composite = BarType::from("AAPL.XNAS-5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL");
    let config = DataEngineConfig {
        time_bars_build_with_no_updates: false,
        ..DataEngineConfig::default()
    };
    let (mut engine, clock, live_bars, instrument_id, venue) =
        setup_aapl_warmup_engine(client_id, now, config, composite);

    let request_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [source.to_string(), composite.to_string()],
        "update_subscriptions": true,
    }));

    engine
        .execute_request(RequestCommand::Trades(RequestTrades::new(
            instrument_id,
            Some(warmup_minute_ns(55).into()),
            Some(now.into()),
            None,
            Some(client_id),
            request_id,
            now,
            Some(params.clone()),
        )))
        .unwrap();

    for bar_type in [source, composite] {
        engine
            .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
                bar_type,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                now,
                None,
                None,
            )))
            .unwrap();
    }

    // Historical trades produce closed 1m bars at 15:57 and 15:58 (leaving 5m unclosed in
    // (15:55, 16:00]) plus an unclosed 1m trade at 15:58:30.
    let history = vec![
        make_trade(
            instrument_id,
            "100.00",
            100,
            "hist-1",
            warmup_minute_ns(56).as_u64() + 30 * NANOSECONDS_IN_SECOND,
        ),
        make_trade(
            instrument_id,
            "100.00",
            100,
            "hist-2",
            warmup_minute_ns(57).as_u64() + 30 * NANOSECONDS_IN_SECOND,
        ),
        make_trade(
            instrument_id,
            "100.00",
            100,
            "hist-3",
            warmup_minute_ns(58).as_u64() + 30 * NANOSECONDS_IN_SECOND,
        ),
    ];

    engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        history,
        None,
        None,
        now,
        Some(params),
    )));

    engine.process_data(Data::Trade(make_trade(
        instrument_id,
        "104.00",
        7,
        "live-1",
        warmup_minute_ns(62).as_u64() + 30 * NANOSECONDS_IN_SECOND,
    )));

    advance_engine_clock(&clock, warmup_minute_ns(65));

    let published = live_bars.get_messages();
    assert_eq!(published.len(), 1);
    assert_eq!(published[0].open, Price::from("104.00"));
    assert_eq!(published[0].close, Price::from("104.00"));
    assert_eq!(published[0].volume, Quantity::from(7));
}
