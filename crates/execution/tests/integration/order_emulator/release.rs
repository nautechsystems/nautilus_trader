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

use nautilus_common::msgbus::stubs::get_typed_message_saving_handler;

use super::*;

#[rstest]
fn test_release_updates_cache_before_publication_and_defers_reentrant_commands(
    instrument: CryptoPerpetual,
    #[values(OrderType::StopLimit, OrderType::StopMarket)] order_type: OrderType,
) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.release_events");
    add_instrument_to_cache(&cache, &instrument);
    let order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("5102.00"))
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(3))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let sibling = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-REENTRANT-CANCEL"))
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5200.00"))
        .quantity(Quantity::from(2))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    submit_to_emulator(&cache, &emulator, &instrument, &order);
    submit_to_emulator(&cache, &emulator, &instrument, &sibling);
    let client_order_id = order.client_order_id();

    let cancel = CancelOrder::new(
        sibling.trader_id(),
        None,
        sibling.strategy_id(),
        sibling.instrument_id(),
        sibling.client_order_id(),
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
        None,
    );

    let observed = Rc::new(RefCell::new(Vec::new()));

    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        TypedIntoHandler::from({
            let cache = cache.clone();
            let observed = observed.clone();
            let exec_handler = risk_commands.handler();
            move |command: TradingCommand| {
                let cached_order = cache.borrow().order_owned(&client_order_id).unwrap();
                observed.borrow_mut().push((
                    "exec",
                    cached_order.status(),
                    cached_order.order_type(),
                    cached_order.last_event().clone(),
                ));
                exec_handler.handle(command);
            }
        }),
    );

    let order_handler = TypedHandler::from({
        let cache = cache.clone();
        let observed = observed.clone();
        move |event: &OrderEventAny| {
            if event.client_order_id() != client_order_id {
                return;
            }

            let cached_order = cache.borrow().order_owned(&client_order_id).unwrap();
            observed.borrow_mut().push((
                "order",
                cached_order.status(),
                cached_order.order_type(),
                cached_order.last_event().clone(),
            ));

            if matches!(event, OrderEventAny::Initialized(_)) {
                assert!(!cache.borrow().is_order_emulated(&client_order_id));
                msgbus::send_trading_command(
                    MessagingSwitchboard::order_emulator_execute(),
                    TradingCommand::CancelOrder(cancel.clone()),
                );
            }
        }
    });

    msgbus::subscribe_order_events(
        format!("events.order.{}", order.strategy_id()).into(),
        order_handler.clone(),
        None,
    );
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::risk_engine_process(),
        TypedIntoHandler::from({
            let cache = cache.clone();
            let observed = observed.clone();
            move |event: OrderEventAny| {
                if event.client_order_id() != client_order_id {
                    return;
                }

                let cached_order = cache.borrow().order_owned(&client_order_id).unwrap();
                observed.borrow_mut().push((
                    "risk",
                    cached_order.status(),
                    cached_order.order_type(),
                    cached_order.last_event().clone(),
                ));
            }
        }),
    );

    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5099.00", "5101.00"));
    msgbus::unsubscribe_order_events(
        format!("events.order.{}", order.strategy_id()).into(),
        &order_handler,
    );
    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let events = cached_order.events();

    let released_type = match order_type {
        OrderType::StopLimit => OrderType::Limit,
        _ => OrderType::Market,
    };

    assert_eq!(
        observed.borrow().as_slice(),
        [
            (
                "order",
                OrderStatus::Initialized,
                released_type,
                events[events.len() - 2].clone(),
            ),
            (
                "risk",
                OrderStatus::Released,
                released_type,
                cached_order.last_event().clone(),
            ),
            (
                "order",
                OrderStatus::Released,
                released_type,
                cached_order.last_event().clone(),
            ),
            (
                "exec",
                OrderStatus::Released,
                released_type,
                cached_order.last_event().clone(),
            ),
        ],
    );
    assert_eq!(
        cache.order(&sibling.client_order_id()).unwrap().status(),
        OrderStatus::Canceled,
    );
    assert!(matches!(
        risk_commands.get_messages().as_slice(),
        [TradingCommand::SubmitOrder(command)] if command.client_order_id == client_order_id
    ));
    assert!(emulator.borrow().get_submit_order_commands().is_empty());
    assert!(
        emulator
            .borrow()
            .get_matching_core(&instrument.id())
            .unwrap()
            .get_orders()
            .is_empty()
    );
}

#[rstest]
fn test_release_stops_when_cached_order_rejects_released_event(
    instrument: CryptoPerpetual,
    #[values(OrderType::StopLimit, OrderType::StopMarket)] order_type: OrderType,
) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_events = register_risk_event_handler("RiskEngine.process.release_rejected");
    let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.release_rejected");
    add_instrument_to_cache(&cache, &instrument);
    let order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("5102.00"))
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(3))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    submit_to_emulator(&cache, &emulator, &instrument, &order);
    let client_order_id = order.client_order_id();
    let held_order = cache.borrow().order_owned(&client_order_id).unwrap();
    let canceled = TestOrderEventStubs::canceled(&order, AccountId::from("ACCOUNT-RELEASE"), None);
    let observed = Rc::new(RefCell::new(Vec::new()));

    let order_handler = TypedHandler::from({
        let cache = cache.clone();
        let canceled = canceled.clone();
        let observed = observed.clone();
        move |event: &OrderEventAny| {
            observed.borrow_mut().push(event.clone());

            if matches!(event, OrderEventAny::Initialized(_)) {
                cache.borrow_mut().update_order(&canceled).unwrap();
            }
        }
    });

    msgbus::subscribe_order_events(
        format!("events.order.{}", order.strategy_id()).into(),
        order_handler.clone(),
        None,
    );
    risk_events.clear();

    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5099.00", "5101.00"));
    msgbus::unsubscribe_order_events(
        format!("events.order.{}", order.strategy_id()).into(),
        &order_handler,
    );

    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let events = cached_order.events();
    let mut expected_events = held_order.events();
    expected_events.push(events[held_order.events().len()]);
    expected_events.push(&canceled);

    assert_eq!(cached_order.status(), OrderStatus::Canceled);
    assert_eq!(events, expected_events);
    assert!(matches!(
        events[events.len() - 2],
        OrderEventAny::Initialized(_)
    ));
    assert_eq!(
        observed.borrow().as_slice(),
        [events[events.len() - 2].clone()]
    );
    assert!(risk_events.get_messages().is_empty());
    assert!(risk_commands.get_messages().is_empty());
    assert!(emulator.borrow().get_submit_order_commands().is_empty());
    assert!(
        emulator
            .borrow()
            .get_matching_core(&instrument.id())
            .unwrap()
            .get_orders()
            .is_empty()
    );
}

#[rstest]
fn test_release_gtd_stop_market_as_gtc_market_order(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.gtd");
    add_instrument_to_cache(&cache, &instrument);
    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(1))
        .time_in_force(TimeInForce::Gtd)
        .expire_time(UnixNanos::from(1_000_000_000_000))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let client_order_id = order.client_order_id();
    submit_to_emulator(&cache, &emulator, &instrument, &order);

    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5100.00", "5101.00"));

    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    assert_eq!(cached_order.order_type(), OrderType::Market);
    assert_eq!(cached_order.time_in_force(), TimeInForce::Gtc);
    assert_eq!(cached_order.status(), OrderStatus::Released);
    assert!(matches!(
        risk_commands.get_messages().as_slice(),
        [TradingCommand::SubmitOrder(command)] if command.client_order_id == client_order_id
    ));
}

#[rstest]
fn test_failed_limit_release_keeps_order_emulated(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.failed");
    add_instrument_to_cache(&cache, &instrument);
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("5100.00"))
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(10))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let client_order_id = order.client_order_id();
    submit_to_emulator(&cache, &emulator, &instrument, &order);

    // A zero quantity cannot form a limit order on release
    emulator
        .borrow_mut()
        .update_order(&mut order, Quantity::from(0));

    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5100.00", "5101.00"));

    let emulator = emulator.borrow();
    let cache = cache.borrow();
    assert_eq!(
        cache.order(&client_order_id).unwrap().status(),
        OrderStatus::Emulated
    );
    assert!(
        emulator
            .get_submit_order_commands()
            .contains_key(&client_order_id)
    );
    assert!(
        emulator
            .get_matching_core(&instrument.id())
            .unwrap()
            .order_exists(client_order_id)
    );
    assert!(risk_commands.get_messages().is_empty());
}

#[rstest]
#[case::below_display(3, 3)]
#[case::above_display(6, 5)]
fn test_limit_release_caps_display_qty_at_reduced_quantity(
    instrument: CryptoPerpetual,
    #[case] quantity: u64,
    #[case] expected_display_qty: u64,
) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.display_qty");
    add_instrument_to_cache(&cache, &instrument);
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("5100.00"))
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(10))
        .display_qty(Quantity::from(5))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let client_order_id = order.client_order_id();
    submit_to_emulator(&cache, &emulator, &instrument, &order);

    emulator
        .borrow_mut()
        .update_order(&mut order, Quantity::from(quantity));
    let emulated_display_qty = order.display_qty();
    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5100.00", "5101.00"));

    let commands = risk_commands.get_messages();

    let [TradingCommand::SubmitOrder(released)] = commands.as_slice() else {
        panic!("expected one released SubmitOrder, was {commands:?}");
    };

    let cache = cache.borrow();
    let released_order = cache.order(&client_order_id).unwrap();

    assert_eq!(emulated_display_qty, Some(Quantity::from(5)));
    assert_eq!(released.client_order_id, client_order_id);
    assert_eq!(released.order_init.order_type, OrderType::Limit);
    assert_eq!(released.order_init.quantity, Quantity::from(quantity));
    assert_eq!(
        released.order_init.display_qty,
        Some(Quantity::from(expected_display_qty))
    );
    assert_eq!(released_order.status(), OrderStatus::Released);
    assert_eq!(released_order.quantity(), Quantity::from(quantity));
    assert_eq!(
        released_order.display_qty(),
        Some(Quantity::from(expected_display_qty))
    );
}

#[rstest]
#[case(
    OrderType::StopMarket,
    OrderType::Market,
    TimeInForce::Gtc,
    TimeInForce::Gtc
)]
#[case(
    OrderType::StopMarket,
    OrderType::Market,
    TimeInForce::Gtd,
    TimeInForce::Gtc
)]
#[case(
    OrderType::StopLimit,
    OrderType::Limit,
    TimeInForce::Gtc,
    TimeInForce::Gtc
)]
#[case(
    OrderType::StopLimit,
    OrderType::Limit,
    TimeInForce::Gtd,
    TimeInForce::Gtd
)]
fn test_release_order_sends_transformed_command(
    instrument: CryptoPerpetual,
    #[case] order_type: OrderType,
    #[case] released_type: OrderType,
    #[case] time_in_force: TimeInForce,
    #[case] released_time_in_force: TimeInForce,
    #[values(false, true)] use_algorithm: bool,
) {
    let (clock, cache, emulator) = create_emulator();
    let release_time = UnixNanos::from(29);
    clock
        .borrow_mut()
        .as_any_mut()
        .downcast_mut::<VirtualClock>()
        .unwrap()
        .advance_time(release_time, true);
    let _risk_events = register_risk_event_handler("RiskEngine.process.release_command");
    let risk_commands = register_risk_command_handler("RiskEngine.queue_execute.release_command");
    let exec_algorithm_id = ExecAlgorithmId::from("ALG-RELEASE");
    let endpoint = Ustr::from("ALG-RELEASE.execute");
    let (handler, algo_commands) = get_any_saving_handler::<TradingCommand>(Some(endpoint));
    msgbus::register_any(endpoint.into(), handler);
    add_instrument_to_cache(&cache, &instrument);
    let trigger_instrument = btcusd_bybit();
    add_instrument_to_cache(&cache, &trigger_instrument);
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument.id())
        .trigger_instrument_id(trigger_instrument.id())
        .side(OrderSide::Buy)
        .price(Price::from("5099.00"))
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(3))
        .ts_init(UnixNanos::from(11))
        .time_in_force(time_in_force)
        .reduce_only(true)
        .quote_quantity(true)
        .tags(vec![Ustr::from("release-tag")])
        .emulation_trigger(TriggerType::BidAsk);

    if order_type == OrderType::StopLimit {
        builder.post_only(true).display_qty(Quantity::from(1));
    }

    if time_in_force == TimeInForce::Gtd {
        builder.expire_time(UnixNanos::from(1_000_000_000_000));
    }

    if use_algorithm {
        builder
            .exec_algorithm_id(exec_algorithm_id)
            .exec_algorithm_params(
                [(Ustr::from("release-algo-param"), Ustr::from("preserved"))].into(),
            )
            .exec_spawn_id(ClientOrderId::from("O-SPAWN-RELEASE"));
    }

    let mut order = builder.build();
    let client_order_id = order.client_order_id();
    let mut command = create_submit_order(&instrument, &order);
    command.client_id = Some(ClientId::from("EXECUTION-RELEASE"));
    command.position_id = Some(PositionId::from("P-RELEASE"));
    command.exec_algorithm_id = order.exec_algorithm_id();
    let params = Params::new([("release-param".to_string(), "preserved".into())].into());
    command.params = Some(params);
    command.ts_init = UnixNanos::from(123);
    command.correlation_id = Some(UUID4::new());
    command.causation_id = Some(UUID4::new());
    let original_command = command.clone();
    cache
        .borrow_mut()
        .add_order(order.clone(), command.position_id, command.client_id, false)
        .unwrap();

    emulator.borrow_mut().handle_submit_order(&command);
    emulator
        .borrow_mut()
        .update_order(&mut order, Quantity::from(2));
    emulator.borrow_mut().on_quote_tick(create_quote_tick(
        &trigger_instrument,
        "5100.00",
        "5101.00",
    ));

    let risk_commands = risk_commands.get_messages();
    let algo_commands = algo_commands.get_messages();
    let (commands, other_commands) = if use_algorithm {
        (&algo_commands, &risk_commands)
    } else {
        (&risk_commands, &algo_commands)
    };

    let [TradingCommand::SubmitOrder(released_command)] = commands.as_slice() else {
        panic!("expected one released SubmitOrder, was {commands:?}");
    };

    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let events = cached_order.events();
    let mut expected_command = original_command;
    let expected_init = &mut expected_command.order_init;
    expected_init.order_type = released_type;
    expected_init.quantity = Quantity::from(2);
    expected_init.time_in_force = released_time_in_force;
    expected_init.trigger_price = None;
    expected_init.trigger_type = None;
    expected_init.emulation_trigger = None;
    expected_init.event_id = released_command.order_init.event_id;
    expected_init.ts_event = release_time;
    expected_init.ts_init = release_time;

    if released_type == OrderType::Market {
        expected_init.price = None;
        expected_init.expire_time = None;
        expected_init.trigger_instrument_id = None;
    }

    assert_eq!(cached_order.status(), OrderStatus::Released);
    assert_eq!(
        events[events.len() - 2],
        &OrderEventAny::Initialized(released_command.order_init.clone()),
    );
    assert_eq!(released_command, &expected_command);
    assert_eq!(
        OrderInitialized::from(&*cached_order),
        expected_command.order_init
    );
    assert!(other_commands.is_empty());
}

#[rstest]
fn test_reentrant_command_from_event_handler_does_not_panic(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let client_order_id = order.client_order_id();
    let strategy_id = order.strategy_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());

    // A strategy-style subscriber issuing an emulator command synchronously
    // from within its own order-event handler.
    let cancel = CancelOrder::new(
        order.trader_id(),
        None,
        strategy_id,
        instrument.id(),
        client_order_id,
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
        None,
    );

    let handler = TypedHandler::from(move |event: &OrderEventAny| {
        if matches!(event, OrderEventAny::Emulated(_)) {
            msgbus::send_trading_command(
                MessagingSwitchboard::order_emulator_execute(),
                TradingCommand::CancelOrder(cancel.clone()),
            );
        }
    });

    msgbus::subscribe_order_events(format!("events.order.{strategy_id}").into(), handler, None);

    // Must not panic on the reentrant borrow; the command is deferred and drained
    msgbus::send_trading_command(
        MessagingSwitchboard::order_emulator_execute(),
        TradingCommand::SubmitOrder(command),
    );

    assert!(
        cache.borrow().order(&client_order_id).unwrap().is_closed(),
        "deferred cancel must be processed after the active call completes"
    );
}

#[rstest]
fn test_release_continues_after_transformed_order_persistence_fails(
    crypto_perpetual_ethusdt: CryptoPerpetual,
    #[values(OrderType::StopLimit, OrderType::StopMarket)] order_type: OrderType,
) {
    let (database, control) = FailNthAddOrderDatabase::create();
    let cache = Rc::new(RefCell::new(Cache::new(None, Some(Box::new(database)))));
    let instrument_id = crypto_perpetual_ethusdt.id();
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt))
        .unwrap();
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let emulator = Rc::new(RefCell::new(OrderEmulator::new(clock, cache.clone())));
    OrderEmulator::register_msgbus_handlers(&emulator);
    let (risk_command_handler, risk_commands) =
        get_typed_into_message_saving_handler::<TradingCommand>(None);
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        risk_command_handler,
    );
    let (risk_handler, risk_events) = get_typed_into_message_saving_handler::<OrderEventAny>(None);
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::risk_engine_process(),
        risk_handler,
    );
    let order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument_id)
        .side(OrderSide::Buy)
        .price(Price::from("5102.00"))
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(3))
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
    let client_order_id = order.client_order_id();
    let held_order = cache.borrow().order_owned(&client_order_id).unwrap();
    let (order_handler, order_events) = get_typed_message_saving_handler::<OrderEventAny>(None);
    let topic = format!("events.order.{}", order.strategy_id());
    msgbus::subscribe_order_events((&topic).into(), order_handler.clone(), None);
    risk_events.clear();
    control.set_fail_add_order_on(Some(1));

    emulator.borrow_mut().on_quote_tick(QuoteTick::new(
        instrument_id,
        Price::from("5099.00"),
        Price::from("5101.00"),
        Quantity::from(1),
        Quantity::from(1),
        0.into(),
        0.into(),
    ));
    msgbus::unsubscribe_order_events((&topic).into(), &order_handler);

    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let events = cached_order.events();
    let released = cached_order.last_event().clone();
    let commands = risk_commands.get_messages();

    let [TradingCommand::SubmitOrder(command)] = commands.as_slice() else {
        panic!("Expected one released SubmitOrder, was {commands:?}");
    };

    assert_eq!(cached_order.status(), OrderStatus::Released);
    assert_eq!(events.len(), held_order.events().len() + 2);
    assert_eq!(&events[..held_order.events().len()], held_order.events());
    assert!(matches!(
        events[events.len() - 2],
        OrderEventAny::Initialized(_)
    ));
    assert_eq!(
        order_events.get_messages().as_slice(),
        &[
            OrderEventAny::Initialized(command.order_init.clone()),
            released.clone(),
        ]
    );
    assert_eq!(risk_events.get_messages(), [released]);
    assert_eq!(command.client_order_id, client_order_id);
    assert_eq!(command.order_init, OrderInitialized::from(&*cached_order));
    assert!(emulator.borrow().get_submit_order_commands().is_empty());
    assert!(
        emulator
            .borrow()
            .get_matching_core(&instrument_id)
            .unwrap()
            .get_orders()
            .is_empty()
    );
}
