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

use nautilus_model::events::OrderEventType;

use super::*;
use crate::trailing_stop_is_activated;

#[rstest]
fn test_quote_emulated_trailing_stop_uses_latest_cached_trade(
    instrument: CryptoPerpetual,
    #[values(TriggerType::Default, TriggerType::BidAsk)] emulation_trigger: TriggerType,
    #[values(TriggerType::LastPrice, TriggerType::LastOrBidAsk)] trigger_type: TriggerType,
) {
    let (_clock, cache, emulator) = create_emulator();
    let _risk_events = register_risk_event_handler("RiskEngine.process.cached_trailing_trade");
    add_instrument_to_cache(&cache, &instrument);
    cache
        .borrow_mut()
        .add_quote(create_quote_tick(&instrument, "5000.00", "5001.00"))
        .unwrap();
    cache
        .borrow_mut()
        .add_trade(create_trade_tick(&instrument, "5000.00"))
        .unwrap();
    let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(3))
        .trigger_type(trigger_type)
        .trailing_offset(dec!(10))
        .trailing_offset_type(TrailingOffsetType::Price)
        .emulation_trigger(emulation_trigger)
        .build();
    let client_order_id = order.client_order_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    emulator.borrow_mut().handle_submit_order(&command);

    assert_eq!(
        cache
            .borrow()
            .order(&client_order_id)
            .unwrap()
            .trigger_price(),
        Some(Price::from("4990.00"))
    );

    cache
        .borrow_mut()
        .add_trade(create_trade_tick(&instrument, "5050.00"))
        .unwrap();
    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5010.00", "5011.00"));

    let cache = cache.borrow();
    let order = cache.order(&client_order_id).unwrap();
    assert_eq!(order.trigger_price(), Some(Price::from("5040.00")));
    assert_eq!(order.quantity(), Quantity::from(3));
    assert_eq!(order.status(), OrderStatus::Emulated);
}

#[rstest]
fn test_last_price_emulated_trailing_stop_triggers_on_trades_not_quotes(
    instrument: CryptoPerpetual,
) {
    let (_clock, cache, emulator) = create_emulator();
    let _data_commands = register_data_command_handler("DataEngine.queue_execute.trailing");
    let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.trailing");
    add_instrument_to_cache(&cache, &instrument);
    let quote_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-QUOTE"))
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5200.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let trailing_order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-TRAILING"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(1))
        .trigger_type(TriggerType::LastPrice)
        .trailing_offset(dec!(10))
        .trailing_offset_type(TrailingOffsetType::Price)
        .emulation_trigger(TriggerType::LastPrice)
        .build();
    submit_to_emulator(&cache, &emulator, &instrument, &quote_order);
    submit_to_emulator(&cache, &emulator, &instrument, &trailing_order);

    // The first trade activates the stop and trails its trigger to 4990
    emulator
        .borrow_mut()
        .on_trade_tick(create_trade_tick(&instrument, "5000.00"));
    let trigger_price = cache
        .borrow()
        .order(&trailing_order.client_order_id())
        .unwrap()
        .trigger_price();
    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "4980.00", "4981.00"));
    let commands_after_quote = risk_commands.get_messages().len();
    emulator
        .borrow_mut()
        .on_trade_tick(create_trade_tick(&instrument, "4985.00"));

    assert_eq!(trigger_price, Some(Price::from("4990.00")));
    assert_eq!(commands_after_quote, 0);
    assert!(matches!(
        risk_commands.get_messages().as_slice(),
        [TradingCommand::SubmitOrder(command)]
            if command.client_order_id == trailing_order.client_order_id()
    ));
}

#[rstest]
fn test_restore_activated_trailing_stop_without_trigger(
    instrument: CryptoPerpetual,
    #[values(OrderType::TrailingStopMarket, OrderType::TrailingStopLimit)] order_type: OrderType,
) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let activation_price = Price::from("5050.00");
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from(1))
        .trigger_type(TriggerType::LastOrBidAsk)
        .activation_price(activation_price)
        .trailing_offset(dec!(10))
        .trailing_offset_type(TrailingOffsetType::Price)
        .emulation_trigger(TriggerType::BidAsk);

    if order_type == OrderType::TrailingStopLimit {
        builder.price(Price::from("5020.00")).limit_offset(dec!(5));
    }

    let order = builder.build();
    let client_order_id = order.client_order_id();

    let emulated = OrderEmulated::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        UUID4::new(),
        0.into(),
        0.into(),
        None,
    );

    let event = OrderEventAny::Emulated(emulated);

    {
        let mut cache = cache.borrow_mut();
        cache.add_order(order, None, None, false).unwrap();
        cache.update_order(&event).unwrap();
        cache.store_trailing_stop_activation(client_order_id, activation_price);
    }

    emulator.borrow_mut().on_start().unwrap();
    let after_start = cache.borrow().order_owned(&client_order_id).unwrap();

    // The quote crosses the preset limit but is below the activation price
    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5040.00", "5041.00"));
    let after_quote = cache.borrow().order_owned(&client_order_id).unwrap();

    emulator
        .borrow_mut()
        .on_trade_tick(create_trade_tick(&instrument, "5039.00"));
    let after_trade = cache.borrow().order_owned(&client_order_id).unwrap();

    assert_eq!(after_start.status(), OrderStatus::Emulated);
    assert_eq!(after_quote.status(), OrderStatus::Emulated);
    assert_eq!(after_quote.trigger_price(), None);
    assert_eq!(after_trade.status(), OrderStatus::Emulated);
    assert_eq!(after_trade.order_type(), order_type);
    assert_eq!(after_trade.activation_price(), Some(activation_price));
    assert_eq!(after_trade.trigger_price(), Some(Price::from("5030.00")));
    let expected_limit =
        (order_type == OrderType::TrailingStopLimit).then(|| Price::from("5035.00"));
    assert_eq!(after_trade.price(), expected_limit);
}

#[rstest]
fn test_trailing_stop_activation_does_not_rewrite_order_events(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let (database, control) = FailNthAddOrderDatabase::create();
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(database)))));
    let instrument_id = crypto_perpetual_ethusdt.id();
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();
    cache
        .borrow_mut()
        .add_quote(QuoteTick::new(
            instrument_id,
            Price::from("5000.00"),
            Price::from("5001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            0.into(),
            0.into(),
        ))
        .unwrap();
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let emulator = Rc::new(RefCell::new(OrderEmulator::new(clock, cache.clone())));
    OrderEmulator::register_msgbus_handlers(&emulator);
    let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
        .instrument_id(instrument_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trailing_offset(dec!(10))
        .trailing_offset_type(TrailingOffsetType::Price)
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    msgbus::send_trading_command(
        MessagingSwitchboard::order_emulator_execute(),
        submit_command(&order),
    );

    let (status, is_activated) = match &*cache.borrow().order(&order.client_order_id()).unwrap() {
        OrderAny::TrailingStopMarket(order) => (order.status(), order.is_activated),
        other => panic!("Expected trailing stop market order, was {other:?}"),
    };

    let events = control.order_events();
    let has_duplicates = events
        .iter()
        .enumerate()
        .any(|(i, event)| events[..i].contains(event));
    let event_types: Vec<OrderEventType> = events.iter().map(OrderEventAny::event_type).collect();
    let replayed = OrderAny::from_events(
        std::iter::once(OrderEventAny::Initialized(order.init_event().clone()))
            .chain(events.iter().cloned())
            .collect(),
    )
    .unwrap();
    assert_eq!(status, OrderStatus::Emulated);
    assert!(is_activated);
    assert!(!events.is_empty());
    assert!(!has_duplicates, "duplicate events {events:?}");
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, OrderEventAny::Initialized(_)))
    );
    assert_eq!(
        event_types,
        [OrderEventType::Updated, OrderEventType::Emulated],
        "persisted events {events:?}"
    );
    assert_eq!(replayed.status(), OrderStatus::Emulated);
}

#[rstest]
fn test_last_price_trailing_activation_uses_trade_in_mixed_core(
    instrument: CryptoPerpetual,
    #[values(TriggerType::Default, TriggerType::BidAsk, TriggerType::LastPrice)]
    trigger_type: TriggerType,
    #[values(OrderType::TrailingStopMarket, OrderType::TrailingStopLimit)] order_type: OrderType,
    #[values(false, true)] explicit_activation: bool,
) {
    let (_clock, cache, emulator) = create_emulator();
    let events = register_risk_event_handler("RiskEngine.process.mixed_trailing_activation");
    add_instrument_to_cache(&cache, &instrument);
    let quote_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-ACTIVATION-QUOTE"))
        .side(OrderSide::Buy)
        .trigger_price(Price::from("7000.00"))
        .quantity(Quantity::from(2))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-ACTIVATION-LAST"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from(3))
        .trigger_type(trigger_type)
        .trailing_offset(dec!(10))
        .limit_offset(dec!(12))
        .trailing_offset_type(TrailingOffsetType::Price)
        .emulation_trigger(TriggerType::LastPrice);

    if explicit_activation {
        builder.activation_price(Price::from("5050.00"));
    }

    let last_order = builder.build();
    submit_to_emulator(&cache, &emulator, &instrument, &quote_order);
    submit_to_emulator(&cache, &emulator, &instrument, &last_order);
    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "6000.00", "6001.00"));

    {
        let cache = cache.borrow();
        let cached = cache.order(&last_order.client_order_id()).unwrap();
        let emulator = emulator.borrow();
        let core = emulator.get_matching_core(&instrument.id()).unwrap();
        assert!(!trailing_stop_is_activated(&cached));
        assert_eq!(cached.trigger_price(), None);
        assert_eq!(cached.status(), OrderStatus::Emulated);
        assert!(core.order_exists(last_order.client_order_id()));
        assert!(
            emulator
                .get_submit_order_commands()
                .contains_key(&last_order.client_order_id())
        );
    }

    emulator
        .borrow_mut()
        .on_trade_tick(create_trade_tick(&instrument, "5000.00"));
    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "6000.00", "6001.00"));

    {
        let cache = cache.borrow();
        let cached = cache.order(&last_order.client_order_id()).unwrap();

        assert_eq!(trailing_stop_is_activated(&cached), !explicit_activation);
        assert_eq!(
            cached.trigger_price(),
            (!explicit_activation).then(|| Price::from("4990.00"))
        );
        assert_eq!(cached.status(), OrderStatus::Emulated);
    }

    emulator
        .borrow_mut()
        .on_trade_tick(create_trade_tick(&instrument, "5055.00"));
    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5100.00", "5101.00"));

    {
        let cache = cache.borrow();
        let cached = cache.order(&last_order.client_order_id()).unwrap();

        assert!(trailing_stop_is_activated(&cached));
        assert_eq!(cached.trigger_price(), Some(Price::from("5045.00")));
        assert_eq!(
            cached.price(),
            (order_type == OrderType::TrailingStopLimit).then(|| Price::from("5043.00"))
        );
        assert_eq!(cached.status(), OrderStatus::Emulated);
    }

    emulator
        .borrow_mut()
        .on_trade_tick(create_trade_tick(&instrument, "5044.00"));

    let cache = cache.borrow();
    let emulator = emulator.borrow();
    let core = emulator.get_matching_core(&instrument.id()).unwrap();
    let released = cache.order(&last_order.client_order_id()).unwrap();
    assert_eq!(released.status(), OrderStatus::Released);
    assert_eq!(released.quantity(), Quantity::from(3));
    assert_eq!(
        released.order_type(),
        if order_type == OrderType::TrailingStopLimit {
            OrderType::Limit
        } else {
            OrderType::Market
        }
    );
    assert_eq!(
        released.price(),
        (order_type == OrderType::TrailingStopLimit).then(|| Price::from("5043.00"))
    );
    assert!(!core.order_exists(last_order.client_order_id()));
    assert!(
        !emulator
            .get_submit_order_commands()
            .contains_key(&last_order.client_order_id())
    );
    assert!(core.order_exists(quote_order.client_order_id()));

    let releases: Vec<_> = events
        .get_messages()
        .into_iter()
        .filter_map(|event| match event {
            OrderEventAny::Released(event) => Some((event.client_order_id, event.released_price)),
            _ => None,
        })
        .collect();

    assert_eq!(
        releases,
        vec![(last_order.client_order_id(), Price::from("5044.00"))]
    );
}
