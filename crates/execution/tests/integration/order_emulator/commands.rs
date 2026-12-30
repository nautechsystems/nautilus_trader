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
use nautilus_execution::engine::ExecutionEngine;

use super::*;

#[rstest]
#[case::modify(false)]
#[case::cancel(true)]
fn test_command_refusal_preserves_closed_or_absent_order(
    #[case] cancel: bool,
    #[values(false, true)] cached: bool,
    instrument: CryptoPerpetual,
) {
    let (_clock, cache, emulator) = create_emulator();
    let mut order = create_stop_market_order(&instrument, TriggerType::BidAsk);

    if cached {
        let event = TestOrderEventStubs::canceled(
            &order,
            AccountId::from("SIM-001"),
            Some(VenueOrderId::from("V-CLOSED")),
        );
        order.apply(event).unwrap();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let (handler, events) = subscribe_order_topic(order.strategy_id());
    let cause = UUID4::new();

    if cancel {
        emulator.borrow_mut().handle_cancel_order(CancelOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.venue_order_id(),
            cause,
            UnixNanos::from(17),
            None,
            None,
            None,
        ));
    } else {
        emulator
            .borrow_mut()
            .execute(TradingCommand::ModifyOrder(ModifyOrder::new(
                order.trader_id(),
                None,
                order.strategy_id(),
                order.instrument_id(),
                order.client_order_id(),
                order.venue_order_id(),
                Some(Quantity::from(2)),
                None,
                None,
                cause,
                UnixNanos::from(17),
                None,
                None,
                None,
            )));
    }

    msgbus::unsubscribe_order_events(
        format!("events.order.{}", order.strategy_id()).into(),
        &handler,
    );
    let events = events.borrow();
    assert_eq!(events.len(), 1);

    let (actual_cause, reason) = match &events[0] {
        OrderEventAny::ModifyDenied(event) if !cancel => {
            (event.causation_id, event.reason.as_str())
        }
        OrderEventAny::CancelDenied(event) if cancel => (event.causation_id, event.reason.as_str()),
        event => panic!("unexpected command outcome {event:?}"),
    };

    assert_eq!(actual_cause, Some(cause));
    assert_eq!(
        reason,
        if cached {
            "Order already closed"
        } else {
            "Order not found in cache"
        }
    );
    assert_eq!(events[0].trader_id(), order.trader_id());
    assert_eq!(events[0].strategy_id(), order.strategy_id());
    assert_eq!(events[0].instrument_id(), order.instrument_id());
    assert_eq!(events[0].client_order_id(), order.client_order_id());
    assert_eq!(events[0].venue_order_id(), order.venue_order_id());
    assert_eq!(events[0].account_id(), order.account_id());

    if cached {
        let cache = cache.borrow();
        let actual = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(actual.status(), order.status());
        assert_eq!(actual.quantity(), order.quantity());
        assert_eq!(actual.filled_qty(), order.filled_qty());
        assert_eq!(actual.price(), order.price());
        assert_eq!(actual.trigger_price(), order.trigger_price());
        assert_eq!(actual.ts_closed(), order.ts_closed());
    } else {
        assert!(!cache.borrow().order_exists(&order.client_order_id()));
    }
}

#[rstest]
fn test_registered_execute_endpoint_routes_submit_order(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_events = register_risk_event_handler("RiskEngine.process.endpoint_emulated");
    let data_commands = register_data_command_handler("DataEngine.queue_execute.endpoint");
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let client_order_id = order.client_order_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());

    msgbus::send_trading_command(
        MessagingSwitchboard::order_emulator_execute(),
        TradingCommand::SubmitOrder(command),
    );
    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let risk_events = risk_events.get_messages();
    let data_commands = data_commands.get_messages();

    assert_eq!(cached_order.status(), OrderStatus::Emulated);
    assert_eq!(risk_events.len(), 1);
    assert!(matches!(risk_events[0], OrderEventAny::Emulated(_)));
    assert_eq!(data_commands.len(), 1);
    assert!(matches!(
        &data_commands[0],
        DataCommand::Subscribe(SubscribeCommand::Quotes(command))
            if command.instrument_ids == [instrument.id()]
    ));
}

#[rstest]
fn test_cancel_all_orders_filters_emulated_orders_by_client(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let _risk_events = register_risk_event_handler("RiskEngine.process.cancel_all_client");
    let portfolio_events =
        register_portfolio_event_handler("Portfolio.update_order.cancel_all_client");
    let _data_commands = register_data_command_handler("DataEngine.queue_execute.cancel_all");
    add_instrument_to_cache(&cache, &instrument);

    let selected_client = ClientId::from("CLIENT-001");
    let other_client = ClientId::from("CLIENT-002");

    let make_order = |client_order_id| {
        OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(TriggerType::BidAsk)
            .build()
    };

    let selected_order = make_order(ClientOrderId::from("O-EMULATED-SELECTED"));
    let other_order = make_order(ClientOrderId::from("O-EMULATED-OTHER"));
    let unclaimed_order = make_order(ClientOrderId::from("O-EMULATED-UNCLAIMED"));
    let synthetic_formula = format!("{} * 1.0", instrument.id());
    let synthetic = SyntheticInstrument::builder()
        .symbol(Symbol::from("ETH-INDEX"))
        .price_precision(instrument.price_precision())
        .components(vec![instrument.id()])
        .formula(&synthetic_formula)
        .ts_event(0.into())
        .ts_init(0.into())
        .build()
        .unwrap();
    let trigger_instrument_id = synthetic.id;
    let cross_trigger_order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-EMULATED-CROSS-TRIGGER"))
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .trigger_instrument_id(trigger_instrument_id)
        .build();
    let mut selected_submit = create_submit_order(&instrument, &selected_order);
    selected_submit.client_id = Some(selected_client);
    let mut other_submit = create_submit_order(&instrument, &other_order);
    other_submit.client_id = Some(other_client);
    let unclaimed_submit = create_submit_order(&instrument, &unclaimed_order);
    let mut cross_trigger_submit = create_submit_order(&instrument, &cross_trigger_order);
    cross_trigger_submit.client_id = Some(selected_client);

    {
        let mut cache = cache.borrow_mut();
        cache.add_synthetic(synthetic).unwrap();
        cache
            .add_order(selected_order.clone(), None, Some(selected_client), false)
            .unwrap();
        cache
            .add_order(other_order.clone(), None, Some(other_client), false)
            .unwrap();
        cache
            .add_order(unclaimed_order.clone(), None, None, false)
            .unwrap();
        cache
            .add_order(
                cross_trigger_order.clone(),
                None,
                Some(selected_client),
                false,
            )
            .unwrap();
    }

    emulator.borrow_mut().handle_submit_order(&selected_submit);
    emulator.borrow_mut().handle_submit_order(&other_submit);
    emulator.borrow_mut().handle_submit_order(&unclaimed_submit);
    emulator
        .borrow_mut()
        .handle_submit_order(&cross_trigger_submit);

    emulator
        .borrow_mut()
        .execute(TradingCommand::CancelAllOrders(CancelAllOrders::new(
            TraderId::from("TRADER-001"),
            Some(selected_client),
            StrategyId::from("CALLER-001"),
            trigger_instrument_id,
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        )));

    assert_eq!(
        cache
            .borrow()
            .order(&cross_trigger_order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Emulated
    );

    emulator
        .borrow_mut()
        .execute(TradingCommand::CancelAllOrders(CancelAllOrders::new(
            TraderId::from("TRADER-001"),
            Some(selected_client),
            StrategyId::from("CALLER-001"),
            instrument.id(),
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        )));

    let cache = cache.borrow();
    assert_eq!(
        cache
            .order(&selected_order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Canceled
    );
    assert_eq!(
        cache
            .order(&other_order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Emulated
    );
    assert_eq!(
        cache
            .order(&unclaimed_order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Emulated
    );
    assert_eq!(
        cache
            .order(&cross_trigger_order.client_order_id())
            .unwrap()
            .status(),
        OrderStatus::Canceled
    );
    let portfolio_events = portfolio_events.get_messages();
    assert_eq!(portfolio_events.len(), 2);

    let canceled_ids: AHashSet<_> = portfolio_events
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Canceled(event) => Some(event.client_order_id),
            _ => None,
        })
        .collect();

    assert_eq!(
        canceled_ids,
        AHashSet::from_iter([
            selected_order.client_order_id(),
            cross_trigger_order.client_order_id(),
        ])
    );
}

#[rstest]
fn test_submit_order_list_handles_reentrant_order_events(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let data_commands = register_data_command_handler("DataEngine.queue_execute.list");
    add_instrument_to_cache(&cache, &instrument);
    let order_list_id = OrderListId::from("OL-EMULATOR-001");
    let first_order = create_list_stop_market_order(&instrument, "O-LIST-001", order_list_id);
    let second_order = create_list_stop_market_order(&instrument, "O-LIST-002", order_list_id);
    let orders = vec![first_order.clone(), second_order.clone()];
    let order_list = OrderList::from_orders(&orders, 0.into());
    let order_inits = orders
        .iter()
        .map(|order| order.init_event().clone())
        .collect();
    cache
        .borrow_mut()
        .add_order(first_order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(second_order.clone(), None, None, false)
        .unwrap();

    let command = SubmitOrderList::new(
        TraderId::from("TRADER-001"),
        None,
        StrategyId::from("STRATEGY-001"),
        order_list,
        order_inits,
        None,
        None,
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
    );

    emulator
        .borrow_mut()
        .execute(TradingCommand::SubmitOrderList(command));

    let commands = data_commands.get_messages();
    let cache = cache.borrow();
    let first_status = cache
        .order(&first_order.client_order_id())
        .unwrap()
        .status();
    let second_status = cache
        .order(&second_order.client_order_id())
        .unwrap()
        .status();
    drop(cache);
    let emulator = emulator.borrow();

    assert_eq!(first_status, OrderStatus::Emulated);
    assert_eq!(second_status, OrderStatus::Emulated);
    assert!(emulator.get_matching_core(&instrument.id()).is_some());
    assert_eq!(emulator.subscribed_quotes(), vec![instrument.id()]);
    assert!(commands.iter().any(|command| matches!(
        command,
        DataCommand::Subscribe(SubscribeCommand::Quotes(command))
            if command.instrument_ids == [instrument.id()]
    )));
}

#[rstest]
fn test_submit_order_caches_command(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let client_order_id = order.client_order_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);

    let commands = emulator.borrow().get_submit_order_commands();
    assert!(commands.contains_key(&client_order_id));
}

#[rstest]
fn test_handle_submit_order_applies_emulated_event_to_cache(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_events = register_risk_event_handler("RiskEngine.process.emulated");
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let client_order_id = order.client_order_id();
    let strategy_id = order.strategy_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    let (order_handler, order_events) = subscribe_order_topic(strategy_id);

    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);
    msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &order_handler);
    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let risk_events = risk_events.get_messages();
    let order_events = order_events.borrow();

    assert_eq!(cached_order.status(), OrderStatus::Emulated);
    assert_eq!(cached_order.event_count(), 2);
    assert_eq!(risk_events.len(), 1);
    assert!(matches!(risk_events[0], OrderEventAny::Emulated(_)));
    assert_eq!(order_events.len(), 1);
    assert!(matches!(order_events[0], OrderEventAny::Emulated(_)));
}

#[rstest]
fn test_submit_order_unsupported_emulation_trigger_cancels_order(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let portfolio_events =
        register_portfolio_event_handler("Portfolio.update_order.unsupported_trigger");
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::LastOrBidAsk);
    let client_order_id = order.client_order_id();
    let strategy_id = order.strategy_id();
    let instrument_id = order.instrument_id();
    let command = create_submit_order(&instrument, &order);
    let (order_handler, order_events) = subscribe_order_topic(strategy_id);
    let (cancel_handler, cancel_events) = subscribe_order_cancel_topic(instrument_id);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();
    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());

    emulator.borrow_mut().handle_submit_order(&command);
    msgbus::unsubscribe_order_events(get_event_order_topic(strategy_id).into(), &order_handler);
    msgbus::unsubscribe_order_events(
        get_order_canceled_topic(instrument_id).into(),
        &cancel_handler,
    );
    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let emulator = emulator.borrow();
    let portfolio_events = portfolio_events.get_messages();
    let order_events = order_events.borrow();
    let cancel_events = cancel_events.borrow();

    assert_eq!(cached_order.status(), OrderStatus::Canceled);
    assert!(matches!(
        cached_order.last_event(),
        OrderEventAny::Canceled(event) if event.client_order_id == client_order_id
    ));
    assert!(
        !emulator
            .get_submit_order_commands()
            .contains_key(&client_order_id)
    );
    assert!(emulator.get_matching_core(&instrument_id).is_none());
    assert!(emulator.subscribed_quotes().is_empty());
    assert!(emulator.subscribed_trades().is_empty());
    assert_eq!(
        portfolio_events.as_slice(),
        std::slice::from_ref(cached_order.last_event())
    );
    assert_eq!(
        order_events.as_slice(),
        std::slice::from_ref(cached_order.last_event())
    );
    assert_eq!(
        cancel_events.as_slice(),
        std::slice::from_ref(cached_order.last_event())
    );
}

#[rstest]
fn test_submit_order_missing_trigger_instrument_cancels_order(
    instrument: CryptoPerpetual,
    #[values(false, true)] synthetic: bool,
) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);

    let trigger_instrument_id = if synthetic {
        InstrumentId::from("BTC-ETH-INDEX.SYNTH")
    } else {
        InstrumentId::from("BTCUSDT-PERP.BINANCE")
    };

    let order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .trigger_instrument_id(trigger_instrument_id)
        .build();
    let client_order_id = order.client_order_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order, None, None, false)
        .unwrap();

    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);

    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let emulator = emulator.borrow();
    let commands = emulator.get_submit_order_commands();

    assert_eq!(cached_order.status(), OrderStatus::Canceled);
    assert!(emulator.get_matching_core(&trigger_instrument_id).is_none());
    assert!(emulator.subscribed_quotes().is_empty());
    assert!(emulator.subscribed_trades().is_empty());
    assert!(!commands.contains_key(&client_order_id));
}

#[rstest]
fn test_modify_order_reindexes_matching_state(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let client_order_id = order.client_order_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    emulator.borrow_mut().handle_submit_order(&command);
    let exec_events =
        register_exec_event_handler(cache.clone(), "ExecEngine.process.modify_reindex");
    let portfolio_events = register_portfolio_event_handler("Portfolio.modify_reindex");
    let new_trigger = Price::from("5200.00");

    let modify = ModifyOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        None,
        None,
        None,
        Some(new_trigger),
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
    let cached_order = cache.order(&client_order_id).unwrap();
    let emulator = emulator.borrow();
    let matching_core = emulator.get_matching_core(&instrument.id()).unwrap();
    let match_info = matching_core.get_order(client_order_id).unwrap();
    let portfolio_events = portfolio_events.get_messages();
    assert_eq!(cached_order.trigger_price(), Some(new_trigger));
    assert_eq!(match_info.trigger_price, Some(new_trigger));
    assert_eq!(matching_core.get_orders().len(), 1);
    assert!(exec_events.get_messages().is_empty());
    assert_eq!(portfolio_events.len(), 1);
    assert!(matches!(
        &portfolio_events[0],
        OrderEventAny::Updated(event) if event.client_order_id == client_order_id
    ));
}

#[rstest]
fn test_update_order_applies_updated_event_to_cache(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let risk_events = register_risk_event_handler("RiskEngine.process.updated");
    let mut order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let client_order_id = order.client_order_id();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    emulator
        .borrow_mut()
        .update_order(&mut order, Quantity::from(2));
    let cache = cache.borrow();
    let cached_order = cache.order(&client_order_id).unwrap();
    let risk_events = risk_events.get_messages();

    assert_eq!(order.quantity(), Quantity::from(2));
    assert_eq!(cached_order.quantity(), Quantity::from(2));
    assert_eq!(cached_order.status(), OrderStatus::Initialized);
    assert_eq!(risk_events.len(), 1);
    assert!(matches!(risk_events[0], OrderEventAny::Updated(_)));
}

fn create_list_stop_market_order(
    instrument: &CryptoPerpetual,
    client_order_id: &str,
    order_list_id: OrderListId,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from(client_order_id))
        .order_list_id(order_list_id)
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .build()
}

#[rstest]
fn test_ouo_resizes_emulated_sibling_on_successive_fills(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt);
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let emulator = Rc::new(RefCell::new(OrderEmulator::new(clock, cache.clone())));
    OrderEmulator::register_msgbus_handlers(&emulator);
    let stop_id = ClientOrderId::from("O-STOP");
    let leg_id = ClientOrderId::from("O-LEG");
    let stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(stop_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .trigger_price(Price::from("4900.00"))
        .emulation_trigger(TriggerType::BidAsk)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![leg_id])
        .build();
    let leg = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(leg_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("5000.00"))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![stop_id])
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(stop.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(leg.clone(), None, None, false)
        .unwrap();
    msgbus::send_trading_command(
        MessagingSwitchboard::order_emulator_execute(),
        submit_command(&stop),
    );

    let account_id = AccountId::from("BINANCE-001");
    let accepted = TestOrderEventStubs::accepted(&leg, account_id, VenueOrderId::from("V-LEG"));
    cache.borrow_mut().update_order(&accepted).unwrap();

    for (trade, size, expected) in [("T-1", "0.100", "0.900"), ("T-2", "0.200", "0.700")] {
        let filled = OrderFilledTestBuilder::new(&leg, &instrument)
            .trade_id(TradeId::from(trade))
            .account_id(account_id)
            .last_qty(Quantity::from(size))
            .without_position_id()
            .build();
        cache.borrow_mut().update_order(&filled).unwrap();
        emulator.borrow_mut().on_event(&filled);

        let cache = cache.borrow();
        let stop = cache.order(&stop_id).unwrap();
        assert_eq!(stop.status(), OrderStatus::Emulated);
        assert_eq!(stop.quantity(), Quantity::from(expected));
        assert_eq!(stop.leaves_qty(), Quantity::from(expected));
    }
}

#[rstest]
fn test_modify_emulated_order_from_order_event_handler(crypto_perpetual_ethusdt: CryptoPerpetual) {
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::default()));
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(
            crypto_perpetual_ethusdt.clone(),
        ))
        .unwrap();

    let exec_engine = Rc::new(RefCell::new(ExecutionEngine::new(
        clock.clone(),
        cache.clone(),
        None,
    )));

    ExecutionEngine::register_msgbus_handlers(&exec_engine);
    let emulator = Rc::new(RefCell::new(OrderEmulator::new(clock, cache.clone())));
    OrderEmulator::register_msgbus_handlers(&emulator);

    let instrument_id = crypto_perpetual_ethusdt.id();
    let stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-STOP"))
        .side(OrderSide::Sell)
        .trigger_price(Price::from("4900.00"))
        .quantity(Quantity::from("1.000"))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    let entry = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument_id)
        .client_order_id(ClientOrderId::from("O-ENTRY"))
        .side(OrderSide::Buy)
        .price(Price::from("5000.00"))
        .quantity(Quantity::from("1.000"))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(stop.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(entry.clone(), None, None, false)
        .unwrap();
    msgbus::send_trading_command(
        MessagingSwitchboard::order_emulator_execute(),
        submit_command(&stop),
    );

    // A strategy that tightens its emulated stop when the entry is accepted
    let stop_id = stop.client_order_id();
    let entry_id = entry.client_order_id();

    let handler = TypedHandler::from(move |event: &OrderEventAny| {
        if let OrderEventAny::Accepted(accepted) = event
            && accepted.client_order_id == entry_id
        {
            let modify = ModifyOrder::new(
                accepted.trader_id,
                None,
                accepted.strategy_id,
                instrument_id,
                stop_id,
                None,
                None,
                None,
                Some(Price::from("4950.00")),
                UUID4::new(),
                0.into(),
                None,
                None, // correlation_id
                None, // causation_id
            );

            msgbus::send_trading_command(
                MessagingSwitchboard::order_emulator_execute(),
                TradingCommand::ModifyOrder(modify),
            );
        }
    });

    msgbus::subscribe_order_events(
        format!("events.order.{}", entry.strategy_id()).into(),
        handler,
        None,
    );

    let accepted = TestOrderEventStubs::accepted(
        &entry,
        AccountId::from("ACCOUNT-001"),
        VenueOrderId::from("V-1"),
    );
    msgbus::send_order_event(MessagingSwitchboard::exec_engine_process(), accepted);

    let cache = cache.borrow();
    assert_eq!(
        cache.order(&entry_id).unwrap().status(),
        OrderStatus::Accepted
    );
    assert_eq!(
        cache.order(&stop_id).unwrap().trigger_price(),
        Some(Price::from("4950.00"))
    );
}
