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
    events::order::spec::OrderExpiredSpec,
    instruments::{CryptoFuture, stubs::crypto_future_btcusdt},
    orders::stubs::OrderFilledTestBuilder,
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

#[derive(Clone, Copy, Debug)]
enum CancelsRemainder {
    InstrumentUpdate,
    Liquidation,
    Cancel,
    CancelAll,
}

// The amendment is not applied yet, so the cache still shows the quantity which has filled
#[rstest]
fn test_remainder_of_order_amended_above_its_fill_is_canceled(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(
        CancelsRemainder::InstrumentUpdate,
        CancelsRemainder::Liquidation,
        CancelsRemainder::Cancel,
        CancelsRemainder::CancelAll
    )]
    cancels: CancelsRemainder,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = bracket_engine(instrument, engine_config());
    let id = ClientOrderId::from("AMENDED");
    let order = linked_order(OrderType::Limit, instrument, OrderSide::Sell, id)
        .price(Price::from("1510.01"))
        .build();
    let order_account_id = order.account_id().unwrap();
    submit_orders(&mut engine, account_id, vec![order]);
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_order(instrument, id, Some("2.000"), None);
        engine.process_modify(&modify, account_id);
        add_then_remove_liquidity(engine, instrument, OrderSide::Buy, "1510.01", "1.000", 1);
        assert!(engine.order_exists(id));

        match cancels {
            CancelsRemainder::InstrumentUpdate => {
                let updated = crypto_perpetual_with_price_precision(instrument.clone(), 1, "0.1");
                engine.update_instrument(updated).unwrap();
            }
            CancelsRemainder::Liquidation => {
                let currency = instrument.settlement_currency();
                engine.liquidate_open_positions(UnixNanos::from(1), true, currency);
            }
            CancelsRemainder::Cancel => {
                let cancel = cancel_bracket_order(instrument, id.as_str());
                engine.process_cancel(&cancel, account_id);
            }
            CancelsRemainder::CancelAll => {
                engine.process_cancel_all(&cancel_all_orders(instrument), order_account_id);
            }
        }
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, id),
        vec![
            OrderEventType::Updated,
            OrderEventType::Filled,
            OrderEventType::Canceled
        ]
    );
    assert!(engine.get_open_orders().is_empty());
    let cache = cache.borrow();
    let cached = cache.order(&id).unwrap();
    assert_eq!(cached.status(), OrderStatus::Canceled);
    assert_eq!(cached.quantity(), Quantity::from("2.000"));
    assert_eq!(cached.filled_qty(), Quantity::from("1.000"));
}

// An amendment decides whether the order still fits the instrument, applied or not
#[rstest]
#[case::no_longer_fits("1.000", "1.001", &[OrderEventType::Updated, OrderEventType::Canceled])]
#[case::fits_again("1.001", "1.000", &[OrderEventType::Updated])]
fn test_instrument_update_checks_amended_quantity(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] quantity: &str,
    #[case] amended_quantity: &str,
    #[case] expected: &[OrderEventType],
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, _cache, handler) = linked_order_engine(instrument);
    let id = ClientOrderId::from("AMENDED");
    let order = linked_order(OrderType::Limit, instrument, OrderSide::Sell, id)
        .quantity(Quantity::from(quantity))
        .build();
    submit_orders(&mut engine, account_id, vec![order]);
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_order(instrument, id, Some(amended_quantity), None);
        engine.process_modify(&modify, account_id);
        let updated = crypto_perpetual_with_size_precision(instrument.clone(), 2, "0.01");
        engine.update_instrument(updated).unwrap();
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(event_types_for(&events, id), expected);
    assert_eq!(
        engine.order_exists(id),
        !expected.contains(&OrderEventType::Canceled)
    );
}

// The order is in the book, while the cache does not show it submitted yet
#[rstest]
fn test_instrument_update_cancels_order_cached_as_initialized(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = linked_order_engine(instrument);
    let id = ClientOrderId::from("INITIALIZED");
    let order = linked_order(OrderType::Limit, instrument, OrderSide::Sell, id)
        .price(Price::from("1510.01"))
        .submit(false)
        .build();

    run_with_dispatch(&mut engine, deferred, |engine| {
        submit_orders(engine, account_id, vec![order]);
        let updated = crypto_perpetual_with_price_precision(instrument.clone(), 1, "0.1");
        engine.update_instrument(updated).unwrap();
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, id),
        vec![OrderEventType::Accepted, OrderEventType::Canceled]
    );
    assert!(!engine.order_exists(id));
    assert_eq!(
        cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Canceled
    );
}

// Without a position ID, a reduce-only order belongs to the open position its remainder fits.
// Only the amendment makes it fit
#[rstest]
fn test_closing_position_cancels_reduce_only_order_amended_to_fit_it(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let cache = Rc::new(RefCell::new(Cache::default()));
    let handler = order_event_handler_with_cache(cache.clone());
    let mut engine = CachingEngine {
        engine: OrderMatchingEngine::new(
            instrument.clone(),
            1,
            FillModelHandle::default(),
            FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
            BookType::L1_MBP,
            OmsType::Hedging,
            AccountType::Margin,
            Rc::new(RefCell::new(VirtualClock::new())),
            cache.clone(),
            engine_config(),
        ),
        cache: cache.clone(),
    };
    engine.process_quote_tick(&linked_order_quote(instrument, "1500.00", "1501.00"));

    let [entry_id, resting_id, closing_id] =
        ["ENTRY", "RESTING", "CLOSING"].map(ClientOrderId::from);
    let entry = linked_order(OrderType::Market, instrument, OrderSide::Buy, entry_id).build();
    let OrderEventAny::Filled(fill) = OrderFilledTestBuilder::new(&entry, instrument)
        .position_id(PositionId::from("P-LONG"))
        .build()
    else {
        panic!("Expected the entry fill");
    };
    cache
        .borrow_mut()
        .add_position(&Position::new(instrument, fill), OmsType::Hedging)
        .unwrap();
    let resting = linked_order(OrderType::Limit, instrument, OrderSide::Sell, resting_id)
        .reduce_only(true)
        .build();
    let closing = linked_order(OrderType::Market, instrument, OrderSide::Sell, closing_id)
        .reduce_only(true)
        .build();
    submit_orders(&mut engine, account_id, vec![resting]);
    let modify = modify_order(instrument, resting_id, Some("1.500"), None);
    engine.process_modify(&modify, account_id);
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        let modify = modify_order(instrument, resting_id, Some("1.000"), None);
        engine.process_modify(&modify, account_id);
        submit_orders(engine, account_id, vec![closing]);
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, closing_id),
        vec![OrderEventType::Filled]
    );
    assert_eq!(
        event_types_for(&events, resting_id),
        vec![OrderEventType::Updated, OrderEventType::Canceled]
    );
    assert!(!engine.order_exists(resting_id));
}

// The exit is in the book, whatever the cache shows. Left there, it would sell the next position
#[rstest]
#[case::reduced("1.000", OrderEventType::Updated)]
#[case::closed("2.000", OrderEventType::Canceled)]
fn test_fill_which_reduces_position_adjusts_exit_not_shown_accepted(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[case] closing_quantity: &str,
    #[case] adjusted: OrderEventType,
    #[values(OrderType::Limit, OrderType::StopLimit)] order_type: OrderType,
    #[values(false, true)] submitted: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = linked_order_engine(instrument);
    let [entry_id, exit_id, closing_id] = ["ENTRY", "EXIT", "CLOSING"].map(ClientOrderId::from);
    let entry = linked_order(OrderType::Market, instrument, OrderSide::Buy, entry_id)
        .quantity(Quantity::from("2.000"))
        .build();
    let exit = linked_order(order_type, instrument, OrderSide::Sell, exit_id)
        .trigger_price(Price::from("1495.00"))
        .quantity(Quantity::from("2.000"))
        .reduce_only(true)
        .submit(submitted)
        .build();
    let closing = linked_order(OrderType::Market, instrument, OrderSide::Sell, closing_id)
        .quantity(Quantity::from(closing_quantity))
        .build();
    let resized = adjusted == OrderEventType::Updated;
    submit_orders(&mut engine, account_id, vec![entry]);

    run_with_dispatch(&mut engine, deferred, |engine| {
        submit_orders(engine, account_id, vec![exit]);
        // Triggers the stop, whose limit rests at 1510.00
        engine.process_quote_tick(&linked_order_quote(instrument, "1495.00", "1496.00"));
        submit_orders(engine, account_id, vec![closing]);
        assert_eq!(engine.order_exists(exit_id), resized);
        engine.process_quote_tick(&linked_order_quote(instrument, "1510.00", "1511.00"));
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, closing_id),
        vec![OrderEventType::Filled]
    );
    let mut expected = vec![OrderEventType::Accepted];
    if order_type == OrderType::StopLimit {
        expected.push(OrderEventType::Triggered);
    }
    expected.push(adjusted);
    if resized {
        expected.push(OrderEventType::Filled);
    }
    assert_eq!(event_types_for(&events, exit_id), expected);
    assert!(!engine.order_exists(exit_id));
    let cache = cache.borrow();
    let exit = cache.order(&exit_id).unwrap();
    let (quantity, filled_qty) = if resized {
        ("1.000", "1.000")
    } else {
        ("2.000", "0.000")
    };
    assert_eq!(exit.quantity(), Quantity::from(quantity));
    assert_eq!(exit.filled_qty(), Quantity::from(filled_qty));
}

// The fill in part flips the position, which ends the reduce-only exit. As the exit is linked to
// the order which filled, ending it must leave the remainder of that order working
#[rstest]
fn test_closing_position_keeps_remainder_of_order_linked_to_exit(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] submitted: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = linked_order_engine(instrument);
    let [entry_id, exit_id, linked_id] = ["ENTRY", "EXIT", "LINKED"].map(ClientOrderId::from);
    let entry = linked_order(OrderType::Market, instrument, OrderSide::Buy, entry_id).build();
    let exit = linked_order(OrderType::Limit, instrument, OrderSide::Sell, exit_id)
        .reduce_only(true)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![linked_id])
        .submit(submitted)
        .build();

    // More than the quoted size, at a price which takes it
    let linked = linked_order(OrderType::Limit, instrument, OrderSide::Sell, linked_id)
        .price(Price::from("1500.00"))
        .quantity(Quantity::from("15.000"))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![exit_id])
        .submit(submitted)
        .build();
    submit_orders(&mut engine, account_id, vec![entry]);

    run_with_dispatch(&mut engine, deferred, |engine| {
        submit_orders(engine, account_id, vec![exit, linked]);
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, exit_id),
        vec![OrderEventType::Accepted, OrderEventType::Canceled]
    );
    assert_eq!(
        event_types_for(&events, linked_id),
        vec![OrderEventType::Accepted, OrderEventType::Filled]
    );
    assert!(!engine.order_exists(exit_id));
    assert!(engine.order_exists(linked_id));
    let filled_qty = cache
        .borrow()
        .order(&linked_id)
        .map(|order| order.filled_qty());
    assert_eq!(filled_qty, Some(Quantity::from("10.000")));
}

// The second exit is not reduce-only, so it follows the first
#[rstest]
fn test_closing_position_cancels_linked_exits_not_shown_accepted(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] submitted: bool,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, _cache, handler) = linked_order_engine(instrument);
    let [entry_id, exit_id, linked_id, closing_id] =
        ["ENTRY", "EXIT", "LINKED", "CLOSING"].map(ClientOrderId::from);
    let entry = linked_order(OrderType::Market, instrument, OrderSide::Buy, entry_id).build();
    let exits = [(exit_id, linked_id, true), (linked_id, exit_id, false)].map(
        |(id, sibling_id, reduce_only)| {
            linked_order(OrderType::Limit, instrument, OrderSide::Sell, id)
                .reduce_only(reduce_only)
                .contingency_type(ContingencyType::Ouo)
                .linked_order_ids(vec![sibling_id])
                .submit(submitted)
                .build()
        },
    );
    let closing = linked_order(OrderType::Market, instrument, OrderSide::Sell, closing_id).build();
    submit_orders(&mut engine, account_id, vec![entry]);

    run_with_dispatch(&mut engine, deferred, |engine| {
        submit_orders(engine, account_id, exits.to_vec());
        submit_orders(engine, account_id, vec![closing]);
    });

    let events = get_order_event_handler_messages(&handler);

    for id in [exit_id, linked_id] {
        assert_eq!(
            event_types_for(&events, id),
            vec![OrderEventType::Accepted, OrderEventType::Canceled]
        );
        assert!(!engine.order_exists(id));
    }
}

// The engine holds two sell orders in its book, one of them a triggered stop, and one parked, while
// the cache shows none submitted yet
#[rstest]
fn test_cancel_all_cancels_orders_cached_as_initialized(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
) {
    let instrument = &instrument_eth_usdt;
    let (mut engine, cache, handler) = linked_order_engine(instrument);
    let [entry_id, parked_id, resting_id, triggered_id] =
        ["ENTRY", "PARKED", "RESTING", "TRIGGERED"].map(ClientOrderId::from);
    let entry = linked_order(OrderType::Limit, instrument, OrderSide::Buy, entry_id)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![parked_id])
        .submit(false)
        .build();
    let parked = linked_order(OrderType::Limit, instrument, OrderSide::Sell, parked_id)
        .parent_order_id(entry_id)
        .submit(false)
        .build();
    let resting = linked_order(OrderType::Limit, instrument, OrderSide::Sell, resting_id)
        .submit(false)
        .build();
    let triggered = linked_order(
        OrderType::StopLimit,
        instrument,
        OrderSide::Sell,
        triggered_id,
    )
    .trigger_price(Price::from("1495.00"))
    .submit(false)
    .build();
    let cancel_sells = CancelAllOrders {
        order_side: Some(OrderSide::Sell),
        ..cancel_all_orders(instrument)
    };

    run_with_dispatch(&mut engine, deferred, |engine| {
        submit_orders(engine, account_id, vec![entry, parked, resting, triggered]);
        engine.process_quote_tick(&linked_order_quote(instrument, "1495.00", "1496.00"));
        engine.process_cancel_all(&cancel_sells, AccountId::from("OTHER-001"));
        assert!(engine.order_exists(resting_id));
        assert!(engine.order_exists(triggered_id));
        engine.process_cancel_all(&cancel_sells, account_id);
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, entry_id),
        vec![OrderEventType::Accepted]
    );
    assert_eq!(
        event_types_for(&events, parked_id),
        vec![OrderEventType::Canceled]
    );
    assert_eq!(
        event_types_for(&events, resting_id),
        vec![OrderEventType::Accepted, OrderEventType::Canceled]
    );
    assert_eq!(
        event_types_for(&events, triggered_id),
        vec![
            OrderEventType::Accepted,
            OrderEventType::Triggered,
            OrderEventType::Canceled
        ]
    );
    assert!(engine.order_exists(entry_id));
    assert!(!engine.order_exists(resting_id));
    assert!(!engine.order_exists(triggered_id));

    for id in [parked_id, resting_id, triggered_id] {
        assert_eq!(
            cache.borrow().order(&id).unwrap().status(),
            OrderStatus::Canceled
        );
    }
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

// The exit without a size is in the book, but once the other exit has filled, nothing protects
// what the entry would still buy
#[rstest]
fn test_exit_sized_to_zero_does_not_keep_entry_working(
    instrument_eth_usdt: InstrumentAny,
    account_id: AccountId,
    #[values(false, true)] deferred: bool,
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
    let [entry_id, exit_id, zero_id] = ["ENTRY", "EXIT", "ZERO"].map(ClientOrderId::from);
    let entry = linked_order(OrderType::Limit, instrument, OrderSide::Buy, entry_id)
        .quantity(Quantity::from("10.000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![exit_id, zero_id])
        .build();
    let exit = linked_order(OrderType::Limit, instrument, OrderSide::Sell, exit_id)
        .quantity(Quantity::from("4.000"))
        .reduce_only(true)
        .parent_order_id(entry_id)
        .build();
    let zero = linked_order(OrderType::Limit, instrument, OrderSide::Sell, zero_id)
        .price(Price::from("1520.00"))
        .quantity(Quantity::from("0.100"))
        .quote_quantity(true)
        .parent_order_id(entry_id)
        .build();
    submit_orders(&mut engine, account_id, vec![entry, exit, zero]);
    add_then_remove_liquidity(
        &mut engine,
        instrument,
        OrderSide::Sell,
        "1490.00",
        "4.000",
        1,
    );
    assert!(engine.order_exists(entry_id));
    assert!(engine.order_exists(exit_id));
    clear_order_event_handler_messages(&handler);

    run_with_dispatch(&mut engine, deferred, |engine| {
        add_then_remove_liquidity(engine, instrument, OrderSide::Buy, "1510.00", "4.000", 2);
    });

    let events = get_order_event_handler_messages(&handler);
    assert_eq!(
        event_types_for(&events, exit_id),
        vec![OrderEventType::Filled]
    );
    assert_eq!(
        event_types_for(&events, entry_id),
        vec![OrderEventType::Canceled]
    );
    assert!(!engine.order_exists(entry_id));
    assert!(engine.order_exists(zero_id));
    let cache = cache.borrow();
    assert_eq!(
        cache.order(&entry_id).unwrap().filled_qty(),
        Quantity::from("4.000")
    );
    assert_eq!(
        cache.order(&zero_id).unwrap().quantity(),
        Quantity::from("0.000")
    );
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum EndedBy {
    Cancel,
    LinkedOcoFill,
    LinkedOuoFill,
    Expiry,
    Rejection,
    Fill,
}

impl EndedBy {
    fn is_linked_fill(self) -> bool {
        matches!(self, Self::LinkedOcoFill | Self::LinkedOuoFill)
    }

    fn event_type(self) -> OrderEventType {
        match self {
            Self::Cancel | Self::LinkedOcoFill | Self::LinkedOuoFill => OrderEventType::Canceled,
            Self::Expiry => OrderEventType::Expired,
            Self::Rejection => OrderEventType::Rejected,
            Self::Fill => OrderEventType::Filled,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ActsNext {
    Receipt,
    Restore,
    Cancel,
    CancelAll,
    Modify,
    Market,
    ExpireTime,
    LinkedFill,
    LinkedCancel,
    LinkedModify,
}

// What the cache shows of the orders while the engines act
#[derive(Clone, Copy, Debug, PartialEq)]
enum CacheShows {
    EndApplied,
    Submitted,
    Initialized,
}

// An order ends once, whatever ends it, whatever reaches it next, whichever engine holds it and
// whatever the cache shows. No book holds it afterwards, and each command gets one answer
#[rstest]
fn test_ended_order_is_not_acted_on_again(
    instrument_eth_usdt: InstrumentAny,
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(OrderType::Limit, OrderType::StopMarket)] order_type: OrderType,
    #[values(
        EndedBy::Cancel,
        EndedBy::LinkedOcoFill,
        EndedBy::LinkedOuoFill,
        EndedBy::Expiry,
        EndedBy::Rejection,
        EndedBy::Fill
    )]
    end: EndedBy,
    #[values(false, true)] on_another_instrument: bool,
) {
    let instrument = if on_another_instrument {
        other_instrument(crypto_perpetual_ethusdt)
    } else {
        instrument_eth_usdt.clone()
    };
    let mut failures = Vec::new();

    for shows in [
        CacheShows::EndApplied,
        CacheShows::Submitted,
        CacheShows::Initialized,
    ] {
        // A fill does not reach a linked order which the cache does not show submitted yet
        if end.is_linked_fill() && shows == CacheShows::Initialized {
            continue;
        }

        for next in [
            ActsNext::Receipt,
            ActsNext::Restore,
            ActsNext::Cancel,
            ActsNext::CancelAll,
            ActsNext::Modify,
            ActsNext::Market,
            ActsNext::ExpireTime,
            ActsNext::LinkedFill,
            ActsNext::LinkedCancel,
            ActsNext::LinkedModify,
        ] {
            let mut venue = LinkedOrdersVenue::new(&instrument_eth_usdt, &instrument, shows);
            let received = venue.end_order(order_type, end, next);

            let mut expected = Vec::new();

            if received && end != EndedBy::Rejection {
                expected.push(OrderEventType::Accepted);
            }

            expected.push(end.event_type());

            // The call which ends the order sends its end, and commands only clear the other book
            let at_once = venue.events() == expected;

            // Commands wait until every order of a list is received
            if received {
                venue.deliver_commands();
            }

            let left_book = !venue.holds_order();
            venue.act(next);
            let left_book = left_book && !venue.holds_order();
            let events = venue.events();
            let closed = venue.apply_events();

            match next {
                ActsNext::Cancel => expected.push(OrderEventType::CancelRejected),
                ActsNext::Modify => expected.push(OrderEventType::ModifyRejected),
                _ => {}
            }

            if events != expected || !at_once || !left_book || !closed {
                failures.push(format!(
                    "{shows:?}, {next:?}: {events:?}, at once: {at_once}, left book: {left_book}, \
                     closed: {closed}"
                ));
            }
        }
    }

    assert!(failures.is_empty(), "{failures:#?}");
}

// The fill of an earlier order in a list ends the order on another instrument, and a later order of
// the list makes the venue replay market data into the engine which still holds it. The command
// which takes it out of that book waits until the whole list is received
#[rstest]
fn test_order_ended_elsewhere_is_not_matched_before_its_command_is_delivered(
    instrument_eth_usdt: InstrumentAny,
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(OrderType::Limit, OrderType::StopMarket)] order_type: OrderType,
    #[values(EndedBy::LinkedOcoFill, EndedBy::LinkedOuoFill)] end: EndedBy,
    #[values(CacheShows::EndApplied, CacheShows::Submitted)] shows: CacheShows,
    #[values(ActsNext::Market, ActsNext::ExpireTime)] next: ActsNext,
) {
    let instrument = other_instrument(crypto_perpetual_ethusdt);
    let mut venue = LinkedOrdersVenue::new(&instrument_eth_usdt, &instrument, shows);
    assert!(venue.end_order(order_type, end, next));

    // The commands are delivered only after the engine has acted
    venue.act(next);

    assert_eq!(
        venue.events(),
        vec![OrderEventType::Accepted, OrderEventType::Canceled]
    );
    assert!(!venue.holds_order());
    assert!(venue.apply_events());
}

// A venue liquidates or settles one engine after the other, and delivers the commands behind the
// last. The first cancels its order, and with it the exit in the book of the second, which then
// closes its position with a first fill of the quoted size
#[rstest]
fn test_closing_every_position_does_not_resize_exit_ended_on_another_instrument(
    #[values(false, true)] expire: bool,
    #[values(CacheShows::EndApplied, CacheShows::Submitted)] shows: CacheShows,
) {
    let expiration_ns = UnixNanos::from(1_000);
    let [linked_instrument, instrument] = ["ETHUSDT-1.BINANCE", "BTCUSDT-1.BINANCE"].map(|id| {
        InstrumentAny::CryptoFuture(CryptoFuture {
            id: InstrumentId::from(id),
            activation_ns: UnixNanos::default(),
            expiration_ns,
            ..crypto_future_btcusdt(2, 3, Price::from("0.01"), Quantity::from("0.001"))
        })
    });
    let mut venue = LinkedOrdersVenue::new(&linked_instrument, &instrument, shows);
    let account_id = venue.account_id;

    // More than the quoted size
    let quantity = Quantity::from("15.000");
    let entry = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(quantity)
        .build();
    let position_id = PositionId::new(format!("{}-{}", instrument.id(), entry.strategy_id()));
    let fill = TestOrderEventStubs::filled(
        &entry,
        &instrument,
        None,
        Some(position_id),
        Some(Price::from("1500.00")),
        None,
        None,
        None,
        None,
        Some(account_id),
    );
    venue
        .cache
        .borrow_mut()
        .add_position(&Position::new(&instrument, fill.into()), OmsType::Netting)
        .unwrap();

    let mut linked = linked_order(
        OrderType::Limit,
        &linked_instrument,
        OrderSide::Buy,
        venue.linked_id,
    )
    .contingency_type(ContingencyType::Oco)
    .linked_order_ids(vec![venue.order_id])
    .build();
    let mut exit = linked_order(
        OrderType::Limit,
        &instrument,
        OrderSide::Sell,
        venue.order_id,
    )
    .quantity(quantity)
    .reduce_only(true)
    .contingency_type(ContingencyType::Oco)
    .linked_order_ids(vec![venue.linked_id])
    .build();
    cache_order(&venue.cache, &exit);
    venue.linked_engine.process_order(&mut linked, account_id);
    venue.engine().process_order(&mut exit, account_id);

    for engine in [
        &mut venue.linked_engine,
        venue.other_engine.as_mut().unwrap(),
    ] {
        if expire {
            engine.process_instrument_expiration(expiration_ns);
        } else {
            let currency = engine.instrument.settlement_currency();
            engine.liquidate_open_positions(expiration_ns, true, currency);
        }
    }
    venue.deliver_commands();

    assert_eq!(
        venue.events(),
        vec![OrderEventType::Accepted, OrderEventType::Canceled]
    );
    assert!(!venue.holds_order());
    assert!(venue.apply_events());
}

// A venue with the order which ends and its linked order. One engine holds both, unless they are
// on two instruments
struct LinkedOrdersVenue {
    linked_engine: CachingEngine,
    other_engine: Option<CachingEngine>,
    matching_orders: MatchingOrders,
    cache: Rc<RefCell<Cache>>,
    handler: TypedIntoMessageSavingHandler<OrderEventAny>,
    unapplied: Rc<RefCell<Vec<OrderEventAny>>>,
    instrument: InstrumentAny,
    shows: CacheShows,
    account_id: AccountId,
    order_id: ClientOrderId,
    linked_id: ClientOrderId,
    arriving: Option<OrderAny>,
}

impl LinkedOrdersVenue {
    fn new(
        linked_instrument: &InstrumentAny,
        instrument: &InstrumentAny,
        shows: CacheShows,
    ) -> Self {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let handler = order_event_handler_with_cache(cache.clone());
        let matching_orders = MatchingOrders::default();
        let unapplied = Rc::new(RefCell::new(Vec::new()));

        // Distinct raw IDs keep the venue order IDs of two engines apart
        let build_engine = |instrument: &InstrumentAny, raw_id: u32| {
            let mut engine = CachingEngine {
                engine: OrderMatchingEngine::new(
                    instrument.clone(),
                    raw_id,
                    FillModelHandle::default(),
                    FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
                    BookType::L1_MBP,
                    OmsType::Netting,
                    AccountType::Margin,
                    Rc::new(RefCell::new(VirtualClock::new())),
                    cache.clone(),
                    OrderMatchingEngineConfig::default(),
                ),
                cache: cache.clone(),
            };
            engine.set_matching_orders(matching_orders.clone());

            if shows != CacheShows::EndApplied {
                let events = unapplied.clone();
                engine.set_event_handler(Rc::new(move |event| events.borrow_mut().push(event)));
            }

            engine.process_quote_tick(&linked_order_quote(instrument, "1500.00", "1501.00"));
            engine
        };
        let linked_engine = build_engine(linked_instrument, 1);
        let other_engine =
            (instrument.id() != linked_instrument.id()).then(|| build_engine(instrument, 2));

        Self {
            linked_engine,
            other_engine,
            matching_orders,
            cache,
            handler,
            unapplied,
            instrument: instrument.clone(),
            shows,
            // The account which `OrderTestBuilder` submits to
            account_id: AccountId::from("ACCOUNT-001"),
            order_id: ClientOrderId::from("ENDS"),
            linked_id: ClientOrderId::from("LINKED"),
            arriving: None,
        }
    }

    fn engine(&mut self) -> &mut CachingEngine {
        self.other_engine
            .as_mut()
            .unwrap_or(&mut self.linked_engine)
    }

    fn holds_order(&self) -> bool {
        self.linked_engine.order_exists(self.order_id)
            || self
                .other_engine
                .as_ref()
                .is_some_and(|engine| engine.order_exists(self.order_id))
    }

    // Delivers the queued commands, as a venue does once its calls to the engines return
    fn deliver_commands(&mut self) {
        while let Some(command) = self.matching_orders.pop_command() {
            let engine = if command.instrument_id() == self.linked_engine.instrument.id() {
                &mut self.linked_engine
            } else {
                self.other_engine.as_mut().unwrap()
            };
            engine.process_oto_command(&command);
        }
    }

    // Ends the order, a sell limit or a buy stop at 1510.00 linked to a buy limit below the market.
    // Returns whether the venue received it before: an order which fills on receipt ends the next
    // one of its list before that is received
    fn end_order(&mut self, order_type: OrderType, end: EndedBy, next: ActsNext) -> bool {
        let received = !(end.is_linked_fill() && next == ActsNext::Receipt);
        let linked_instrument = self.linked_engine.instrument.clone();
        let instrument = self.instrument.clone();
        let account_id = self.account_id;
        let submitted = self.shows != CacheShows::Initialized;

        let contingency = if end == EndedBy::LinkedOuoFill {
            ContingencyType::Ouo
        } else {
            ContingencyType::Oco
        };

        let side = if order_type == OrderType::Limit {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        };
        let mut order = linked_order(order_type, &instrument, side, self.order_id);
        order
            .contingency_type(contingency)
            .linked_order_ids(vec![self.linked_id])
            .time_in_force(TimeInForce::Gtd)
            .expire_time(UnixNanos::from(1_000))
            .submit(submitted);

        if end == EndedBy::Rejection {
            // The limit would take liquidity, and the stop is in the market
            order.price(Price::from("1500.00")).post_only(true);
        } else {
            order.trigger_price(Price::from("1510.00"));
        }

        let mut linked = linked_order(
            OrderType::Limit,
            &linked_instrument,
            OrderSide::Buy,
            self.linked_id,
        );
        linked
            .contingency_type(contingency)
            .linked_order_ids(vec![self.order_id])
            .submit(submitted);

        if end == EndedBy::LinkedOcoFill {
            // More than the quoted size, so the linked order keeps working after its fill
            linked.quantity(Quantity::from("15.000"));
        }

        if !received {
            linked.price(Price::from("1501.00"));
        }

        let mut order = order.build();
        let mut linked = linked.build();
        cache_order(&self.cache, &order);
        self.linked_engine.process_order(&mut linked, account_id);

        if !received {
            // The venue reads a list whole, before the engines receive its first order
            self.arriving = Some(order);
            return false;
        }

        self.engine().process_order(&mut order, account_id);

        match end {
            EndedBy::Cancel => {
                let cancel = cancel_bracket_order(&instrument, self.order_id.as_str());
                self.engine().process_cancel(&cancel, account_id);
            }
            EndedBy::LinkedOcoFill | EndedBy::LinkedOuoFill => {
                let quote = linked_order_quote(&linked_instrument, "1489.00", "1490.00");
                self.linked_engine.process_quote_tick(&quote);
            }
            EndedBy::Expiry => self
                .engine()
                .iterate(UnixNanos::from(1_001), AggressorSide::NoAggressor),
            EndedBy::Rejection => {}
            EndedBy::Fill => {
                let quote = linked_order_quote(&instrument, "1510.00", "1511.00");
                self.engine().process_quote_tick(&quote);
            }
        }

        true
    }

    fn act(&mut self, next: ActsNext) {
        let linked_instrument = self.linked_engine.instrument.clone();
        let instrument = self.instrument.clone();
        let account_id = self.account_id;
        let order_id = self.order_id;
        let cached = self.cache.borrow().order_owned(&order_id).unwrap();

        match next {
            ActsNext::Receipt => {
                // A second submit of a received order reads it from the cache
                let mut arriving = self.arriving.take().unwrap_or(cached);
                self.engine().process_order(&mut arriving, account_id);
            }
            ActsNext::Restore => self.engine().restore_open_order(&cached, account_id),
            ActsNext::Cancel => {
                let cancel = cancel_bracket_order(&instrument, order_id.as_str());
                self.engine().process_cancel(&cancel, account_id);
            }
            ActsNext::CancelAll => {
                let cancel_all = cancel_all_orders(&instrument);
                self.engine().process_cancel_all(&cancel_all, account_id);
            }
            ActsNext::Modify => {
                let modify = modify_order(&instrument, order_id, Some("2.000"), None);
                self.engine().process_modify(&modify, account_id);
            }
            ActsNext::Market => {
                let quote = linked_order_quote(&instrument, "1510.00", "1511.00");
                self.engine().process_quote_tick(&quote);
            }
            ActsNext::ExpireTime => self
                .engine()
                .iterate(UnixNanos::from(1_001), AggressorSide::NoAggressor),
            ActsNext::LinkedFill => {
                let quote = linked_order_quote(&linked_instrument, "1489.00", "1490.00");
                self.linked_engine.process_quote_tick(&quote);
            }
            ActsNext::LinkedCancel => {
                let cancel = cancel_bracket_order(&linked_instrument, self.linked_id.as_str());
                self.linked_engine.process_cancel(&cancel, account_id);
            }
            ActsNext::LinkedModify => {
                let modify =
                    modify_order(&linked_instrument, self.linked_id, None, Some("1489.00"));
                self.linked_engine.process_modify(&modify, account_id);
            }
        }

        self.deliver_commands();
    }

    // The events of the order, whether or not the cache shows them
    fn events(&self) -> Vec<OrderEventType> {
        let mut events = get_order_event_handler_messages(&self.handler);
        events.extend(self.unapplied.borrow().iter().cloned());
        event_types_for(&events, self.order_id)
    }

    // Applies to the cache what it does not show yet, and returns whether it shows the order closed
    fn apply_events(&self) -> bool {
        if self.shows == CacheShows::Initialized {
            for id in [self.linked_id, self.order_id] {
                let order = self.cache.borrow().order_owned(&id).unwrap();
                let submitted = TestOrderEventStubs::submitted(&order, self.account_id);
                self.cache.borrow_mut().update_order(&submitted).unwrap();
            }
        }

        for event in self.unapplied.borrow_mut().drain(..) {
            msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), event);
        }

        self.cache
            .borrow()
            .order(&self.order_id)
            .unwrap()
            .is_closed()
    }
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

#[rstest]
fn test_bar_gap_stop_fills_at_open() {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);
    engine.config.bar_execution = true;
    let bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");
    engine.process_bar(&Bar::new(
        bar_type,
        Price::from("100.00"),
        Price::from("100.00"),
        Price::from("100.00"),
        Price::from("100.00"),
        Quantity::from("100.000"),
        2.into(),
        2.into(),
    ));
    let id = ClientOrderId::from("GAP-STOP");
    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(OrderSide::Buy)
        .trigger_price(Price::from("105.00"))
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    events.borrow_mut().clear();
    engine.process_bar(&Bar::new(
        bar_type,
        Price::from("110.00"),
        Price::from("112.00"),
        Price::from("109.00"),
        Price::from("111.00"),
        Quantity::from("100.000"),
        3.into(),
        3.into(),
    ));
    let saved = events.borrow();
    assert_eq!(saved.len(), 1);

    let OrderEventAny::Filled(fill) = &saved[0] else {
        panic!("Expected gap fill")
    };

    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.last_px, Price::from("110.00"));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Filled
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, "99.00", "100.00")]
#[case::sell(OrderSide::Sell, "100.00", "101.00")]
fn test_quote_touch_fills_inside_limit_without_own_side_probability_gate(
    #[case] side: OrderSide,
    #[case] bid: &str,
    #[case] ask: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);
    let instrument_id = engine.instrument.id();
    engine.set_fill_model(
        FillModelAny::Default(DefaultFillModel::new(0.0, 0.0, Some(42)).unwrap()).into(),
    );
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("99.00"),
        Price::from("101.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        2.into(),
        2.into(),
    ));
    let id = ClientOrderId::from("QUOTE-TOUCH");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(id)
        .side(side)
        .price(Price::from("100.00"))
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    events.borrow_mut().clear();
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        3.into(),
        3.into(),
    ));
    let saved = events.borrow();
    assert_eq!(saved.len(), 1);

    let OrderEventAny::Filled(fill) = &saved[0] else {
        panic!("Expected quote fill")
    };

    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_px, Price::from("100.00"));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert_eq!(fill.liquidity_side, LiquiditySide::Maker);
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(engine.cached_filled_qty_len(), 0);
}

#[rstest]
#[case::buy_limit_resting(
    OrderType::Limit,
    OrderSide::Buy,
    Some("99.00"),
    None,
    "99.00",
    "99.00"
)]
#[case::sell_limit_resting(
    OrderType::Limit,
    OrderSide::Sell,
    Some("101.00"),
    None,
    "101.00",
    "101.00"
)]
#[case::buy_limit_marketable(
    OrderType::Limit,
    OrderSide::Buy,
    Some("101.00"),
    None,
    "100.00",
    "100.01"
)]
#[case::buy_market(OrderType::Market, OrderSide::Buy, None, None, "100.00", "100.01")]
#[case::sell_market(OrderType::Market, OrderSide::Sell, None, None, "100.00", "99.99")]
#[case::buy_market_protected(OrderType::Market, OrderSide::Buy, None, Some(0), "100.00", "100.00")]
fn test_l1_bar_slippage_never_crosses_limit_or_protection_price(
    #[case] order_type: OrderType,
    #[case] side: OrderSide,
    #[case] price: Option<&str>,
    #[case] protection_points: Option<u32>,
    #[case] unslipped_px: &str,
    #[case] slipped_px: &str,
    #[values(0.0, 1.0)] prob_slippage: f64,
) {
    let (mut engine, events) = custom_book_engine(BookType::L1_MBP, false, false);
    engine.config.bar_execution = true;
    engine.config.price_protection_points = protection_points;
    engine.set_fill_model(
        FillModelAny::Default(DefaultFillModel::new(1.0, prob_slippage, Some(42)).unwrap()).into(),
    );
    let bar_type = BarType::from("ETHUSDT-PERP.BINANCE-1-MINUTE-LAST-EXTERNAL");

    let bar = |open: &str, high: &str, low: &str, close: &str, ts: u64| {
        Bar::new(
            bar_type,
            Price::from(open),
            Price::from(high),
            Price::from(low),
            Price::from(close),
            Quantity::from("10.000"),
            ts.into(),
            ts.into(),
        )
    };

    engine.process_bar(&bar("100.00", "100.00", "100.00", "100.00", 1));

    let id = ClientOrderId::from("L1-SLIP");
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(side)
        .quantity(Quantity::from("0.001"))
        .submit(true);

    if let Some(price) = price {
        builder.price(Price::from(price));
    }

    let mut order = builder.build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));

    // A resting limit fills when the next bar trades through it
    engine.process_bar(&bar("100.00", "101.50", "98.50", "100.00", 2));

    let fills: Vec<_> = events
        .borrow()
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill.last_px),
            _ => None,
        })
        .collect();

    let expected_px = if prob_slippage == 1.0 {
        slipped_px
    } else {
        unslipped_px
    };

    assert_eq!(fills, vec![Price::from(expected_px)]);
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Filled
    );
}

#[rstest]
#[case::buy(OrderSide::Buy, "1501.00")]
#[case::sell(OrderSide::Sell, "1499.00")]
fn test_market_fill_immediately_purges_closed_order_fill_counter(
    #[case] side: OrderSide,
    #[case] price: &str,
) {
    let (mut engine, events) = custom_book_engine(BookType::L2_MBP, false, false);
    let id = ClientOrderId::from("MARKET-COUNTER");
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(engine.instrument.id())
        .client_order_id(id)
        .side(side)
        .quantity(Quantity::from("2.000"))
        .submit(true)
        .build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));
    let saved = events.borrow();
    assert_eq!(saved.len(), 1);

    let OrderEventAny::Filled(fill) = &saved[0] else {
        panic!("Expected market fill")
    };

    assert_eq!(fill.client_order_id, id);
    assert_eq!(fill.order_side, side);
    assert_eq!(fill.last_px, Price::from(price));
    assert_eq!(fill.last_qty, Quantity::from("2.000"));
    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Filled
    );
    assert_eq!(engine.cached_filled_qty_len(), 0);
}

#[rstest]
#[case::off_tick_l2("off_tick", BookType::L2_MBP, false, false, false, TimeInForce::Ioc)]
#[case::off_tick_consumption("off_tick", BookType::L2_MBP, true, false, false, TimeInForce::Ioc)]
#[case::off_tick_l3("off_tick", BookType::L3_MBO, false, false, false, TimeInForce::Ioc)]
#[case::off_tick_synthetic("off_tick", BookType::L3_MBO, true, true, false, TimeInForce::Ioc)]
#[case::off_tick_acknowledged("off_tick", BookType::L2_MBP, false, false, true, TimeInForce::Ioc)]
#[case::invalid_quantity(
    "invalid_quantity",
    BookType::L2_MBP,
    false,
    false,
    false,
    TimeInForce::Ioc
)]
#[case::filled("filled", BookType::L2_MBP, false, false, false, TimeInForce::Ioc)]
#[case::mixed_ioc("mixed", BookType::L3_MBO, false, false, false, TimeInForce::Ioc)]
#[case::mixed_gtc("mixed", BookType::L3_MBO, false, false, false, TimeInForce::Gtc)]
#[case::partial_ioc("partial", BookType::L2_MBP, false, false, false, TimeInForce::Ioc)]
#[case::empty_book("empty", BookType::L2_MBP, false, false, false, TimeInForce::Ioc)]
fn test_market_to_limit_normalized_fill_outcome(
    #[case] scenario: &str,
    #[case] book_type: BookType,
    #[case] liquidity_consumption: bool,
    #[case] synthetic: bool,
    #[case] use_market_order_acks: bool,
    #[case] time_in_force: TimeInForce,
    #[values(false, true)] deferred: bool,
) {
    let mut instrument = crypto_perpetual_ethusdt();
    instrument.price_increment = Price::from("0.05");
    let instrument = InstrumentAny::CryptoPerpetual(instrument);
    let cache = Rc::new(RefCell::new(Cache::default()));
    let instrument_id = instrument.id();

    let engine = OrderMatchingEngine::new(
        instrument,
        1,
        FillModelHandle::default(),
        FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into(),
        book_type,
        OmsType::Netting,
        AccountType::Margin,
        Rc::new(RefCell::new(VirtualClock::new())),
        cache.clone(),
        OrderMatchingEngineConfig {
            liquidity_consumption,
            use_market_order_acks,
            ..Default::default()
        },
    );

    let events = Rc::new(RefCell::new(Vec::new()));

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let captured = events.clone();
    engine.set_event_handler(Rc::new(move |event| {
        if !deferred {
            cache.borrow_mut().update_order(&event).unwrap();
        }

        captured.borrow_mut().push(event);
    }));

    let levels = match scenario {
        "off_tick" => vec![("1501.01", "2.000")],
        "partial" => vec![("1501.00", "1.000")],
        "mixed" => vec![("1501.01", "1.000"), ("1501.05", "2.000")],
        "empty" => vec![],
        _ => vec![("1501.00", "2.000")],
    };

    for (index, (price, size)) in levels.into_iter().enumerate() {
        let size = if scenario == "invalid_quantity" {
            // Valid precision metadata with raw bits that cannot be normalized to it.
            let mut quantity = Quantity::from("0.0001");
            quantity.precision = 3;
            quantity
        } else {
            Quantity::from(size)
        };

        engine
            .process_order_book_delta(&OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                BookOrder::new(OrderSide::Sell, Price::from(price), size, index as u64 + 1),
                RecordFlag::F_LAST as u8,
                1,
                1.into(),
                1.into(),
            ))
            .unwrap();
    }

    if scenario == "off_tick" {
        assert_eq!(
            engine.get_book().best_ask_price(),
            Some(Price::from("1501.01"))
        );
    }

    if synthetic {
        let book = engine.get_book().clone();
        engine.set_fill_model(FillModelHandle::new(TestBookFillModel { book }));
    }

    let mut order = OrderTestBuilder::new(OrderType::MarketToLimit)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.000"))
        .time_in_force(time_in_force)
        .submit(true)
        .build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));

    let canceled = matches!(scenario, "off_tick" | "invalid_quantity");
    let partial = matches!(scenario, "mixed" | "partial");

    let expected_status = if canceled {
        OrderStatus::Canceled
    } else if scenario == "empty" {
        OrderStatus::Rejected
    } else if partial {
        // Preserve the existing partial IOC remainder behavior in this focused fix.
        OrderStatus::Accepted
    } else {
        OrderStatus::Filled
    };

    assert_eq!(
        engine.get_core().order_exists(order.client_order_id()),
        partial
    );

    let mut expected_events = if use_market_order_acks {
        vec![OrderEventType::Accepted]
    } else {
        vec![]
    };

    expected_events.extend(if canceled {
        vec![OrderEventType::Canceled]
    } else if scenario == "empty" {
        vec![OrderEventType::Rejected]
    } else if partial {
        vec![
            OrderEventType::Updated,
            OrderEventType::Filled,
            OrderEventType::Accepted,
        ]
    } else {
        vec![OrderEventType::Updated, OrderEventType::Filled]
    });

    assert_eq!(
        events
            .borrow()
            .iter()
            .map(OrderEventAny::event_type)
            .collect::<Vec<_>>(),
        expected_events
    );

    if deferred {
        for event in events.borrow().iter() {
            engine.cache.borrow_mut().update_order(event).unwrap();
        }
    }

    let cached = engine
        .cache
        .borrow()
        .try_order_owned(&order.client_order_id())
        .unwrap();
    assert_eq!(cached.status(), expected_status);
    assert_eq!(
        cached.filled_qty(),
        Quantity::from(if canceled || scenario == "empty" {
            "0.000"
        } else if partial {
            "1.000"
        } else {
            "2.000"
        })
    );

    let expected_price = if canceled || scenario == "empty" {
        None
    } else {
        Some(Price::from(if scenario == "mixed" {
            "1501.05"
        } else {
            "1501.00"
        }))
    };

    assert_eq!(cached.price(), expected_price);
    assert_eq!(
        engine.get_core().order_exists(order.client_order_id()),
        partial
    );

    if partial {
        assert_eq!(
            engine
                .get_core()
                .get_order(order.client_order_id())
                .unwrap()
                .limit_price,
            expected_price
        );
    }
}

#[rstest]
fn test_mark_price_limit_uses_executable_marketability(
    #[values(OrderType::StopLimit, OrderType::TrailingStopLimit)] order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(false, true)] post_only: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (engine, cache) = get_queue_engine(instrument, BookType::L1_MBP);

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let instrument_id = engine.instrument.id();
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        1.into(),
        1.into(),
    ));

    let (trigger, limit, fill_price) = match side {
        OrderSide::Buy => ("1505.00", "1503.00", "1501.00"),
        OrderSide::Sell => ("1495.00", "1497.00", "1499.00"),
    };

    let id = ClientOrderId::from("MARK-LIMIT-MARKETABILITY");
    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_id)
        .client_order_id(id)
        .side(side)
        .quantity(Quantity::from("1.000"))
        .price(Price::from(limit))
        .trigger_price(Price::from(trigger))
        .trigger_type(TriggerType::MarkPrice)
        .post_only(post_only)
        .trailing_offset(dec!(5))
        .limit_offset(dec!(3))
        .trailing_offset_type(TrailingOffsetType::Price)
        .submit(true)
        .build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));

    if order_type == OrderType::TrailingStopLimit {
        engine.process_mark_price(&MarkPriceUpdate::new(
            instrument_id,
            Price::from("1500.00"),
            2.into(),
            2.into(),
        ));
    }

    assert_eq!(
        engine.cache.borrow().order(&id).unwrap().status(),
        OrderStatus::Accepted
    );
    engine.process_mark_price(&MarkPriceUpdate::new(
        instrument_id,
        Price::from(trigger),
        3.into(),
        3.into(),
    ));
    let cache = cache.borrow();
    let order = cache.order(&id).unwrap();

    if post_only {
        assert_eq!(order.status(), OrderStatus::Rejected);
        assert_eq!(order.filled_qty(), Quantity::from("0.000"));
        assert_eq!(order.avg_px(), None);

        let rejected = order
            .events()
            .iter()
            .find_map(|event| match event {
                OrderEventAny::Rejected(event) => Some(event),
                _ => None,
            })
            .unwrap();

        assert_eq!(
            rejected.reason,
            format!(
                "POST_ONLY {order_type} {side} order limit px of {limit} would have been a TAKER: bid=1499.00, ask=1501.00"
            )
        );
    } else {
        assert_eq!(order.status(), OrderStatus::Filled);
        assert_eq!(order.filled_qty(), Quantity::from("1.000"));
        assert_eq!(order.avg_px(), Some(Price::from(fill_price).as_decimal()));
        assert_eq!(order.liquidity_side(), Some(LiquiditySide::Taker));
    }
}

#[rstest]
fn test_mark_price_limit_if_touched_rests_as_maker(
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let (engine, cache) = get_queue_engine(instrument, BookType::L1_MBP);

    let mut engine = CachingEngine {
        engine,
        cache: cache.clone(),
    };

    let instrument_id = engine.instrument.id();
    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from("1499.00"),
        Price::from("1501.00"),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        1.into(),
        1.into(),
    ));

    let (trigger, limit, bid, ask) = match side {
        OrderSide::Buy => ("1495.00", "1497.00", "1496.00", "1497.00"),
        OrderSide::Sell => ("1505.00", "1503.00", "1503.00", "1504.00"),
    };

    let id = ClientOrderId::from("MARK-RESTING-LIMIT");
    let mut order = OrderTestBuilder::new(OrderType::LimitIfTouched)
        .instrument_id(instrument_id)
        .client_order_id(id)
        .side(side)
        .quantity(Quantity::from("1.000"))
        .price(Price::from(limit))
        .trigger_price(Price::from(trigger))
        .trigger_type(TriggerType::MarkPrice)
        .submit(true)
        .build();
    engine.process_order(&mut order, AccountId::from("SIM-001"));
    engine.process_mark_price(&MarkPriceUpdate::new(
        instrument_id,
        Price::from(trigger),
        2.into(),
        2.into(),
    ));

    {
        let cache = cache.borrow();
        let order = cache.order(&id).unwrap();
        assert_eq!(order.status(), OrderStatus::Triggered);
        assert_eq!(order.liquidity_side(), Some(LiquiditySide::NoLiquiditySide));
        assert_eq!(order.filled_qty(), Quantity::from("0.000"));
    }

    engine.process_quote_tick(&QuoteTick::new(
        instrument_id,
        Price::from(bid),
        Price::from(ask),
        Quantity::from("10.000"),
        Quantity::from("10.000"),
        3.into(),
        3.into(),
    ));
    let cache = cache.borrow();
    let order = cache.order(&id).unwrap();
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.liquidity_side(), Some(LiquiditySide::Maker));
    assert_eq!(order.filled_qty(), Quantity::from("1.000"));
    assert_eq!(order.avg_px(), Some(Price::from(limit).as_decimal()));
}
