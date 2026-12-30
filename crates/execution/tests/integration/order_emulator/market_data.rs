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

use super::*;

#[rstest]
#[case::bid_ask_quote_below(TriggerType::BidAsk, Some(("5098.00", "5099.00")), Some("5101.00"), (Some(false), Some(true)))]
#[case::bid_ask_quote_above(TriggerType::BidAsk, Some(("5101.00", "5102.00")), Some("5099.00"), (Some(true), Some(false)))]
#[case::default_quote(TriggerType::Default, Some(("5098.00", "5099.00")), Some("5101.00"), (Some(false), Some(true)))]
#[case::last_price_trade_below(TriggerType::LastPrice, Some(("5101.00", "5102.00")), Some("5099.00"), (Some(false), Some(true)))]
#[case::last_price_trade_above(TriggerType::LastPrice, Some(("5098.00", "5099.00")), Some("5101.00"), (Some(true), Some(false)))]
#[case::last_price_quote_only(TriggerType::LastPrice, Some(("5098.00", "5099.00")), None, (None, None))]
#[case::last_price_trade_only(
    TriggerType::LastPrice,
    None,
    Some("5101.00"),
    (Some(true), Some(false))
)]
#[case::bid_ask_trade_only(TriggerType::BidAsk, None, Some("5101.00"), (None, None))]
#[case::default_trade_only(TriggerType::Default, None, Some("5101.00"), (None, None))]
#[case::bid_ask_no_data(TriggerType::BidAsk, None, None, (None, None))]
#[case::default_no_data(TriggerType::Default, None, None, (None, None))]
#[case::last_price_no_data(TriggerType::LastPrice, None, None, (None, None))]
fn test_submit_order_uses_cached_emulation_source(
    instrument: CryptoPerpetual,
    #[case] emulation_trigger: TriggerType,
    #[case] quote: Option<(&str, &str)>,
    #[case] trade: Option<&str>,
    #[case] stop_matches: (Option<bool>, Option<bool>),
    #[values(
        OrderType::Limit,
        OrderType::StopMarket,
        OrderType::StopLimit,
        OrderType::MarketIfTouched,
        OrderType::LimitIfTouched
    )]
    order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_events = register_risk_event_handler("RiskEngine.process.submit_cached_source");
    add_instrument_to_cache(&cache, &instrument);

    if let Some((bid, ask)) = quote {
        cache
            .borrow_mut()
            .add_quote(create_quote_tick(&instrument, bid, ask))
            .unwrap();
    }

    if let Some(price) = trade {
        cache
            .borrow_mut()
            .add_trade(create_trade_tick(&instrument, price))
            .unwrap();
    }

    let order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument.id())
        .side(side)
        .price(Price::from("5100.00"))
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(3))
        .emulation_trigger(emulation_trigger)
        .build();
    let client_order_id = order.client_order_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    emulator.borrow_mut().handle_submit_order(&command);

    let stop_matches = match side {
        OrderSide::Buy => stop_matches.0,
        OrderSide::Sell => stop_matches.1,
    };

    let should_release = stop_matches.is_some_and(|matches| match order_type {
        OrderType::StopMarket | OrderType::StopLimit => matches,
        _ => !matches,
    });

    let expected_status = if should_release {
        OrderStatus::Released
    } else {
        OrderStatus::Emulated
    };

    let expected_type = if should_release {
        match order_type {
            OrderType::StopLimit | OrderType::LimitIfTouched => OrderType::Limit,
            _ => OrderType::Market,
        }
    } else {
        order_type
    };

    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let emulator = emulator.borrow();
    let core = emulator.get_matching_core(&instrument.id()).unwrap();
    let events = risk_events.get_messages();
    assert_eq!(cached_order.status(), expected_status);
    assert_eq!(cached_order.order_type(), expected_type);
    assert_eq!(cached_order.quantity(), Quantity::from(3));
    assert_eq!(core.order_exists(client_order_id), !should_release);
    assert_eq!(
        emulator
            .get_submit_order_commands()
            .contains_key(&client_order_id),
        !should_release
    );
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].client_order_id(), client_order_id);
    assert_eq!(
        matches!(&events[0], OrderEventAny::Released(_)),
        should_release
    );
    assert_eq!(
        matches!(&events[0], OrderEventAny::Emulated(_)),
        !should_release
    );

    let expected_price = match (emulation_trigger, side) {
        (TriggerType::LastPrice, _) => trade.map(Price::from),
        (_, OrderSide::Buy) => quote.map(|(_, ask)| Price::from(ask)),
        (_, OrderSide::Sell) => quote.map(|(bid, _)| Price::from(bid)),
    };

    let released_price = match &events[0] {
        OrderEventAny::Released(event) => Some(event.released_price),
        _ => None,
    };

    assert_eq!(released_price, expected_price.filter(|_| should_release));
}

#[rstest]
fn test_submit_order_seeds_cached_trigger_instrument(
    instrument: CryptoPerpetual,
    #[values(TriggerType::BidAsk, TriggerType::LastPrice)] emulation_trigger: TriggerType,
) {
    let (_clock, cache, emulator) = create_emulator();
    let _risk_events = register_risk_event_handler("RiskEngine.process.cached_trigger_instrument");
    let trigger_instrument = btcusd_bybit();
    add_instrument_to_cache(&cache, &instrument);
    add_instrument_to_cache(&cache, &trigger_instrument);
    cache
        .borrow_mut()
        .add_quote(create_quote_tick(&instrument, "5099.00", "5101.00"))
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(create_trade_tick(&instrument, "5101.00"))
        .unwrap();
    cache
        .borrow_mut()
        .add_quote(create_quote_tick(&trigger_instrument, "5098.00", "5099.00"))
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(create_trade_tick(&trigger_instrument, "5099.00"))
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .trigger_instrument_id(trigger_instrument.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(emulation_trigger)
        .build();
    let client_order_id = order.client_order_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    emulator.borrow_mut().handle_submit_order(&command);

    let emulator = emulator.borrow();
    let core = emulator
        .get_matching_core(&trigger_instrument.id())
        .unwrap();

    let uses_quotes = emulation_trigger != TriggerType::LastPrice;
    assert_eq!(core.bid, uses_quotes.then(|| Price::from("5098.00")));
    assert_eq!(core.ask, uses_quotes.then(|| Price::from("5099.00")));
    assert_eq!(
        core.last,
        (emulation_trigger == TriggerType::LastPrice).then(|| Price::from("5099.00"))
    );
    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Emulated
    );
    assert!(emulator.get_matching_core(&instrument.id()).is_none());
}

#[rstest]
#[case(TriggerType::LastPrice, TriggerType::BidAsk)]
#[case(TriggerType::LastPrice, TriggerType::Default)]
#[case(TriggerType::BidAsk, TriggerType::LastPrice)]
#[case(TriggerType::Default, TriggerType::LastPrice)]
fn test_submit_order_uses_mixed_cached_sources(
    instrument: CryptoPerpetual,
    #[case] first_source: TriggerType,
    #[case] second_source: TriggerType,
    #[values(Some(("5098.00", "5099.00")), Some(("5101.00", "5102.00")), None)] quote: Option<(
        &str,
        &str,
    )>,
    #[values(Some("5099.00"), Some("5101.00"), None)] trade: Option<&str>,
    #[values(
        OrderType::Limit,
        OrderType::StopMarket,
        OrderType::StopLimit,
        OrderType::MarketIfTouched,
        OrderType::LimitIfTouched
    )]
    order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
) {
    let (_clock, cache, emulator) = create_emulator();
    let events = register_risk_event_handler("RiskEngine.process.mixed_cached_sources");
    add_instrument_to_cache(&cache, &instrument);

    if let Some((bid, ask)) = quote {
        cache
            .borrow_mut()
            .add_quote(create_quote_tick(&instrument, bid, ask))
            .unwrap();
    }

    if let Some(price) = trade {
        cache
            .borrow_mut()
            .add_trade(create_trade_tick(&instrument, price))
            .unwrap();
    }

    let first = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-MIXED-FIRST"))
        .side(side)
        .trigger_price(Price::from(if side == OrderSide::Buy {
            "6000.00"
        } else {
            "4000.00"
        }))
        .quantity(Quantity::from(2))
        .emulation_trigger(first_source)
        .build();

    let second = OrderTestBuilder::new(order_type)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-MIXED-SECOND"))
        .side(side)
        .price(Price::from("5100.00"))
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(3))
        .emulation_trigger(second_source)
        .build();
    submit_to_emulator(&cache, &emulator, &instrument, &first);
    let first_command = emulator
        .borrow()
        .get_submit_order_commands()
        .get(&first.client_order_id())
        .cloned()
        .unwrap();
    submit_to_emulator(&cache, &emulator, &instrument, &second);

    let market_price = if second_source == TriggerType::LastPrice {
        trade.map(Price::from)
    } else {
        quote.map(|(bid, ask)| Price::from(if side == OrderSide::Buy { ask } else { bid }))
    };

    let released = market_price.is_some_and(|price| {
        let stop = matches!(order_type, OrderType::StopMarket | OrderType::StopLimit);
        match (side, stop) {
            (OrderSide::Buy, true) | (OrderSide::Sell, false) => price >= Price::from("5100.00"),
            _ => price <= Price::from("5100.00"),
        }
    });

    let cache = cache.borrow();
    let emulator = emulator.borrow();
    let core = emulator.get_matching_core(&instrument.id()).unwrap();
    let commands = emulator.get_submit_order_commands();
    let first_cached = cache.order(&first.client_order_id()).unwrap();
    let second_cached = cache.order(&second.client_order_id()).unwrap();
    assert_eq!(first_cached.status(), OrderStatus::Emulated);
    assert_eq!(first_cached.quantity(), Quantity::from(2));
    assert!(core.order_exists(first.client_order_id()));
    assert_eq!(commands.get(&first.client_order_id()), Some(&first_command));
    assert_eq!(
        second_cached.status(),
        if released {
            OrderStatus::Released
        } else {
            OrderStatus::Emulated
        }
    );
    assert_eq!(second_cached.quantity(), Quantity::from(3));
    assert_eq!(core.order_exists(second.client_order_id()), !released);
    assert_eq!(commands.contains_key(&second.client_order_id()), !released);
    assert_eq!(commands.len(), if released { 1 } else { 2 });
    assert_eq!(core.bid, quote.map(|(bid, _)| Price::from(bid)));
    assert_eq!(core.ask, quote.map(|(_, ask)| Price::from(ask)));
    assert_eq!(core.last, trade.map(Price::from));
    assert_eq!(emulator.subscribed_quotes(), vec![instrument.id()]);
    assert_eq!(emulator.subscribed_trades(), vec![instrument.id()]);
    let events = events.get_messages();
    assert_eq!(events.len(), 2);

    match &events[1] {
        OrderEventAny::Released(event) => {
            assert!(released);
            assert_eq!(event.client_order_id, second.client_order_id());
            assert_eq!(event.released_price, market_price.unwrap());
        }
        OrderEventAny::Emulated(event) => {
            assert!(!released);
            assert_eq!(event.client_order_id, second.client_order_id());
        }
        event => panic!("Unexpected event: {event:?}"),
    }
}

#[rstest]
fn test_mixed_sources_release_only_on_selected_updates(
    instrument: CryptoPerpetual,
    #[values(TriggerType::Default, TriggerType::BidAsk)] quote_source: TriggerType,
    #[values(
        OrderType::Limit,
        OrderType::StopMarket,
        OrderType::StopLimit,
        OrderType::MarketIfTouched,
        OrderType::LimitIfTouched
    )]
    order_type: OrderType,
    #[values(OrderSide::Buy, OrderSide::Sell)] side: OrderSide,
    #[values(false, true)] trade_first: bool,
) {
    let (_clock, cache, emulator) = create_emulator();
    let events = register_risk_event_handler("RiskEngine.process.mixed_updates");
    add_instrument_to_cache(&cache, &instrument);
    let stop = matches!(order_type, OrderType::StopMarket | OrderType::StopLimit);
    let releases_above = (side == OrderSide::Buy) == stop;
    let (holding_bid, holding_ask, holding_trade, release_bid, release_ask, release_trade) =
        if releases_above {
            (
                "5097.00", "5098.00", "5099.00", "5102.00", "5103.00", "5101.00",
            )
        } else {
            (
                "5102.00", "5103.00", "5101.00", "5097.00", "5098.00", "5099.00",
            )
        };

    for (id, source) in [
        ("O-UPDATE-QUOTE", quote_source),
        ("O-UPDATE-TRADE", TriggerType::LastPrice),
    ] {
        let order = OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from(id))
            .side(side)
            .price(Price::from("5100.00"))
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(3))
            .emulation_trigger(source)
            .build();
        submit_to_emulator(&cache, &emulator, &instrument, &order);
    }

    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, holding_bid, holding_ask));
    emulator
        .borrow_mut()
        .on_trade_tick(create_trade_tick(&instrument, holding_trade));

    for step in 0..2 {
        let is_trade = (step == 0) == trade_first;
        if is_trade {
            emulator
                .borrow_mut()
                .on_trade_tick(create_trade_tick(&instrument, release_trade));
        } else {
            emulator.borrow_mut().on_quote_tick(create_quote_tick(
                &instrument,
                release_bid,
                release_ask,
            ));
        }

        let cache = cache.borrow();
        let emulator = emulator.borrow();
        let core = emulator.get_matching_core(&instrument.id()).unwrap();

        for (id, is_trade_order) in [("O-UPDATE-QUOTE", false), ("O-UPDATE-TRADE", true)] {
            let id = ClientOrderId::from(id);
            let released = step == 1 || is_trade_order == is_trade;
            assert_eq!(
                cache.order(&id).unwrap().status(),
                if released {
                    OrderStatus::Released
                } else {
                    OrderStatus::Emulated
                }
            );
            assert_eq!(core.order_exists(id), !released);
            assert_eq!(
                emulator.get_submit_order_commands().contains_key(&id),
                !released
            );
        }
    }

    let released: Vec<_> = events
        .get_messages()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Released(event) => Some((event.client_order_id, event.released_price)),
            _ => None,
        })
        .collect();

    let quote_price = Price::from(if side == OrderSide::Buy {
        release_ask
    } else {
        release_bid
    });

    let mut expected = vec![
        (ClientOrderId::from("O-UPDATE-QUOTE"), quote_price),
        (
            ClientOrderId::from("O-UPDATE-TRADE"),
            Price::from(release_trade),
        ),
    ];

    if trade_first {
        expected.reverse();
    }

    assert_eq!(released, expected);
}

#[rstest]
#[case("5102.00", "5103.00", "5099.00", true)]
#[case("5097.00", "5098.00", "5101.00", false)]
fn test_modify_last_price_limit_uses_trade_in_mixed_core(
    instrument: CryptoPerpetual,
    #[case] bid: &str,
    #[case] ask: &str,
    #[case] trade: &str,
    #[case] released: bool,
) {
    let (_clock, cache, emulator) = create_emulator();
    let events = register_risk_event_handler("RiskEngine.process.modify_mixed_limit");
    add_instrument_to_cache(&cache, &instrument);
    cache
        .borrow_mut()
        .add_quote(create_quote_tick(&instrument, bid, ask))
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(create_trade_tick(&instrument, trade))
        .unwrap();
    let quote_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-MODIFY-QUOTE"))
        .side(OrderSide::Buy)
        .trigger_price(Price::from("6000.00"))
        .quantity(Quantity::from(2))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let last_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-MODIFY-LAST"))
        .side(OrderSide::Buy)
        .price(Price::from("5090.00"))
        .quantity(Quantity::from(3))
        .emulation_trigger(TriggerType::LastPrice)
        .build();
    submit_to_emulator(&cache, &emulator, &instrument, &quote_order);
    submit_to_emulator(&cache, &emulator, &instrument, &last_order);

    let modify = ModifyOrder::new(
        last_order.trader_id(),
        None,
        last_order.strategy_id(),
        instrument.id(),
        last_order.client_order_id(),
        None,
        None,
        Some(Price::from("5100.00")),
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
        None,
    );

    emulator
        .borrow_mut()
        .execute(TradingCommand::ModifyOrder(modify));

    let cache = cache.borrow();
    let emulator = emulator.borrow();
    let core = emulator.get_matching_core(&instrument.id()).unwrap();
    let cached = cache.order(&last_order.client_order_id()).unwrap();
    assert_eq!(
        cached.status(),
        if released {
            OrderStatus::Released
        } else {
            OrderStatus::Emulated
        }
    );
    assert_eq!(cached.quantity(), Quantity::from(3));
    assert_eq!(core.order_exists(last_order.client_order_id()), !released);
    assert_eq!(
        emulator
            .get_submit_order_commands()
            .contains_key(&last_order.client_order_id()),
        !released
    );
    assert_eq!(
        cache
            .order(&quote_order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Emulated
    );
    assert!(core.order_exists(quote_order.client_order_id()));
    assert!(
        emulator
            .get_submit_order_commands()
            .contains_key(&quote_order.client_order_id())
    );

    let release_prices: Vec<_> = events
        .get_messages()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Released(event) => Some(event.released_price),
            _ => None,
        })
        .collect();

    assert_eq!(
        release_prices,
        if released {
            vec![Price::from(trade)]
        } else {
            vec![]
        }
    );
}

#[rstest]
fn test_submit_order_preserves_existing_matching_core(
    instrument: CryptoPerpetual,
    #[values(TriggerType::BidAsk, TriggerType::LastPrice)] emulation_trigger: TriggerType,
) {
    let (_clock, cache, emulator) = create_emulator();
    let _risk_events = register_risk_event_handler("RiskEngine.process.cached_existing_core");
    add_instrument_to_cache(&cache, &instrument);
    cache
        .borrow_mut()
        .add_quote(create_quote_tick(&instrument, "5098.00", "5099.00"))
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(create_trade_tick(&instrument, "5099.00"))
        .unwrap();

    let first = create_stop_market_order(&instrument, emulation_trigger);
    let first_id = first.client_order_id();
    let first_command = create_submit_order(&instrument, &first);
    cache
        .borrow_mut()
        .add_order(first, None, None, false)
        .unwrap();
    emulator.borrow_mut().handle_submit_order(&first_command);
    cache
        .borrow_mut()
        .add_quote(create_quote_tick(&instrument, "5101.00", "5102.00"))
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(create_trade_tick(&instrument, "5102.00"))
        .unwrap();
    let second = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-CACHED-SECOND"))
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(emulation_trigger)
        .build();
    let second_id = second.client_order_id();
    let second_command = create_submit_order(&instrument, &second);
    cache
        .borrow_mut()
        .add_order(second, None, None, false)
        .unwrap();

    emulator.borrow_mut().handle_submit_order(&second_command);

    let emulator = emulator.borrow();
    let core = emulator.get_matching_core(&instrument.id()).unwrap();
    assert_eq!(
        core.ask,
        (emulation_trigger != TriggerType::LastPrice).then(|| Price::from("5099.00"))
    );
    assert_eq!(
        core.last,
        (emulation_trigger == TriggerType::LastPrice).then(|| Price::from("5099.00"))
    );
    assert!(core.order_exists(first_id));
    assert!(core.order_exists(second_id));
    assert_eq!(
        cache.borrow().order(&first_id).unwrap().status(),
        OrderStatus::Emulated
    );
    assert_eq!(
        cache.borrow().order(&second_id).unwrap().status(),
        OrderStatus::Emulated
    );
}

#[rstest]
#[case(OrderType::StopMarket, ("5099.00", "5101.00"), "5099.00", "5101.00")]
#[case(OrderType::Limit, ("5098.00", "5099.00"), "5101.00", "5099.00")]
fn test_modify_last_price_order_ignores_cached_quote_before_first_trade(
    instrument: CryptoPerpetual,
    #[case] order_type: OrderType,
    #[case] quote: (&str, &str),
    #[case] trade: &str,
    #[case] next_trade: &str,
) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_events = register_risk_event_handler("RiskEngine.process.modify_cached_quote");
    add_instrument_to_cache(&cache, &instrument);
    cache
        .borrow_mut()
        .add_quote(create_quote_tick(&instrument, quote.0, quote.1))
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(create_trade_tick(&instrument, trade))
        .unwrap();
    let order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5150.00"))
        .price(Price::from("5050.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::LastPrice)
        .build();
    let client_order_id = order.client_order_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    emulator.borrow_mut().handle_submit_order(&command);

    let modify = ModifyOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        None,
        None,
        (order_type == OrderType::Limit).then(|| Price::from("5100.00")),
        (order_type == OrderType::StopMarket).then(|| Price::from("5100.00")),
        UUID4::new(),
        0.into(),
        None,
        None,
        None,
    );

    emulator
        .borrow_mut()
        .execute(TradingCommand::ModifyOrder(modify));

    {
        let cache = cache.borrow();
        let cached_order = cache.order(&client_order_id).unwrap();
        let core = emulator
            .borrow()
            .get_matching_core(&instrument.id())
            .unwrap();
        assert_eq!(core.bid, None);
        assert_eq!(core.ask, None);
        assert_eq!(core.last, Some(Price::from(trade)));
        assert_eq!(cached_order.status(), OrderStatus::Emulated);
        assert_eq!(
            if order_type == OrderType::Limit {
                cached_order.price()
            } else {
                cached_order.trigger_price()
            },
            Some(Price::from("5100.00"))
        );
        assert!(matches!(risk_events.get_messages().as_slice(),
            [OrderEventAny::Emulated(event)] if event.client_order_id == client_order_id
        ));
    }

    emulator
        .borrow_mut()
        .on_trade_tick(create_trade_tick(&instrument, next_trade));

    assert_eq!(
        cache.borrow().order(&client_order_id).unwrap().status(),
        OrderStatus::Released
    );
    assert!(matches!(risk_events.get_messages().as_slice(),
        [OrderEventAny::Emulated(_), OrderEventAny::Released(event)]
            if event.client_order_id == client_order_id
                && event.released_price == Price::from(next_trade)
    ));
}

#[rstest]
fn test_last_price_emulated_stop_triggers_on_trades_not_quotes(
    instrument: CryptoPerpetual,
    #[values(false, true)] modified: bool,
) {
    let (_clock, cache, emulator) = create_emulator();
    let _data_commands = register_data_command_handler("DataEngine.queue_execute.last_price");
    let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.last_price");
    add_instrument_to_cache(&cache, &instrument);

    // A quote-triggered order on the same instrument subscribes the emulator to quotes
    let quote_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-QUOTE"))
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5200.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .build();

    // The modified case re-indexes the order through the modify path
    let initial_trigger = if modified { "5150.00" } else { "5100.00" };
    let last_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-LAST"))
        .side(OrderSide::Buy)
        .trigger_price(Price::from(initial_trigger))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::LastPrice)
        .build();
    submit_to_emulator(&cache, &emulator, &instrument, &quote_order);
    submit_to_emulator(&cache, &emulator, &instrument, &last_order);

    if modified {
        let modify = ModifyOrder::new(
            last_order.trader_id(),
            None,
            last_order.strategy_id(),
            instrument.id(),
            last_order.client_order_id(),
            None,
            None,
            None,
            Some(Price::from("5100.00")),
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        );

        emulator
            .borrow_mut()
            .execute(TradingCommand::ModifyOrder(modify));
    }

    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5100.00", "5101.00"));
    let commands_after_quote = risk_commands.get_messages().len();
    emulator
        .borrow_mut()
        .on_trade_tick(create_trade_tick(&instrument, "5101.00"));

    assert_eq!(commands_after_quote, 0);
    assert!(matches!(
        risk_commands.get_messages().as_slice(),
        [TradingCommand::SubmitOrder(command)]
            if command.client_order_id == last_order.client_order_id()
    ));
}

#[rstest]
fn test_quote_tick_updates_matching_core_prices(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);

    let quote = create_quote_tick(&instrument, "5060.00", "5070.00");
    emulator.borrow_mut().on_quote_tick(quote);

    let core = emulator
        .borrow()
        .get_matching_core(&instrument.id())
        .unwrap();
    assert_eq!(core.bid, Some(Price::from("5060.00")));
    assert_eq!(core.ask, Some(Price::from("5070.00")));
}

#[rstest]
fn test_trade_tick_updates_matching_core_last_price(
    instrument: CryptoPerpetual,
    #[values(false, true)] quotes_subscribed: bool,
) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::LastPrice);
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);

    let quote = create_quote_tick(&instrument, "5060.00", "5070.00");

    if quotes_subscribed {
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-QUOTES"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("5200.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        submit_to_emulator(&cache, &emulator, &instrument, &order);
        emulator.borrow_mut().on_quote_tick(quote);
    }

    let trade = create_trade_tick(&instrument, "5065.00");
    emulator.borrow_mut().on_trade_tick(trade);

    let core = emulator
        .borrow()
        .get_matching_core(&instrument.id())
        .unwrap();
    assert_eq!(core.last, Some(Price::from("5065.00")));
    assert_eq!(core.bid, quotes_subscribed.then_some(quote.bid_price));
    assert_eq!(core.ask, quotes_subscribed.then_some(quote.ask_price));
}
