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

use super::*;

#[rstest]
#[case::pause(MarketStatusAction::Pause, MarketStatus::Paused)]
#[case::suspend(MarketStatusAction::Suspend, MarketStatus::Suspended)]
#[case::halt(MarketStatusAction::Halt, MarketStatus::Closed)]
fn test_repeated_interruption_prevents_stale_reopen(
    instrument_eth_usdt: InstrumentAny,
    #[case] action: MarketStatusAction,
    #[case] expected: MarketStatus,
) {
    let (mut engine, _, _) = bracket_engine(&instrument_eth_usdt, engine_config());
    engine.process_status(action, 10.into());
    engine.process_status(action, 30.into());
    engine.process_status(MarketStatusAction::Trading, 20.into());

    assert_eq!(engine.market_status, expected);
}

#[rstest]
#[case::trading(MarketStatusAction::Trading)]
#[case::pre_open(MarketStatusAction::PreOpen)]
fn test_day_order_close_ignores_stale_reopen_and_resets(
    instrument_eth_usdt: InstrumentAny,
    #[case] reopen: MarketStatusAction,
) {
    let (mut engine, _, _) = bracket_engine(&instrument_eth_usdt, engine_config());

    engine.process_status(MarketStatusAction::Close, 20.into());
    engine.process_status(reopen, 10.into());
    assert_eq!(engine.market_status, MarketStatus::Closed);

    engine.process_status(reopen, 21.into());
    assert_eq!(engine.market_status, MarketStatus::Open);

    engine.reset();
    engine.process_status(MarketStatusAction::Close, 1.into());
    assert_eq!(engine.market_status, MarketStatus::Closed);
}

#[rstest]
fn test_day_order_duplicate_expired_exit_leaves_oto_entry_working(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let exit_id = ClientOrderId::from(BRACKET_SL_ID);
    let entry = oto_entry(instrument, vec![exit_id]);
    let entry_id = entry.client_order_id();
    let exit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .price(Price::from("3000.00"))
        .quantity(Quantity::from("10.000"))
        .time_in_force(TimeInForce::Day)
        .reduce_only(true)
        .client_order_id(exit_id)
        .parent_order_id(entry_id)
        .submit(true)
        .build();
    let (mut engine, cache, handler) = bracket_engine(instrument, engine_config());
    submit_orders(&mut engine, account_id, vec![entry, exit]);
    add_then_remove_liquidity(
        &mut engine,
        instrument,
        OrderSide::Sell,
        "1500.00",
        "4.000",
        1,
    );
    let mut accepted = cache.borrow().try_order_owned(&exit_id).unwrap();
    assert_eq!(accepted.status(), OrderStatus::Accepted);
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_instrument_close(session_close(instrument.id(), 10));
        assert!(engine.order_exists(entry_id));
        assert!(!engine.order_exists(exit_id));
        engine.process_order(&mut accepted, account_id);
        assert!(engine.order_exists(entry_id));
    });

    assert_bracket_entry(&cache.borrow(), OrderStatus::PartiallyFilled, "4.000");
    assert_eq!(
        event_summaries(&get_order_event_handler_messages(&handler)),
        vec![(OrderEventType::Expired, exit_id)]
    );
}

#[rstest]
#[case::contract_expiry(false)]
#[case::cancel_all(true)]
fn test_day_order_expiry_is_terminal(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] cancel_all: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = bracket_engine(instrument, engine_config());
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("DAY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1500.00"))
        .time_in_force(TimeInForce::Day)
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    let id = order.client_order_id();
    let accepted = cache.borrow().try_order_owned(&id).unwrap();
    let account = accepted.account_id().unwrap();
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_instrument_close(session_close(instrument.id(), 1));

        if cancel_all {
            engine.restore_open_order(&accepted, account);
            assert!(!engine.order_exists(id));
        }
        engine.process_order(&mut accepted.clone(), account);
        assert!(!engine.order_exists(id));

        if cancel_all {
            let cancel = CancelAllOrders::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                instrument.id(),
                None,
                UUID4::new(),
                2.into(),
                None,
                None,
                None,
            );
            engine.process_cancel_all(&cancel, account);
        } else {
            engine.process_instrument_close(es_contract_expired(instrument.id()));
        }
        engine.restore_open_order(&accepted, account);
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_summaries(&events),
        vec![(OrderEventType::Expired, id)]
    );
    assert!(!engine.order_exists(id));
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Expired
    );
}

#[rstest]
#[case::status(true)]
#[case::price(false)]
fn test_day_order_late_session_close_keeps_next_session_tradable(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    test_clock: Rc<RefCell<VirtualClock>>,
    #[case] status: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let mut engine = get_order_matching_engine_l2(
        instrument.clone(),
        Some(test_clock.clone()),
        None,
        None,
        None,
    );
    let handler = order_event_handler_with_cache(engine.cache.clone());
    let bid = |id: &str| {
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1500.00"))
            .time_in_force(TimeInForce::Day)
            .client_order_id(ClientOrderId::from(id))
            .submit(true)
            .build()
    };
    let mut previous = bid("PREVIOUS");
    let mut current = bid("CURRENT");
    let submitted = bid("INFLIGHT");
    cache_order(&engine.cache, &submitted);

    run_with_dispatch(&mut engine, deferred, |engine| {
        test_clock.borrow_mut().set_time(10.into());
        engine.process_order(&mut previous, account_id);
        test_clock.borrow_mut().set_time(15.into());
        engine.process_status(MarketStatusAction::Trading, 15.into());
        engine.process_order(&mut current, account_id);
        test_clock.borrow_mut().set_time(20.into());
        if status {
            engine.process_status(MarketStatusAction::Close, 10.into());
        } else {
            engine.process_instrument_close(session_close(instrument.id(), 10));
        }
    });

    assert_eq!(engine.market_status, MarketStatus::Open);
    assert!(!engine.order_exists(previous.client_order_id()));
    assert!(engine.order_exists(current.client_order_id()));
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Expired(_)))
            .count(),
        1
    );
    let cache = engine.cache.borrow();
    assert_eq!(
        cache.order(&submitted.client_order_id()).unwrap().status(),
        OrderStatus::Submitted
    );
    assert_eq!(
        cache.order(&previous.client_order_id()).unwrap().status(),
        OrderStatus::Expired
    );
    assert_eq!(
        cache.order(&current.client_order_id()).unwrap().status(),
        OrderStatus::Accepted
    );
}

#[rstest]
fn test_day_order_linked_cancellation_ends_both_orders_once(
    instrument_eth_usdt: InstrumentAny,
    crypto_perpetual_ethusdt: CryptoPerpetual,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
    #[values(false, true)] cross_instrument: bool,
    #[values(ContingencyType::Oco, ContingencyType::Ouo)] contingency: ContingencyType,
) {
    let instrument = &instrument_eth_usdt;
    let other = other_instrument(crypto_perpetual_ethusdt);
    let (mut engine, cache, handler) = bracket_engine(instrument, engine_config());
    let mut peer =
        get_order_matching_engine_l2(other.clone(), None, Some(cache.clone()), None, None);
    let shared = MatchingOrders::default();
    engine.set_matching_orders(shared.clone());
    peer.set_matching_orders(shared.clone());
    let linked = |instrument_id, id: &str, sibling: &str, side| {
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from(id))
            .side(side)
            .quantity(Quantity::from("1.000"))
            .price(Price::from("1500.00"))
            .time_in_force(TimeInForce::Day)
            .contingency_type(contingency)
            .linked_order_ids(vec![ClientOrderId::from(sibling)])
            .submit(true)
            .build()
    };
    let ask_instrument = if cross_instrument { &other } else { instrument };
    let mut bid = linked(instrument.id(), "BID", "ASK", OrderSide::Buy);
    let mut ask = linked(ask_instrument.id(), "ASK", "BID", OrderSide::Sell);
    cache_order(&cache, &ask);
    engine.process_order(&mut bid, account_id);
    let seller = if cross_instrument {
        &mut peer
    } else {
        &mut engine
    };
    seller.process_order(&mut ask, account_id);
    assert!(seller.order_exists(ask.client_order_id()));
    assert!(engine.order_exists(bid.client_order_id()));
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut peer, deferred, |peer| {
        run_with_dispatch(&mut engine, deferred, |engine| {
            engine.process_instrument_close(session_close(instrument.id(), 10));
            while let Some(command) = shared.pop_command() {
                assert_eq!(command.instrument_id(), other.id());
                peer.process_oto_command(&command);
            }
            engine.process_status(MarketStatusAction::Close, 10.into());
        });
    });

    assert!(engine.get_open_orders().is_empty());
    assert!(peer.get_open_orders().is_empty());
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(events.len(), 2);
    let summary = event_summaries(&events);
    assert!(summary.contains(&(OrderEventType::Expired, bid.client_order_id())));
    assert!(summary.contains(&(OrderEventType::Canceled, ask.client_order_id())));
    let expired = events
        .iter()
        .find(|e| e.client_order_id() == bid.client_order_id())
        .unwrap();
    let canceled = events
        .iter()
        .find(|e| e.client_order_id() == ask.client_order_id())
        .unwrap();
    assert_eq!(canceled.causation_id(), Some(expired.event_id()));
}

fn session_limit(instrument: InstrumentId, id: &str, tif: TimeInForce) -> OrderTestBuilder {
    let mut order = OrderTestBuilder::new(OrderType::Limit);
    order
        .instrument_id(instrument)
        .client_order_id(ClientOrderId::from(id))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1500.00"))
        .time_in_force(tif);

    if tif == TimeInForce::Gtd {
        order.expire_time(10.into());
    }
    order
}

fn session_pair(
    first: InstrumentId,
    second: InstrumentId,
    tif: TimeInForce,
    sibling_tif: TimeInForce,
) -> [OrderAny; 2] {
    let linked = |instrument, id, other: &str, tif| {
        session_limit(instrument, id, tif)
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![ClientOrderId::from(other)])
            .submit(true)
            .build()
    };
    [
        linked(first, "FIRST", "SECOND", tif),
        linked(second, "SECOND", "FIRST", sibling_tif),
    ]
}

#[rstest]
fn test_expiry_preserves_queued_acceptance_ids(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    order_event_handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    #[values(TimeInForce::Day, TimeInForce::Gtd)] tif: TimeInForce,
) {
    let id = instrument_eth_usdt.id();
    let config = OrderMatchingEngineConfig {
        support_gtd_orders: true,
        ..engine_config()
    };
    let mut engine =
        get_order_matching_engine_l2(instrument_eth_usdt, None, None, None, Some(config));
    let mut order = session_limit(id, "QUEUED", tif).build();
    cache_order(&engine.cache, &order);
    order
        .apply(TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    engine.process_order(&mut order, account_id);
    let order_id = order.client_order_id();
    assert_eq!(
        engine.cache.borrow().order(&order_id).unwrap().status(),
        OrderStatus::Initialized
    );

    if tif == TimeInForce::Day {
        engine.process_instrument_close(session_close(id, 10));
    } else {
        engine.iterate(11.into(), AggressorSide::NoAggressor);
    }

    let events = get_order_event_handler_messages(&order_event_handler);
    let [
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Expired(expired),
    ] = events.as_slice()
    else {
        panic!("Expected acceptance followed by expiry, received {events:?}");
    };
    assert_eq!(expired.account_id, Some(account_id));
    assert_eq!(expired.venue_order_id, Some(accepted.venue_order_id));
}

#[rstest]
#[case::at_close((10, OrderEventType::Expired, true))]
#[case::after_close((15, OrderEventType::Expired, false))]
#[case::sibling_fill((10, OrderEventType::Filled, true))]
fn test_linked_cancel_before_sibling_acceptance_is_cached(
    instrument_eth_usdt: InstrumentAny,
    crypto_perpetual_ethusdt: CryptoPerpetual,
    account_id: AccountId,
    test_clock: Rc<RefCell<VirtualClock>>,
    #[case] scenario: (u64, OrderEventType, bool),
    #[values(TimeInForce::Day, TimeInForce::Gtc)] sibling_tif: TimeInForce,
    #[values(false, true)] reciprocal: bool,
) {
    let (accepted, first_event, cancel) = scenario;
    let order_event_handler = order_event_handler();
    let id = instrument_eth_usdt.id();
    let other = other_instrument(crypto_perpetual_ethusdt);
    let [mut first, linked] = session_pair(id, other.id(), TimeInForce::Day, sibling_tif);
    let mut second = if reciprocal {
        OrderAny::try_from(linked.init_event().clone()).unwrap()
    } else {
        session_limit(other.id(), "SECOND", sibling_tif).build()
    };
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt,
        Some(test_clock.clone()),
        None,
        None,
        Some(engine_config()),
    );
    let mut peer = get_order_matching_engine_l2(
        other.clone(),
        Some(test_clock.clone()),
        Some(engine.cache.clone()),
        None,
        Some(engine_config()),
    );
    let shared = MatchingOrders::default();
    engine.set_matching_orders(shared.clone());
    peer.set_matching_orders(shared.clone());
    cache_order(&engine.cache, &second);
    test_clock.borrow_mut().set_time(5.into());
    engine.process_order(&mut first, account_id);
    test_clock.borrow_mut().set_time(accepted.into());
    second
        .apply(TestOrderEventStubs::submitted(&second, account_id))
        .unwrap();
    peer.process_order(&mut second, account_id);
    let second_id = second.client_order_id();
    assert!(peer.order_exists(second_id));
    assert_eq!(
        peer.cache.borrow().order(&second_id).unwrap().status(),
        OrderStatus::Initialized
    );
    clear_order_event_handler_messages(&order_event_handler);

    test_clock.borrow_mut().set_time(20.into());

    if first_event == OrderEventType::Filled {
        set_l2_market(&mut engine, id, "1498.00", "1499.00");
    } else {
        engine.process_instrument_close(session_close(id, 10));
    }

    while let Some(command) = shared.pop_command() {
        assert_eq!(command.instrument_id(), other.id());
        peer.process_oto_command(&command);
    }

    assert_eq!(peer.order_exists(second_id), !cancel);
    let events = get_order_event_handler_messages(&order_event_handler);
    let mut expected = vec![(first_event, first.client_order_id())];

    if cancel {
        expected.push((OrderEventType::Canceled, second_id));
    }

    assert_eq!(event_summaries(&events), expected);
}

#[rstest]
#[case::restore(true)]
#[case::contract_expiry(false)]
fn test_day_expiry_prevents_restoring_canceled_gtc_sibling(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] restore: bool,
) {
    let id = instrument_eth_usdt.id();
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, engine_config());
    let orders = session_pair(id, id, TimeInForce::Day, TimeInForce::Gtc);
    let first = orders[0].client_order_id();
    let sibling = orders[1].client_order_id();
    submit_orders(&mut engine, account_id, orders.into());
    let accepted = cache.borrow().try_order_owned(&sibling).unwrap();
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, true, |engine| {
        engine.process_instrument_close(session_close(id, 10));
        assert!(!engine.order_exists(sibling));

        if restore {
            engine.restore_open_order(&accepted, account_id);
            set_l2_market(engine, id, "1498.00", "1499.00");
        } else {
            engine.process_instrument_close(es_contract_expired(id));
        }

        assert!(!engine.order_exists(sibling));
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_summaries(&events),
        vec![
            (OrderEventType::Canceled, sibling),
            (OrderEventType::Expired, first),
        ]
    );
    assert_eq!(
        cache.borrow().order(&sibling).unwrap().status(),
        OrderStatus::Canceled
    );
}

#[rstest]
fn test_late_day_expiry_spares_later_linked_order(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    test_clock: Rc<RefCell<VirtualClock>>,
    #[values(false, true)] deferred: bool,
) {
    let id = instrument_eth_usdt.id();
    let mut engine = get_order_matching_engine_l2(
        instrument_eth_usdt,
        Some(test_clock.clone()),
        None,
        None,
        Some(engine_config()),
    );
    let handler = order_event_handler_with_cache(engine.cache.clone());
    let [mut first, mut later] = session_pair(id, id, TimeInForce::Day, TimeInForce::Day);
    cache_order(&engine.cache, &later);

    run_with_dispatch(&mut engine, deferred, |engine| {
        test_clock.borrow_mut().set_time(5.into());
        engine.process_order(&mut first, account_id);
        test_clock.borrow_mut().set_time(15.into());
        engine.process_order(&mut later, account_id);
        test_clock.borrow_mut().set_time(20.into());
        engine.process_instrument_close(session_close(id, 10));
    });

    assert!(engine.order_exists(later.client_order_id()));
    assert_eq!(
        engine
            .cache
            .borrow()
            .order(&first.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Expired
    );
    assert_eq!(get_order_event_handler_messages(&handler).len(), 3);
}

#[rstest]
fn test_repricing_preserves_linked_gtd_expiry_order(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let id = instrument_eth_usdt.id();
    let config = OrderMatchingEngineConfig {
        support_gtd_orders: true,
        ..engine_config()
    };
    let (mut engine, cache, _) = bracket_engine(&instrument_eth_usdt, config);
    let [first, second] = session_pair(id, id, TimeInForce::Gtd, TimeInForce::Gtd);
    let first_id = first.client_order_id();
    let second_id = second.client_order_id();
    submit_orders(&mut engine, account_id, vec![first, second]);
    let modify = modify_order(&instrument_eth_usdt, first_id, None, Some("1490.00"));
    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_modify(&modify, account_id);
        engine.iterate(11.into(), AggressorSide::NoAggressor);
    });

    let cache = cache.borrow();
    assert_eq!(
        cache.order(&first_id).unwrap().price(),
        Some(Price::from("1490.00"))
    );
    assert_eq!(
        cache.order(&first_id).unwrap().status(),
        OrderStatus::Canceled
    );
    assert_eq!(
        cache.order(&second_id).unwrap().status(),
        OrderStatus::Expired
    );
}

#[rstest]
fn test_expired_day_order_rejects_direct_fills(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] market: bool,
) {
    let id = instrument_eth_usdt.id();
    let (mut engine, cache, handler) = bracket_engine(&instrument_eth_usdt, engine_config());
    let mut order = if market {
        set_l2_market(&mut engine, id, "1498.00", "1499.00");
        OrderTestBuilder::new(OrderType::Market)
            .instrument_id(id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("2.000"))
            .time_in_force(TimeInForce::Day)
            .submit(true)
            .build()
    } else {
        session_limit(id, "DAY", TimeInForce::Day)
            .submit(true)
            .build()
    };
    engine.process_order(&mut order, account_id);
    let order_id = order.client_order_id();
    assert_eq!(
        cache.borrow().order(&order_id).unwrap().leaves_qty(),
        Quantity::from("1.000")
    );
    clear_order_event_handler_messages(&handler);
    run_with_dispatch(&mut engine, true, |engine| {
        engine.process_instrument_close(session_close(id, 10));
        set_l2_market(engine, id, "1498.00", "1499.00");

        if market {
            engine.fill_market_order(order_id);
        } else {
            engine.fill_limit_order(order_id);
        }
    });

    assert_eq!(
        event_summaries(&get_order_event_handler_messages(&handler)),
        vec![(OrderEventType::Expired, order_id)]
    );
}

fn session_close(instrument_id: InstrumentId, ts_event: u64) -> InstrumentClose {
    InstrumentClose::new(
        instrument_id,
        Price::from("1500.00"),
        InstrumentCloseType::EndOfSession,
        UnixNanos::from(ts_event),
        UnixNanos::from(20),
    )
}

#[rstest]
#[case::close(Some(MarketStatusAction::Close), false)]
#[case::post_close(Some(MarketStatusAction::PostClose), false)]
#[case::end_of_session(None, true)]
#[case::both(Some(MarketStatusAction::Close), true)]
fn test_day_order_expires_before_reopen(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] close: Option<MarketStatusAction>,
    #[case] end_of_session: bool,
    #[values(false, true)] partial: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let config = OrderMatchingEngineConfig {
        support_gtd_orders: false,
        ..Default::default()
    };
    let (mut engine, cache, handler) = bracket_engine(instrument, config);
    let mut day = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("1500.00"))
        .time_in_force(TimeInForce::Day)
        .submit(true)
        .build();
    let id = day.client_order_id();
    let ask = |size| {
        book_delta(
            instrument,
            BookAction::Add,
            OrderSide::Sell,
            "1500.00",
            size,
            1,
        )
    };

    if partial {
        engine.process_order_book_delta(&ask("0.500")).unwrap();
    }

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_order(&mut day, account_id);
        assert!(engine.order_exists(id));
        if let Some(action) = close {
            engine.process_status(action, 10.into());
            assert_eq!(engine.market_status, MarketStatus::Closed);
        }

        if end_of_session {
            let status = engine.market_status;
            engine.process_instrument_close(session_close(instrument.id(), 10));
            assert_eq!(engine.market_status, status);
        }
    });

    assert!(!engine.order_exists(id));
    engine.process_status(MarketStatusAction::Trading, 20.into());
    engine.process_order_book_delta(&ask("1.000")).unwrap();
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Expired(_)))
            .count(),
        1,
    );
    let cache = cache.borrow();
    let order = cache.order(&id).unwrap();
    assert_eq!(order.status(), OrderStatus::Expired);
    let filled = if partial { "0.500" } else { "0.000" };
    assert_eq!(order.filled_qty(), Quantity::from(filled));
}

#[rstest]
#[case::halt(MarketStatusAction::Halt)]
#[case::pause(MarketStatusAction::Pause)]
#[case::suspend(MarketStatusAction::Suspend)]
#[case::pre_close(MarketStatusAction::PreClose)]
fn test_day_order_survives_interruption_until_close(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] action: MarketStatusAction,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, _) = bracket_engine(instrument, engine_config());
    let mut order = |id: &str, tif| {
        let mut builder = OrderTestBuilder::new(OrderType::StopMarket);
        builder
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.000"))
            .trigger_price(Price::from("1550.00"))
            .client_order_id(ClientOrderId::from(id))
            .time_in_force(tif)
            .submit(true);

        if tif == TimeInForce::Gtd {
            builder.expire_time(UnixNanos::from(100));
        }
        engine.process_order(&mut builder.build(), account_id);
    };
    order("DAY", TimeInForce::Day);
    order("GTC", TimeInForce::Gtc);
    order("GTD", TimeInForce::Gtd);

    let mut close = session_close(instrument.id(), 10);
    close.close_type = InstrumentCloseType::Settlement;
    engine.process_instrument_close(close);
    engine.process_instrument_close(session_close(InstrumentId::from("OTHER.BINANCE"), 10));
    engine.process_status(action, UnixNanos::default());
    assert_eq!(engine.get_open_orders().len(), 3);

    engine.process_status(MarketStatusAction::Close, UnixNanos::default());
    assert_eq!(engine.market_status, MarketStatus::Closed);
    let cache = cache.borrow();

    for (id, status) in [
        ("DAY", OrderStatus::Expired),
        ("GTC", OrderStatus::Accepted),
        ("GTD", OrderStatus::Accepted),
    ] {
        let id = ClientOrderId::from(id);
        assert_eq!(cache.order(&id).unwrap().status(), status);
        assert_eq!(engine.order_exists(id), status == OrderStatus::Accepted);
    }
}

#[rstest]
#[case::partial("0.500", OrderStatus::Expired)]
#[case::full("1.000", OrderStatus::Filled)]
fn test_day_market_order_remainder_at_session_end(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] available: &str,
    #[case] expected: OrderStatus,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = bracket_engine(instrument, engine_config());
    engine
        .process_order_book_delta(&book_delta(
            instrument,
            BookAction::Add,
            OrderSide::Sell,
            "1500.00",
            available,
            1,
        ))
        .unwrap();
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .time_in_force(TimeInForce::Day)
        .submit(true)
        .build();
    let id = order.client_order_id();

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_order(&mut order, account_id);
        assert!(!engine.order_exists(id));
        engine.process_status(MarketStatusAction::Close, UnixNanos::default());
        engine.process_instrument_close(session_close(instrument.id(), 10));
    });

    let cache = cache.borrow();
    let order = cache.order(&id).unwrap();
    assert_eq!(order.status(), expected);
    assert_eq!(order.filled_qty(), Quantity::from(available));
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        events
            .iter()
            .filter(|e| matches!(e, OrderEventAny::Expired(_)))
            .count(),
        usize::from(expected == OrderStatus::Expired),
    );
}

#[rstest]
#[case::unfilled(None, OrderStatus::Canceled, "10.000")]
#[case::partial(Some("4.000"), OrderStatus::Accepted, "4.000")]
fn test_day_entry_expiry_preserves_protection_for_filled_quantity(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] filled: Option<&str>,
    #[case] status: OrderStatus,
    #[case] quantity: &str,
) {
    let (mut engine, cache, handler) = submit_bracket(
        &instrument_eth_usdt,
        account_id,
        engine_config(),
        filled,
        TimeInForce::Day,
        false,
    );

    engine.process_status(MarketStatusAction::Close, UnixNanos::default());

    let cache = cache.borrow();
    assert_bracket_entry(&cache, OrderStatus::Expired, filled.unwrap_or("0.000"));
    assert_bracket_exits(&cache, &handler, status, quantity);
}

#[rstest]
#[case::futures(false, false)]
#[case::options(true, false)]
#[case::options_missing_underlying(true, true)]
fn test_expiration_settles_final_tick_fills(
    #[case] option: bool,
    #[case] missing_underlying: bool,
    #[values(false, true)] deferred: bool,
    #[values(0, 3)] initial_qty: u64,
    #[values(false, true)] use_reduce_only: bool,
    #[values(false, true)] explicit_close: bool,
    #[values(OmsType::Netting, OmsType::Hedging)] oms_type: OmsType,
) {
    let expiry = UnixNanos::from(2_000_000_000_000_000_000_u64);

    let instrument = if option {
        InstrumentAny::OptionContract(option_contract(
            InstrumentId::from("SPX.OPRA"),
            "OPRA",
            expiry,
            OptionKind::Call,
            SettlementType::Cash,
        ))
    } else {
        InstrumentAny::FuturesContract(futures_contract_es(Some(0.into()), Some(expiry)))
    };

    let account_id = AccountId::from("ACCOUNT-001");

    let (mut engine, cache, saved) = bracket_margin_engine(
        &instrument,
        account_id,
        oms_type,
        BookType::L1_MBP,
        OrderMatchingEngineConfig {
            use_reduce_only,
            defer_option_settlement: option,
            ..Default::default()
        },
    );

    let underlying = InstrumentAny::IndexInstrument(underlying_index("OPRA"));

    if option && !missing_underlying {
        cache
            .borrow_mut()
            .add_instrument(underlying.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_index_price(IndexPriceUpdate::new(
                underlying.id(),
                Price::from("160.00"),
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("4.00"),
        Price::from("5.00"),
        Quantity::from(10),
        Quantity::from(10),
        1.into(),
        1.into(),
    ));

    if initial_qty > 0 {
        let mut opening = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("BEFORE-EXPIRY"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(initial_qty))
            .submit(true)
            .build();
        engine.process_order(&mut opening, account_id);
    }

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("FINAL-TICK"))
        .side(OrderSide::Buy)
        .price(Price::from("3.00"))
        .quantity(Quantity::from(2))
        .submit(true)
        .build();

    let position_id = cache
        .borrow()
        .positions_open(None, None, None, None, None)
        .first()
        .map(|position| position.id);
    cache
        .borrow_mut()
        .add_order(order.clone(), position_id, None, false)
        .unwrap();

    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&saved);

    let queued = Rc::new(RefCell::new(Vec::new()));
    if deferred {
        let events = queued.clone();
        engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
    }

    let final_time = if explicit_close {
        UnixNanos::from(expiry.as_u64() - 1)
    } else {
        expiry
    };

    let final_tick = QuoteTick::new(
        instrument.id(),
        Price::from("2.00"),
        Price::from("3.00"),
        Quantity::from(10),
        Quantity::from(10),
        final_time,
        final_time,
    );
    engine.process_quote_tick(&final_tick);
    if explicit_close {
        engine.process_instrument_close(InstrumentClose::new(
            instrument.id(),
            Price::from("7.25"),
            InstrumentCloseType::ContractExpired,
            final_time,
            final_time,
        ));
    } else {
        engine.process_instrument_expiration(expiry);
    }

    if deferred {
        assert!(!engine.is_expiration_processed());
        let pending = std::mem::take(&mut *queued.borrow_mut());
        assert_eq!(
            pending
                .iter()
                .map(OrderEventAny::event_type)
                .collect::<Vec<_>>(),
            vec![OrderEventType::Filled]
        );
        engine.process_instrument_expiration(expiry);
        assert!(queued.borrow().is_empty());

        apply_queued_events(pending);
    }

    if option && missing_underlying {
        engine.process_instrument_expiration(expiry);
        assert!(!engine.is_expiration_processed());
        assert!(queued.borrow().is_empty());
        cache
            .borrow_mut()
            .add_instrument(underlying.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_index_price(IndexPriceUpdate::new(
                underlying.id(),
                Price::from("160.00"),
                expiry,
                expiry,
            ))
            .unwrap();
    }

    engine.process_instrument_expiration(expiry);
    assert!(engine.is_expiration_processed());
    let settlement = std::mem::take(&mut *queued.borrow_mut());
    engine.process_instrument_expiration(expiry);
    engine.process_quote_tick(&final_tick);
    assert!(queued.borrow().is_empty());

    apply_queued_events(settlement);

    let events = get_order_event_handler_messages(&saved);
    assert_eq!(
        events
            .iter()
            .map(OrderEventAny::event_type)
            .collect::<Vec<_>>(),
        vec![
            OrderEventType::Filled,
            OrderEventType::Accepted,
            OrderEventType::Filled,
        ]
    );

    let [
        OrderEventAny::Filled(open),
        OrderEventAny::Accepted(accepted),
        OrderEventAny::Filled(close),
    ] = events.as_slice()
    else {
        panic!("Expected final-tick fill followed by settlement, received {events:?}");
    };

    assert_eq!(open.client_order_id, order.client_order_id());
    assert_eq!(open.order_side, OrderSide::Buy);
    assert_eq!(open.last_qty, Quantity::from(2));
    assert_eq!(open.last_px, Price::from("3.00"));
    assert_eq!(open.liquidity_side, LiquiditySide::Maker);
    assert_eq!(close.client_order_id, accepted.client_order_id);
    assert!(close.client_order_id.as_str().starts_with("EXPIRATION-"));
    assert_eq!(close.instrument_id, instrument.id());
    assert_eq!(close.account_id, account_id);
    assert_eq!(close.order_side, OrderSide::Sell);
    assert_eq!(close.last_qty, Quantity::from(initial_qty + 2));

    let close_px = match (explicit_close, option) {
        (true, _) => "7.25",
        (false, true) => "11.00",
        (false, false) => "2.00",
    };

    assert_eq!(close.last_px, Price::from(close_px));
    assert_eq!(close.liquidity_side, LiquiditySide::Taker);
    let cache = cache.borrow();
    assert_eq!(
        cache
            .positions_open(None, Some(&instrument.id()), None, None, None)
            .len(),
        0
    );
    let positions = cache.positions(None, Some(&instrument.id()), None, None, None);
    assert_eq!(positions.len(), 1);
    assert_eq!(positions[0].side, PositionSide::Flat);
    assert_eq!(positions[0].quantity, Quantity::from(0));
}

#[rstest]
fn test_expiration_bar_settles_at_first_trade_tick() {
    let expiry = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let instrument =
        InstrumentAny::FuturesContract(futures_contract_es(Some(0.into()), Some(expiry)));
    let account_id = AccountId::from("ACCOUNT-001");
    let (mut engine, _cache, saved) = bracket_margin_engine(
        &instrument,
        account_id,
        OmsType::Netting,
        BookType::L1_MBP,
        OrderMatchingEngineConfig {
            bar_execution: true,
            ..Default::default()
        },
    );
    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("4.00"),
        Price::from("5.00"),
        Quantity::from(10),
        Quantity::from(10),
        1.into(),
        1.into(),
    ));
    let mut opening = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(1))
        .submit(true)
        .build();
    engine.process_order(&mut opening, account_id);
    clear_order_event_handler_messages(&saved);

    // No orders are working, but expiration still settles on the bar's first trade tick
    let bar_type = BarType::from(format!("{}-1-MINUTE-LAST-EXTERNAL", instrument.id()).as_str());

    for (open, high, low, close, ts) in [
        ("5.00", "5.50", "4.50", "5.25", UnixNanos::from(2)),
        ("6.00", "8.00", "5.00", "7.00", expiry),
    ] {
        engine.process_bar(&Bar::new(
            bar_type,
            Price::from(open),
            Price::from(high),
            Price::from(low),
            Price::from(close),
            Quantity::from(4),
            ts,
            ts,
        ));
    }

    let events = get_order_event_handler_messages(&saved);
    let [OrderEventAny::Accepted(_), OrderEventAny::Filled(close)] = events.as_slice() else {
        panic!("Expected expiration settlement, received {events:?}");
    };

    assert!(close.client_order_id.as_str().starts_with("EXPIRATION-"));
    assert_eq!(close.order_side, OrderSide::Sell);
    assert_eq!(close.last_qty, Quantity::from(1));
    assert_eq!(close.last_px, Price::from("6.00"));
}

#[rstest]
fn test_expiration_waits_for_position_after_order_acknowledgement(
    #[values(false, true)] option: bool,
    #[values(1, 2)] fill_qty: u64,
) {
    let expiry = UnixNanos::from(2_000_000_000_000_000_000_u64);

    let instrument = if option {
        InstrumentAny::OptionContract(option_contract(
            InstrumentId::from("SPX.OPRA"),
            "OPRA",
            expiry,
            OptionKind::Call,
            SettlementType::Cash,
        ))
    } else {
        InstrumentAny::FuturesContract(futures_contract_es(Some(0.into()), Some(expiry)))
    };

    let account_id = AccountId::from("ACCOUNT-001");
    let (mut engine, cache, saved) = bracket_margin_engine(
        &instrument,
        account_id,
        OmsType::Netting,
        BookType::L1_MBP,
        OrderMatchingEngineConfig::default(),
    );

    if option {
        let underlying = InstrumentAny::IndexInstrument(underlying_index("OPRA"));
        cache
            .borrow_mut()
            .add_instrument(underlying.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_index_price(IndexPriceUpdate::new(
                underlying.id(),
                Price::from("160.00"),
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("4.00"),
        Price::from("5.00"),
        Quantity::from(10),
        Quantity::from(10),
        1.into(),
        1.into(),
    ));
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("FINAL-TICK"))
        .side(OrderSide::Buy)
        .price(Price::from("3.00"))
        .quantity(Quantity::from(2))
        .submit(true)
        .build();
    engine.process_order(&mut order, account_id);
    clear_order_event_handler_messages(&saved);
    let queued = Rc::new(RefCell::new(Vec::new()));
    let handler_events = queued.clone();
    engine.set_event_handler(Rc::new(move |event| {
        handler_events.borrow_mut().push(event);
    }));

    engine.process_quote_tick(&QuoteTick::new(
        instrument.id(),
        Price::from("2.00"),
        Price::from("3.00"),
        Quantity::from(10),
        Quantity::from(fill_qty),
        expiry,
        expiry,
    ));
    let events = std::mem::take(&mut *queued.borrow_mut());

    let expected_types = if fill_qty == 1 {
        vec![OrderEventType::Filled, OrderEventType::Canceled]
    } else {
        vec![OrderEventType::Filled]
    };

    assert_eq!(
        events
            .iter()
            .map(OrderEventAny::event_type)
            .collect::<Vec<_>>(),
        expected_types
    );

    for event in &events {
        cache.borrow_mut().update_order(event).unwrap();
    }

    engine.process_instrument_expiration(expiry);
    assert!(!engine.is_expiration_processed());
    assert!(queued.borrow().is_empty());
    assert_eq!(
        cache
            .borrow()
            .order(&order.client_order_id())
            .unwrap()
            .filled_qty(),
        Quantity::from(fill_qty)
    );

    let OrderEventAny::Filled(mut fill) = events[0].clone() else {
        unreachable!()
    };

    let position_id = PositionId::new(format!("{}-{}", instrument.id(), order.strategy_id()));
    fill.position_id = Some(position_id);
    let position = Position::new(&instrument, fill);
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    engine.process_instrument_expiration(expiry);
    let settlement = std::mem::take(&mut *queued.borrow_mut());

    let [OrderEventAny::Accepted(_), OrderEventAny::Filled(close)] = settlement.as_slice() else {
        panic!("Expected settlement after position acknowledgement, received {settlement:?}");
    };

    assert_eq!(close.order_side, OrderSide::Sell);
    assert_eq!(close.last_qty, Quantity::from(fill_qty));
    assert_eq!(
        close.last_px,
        Price::from(if option { "11.00" } else { "2.00" })
    );
    apply_queued_events(settlement);
    engine.process_instrument_expiration(expiry);
    assert!(engine.is_expiration_processed());
    assert!(queued.borrow().is_empty());
    assert_eq!(
        cache.borrow().position(&position_id).unwrap().side,
        PositionSide::Flat
    );
}

#[rstest]
fn test_expiration_settles_deferred_virtual_hedging_reversal() {
    let expiry = UnixNanos::from(2_000_000_000_000_000_000_u64);
    let instrument =
        InstrumentAny::FuturesContract(futures_contract_es(Some(0.into()), Some(expiry)));
    let account_id = AccountId::from("ACCOUNT-001");

    let (mut engine, cache, saved) = bracket_margin_engine(
        &instrument,
        account_id,
        OmsType::Hedging,
        BookType::L2_MBP,
        OrderMatchingEngineConfig {
            use_position_ids: false,
            ..Default::default()
        },
    );

    engine
        .process_order_book_delta(&book_delta(
            &instrument,
            BookAction::Add,
            OrderSide::Sell,
            "5.00",
            "10",
            1,
        ))
        .unwrap();
    let mut opening = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("OPEN"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(2))
        .submit(true)
        .build();
    engine.process_order(&mut opening, account_id);
    let source = cache.borrow().positions_open(None, None, None, None, None)[0].id;
    assert!(source.is_virtual());
    let mut reversal = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("REVERSAL"))
        .side(OrderSide::Sell)
        .price(Price::from("3.00"))
        .quantity(Quantity::from(4))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(reversal.clone(), Some(source), None, false)
        .unwrap();
    engine.process_order(&mut reversal, account_id);
    clear_order_event_handler_messages(&saved);
    let queued = Rc::new(RefCell::new(Vec::new()));
    let handler_events = queued.clone();
    engine.set_event_handler(Rc::new(move |event| {
        handler_events.borrow_mut().push(event);
    }));

    let deltas = [("4.00", "3", 2), ("3.00", "1", 3)]
        .into_iter()
        .map(|(px, qty, id)| {
            let mut delta = book_delta(&instrument, BookAction::Add, OrderSide::Buy, px, qty, id);
            delta.ts_init = expiry;
            delta
        })
        .collect();

    engine
        .process_order_book_deltas(&OrderBookDeltas::new(instrument.id(), deltas))
        .unwrap();
    let events = std::mem::take(&mut *queued.borrow_mut());
    assert_eq!(
        events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill.last_qty),
                _ => None,
            })
            .collect::<Vec<_>>(),
        vec![Quantity::from(3), Quantity::from(1)]
    );
    assert!(!engine.is_expiration_processed());
    apply_queued_events(events);
    let destination = cache.borrow().positions_open(None, None, None, None, None)[0].id;
    assert_ne!(source, destination);
    assert_eq!(
        cache.borrow().position(&source).unwrap().side,
        PositionSide::Flat
    );
    assert_eq!(
        cache.borrow().position(&destination).unwrap().side,
        PositionSide::Short
    );
    assert_eq!(
        cache.borrow().position(&destination).unwrap().quantity,
        Quantity::from(2)
    );
    engine.process_instrument_expiration(expiry);
    assert!(engine.is_expiration_processed());
    let settlement = std::mem::take(&mut *queued.borrow_mut());

    let [OrderEventAny::Accepted(_), OrderEventAny::Filled(close)] = settlement.as_slice() else {
        panic!("Expected reversal settlement, received {settlement:?}");
    };

    assert_eq!(close.order_side, OrderSide::Buy);
    assert_eq!(close.last_qty, Quantity::from(2));
    assert_eq!(close.last_px, Price::from("5.00"));
    apply_queued_events(settlement);
    engine.process_instrument_expiration(expiry);
    assert!(queued.borrow().is_empty());
    assert_eq!(
        cache
            .borrow()
            .positions_open(None, None, None, None, None)
            .len(),
        0
    );
}

fn apply_queued_events(events: Vec<OrderEventAny>) {
    for event in events {
        msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
    }
}
