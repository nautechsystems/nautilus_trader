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
    enums::{
        BarAggregation,
        BarIntervalType::{self, LeftOpen, RightOpen},
    },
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
#[case::configured(None, 10_100_000_000)]
#[case::override_positive(Some(500_000_000_i64), 10_500_000_000)]
#[case::override_negative(Some(-300_000_000_i64), 10_700_000_000)]
#[case::override_zero(Some(0), 11_000_000_000)]
fn test_request_scoped_time_bar_origin_offset_override(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] offset: Option<i64>,
    #[case] close: u64,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let config = DataEngineConfig::builder()
        .time_bars_origin_offset([(BarAggregation::Second, Duration::from_millis(100))].into())
        .build();
    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), Some(config));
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
    let mut params = json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": false,
    });

    if let Some(offset) = offset {
        params["origin_offset"] = json!(offset);
    }
    let params = params_from_json(params);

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

    let make_trade = |ts: u64, trade_id: &str, price: &str, size: &str| {
        TradeTick::new(
            instrument_id,
            Price::from(price),
            Quantity::from(size),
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
            make_trade(close - 50_000_000, "historical-1", "0.65000", "1000"),
            make_trade(close, "historical-2", "0.65010", "2000"),
        ],
        None,
        None,
        UnixNanos::from(close),
        Some(params),
    )));

    assert_eq!(
        cache.borrow().bar(&bar_type).copied(),
        Some(Bar::new(
            bar_type,
            Price::from("0.65000"),
            Price::from("0.65010"),
            Price::from("0.65000"),
            Price::from("0.65010"),
            Quantity::from("3000"),
            close.into(),
            close.into(),
        )),
    );
    assert!(saver.get_messages().is_empty());
}

#[rstest]
#[case::day_positive(
    "DAY",
    7_200_000_000_000,
    "2026-11-01T07:00:00Z",
    "2026-11-02T07:00:00Z"
)]
#[case::day_negative("DAY", -3_600_000_000_000, "2026-11-01T03:00:00Z", "2026-11-02T04:00:00Z")]
#[case::week_negative("WEEK", -3_600_000_000_000, "2026-10-26T03:00:00Z", "2026-11-02T04:00:00Z")]
#[case::month_negative("MONTH", -3_600_000_000_000, "2026-11-01T03:00:00Z", "2026-12-01T04:00:00Z")]
#[case::month_negative_days(
    "MONTH",
    -432_000_000_000_000,
    "2026-02-24T05:00:00Z",
    "2026-03-27T04:00:00Z"
)]
#[case::year_negative("YEAR", -3_600_000_000_000, "2026-01-01T04:00:00Z", "2027-01-01T04:00:00Z")]
fn test_request_scoped_calendar_bar_origin_offset(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    #[case] aggregation: &str,
    #[case] offset_ns: i64,
    #[case] open: &str,
    #[case] close: &str,
) {
    let _ = stub_msgbus;
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let config = DataEngineConfig::builder()
        .time_bars_timestamp_on_close(false)
        .build();
    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(config),
    );
    let recorder = Rc::default();
    register_mock_client(
        clock,
        Rc::clone(&cache),
        client_id,
        instrument_id.venue,
        None,
        &recorder,
        &mut engine,
    );

    let bar_type = BarType::from(format!("{instrument_id}-1-{aggregation}-LAST-INTERNAL").as_str());
    let open = UnixNanos::from(open.parse::<jiff::Timestamp>().unwrap());
    let close = UnixNanos::from(close.parse::<jiff::Timestamp>().unwrap());
    let request_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [bar_type.to_string()],
        "time_zone": "America/New_York",
        "origin_offset": offset_ns,
    }));
    engine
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
    let trades = vec![
        make_trade(
            instrument_id,
            "0.65000",
            1000,
            "historical-1",
            open.as_u64() + 1,
        ),
        make_trade(
            instrument_id,
            "0.65010",
            2000,
            "historical-2",
            close.as_u64(),
        ),
    ];
    engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        trades,
        None,
        None,
        close,
        Some(params),
    )));
    assert_eq!(
        cache.borrow().bars(&bar_type),
        Some(vec![Bar::new(
            bar_type,
            Price::from("0.65000"),
            Price::from("0.65010"),
            Price::from("0.65000"),
            Price::from("0.65010"),
            Quantity::from("3000"),
            open,
            close,
        )])
    );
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

const SEC: u64 = 1_000_000_000;
// Aligned to a 15-minute boundary, and halfway through a 2-minute interval
const BOUNDARY: u64 = 1_700_000_100 * SEC;

// Bar type spec, open, close, volume, and `ts_event` and `ts_init` in seconds from `BOUNDARY`
type ExpectedBar = (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    i64,
    i64,
);

fn boundary_ts(secs: i64) -> u64 {
    BOUNDARY.saturating_add_signed(secs * SEC as i64)
}

fn boundary_bars(instrument_id: InstrumentId, expected: &[ExpectedBar]) -> Vec<Bar> {
    expected
        .iter()
        .map(|(spec, open, close, volume, ts_event, ts_init)| {
            let open = Price::from(*open);
            let close = Price::from(*close);
            Bar::new(
                BarType::from(format!("{instrument_id}-{spec}").as_str()),
                open,
                close,
                open,
                close,
                Quantity::from(*volume),
                UnixNanos::from(boundary_ts(*ts_event)),
                UnixNanos::from(boundary_ts(*ts_init)),
            )
        })
        .collect()
}

fn make_boundary_trade(instrument_id: InstrumentId, price: &str, size: &str, ts: u64) -> TradeTick {
    TradeTick::new(
        instrument_id,
        Price::from(price),
        Quantity::from(size),
        AggressorSide::Buy,
        TradeId::new(ts.to_string()),
        UnixNanos::from(ts),
        UnixNanos::from(ts),
    )
}

struct ClosedBeforeLive {
    config: DataEngineConfig,
    bar_types: &'static [&'static str],
    subscribe_after_request: bool,
    start: i64,
    // Price, size, and seconds from `BOUNDARY`
    warmup: &'static [(&'static str, &'static str, i64)],
    cached: &'static [ExpectedBar],
    until: i64,
    live: &'static [ExpectedBar],
}

#[rstest]
#[case::composite_subscribed_before_response(ClosedBeforeLive {
        config: DataEngineConfig { time_bars_build_with_no_updates: false, ..Default::default() },
        bar_types: &["5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL", "1-MINUTE-LAST-INTERNAL"],
        subscribe_after_request: false,
        start: 5,
        warmup: &[("0.65000", "1000", -30)],
        cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
    ],
        until: 300,
        live: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
    ],
})]
#[case::composite_subscribed_after_request(ClosedBeforeLive {
        config: DataEngineConfig { time_bars_build_with_no_updates: false, ..Default::default() },
        bar_types: &["5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL", "1-MINUTE-LAST-INTERNAL"],
        subscribe_after_request: true,
        start: 5,
        warmup: &[("0.65000", "1000", -30)],
        cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
    ],
        until: 300,
        live: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
    ],
})]
#[case::three_levels_subscribed_after_request(ClosedBeforeLive {
        config: DataEngineConfig { time_bars_build_with_no_updates: false, ..Default::default() },
        bar_types: &[
        "15-MINUTE-LAST-INTERNAL@5-MINUTE-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "1-MINUTE-LAST-INTERNAL",
    ],
        subscribe_after_request: true,
        start: 5,
        warmup: &[("0.65000", "1000", -30)],
        cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("15-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
    ],
        until: 900,
        live: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
        ("15-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 900, 900),
    ],
})]
#[case::source_close_in_earlier_composite_interval(ClosedBeforeLive {
        config: DataEngineConfig { time_bars_build_with_no_updates: false, ..Default::default() },
        bar_types: &["2-MINUTE-LAST-INTERNAL", "5-MINUTE-LAST-INTERNAL@2-MINUTE-INTERNAL"],
        subscribe_after_request: false,
        start: 305,
        warmup: &[("0.65000", "1000", -30)],
        cached: &[
        ("2-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ],
        until: 600,
        live: &[
        ("2-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 420, 420),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 600, 600),
    ],
})]
#[case::right_open_timestamp_on_open(ClosedBeforeLive {
        config: DataEngineConfig {
        time_bars_build_with_no_updates: false,
        time_bars_timestamp_on_close: false,
        time_bars_interval_type: RightOpen,
        ..Default::default()
    },
        bar_types: &["1-MINUTE-LAST-INTERNAL", "5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL"],
        subscribe_after_request: false,
        start: 5,
        warmup: &[("0.65000", "1000", -30)],
        cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -60, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -300, 0),
    ],
        until: 300,
        live: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 0, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 0, 300),
    ],
})]
#[case::past_delayed_close(ClosedBeforeLive {
        config: DataEngineConfig {
        time_bars_build_with_no_updates: false,
        time_bars_build_delay: 1_000_000,
        ..Default::default()
    },
        bar_types: &["1-MINUTE-LAST-INTERNAL"],
        subscribe_after_request: false,
        start: 5,
        warmup: &[("0.65000", "1000", -30)],
        cached: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 1, 1)],
        until: 61,
        live: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 61, 61)],
})]
#[case::close_at_live_start(ClosedBeforeLive {
        config: DataEngineConfig { time_bars_build_with_no_updates: false, ..Default::default() },
        bar_types: &["1-MINUTE-LAST-INTERNAL", "5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL"],
        subscribe_after_request: false,
        start: 0,
        warmup: &[("0.65000", "1000", -30)],
        cached: &[],
        until: 300,
        live: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
    ],
})]
#[case::delayed_close_after_live_start(ClosedBeforeLive {
        config: DataEngineConfig {
        time_bars_build_with_no_updates: false,
        time_bars_build_delay: 1_000_000,
        ..Default::default()
    },
        bar_types: &["1-MINUTE-LAST-INTERNAL"],
        subscribe_after_request: false,
        start: 0,
        warmup: &[("0.65000", "1000", -30)],
        cached: &[],
        until: 61,
        live: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 1, 1),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 61, 61),
    ],
})]
#[case::skip_first_non_full_bar(ClosedBeforeLive {
        config: DataEngineConfig {
        time_bars_build_with_no_updates: false,
        time_bars_skip_first_non_full_bar: true,
        ..Default::default()
    },
        bar_types: &["1-MINUTE-LAST-INTERNAL"],
        subscribe_after_request: false,
        start: 5,
        warmup: &[("0.65000", "1000", -90), ("0.65010", "2000", -30)],
        cached: &[("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 0, 0)],
        until: 60,
        live: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::skip_first_non_full_bar_over_partial_interval(ClosedBeforeLive {
        config: DataEngineConfig {
        time_bars_build_with_no_updates: false,
        time_bars_skip_first_non_full_bar: true,
        ..Default::default()
    },
        bar_types: &["1-MINUTE-LAST-INTERNAL"],
        subscribe_after_request: false,
        start: 5,
        warmup: &[("0.65000", "1000", -30)],
        cached: &[],
        until: 60,
        live: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
fn test_update_subscriptions_request_caches_intervals_closed_before_live(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] case: ClosedBeforeLive,
) {
    let ClosedBeforeLive {
        config,
        bar_types,
        subscribe_after_request,
        start,
        warmup,
        cached,
        until,
        live,
    } = case;
    let _ = stub_msgbus;
    let now = UnixNanos::from(boundary_ts(start));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(now);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(
        Rc::<RefCell<VirtualClock>>::clone(&clock),
        Rc::clone(&cache),
        Some(config),
    );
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

    let bar_types: Vec<BarType> = bar_types
        .iter()
        .map(|spec| BarType::from(format!("{instrument_id}-{spec}").as_str()))
        .collect();
    let (handler, published) = get_typed_message_saving_handler::<Bar>(None);

    for bar_type in &bar_types {
        let topic = switchboard::get_bars_topic(bar_type.standard());
        msgbus::subscribe_bars(topic.into(), handler.clone(), None);
    }

    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": bar_types.iter().map(ToString::to_string).collect::<Vec<_>>(),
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
            now,
            Some(params.clone()),
        ),
    )));

    let subscribe = |data_engine: &mut DataEngine| {
        for bar_type in &bar_types {
            data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
                SubscribeBars::new(
                    *bar_type,
                    Some(client_id),
                    Some(venue),
                    UUID4::new(),
                    now,
                    None,
                    None,
                ),
            )));
        }
    };

    if !subscribe_after_request {
        subscribe(&mut data_engine);
    }

    let trades: Vec<TradeTick> = warmup
        .iter()
        .map(|(price, size, secs)| {
            make_boundary_trade(instrument_id, price, size, boundary_ts(*secs))
        })
        .collect();
    data_engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        trades,
        None,
        None,
        now,
        Some(params),
    )));

    if subscribe_after_request {
        subscribe(&mut data_engine);
    }

    let mut cached_at_start: Vec<Bar> = bar_types
        .iter()
        .flat_map(|bar_type| {
            let cache = cache.borrow();
            let mut series = cache.bars(&bar_type.standard()).unwrap_or_default();
            series.reverse();
            series
        })
        .collect();
    cached_at_start.sort_by_key(|bar| (bar.ts_init, bar.bar_type.spec().step));
    let published_at_start = published.get_messages();

    let live_ts = boundary_ts(start + 5);
    advance_clock_and_dispatch(&clock, live_ts - now.as_u64());
    data_engine.process_data(Data::Trade(make_boundary_trade(
        instrument_id,
        "0.65020",
        "3000",
        live_ts,
    )));
    advance_clock_and_dispatch(&clock, boundary_ts(until) - live_ts);

    assert_eq!(cached_at_start, boundary_bars(instrument_id, cached));
    assert_eq!(published_at_start, Vec::<Bar>::new());
    assert_eq!(published.get_messages(), boundary_bars(instrument_id, live));
}

#[rstest]
#[case::self_reference(
    &["1-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL"],
    "1-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL"
)]
#[case::mutual_reference(
    &[
        "2-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "1-MINUTE-LAST-INTERNAL@2-MINUTE-INTERNAL",
    ],
    "2-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL"
)]
#[case::mutual_reference_through_tick_bars(
    &[
        "1-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
        "1-TICK-LAST-INTERNAL@1-MINUTE-INTERNAL",
    ],
    "1-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL"
)]
#[case::tick_bars_behind_time_bar(
    &[
        "5-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
        "1-TICK-LAST-INTERNAL@2-TICK-INTERNAL",
        "2-TICK-LAST-INTERNAL@1-TICK-INTERNAL",
    ],
    "1-TICK-LAST-INTERNAL@2-TICK-INTERNAL"
)]
fn test_update_subscriptions_request_rejects_circular_bar_types(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] bar_types: &[&str],
    #[case] rejected: &str,
) {
    let _ = stub_msgbus;
    let now = UnixNanos::from(boundary_ts(5));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(now);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(
        Rc::<RefCell<VirtualClock>>::clone(&clock),
        Rc::clone(&cache),
        None,
    );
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

    let bar_types: Vec<BarType> = bar_types
        .iter()
        .map(|spec| BarType::from(format!("{instrument_id}-{spec}").as_str()))
        .collect();
    let params: Params = serde_json::from_value(json!({
        "bar_types": bar_types.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "update_subscriptions": true,
    }))
    .unwrap();
    let error = data_engine
        .execute_request(RequestCommand::Trades(RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            UUID4::new(),
            now,
            Some(params),
        )))
        .unwrap_err();

    assert_eq!(
        error.to_string(),
        format!("Cannot request {instrument_id}-{rejected}: its source bar types form a circle"),
    );
    assert!(recorder.borrow().is_empty());

    // Live subscriptions can still form the circle
    for bar_type in &bar_types {
        data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
            SubscribeBars::new(
                *bar_type,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                now,
                None,
                None,
            ),
        )));
    }

    let time_bars = bar_types
        .iter()
        .filter(|bar_type| bar_type.spec().is_time_aggregated())
        .count();
    assert_eq!(clock.borrow().timer_count(), time_bars);
}

#[derive(Clone, Copy)]
enum LiveStep {
    Respond,
    // Delivers the warmup data while the request stays in flight
    RespondPartial,
    RespondEmpty,
    Fail,
    Subscribe(usize),
    SubscribeUnrequested,
    Unsubscribe(usize),
    Stop,
    Start,
    Trade(&'static str, &'static str),
    // Runs the timers due at this time with the five-minute one ahead of its source
    FireFiveMinuteFirst,
}

#[derive(Clone, Copy)]
enum Route {
    Client,
    // The time-range pipeline, which sends its own child request to the client
    Pipeline,
    // The same pipeline with one 100 second duration, which a window without data uses up
    ShortPipeline,
    // The short pipeline with `point_data`, whose windows query one time each
    PointPipeline,
    // A registered catalog holding these trades, given like the warmup data
    #[cfg(feature = "streaming")]
    Catalog(&'static [(&'static str, &'static str, i64)]),
}

struct WarmupToLive {
    config: DataEngineConfig,
    bar_types: &'static [&'static str],
    route: Route,
    // Seconds from `BOUNDARY`
    requested: i64,
    end: Option<i64>,
    // Price, size, and seconds from `BOUNDARY`
    warmup: &'static [(&'static str, &'static str, i64)],
    // Seconds from `BOUNDARY`
    steps: &'static [(i64, LiveStep)],
    until: i64,
    // Grouped by bar type in `bar_types` order
    cached: &'static [ExpectedBar],
    published: &'static [ExpectedBar],
}

fn coverage_config(skip_first_non_full_bar: bool) -> DataEngineConfig {
    DataEngineConfig {
        time_bars_build_with_no_updates: false,
        time_bars_skip_first_non_full_bar: skip_first_non_full_bar,
        ..Default::default()
    }
}

const MINUTE_BARS: &[&str] = &["1-MINUTE-LAST-INTERNAL"];
const MINUTE_CHAIN: &[&str] = &[
    "1-MINUTE-LAST-INTERNAL",
    "5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL",
];
const MINUTE_TICK_CHAIN: &[&str] = &[
    "1-MINUTE-LAST-INTERNAL",
    "2-TICK-LAST-INTERNAL@1-MINUTE-INTERNAL",
];
const GAP_AFTER_WARMUP_BARS: &[(&str, &str, i64)] = &[
    ("0.65000", "1000", -150),
    ("0.65000", "2000", -90),
    ("0.65000", "1000", -50),
];

#[rstest]
#[case::discards_interval_history_stops_short_of(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: -10,
    end: Some(-20),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (-10, LiveStep::Respond),
        (5, LiveStep::Subscribe(0)),
        (5, LiveStep::Subscribe(1)),
        (10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 300,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
    ],
})]
#[case::keeps_interval_history_ends_on(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 10,
    end: Some(0),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (10, LiveStep::Respond),
        (10, LiveStep::Subscribe(0)),
        (20, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::history_reaches_last_delivered_item(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 10,
    end: Some(-20),
    warmup: &[("0.65000", "1000", -30), ("0.65010", "2000", 0)],
    steps: &[(10, LiveStep::Respond), (10, LiveStep::Subscribe(0))],
    until: 60,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65010", "3000", 0, 0)],
    published: &[],
})]
#[case::discards_interval_closing_on_live_start(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: -10,
    end: Some(-20),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (-10, LiveStep::Respond),
        (0, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::builds_no_flat_bar_for_missed_interval(WarmupToLive {
    config: DataEngineConfig::default(),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: -10,
    end: Some(-20),
    warmup: &[("0.65000", "1000", -90)],
    steps: &[
        (-10, LiveStep::Respond),
        (0, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::publishes_interval_spanning_gap(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: -30,
    end: Some(-40),
    warmup: &[("0.65000", "1000", -50)],
    steps: &[
        (-30, LiveStep::Respond),
        (-20, LiveStep::Subscribe(0)),
        (-10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 0,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 0, 0)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 0, 0)],
})]
#[case::publishes_covered_interval_after_warmup_bar(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: -30,
    end: Some(-40),
    warmup: GAP_AFTER_WARMUP_BARS,
    steps: &[
        (-30, LiveStep::Respond),
        (-20, LiveStep::Subscribe(0)),
        (-10, LiveStep::Trade("0.65020", "3000")),
        (10, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 60,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "2000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 60, 60),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 60, 60),
    ],
})]
#[case::discards_interval_while_replaying_held_data(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: -30,
    end: Some(-40),
    warmup: &[("0.65000", "1000", -50)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (70, LiveStep::Trade("0.65020", "3000")),
        (80, LiveStep::Respond),
    ],
    until: 120,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 120, 120)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 120, 120)],
})]
#[case::counts_quiet_interval_history_covers_as_tracked(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", -90)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (5, LiveStep::Respond),
        (10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::counts_quiet_interval_from_pipeline_as_tracked(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Pipeline,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", -90)],
    steps: &[
        (8, LiveStep::Subscribe(0)),
        (8, LiveStep::Respond),
        (10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::holds_deferred_close_while_request_replays(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 305,
    end: None,
    warmup: &[("0.65000", "1000", 300)],
    steps: &[
        (305, LiveStep::RespondPartial),
        (305, LiveStep::SubscribeUnrequested),
        (305, LiveStep::Respond),
    ],
    until: 305,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "2000", 300, 300)],
    published: &[],
})]
#[case::open_ended_response_reaches_in_flight_subscription(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: -10,
    end: None,
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (20, LiveStep::Respond),
        (30, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::open_ended_response_stops_before_later_subscription(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: -10,
    end: None,
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (-10, LiveStep::Respond),
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::failed_request_reaches_last_delivered_item(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (5, LiveStep::Fail),
        (10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::failed_pipeline_request_reaches_last_delivered_item(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Pipeline,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (5, LiveStep::Fail),
        (10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::discards_late_source_interval_before_live_dependent(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", 2)],
    steps: &[
        (5, LiveStep::Respond),
        (5, LiveStep::Subscribe(1)),
        (400, LiveStep::Subscribe(0)),
        (405, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 600,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 420, 420),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 600, 600),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 420, 420),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 600, 600),
    ],
})]
#[case::keeps_late_warmup_bar_from_live_dependent(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 60,
    end: None,
    warmup: &[("0.65000", "1000", 2)],
    steps: &[
        (60, LiveStep::Respond),
        (60, LiveStep::Subscribe(1)),
        (400, LiveStep::Subscribe(0)),
        (405, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 600,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 420, 420),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 600, 600),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 420, 420),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 600, 600),
    ],
})]
#[case::passes_covered_warmup_bar_to_live_dependent(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 60,
    end: None,
    warmup: &[("0.65000", "1000", 2)],
    steps: &[
        (60, LiveStep::Respond),
        (60, LiveStep::Subscribe(1)),
        (100, LiveStep::Subscribe(0)),
        (105, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 300,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 120, 120),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 300, 300),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 120, 120),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 300, 300),
    ],
})]
#[case::keeps_warmup_bar_closing_at_open_from_live_dependent(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 300,
    end: None,
    warmup: &[("0.65000", "1000", 270)],
    steps: &[
        (300, LiveStep::Respond),
        (300, LiveStep::Subscribe(1)),
        (310, LiveStep::Subscribe(0)),
        (315, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 600,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 360, 360),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 600, 600),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 360, 360),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 600, 600),
    ],
})]
#[case::passes_late_warmup_bar_to_live_tick_dependent(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_TICK_CHAIN,
    route: Route::Client,
    requested: 60,
    end: None,
    warmup: &[("0.65000", "1000", 2)],
    steps: &[
        (60, LiveStep::Respond),
        (60, LiveStep::Subscribe(1)),
        (400, LiveStep::Subscribe(0)),
        (405, LiveStep::Trade("0.65010", "2000")),
        (465, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 480,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 420, 420),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 480, 480),
        ("2-TICK-LAST-INTERNAL", "0.65000", "0.65010", "3000", 420, 420),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 420, 420),
        ("2-TICK-LAST-INTERNAL", "0.65000", "0.65010", "3000", 420, 420),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 480, 480),
    ],
})]
#[case::discards_interval_pipeline_stops_short_of(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Pipeline,
    requested: -30,
    end: None,
    warmup: &[("0.65000", "1000", -40)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Respond),
        (20, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
#[case::skips_interval_pipeline_stops_short_of(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Pipeline,
    requested: -30,
    end: None,
    warmup: &[("0.65000", "1000", -40)],
    steps: &[
        (65, LiveStep::Subscribe(0)),
        (80, LiveStep::Respond),
        (90, LiveStep::Trade("0.65020", "3000")),
        (150, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 180,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 180, 180)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 180, 180)],
})]
#[case::keeps_source_interval_for_dependent_subscribed_alone(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: -1,
    end: None,
    warmup: &[("0.65000", "1000", -90), ("0.65010", "2000", -30)],
    steps: &[(1, LiveStep::Subscribe(1)), (5, LiveStep::Respond)],
    until: 5,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65010", "3000", 0, 0),
    ],
    published: &[],
})]
#[case::keeps_late_warmup_bar_from_unsubscribed_dependent(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "1-MINUTE-LAST-INTERNAL",
        "1-TICK-LAST-INTERNAL@1-MINUTE-INTERNAL",
    ],
    route: Route::Client,
    requested: 60,
    end: None,
    warmup: &[("0.65000", "1000", 2)],
    steps: &[
        (60, LiveStep::Respond),
        (60, LiveStep::Subscribe(1)),
        (100, LiveStep::Unsubscribe(1)),
        (400, LiveStep::Subscribe(0)),
        (405, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 420,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 420, 420),
    ],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 420, 420)],
})]
#[case::caches_gap_spanning_interval_closing_before_completion(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: -30,
    end: Some(-40),
    warmup: &[("0.65000", "1000", -50)],
    steps: &[
        (-20, LiveStep::Subscribe(0)),
        (-10, LiveStep::Trade("0.65020", "3000")),
        (10, LiveStep::Respond),
    ],
    until: 10,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 0, 0)],
    published: &[],
})]
#[case::publishes_covered_interval_after_plain_response(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", -90), ("0.65010", "2000", -30)],
    steps: &[
        (5, LiveStep::Respond),
        (20, LiveStep::Subscribe(0)),
        (30, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
})]
#[case::publishes_covered_interval_after_pipeline(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Pipeline,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", -90), ("0.65010", "2000", -30)],
    steps: &[
        (5, LiveStep::Respond),
        (20, LiveStep::Subscribe(0)),
        (30, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
})]
#[case::publishes_covered_interval_with_end_at_request(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -90), ("0.65010", "2000", -30)],
    steps: &[
        (5, LiveStep::Respond),
        (20, LiveStep::Subscribe(0)),
        (30, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
})]
#[case::publishes_covered_interval_with_end_before_request(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: Some(4),
    warmup: &[("0.65000", "1000", -90), ("0.65010", "2000", -30)],
    steps: &[
        (5, LiveStep::Respond),
        (20, LiveStep::Subscribe(0)),
        (30, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
})]
#[case::publishes_interval_history_ends_at_open_of(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: Some(0),
    warmup: &[("0.65000", "1000", -90), ("0.65010", "2000", -30)],
    steps: &[
        (5, LiveStep::Respond),
        (20, LiveStep::Subscribe(0)),
        (30, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 60,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
})]
#[case::skips_interval_history_ends_just_before(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: Some(-1),
    warmup: &[("0.65000", "1000", -90), ("0.65010", "2000", -30)],
    steps: &[
        (5, LiveStep::Respond),
        (20, LiveStep::Subscribe(0)),
        (30, LiveStep::Trade("0.65020", "3000")),
        (70, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 120,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
    ],
})]
#[case::skips_partial_interval_after_response_while_stopped(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", 2)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Stop),
        (20, LiveStep::Respond),
        (70, LiveStep::Start),
        (80, LiveStep::Trade("0.65020", "3000")),
        (130, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 180,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 180, 180),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 180, 180),
    ],
})]
#[case::skips_partial_interval_after_response_before_stop(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", 2)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (5, LiveStep::Respond),
        (10, LiveStep::Stop),
        (70, LiveStep::Start),
        (80, LiveStep::Trade("0.65020", "3000")),
        (130, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 180,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 180, 180),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 180, 180),
    ],
})]
#[case::skips_partial_chain_intervals_after_response_while_stopped(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", 2)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (5, LiveStep::Subscribe(1)),
        (10, LiveStep::Stop),
        (20, LiveStep::Respond),
        (70, LiveStep::Start),
        (80, LiveStep::Trade("0.65020", "3000")),
        (310, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 600,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 360, 360),
        ("5-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 600, 600),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 360, 360),
        ("5-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 600, 600),
    ],
})]
#[case::keeps_dependent_interval_its_source_was_live_for(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65000", "1000")),
        (310, LiveStep::Subscribe(1)),
        (320, LiveStep::Respond),
    ],
    until: 320,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ],
    published: &[],
})]
#[case::keeps_dependent_interval_behind_tick_bars(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "1-MINUTE-LAST-INTERNAL",
        "1-TICK-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
    ],
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65000", "1000")),
        (310, LiveStep::Subscribe(2)),
        (320, LiveStep::Respond),
    ],
    until: 320,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("1-TICK-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-TICK-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ],
    published: &[],
})]
#[case::keeps_dependent_interval_behind_volume_bars(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "1-MINUTE-LAST-INTERNAL",
        "1000-VOLUME-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@1000-VOLUME-INTERNAL",
    ],
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65000", "1000")),
        (310, LiveStep::Subscribe(2)),
        (320, LiveStep::Respond),
    ],
    until: 320,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("1000-VOLUME-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1000-VOLUME-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ],
    published: &[],
})]
#[case::keeps_dependent_interval_behind_value_bars(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "1-MINUTE-LAST-INTERNAL",
        "650-VALUE-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@650-VALUE-INTERNAL",
    ],
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65000", "1000")),
        (310, LiveStep::Subscribe(2)),
        (320, LiveStep::Respond),
    ],
    until: 320,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("650-VALUE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("650-VALUE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ],
    published: &[],
})]
#[case::keeps_interval_two_levels_above_live_source(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "1-MINUTE-LAST-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "15-MINUTE-LAST-INTERNAL@5-MINUTE-INTERNAL",
    ],
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65000", "1000")),
        (910, LiveStep::Subscribe(2)),
        (920, LiveStep::Respond),
    ],
    until: 920,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 60, 60),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
        ("15-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("15-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 900, 900),
    ],
    published: &[],
})]
#[case::discards_dependent_interval_closed_before_source_live(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (310, LiveStep::Subscribe(0)),
        (320, LiveStep::Subscribe(1)),
        (330, LiveStep::Respond),
    ],
    until: 330,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
    ],
    published: &[],
})]
#[case::history_reaches_at_most_an_end_after_request(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: Some(10),
    warmup: &[("0.65000", "1000", -30), ("0.65010", "2000", 2)],
    steps: &[
        (70, LiveStep::Subscribe(0)),
        (80, LiveStep::Trade("0.65020", "3000")),
        (90, LiveStep::Respond),
    ],
    until: 120,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 120, 120),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 120, 120),
    ],
})]
#[case::history_reaches_only_requested_windows(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::ShortPipeline,
    requested: 305,
    end: None,
    warmup: &[("0.65000", "1000", -150), ("0.65000", "1000", -110)],
    steps: &[
        (305, LiveStep::Respond),
        (305, LiveStep::RespondEmpty),
        (305, LiveStep::Subscribe(0)),
        (320, LiveStep::Trade("0.65020", "3000")),
        (370, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 420,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 420, 420),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 420, 420),
    ],
})]
#[case::keeps_dependent_interval_of_tick_bars_alone(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "1-TICK-LAST-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
    ],
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65000", "1000")),
        (310, LiveStep::Subscribe(1)),
        (320, LiveStep::Respond),
    ],
    until: 320,
    cached: &[
        ("1-TICK-LAST-INTERNAL", "0.65000", "0.65000", "1000", -30, -30),
        ("1-TICK-LAST-INTERNAL", "0.65000", "0.65000", "1000", 10, 10),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ],
    published: &[],
})]
#[case::keeps_dependent_interval_of_volume_bars_alone(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "1000-VOLUME-LAST-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@1000-VOLUME-INTERNAL",
    ],
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65000", "1000")),
        (310, LiveStep::Subscribe(1)),
        (320, LiveStep::Respond),
    ],
    until: 320,
    cached: &[
        ("1000-VOLUME-LAST-INTERNAL", "0.65000", "0.65000", "1000", -30, -30),
        ("1000-VOLUME-LAST-INTERNAL", "0.65000", "0.65000", "1000", 10, 10),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ],
    published: &[],
})]
#[case::keeps_dependent_interval_of_value_bars_alone(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "650-VALUE-LAST-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@650-VALUE-INTERNAL",
    ],
    route: Route::Client,
    requested: 5,
    end: Some(5),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65000", "1000")),
        (310, LiveStep::Subscribe(1)),
        (320, LiveStep::Respond),
    ],
    until: 320,
    cached: &[
        ("650-VALUE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -30, -30),
        ("650-VALUE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 10, 10),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ],
    published: &[],
})]
#[case::history_reaches_only_queried_points(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::PointPipeline,
    requested: -30,
    end: None,
    warmup: &[("0.65000", "1000", -200)],
    steps: &[
        (-30, LiveStep::Respond),
        (-30, LiveStep::RespondEmpty),
        (-30, LiveStep::Subscribe(0)),
        (-20, LiveStep::Trade("0.65020", "3000")),
        (10, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 60,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 60, 60)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 60, 60)],
})]
// Warmup on 14 November, a restart on the 15th, and the two-day close on the 16th
#[case::keeps_warmup_grid_across_restart(WarmupToLive {
    config: coverage_config(false),
    bar_types: &["2-DAY-LAST-INTERNAL"],
    route: Route::Client,
    requested: 0,
    end: None,
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (0, LiveStep::Respond),
        (0, LiveStep::Subscribe(0)),
        (10, LiveStep::Stop),
        (6_400, LiveStep::Start),
        (6_500, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 92_700,
    cached: &[("2-DAY-LAST-INTERNAL", "0.65000", "0.65020", "4000", 92_700, 92_700)],
    published: &[("2-DAY-LAST-INTERNAL", "0.65000", "0.65020", "4000", 92_700, 92_700)],
})]
#[case::keeps_discarded_source_data_in_dependent(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 30,
    end: None,
    warmup: &[("0.65000", "1000", -150), ("0.65010", "2000", -90), ("0.65020", "3000", 10)],
    steps: &[
        (30, LiveStep::Respond),
        (70, LiveStep::Subscribe(0)),
        (70, LiveStep::Subscribe(1)),
        (80, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 300,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -120, -120),
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65010", "3000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65030", "7000", 300, 300),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65030", "7000", 300, 300),
    ],
})]
#[case::keeps_discarded_source_data_in_dependent_subscribed_first(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 30,
    end: None,
    warmup: &[("0.65000", "1000", -150), ("0.65010", "2000", -90), ("0.65020", "3000", 10)],
    steps: &[
        (30, LiveStep::Respond),
        (70, LiveStep::Subscribe(1)),
        (70, LiveStep::Subscribe(0)),
        (80, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 300,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -120, -120),
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65010", "3000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65030", "7000", 300, 300),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65030", "7000", 300, 300),
    ],
})]
#[case::keeps_discarded_source_data_behind_tick_bars(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "1-MINUTE-LAST-INTERNAL",
        "1-TICK-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
    ],
    route: Route::Client,
    requested: 30,
    end: None,
    warmup: &[("0.65000", "1000", -150), ("0.65010", "2000", -90), ("0.65020", "3000", 10)],
    steps: &[
        (30, LiveStep::Respond),
        (70, LiveStep::Subscribe(0)),
        (70, LiveStep::Subscribe(1)),
        (70, LiveStep::Subscribe(2)),
        (80, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 300,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -120, -120),
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
        ("1-TICK-LAST-INTERNAL", "0.65000", "0.65000", "1000", -120, -120),
        ("1-TICK-LAST-INTERNAL", "0.65010", "0.65010", "2000", -60, -60),
        ("1-TICK-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
        ("1-TICK-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65010", "3000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65030", "7000", 300, 300),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
        ("1-TICK-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
        ("5-MINUTE-LAST-INTERNAL", "0.65020", "0.65030", "7000", 300, 300),
    ],
})]
#[case::discards_dependent_interval_closing_before_live(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 30,
    end: None,
    warmup: &[("0.65000", "1000", -150), ("0.65010", "2000", -90), ("0.65020", "3000", 10)],
    steps: &[
        (30, LiveStep::Respond),
        (310, LiveStep::Subscribe(0)),
        (310, LiveStep::Subscribe(1)),
        (320, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 600,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -120, -120),
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 360, 360),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65010", "3000", 0, 0),
        ("5-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 600, 600),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 360, 360),
        ("5-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 600, 600),
    ],
})]
#[case::skips_partial_interval_after_warmup_bar_while_stopped(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", -150), ("0.65010", "2000", -90), ("0.65020", "3000", 2)],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Stop),
        (20, LiveStep::Respond),
        (70, LiveStep::Start),
        (80, LiveStep::Trade("0.65030", "4000")),
        (130, LiveStep::Trade("0.65040", "5000")),
    ],
    until: 180,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65040", "0.65040", "5000", 180, 180),
    ],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65040", "0.65040", "5000", 180, 180)],
})]
#[case::skips_partial_interval_of_subscription_to_stopped_engine(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", -150), ("0.65010", "2000", -90), ("0.65020", "3000", 2)],
    steps: &[
        (5, LiveStep::Respond),
        (10, LiveStep::Stop),
        (20, LiveStep::Subscribe(0)),
        (70, LiveStep::Start),
        (80, LiveStep::Trade("0.65030", "4000")),
        (130, LiveStep::Trade("0.65040", "5000")),
    ],
    until: 180,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65040", "0.65040", "5000", 180, 180),
    ],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65040", "0.65040", "5000", 180, 180)],
})]
#[case::keeps_interval_left_open_by_restart_after_warmup_bar(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", -150), ("0.65010", "2000", -90), ("0.65020", "3000", 2)],
    steps: &[
        (5, LiveStep::Respond),
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Stop),
        (70, LiveStep::Start),
        (80, LiveStep::Trade("0.65030", "4000")),
    ],
    until: 120,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65030", "7000", 120, 120),
    ],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65030", "7000", 120, 120)],
})]
#[case::keeps_data_around_delayed_close_on_stopped_engine(WarmupToLive {
    config: DataEngineConfig { time_bars_build_delay: 10_000_000, ..coverage_config(false) },
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 30,
    end: None,
    warmup: &[("0.65000", "1000", 20)],
    steps: &[
        (30, LiveStep::Subscribe(0)),
        (35, LiveStep::Stop),
        (65, LiveStep::Respond),
        (66, LiveStep::Start),
        (68, LiveStep::Trade("0.65010", "2000")),
        (80, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 140,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "6000", 130, 130)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "6000", 130, 130)],
})]
#[case::publishes_delayed_close_after_warmup_on_running_engine(WarmupToLive {
    config: DataEngineConfig { time_bars_build_delay: 10_000_000, ..coverage_config(false) },
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 30,
    end: None,
    warmup: &[("0.65000", "1000", 20)],
    steps: &[(30, LiveStep::Subscribe(0)), (65, LiveStep::Respond)],
    until: 80,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 70, 70)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 70, 70)],
})]
#[case::skips_first_live_bar_after_empty_response(WarmupToLive {
    config: coverage_config(true),
    bar_types: MINUTE_BARS,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[],
    steps: &[
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::RespondEmpty),
        (30, LiveStep::Trade("0.65000", "1000")),
        (70, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 120,
    cached: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 120, 120)],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 120, 120)],
})]
#[case::keeps_discarded_source_data_in_live_dependent(WarmupToLive {
    config: coverage_config(false),
    bar_types: MINUTE_CHAIN,
    route: Route::Client,
    requested: 5,
    end: None,
    warmup: &[("0.65000", "1000", 2)],
    steps: &[
        (5, LiveStep::Respond),
        (5, LiveStep::Subscribe(1)),
        (200, LiveStep::Subscribe(0)),
        (250, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 300,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 300, 300),
    ],
    published: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 300, 300),
    ],
})]
#[case::discards_dependent_behind_tick_bars_closing_before_live(WarmupToLive {
    config: coverage_config(false),
    bar_types: &[
        "1-MINUTE-LAST-INTERNAL",
        "1-TICK-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "5-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
    ],
    route: Route::Client,
    requested: -10,
    end: Some(-20),
    warmup: &[("0.65000", "1000", -30)],
    steps: &[
        (-10, LiveStep::Respond),
        (5, LiveStep::Subscribe(0)),
        (10, LiveStep::Trade("0.65020", "3000")),
    ],
    until: 300,
    cached: &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
        ("1-TICK-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
    ],
    published: &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
})]
fn test_update_subscriptions_request_history_coverage(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] case: WarmupToLive,
) {
    let _ = stub_msgbus;
    assert_warmup_to_live(&case, audusd_sim, client_id, venue);
}

#[cfg(feature = "streaming")]
#[rstest]
#[case::client_leg_only(
    &[],
    &[("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60)],
)]
#[case::catalog_and_client_legs(
    &[("0.65000", "1000", -100)],
    &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 60, 60),
    ],
)]
fn test_update_subscriptions_request_history_from_catalog_ends_at_request(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] stored: &'static [(&'static str, &'static str, i64)],
    #[case] cached: &'static [ExpectedBar],
) {
    let _ = stub_msgbus;
    let case = WarmupToLive {
        config: coverage_config(false),
        bar_types: MINUTE_BARS,
        route: Route::Catalog(stored),
        requested: -30,
        end: None,
        warmup: &[("0.65010", "2000", -40)],
        steps: &[
            (5, LiveStep::Subscribe(0)),
            (10, LiveStep::Respond),
            (20, LiveStep::Trade("0.65020", "3000")),
        ],
        until: 60,
        cached,
        published: &[(
            "1-MINUTE-LAST-INTERNAL",
            "0.65020",
            "0.65020",
            "3000",
            60,
            60,
        )],
    };

    assert_warmup_to_live(&case, audusd_sim, client_id, venue);
}

#[cfg(feature = "streaming")]
#[rstest]
fn test_update_subscriptions_request_publishes_covered_interval_after_catalog(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let case = WarmupToLive {
        config: coverage_config(true),
        bar_types: MINUTE_BARS,
        route: Route::Catalog(&[("0.65000", "1000", -90)]),
        requested: 5,
        end: None,
        warmup: &[("0.65010", "2000", -30)],
        steps: &[
            (5, LiveStep::Respond),
            (20, LiveStep::Subscribe(0)),
            (30, LiveStep::Trade("0.65020", "3000")),
        ],
        until: 60,
        cached: &[
            ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 0, 0),
            (
                "1-MINUTE-LAST-INTERNAL",
                "0.65020",
                "0.65020",
                "3000",
                60,
                60,
            ),
        ],
        published: &[(
            "1-MINUTE-LAST-INTERNAL",
            "0.65020",
            "0.65020",
            "3000",
            60,
            60,
        )],
    };

    assert_warmup_to_live(&case, audusd_sim, client_id, venue);
}

// Without a client, what the catalog lacks is not fetched. Each file starts at its first trade, so
// the time since the epoch is missing for both instruments, but only the second one stops short of
// the request. With durations, the first window is missing for both
#[cfg(feature = "streaming")]
#[rstest]
fn test_update_subscriptions_request_withholds_coverage_for_unfetched_end(
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    #[values(&[0], &[1], &[0, 1])] members: &[usize],
    #[values(None, Some(&[][..]), Some(&[60, 60][..]))] durations: Option<&[u64]>,
) {
    let _ = stub_msgbus;
    let requested = UnixNanos::from(boundary_ts(5));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(requested);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_ids = [audusd_sim.id, gbpusd_sim.id];

    for instrument in [audusd_sim, gbpusd_sim] {
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();
    }

    let mut data_engine = DataEngine::new(
        Rc::<RefCell<VirtualClock>>::clone(&clock),
        Rc::clone(&cache),
        Some(coverage_config(false)),
    );

    let catalog_dir = CatalogTempDir::new("unfetched-instrument");
    let catalog = ParquetDataCatalog::builder()
        .uri(catalog_dir.path())
        .build()
        .unwrap();

    for (instrument_id, trades, covered) in [
        (
            instrument_ids[0],
            [("0.65000", "1000", -90), ("0.65010", "2000", -30)],
            5,
        ),
        (
            instrument_ids[1],
            [("0.80000", "3000", -90), ("0.80010", "4000", -50)],
            -50,
        ),
    ] {
        let trades = trades.map(|(price, size, secs)| {
            make_boundary_trade(instrument_id, price, size, boundary_ts(secs))
        });
        catalog
            .write_to_parquet(
                &trades,
                Some(UnixNanos::from(boundary_ts(-90))),
                Some(UnixNanos::from(boundary_ts(covered))),
                None,
            )
            .unwrap();
    }

    data_engine.register_catalog(Box::new(catalog), None);

    let bar_types: Vec<BarType> = members
        .iter()
        .map(|&i| BarType::from(format!("{}-1-MINUTE-LAST-INTERNAL", instrument_ids[i]).as_str()))
        .collect();
    let mut params = json!({
        "bar_types": bar_types.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "update_subscriptions": true,
    });
    let mut start = None;

    if let Some(durations) = durations {
        params["time_range_generator"] = json!("");

        if !durations.is_empty() {
            params["durations_seconds"] = json!(durations);
            start = Some(UnixNanos::from(boundary_ts(-180)).to_datetime_utc());
        }
    }

    data_engine.execute(DataCommand::Request(RequestCommand::Trades(
        RequestTrades::new(
            members
                .iter()
                .map(|&i| instrument_ids[i])
                .collect::<Vec<_>>(),
            start,
            None,
            None,
            None,
            UUID4::new(),
            requested,
            Some(serde_json::from_value(params).unwrap()),
        ),
    )));

    advance_clock_and_dispatch(&clock, 5 * SEC);

    for &bar_type in &bar_types {
        data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
            SubscribeBars::new(
                bar_type,
                None,
                Some(bar_type.instrument_id().venue),
                UUID4::new(),
                requested,
                None,
                None,
            ),
        )));
    }

    advance_clock_and_dispatch(&clock, 50 * SEC);

    let cached: Vec<Vec<Bar>> = bar_types
        .iter()
        .map(|bar_type| {
            let mut series = cache.borrow().bars(bar_type).unwrap_or_default();
            series.reverse();
            series
        })
        .collect();
    let complete: [&[ExpectedBar]; 2] = [
        &[
            (
                "1-MINUTE-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "1000",
                -60,
                -60,
            ),
            ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65010", "2000", 0, 0),
        ],
        &[(
            "1-MINUTE-LAST-INTERNAL",
            "0.80000",
            "0.80000",
            "3000",
            -60,
            -60,
        )],
    ];
    let expected: Vec<Vec<Bar>> = members
        .iter()
        .map(|&i| boundary_bars(instrument_ids[i], complete[i]))
        .collect();
    assert_eq!(cached, expected);
}

#[rstest]
fn test_update_subscriptions_request_failed_for_one_instrument_claims_no_coverage(
    audusd_sim: CurrencyPair,
    gbpusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let requested = UnixNanos::from(boundary_ts(5));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(requested);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_ids = [audusd_sim.id, gbpusd_sim.id];

    for instrument in [audusd_sim, gbpusd_sim] {
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(instrument))
            .unwrap();
    }

    let mut data_engine = DataEngine::new(
        Rc::<RefCell<VirtualClock>>::clone(&clock),
        Rc::clone(&cache),
        Some(coverage_config(false)),
    );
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

    let bar_types =
        instrument_ids.map(|id| BarType::from(format!("{id}-1-MINUTE-LAST-INTERNAL").as_str()));
    let params: Params = serde_json::from_value(json!({
        "bar_types": bar_types.map(|bar_type| bar_type.to_string()),
        "update_subscriptions": true,
    }))
    .unwrap();
    let request_id = UUID4::new();
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(
        RequestTrades::new(
            instrument_ids.to_vec(),
            None,
            None,
            None,
            Some(client_id),
            request_id,
            requested,
            Some(params.clone()),
        ),
    )));

    advance_clock_and_dispatch(&clock, 5 * SEC);

    for bar_type in bar_types {
        data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
            SubscribeBars::new(
                bar_type,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                requested,
                None,
                None,
            ),
        )));
    }

    // The second instrument stops at its first trade, the first one goes on
    let trades = vec![
        make_boundary_trade(instrument_ids[1], "0.80000", "4000", boundary_ts(-50)),
        make_boundary_trade(instrument_ids[0], "0.65000", "1000", boundary_ts(-30)),
        make_boundary_trade(instrument_ids[0], "0.65010", "2000", boundary_ts(2)),
    ];
    data_engine.request_failed(DataRequestFailed {
        request_id,
        reason: "Request timed out".to_owned(),
        response: Some(DataResponse::Trades(TradesResponse::new(
            request_id,
            client_id,
            instrument_ids.to_vec(),
            trades,
            None,
            None,
            requested,
            Some(params),
        ))),
    });
    advance_clock_and_dispatch(&clock, 50 * SEC);

    let cached = bar_types.map(|bar_type| {
        let mut series = cache.borrow().bars(&bar_type).unwrap_or_default();
        series.reverse();
        series
    });
    let expected = boundary_bars(
        instrument_ids[0],
        &[
            ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 0, 0),
            (
                "1-MINUTE-LAST-INTERNAL",
                "0.65010",
                "0.65010",
                "2000",
                60,
                60,
            ),
        ],
    );
    assert_eq!(cached, [expected, Vec::new()]);
}

#[rstest]
#[case::tick(
    &[
        "5-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
        "1-TICK-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "1-MINUTE-LAST-INTERNAL",
    ],
    &[
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
        ("1-TICK-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ]
)]
#[case::volume(
    &[
        "5-MINUTE-LAST-INTERNAL@1000-VOLUME-INTERNAL",
        "1000-VOLUME-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "1-MINUTE-LAST-INTERNAL",
    ],
    &[
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
        ("1000-VOLUME-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ]
)]
#[case::value(
    &[
        "5-MINUTE-LAST-INTERNAL@650-VALUE-INTERNAL",
        "650-VALUE-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "1-MINUTE-LAST-INTERNAL",
    ],
    &[
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
        ("650-VALUE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 300, 300),
    ]
)]
fn test_update_subscriptions_request_closes_time_source_behind_other_bars(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] bar_types: &'static [&'static str],
    #[case] cached: &'static [ExpectedBar],
    #[values(
        &[(305, LiveStep::Respond), (305, LiveStep::Subscribe(0))],
        &[
            (305, LiveStep::Respond),
            (305, LiveStep::Subscribe(0)),
            (305, LiveStep::Subscribe(1)),
            (305, LiveStep::Subscribe(2)),
        ]
    )]
    steps: &'static [(i64, LiveStep)],
) {
    let _ = stub_msgbus;
    let case = WarmupToLive {
        config: coverage_config(false),
        bar_types,
        route: Route::Client,
        requested: 305,
        end: None,
        warmup: &[("0.65000", "1000", 270)],
        steps,
        until: 305,
        cached,
        published: &[],
    };

    assert_warmup_to_live(&case, audusd_sim, client_id, venue);
}

// One source bar completes three volume bars at the five-minute close
#[rstest]
#[case::closed_going_live(305, &[("0.65000", "3000", 270)], 0)]
#[case::closed_by_later_data(335, &[("0.65000", "3000", 270), ("0.65000", "1000", 330)], 0)]
#[case::closed_behind_unsubscribed_dependent(305, &[("0.65000", "3000", 270)], 2)]
fn test_update_subscriptions_request_keeps_same_time_warmup_bars_together(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] requested: i64,
    #[case] warmup: &'static [(&'static str, &'static str, i64)],
    #[case] subscribed: usize,
) {
    let _ = stub_msgbus;
    let case = WarmupToLive {
        config: coverage_config(false),
        bar_types: &[
            "5-MINUTE-LAST-INTERNAL@1000-VOLUME-INTERNAL",
            "1000-VOLUME-LAST-INTERNAL@1-MINUTE-INTERNAL",
            "1-MINUTE-LAST-INTERNAL",
        ],
        route: Route::Client,
        requested,
        end: None,
        warmup,
        steps: vec![
            (requested, LiveStep::Respond),
            (requested, LiveStep::Subscribe(subscribed)),
        ]
        .leak(),
        until: requested,
        cached: &[
            (
                "5-MINUTE-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "3000",
                300,
                300,
            ),
            (
                "1000-VOLUME-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "1000",
                300,
                300,
            ),
            (
                "1000-VOLUME-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "1000",
                300,
                300,
            ),
            (
                "1000-VOLUME-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "1000",
                300,
                300,
            ),
            (
                "1-MINUTE-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "3000",
                300,
                300,
            ),
        ],
        published: &[],
    };

    assert_warmup_to_live(&case, audusd_sim, client_id, venue);
}

// The ten-minute bar defers only once the five-minute bar it depends on closes
#[rstest]
fn test_update_subscriptions_request_closes_every_deferred_warmup_interval(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let case = WarmupToLive {
        config: coverage_config(false),
        bar_types: &[
            "10-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
            "1-TICK-LAST-INTERNAL@5-MINUTE-INTERNAL",
            "5-MINUTE-LAST-INTERNAL@1000-VOLUME-INTERNAL",
            "1000-VOLUME-LAST-INTERNAL@1-MINUTE-INTERNAL",
            "1-MINUTE-LAST-INTERNAL",
        ],
        route: Route::Client,
        requested: 305,
        end: None,
        warmup: &[("0.65000", "1000", 270)],
        steps: &[(305, LiveStep::Respond), (305, LiveStep::Subscribe(4))],
        until: 305,
        cached: &[
            (
                "10-MINUTE-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "1000",
                300,
                300,
            ),
            (
                "1-TICK-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "1000",
                300,
                300,
            ),
            (
                "5-MINUTE-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "1000",
                300,
                300,
            ),
            (
                "1000-VOLUME-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "1000",
                300,
                300,
            ),
            (
                "1-MINUTE-LAST-INTERNAL",
                "0.65000",
                "0.65000",
                "1000",
                300,
                300,
            ),
        ],
        published: &[],
    };

    assert_warmup_to_live(&case, audusd_sim, client_id, venue);
}

#[rstest]
#[case::tick(
    &[
        "5-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
        "1-TICK-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "1-MINUTE-LAST-INTERNAL",
    ],
    &[
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 300, 300),
        ("1-TICK-LAST-INTERNAL", "0.65000", "0.65000", "1000", 240, 240),
        ("1-TICK-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 240, 240),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
    ],
    &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
        ("1-TICK-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 300, 300),
    ]
)]
// One source bar completes three volume bars at the five-minute close
#[case::volume(
    &[
        "5-MINUTE-LAST-INTERNAL@1000-VOLUME-INTERNAL",
        "1000-VOLUME-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "1-MINUTE-LAST-INTERNAL",
    ],
    &[
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 300, 300),
        ("1000-VOLUME-LAST-INTERNAL", "0.65000", "0.65000", "1000", 240, 240),
        ("1000-VOLUME-LAST-INTERNAL", "0.65020", "0.65020", "1000", 300, 300),
        ("1000-VOLUME-LAST-INTERNAL", "0.65020", "0.65020", "1000", 300, 300),
        ("1000-VOLUME-LAST-INTERNAL", "0.65020", "0.65020", "1000", 300, 300),
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", 240, 240),
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
    ],
    &[
        ("1-MINUTE-LAST-INTERNAL", "0.65020", "0.65020", "3000", 300, 300),
        ("1000-VOLUME-LAST-INTERNAL", "0.65020", "0.65020", "1000", 300, 300),
        ("1000-VOLUME-LAST-INTERNAL", "0.65020", "0.65020", "1000", 300, 300),
        ("1000-VOLUME-LAST-INTERNAL", "0.65020", "0.65020", "1000", 300, 300),
        ("5-MINUTE-LAST-INTERNAL", "0.65000", "0.65020", "4000", 300, 300),
    ]
)]
fn test_update_subscriptions_request_closes_time_source_behind_other_bars_live(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] bar_types: &'static [&'static str],
    #[case] cached: &'static [ExpectedBar],
    #[case] published: &'static [ExpectedBar],
) {
    let _ = stub_msgbus;
    let case = WarmupToLive {
        config: coverage_config(false),
        bar_types,
        route: Route::Client,
        requested: 250,
        end: None,
        warmup: &[("0.65000", "1000", 220)],
        steps: &[
            (250, LiveStep::Respond),
            (250, LiveStep::Subscribe(0)),
            (250, LiveStep::Subscribe(1)),
            (250, LiveStep::Subscribe(2)),
            (255, LiveStep::Trade("0.65020", "3000")),
            (300, LiveStep::FireFiveMinuteFirst),
        ],
        until: 300,
        cached,
        published,
    };

    assert_warmup_to_live(&case, audusd_sim, client_id, venue);
}

#[rstest]
#[case::nothing_replayed(None, true)]
#[case::middle_replayed(Some("1-TICK-LAST-INTERNAL"), false)]
#[case::source_replayed(Some("1-MINUTE-LAST-INTERNAL"), false)]
fn test_right_open_time_bar_behind_other_bars_closes_before_data(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] replayed: Option<&str>,
    #[case] closes_before_data: bool,
) {
    let _ = stub_msgbus;
    let now = UnixNanos::from(boundary_ts(5));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(now);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let config = DataEngineConfig {
        time_bars_interval_type: RightOpen,
        ..Default::default()
    };
    let mut data_engine = DataEngine::new(
        Rc::<RefCell<VirtualClock>>::clone(&clock),
        Rc::clone(&cache),
        Some(config),
    );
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

    let bar_types: Vec<BarType> = [
        "5-MINUTE-LAST-INTERNAL@1-TICK-INTERNAL",
        "1-TICK-LAST-INTERNAL@1-MINUTE-INTERNAL",
        "1-MINUTE-LAST-INTERNAL",
    ]
    .iter()
    .map(|spec| BarType::from(format!("{instrument_id}-{spec}").as_str()))
    .collect();

    for bar_type in &bar_types {
        data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
            SubscribeBars::new(
                *bar_type,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                now,
                None,
                None,
            ),
        )));
    }

    let replayed = replayed.map(|spec| BarType::from(format!("{instrument_id}-{spec}").as_str()));
    let close = UnixNanos::from(boundary_ts(300));
    let events = clock.borrow_mut().advance_time(close, true);
    let five_minute = format!("{instrument_id}-5-MINUTE-LAST-INTERNAL");
    let handler = clock
        .borrow()
        .match_handlers(events)
        .into_iter()
        .find(|handler| {
            handler.event.ts_event == close && handler.event.name.ends_with(&five_minute)
        })
        .unwrap();

    assert_eq!(
        data_engine.is_time_bar_close_before_data(&handler, |bar_type| Some(bar_type) == replayed),
        closes_before_data,
    );
}

// Runs a warmup request with `update_subscriptions` through `case` and asserts the bars
fn assert_warmup_to_live(
    case: &WarmupToLive,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
) {
    let requested = UnixNanos::from(boundary_ts(case.requested));
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(requested);
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut data_engine = DataEngine::new(
        Rc::<RefCell<VirtualClock>>::clone(&clock),
        Rc::clone(&cache),
        Some(case.config.clone()),
    );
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

    let bar_types: Vec<BarType> = case
        .bar_types
        .iter()
        .map(|spec| BarType::from(format!("{instrument_id}-{spec}").as_str()))
        .collect();
    let (handler, published) = get_typed_message_saving_handler::<Bar>(None);

    for bar_type in &bar_types {
        let topic = switchboard::get_bars_topic(bar_type.standard());
        // Records each bar before any aggregator reacts to it
        msgbus::subscribe_bars(topic.into(), handler.clone(), Some(10));
    }

    #[cfg(feature = "streaming")]
    let _catalog_dir = match case.route {
        Route::Catalog(stored) => Some(register_trade_catalog(
            &mut data_engine,
            instrument_id,
            stored,
        )),
        Route::Client | Route::Pipeline | Route::ShortPipeline | Route::PointPipeline => None,
    };

    let mut params = json!({
        "bar_types": bar_types.iter().map(ToString::to_string).collect::<Vec<_>>(),
        "update_subscriptions": true,
    });

    let duration = match case.route {
        Route::Pipeline => Some(1_000),
        Route::ShortPipeline | Route::PointPipeline => Some(100),
        _ => None,
    };

    if let Some(duration) = duration {
        params["time_range_generator"] = json!("");
        params["durations_seconds"] = json!([duration]);
        params["point_data"] = json!(matches!(case.route, Route::PointPipeline));
    }

    let params: Params = serde_json::from_value(params).unwrap();
    let request_id = UUID4::new();
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(
        RequestTrades::new(
            instrument_id,
            duration.map(|_| UnixNanos::from(boundary_ts(-200)).to_datetime_utc()),
            case.end
                .map(|secs| UnixNanos::from(boundary_ts(secs)).to_datetime_utc()),
            None,
            Some(client_id),
            request_id,
            requested,
            Some(params.clone()),
        ),
    )));

    // A pipeline waits on its latest child request
    let response_id = || {
        if matches!(case.route, Route::Client) {
            return request_id;
        }

        recorder
            .borrow()
            .iter()
            .rev()
            .find_map(|command| match command {
                DataCommand::Request(RequestCommand::Trades(child)) => Some(child.request_id),
                _ => None,
            })
            .unwrap()
    };
    let advance = |secs: i64| {
        let now = clock.borrow().timestamp_ns().as_u64();
        advance_clock_and_dispatch(&clock, boundary_ts(secs) - now);
    };
    // The command carries no time, the engine dates the subscription by its own clock
    let subscribe = |data_engine: &mut DataEngine, bar_type: BarType| {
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
    };

    for (at, step) in case.steps {
        if !matches!(step, LiveStep::FireFiveMinuteFirst) {
            advance(*at);
        }

        let now = UnixNanos::from(boundary_ts(*at));
        let respond = |warmup: &[(&str, &str, i64)]| {
            let trades: Vec<TradeTick> = warmup
                .iter()
                .map(|(price, size, secs)| {
                    make_boundary_trade(instrument_id, price, size, boundary_ts(*secs))
                })
                .collect();
            DataResponse::Trades(TradesResponse::new(
                response_id(),
                client_id,
                instrument_id,
                trades,
                None,
                None,
                now,
                Some(params.clone()),
            ))
        };

        match *step {
            LiveStep::FireFiveMinuteFirst => {
                let events = clock.borrow_mut().advance_time(now, true);
                let mut handlers = clock.borrow().match_handlers(events);
                handlers.sort_by_key(|handler| !handler.event.name.contains("-5-MINUTE-"));

                for handler in handlers {
                    handler.run();
                }
            }
            LiveStep::Respond => data_engine.response(respond(case.warmup)),
            LiveStep::RespondPartial => {
                let partial = DataResponseEnvelope::new(respond(case.warmup), false, None);
                data_engine.response_envelope(partial);
            }
            LiveStep::RespondEmpty => data_engine.response(respond(&[])),
            LiveStep::Fail => data_engine.request_failed(DataRequestFailed {
                request_id: response_id(),
                reason: "Request timed out".to_owned(),
                response: Some(respond(case.warmup)),
            }),
            LiveStep::Subscribe(index) => subscribe(&mut data_engine, bar_types[index]),
            LiveStep::SubscribeUnrequested => subscribe(
                &mut data_engine,
                BarType::from(format!("{instrument_id}-1-MINUTE-BID-INTERNAL").as_str()),
            ),
            LiveStep::Unsubscribe(index) => {
                // The engine keeps an aggregator while its topic has other subscribers
                let topic = switchboard::get_bars_topic(bar_types[index].standard());
                msgbus::unsubscribe_bars(topic.into(), &handler);
                data_engine.execute(DataCommand::Unsubscribe(UnsubscribeCommand::Bars(
                    UnsubscribeBars::new(
                        bar_types[index],
                        Some(client_id),
                        Some(venue),
                        UUID4::new(),
                        now,
                        None,
                        None,
                    ),
                )));
                msgbus::subscribe_bars(topic.into(), handler.clone(), Some(10));
            }
            LiveStep::Stop => data_engine.stop(),
            LiveStep::Start => data_engine.start(),
            LiveStep::Trade(price, size) => {
                data_engine.process_data(Data::Trade(make_boundary_trade(
                    instrument_id,
                    price,
                    size,
                    now.as_u64(),
                )));
            }
        }
    }
    advance(case.until);

    let cached: Vec<Bar> = bar_types
        .iter()
        .flat_map(|bar_type| {
            let cache = cache.borrow();
            let mut series = cache.bars(&bar_type.standard()).unwrap_or_default();
            series.reverse();
            series
        })
        .collect();

    assert_eq!(cached, boundary_bars(instrument_id, case.cached));
    assert_eq!(
        published.get_messages(),
        boundary_bars(instrument_id, case.published)
    );
}

#[cfg(feature = "streaming")]
fn register_trade_catalog(
    data_engine: &mut DataEngine,
    instrument_id: InstrumentId,
    stored: &[(&str, &str, i64)],
) -> CatalogTempDir {
    let catalog_dir = CatalogTempDir::new("warmup-to-live");
    let catalog = ParquetDataCatalog::builder()
        .uri(catalog_dir.path())
        .build()
        .unwrap();
    let trades: Vec<TradeTick> = stored
        .iter()
        .map(|(price, size, secs)| {
            make_boundary_trade(instrument_id, price, size, boundary_ts(*secs))
        })
        .collect();

    // The file covers all time up to its last trade, so the client serves what follows
    if let Some(last) = trades.last() {
        catalog
            .write_to_parquet(
                &trades,
                Some(UnixNanos::default()),
                Some(last.ts_init),
                None,
            )
            .unwrap();
    }

    data_engine.register_catalog(Box::new(catalog), None);
    catalog_dir
}

#[rstest]
#[case::merges_into_next_bar(
    false,
    &[
        ("1-MINUTE-LAST-INTERNAL", "0.65000", "0.65000", "1000", -60, -60),
        ("1-MINUTE-LAST-INTERNAL", "0.65010", "0.65020", "5000", 60, 60),
        ("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120),
    ],
)]
#[case::skips_partial_interval_again(
    true,
    &[("1-MINUTE-LAST-INTERNAL", "0.65030", "0.65030", "4000", 120, 120)],
)]
fn test_engine_start_keeps_interval_left_open_by_stop(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] skip_first_non_full_bar: bool,
    #[case] expected: &[ExpectedBar],
) {
    let _ = stub_msgbus;
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock
        .borrow_mut()
        .set_time(UnixNanos::from(boundary_ts(-100)));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let config = DataEngineConfig {
        time_bars_build_with_no_updates: false,
        time_bars_skip_first_non_full_bar: skip_first_non_full_bar,
        ..Default::default()
    };
    let mut data_engine = DataEngine::new(
        Rc::<RefCell<VirtualClock>>::clone(&clock),
        Rc::clone(&cache),
        Some(config),
    );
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
    let (handler, published) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler, None);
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

    let trade = |data_engine: &mut DataEngine, price: &str, size: &str, secs: i64| {
        let ts = boundary_ts(secs);
        let now = clock.borrow().timestamp_ns().as_u64();
        advance_clock_and_dispatch(&clock, ts - now);
        data_engine.process_data(Data::Trade(make_boundary_trade(
            instrument_id,
            price,
            size,
            ts,
        )));
    };
    trade(&mut data_engine, "0.65000", "1000", -90);
    trade(&mut data_engine, "0.65010", "2000", -30);

    data_engine.stop();
    clock.borrow_mut().set_time(UnixNanos::from(boundary_ts(5)));
    let published_before_start = published.get_messages();
    data_engine.start();
    let published_at_start = published.get_messages();

    trade(&mut data_engine, "0.65020", "3000", 10);
    trade(&mut data_engine, "0.65030", "4000", 70);
    advance_clock_and_dispatch(&clock, 50 * SEC);

    let expected = boundary_bars(instrument_id, expected);
    assert_eq!(published_at_start, published_before_start);
    assert_eq!(published.get_messages(), expected);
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
