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
fn test_cancel_order_removes_from_matching_core(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);

    emulator.borrow_mut().cancel_order(&order);

    let core = emulator
        .borrow()
        .get_matching_core(&instrument.id())
        .unwrap();
    assert!(core.get_orders().is_empty());
}

#[rstest]
fn test_cancel_order_removes_cached_command(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let client_order_id = order.client_order_id();
    let command = create_submit_order(&instrument, &order);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);

    emulator.borrow_mut().cancel_order(&order);

    let commands = emulator.borrow().get_submit_order_commands();
    assert!(!commands.contains_key(&client_order_id));
}

#[rstest]
fn test_cancel_order_after_release_forwards_to_execution_engine(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    let _risk_events = register_risk_event_handler("RiskEngine.process.released_cancel");
    let _risk_commands = register_risk_command_handler("RiskEngine.queue_execute.released_cancel");
    let (exec_handler, exec_commands) = get_typed_into_message_saving_handler::<TradingCommand>(
        Some(Ustr::from("ExecutionEngine.queue_execute.released_cancel")),
    );
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::exec_engine_queue_execute(),
        exec_handler,
    );
    add_instrument_to_cache(&cache, &instrument);
    let order = create_stop_market_order(&instrument, TriggerType::BidAsk);
    let client_order_id = order.client_order_id();
    let strategy_id = order.strategy_id();
    let instrument_id = order.instrument_id();
    submit_to_emulator(&cache, &emulator, &instrument, &order);
    emulator
        .borrow_mut()
        .on_quote_tick(create_quote_tick(&instrument, "5099.00", "5101.00"));
    let released_order = cache.borrow().order_owned(&client_order_id).unwrap();
    assert_eq!(released_order.status(), OrderStatus::Released);

    let account_id = AccountId::from("ACCOUNT-001");
    let submitted = TestOrderEventStubs::submitted(&released_order, account_id);
    cache.borrow_mut().update_order(&submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(
        &released_order,
        account_id,
        VenueOrderId::from("V-RELEASED"),
    );
    cache.borrow_mut().update_order(&accepted).unwrap();
    let accepted_order = cache.borrow().order_owned(&client_order_id).unwrap();
    assert_eq!(accepted_order.status(), OrderStatus::Accepted);

    let cancel = CancelOrder::new(
        accepted_order.trader_id(),
        None,
        strategy_id,
        instrument_id,
        client_order_id,
        accepted_order.venue_order_id(),
        UUID4::new(),
        UnixNanos::from(31),
        None,
        None,
        None,
    );

    let (order_handler, order_events) = subscribe_order_topic(strategy_id);
    let (cancel_handler, cancel_events) = subscribe_order_cancel_topic(instrument_id);

    emulator.borrow_mut().handle_cancel_order(cancel.clone());
    msgbus::unsubscribe_order_events(get_event_order_topic(strategy_id).into(), &order_handler);
    msgbus::unsubscribe_order_events(
        get_order_canceled_topic(instrument_id).into(),
        &cancel_handler,
    );
    let cached_order = cache.borrow().order_owned(&client_order_id).unwrap();
    let exec_commands = exec_commands.get_messages();

    assert_eq!(cached_order.status(), OrderStatus::Accepted);
    assert_eq!(
        exec_commands,
        [TradingCommand::CancelOrder(cancel)],
        "forwarded commands"
    );
    assert!(order_events.borrow().is_empty());
    assert!(cancel_events.borrow().is_empty());
}

#[rstest]
fn test_cancel_emulated_oco_leg_cancels_sibling(instrument: CryptoPerpetual) {
    let (_clock, cache, emulator) = create_emulator();
    add_instrument_to_cache(&cache, &instrument);
    let client_order_id_a = ClientOrderId::from("O-OCO-A");
    let client_order_id_b = ClientOrderId::from("O-OCO-B");
    let order_a = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .client_order_id(client_order_id_a)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("4900.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![client_order_id_b])
        .build();
    let order_b = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .strategy_id(StrategyId::from("STRATEGY-001"))
        .client_order_id(client_order_id_b)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("4950.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![client_order_id_a])
        .build();
    cache
        .borrow_mut()
        .add_order(order_a.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order_b.clone(), None, None, false)
        .unwrap();

    for order in [&order_a, &order_b] {
        let command = create_submit_order(&instrument, order);
        emulator
            .borrow_mut()
            .cache_submit_order_command(command.clone());
        emulator.borrow_mut().handle_submit_order(&command);
    }

    assert_eq!(
        cache.borrow().order(&client_order_id_a).unwrap().status(),
        OrderStatus::Emulated
    );
    assert_eq!(
        cache.borrow().order(&client_order_id_b).unwrap().status(),
        OrderStatus::Emulated
    );

    let cancel = CancelOrder::new(
        order_a.trader_id(),
        None,
        order_a.strategy_id(),
        instrument.id(),
        client_order_id_a,
        None,
        UUID4::new(),
        0.into(),
        None,
        None,
        None,
    );

    msgbus::send_trading_command(
        MessagingSwitchboard::order_emulator_execute(),
        TradingCommand::CancelOrder(cancel),
    );

    let cache = cache.borrow();
    assert_eq!(
        cache.order(&client_order_id_a).unwrap().status(),
        OrderStatus::Canceled
    );
    assert_eq!(
        cache.order(&client_order_id_b).unwrap().status(),
        OrderStatus::Canceled,
        "OCO sibling must be canceled through the deferred self-published event"
    );
}
