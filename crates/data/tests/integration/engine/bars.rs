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

use ahash::AHashSet;
use indexmap::IndexMap;
use jiff::Timestamp;
use nautilus_common::timer::TimeEventCallback;
use nautilus_data::engine::bar::BarAggregationSnapshot;
use nautilus_model::enums::BarIntervalType;

use super::*;

const ORIGIN_OFFSET_ERROR: &str =
    "`origin_offset` parameter must be a signed 64-bit integer number of nanoseconds";

#[rstest]
#[case(PriceType::Mark, BarIntervalType::LeftOpen, ("104.00000", "105.00000"))]
#[case(PriceType::Index, BarIntervalType::RightOpen, ("102.00000", "104.00000"))]
fn test_reference_price_time_bars(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
    #[case] source: PriceType,
    #[case] interval: BarIntervalType,
    #[case] expected_boundary: (&str, &str),
) {
    let _ = stub_msgbus;
    let id = audusd_sim.id;
    let size_precision = audusd_sim.size_precision();
    let clock = clock();
    let cache = cache();
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(DataEngineConfig {
            time_bars_interval_type: interval,
            time_bars_build_with_no_updates: false,
            ..DataEngineConfig::default()
        }),
    );

    let recorder = Rc::default();
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );
    let second = NANOSECONDS_IN_SECOND;
    let start = 10 * second;
    let close = start + second;
    clock.borrow_mut().set_time((start + 1).into());
    let fast = BarType::from(format!("{id}-1-SECOND-{source}-INTERNAL").as_str());
    let slow = BarType::from(format!("{id}-1-MINUTE-{source}-INTERNAL").as_str());
    for bar_type in [fast, slow] {
        engine
            .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
                bar_type,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                (start + 1).into(),
                None,
                None,
            )))
            .unwrap();
    }

    match (source, recorder.borrow().as_slice()) {
        (PriceType::Mark, [DataCommand::Subscribe(SubscribeCommand::MarkPrices(cmd))]) => {
            assert_eq!(cmd.instrument_ids, vec![id]);
        }
        (PriceType::Index, [DataCommand::Subscribe(SubscribeCommand::IndexPrices(cmd))]) => {
            assert_eq!(cmd.instrument_ids, vec![id]);
        }
        (_, commands) => panic!("Unexpected reference price subscriptions: {commands:?}"),
    }

    for (ts, raw) in [
        (start + 1, "100.00000"),
        (start + 2, "98.00000"),
        (start + 3, "107.00000"),
        (close - 1, "102.00000"),
        (close, "104.00000"),
        (close + 1, "105.00000"),
    ] {
        let value = Price::from(raw);
        let ts_init = UnixNanos::from(ts);
        let ts_event = UnixNanos::from(ts - 1);
        let update = if source == PriceType::Mark {
            Data::MarkPrice(MarkPriceUpdate::new(id, value, ts_event, ts_init))
        } else {
            Data::IndexPrice(IndexPriceUpdate::new(id, value, ts_event, ts_init))
        };

        engine.process_data(update);
    }

    advance_clock_and_dispatch(&clock, 2 * second - 1);

    let (first_close, next_open) = expected_boundary;

    let expected = [
        Bar::new(
            fast,
            Price::from("100.00000"),
            Price::from("107.00000"),
            Price::from("98.00000"),
            Price::from(first_close),
            Quantity::zero(size_precision),
            close.into(),
            close.into(),
        ),
        Bar::new(
            fast,
            Price::from(next_open),
            Price::from("105.00000"),
            Price::from(next_open),
            Price::from("105.00000"),
            Quantity::zero(size_precision),
            (close + second).into(),
            (close + second).into(),
        ),
    ];

    assert_eq!(
        cache.borrow().bars(&fast),
        Some(vec![expected[1], expected[0]])
    );
    assert_eq!(
        cache.borrow().price(&id, source),
        Some(Price::from("105.00000"))
    );

    for (bar_type, remaining) in [(fast, 1), (slow, 2)] {
        engine.execute(DataCommand::Unsubscribe(UnsubscribeCommand::Bars(
            UnsubscribeBars::new(
                bar_type,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                (close + second).into(),
                None,
                None,
            ),
        )));
        assert_eq!(recorder.borrow().len(), remaining);
    }

    match (source, &recorder.borrow()[1]) {
        (PriceType::Mark, DataCommand::Unsubscribe(UnsubscribeCommand::MarkPrices(cmd))) => {
            assert_eq!(cmd.instrument_ids, vec![id]);
        }
        (PriceType::Index, DataCommand::Unsubscribe(UnsubscribeCommand::IndexPrices(cmd))) => {
            assert_eq!(cmd.instrument_ids, vec![id]);
        }
        (_, command) => panic!("Unexpected reference price unsubscribe: {command:?}"),
    }

    assert_eq!(engine.bar_aggregation_snapshots(id).count(), 0);
}

#[rstest]
#[case("MARK")]
#[case("INDEX")]
fn test_reference_price_rejects_quantity_based_bars(
    data_engine: Rc<RefCell<DataEngine>>,
    #[case] source: &str,
    #[values("VOLUME", "VALUE")] aggregation: &str,
) {
    let id = InstrumentId::from("AUD/USD.SIM");
    let target = BarType::from(format!("{id}-1000-{aggregation}-{source}-INTERNAL").as_str());
    let mut engine = data_engine.borrow_mut();

    let command = SubscribeBars::new(
        target,
        None,
        Some(id.venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let e = engine
        .execute_subscribe(SubscribeCommand::Bars(command))
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        format!("Cannot aggregate {target}: MARK and INDEX require time aggregation"),
    );
    assert_eq!(engine.bar_aggregation_snapshots(id).count(), 0);
}

#[rstest]
#[case(BarIntervalType::LeftOpen, "101.00000")]
#[case(BarIntervalType::RightOpen, "99.00000")]
fn test_index_bar_warmup_replays_held_updates_after_source_bars(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
    #[case] interval: BarIntervalType,
    #[case] expected_open: &str,
) {
    let _ = stub_msgbus;
    let id = audusd_sim.id;
    let volume = Quantity::zero(audusd_sim.size_precision());
    let clock = clock();
    let cache = cache();
    let opened = 10 * NANOSECONDS_IN_SECOND;
    let closed = opened + NANOSECONDS_IN_SECOND;
    clock.borrow_mut().set_time((opened + 1).into());
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(DataEngineConfig {
            time_bars_interval_type: interval,
            time_bars_build_with_no_updates: false,
            ..DataEngineConfig::default()
        }),
    );

    let recorder = Rc::default();
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );
    let composite =
        BarType::from(format!("{id}-1-SECOND-INDEX-INTERNAL@1-SECOND-EXTERNAL").as_str());
    let target = composite.standard();
    let source = composite.composite();
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [composite.to_string()],
        "update_subscriptions": true,
    }))
    .unwrap();
    engine
        .execute_request(RequestCommand::Bars(RequestBars::new(
            source,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            (opened + 1).into(),
            Some(params),
        )))
        .unwrap();
    engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            target,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            (opened + 1).into(),
            None,
            None,
        )))
        .unwrap();

    let (handler, bars) = get_typed_message_saving_handler::<Bar>(None);
    msgbus::subscribe_bars(switchboard::get_bars_topic(target).into(), handler, None);

    engine.process_data(Data::IndexPrice(IndexPriceUpdate::new(
        id,
        Price::from("99.00000"),
        opened.into(),
        opened.into(),
    )));

    let buffered = IndexPriceUpdate::new(
        id,
        Price::from("101.00000"),
        (opened + 5).into(),
        (opened + 5).into(),
    );

    engine.process_data(Data::IndexPrice(buffered));
    assert_eq!(cache.borrow().bar(&target), None);

    let price = Price::from("100.00000");

    let historical = Bar::new(
        source,
        price,
        price,
        price,
        price,
        volume,
        opened.into(),
        opened.into(),
    );

    engine.response(DataResponse::Bars(BarsResponse::new(
        request_id,
        client_id,
        source,
        vec![historical],
        None,
        None,
        (opened + 7).into(),
        None,
    )));
    assert!(bars.get_messages().is_empty());
    assert_eq!(cache.borrow().index_price(&id), Some(&buffered));

    let live = IndexPriceUpdate::new(
        id,
        Price::from("103.00000"),
        (opened + 9).into(),
        (opened + 9).into(),
    );

    engine.process_data(Data::IndexPrice(live));
    advance_clock_and_dispatch(&clock, NANOSECONDS_IN_SECOND - 1);

    let expected_open = Price::from(expected_open);

    let expected = Bar::new(
        target,
        expected_open,
        live.value,
        expected_open,
        live.value,
        volume,
        closed.into(),
        closed.into(),
    );

    assert_eq!(bars.get_messages(), vec![expected]);
    assert_eq!(
        cache.borrow().bars(&target),
        Some(vec![
            expected,
            Bar {
                bar_type: target,
                ..historical
            }
        ]),
    );
}

#[rstest]
#[case("BID", "75.50", None)]
#[case("LAST", "77.50", None)]
#[case("BID", "75.50", Some("76.125"))]
#[case("LAST", "77.50", Some("78.375"))]
fn test_internal_synthetic_tick_bar(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    #[case] source: &str,
    #[case] open: &str,
    #[case] close: Option<&str>,
) {
    let _ = stub_msgbus;
    let cache = cache();
    let mut engine = DataEngine::new(clock(), Rc::clone(&cache), None);
    let (synthetic, a, b) = synthetic_index();
    let id = synthetic.id;
    cache.borrow_mut().add_synthetic(synthetic).unwrap();

    let step = if close.is_some() { 2 } else { 1 };
    let bar_type = BarType::from(format!("{id}-{step}-TICK-{source}-INTERNAL").as_str());

    let command = SubscribeBars::new(
        bar_type,
        None,
        Some(Venue::synthetic()),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    engine
        .execute_subscribe(SubscribeCommand::Bars(command))
        .unwrap();

    engine.process_data(Data::Quote(quote_tick(a, "100", "102", 1)));
    engine.process_data(Data::Quote(quote_tick(b, "51", "55", 2)));
    engine.process_data(Data::Trade(trade_tick(a, "101", "A", 3)));
    engine.process_data(Data::Trade(trade_tick(b, "54", "B", 4)));

    if close.is_some() {
        let updated = SyntheticInstrument::builder()
            .symbol(id.symbol)
            .price_precision(3)
            .components(vec![a, b])
            .formula(&format!("({a} + {b}) / 2"))
            .ts_event(5.into())
            .ts_init(5.into())
            .build()
            .unwrap();
        cache.borrow_mut().add_synthetic(updated).unwrap();
        engine.process_data(Data::Quote(quote_tick(a, "101.25", "103.00", 6)));
        engine.process_data(Data::Trade(trade_tick(a, "102.75", "C", 7)));
    }

    let bar = cache.borrow().bar(&bar_type).copied().unwrap();
    let open = Price::from(open);
    let close = close.map_or(open, Price::from);
    let prices = [bar.open, bar.high, bar.low, bar.close];
    assert_eq!(prices, [open, close, open, close]);
    assert_eq!(prices.map(|p| p.precision), [close.precision; 4]);
    assert_eq!(bar.volume, Quantity::from(step));
    assert_eq!(bar.volume.precision, 0);
}

#[rstest]
fn test_synthetic_composite_rejects_external_source(stub_msgbus: Rc<RefCell<MessageBus>>) {
    let _ = stub_msgbus;
    let cache = cache();
    let mut engine = DataEngine::new(clock(), Rc::clone(&cache), None);
    let (synthetic, _, _) = synthetic_index();
    let id = synthetic.id;
    cache.borrow_mut().add_synthetic(synthetic).unwrap();
    let bar_type = BarType::from(format!("{id}-5-MINUTE-BID-INTERNAL@1-MINUTE-EXTERNAL").as_str());

    let command = SubscribeBars::new(
        bar_type,
        None,
        Some(Venue::synthetic()),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    let result = engine.execute_subscribe(SubscribeCommand::Bars(command));

    assert_eq!(engine.bar_aggregation_snapshots(id).count(), 0);
    assert_eq!(
        msgbus::exact_subscriber_count_bars(switchboard::get_bars_topic(bar_type.composite())),
        0,
    );
    assert_eq!(
        result.unwrap_err().to_string(),
        "Cannot subscribe for externally aggregated synthetic instrument bar data"
    );
}

#[rstest]
#[case::left_timer_first(BarIntervalType::LeftOpen, true, [("100.00000", 1), ("105.00000", 1)])]
#[case::left_tick_first(BarIntervalType::LeftOpen, false, [("104.00000", 2), ("105.00000", 1)])]
#[case::right_timer_first(BarIntervalType::RightOpen, true, [("100.00000", 1), ("104.00000", 2)])]
#[case::right_tick_first(BarIntervalType::RightOpen, false, [("100.00000", 1), ("104.00000", 2)])]
fn test_time_bar_subscription_routes_boundary_ticks(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
    venue: Venue,
    #[case] interval: BarIntervalType,
    #[case] timer_first: bool,
    #[case] bar_fields: [(&str, u64); 2],
) {
    let _ = stub_msgbus;
    let instrument_id = audusd_sim.id;
    let start_ns = 10 * NANOSECONDS_IN_SECOND;
    let close_ns = start_ns + NANOSECONDS_IN_SECOND;
    let next_close_ns = close_ns + NANOSECONDS_IN_SECOND;
    let clock = clock();
    clock.borrow_mut().set_time((start_ns + 1).into());
    let cache = cache();
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let config = DataEngineConfig {
        time_bars_interval_type: interval,
        time_bars_build_with_no_updates: false,
        ..DataEngineConfig::default()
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
    let bar_type = BarType::from(format!("{instrument_id}-1-SECOND-LAST-INTERNAL").as_str());

    let command = SubscribeBars::new(
        bar_type,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        (start_ns + 1).into(),
        None,
        None,
    );

    engine
        .execute_subscribe(SubscribeCommand::Bars(command))
        .unwrap();

    let (handler, bars) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler, None);
    let (handler, trades) = get_typed_message_saving_handler::<TradeTick>(None);
    let topic = switchboard::get_trades_topic(instrument_id);
    msgbus::subscribe_trades(topic.into(), handler, None);

    let first = make_trade(instrument_id, "100.00000", 1, "first", start_ns + 1);
    let late = make_trade(instrument_id, "999.00000", 1, "late", close_ns - 1);
    let boundary = make_trade(instrument_id, "104.00000", 1, "boundary", close_ns);
    let next = make_trade(instrument_id, "105.00000", 1, "next", close_ns + 1);
    engine.process_data(Data::Trade(first));
    let events = clock.borrow_mut().advance_time(close_ns.into(), true);
    let [timer]: [_; 1] = clock.borrow().match_handlers(events).try_into().unwrap();
    if timer_first {
        timer.clone().run();
        engine.process_data(Data::Trade(late));
    }

    engine.process_data(Data::Trade(boundary));
    clock.borrow_mut().set_time((close_ns + 1).into());
    engine.process_data(Data::Trade(next));

    if !timer_first {
        timer.run();
    }

    advance_clock_and_dispatch(&clock, NANOSECONDS_IN_SECOND - 1);

    let [(first_close_px, first_volume), (next_open_px, next_volume)] = bar_fields;
    let first_px = Price::from("100.00000");
    let first_close_px = Price::from(first_close_px);
    let next_open_px = Price::from(next_open_px);
    let next_px = Price::from("105.00000");

    let expected = [
        Bar::new(
            bar_type,
            first_px,
            first_close_px,
            first_px,
            first_close_px,
            Quantity::from(first_volume),
            close_ns.into(),
            close_ns.into(),
        ),
        Bar::new(
            bar_type,
            next_open_px,
            next_px,
            next_open_px,
            next_px,
            Quantity::from(next_volume),
            next_close_ns.into(),
            next_close_ns.into(),
        ),
    ];

    let expected_trades = if timer_first {
        vec![first, late, boundary, next]
    } else {
        vec![first, boundary, next]
    };

    assert_eq!(bars.get_messages(), expected);
    assert_eq!(trades.get_messages(), expected_trades);
}

#[rstest]
#[case::five_to_fifteen(&["5-MINUTE-LAST-INTERNAL", "15-MINUTE-LAST-INTERNAL@5-MINUTE-INTERNAL"], 300, 3)]
#[case::minute_to_hour(&["1-MINUTE-LAST-INTERNAL", "1-HOUR-LAST-INTERNAL@1-MINUTE-INTERNAL"], 60, 60)]
#[case::minute_to_five(&["1-MINUTE-LAST-INTERNAL", "5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL"], 60, 5)]
#[case::three_levels(&["1-MINUTE-LAST-INTERNAL", "5-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL", "15-MINUTE-LAST-INTERNAL@5-MINUTE-INTERNAL"], 60, 15)]
#[case::three_levels_pull(&["5-MINUTE-LAST-INTERNAL", "15-MINUTE-LAST-INTERNAL@5-MINUTE-INTERNAL", "1-HOUR-LAST-INTERNAL@15-MINUTE-INTERNAL"], 300, 12)]
fn test_composite_time_bars_include_closing_source_bar(
    #[case] chain: &[&str],
    #[case] source_seconds: u64,
    #[case] count: u64,
    #[values(false, true)] composite_first: bool,
    #[values(BarIntervalType::LeftOpen, BarIntervalType::RightOpen)] interval: BarIntervalType,
    #[values(true, false)] timestamp_on_close: bool,
    #[values(false, true)] batch_trades: bool,
) {
    let _ = stub_msgbus();
    let audusd_sim = audusd_sim();
    let clock = clock();
    let cache = cache();
    let client_id = client_id();
    let venue = venue();
    let start_ns = 3_600 * NANOSECONDS_IN_SECOND;
    clock.borrow_mut().set_time(UnixNanos::from(start_ns + 1));
    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let config = DataEngineConfig {
        time_bars_interval_type: interval,
        time_bars_timestamp_on_close: timestamp_on_close,
        ..DataEngineConfig::default()
    };

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(config),
    );
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );
    let mut bar_types: Vec<_> = chain
        .iter()
        .map(|suffix| BarType::from(format!("{instrument_id}-{suffix}").as_str()))
        .collect();
    let source_type = bar_types[0];
    let target_type = *bar_types.last().unwrap();
    if composite_first {
        bar_types.reverse();
    }

    for bar_type in bar_types {
        engine
            .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
                bar_type,
                Some(client_id),
                Some(venue),
                UUID4::new(),
                UnixNanos::from(start_ns + 1),
                None,
                None,
            )))
            .unwrap();
    }

    let (handler, saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(target_type.standard());
    msgbus::subscribe_bars(topic.into(), handler, None);
    let (handler, source_saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(source_type);
    msgbus::subscribe_bars(topic.into(), handler, None);
    let engine = Rc::new(RefCell::new(engine));

    for i in 0..2 * count {
        let ts = start_ns + (i * source_seconds + 1) * NANOSECONDS_IN_SECOND;
        let trade = make_trade(
            instrument_id,
            &format!("{}.00000", i + 1),
            1,
            &i.to_string(),
            ts,
        );

        if batch_trades {
            let engine = Rc::clone(&engine);
            let callback = TimeEventCallback::RustLocal(Rc::new(move |_| {
                engine.borrow_mut().process_data(Data::Trade(trade));
            }));

            clock
                .borrow_mut()
                .set_time_alert_ns(&format!("TRADE_{i}"), ts.into(), Some(callback), None)
                .unwrap();
        } else {
            let advance_ns = ts - clock.borrow().timestamp_ns().as_u64();
            advance_clock_and_dispatch(&clock, advance_ns);
            engine.borrow_mut().process_data(Data::Trade(trade));
        }
    }

    let end_ns = start_ns + 2 * count * source_seconds * NANOSECONDS_IN_SECOND;
    let advance_ns = end_ns - clock.borrow().timestamp_ns().as_u64();
    advance_clock_and_dispatch(&clock, advance_ns);

    advance_clock_and_dispatch(&clock, 2 * count * source_seconds * NANOSECONDS_IN_SECOND);

    let expected: Vec<_> = (0..4)
        .map(|i| {
            let (open, close, volume) = if i < 2 {
                (
                    Price::from(format!("{}.00000", i * count + 1).as_str()),
                    Price::from(format!("{}.00000", (i + 1) * count).as_str()),
                    Quantity::from(count),
                )
            } else {
                let close = Price::from(format!("{}.00000", 2 * count).as_str());
                (close, close, Quantity::from(0))
            };

            let open_ns = start_ns + i * count * source_seconds * NANOSECONDS_IN_SECOND;
            let close_ns = start_ns + (i + 1) * count * source_seconds * NANOSECONDS_IN_SECOND;
            let ts_event = if timestamp_on_close {
                close_ns
            } else {
                open_ns
            };

            Bar::new(
                target_type.standard(),
                open,
                close,
                open,
                close,
                volume,
                UnixNanos::from(ts_event),
                UnixNanos::from(close_ns),
            )
        })
        .collect();

    assert_eq!(saver.get_messages(), expected);
    assert_eq!(source_saver.get_messages().len(), (4 * count) as usize);
    assert_eq!(
        cache.borrow().bars(&target_type.standard()).unwrap(),
        expected.iter().rev().copied().collect::<Vec<_>>(),
    );
}

#[rstest]
#[case::ts_event_regression(2_000, 2_000, 1_000, 1_000, false)]
#[case::ts_init_only_regression(2_000, 2_000, 2_000, 1_000, false)]
#[case::strictly_forward(1_000, 1_000, 2_000, 2_000, true)]
fn test_validate_data_sequence_drops_out_of_order_bar(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    #[case] first_ts_event: u64,
    #[case] first_ts_init: u64,
    #[case] second_ts_event: u64,
    #[case] second_ts_init: u64,
    #[case] expect_overwrite: bool,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let config = DataEngineConfig {
        validate_data_sequence: true,
        ..DataEngineConfig::default()
    };

    let mut data_engine = DataEngine::new(clock, Rc::clone(&cache), Some(config));

    let bar_template = Bar::default();
    let bar_type = bar_template.bar_type;

    let make_bar = |ts_event: u64, ts_init: u64| {
        Bar::new(
            bar_type,
            bar_template.open,
            bar_template.high,
            bar_template.low,
            bar_template.close,
            bar_template.volume,
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_init),
        )
    };

    let first = make_bar(first_ts_event, first_ts_init);
    let second = make_bar(second_ts_event, second_ts_init);

    data_engine.process_data(Data::Bar(first));
    data_engine.process_data(Data::Bar(second));

    let stored = cache.borrow().bar(&bar_type).copied();

    let expected = if expect_overwrite { second } else { first };
    assert_eq!(stored, Some(expected));
}

#[rstest]
fn test_aggregator_emitted_bar_drops_out_of_sequence(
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

    let config = DataEngineConfig {
        validate_data_sequence: true,
        ..DataEngineConfig::default()
    };

    let mut data_engine = DataEngine::new(Rc::clone(&clock), Rc::clone(&cache), Some(config));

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

    let sub = DataCommand::Subscribe(SubscribeCommand::Bars(SubscribeBars::new(
        bar_type,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )));
    data_engine.execute(sub);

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

    // First trade emits a bar at ts=2_000
    data_engine.process_data(Data::Trade(make_trade(2_000, "t1")));
    let first_bar = cache
        .borrow()
        .bar(&bar_type)
        .copied()
        .expect("first bar must be cached");
    assert_eq!(first_bar.ts_event, UnixNanos::from(2_000));

    // Earlier ts_event: aggregator would emit a regressed bar
    data_engine.process_data(Data::Trade(make_trade(1_000, "t2")));

    let cached = cache
        .borrow()
        .bar(&bar_type)
        .copied()
        .expect("cache should still hold the first bar");
    assert_eq!(
        cached.ts_event, first_bar.ts_event,
        "out-of-order aggregator-emitted bar must not overwrite the cached bar",
    );
}

#[rstest]
#[case::validation_disabled(false)]
#[case::validation_enabled(true)]
fn test_request_scoped_bar_aggregator_older_history_inserted_before_newer_live_bar(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] validate_sequence: bool,
) {
    let _ = stub_msgbus;
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache: Rc<RefCell<Cache>> = Rc::new(RefCell::new(Cache::default()));

    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let config = DataEngineConfig {
        validate_data_sequence: validate_sequence,
        ..DataEngineConfig::default()
    };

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

    // a live bar is cached before the requested history
    data_engine.process_data(Data::Trade(make_trade(2_000, "live-1")));
    assert_eq!(
        cache.borrow().bar(&bar_type).map(|bar| bar.ts_event),
        Some(UnixNanos::from(2_000)),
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
    data_engine.execute(DataCommand::Request(RequestCommand::Trades(request)));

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

    // the older requested aggregate is cached behind the newer live bar
    let stamps: Vec<_> = cache
        .borrow()
        .bars(&bar_type)
        .map_or_default(|bars| bars.iter().map(|bar| bar.ts_event).collect());
    assert_eq!(stamps, vec![UnixNanos::from(2_000), UnixNanos::from(1_000)]);

    // the live path continues to extend the series
    data_engine.process_data(Data::Trade(make_trade(3_000, "live-2")));

    let stamps: Vec<_> = cache
        .borrow()
        .bars(&bar_type)
        .map_or_default(|bars| bars.iter().map(|bar| bar.ts_event).collect());
    assert_eq!(
        stamps,
        vec![
            UnixNanos::from(3_000),
            UnixNanos::from(2_000),
            UnixNanos::from(1_000),
        ],
    );
}

#[rstest]
#[case("BID", DataEngine::subscribed_synthetic_quotes)]
#[case("LAST", DataEngine::subscribed_synthetic_trades)]
fn test_shared_synthetic_bars_release_source_after_final_subscriber(
    stub_msgbus: Rc<RefCell<MessageBus>>,
    #[case] source: &str,
    #[case] subscribed: fn(&DataEngine) -> Vec<InstrumentId>,
) {
    let _ = stub_msgbus;
    let cache = cache();
    let mut engine = DataEngine::new(clock(), Rc::clone(&cache), None);
    let (synthetic, _, _) = synthetic_index();
    let id = synthetic.id;
    cache.borrow_mut().add_synthetic(synthetic).unwrap();
    let bar_type = BarType::from(format!("{id}-1-TICK-{source}-INTERNAL").as_str());
    let topic = switchboard::get_bars_topic(bar_type);

    let mut subscribe = |name| {
        let handler = TypedHandler::from_with_id(name, |_: &Bar| {});
        msgbus::subscribe_bars(topic.into(), handler.clone(), None);
        let command = SubscribeCommand::Bars(SubscribeBars::new(
            bar_type,
            None,
            Some(Venue::synthetic()),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ));
        engine.execute_subscribe(command.clone()).unwrap();
        (handler, command)
    };

    let (first, first_cmd) = subscribe("first");
    let (second, second_cmd) = subscribe("second");

    msgbus::unsubscribe_bars(topic.into(), &first);
    let release = first_cmd.into_unsubscribe(UUID4::new(), 1.into(), None);
    engine.execute_unsubscribe(&release).unwrap();
    assert_eq!(engine.subscribed_bars(), vec![bar_type]);
    assert_eq!(subscribed(&engine), vec![id]);

    msgbus::unsubscribe_bars(topic.into(), &second);
    let release = second_cmd.into_unsubscribe(UUID4::new(), 2.into(), None);
    engine.execute_unsubscribe(&release).unwrap();
    assert!(engine.subscribed_bars().is_empty());
    assert!(subscribed(&engine).is_empty());
}

#[rstest]
fn test_shared_internal_bars_retry_failed_source(
    audusd_sim: CurrencyPair,
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut data_engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_failing_subscribe_client(
        clock,
        cache,
        client_id,
        venue,
        &recorder,
        MockSubscribeFailure::Trades,
        &mut data_engine,
    );
    data_engine.process(&InstrumentAny::CurrencyPair(audusd_sim.clone()) as &dyn Any);
    let bar_type = BarType::from("AUD/USD.SIM-1-MINUTE-LAST-INTERNAL");
    let first_command_id = UUID4::new();

    let subscribe = |command_id| {
        DataCommand::Subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            bar_type,
            Some(client_id),
            Some(venue),
            command_id,
            UnixNanos::from(1),
            None,
            None,
        )))
    };

    data_engine.execute(subscribe(first_command_id));
    assert!(recorder.borrow().is_empty());

    data_engine.execute(subscribe(UUID4::new()));

    let recorded = recorder.borrow();
    assert_eq!(recorded.len(), 1);

    let DataCommand::Subscribe(SubscribeCommand::Trades(command)) = &recorded[0] else {
        panic!("expected a trade source subscription");
    };

    assert_eq!(command.single_instrument_id().unwrap(), audusd_sim.id);
    assert_eq!(command.client_id, Some(client_id));
    assert_eq!(command.venue, Some(venue));
    assert_eq!(command.ts_init, UnixNanos::from(1));
    assert_eq!(command.correlation_id, Some(first_command_id));
    #[cfg(feature = "streaming")]
    let expected_params = Some(client_subscription_params(Params::empty()));
    #[cfg(not(feature = "streaming"))]
    let expected_params = None;
    assert_eq!(command.params, expected_params);
}

#[rstest]
#[case::two_levels(&[
    "AUD/USD.SIM-5-MINUTE-BID-INTERNAL@1-MINUTE-EXTERNAL",
    "AUD/USD.SIM-15-MINUTE-BID-INTERNAL@5-MINUTE-INTERNAL",
])]
#[case::three_levels(&[
    "AUD/USD.SIM-5-MINUTE-BID-INTERNAL@1-MINUTE-EXTERNAL",
    "AUD/USD.SIM-15-MINUTE-BID-INTERNAL@5-MINUTE-INTERNAL",
    "AUD/USD.SIM-1-HOUR-BID-INTERNAL@15-MINUTE-INTERNAL",
])]
fn test_unsubscribe_chained_composite_bars_releases_retained_source(
    audusd_sim: CurrencyPair,
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
    #[case] chain: &[&str],
) {
    // Releasing the top of the chain must walk down to the 5-minute source and free its
    // external 1-minute feed, not the quote feed another owner holds.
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

    let instrument_id = audusd_sim.id;
    let inst_any = InstrumentAny::CurrencyPair(audusd_sim);
    data_engine.process(&inst_any as &dyn Any);

    data_engine.execute(DataCommand::Subscribe(SubscribeCommand::Quotes(
        SubscribeQuotes::new(
            instrument_id,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
        ),
    )));

    let bar_types: Vec<BarType> = chain
        .iter()
        .map(|bar_type| BarType::from(*bar_type))
        .collect();

    for bar_type in bar_types.iter().copied() {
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
    }

    recorder.borrow_mut().clear();

    // Each lower release defers while the next aggregator up the chain still consumes its topic
    for bar_type in bar_types.iter().copied() {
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
    }

    let recorded = recorder.borrow();
    assert_eq!(recorded.len(), 1);

    let DataCommand::Unsubscribe(UnsubscribeCommand::Bars(command)) = &recorded[0] else {
        panic!(
            "expected external source bars unsubscribe, was {:?}",
            recorded[0]
        );
    };

    assert_eq!(
        command.single_bar_type().unwrap(),
        BarType::from("AUD/USD.SIM-1-MINUTE-BID-EXTERNAL")
    );
    assert_eq!(command.client_id, Some(client_id));
    assert_eq!(data_engine.subscribed_quotes(), vec![instrument_id]);
    assert!(data_engine.subscribed_bars().is_empty());
}

#[rstest]
#[case::owned(false)]
#[case::borrowed(true)]
fn test_process_bar(
    #[case] borrowed: bool,
    data_engine: Rc<RefCell<DataEngine>>,
    data_client: DataClientAdapter,
) {
    let client_id = data_client.client_id;
    let venue = data_client.venue;
    data_engine.borrow_mut().register_client(data_client, None);

    let bar = Bar::default();

    let sub = SubscribeBars::new(
        bar.bar_type,
        Some(client_id),
        venue,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );
    let cmd = DataCommand::Subscribe(SubscribeCommand::Bars(sub));

    data_engine.borrow_mut().execute(cmd);

    let (handler, saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar.bar_type);
    msgbus::subscribe_bars(topic.into(), handler, None);

    let mut data_engine = data_engine.borrow_mut();
    dispatch_data(&mut data_engine, Data::Bar(bar), borrowed);
    let cache = &data_engine.cache().borrow();
    let messages = saver.get_messages();

    assert_eq!(cache.bar(&bar.bar_type), Some(bar).as_ref());
    assert_eq!(messages.len(), 1);
    assert!(messages.contains(&bar));
}

#[rstest]
fn test_trim_to_bounds_trims_bars(audusd_sim: CurrencyPair) {
    let instrument_id = audusd_sim.id;
    let bar_type = BarType::from(format!("{instrument_id}-1-MINUTE-LAST-INTERNAL").as_str());

    let make_bar = |ts: u64| {
        Bar::new(
            bar_type,
            Price::from("1.00000"),
            Price::from("1.00010"),
            Price::from("0.99990"),
            Price::from("1.00005"),
            Quantity::from("1"),
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    };

    let mut resp = DataResponse::Bars(BarsResponse::new(
        UUID4::new(),
        ClientId::test_default(),
        bar_type,
        vec![make_bar(1_000), make_bar(2_000), make_bar(3_000)],
        Some(UnixNanos::from(2_000)),
        Some(UnixNanos::from(3_000)),
        UnixNanos::default(),
        None,
    ));

    resp.trim_to_bounds();

    let DataResponse::Bars(bars) = resp else {
        panic!("expected Bars variant");
    };

    let ts_inits: Vec<u64> = bars.data.iter().map(|b| b.ts_init.as_u64()).collect();
    assert_eq!(ts_inits, vec![2_000, 3_000]);
}

#[rstest]
fn test_external_bars_release_after_final_owner(
    audusd_sim: CurrencyPair,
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

    let inst_any = InstrumentAny::CurrencyPair(audusd_sim);
    data_engine.process(&inst_any as &dyn Any);

    let bar_type = BarType::from("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL");
    let first_subscribe = DataCommand::Subscribe(SubscribeCommand::Bars(SubscribeBars::new(
        bar_type,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )));
    let second_subscribe = DataCommand::Subscribe(SubscribeCommand::Bars(SubscribeBars::new(
        bar_type,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )));
    data_engine.execute(first_subscribe);
    data_engine.execute(second_subscribe);
    assert_eq!(recorder.borrow().len(), 1);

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
    assert_eq!(recorder.borrow().len(), 1);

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

    let recorded = recorder.borrow();
    assert_eq!(recorded.len(), 2);
    assert!(matches!(
        &recorded[1],
        DataCommand::Unsubscribe(UnsubscribeCommand::Bars(_))
    ));
}

#[rstest]
fn test_bar_list_mixes_aggregation_modes_and_releases_shared_sources(
    audusd_sim: CurrencyPair,
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );
    let instrument_id = audusd_sim.id;
    engine.process(&InstrumentAny::CurrencyPair(audusd_sim) as &dyn Any);
    let external = BarType::from("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL");
    let trade = BarType::from("AUD/USD.SIM-1-MINUTE-LAST-INTERNAL");
    let quote = BarType::from("AUD/USD.SIM-2-MINUTE-BID-INTERNAL");
    let composite = BarType::from("AUD/USD.SIM-5-MINUTE-LAST-INTERNAL@1-MINUTE-EXTERNAL");
    let types = [external, trade, quote, composite];

    let command = SubscribeBars::new(
        types,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::from(23),
        None,
        None,
    );
    engine
        .execute_subscribe(SubscribeCommand::Bars(command))
        .unwrap();
    assert_eq!(
        engine.subscribed_bars(),
        vec![external, trade, quote, composite.standard()]
    );
    assert_eq!(engine.subscribed_trades(), vec![instrument_id]);
    assert_eq!(engine.subscribed_quotes(), vec![instrument_id]);
    assert_eq!(engine.clock().borrow().timer_count(), 3);

    let release = UnsubscribeBars::new(
        types,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::from(31),
        None,
        None,
    );
    engine
        .execute_unsubscribe(&UnsubscribeCommand::Bars(release))
        .unwrap();
    assert_eq!(engine.subscribed_bars(), Vec::<BarType>::new());
    assert_eq!(engine.subscribed_trades(), Vec::<InstrumentId>::new());
    assert_eq!(engine.subscribed_quotes(), Vec::<InstrumentId>::new());
    assert_eq!(engine.clock().borrow().timer_count(), 0);
    assert_eq!(
        msgbus::exact_subscriber_count_bars(switchboard::get_bars_topic(external)),
        0
    );
    assert_eq!(
        msgbus::exact_subscriber_count_trades(switchboard::get_trades_topic(instrument_id)),
        0
    );
    assert_eq!(
        msgbus::exact_subscriber_count_quotes(switchboard::get_quotes_topic(instrument_id)),
        0
    );
}

#[rstest]
fn test_bar_list_native_failure_continues_independent_members(
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(clock, cache, client_id, venue, None, &recorder, &mut engine);
    let first = BarType::from("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL");
    let invalid = BarType::from("SYNTH.SYNTH-1-MINUTE-LAST-EXTERNAL");
    let last = BarType::from("AUD/USD.SIM-5-MINUTE-LAST-EXTERNAL");

    let command = SubscribeBars::new(
        [first, invalid, last],
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::from(53),
        Some(UUID4::new()),
        Some(params_from_json(json!({"start_ns": 91}))),
    );
    let error = engine
        .execute_subscribe(SubscribeCommand::Bars(command.clone()))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        "Cannot subscribe for externally aggregated synthetic instrument bar data"
    );
    assert_eq!(
        AHashSet::from_iter(engine.subscribed_bars()),
        AHashSet::from_iter([first, last])
    );
    let recorded = recorder.borrow();

    let [DataCommand::Subscribe(SubscribeCommand::Bars(actual))] = recorded.as_slice() else {
        panic!("expected both valid bar members, was {recorded:?}");
    };

    assert_eq!(
        serde_json::to_value(actual).unwrap(),
        serde_json::to_value(command.with_bar_types([first, last])).unwrap()
    );
    drop(recorded);
    engine
        .execute_unsubscribe(&UnsubscribeCommand::Bars(UnsubscribeBars::new(
            command.bar_types,
            command.client_id,
            command.venue,
            UUID4::new(),
            UnixNanos::from(61),
            None,
            command.params,
        )))
        .unwrap();
    assert_eq!(engine.subscribed_bars(), Vec::<BarType>::new());
    let recorded = recorder.borrow();

    let DataCommand::Unsubscribe(UnsubscribeCommand::Bars(release)) = &recorded[1] else {
        panic!("expected valid members to release");
    };

    assert_eq!(release.bar_types, vec![first, last]);
}

#[rstest]
fn test_skipped_bar_release_preserves_other_owner(
    #[values(false, true)] continuous_future: bool,
    #[values(false, true)] scalar: bool,
    data_engine: Rc<RefCell<DataEngine>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    client_id: ClientId,
    venue: Venue,
) {
    let mut engine = data_engine.borrow_mut();
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(clock, cache, client_id, venue, None, &recorder, &mut engine);
    let owned = BarType::from("AUD/USD.SIM-1-MINUTE-LAST-EXTERNAL");
    let invalid = BarType::from("SYNTH.SYNTH-1-MINUTE-LAST-EXTERNAL");
    let topic = switchboard::get_bars_topic(owned);
    let handler = TypedHandler::from(|_: &Bar| {});
    msgbus::subscribe_bars(topic.into(), handler.clone(), None);
    engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            owned,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::from(17),
            None,
            None,
        )))
        .unwrap();
    assert_eq!(engine.subscribed_bars(), vec![owned]);
    assert_eq!(recorder.borrow().len(), 1);

    let types = if scalar {
        vec![owned]
    } else {
        vec![invalid, owned]
    };

    let params = if continuous_future || scalar {
        Some(params_from_json(
            json!({"continuous_future_transitions": []}),
        ))
    } else {
        None
    };

    let error = engine
        .execute_subscribe(SubscribeCommand::Bars(SubscribeBars::new(
            types.clone(),
            Some(client_id),
            None,
            UUID4::new(),
            UnixNanos::from(23),
            None,
            params,
        )))
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        if continuous_future || scalar {
            format!(
                "Continuous future bar subscriptions require an internally aggregated target, was {}",
                types[0]
            )
        } else {
            "Cannot subscribe for externally aggregated synthetic instrument bar data".to_string()
        }
    );
    assert_eq!(engine.subscribed_bars(), vec![owned]);
    assert_eq!(recorder.borrow().len(), 1);
    engine
        .execute_unsubscribe(&UnsubscribeCommand::Bars(UnsubscribeBars::new(
            types,
            Some(client_id),
            None,
            UUID4::new(),
            UnixNanos::from(31),
            None,
            None,
        )))
        .unwrap();
    assert_eq!(msgbus::exact_subscriber_count_bars(topic), 1);
    assert_eq!(engine.subscribed_bars(), vec![owned]);
    assert_eq!(recorder.borrow().len(), 1);

    msgbus::unsubscribe_bars(topic.into(), &handler);
    engine
        .execute_unsubscribe(&UnsubscribeCommand::Bars(UnsubscribeBars::new(
            owned,
            Some(client_id),
            Some(venue),
            UUID4::new(),
            UnixNanos::from(37),
            None,
            None,
        )))
        .unwrap();

    assert_eq!(msgbus::exact_subscriber_count_bars(topic), 0);
    assert_eq!(engine.subscribed_bars(), Vec::<BarType>::new());
    assert_eq!(recorder.borrow().len(), 2);
}

#[rstest]
#[case::quotes(PriceType::Bid)]
#[case::trades(PriceType::Last)]
fn test_request_time_bar_boundary_assignment(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    #[case] price_type: PriceType,
    #[values(BarIntervalType::RightOpen, BarIntervalType::LeftOpen)] interval: BarIntervalType,
    #[values(false, true)] timestamp_on_close: bool,
    #[values(0, 2, 3)] split_at: usize,
    #[values(false, true)] advance: bool,
) {
    let _ = stub_msgbus;
    let client_id = client_id();
    let instrument_id = audusd_sim.id;
    let venue = instrument_id.venue;
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let config = DataEngineConfig {
        time_bars_interval_type: interval,
        time_bars_timestamp_on_close: timestamp_on_close,
        ..DataEngineConfig::default()
    };

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(config),
    );
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );
    let bar_type =
        BarType::from(format!("{instrument_id}-1-SECOND-{price_type}-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": false,
    }))
    .unwrap();

    let request = if price_type == PriceType::Last {
        RequestCommand::Trades(RequestTrades::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::from(12_000_000_000),
            Some(params),
        ))
    } else {
        RequestCommand::Quotes(RequestQuotes::new(
            instrument_id,
            None,
            None,
            None,
            Some(client_id),
            request_id,
            UnixNanos::from(12_000_000_000),
            Some(params),
        ))
    };

    engine.execute_request(request).unwrap();
    let mut samples = vec![
        (10_500_000_000_u64, "100.00000"),
        (11_000_000_000, "101.00000"),
        (11_000_000_000, "102.00000"),
    ];

    if advance {
        samples.push((11_500_000_000, "103.00000"));
    }

    let chunks = if split_at == 0 {
        vec![samples.as_slice()]
    } else {
        vec![&samples[..split_at], &samples[split_at..]]
    };

    for (index, chunk) in chunks.iter().enumerate() {
        let response = if price_type == PriceType::Last {
            let trades: Vec<_> = chunk
                .iter()
                .enumerate()
                .map(|(i, (ts, price))| {
                    let trade_id = TradeId::new(format!("{index}-{i}"));

                    TradeTick::new(
                        instrument_id,
                        Price::from(*price),
                        Quantity::from(1),
                        AggressorSide::Buy,
                        trade_id,
                        UnixNanos::from(*ts),
                        UnixNanos::from(*ts),
                    )
                })
                .collect();

            DataResponse::Trades(TradesResponse::new(
                request_id,
                client_id,
                instrument_id,
                trades,
                None,
                None,
                UnixNanos::from(12_000_000_000),
                None,
            ))
        } else {
            let quotes: Vec<_> = chunk
                .iter()
                .map(|(ts, price)| {
                    QuoteTick::new(
                        instrument_id,
                        Price::from(*price),
                        Price::from("200.00000"),
                        Quantity::from(1),
                        Quantity::from(7),
                        UnixNanos::from(*ts),
                        UnixNanos::from(*ts),
                    )
                })
                .collect();

            DataResponse::Quotes(QuotesResponse::new(
                request_id,
                client_id,
                instrument_id,
                quotes,
                None,
                None,
                UnixNanos::from(12_000_000_000),
                None,
            ))
        };

        let completed = index + 1 == chunks.len();
        engine.response_envelope(DataResponseEnvelope::new(response, completed, None));
        if !completed && interval == BarIntervalType::LeftOpen {
            assert_eq!(cache.borrow().bar(&bar_type), None);
        }
    }

    let (close, volume) = match interval {
        BarIntervalType::LeftOpen => ("102.00000", 3),
        BarIntervalType::RightOpen => ("100.00000", 1),
    };

    let ts_event = if timestamp_on_close {
        11_000_000_000
    } else {
        10_000_000_000
    };

    let expected = Bar::new(
        bar_type,
        Price::from("100.00000"),
        Price::from(close),
        Price::from("100.00000"),
        Price::from(close),
        Quantity::from(volume),
        UnixNanos::from(ts_event),
        UnixNanos::from(11_000_000_000),
    );
    let bars: Vec<_> = cache.borrow().bars(&bar_type).unwrap();
    assert_eq!(bars, vec![expected]);
}

#[rstest]
#[case::right_open(BarIntervalType::RightOpen, ("102.00000", 3, 12_000_000_000))]
#[case::left_open(BarIntervalType::LeftOpen, ("103.00000", 4, 12_000_000_000))]
fn test_request_time_bar_boundary_finalizes_sources_before_dependents(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] interval: BarIntervalType,
    #[case] expected: (&str, u64, u64),
) {
    let _ = stub_msgbus;
    let instrument_id = audusd_sim.id;
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let config = DataEngineConfig {
        time_bars_interval_type: interval,
        ..DataEngineConfig::default()
    };

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(config),
    );
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        clock,
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );
    let source = BarType::from(format!("{instrument_id}-1-SECOND-LAST-INTERNAL").as_str());
    let target =
        BarType::from(format!("{instrument_id}-2-SECOND-LAST-INTERNAL@1-SECOND-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(json!({
        "bar_types": [target.to_string(), source.to_string()],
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
        UnixNanos::from(12_000_000_000),
        Some(params),
    );
    engine
        .execute_request(RequestCommand::Trades(request))
        .unwrap();

    let trades: Vec<_> = [
        (10_500_000_000_u64, "100.00000"),
        (11_000_000_000, "101.00000"),
        (11_500_000_000, "102.00000"),
        (12_000_000_000, "103.00000"),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, (ts, price))| {
        let trade_id = TradeId::new(format!("trade-{i}"));

        TradeTick::new(
            instrument_id,
            Price::from(price),
            Quantity::from(1),
            AggressorSide::Buy,
            trade_id,
            UnixNanos::from(ts),
            UnixNanos::from(ts),
        )
    })
    .collect();

    engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        trades,
        None,
        None,
        UnixNanos::from(12_000_000_000),
        None,
    )));

    let (close, volume, ts_event) = expected;

    let expected = Bar::new(
        target.standard(),
        Price::from("100.00000"),
        Price::from(close),
        Price::from("100.00000"),
        Price::from(close),
        Quantity::from(volume),
        UnixNanos::from(ts_event),
        UnixNanos::from(12_000_000_000),
    );
    let bars: Vec<_> = cache.borrow().bars(&target.standard()).unwrap();
    assert_eq!(bars, vec![expected]);
}

#[rstest]
#[case::right_open(BarIntervalType::RightOpen, ("100.00000", 1, 11_000_000_000), ("101.00000", 3, 12_000_000_000))]
#[case::left_open(BarIntervalType::LeftOpen, ("102.00000", 3, 11_000_000_000), ("103.00000", 1, 12_000_000_000))]
fn test_request_time_bar_boundary_replays_warmup_before_final_close(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
    #[case] interval: BarIntervalType,
    #[case] historical_fields: (&str, u64, u64),
    #[case] live_fields: (&str, u64, u64),
) {
    let _ = stub_msgbus;
    let instrument_id = audusd_sim.id;
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    clock.borrow_mut().set_time(UnixNanos::from(11_500_000_000));
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let config = DataEngineConfig {
        time_bars_interval_type: interval,
        ..DataEngineConfig::default()
    };

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(config),
    );
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );
    let bar_type = BarType::from(format!("{instrument_id}-1-SECOND-LAST-INTERNAL").as_str());
    let request_id = UUID4::new();
    let params: Params = serde_json::from_value(
        json!({"bar_types": [bar_type.to_string()], "update_subscriptions": true}),
    )
    .unwrap();

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::from(11_500_000_000),
        Some(params),
    );
    engine
        .execute_request(RequestCommand::Trades(request))
        .unwrap();

    let subscribe = SubscribeBars::new(
        bar_type,
        Some(client_id),
        Some(venue),
        UUID4::new(),
        UnixNanos::from(11_500_000_000),
        None,
        None,
    );
    engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(subscribe)));
    let (handler, saver) = get_typed_message_saving_handler::<Bar>(None);
    let topic = switchboard::get_bars_topic(bar_type);
    msgbus::subscribe_bars(topic.into(), handler, None);

    let warmup = make_trade(instrument_id, "102.00000", 1, "warmup", 11_000_000_000);
    engine.process_data(Data::Trade(warmup));
    let first = make_trade(instrument_id, "100.00000", 1, "first", 10_500_000_000);
    let boundary = make_trade(instrument_id, "101.00000", 1, "boundary", 11_000_000_000);
    engine.response(DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![first, boundary],
        None,
        None,
        UnixNanos::from(11_500_000_000),
        None,
    )));

    let (historical_close, historical_volume, historical_ts) = historical_fields;

    let historical = Bar::new(
        bar_type,
        Price::from("100.00000"),
        Price::from(historical_close),
        Price::from("100.00000"),
        Price::from(historical_close),
        Quantity::from(historical_volume),
        UnixNanos::from(historical_ts),
        UnixNanos::from(11_000_000_000),
    );
    assert_eq!(cache.borrow().bar(&bar_type), Some(&historical));
    assert_eq!(saver.get_messages(), Vec::<Bar>::new());

    let live = make_trade(instrument_id, "103.00000", 1, "live", 11_750_000_000);
    engine.process_data(Data::Trade(live));
    let events = clock
        .borrow_mut()
        .advance_time(UnixNanos::from(12_000_000_000), true);
    let handlers = clock.borrow().match_handlers(events);
    for handler in handlers {
        handler.callback.call(handler.event);
    }

    let (live_open, live_volume, live_ts) = live_fields;

    let expected = Bar::new(
        bar_type,
        Price::from(live_open),
        Price::from("103.00000"),
        Price::from(live_open),
        Price::from("103.00000"),
        Quantity::from(live_volume),
        UnixNanos::from(live_ts),
        UnixNanos::from(12_000_000_000),
    );
    let bars: Vec<_> = cache.borrow().bars(&bar_type).unwrap();
    assert_eq!(bars, vec![expected, historical]);
    assert_eq!(saver.get_messages(), vec![expected]);
}

#[rstest]
fn test_self_referencing_composite_subscription_after_stop(
    audusd_sim: CurrencyPair,
    stub_msgbus: Rc<RefCell<MessageBus>>,
    client_id: ClientId,
    venue: Venue,
) {
    let _ = stub_msgbus;
    let instrument_id = audusd_sim.id;
    let clock = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        None,
    );
    let recorder = Rc::new(RefCell::new(Vec::new()));
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id,
        venue,
        None,
        &recorder,
        &mut engine,
    );
    let bar_type =
        BarType::from(format!("{instrument_id}-1-MINUTE-LAST-INTERNAL@1-MINUTE-INTERNAL").as_str());

    engine.stop();
    engine.execute(DataCommand::Subscribe(SubscribeCommand::Bars(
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

    assert_eq!(clock.borrow().timer_count(), 0);

    engine.start();

    assert_eq!(clock.borrow().timer_count(), 1);
}

#[rstest]
fn test_snapshot_omits_non_time_bar_during_shared_history(
    #[from(stub_msgbus)] _stub_msgbus: Rc<RefCell<MessageBus>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    audusd_sim: CurrencyPair,
    client_id: ClientId,
) {
    clock.borrow_mut().set_time(20.into());
    let instrument_id = audusd_sim.id;
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        None,
    );

    let recorder = Rc::default();
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id,
        instrument_id.venue,
        None,
        &recorder,
        &mut engine,
    );

    let bar_type = BarType::from("AUD/USD.SIM-3-TICK-LAST-INTERNAL");
    let request_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": true,
    }));

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params),
    );

    engine
        .execute_request(RequestCommand::Trades(request))
        .unwrap();

    let trade = make_trade(instrument_id, "0.65000", 2, "history", 10);
    let response = DataResponse::Trades(TradesResponse::new(
        request_id,
        client_id,
        instrument_id,
        vec![trade],
        None,
        None,
        15.into(),
        None,
    ));
    engine.response_envelope(DataResponseEnvelope::new(response, false, None));
    let before_subscription = engine
        .bar_aggregation_snapshots(instrument_id)
        .collect::<Vec<_>>();

    let subscription = SubscribeBars::new(
        bar_type,
        Some(client_id),
        Some(instrument_id.venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    engine
        .execute_subscribe(SubscribeCommand::Bars(subscription))
        .unwrap();

    let during_history = engine
        .bar_aggregation_snapshots(instrument_id)
        .collect::<Vec<_>>();

    engine.response_envelope(DataResponseEnvelope::terminal(request_id, None));
    let after_history = engine
        .bar_aggregation_snapshots(instrument_id)
        .collect::<Vec<_>>();

    let forming = make_bar(bar_type, "0.65000", "0.65000", "0.65000", "0.65000", 2, 10);
    assert_eq!(before_subscription, []);
    assert_eq!(during_history, []);
    assert_eq!(
        after_history,
        [BarAggregationSnapshot {
            bar_type,
            forming: Some(forming),
            next_close: None
        }]
    );
}

#[rstest]
fn test_snapshot_at_epoch_reports_first_valid_close(
    #[from(stub_msgbus)] _stub_msgbus: Rc<RefCell<MessageBus>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    audusd_sim: CurrencyPair,
) {
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let mut engine = DataEngine::new(clock, cache, None);
    let bar_type = BarType::from("AUD/USD.SIM-1-SECOND-LAST-INTERNAL");
    let instrument_id = bar_type.instrument_id();

    let cmd = SubscribeBars::new(
        bar_type,
        None,
        Some(instrument_id.venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    );

    engine
        .execute_subscribe(SubscribeCommand::Bars(cmd))
        .unwrap();

    let snapshots = engine
        .bar_aggregation_snapshots(instrument_id)
        .collect::<Vec<_>>();
    assert_eq!(
        snapshots,
        [BarAggregationSnapshot {
            bar_type,
            forming: None,
            next_close: Some(1_000_000_000.into())
        }]
    );
}

#[rstest]
fn test_snapshot_reads_next_calendar_close_after_gap(
    #[from(stub_msgbus)] _stub_msgbus: Rc<RefCell<MessageBus>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    audusd_sim: CurrencyPair,
) {
    let start = UnixNanos::from("2026-01-15T00:00:00Z".parse::<Timestamp>().unwrap());
    let late = UnixNanos::from("2026-03-15T00:00:00Z".parse::<Timestamp>().unwrap());
    let next_close = UnixNanos::from("2026-04-01T00:00:00Z".parse::<Timestamp>().unwrap());
    clock.borrow_mut().set_time(start);
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let mut engine = DataEngine::new(Rc::clone(&clock) as Rc<RefCell<dyn Clock>>, cache, None);
    let bar_type = BarType::from("AUD/USD.SIM-1-MONTH-LAST-INTERNAL");
    let instrument_id = bar_type.instrument_id();

    let cmd = SubscribeBars::new(
        bar_type,
        None,
        Some(instrument_id.venue),
        UUID4::new(),
        start,
        None,
        None,
    );

    engine
        .execute_subscribe(SubscribeCommand::Bars(cmd))
        .unwrap();

    advance_clock_and_dispatch(&clock, late.as_u64() - start.as_u64());

    let snapshots = engine
        .bar_aggregation_snapshots(instrument_id)
        .collect::<Vec<_>>();
    assert_eq!(
        snapshots,
        [BarAggregationSnapshot {
            bar_type,
            forming: None,
            next_close: Some(next_close)
        }]
    );
}

#[rstest]
#[case::utc_default(None, None, "2026-11-02T00:00:00Z")]
#[case::config(Some("America/New_York"), None, "2026-11-02T05:00:00Z")]
#[case::utc_override(Some("America/New_York"), Some("UTC"), "2026-11-02T00:00:00Z")]
fn test_calendar_zone_precedence_and_reuse(
    #[from(stub_msgbus)] _stub_msgbus: Rc<RefCell<MessageBus>>,
    clock: Rc<RefCell<VirtualClock>>,
    cache: Rc<RefCell<Cache>>,
    audusd_sim: CurrencyPair,
    #[case] config_zone: Option<&str>,
    #[case] override_zone: Option<&str>,
    #[case] expected: &str,
) {
    clock.borrow_mut().set_time(UnixNanos::from(
        "2026-11-01T12:00:00Z".parse::<Timestamp>().unwrap(),
    ));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CurrencyPair(audusd_sim))
        .unwrap();
    let config = DataEngineConfig::builder()
        .maybe_time_bars_time_zone(config_zone.map(str::to_owned))
        .time_bars_skip_first_non_full_bar(true)
        .build();

    let mut engine = DataEngine::new(
        Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
        Rc::clone(&cache),
        Some(config),
    );

    let bar_type = BarType::from("AUD/USD.SIM-1-DAY-LAST-INTERNAL");
    let instrument_id = bar_type.instrument_id();
    let client_id = client_id();
    let recorder = Rc::default();
    register_mock_client(
        Rc::clone(&clock),
        Rc::clone(&cache),
        client_id,
        instrument_id.venue,
        None,
        &recorder,
        &mut engine,
    );
    let mut params = IndexMap::from([(
        "skip_first_non_full_bar".to_owned(),
        serde_json::json!(false),
    )]);

    if let Some(zone) = override_zone {
        params.insert("time_zone".to_owned(), serde_json::json!(zone));
    }

    let cmd = SubscribeBars::new(
        bar_type,
        None,
        Some(instrument_id.venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(Params::new(params)),
    );

    engine
        .execute_subscribe(SubscribeCommand::Bars(cmd.clone()))
        .unwrap();
    engine
        .execute_subscribe(SubscribeCommand::Bars(cmd.clone()))
        .unwrap();
    let mut params = IndexMap::clone(cmd.params.as_ref().unwrap());
    params.insert("time_zone".to_owned(), serde_json::json!("Asia/Tokyo"));

    let cmd = SubscribeBars {
        params: Some(Params::new(params)),
        ..cmd
    };

    let e = engine
        .execute_subscribe(SubscribeCommand::Bars(cmd))
        .unwrap_err();

    assert_eq!(
        e.to_string(),
        format!("Cannot reuse bar aggregator {bar_type} with a different time zone")
    );
    let request_id = UUID4::new();
    let params = params_from_json(json!({
        "bar_types": [bar_type.to_string()],
        "update_subscriptions": false,
        "time_zone": "Asia/Tokyo",
    }));

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        Some(client_id),
        request_id,
        UnixNanos::default(),
        Some(params),
    );

    engine
        .execute_request(RequestCommand::Trades(request))
        .unwrap();

    let close = UnixNanos::from(expected.parse::<Timestamp>().unwrap());
    assert_eq!(
        clock.borrow().next_time_ns(&format!("TIME_BAR_{bar_type}")),
        Some(close)
    );
    let waiting = engine
        .bar_aggregation_snapshots(instrument_id)
        .collect::<Vec<_>>();
    let now = clock.borrow().timestamp_ns().as_u64();
    let trade = make_trade(instrument_id, "0.65000", 2, "calendar", now);
    engine.process_data(Data::Trade(trade));
    let forming = engine
        .bar_aggregation_snapshots(instrument_id)
        .collect::<Vec<_>>();

    advance_clock_and_dispatch(&clock, close.as_u64() - now);
    let bar = make_bar(
        bar_type,
        "0.65000",
        "0.65000",
        "0.65000",
        "0.65000",
        2,
        close.as_u64(),
    );
    assert_eq!(
        waiting,
        [BarAggregationSnapshot {
            bar_type,
            forming: None,
            next_close: Some(close)
        }]
    );
    assert_eq!(
        forming,
        [BarAggregationSnapshot {
            bar_type,
            forming: Some(bar),
            next_close: Some(close)
        }]
    );
    assert_eq!(cache.borrow().bar(&bar_type).copied(), Some(bar));

    engine.response_envelope(DataResponseEnvelope::terminal(request_id, None));
}

#[rstest]
#[case::offset_string("origin_offset", json!("1m"), ORIGIN_OFFSET_ERROR)]
#[case::offset_fractional("origin_offset", json!(1.5), ORIGIN_OFFSET_ERROR)]
#[case::offset_out_of_range("origin_offset", json!(u64::MAX), ORIGIN_OFFSET_ERROR)]
#[case::offset_null("origin_offset", Value::Null, ORIGIN_OFFSET_ERROR)]
#[case::offset_boolean("origin_offset", json!(true), ORIGIN_OFFSET_ERROR)]
#[case::zone_wrong_type("time_zone", json!(17), "`time_zone` parameter must be a string")]
#[case::zone_unknown("time_zone", json!("Not/A_Zone"), "invalid `time_zone` parameter \"Not/A_Zone\"")]
fn test_bar_aggregation_rejects_invalid_time_parameters(
    #[from(stub_msgbus)] _stub_msgbus: Rc<RefCell<MessageBus>>,
    data_engine: Rc<RefCell<DataEngine>>,
    #[case] key: &str,
    #[case] value: Value,
    #[case] expected: &str,
) {
    let bar_type = BarType::from("AUD/USD.SIM-1-DAY-LAST-INTERNAL");
    let instrument_id = bar_type.instrument_id();
    let params = params_from_json(json!({
        "bar_types": [bar_type.to_string()],
        (key): value,
    }));

    let request = RequestTrades::new(
        instrument_id,
        None,
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        Some(params.clone()),
    );

    let subscription = SubscribeBars::new(
        bar_type,
        None,
        Some(instrument_id.venue),
        UUID4::new(),
        UnixNanos::default(),
        None,
        Some(params),
    );

    let mut engine = data_engine.borrow_mut();
    let request_error = engine
        .execute_request(RequestCommand::Trades(request))
        .unwrap_err();
    let subscribe_error = engine
        .execute_subscribe(SubscribeCommand::Bars(subscription))
        .unwrap_err();

    assert_eq!(request_error.to_string(), expected);
    assert_eq!(subscribe_error.to_string(), expected);
}
