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
