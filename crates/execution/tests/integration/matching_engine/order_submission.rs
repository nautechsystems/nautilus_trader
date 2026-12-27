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
    events::order::spec::OrderExpiredSpec, orders::stubs::OrderFilledTestBuilder,
};

use super::*;

#[rstest]
#[case::long(OrderSide::Buy, ["998.00", "996.00", "1100.00", "1002.00", "990.00", "995.00"])]
#[case::short(OrderSide::Sell, ["1002.00", "1004.00", "900.00", "1010.00", "998.00", "1005.00"])]
fn test_bar_bracket_keeps_take_profit_after_stop_rejection(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] side: OrderSide,
    #[case] prices: [&str; 6],
    #[values(
        (ContingencyType::Oco, false),
        (ContingencyType::Oco, true),
        (ContingencyType::Ouo, false),
        (ContingencyType::Ouo, true)
    )]
    exits: (ContingencyType, bool),
    #[values(false, true)] deferred: bool,
    #[values(false, true)] reject_stop_orders: bool,
) {
    let [entry_price, stop_price, take_profit_price, high, low, close] = prices;
    let (contingency, take_profit_first) = exits;
    let instrument = instrument_eth_usdt;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_position(cache.clone(), instrument.clone());

    let config = OrderMatchingEngineConfig {
        reject_stop_orders,
        bar_adaptive_high_low_ordering: true,
        ..Default::default()
    };

    let mut engine = get_order_matching_engine(
        instrument.clone(),
        None,
        Some(cache.clone()),
        Some(AccountType::Margin),
        Some(config),
    );
    let entry_id = ClientOrderId::from(BRACKET_ENTRY_ID);
    let stop_id = ClientOrderId::from(BRACKET_SL_ID);
    let take_profit_id = ClientOrderId::from(BRACKET_TP_ID);
    let orders = bar_bracket_orders(
        &instrument,
        side,
        [entry_price, stop_price, take_profit_price],
        contingency,
        take_profit_first,
        TimeInForce::Gtc,
    );
    submit_orders(&mut engine, account_id, orders.to_vec());
    clear_order_event_handler_messages(&handler);

    let bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-15-MINUTE-LAST-EXTERNAL"),
        open: Price::from("1000.00"),
        high: Price::from(high),
        low: Price::from(low),
        close: Price::from(close),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_bar(&bar);
    });

    let events = get_order_event_handler_messages(&handler);

    let rejections: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Rejected(event) => Some(event),
            _ => None,
        })
        .collect();

    {
        let cache = cache.borrow();
        let entry = cache.order(&entry_id).unwrap();
        let stop = cache.order(&stop_id).unwrap();
        let take_profit = cache.order(&take_profit_id).unwrap();
        assert_eq!(entry.status(), OrderStatus::Filled);
        assert_eq!(entry.filled_qty(), Quantity::from("1.000"));
        assert_eq!(entry.avg_px(), Some(Price::from(entry_price).as_decimal()));
        assert_eq!(take_profit.filled_qty(), Quantity::from("0.000"));

        if reject_stop_orders {
            assert_eq!(stop.status(), OrderStatus::Rejected);
            assert_eq!(stop.filled_qty(), Quantity::from("0.000"));
            assert_eq!(take_profit.status(), OrderStatus::Accepted);
            assert_eq!(rejections.len(), 1);
            assert_eq!(rejections[0].client_order_id, stop_id);

            let (bid, ask) = match side {
                OrderSide::Buy => (low, entry_price),
                OrderSide::Sell => (entry_price, high),
            };

            assert_eq!(
                rejections[0].reason,
                format!(
                    "STOP_MARKET {} order stop px of {stop_price} was in the market: bid={bid}, ask={ask}, but rejected because of configuration",
                    side.opposite(),
                ),
            );
        } else {
            assert_eq!(stop.status(), OrderStatus::Filled);
            assert_eq!(stop.filled_qty(), Quantity::from("1.000"));
            assert_eq!(stop.avg_px(), Some(Price::from(stop_price).as_decimal()));
            assert_eq!(take_profit.status(), OrderStatus::Canceled);
            assert!(rejections.is_empty());
        }
    }

    if reject_stop_orders {
        let price = Price::from(take_profit_price);

        let quote = QuoteTick::new(
            instrument.id(),
            price,
            price,
            Quantity::from("2.000"),
            Quantity::from("3.000"),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(2_000_000_000),
        );
        run_with_dispatch(&mut engine, deferred, |engine| {
            engine.process_quote_tick(&quote);
        });

        let cache = cache.borrow();
        let take_profit = cache.order(&take_profit_id).unwrap();
        assert_eq!(take_profit.status(), OrderStatus::Filled);
        assert_eq!(take_profit.filled_qty(), Quantity::from("1.000"));
        assert_eq!(take_profit.avg_px(), Some(price.as_decimal()));
        assert!(
            cache
                .positions_open(None, Some(&instrument.id()), None, None, None)
                .is_empty()
        );
        assert_eq!(
            cache.order(&stop_id).unwrap().status(),
            OrderStatus::Rejected
        );
    }
}

#[rstest]
fn test_oco_exit_does_not_cancel_rejected_sibling_during_deferred_dispatch(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(TimeInForce::Gtc, TimeInForce::Ioc, TimeInForce::Fok)] take_profit_tif: TimeInForce,
) {
    let instrument = instrument_eth_usdt;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_position(cache.clone(), instrument.clone());
    let mut engine = get_order_matching_engine(
        instrument.clone(),
        None,
        Some(cache.clone()),
        Some(AccountType::Margin),
        None,
    );
    let orders = bar_bracket_orders(
        &instrument,
        OrderSide::Buy,
        ["1500.00", "100.00", "3000.00"],
        ContingencyType::Oco,
        false,
        take_profit_tif,
    );
    submit_orders(&mut engine, account_id, orders.to_vec());
    clear_order_event_handler_messages(&handler);

    let bar = Bar {
        bar_type: BarType::from("ETHUSDT-PERP.BINANCE-15-MINUTE-LAST-EXTERNAL"),
        open: Price::from("2000.00"),
        high: Price::from("3100.00"),
        low: Price::from("90.00"),
        close: Price::from("3001.00"),
        volume: Quantity::from("100.000"),
        ts_event: UnixNanos::from(1_000_000_000),
        ts_init: UnixNanos::from(1_000_000_000),
    };

    run_with_dispatch(&mut engine, true, |engine| {
        engine.process_bar(&bar);
    });

    let events = get_order_event_handler_messages(&handler);
    let stop_events: Vec<_> = events
        .iter()
        .filter(|event| event.client_order_id() == ClientOrderId::from(BRACKET_SL_ID))
        .map(OrderEventAny::event_type)
        .collect();
    let cache = cache.borrow();
    let entry = cache.order(&ClientOrderId::from(BRACKET_ENTRY_ID)).unwrap();
    let stop = cache.order(&ClientOrderId::from(BRACKET_SL_ID)).unwrap();
    let take_profit = cache.order(&ClientOrderId::from(BRACKET_TP_ID)).unwrap();
    assert_eq!(stop_events, vec![OrderEventType::Rejected]);
    assert_eq!(entry.status(), OrderStatus::Filled);
    assert_eq!(entry.filled_qty(), Quantity::from("1.000"));
    assert_eq!(entry.avg_px(), Some(dec!(1500)));
    assert_eq!(stop.status(), OrderStatus::Rejected);
    assert_eq!(stop.filled_qty(), Quantity::from("0.000"));

    let (status, filled_qty, avg_px, open_positions) = match take_profit_tif {
        TimeInForce::Gtc => (OrderStatus::Filled, "1.000", Some(dec!(3000)), 0),
        TimeInForce::Ioc | TimeInForce::Fok => (OrderStatus::Canceled, "0.000", None, 1),
        _ => unreachable!("Only GTC, IOC, and FOK are tested"),
    };

    assert_eq!(take_profit.status(), status);
    assert_eq!(take_profit.filled_qty(), Quantity::from(filled_qty));
    assert_eq!(take_profit.avg_px(), avg_px);
    assert_eq!(
        cache
            .positions_open(None, Some(&instrument.id()), None, None, None)
            .len(),
        open_positions,
    );
}

#[rstest]
fn test_oto_exit_rejection_exception_requires_rejected_same_parent_sibling(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(ContingencyType::Oco, ContingencyType::Ouo)] contingency: ContingencyType,
    #[values(None, Some(BRACKET_ENTRY_ID), Some("OTHER-ENTRY"))] sibling_parent: Option<&str>,
    #[values(
        OrderStatus::Rejected,
        OrderStatus::Canceled,
        OrderStatus::Expired,
        OrderStatus::Filled
    )]
    sibling_status: OrderStatus,
) {
    let instrument = instrument_eth_usdt;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let mut engine = get_order_matching_engine(
        instrument.clone(),
        None,
        Some(cache.clone()),
        Some(AccountType::Margin),
        None,
    );
    let [mut parent, _, mut arriving] = bar_bracket_orders(
        &instrument,
        OrderSide::Buy,
        ["1500.00", "100.00", "3000.00"],
        contingency,
        false,
        TimeInForce::Gtc,
    );
    let parent_venue_order_id = VenueOrderId::new("V-BRACKET-ENTRY");
    let accepted = TestOrderEventStubs::accepted(&parent, account_id, parent_venue_order_id);
    parent.apply(accepted).unwrap();
    let filled = OrderFilledTestBuilder::new(&parent, &instrument)
        .liquidity_side(LiquiditySide::Maker)
        .build();
    parent.apply(filled).unwrap();

    let OrderEventAny::Filled(fill) = parent.last_event() else {
        panic!("Expected the parent fill");
    };

    let position = Position::new(&instrument, fill.clone());
    cache
        .borrow_mut()
        .add_position(&position, OmsType::Netting)
        .unwrap();
    let sibling_id = ClientOrderId::from(BRACKET_SL_ID);
    let mut sibling = OrderTestBuilder::new(OrderType::Limit);
    sibling
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("3100.00"))
        .client_order_id(sibling_id)
        .contingency_type(contingency)
        .linked_order_ids(vec![arriving.client_order_id()])
        .submit(true);

    if let Some(parent_id) = sibling_parent {
        sibling.parent_order_id(ClientOrderId::from(parent_id));
    }

    let mut sibling = sibling.build();

    match sibling_status {
        OrderStatus::Rejected => {
            let event = OrderRejectedSpec::builder()
                .client_order_id(sibling_id)
                .reason(Ustr::from("Rejected exit"))
                .build();
            sibling.apply(OrderEventAny::Rejected(event)).unwrap();
        }
        OrderStatus::Canceled => {
            sibling = TestOrderStubs::make_accepted_order(&sibling);
            let event =
                TestOrderEventStubs::canceled(&sibling, account_id, sibling.venue_order_id());
            sibling.apply(event).unwrap();
        }
        OrderStatus::Expired => {
            sibling = TestOrderStubs::make_accepted_order(&sibling);
            let event = OrderExpiredSpec::builder()
                .client_order_id(sibling_id)
                .build();
            sibling.apply(OrderEventAny::Expired(event)).unwrap();
        }
        OrderStatus::Filled => {
            sibling =
                TestOrderStubs::make_filled_order(&sibling, &instrument, LiquiditySide::Maker);
        }
        _ => unreachable!(),
    }

    cache_order(&cache, &parent);
    cache_order(&cache, &sibling);
    engine.process_order(&mut arriving, account_id);

    let expected = match (contingency, sibling_status, sibling_parent) {
        (_, OrderStatus::Rejected, Some(BRACKET_ENTRY_ID)) => OrderStatus::Accepted,
        (ContingencyType::Oco, OrderStatus::Filled, _) => OrderStatus::Canceled,
        _ => OrderStatus::Rejected,
    };

    let events = get_order_event_handler_messages(&handler);
    let event_types: Vec<_> = events.iter().map(OrderEventAny::event_type).collect();

    let event_type = match expected {
        OrderStatus::Accepted => OrderEventType::Accepted,
        OrderStatus::Canceled => OrderEventType::Canceled,
        OrderStatus::Rejected => OrderEventType::Rejected,
        _ => unreachable!(),
    };

    assert_eq!(event_types, vec![event_type]);
    assert_eq!(events[0].client_order_id(), arriving.client_order_id());
    assert_eq!(
        cache
            .borrow()
            .order(&arriving.client_order_id())
            .unwrap()
            .status(),
        expected
    );
    assert_eq!(
        cache.borrow().order(&sibling_id).unwrap().status(),
        sibling_status
    );

    if expected == OrderStatus::Rejected {
        assert_eq!(
            events[0].message(),
            Some(Ustr::from(
                format!("Contingent order {sibling_id} already closed").as_str()
            ))
        );
    }
}

#[rstest]
#[case::sell(OrderSide::Sell, "1500.00")]
#[case::buy(OrderSide::Buy, "1501.00")]
fn test_amendment_that_fills_order_cancels_linked_order_once(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] side: OrderSide,
    #[case] marketable_price: &str,
    #[values(ContingencyType::Oco, ContingencyType::Ouo)] contingency: ContingencyType,
    #[values(false, true)] deferred: bool,
) {
    let (mut engine, _cache, handler) = linked_order_engine(&instrument_eth_usdt);
    let [amended_id, linked_id] = ["LINKED-1", "LINKED-2"].map(ClientOrderId::from);
    let orders = [(amended_id, linked_id), (linked_id, amended_id)].map(|(id, sibling_id)| {
        linked_order(OrderType::Limit, &instrument_eth_usdt, side, id)
            .contingency_type(contingency)
            .linked_order_ids(vec![sibling_id])
            .build()
    });
    submit_orders(&mut engine, account_id, orders.to_vec());
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_order(
            &instrument_eth_usdt,
            amended_id,
            None,
            Some(marketable_price),
        );
        engine.process_modify(&modify, account_id);
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, amended_id),
        vec![OrderEventType::Updated, OrderEventType::Filled]
    );
    assert_eq!(
        event_types_for(&events, linked_id),
        vec![OrderEventType::Canceled]
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum EndAgain {
    Cancel,
    CancelAll,
}

// An order which has ended is not found, whether or not the cache shows its end yet
#[rstest]
fn test_order_ends_once(
    instrument_eth_usdt: InstrumentAny,
    #[values(
        OrderEventType::Canceled,
        OrderEventType::Expired,
        OrderEventType::Filled
    )]
    end: OrderEventType,
    #[values(EndAgain::Cancel, EndAgain::CancelAll)] again: EndAgain,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, _cache, handler) = linked_order_engine(instrument);
    let id = ClientOrderId::from("ENDS-ONCE");
    let order = linked_order(OrderType::Limit, instrument, OrderSide::Sell, id)
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(1_000))
        .build();
    let account_id = order.account_id().unwrap();
    let after_expiry = UnixNanos::from(1_001);
    let cancel = cancel_bracket_order(instrument, id.as_str());
    let cancel_all = cancel_all_orders(instrument);
    submit_orders(&mut engine, account_id, vec![order]);
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        match end {
            OrderEventType::Canceled => engine.process_cancel(&cancel, account_id),
            OrderEventType::Expired => engine.iterate(after_expiry, AggressorSide::NoAggressor),
            _ => engine.process_quote_tick(&linked_order_quote(instrument, "1510.00", "1511.00")),
        }

        match again {
            EndAgain::Cancel => engine.process_cancel(&cancel, account_id),
            EndAgain::CancelAll => engine.process_cancel_all(&cancel_all, account_id),
        }
    });

    let mut expected = vec![end];
    if again == EndAgain::Cancel {
        expected.push(OrderEventType::CancelRejected);
    }
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(event_types_for(&events, id), expected);
    assert!(!engine.order_exists(id));
}

#[derive(Clone, Copy, Debug)]
enum ZeroSizeEnd {
    Cancel,
    CancelAll,
    Amend,
    Expire,
    LinkedFill,
}

// The quote quantity rounds to zero in base, so the order rests with nothing to fill
#[rstest]
fn test_order_sized_to_zero_rests_until_it_ends(
    instrument_eth_usdt: InstrumentAny,
    #[values(
        ZeroSizeEnd::Cancel,
        ZeroSizeEnd::CancelAll,
        ZeroSizeEnd::Amend,
        ZeroSizeEnd::Expire,
        ZeroSizeEnd::LinkedFill
    )]
    end: ZeroSizeEnd,
    #[values(false, true)] restored: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = linked_order_engine(instrument);
    let ids = ["LINKED-1", "LINKED-2"].map(ClientOrderId::from);
    let [id, linked_id] = ids;
    let order = linked_order(OrderType::Limit, instrument, OrderSide::Sell, id)
        .quantity(Quantity::from("0.100"))
        .quote_quantity(true)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![linked_id])
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(1_000))
        .build();
    let linked = linked_order(OrderType::Limit, instrument, OrderSide::Sell, linked_id)
        .price(Price::from("1505.00"))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![id])
        .build();
    let account_id = order.account_id().unwrap();
    submit_orders(&mut engine, account_id, vec![order, linked]);
    let quantity = cache.borrow().order(&id).map(|order| order.quantity());
    assert_eq!(quantity, Some(Quantity::from("0.000")));

    if restored {
        engine.reset();

        for id in ids {
            let cached = cache.borrow().order_owned(&id).unwrap();
            engine.restore_open_order(&cached, account_id);
        }
    }

    assert!(engine.order_exists(id));
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| match end {
        ZeroSizeEnd::Cancel => {
            engine.process_cancel(&cancel_bracket_order(instrument, id.as_str()), account_id);
        }
        ZeroSizeEnd::CancelAll => {
            engine.process_cancel_all(&cancel_all_orders(instrument), account_id);
        }
        ZeroSizeEnd::Amend => {
            let modify = modify_order(instrument, id, None, Some("1512.00"));
            engine.process_modify(&modify, account_id);
        }
        ZeroSizeEnd::Expire => engine.iterate(UnixNanos::from(1_001), AggressorSide::NoAggressor),
        ZeroSizeEnd::LinkedFill => {
            engine.process_quote_tick(&linked_order_quote(instrument, "1506.00", "1507.00"));
        }
    });

    let expected = match end {
        ZeroSizeEnd::Amend => vec![OrderEventType::Updated, OrderEventType::Canceled],
        ZeroSizeEnd::Expire => vec![OrderEventType::Expired],
        _ => vec![OrderEventType::Canceled],
    };
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(event_types_for(&events, id), expected);
    assert!(!engine.order_exists(id));
}

// An order sized to zero follows its linked order like any other
#[rstest]
fn test_order_sized_to_zero_takes_remainder_of_linked_order(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = bracket_engine(instrument, engine_config());
    let [id, linked_id] = ["LINKED-1", "LINKED-2"].map(ClientOrderId::from);
    let order = linked_order(OrderType::Limit, instrument, OrderSide::Buy, id)
        .quantity(Quantity::from("0.100"))
        .quote_quantity(true)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![linked_id])
        .build();
    let linked = linked_order(OrderType::Limit, instrument, OrderSide::Buy, linked_id)
        .price(Price::from("1495.00"))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![id])
        .build();
    submit_orders(&mut engine, account_id, vec![order, linked]);
    let quantity = cache.borrow().order(&id).map(|order| order.quantity());
    assert_eq!(quantity, Some(Quantity::from("0.000")));
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(engine, instrument, OrderSide::Sell, "1495.00", "0.400", 1);
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, linked_id),
        vec![OrderEventType::Filled]
    );
    assert_eq!(event_types_for(&events, id), vec![OrderEventType::Updated]);
    assert!(engine.order_exists(id));
    let quantity = cache.borrow().order(&id).map(|order| order.quantity());
    assert_eq!(quantity, Some(Quantity::from("0.600")));
}

#[derive(Clone, Copy, Debug)]
enum AfterEnd {
    Cancel,
    CancelAll,
    Modify,
}

// The mark triggers a stop which finds no ask: with a quote quantity it cannot be sized and is
// rejected, and with a base quantity it is canceled. The second mark time is its expire time
#[rstest]
fn test_stop_triggered_without_market_leaves_book(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] quote_quantity: bool,
    #[values(999, 1_000)] mark_time: u64,
    #[values(AfterEnd::Cancel, AfterEnd::CancelAll, AfterEnd::Modify)] after: AfterEnd,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = bracket_engine(instrument, engine_config());
    let id = ClientOrderId::from("NO-MARKET");
    let stop = linked_order(OrderType::StopMarket, instrument, OrderSide::Buy, id)
        .quantity(Quantity::from("3000.000"))
        .quote_quantity(quote_quantity)
        .trigger_type(TriggerType::MarkPrice)
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(1_000))
        .build();

    run_with_dispatch(&mut engine, deferred, |engine| {
        submit_orders(engine, account_id, vec![stop]);
        engine.process_mark_price(&mark_price(instrument, "1500.00", mark_time));

        match after {
            AfterEnd::Cancel => {
                engine.process_cancel(&cancel_bracket_order(instrument, id.as_str()), account_id);
            }
            AfterEnd::CancelAll => {
                engine.process_cancel_all(&cancel_all_orders(instrument), account_id);
            }
            AfterEnd::Modify => {
                let modify = modify_order(instrument, id, Some("2000.000"), None);
                engine.process_modify(&modify, account_id);
            }
        }
    });

    let end = if quote_quantity {
        OrderEventType::Rejected
    } else {
        OrderEventType::Canceled
    };
    let mut expected = vec![OrderEventType::Accepted, end];
    match after {
        AfterEnd::Cancel => expected.push(OrderEventType::CancelRejected),
        AfterEnd::CancelAll => {}
        AfterEnd::Modify => expected.push(OrderEventType::ModifyRejected),
    }
    let events = get_order_event_handler_messages(&handler);
    assert_eq!(event_types_for(&events, id), expected);
    assert!(!engine.order_exists(id));
    assert!(cache.borrow().order(&id).unwrap().is_closed());
}

// A rejection cannot follow a fill, so the cache would show the order open for good
#[rstest]
fn test_partly_filled_stop_without_market_is_canceled(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = bracket_engine(instrument, engine_config());
    let id = ClientOrderId::from("PARTLY-FILLED");
    let stop = linked_order(OrderType::StopMarket, instrument, OrderSide::Buy, id)
        .trigger_type(TriggerType::MarkPrice)
        .build();

    run_with_dispatch(&mut engine, deferred, |engine| {
        submit_orders(engine, account_id, vec![stop]);
        engine
            .process_order_book_delta(&book_delta(
                instrument,
                BookAction::Add,
                OrderSide::Sell,
                "1500.00",
                "0.400",
                1,
            ))
            .unwrap();
        engine.process_mark_price(&mark_price(instrument, "1500.00", 1));
        // The stop stays triggered, and matches again once the ask has gone
        engine
            .process_order_book_delta(&book_delta(
                instrument,
                BookAction::Delete,
                OrderSide::Sell,
                "1500.00",
                "0.000",
                1,
            ))
            .unwrap();
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, id),
        vec![
            OrderEventType::Accepted,
            OrderEventType::Filled,
            OrderEventType::Canceled
        ]
    );
    assert!(!engine.order_exists(id));
    let cache = cache.borrow();
    let cached = cache.order(&id).unwrap();
    assert_eq!(cached.status(), OrderStatus::Canceled);
    assert_eq!(cached.filled_qty(), Quantity::from("0.400"));
}

// Closing the position resizes the order to what it filled, which leaves no remainder to rest
#[rstest]
fn test_market_to_limit_which_closes_position_does_not_rest(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = linked_order_engine(instrument);
    let [entry_id, exit_id] = ["ENTRY", "EXIT"].map(ClientOrderId::from);
    let entry = linked_order(OrderType::Market, instrument, OrderSide::Buy, entry_id).build();
    let exit = OrderTestBuilder::new(OrderType::MarketToLimit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("2.000"))
        .reduce_only(true)
        .client_order_id(exit_id)
        .submit(true)
        .build();
    submit_orders(&mut engine, account_id, vec![entry]);

    run_with_dispatch(&mut engine, deferred, |engine| {
        submit_orders(engine, account_id, vec![exit]);
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, exit_id),
        vec![
            OrderEventType::Updated,
            OrderEventType::Updated,
            OrderEventType::Filled
        ]
    );
    assert!(!engine.order_exists(exit_id));
    let cache = cache.borrow();
    let exit = cache.order(&exit_id).unwrap();
    assert_eq!(exit.status(), OrderStatus::Filled);
    assert_eq!(exit.filled_qty(), Quantity::from("1.000"));
}

// The last fill is not applied yet, so the cache still shows the order partly filled. It also
// shows the reduce-only order at its first quantity, and not at the one its last fill left it
#[rstest]
#[case::sized_to_position("1.000", false, &[OrderEventType::Filled])]
#[case::resized_to_position("2.000", true, &[OrderEventType::Updated, OrderEventType::Filled])]
fn test_restore_skips_filled_order_cached_as_partly_filled(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] quantity: &str,
    #[case] reduce_only: bool,
    #[case] expected: &[OrderEventType],
) {
    let instrument = &instrument_eth_usdt;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_position(cache.clone(), instrument.clone());
    let mut engine = get_order_matching_engine_l2(
        instrument.clone(),
        None,
        Some(cache.clone()),
        Some(AccountType::Margin),
        Some(engine_config()),
    );
    let [entry_id, exit_id] = ["ENTRY", "EXIT"].map(ClientOrderId::from);
    let entry = linked_order(OrderType::Limit, instrument, OrderSide::Buy, entry_id).build();
    let exit = linked_order(OrderType::Limit, instrument, OrderSide::Sell, exit_id)
        .quantity(Quantity::from(quantity))
        .reduce_only(reduce_only)
        .build();
    submit_orders(&mut engine, account_id, vec![entry]);
    add_then_remove_liquidity(
        &mut engine,
        instrument,
        OrderSide::Sell,
        "1490.00",
        "1.000",
        1,
    );
    submit_orders(&mut engine, account_id, vec![exit]);
    add_then_remove_liquidity(
        &mut engine,
        instrument,
        OrderSide::Buy,
        "1510.00",
        "0.400",
        2,
    );
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, true, |engine| {
        add_then_remove_liquidity(engine, instrument, OrderSide::Buy, "1510.00", "2.000", 3);

        let cached = cache.borrow().order_owned(&exit_id).unwrap();
        assert_eq!(cached.filled_qty(), Quantity::from("0.400"));
        engine.restore_open_order(&cached, account_id);
        assert!(!engine.order_exists(exit_id));

        add_then_remove_liquidity(engine, instrument, OrderSide::Buy, "1510.00", "2.000", 4);
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(event_types_for(&events, exit_id), expected);
    let cache = cache.borrow();
    let exit = cache.order(&exit_id).unwrap();
    assert_eq!(exit.status(), OrderStatus::Filled);
    assert_eq!(exit.filled_qty(), Quantity::from("1.000"));
}

// Ending one of the two cancels the other, which the same operation then reaches itself. The
// expiry comes at the exact expire time, where the pass after matching expires the orders
#[rstest]
fn test_linked_orders_ended_together_end_once(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] liquidation: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, _cache, handler) = linked_order_engine(instrument);
    let ids = ["LINKED-1", "LINKED-2"].map(ClientOrderId::from);
    let orders = [(ids[0], ids[1]), (ids[1], ids[0])].map(|(id, sibling_id)| {
        linked_order(OrderType::Limit, instrument, OrderSide::Sell, id)
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![sibling_id])
            .time_in_force(TimeInForce::Gtd)
            .expire_time(UnixNanos::from(1_000))
            .build()
    });
    submit_orders(&mut engine, account_id, orders.to_vec());
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        if liquidation {
            let currency = instrument.settlement_currency();
            engine.liquidate_open_positions(UnixNanos::from(1), true, currency);
        } else {
            engine.iterate(UnixNanos::from(1_000), AggressorSide::NoAggressor);
        }
    });

    let events = get_order_event_handler_messages(&handler);

    for id in ids {
        assert_eq!(event_types_for(&events, id).len(), 1, "{events:?}");
        assert!(!engine.order_exists(id));
    }
}

// At the exact expire time the pass after matching expires the limit, which cancels the linked
// trailing stop the same pass reaches next
#[rstest]
#[case::sell(OrderSide::Sell, "1490.00", ("1480.00", "1481.00"))]
#[case::buy(OrderSide::Buy, "1511.00", ("1520.00", "1521.00"))]
fn test_canceled_trailing_stop_leaves_book(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] side: OrderSide,
    #[case] trigger_price: &str,
    #[case] through_trigger: (&str, &str),
    #[values(OrderType::TrailingStopMarket, OrderType::TrailingStopLimit)] order_type: OrderType,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, _cache, handler) = linked_order_engine(instrument);
    let [expiring_id, trailing_id] = ["LINKED-1", "LINKED-2"].map(ClientOrderId::from);
    let expiring = linked_order(OrderType::Limit, instrument, side, expiring_id)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![trailing_id])
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(1_000))
        .build();
    let trailing = linked_order(order_type, instrument, side, trailing_id)
        .trigger_price(Price::from(trigger_price))
        .trailing_offset(dec!(10))
        .trailing_offset_type(TrailingOffsetType::Price)
        .limit_offset(dec!(1))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![expiring_id])
        .build();
    submit_orders(&mut engine, account_id, vec![expiring, trailing]);
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.iterate(UnixNanos::from(1_000), AggressorSide::NoAggressor);
        let (bid, ask) = through_trigger;
        engine.process_quote_tick(&linked_order_quote(instrument, bid, ask));
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, expiring_id),
        vec![OrderEventType::Expired]
    );
    assert_eq!(
        event_types_for(&events, trailing_id),
        vec![OrderEventType::Canceled]
    );
    assert!(!engine.order_exists(trailing_id));
}

// A venue parks an exit on receipt, so a check before the one on its parent rejects it while it is
// parked. A cancel can follow that rejection before it is applied or after
#[rstest]
fn test_cancel_of_rejected_oto_child_is_refused(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, _cache, handler) = linked_order_engine(instrument);
    let [entry_id, exit_id] = ["LINKED-1", "LINKED-2"].map(ClientOrderId::from);
    let mut entry = linked_order(OrderType::Limit, instrument, OrderSide::Buy, entry_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![exit_id])
        .build();
    let mut exit = linked_order(OrderType::Limit, instrument, OrderSide::Sell, exit_id)
        .parent_order_id(entry_id)
        .build();
    // The entry names its exit, so the cache holds both before the venue receives either
    cache_order(&engine.cache, &exit);
    engine.process_order(&mut entry, account_id);
    engine.process_status(MarketStatusAction::Pause);
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        engine.process_order(&mut exit, account_id);
        engine.process_cancel(
            &cancel_bracket_order(instrument, exit_id.as_str()),
            account_id,
        );
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, exit_id),
        vec![OrderEventType::Rejected, OrderEventType::CancelRejected]
    );
}

fn cancel_all_orders(instrument: &InstrumentAny) -> CancelAllOrders {
    CancelAllOrders::new(
        TraderId::test_default(),
        Some(ClientId::from("CLIENT-001")),
        StrategyId::test_default(),
        instrument.id(),
        None,
        UUID4::new(),
        UnixNanos::default(),
        None,
        None,
    )
}

fn mark_price(instrument: &InstrumentAny, value: &str, timestamp: u64) -> MarkPriceUpdate {
    MarkPriceUpdate::new(
        instrument.id(),
        Price::from(value),
        UnixNanos::from(timestamp),
        UnixNanos::from(timestamp),
    )
}

// An engine quoting 1500.00 bid and 1501.00 ask
fn linked_order_engine(
    instrument: &InstrumentAny,
) -> (
    CachingEngine,
    Rc<RefCell<Cache>>,
    TypedIntoMessageSavingHandler<OrderEventAny>,
) {
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_position(cache.clone(), instrument.clone());
    let mut engine = get_order_matching_engine(
        instrument.clone(),
        None,
        Some(cache.clone()),
        Some(AccountType::Margin),
        None,
    );
    engine.process_quote_tick(&linked_order_quote(instrument, "1500.00", "1501.00"));
    (engine, cache, handler)
}

fn linked_order_quote(instrument: &InstrumentAny, bid: &str, ask: &str) -> QuoteTick {
    QuoteTick::new(
        instrument.id(),
        Price::from(bid),
        Price::from(ask),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    )
}

// A limit away from the market, or a stop which is already in it
fn linked_order(
    order_type: OrderType,
    instrument: &InstrumentAny,
    side: OrderSide,
    client_order_id: ClientOrderId,
) -> OrderTestBuilder {
    let (price, trigger_price) = match side {
        OrderSide::Sell => ("1510.00", "1505.00"),
        OrderSide::Buy => ("1490.00", "1495.00"),
    };
    let mut order = OrderTestBuilder::new(order_type);
    order
        .instrument_id(instrument.id())
        .side(side)
        .quantity(Quantity::from("1.000"))
        .price(Price::from(price))
        .trigger_price(Price::from(trigger_price))
        .client_order_id(client_order_id)
        .submit(true);
    order
}

fn bar_bracket_orders(
    instrument: &InstrumentAny,
    side: OrderSide,
    prices: [&str; 3],
    contingency: ContingencyType,
    take_profit_first: bool,
    take_profit_tif: TimeInForce,
) -> [OrderAny; 3] {
    let [entry_price, stop_price, take_profit_price] = prices;
    let entry_id = ClientOrderId::from(BRACKET_ENTRY_ID);
    let stop_id = ClientOrderId::from(BRACKET_SL_ID);
    let take_profit_id = ClientOrderId::from(BRACKET_TP_ID);

    let linked_order_ids = if take_profit_first {
        vec![take_profit_id, stop_id]
    } else {
        vec![stop_id, take_profit_id]
    };

    let entry = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(side)
        .quantity(Quantity::from("1.000"))
        .price(Price::from(entry_price))
        .client_order_id(entry_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(linked_order_ids)
        .submit(true)
        .build();
    let stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .side(side.opposite())
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from(stop_price))
        .reduce_only(true)
        .client_order_id(stop_id)
        .parent_order_id(entry_id)
        .contingency_type(contingency)
        .linked_order_ids(vec![take_profit_id])
        .submit(true)
        .build();
    let take_profit = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(side.opposite())
        .quantity(Quantity::from("1.000"))
        .price(Price::from(take_profit_price))
        .time_in_force(take_profit_tif)
        .reduce_only(true)
        .client_order_id(take_profit_id)
        .parent_order_id(entry_id)
        .contingency_type(contingency)
        .linked_order_ids(vec![stop_id])
        .submit(true)
        .build();
    [entry, stop, take_profit]
}

#[rstest]
fn test_process_order_rejects_reduce_only_when_support_is_disabled() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));

    let mut engine = OrderMatchingEngine::new(
        instrument.clone(),
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig::builder()
            .use_reduce_only(false)
            .build(),
    );
    let events = Rc::new(RefCell::new(Vec::new()));
    let events_handler = Rc::clone(&events);
    engine.set_event_handler(Rc::new(move |event| {
        events_handler.borrow_mut().push(event);
    }));

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .reduce_only(true)
        .submit(true)
        .build();

    cache_order(&cache, &order);
    engine.process_order(&mut order, AccountId::from("ACCOUNT-001"));

    let events = events.borrow();
    assert_eq!(events.len(), 1);

    let OrderEventAny::Rejected(rejected) = &events[0] else {
        panic!("Expected OrderRejected, was {:?}", events[0]);
    };

    assert_eq!(
        rejected.reason,
        "Reduce-only orders are not supported by this matching engine"
    );
}

#[rstest]
#[case(OrderType::Market)]
#[case(OrderType::MarketToLimit)]
fn test_market_collision_probes_and_fills_with_default_ack_config(#[case] order_type: OrderType) {
    let (mut engine, cache, venue_order_id) = collision_engine();
    assert!(!engine.config.use_market_order_acks);

    let quote = QuoteTick::new(
        engine.instrument.id(),
        Price::from("1499.00"),
        Price::from("1500.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    engine.process_quote_tick(&quote);
    let events = Rc::new(RefCell::new(Vec::new()));
    let events_handler = Rc::clone(&events);
    engine.set_event_handler(Rc::new(move |event| {
        events_handler.borrow_mut().push(event);
    }));

    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(engine.instrument.id())
        .client_order_id(ClientOrderId::from("O-CLAIMANT"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();

    cache_order(&cache, &order);
    engine.process_order(&mut order, AccountId::from("ACCOUNT-001"));

    assert!(
        !events
            .borrow()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Rejected(_)))
    );
    assert!(
        events
            .borrow()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Filled(_)))
    );
    assert!(cache.borrow().order_exists(&order.client_order_id()));
    assert_eq!(
        cache.borrow().client_order_id(&venue_order_id),
        Some(&ClientOrderId::from("O-OWNER"))
    );
    assert_eq!(
        cache.borrow().venue_order_id(&order.client_order_id()),
        Some(&VenueOrderId::from(format!("{}-1-2", engine.venue)))
    );
}

fn collision_engine() -> (OrderMatchingEngine, Rc<RefCell<Cache>>, VenueOrderId) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let cache = Rc::new(RefCell::new(Cache::default()));
    let venue_order_id = VenueOrderId::from(format!("{}-1-1", instrument.id().venue));
    cache
        .borrow_mut()
        .add_venue_order_id(&ClientOrderId::from("O-OWNER"), &venue_order_id, false)
        .unwrap();

    let engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        BookType::L1_MBP,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        Rc::clone(&cache),
        OrderMatchingEngineConfig::default(),
    );

    (engine, cache, venue_order_id)
}
