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

use std::{cell::RefCell, rc::Rc};

use nautilus_common::{
    cache::Cache,
    clock::{Clock, VirtualClock},
    messages::execution::SubmitOrder,
};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::order_manager::{OrderManagerAction, manager::OrderManager};
use nautilus_model::{
    enums::{ContingencyType, OmsType, OrderSide, OrderStatus, OrderType, TriggerType},
    events::{
        OrderEventAny, OrderModifyRejected,
        order::spec::{
            OrderAcceptedSpec, OrderCancelRejectedSpec, OrderCanceledSpec, OrderDeniedSpec,
            OrderEmulatedSpec, OrderExpiredSpec, OrderModifyDeniedSpec, OrderModifyRejectedSpec,
            OrderPendingCancelSpec, OrderPendingUpdateSpec, OrderRejectedSpec, OrderReleasedSpec,
            OrderSubmittedSpec, OrderUpdatedSpec,
        },
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, PositionId, StrategyId,
        TradeId, TraderId, VenueOrderId,
    },
    instruments::{
        Instrument, InstrumentAny,
        stubs::{audusd_sim, crypto_perpetual_ethusdt, currency_pair_btcusdt, futures_spread_es},
    },
    orders::{
        Order, OrderAny, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    position::Position,
    types::{Money, Price, Quantity},
};
use rstest::rstest;

#[rstest]
#[case(false)]
#[case(true)]
fn test_modify_denial_releases_only_completed_oto_target(#[case] another_pending: bool) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(InstrumentId::from("AUD/USD.SIM"))
        .quantity(Quantity::from(10))
        .price(Price::from("1.00000"))
        .submit(true)
        .build();
    order
        .apply(OrderEventAny::Accepted(
            OrderAcceptedSpec::builder().build(),
        ))
        .unwrap();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    let quantity = Quantity::from(15);
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(order.instrument_id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .quantity(quantity)
        .price(Price::from("1.00000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![order.client_order_id()])
        .submit(true)
        .build();
    let initial = manager.handle_contingencies_update(&parent);
    assert!(matches!(
        initial.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order: resized, quantity: target }]
            if resized == &order && *target == quantity
    ));

    if another_pending {
        let mut pending = OrderPendingUpdateSpec::builder()
            .client_order_id(order.client_order_id())
            .build();
        pending.causation_id = Some(UUID4::new());
        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingUpdate(pending))
            .unwrap();
    }

    let event = OrderEventAny::ModifyDenied(
        OrderModifyDeniedSpec::builder()
            .client_order_id(order.client_order_id())
            .causation_id(UUID4::new())
            .build(),
    );
    cache.borrow_mut().update_order(&event).unwrap();
    assert!(manager.handle_event(&event).is_empty());
    let retried = manager.handle_contingencies_update(&parent);

    if another_pending {
        assert!(retried.is_empty());
    } else {
        assert!(
            matches!(retried.as_slice(), [OrderManagerAction::ModifyLocalQuantity { order: retried, quantity: target }] if retried.client_order_id() == order.client_order_id() && *target == quantity)
        );
    }
}

#[rstest]
#[case(None)]
#[case(Some(ContingencyType::Oto))]
#[case(Some(ContingencyType::Oco))]
#[case(Some(ContingencyType::Ouo))]
fn test_denied_release_clears_submit_command_and_manages_contingencies(
    #[case] contingency: Option<ContingencyType>,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let mut builder = OrderTestBuilder::new(OrderType::Market);
    builder
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .linked_order_ids(vec![ClientOrderId::from("O-SIBLING")]);

    if let Some(contingency) = contingency {
        builder.contingency_type(contingency);
    }

    let order = builder.build();
    let sibling = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(order.instrument_id())
        .client_order_id(ClientOrderId::from("O-SIBLING"))
        .side(OrderSide::Sell)
        .trigger_price(Price::from("0.99900"))
        .quantity(Quantity::from(100_000))
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::Released(
            OrderReleasedSpec::builder()
                .client_order_id(order.client_order_id())
                .build(),
        ))
        .unwrap();
    let denied = OrderEventAny::Denied(
        OrderDeniedSpec::builder()
            .client_order_id(order.client_order_id())
            .reason("TRADING_HALTED".into())
            .build(),
    );
    cache.borrow_mut().update_order(&denied).unwrap();
    manager.cache_submit_order_command(make_submit_command(&order));

    let actions = manager.handle_event(&denied);

    assert!(manager.get_submit_order_commands().is_empty());

    if contingency.is_some() {
        assert!(
            matches!(actions.as_slice(), [OrderManagerAction::CancelLocal(order)] if order == &sibling)
        );
    } else {
        assert!(actions.is_empty());
    }
}

#[rstest]
fn test_actionable_events_for_missing_orders_are_noops() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache, false);
    let trader_id = TraderId::from("TRADER-001");
    let strategy_id = StrategyId::from("STRATEGY-001");
    let instrument_id = InstrumentId::from("BTC-USDT.OKX");
    let client_order_id = ClientOrderId::from("O-MISSING");
    let account_id = AccountId::from("ACCOUNT-001");
    let events = [
        OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .account_id(account_id)
                .reason("test rejection".into())
                .build(),
        ),
        OrderEventAny::Canceled(
            OrderCanceledSpec::builder()
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .account_id(account_id)
                .build(),
        ),
        OrderEventAny::Expired(
            OrderExpiredSpec::builder()
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .account_id(account_id)
                .build(),
        ),
        OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .trader_id(trader_id)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .quantity(Quantity::from(100_000))
                .venue_order_id(VenueOrderId::from("V-MISSING"))
                .account_id(account_id)
                .build(),
        ),
    ];

    for event in events {
        assert!(manager.handle_event(&event).is_empty());
    }
}

fn create_test_components() -> (Rc<RefCell<dyn Clock>>, Rc<RefCell<Cache>>) {
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::new(None, None)));
    (clock, cache)
}

fn create_test_stop_order() -> OrderAny {
    let instrument = audusd_sim();
    OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1.00050"))
        .quantity(Quantity::from(100_000))
        .emulation_trigger(TriggerType::BidAsk)
        .build()
}

// Creates a `SubmitOrder` command suitable for seeding `submit_order_commands`
// so that whether `cancel_order` removed the entry can be observed.

fn make_submit_command(order: &OrderAny) -> SubmitOrder {
    SubmitOrder::new(
        order.trader_id(),
        None,
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        UnixNanos::default(),
        None, // correlation_id
        None, // causation_id
    )
}

#[rstest]
fn test_create_new_submit_order_returns_emulator_submit_action() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache, true);
    let order = create_test_stop_order();

    let actions = manager
        .create_new_submit_order(&order, None, None, None, None)
        .unwrap();

    assert_eq!(actions.len(), 2);
    assert!(matches!(
        &actions[0],
        OrderManagerAction::PublishInitialized(OrderEventAny::Initialized(event))
            if event.client_order_id == order.client_order_id()
    ));
    assert!(matches!(
        &actions[1],
        OrderManagerAction::SubmitToEmulator(command)
            if command.client_order_id == order.client_order_id()
    ));
    assert!(
        manager
            .get_submit_order_commands()
            .contains_key(&order.client_order_id())
    );
}

#[rstest]
fn test_create_new_submit_order_preserves_command_context_and_cache_indexes() {
    let (clock, cache) = create_test_components();
    let manager_clock = clock.clone();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let position_id = PositionId::from("P-SUBMIT-CONTEXT");
    let client_id = ClientId::from("CLIENT-SUBMIT-CONTEXT");
    let correlation_id = UUID4::new();

    let actions = manager
        .create_new_submit_order(
            &order,
            Some(position_id),
            Some(client_id),
            Some(correlation_id),
            None,
        )
        .unwrap();

    assert_eq!(actions.len(), 2);
    assert!(matches!(
        &actions[0],
        OrderManagerAction::PublishInitialized(OrderEventAny::Initialized(event))
            if event == order.init_event()
    ));

    let command = match &actions[1] {
        OrderManagerAction::SubmitToRisk(command) => command,
        other => panic!("expected risk submit action, was {other:?}"),
    };

    let order_init = order.init_event().clone();
    let ts_init = manager_clock.borrow().timestamp_ns();

    let expected = SubmitOrder::new(
        order.trader_id(),
        Some(client_id),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order_init,
        order.exec_algorithm_id(),
        Some(position_id),
        None,
        command.command_id,
        ts_init,
        Some(correlation_id),
        None,
    );

    assert_eq!(command, &expected);
    assert_eq!(
        manager
            .get_submit_order_commands()
            .get(&order.client_order_id()),
        Some(command)
    );
    let cache = cache.borrow();
    assert_eq!(
        cache.position_id(&order.client_order_id()),
        Some(&position_id)
    );
    assert_eq!(cache.client_id(&order.client_order_id()), Some(&client_id));
}

#[rstest]
fn test_reset_clears_submit_commands_and_oto_targets() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let child = create_test_stop_order();
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(child.instrument_id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(40_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child.client_order_id()])
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    manager.cache_submit_order_command(make_submit_command(&child));
    let initial = manager.handle_contingencies_update(&parent);
    assert!(matches!(
        initial.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order == &child && *quantity == Quantity::from(40_000)
    ));
    assert!(manager.handle_contingencies_update(&parent).is_empty());

    manager.reset();
    let retried = manager.handle_contingencies_update(&parent);

    assert!(manager.get_submit_order_commands().is_empty());
    assert!(matches!(
        retried.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order == &child && *quantity == Quantity::from(40_000)
    ));
}

#[rstest]
fn test_create_new_submit_order_returns_risk_submit_action() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache, true);
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();

    let actions = manager
        .create_new_submit_order(&order, None, None, None, None)
        .unwrap();

    assert_eq!(actions.len(), 2);
    assert!(matches!(
        &actions[0],
        OrderManagerAction::PublishInitialized(OrderEventAny::Initialized(event))
            if event.client_order_id == order.client_order_id()
    ));
    assert!(matches!(
        &actions[1],
        OrderManagerAction::SubmitToRisk(command)
            if command.client_order_id == order.client_order_id()
    ));
}

#[rstest]
fn test_create_new_submit_order_returns_risk_action_for_none_trigger() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache, true);
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .build();

    let actions = manager
        .create_new_submit_order(&order, None, None, None, None)
        .unwrap();

    assert_eq!(actions.len(), 2);
    assert!(order.emulation_trigger().is_none());
    assert!(matches!(
        &actions[1],
        OrderManagerAction::SubmitToRisk(command)
            if command.client_order_id == order.client_order_id()
    ));
}

#[rstest]
fn test_create_new_submit_order_returns_algorithm_submit_action() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache, true);
    let exec_algorithm_id = ExecAlgorithmId::from("ALG-001");
    let client_order_id = ClientOrderId::from("O-001");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .client_order_id(client_order_id)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(client_order_id)
        .build();

    let actions = manager
        .create_new_submit_order(&order, None, None, None, None)
        .unwrap();

    assert_eq!(actions.len(), 2);
    assert!(matches!(
        &actions[1],
        OrderManagerAction::SubmitToAlgorithm {
            command,
            exec_algorithm_id: action_exec_algorithm_id,
        } if command.client_order_id == order.client_order_id()
            && *action_exec_algorithm_id == exec_algorithm_id
    ));
}

#[rstest]
fn test_create_new_submit_order_does_not_republish_initialized_for_existing_order() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let order = create_test_stop_order();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, true)
        .unwrap();

    let actions = manager
        .create_new_submit_order(&order, None, None, None, None)
        .unwrap();

    assert_eq!(actions.len(), 1);
    assert!(matches!(
        &actions[0],
        OrderManagerAction::SubmitToEmulator(command)
            if command.client_order_id == order.client_order_id()
    ));
}

#[rstest]
fn test_cancel_order_returns_cancel_local_action() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let order = create_test_stop_order();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    manager.cache_submit_order_command(make_submit_command(&order));

    let actions = manager.cancel_order(&order);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(action_order)]
            if action_order.client_order_id() == order.client_order_id()
    ));
    assert!(
        !manager
            .get_submit_order_commands()
            .contains_key(&order.client_order_id()),
        "expected cancel action path to remove the submit command",
    );
}

#[rstest]
fn test_modify_order_quantity_returns_modify_local_action() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache, true);
    let order = create_test_stop_order();
    let new_quantity = Quantity::from(50_000);

    let actions = manager.modify_order_quantity(&order, new_quantity);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order: action_order, quantity }]
            if action_order.client_order_id() == order.client_order_id()
                && *quantity == new_quantity
    ));
}

#[rstest]
fn test_handle_contingencies_update_reasserts_same_quantity_while_pending_update() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let client_order_id = ClientOrderId::from("O-CHILD");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim().id())
        .client_order_id(client_order_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &order, "V-CHILD");
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(order.instrument_id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(40_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![client_order_id])
        .submit(true)
        .build();
    let initial = manager.handle_contingencies_update(&parent);
    assert!(matches!(
        initial.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order: resized, quantity }]
            if resized.client_order_id() == client_order_id && *quantity == Quantity::from(40_000)
    ));
    let pending_update = OrderEventAny::PendingUpdate(
        OrderPendingUpdateSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(client_order_id)
            .account_id(AccountId::from("ACCOUNT-001"))
            .venue_order_id(VenueOrderId::from("V-CHILD"))
            .build(),
    );
    cache.borrow_mut().update_order(&pending_update).unwrap();
    parent.set_quantity(Quantity::from(100_000));

    let actions = manager.handle_contingencies_update(&parent);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == client_order_id
                && *quantity == Quantity::from(100_000)
    ));
}

#[rstest]
#[case::submitted(false)]
#[case::accepted(true)]
fn test_handle_event_unhandled_events_return_no_actions(#[case] accepted: bool) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache, true);
    let order = create_test_stop_order();
    let submitted = OrderEventAny::Submitted(
        OrderSubmittedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .account_id(AccountId::from("ACCOUNT-001"))
            .build(),
    );

    let event = if accepted {
        TestOrderEventStubs::accepted(
            &order,
            AccountId::from("ACCOUNT-001"),
            VenueOrderId::from("V-001"),
        )
    } else {
        submitted
    };

    let actions = manager.handle_event(&event);

    assert!(actions.is_empty());
}

#[rstest]
fn test_handle_order_filled_skips_missing_oco_contingent_order() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let missing_client_order_id = ClientOrderId::from("O-MISSING");
    let valid_client_order_id = ClientOrderId::from("O-CHILD");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![missing_client_order_id, valid_client_order_id])
        .build();
    let child_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(valid_client_order_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child_order.clone(), None, None, false)
        .unwrap();
    manager.cache_submit_order_command(make_submit_command(&child_order));

    let filled = match TestOrderEventStubs::filled(
        &order,
        &instrument,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::from("SIM-001")),
    ) {
        OrderEventAny::Filled(event) => event,
        event => panic!("expected OrderFilled, was {event:?}"),
    };

    let actions = manager.handle_order_filled(&filled);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(action_order)]
            if action_order.client_order_id() == valid_client_order_id
    ));
    assert!(
        !manager
            .get_submit_order_commands()
            .contains_key(&valid_client_order_id)
    );
}

#[rstest]
fn test_handle_event_non_active_local_manager_returns_oco_cancel_action() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![parent_id, child_id])
        .submit(true)
        .build();
    let child_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child_order.clone(), None, None, false)
        .unwrap();
    manager.cache_submit_order_command(make_submit_command(&child_order));
    let event = TestOrderEventStubs::filled(
        &order,
        &instrument,
        None,
        None,
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::from("SIM-001")),
    );

    let actions = manager.handle_event(&event);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == child_id
    ));
    assert!(
        !manager.get_submit_order_commands().contains_key(&child_id),
        "cancel action must remove the cached submit command",
    );
}

#[rstest]
fn test_handle_order_filled_skips_missing_oto_child_order() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let missing_client_order_id = ClientOrderId::from("O-MISSING");
    let valid_client_order_id = ClientOrderId::from("O-CHILD");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![missing_client_order_id, valid_client_order_id])
        .submit(true)
        .build();
    let child_order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(valid_client_order_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child_order, None, None, false)
        .unwrap();

    let filled = match apply_fill(
        &cache,
        &order,
        &instrument,
        "T-PARTIAL",
        Quantity::from(40_000),
    ) {
        OrderEventAny::Filled(event) => event,
        event => panic!("expected OrderFilled, was {event:?}"),
    };

    let actions = manager.handle_order_filled(&filled);

    assert_eq!(actions.len(), 2);
    assert!(matches!(
        &actions[0],
        OrderManagerAction::ModifyLocalQuantity { order, quantity }
            if order.client_order_id() == valid_client_order_id
                && *quantity == Quantity::from(40_000)
    ));
    assert!(matches!(
        &actions[1],
        OrderManagerAction::SubmitToRisk(command)
            if command.client_order_id == valid_client_order_id
    ));
    assert!(
        manager
            .get_submit_order_commands()
            .contains_key(&valid_client_order_id)
    );
}

#[rstest]
fn test_handle_contingencies_skips_missing_linked_order() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache, true);
    let instrument = audusd_sim();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![ClientOrderId::from("O-MISSING")])
        .build();

    let actions = manager.handle_contingencies(&order);

    assert!(actions.is_empty());
    assert!(manager.get_submit_order_commands().is_empty());
}

#[rstest]
fn test_handle_contingencies_update_skips_missing_linked_order() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache, true);
    let instrument = audusd_sim();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![ClientOrderId::from("O-MISSING")])
        .build();

    let actions = manager.handle_contingencies_update(&order);

    assert!(actions.is_empty());
    assert!(manager.get_submit_order_commands().is_empty());
}

#[rstest]
fn test_oto_child_contingency_handlers_do_not_drive_parent() {
    let (clock, cache) = create_test_components();
    let mut terminal_manager = OrderManager::new(clock.clone(), cache.clone(), false);
    let mut update_manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![parent_id])
        .parent_order_id(parent_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &parent, "V-PARENT");
    apply_accepted(&cache, &child, "V-CHILD");
    apply_fill(
        &cache,
        &child,
        &instrument,
        "T-CHILD",
        Quantity::from(40_000),
    );
    let cached_child = cache.borrow().order_owned(&child_id).unwrap();

    let terminal_actions = terminal_manager.handle_contingencies(&cached_child);
    let update_actions = update_manager.handle_contingencies_update(&cached_child);

    assert!(terminal_actions.is_empty());
    assert!(update_actions.is_empty());
}

#[rstest]
fn test_oto_chained_child_drives_its_child_contingencies() {
    let (clock, cache) = create_test_components();
    let mut terminal_manager = OrderManager::new(clock.clone(), cache.clone(), false);
    let mut update_manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let root_id = ClientOrderId::from("O-ROOT");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(120_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .parent_order_id(root_id)
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .parent_order_id(parent_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &parent, "V-PARENT");
    apply_accepted(&cache, &child, "V-CHILD");
    let cached_parent = cache.borrow().order_owned(&parent_id).unwrap();

    let update_actions = update_manager.handle_contingencies_update(&cached_parent);
    let terminal = apply_terminal(&cache, &cached_parent, TerminalEvent::Canceled);
    let terminal_actions = terminal_manager.handle_event(&terminal);

    assert!(matches!(
        update_actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id
                && *quantity == Quantity::from(120_000)
    ));
    assert!(matches!(
        terminal_actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == child_id
    ));
}

#[rstest]
fn test_cancel_order_skips_when_pending_cancel_local() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let order = create_test_stop_order();
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    cache.borrow_mut().update_order_pending_cancel_local(&order);
    manager.cache_submit_order_command(make_submit_command(&order));

    let actions = manager.cancel_order(&order);

    assert!(actions.is_empty());

    assert!(
        manager
            .get_submit_order_commands()
            .contains_key(&order.client_order_id()),
        "pending-cancel-local gate should short-circuit before removing the submit command",
    );
}

#[rstest]
fn test_cancel_order_skips_when_passed_order_is_closed() {
    // The caller has applied a closing event to its local clone but has
    // not yet called `cache.update_order`, so the cache index still
    // reports open. The gate must short-circuit on the local state.
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);

    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1.00050"))
        .quantity(Quantity::from(100_000))
        .emulation_trigger(TriggerType::BidAsk)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let canceled_event =
        TestOrderEventStubs::canceled(&order, AccountId::from("ACCOUNT-001"), None);
    order.apply(canceled_event).unwrap();

    assert!(order.is_closed());
    assert!(!cache.borrow().is_order_closed(&order.client_order_id()));

    manager.cache_submit_order_command(make_submit_command(&order));

    let actions = manager.cancel_order(&order);

    assert!(actions.is_empty());

    assert!(
        manager
            .get_submit_order_commands()
            .contains_key(&order.client_order_id()),
        "closed-order gate should short-circuit on the local state when the cache index is stale",
    );
}

#[rstest]
fn test_cancel_order_skips_when_cache_index_marks_closed() {
    // The passed `OrderAny` is intentionally a stale (Submitted) clone so
    // this test would fail if `cancel_order` checked `order.is_closed()`
    // on the argument instead of `cache.is_order_closed(&id)`.
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);

    let mut order = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("1.00050"))
        .quantity(Quantity::from(100_000))
        .emulation_trigger(TriggerType::BidAsk)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();

    let stale_order = order.clone();

    let canceled_event =
        TestOrderEventStubs::canceled(&order, AccountId::from("ACCOUNT-001"), None);
    order = cache.borrow_mut().update_order(&canceled_event).unwrap();

    assert!(cache.borrow().is_order_closed(&order.client_order_id()));

    manager.cache_submit_order_command(make_submit_command(&stale_order));

    let actions = manager.cancel_order(&stale_order);

    assert!(actions.is_empty());

    assert!(
        manager
            .get_submit_order_commands()
            .contains_key(&stale_order.client_order_id()),
        "closed-order gate should short-circuit even when the passed reference is stale",
    );
}

#[rstest]
fn test_handle_contingencies_update_syncs_quantity_for_ouo_sibling() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let instrument = audusd_sim();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-CHILD"))
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(50_000))
        .build();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![child.client_order_id()])
        .build();

    let actions = manager.handle_contingencies_update(&parent);

    assert_eq!(actions.len(), 1);
    assert!(matches!(
        &actions[0],
        OrderManagerAction::ModifyLocalQuantity { order, quantity }
            if order.client_order_id() == child.client_order_id()
                && *quantity == Quantity::from(100_000)
    ));
}

#[rstest]
fn test_handle_contingencies_update_syncs_oto_child_before_parent_fill() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = audusd_sim();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-CHILD"))
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(120_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child.client_order_id()])
        .submit(true)
        .build();

    let actions = manager.handle_contingencies_update(&parent);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child.client_order_id()
                && *quantity == Quantity::from(120_000)
    ));
}

#[rstest]
fn test_handle_contingencies_update_cancels_ouo_sibling_filled_past_target() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-CHILD"))
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    apply_fill(
        &cache,
        &child,
        &instrument,
        "T-CHILD",
        Quantity::from(60_000),
    );
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(50_000))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![child.client_order_id()])
        .submit(true)
        .build();

    let actions = manager.handle_contingencies_update(&parent);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == child.client_order_id()
    ));
}

#[rstest]
#[case::unchanged_leaves(Quantity::from(100_000), None)]
#[case::reduced_leaves(Quantity::from(80_000), Some(Quantity::from(55_000)))]
fn test_handle_contingencies_update_syncs_ouo_sibling_to_leaves_after_partial_fill(
    #[case] parent_quantity: Quantity,
    #[case] expected_sibling_quantity: Option<Quantity>,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(parent_quantity)
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![parent_id, sibling_id])
        .submit(true)
        .build();

    // The sibling already tracks the remaining 75,000 after the earlier partial fill
    let sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(75_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling, None, None, false)
        .unwrap();
    apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-OUO",
        Quantity::from(25_000),
    );
    let parent = cache.borrow().order_owned(&parent_id).unwrap();

    let actions = manager.handle_contingencies_update(&parent);

    let sibling_quantity = match actions.as_slice() {
        [] => None,
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == sibling_id =>
        {
            Some(*quantity)
        }
        other => panic!("Unexpected actions {other:?}"),
    };

    assert_eq!(sibling_quantity, expected_sibling_quantity);
}

#[rstest]
#[case::sibling_filled_below_leg_leaves(60_000, 0, 25_000, 85_000)]
#[case::sibling_filled_past_leg_leaves(60_000, 40_000, 25_000, 45_000)]
fn test_handle_contingencies_update_keeps_ouo_sibling_fills(
    #[case] leg_quantity: u64,
    #[case] leg_filled: u64,
    #[case] sibling_filled: u64,
    #[case] expected_sibling_quantity: u64,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let leg_id = ClientOrderId::from("O-LEG");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    let leg = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(leg_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(leg_quantity))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![sibling_id])
        .submit(true)
        .build();
    let sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00200"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(leg.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &leg, "V-LEG");
    apply_accepted(&cache, &sibling, "V-SIBLING");
    let leg = cache.borrow().order_owned(&leg_id).unwrap();
    let sibling = cache.borrow().order_owned(&sibling_id).unwrap();

    if leg_filled > 0 {
        apply_fill(
            &cache,
            &leg,
            &instrument,
            "T-LEG",
            Quantity::from(leg_filled),
        );
    }

    apply_fill(
        &cache,
        &sibling,
        &instrument,
        "T-SIBLING",
        Quantity::from(sibling_filled),
    );
    let leg = cache.borrow().order_owned(&leg_id).unwrap();

    let actions = manager.handle_contingencies_update(&leg);

    // The sibling keeps its own fills and tracks the leg's remaining quantity
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == sibling_id
                && *quantity == Quantity::from(expected_sibling_quantity)
    ));
}

#[rstest]
#[case::acknowledged_resize(30_000, 10_000, true, Some(90_000), None)]
#[case::pending_resize(30_000, 10_000, false, Some(90_000), None)]
#[case::pending_resize_with_later_fill(30_000, 10_000, false, Some(90_000), Some(5_000))]
#[case::acknowledged_resize_cancels(50_000, 20_000, true, None, None)]
#[case::pending_resize_cancels(50_000, 20_000, false, None, None)]
fn test_handle_contingencies_keeps_ouo_sibling_fills(
    #[case] sibling_filled: u64,
    #[case] leg_filled: u64,
    #[case] acknowledge_first_resize: bool,
    #[case] expected_sibling_quantity: Option<u64>,
    #[case] later_fill: Option<u64>,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (leg, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let leg_id = leg.client_order_id();
    let sibling_id = sibling.client_order_id();

    let sibling_fill = apply_fill(
        &cache,
        &sibling,
        &instrument,
        "T-SIBLING",
        Quantity::from(sibling_filled),
    );
    let first_resize = manager.handle_event(&sibling_fill);
    let first_quantity = Quantity::from(100_000 - sibling_filled);
    assert!(matches!(
        first_resize.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == leg_id && *quantity == first_quantity
    ));
    apply_pending_update(&cache, leg_id);
    if acknowledge_first_resize {
        let updated = apply_update(&cache, &leg, first_quantity);
        assert!(manager.handle_event(&updated).is_empty());
    }

    let leg_fill = apply_fill(
        &cache,
        &leg,
        &instrument,
        "T-LEG",
        Quantity::from(leg_filled),
    );
    let actions = manager.handle_event(&leg_fill);

    let Some(expected_sibling_quantity) = expected_sibling_quantity else {
        assert!(
            matches!(actions.as_slice(), [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == sibling_id)
        );

        if !acknowledge_first_resize {
            let updated = apply_update(&cache, &leg, first_quantity);
            assert!(manager.handle_event(&updated).is_empty());
        }

        return;
    };

    assert!(
        matches!(
            actions.as_slice(),
            [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
                if order.client_order_id() == sibling_id
                    && *quantity == Quantity::from(expected_sibling_quantity)
        ),
        "unexpected actions: {actions:?}"
    );

    if let Some(later_fill) = later_fill {
        apply_pending_update(&cache, sibling_id);
        let filled = apply_fill(
            &cache,
            &leg,
            &instrument,
            "T-LEG-LATER",
            Quantity::from(later_fill),
        );
        assert!(manager.handle_event(&filled).is_empty());
    }

    let updated = apply_update(&cache, &sibling, Quantity::from(expected_sibling_quantity));
    let actions = manager.handle_event(&updated);
    let final_sibling_quantity = expected_sibling_quantity - later_fill.unwrap_or(0);
    if later_fill.is_some() {
        assert!(matches!(
            actions.as_slice(),
            [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
                if order.client_order_id() == sibling_id
                    && *quantity == Quantity::from(final_sibling_quantity)
        ));
        let updated = apply_update(&cache, &sibling, Quantity::from(final_sibling_quantity));
        assert!(manager.handle_event(&updated).is_empty());
    } else {
        assert!(actions.is_empty());
    }

    if !acknowledge_first_resize {
        let updated = apply_update(&cache, &leg, first_quantity);
        assert!(manager.handle_event(&updated).is_empty());
    }

    let cache = cache.borrow();
    let expected_leaves = Quantity::from(final_sibling_quantity - sibling_filled);
    assert_eq!(cache.order(&leg_id).unwrap().leaves_qty(), expected_leaves);
    assert_eq!(
        cache.order(&sibling_id).unwrap().leaves_qty(),
        expected_leaves
    );
}

#[rstest]
#[case::accepted(false, false)]
#[case::refused(true, false)]
#[case::refused_during_cancel(true, true)]
fn test_ouo_fill_uses_pending_quantity_increase(
    #[case] refused: bool,
    #[case] cancel_pending: bool,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (leg, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));

    let updated = apply_update(&cache, &leg, Quantity::from(120_000));
    assert_ouo_resize(
        &manager.handle_event(&updated),
        &sibling,
        Quantity::from(120_000),
    );
    let cause = apply_pending_update(&cache, sibling.client_order_id());

    let filled = apply_fill(
        &cache,
        &sibling,
        &instrument,
        "T-SIBLING",
        Quantity::from(10_000),
    );
    assert_ouo_resize(
        &manager.handle_event(&filled),
        &leg,
        Quantity::from(110_000),
    );
    let updated = apply_update(&cache, &leg, Quantity::from(110_000));
    assert!(manager.handle_event(&updated).is_empty());

    let expected = if refused {
        let cancel_cause = cancel_pending.then(|| {
            let cause = UUID4::new();
            let mut pending = OrderPendingCancelSpec::builder()
                .client_order_id(sibling.client_order_id())
                .build();
            pending.causation_id = Some(cause);
            cache
                .borrow_mut()
                .update_order(&OrderEventAny::PendingCancel(pending))
                .unwrap();
            cause
        });

        let mut rejected = OrderModifyRejectedSpec::builder()
            .client_order_id(sibling.client_order_id())
            .build();
        rejected.causation_id = Some(cause);
        let rejected = OrderEventAny::ModifyRejected(rejected);
        cache.borrow_mut().update_order(&rejected).unwrap();
        let expected = Quantity::from(90_000);
        assert_ouo_resize(&manager.handle_event(&rejected), &leg, expected);
        let updated = apply_update(&cache, &leg, expected);
        assert!(manager.handle_event(&updated).is_empty());

        if let Some(cause) = cancel_cause {
            let mut rejected = OrderCancelRejectedSpec::builder()
                .client_order_id(sibling.client_order_id())
                .build();
            rejected.causation_id = Some(cause);
            let rejected = OrderEventAny::CancelRejected(rejected);
            cache.borrow_mut().update_order(&rejected).unwrap();
            assert!(manager.handle_event(&rejected).is_empty());
        }

        expected
    } else {
        let updated = apply_update(&cache, &sibling, Quantity::from(120_000));
        assert!(manager.handle_event(&updated).is_empty());
        Quantity::from(110_000)
    };

    let cache = cache.borrow();
    assert_eq!(
        cache.order(&leg.client_order_id()).unwrap().leaves_qty(),
        expected
    );
    assert_eq!(
        cache
            .order(&sibling.client_order_id())
            .unwrap()
            .leaves_qty(),
        expected
    );
}

#[rstest]
#[case::restored_target(100_000, false)]
#[case::rejected_amendment(75_000, true)]
fn test_ouo_queues_latest_target_during_amendment(
    #[case] latest_target: u64,
    #[case] rejected: bool,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (leg, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let initial = Quantity::from(80_000);
    let latest = Quantity::from(latest_target);

    let updated = apply_update(&cache, &leg, initial);
    assert_ouo_resize(&manager.handle_event(&updated), &sibling, initial);
    let cause = apply_pending_update(&cache, sibling.client_order_id());
    let updated = apply_update(&cache, &leg, latest);
    assert!(manager.handle_event(&updated).is_empty());

    let response = if rejected {
        let mut rejected = OrderModifyRejectedSpec::builder()
            .client_order_id(sibling.client_order_id())
            .build();
        rejected.causation_id = Some(cause);
        let response = OrderEventAny::ModifyRejected(rejected);
        cache.borrow_mut().update_order(&response).unwrap();
        response
    } else {
        apply_update(&cache, &sibling, initial)
    };

    assert_ouo_resize(&manager.handle_event(&response), &sibling, latest);
    let updated = apply_update(&cache, &sibling, latest);
    assert!(manager.handle_event(&updated).is_empty());
}

#[rstest]
#[case::quantity_change(Some(90_000), false, false)]
#[case::quantity_change_before_old_refusal(Some(90_000), false, true)]
#[case::price_change(None, false, false)]
#[case::rejected_change(None, true, false)]
fn test_pending_amendment_preserves_ouo_resize_intent(
    #[case] explicit_quantity: Option<u64>,
    #[case] rejected: bool,
    #[case] explicit_first: bool,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (leg, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let initial = Quantity::from(80_000);
    let updated = apply_update(&cache, &leg, initial);
    assert_ouo_resize(&manager.handle_event(&updated), &sibling, initial);
    let first = apply_pending_update(&cache, sibling.client_order_id());

    let queued = Quantity::from(75_000);
    let updated = apply_update(&cache, &leg, queued);
    assert!(manager.handle_event(&updated).is_empty());
    let explicit = apply_pending_update(&cache, sibling.client_order_id());

    if explicit_first {
        let quantity = Quantity::from(explicit_quantity.unwrap());
        let updated = apply_update_for_command(&cache, &sibling, quantity, Some(explicit), None);
        assert_ouo_resize(&manager.handle_event(&updated), &leg, quantity);
        let mut rejected = OrderModifyRejectedSpec::builder()
            .client_order_id(sibling.client_order_id())
            .build();
        rejected.causation_id = Some(first);
        let rejected = OrderEventAny::ModifyRejected(rejected);
        cache.borrow_mut().update_order(&rejected).unwrap();
        assert!(manager.handle_event(&rejected).is_empty());
        return;
    }

    if rejected {
        let mut rejected = OrderModifyRejectedSpec::builder()
            .client_order_id(sibling.client_order_id())
            .build();
        rejected.causation_id = Some(explicit);
        let rejected = OrderEventAny::ModifyRejected(rejected);
        cache.borrow_mut().update_order(&rejected).unwrap();
        assert!(manager.handle_event(&rejected).is_empty());
    }

    let updated = apply_update_for_command(&cache, &sibling, initial, Some(first), None);
    let actions = manager.handle_event(&updated);
    if rejected {
        assert_ouo_resize(&actions, &sibling, queued);
        return;
    }

    assert!(actions.is_empty());

    if let Some(explicit_quantity) = explicit_quantity {
        let quantity = Quantity::from(explicit_quantity);
        let updated = apply_update_for_command(&cache, &sibling, quantity, Some(explicit), None);
        assert_ouo_resize(&manager.handle_event(&updated), &leg, quantity);
    } else {
        let updated = apply_update_for_command(
            &cache,
            &sibling,
            initial,
            Some(explicit),
            Some(Price::from("1.01")),
        );
        assert_ouo_resize(&manager.handle_event(&updated), &sibling, queued);
    }
}

#[rstest]
fn test_ouo_resizes_after_cancel_rejection(#[values(false, true)] amend_before_cancel: bool) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (leg, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let id = sibling.client_order_id();

    if amend_before_cancel {
        let filled = apply_fill(
            &cache,
            &leg,
            &instrument,
            "T-EARLIER",
            Quantity::from(5_000),
        );
        assert_ouo_resize(
            &manager.handle_event(&filled),
            &sibling,
            Quantity::from(95_000),
        );
        apply_pending_update(&cache, id);
        let filled = apply_fill(&cache, &leg, &instrument, "T-QUEUED", Quantity::from(5_000));
        assert!(manager.handle_event(&filled).is_empty());
    }

    let cause = UUID4::new();
    let mut pending = OrderPendingCancelSpec::builder()
        .client_order_id(id)
        .build();
    pending.causation_id = Some(cause);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingCancel(pending))
        .unwrap();

    if amend_before_cancel {
        let updated = apply_update(&cache, &sibling, Quantity::from(95_000));
        assert!(manager.handle_event(&updated).is_empty());
    }

    let filled = apply_fill(
        &cache,
        &leg,
        &instrument,
        "T-DURING-CANCEL",
        Quantity::from(15_000),
    );
    assert!(manager.handle_event(&filled).is_empty());
    let mut rejected = OrderCancelRejectedSpec::builder()
        .client_order_id(id)
        .build();
    rejected.causation_id = Some(cause);
    let rejected = OrderEventAny::CancelRejected(rejected);
    cache.borrow_mut().update_order(&rejected).unwrap();
    let actions = manager.handle_event(&rejected);

    if amend_before_cancel {
        let target = Quantity::from(75_000);
        assert_ouo_resize(&actions, &sibling, target);
        let updated = apply_update(&cache, &sibling, target);
        assert!(manager.handle_event(&updated).is_empty());
    } else {
        assert!(actions.is_empty());
    }

    let filled = apply_fill(
        &cache,
        &leg,
        &instrument,
        "T-AFTER-CANCEL",
        Quantity::from(10_000),
    );

    let expected = if amend_before_cancel { 65_000 } else { 75_000 };
    assert_ouo_resize(
        &manager.handle_event(&filled),
        &sibling,
        Quantity::from(expected),
    );
}

#[rstest]
fn test_ouo_resize_uses_current_strategy_quantity_precision() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut instrument = crypto_perpetual_ethusdt();
    let (leg, sibling) = accepted_ouo_pair(
        &cache,
        &InstrumentAny::CryptoPerpetual(instrument.clone()),
        Quantity::from("1.000"),
    );
    let filled = apply_fill(
        &cache,
        &sibling,
        &InstrumentAny::CryptoPerpetual(instrument.clone()),
        "T-SIBLING",
        Quantity::from("0.300"),
    );
    assert_ouo_resize(
        &manager.handle_event(&filled),
        &leg,
        Quantity::from("0.700"),
    );

    instrument.size_precision = 2;
    instrument.size_increment = Quantity::from("0.01");
    let instrument = InstrumentAny::CryptoPerpetual(instrument);
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    let updated = apply_update(&cache, &leg, Quantity::from("0.70"));
    assert!(manager.handle_event(&updated).is_empty());
    let filled = apply_fill(&cache, &leg, &instrument, "T-LEG", Quantity::from("0.20"));

    assert_ouo_resize(
        &manager.handle_event(&filled),
        &sibling,
        Quantity::from("0.80"),
    );
}

fn accepted_ouo_pair(
    cache: &Rc<RefCell<Cache>>,
    instrument: &InstrumentAny,
    quantity: Quantity,
) -> (OrderAny, OrderAny) {
    let leg_id = ClientOrderId::from("O-LEG");
    let sibling_id = ClientOrderId::from("O-SIBLING");

    let make_leg = |id, linked_id, venue_id| {
        let order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(id)
            .side(OrderSide::Sell)
            .price(Price::from("1.00"))
            .quantity(quantity)
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![linked_id])
            .submit(true)
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        apply_accepted(cache, &order, venue_id);
        cache.borrow().order_owned(&id).unwrap()
    };

    (
        make_leg(leg_id, sibling_id, "V-LEG"),
        make_leg(sibling_id, leg_id, "V-SIBLING"),
    )
}

fn apply_pending_update(cache: &Rc<RefCell<Cache>>, id: ClientOrderId) -> UUID4 {
    let cause = UUID4::new();
    let mut pending = OrderPendingUpdateSpec::builder()
        .client_order_id(id)
        .build();
    pending.causation_id = Some(cause);
    cache
        .borrow_mut()
        .update_order(&OrderEventAny::PendingUpdate(pending))
        .unwrap();
    cause
}

fn assert_ouo_resize(actions: &[OrderManagerAction], sibling: &OrderAny, expected: Quantity) {
    let [OrderManagerAction::ModifyLocalQuantity { order, quantity }] = actions else {
        panic!("Unexpected OUO actions: {actions:?}");
    };

    assert_eq!(order.client_order_id(), sibling.client_order_id());
    assert_eq!(*quantity, expected);
    assert_eq!(quantity.precision, expected.precision);
}

#[rstest]
fn test_handle_contingencies_update_reciprocal_ouo_resize_keeps_both_legs() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let leg_id = ClientOrderId::from("O-LEG");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    let leg = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(leg_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![sibling_id])
        .submit(true)
        .build();
    let sibling = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("0.99000"))
        .quantity(Quantity::from(75_000))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![leg_id])
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(leg.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &leg, "V-LEG");
    apply_accepted(&cache, &sibling, "V-SIBLING");
    let leg = cache.borrow().order_owned(&leg_id).unwrap();
    apply_fill(&cache, &leg, &instrument, "T-LEG", Quantity::from(25_000));
    let resize = |order_id: &ClientOrderId, quantity: u64| {
        let order = cache.borrow().order_owned(order_id).unwrap();
        let event = OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .quantity(Quantity::from(quantity))
                .venue_order_id(order.venue_order_id().unwrap())
                .account_id(AccountId::from("ACCOUNT-001"))
                .build(),
        );
        cache.borrow_mut().update_order(&event).unwrap();
        cache.borrow().order_owned(order_id).unwrap()
    };

    // Reducing the leg to 40,000 leaves 15,000 remaining after its 25,000 fill
    let leg = resize(&leg_id, 40_000);
    let leg_actions = manager.handle_contingencies_update(&leg);
    let sibling = resize(&sibling_id, 15_000);
    let sibling_actions = manager.handle_contingencies_update(&sibling);

    assert!(matches!(
        leg_actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == sibling_id
                && *quantity == Quantity::from(15_000)
    ));
    assert!(sibling_actions.is_empty());
}

#[rstest]
fn test_handle_contingencies_update_syncs_ouo_sibling_to_spawn_leaves() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let spawn_id = ClientOrderId::from("O-SPAWN");
    let first_id = ClientOrderId::from("O-SPAWN-1");
    let second_id = ClientOrderId::from("O-SPAWN-2");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");

    let spawned_leg = |client_order_id: ClientOrderId, quantity: u64| {
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .price(Price::from("1.00000"))
            .quantity(Quantity::from(quantity))
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![sibling_id])
            .exec_algorithm_id(exec_algorithm_id)
            .exec_spawn_id(spawn_id)
            .submit(true)
            .build()
    };

    let first = spawned_leg(first_id, 30_000);
    let second = spawned_leg(second_id, 70_000);
    let sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();

    for order in [&first, &second, &sibling] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    apply_fill(
        &cache,
        &first,
        &instrument,
        "T-SPAWN-1",
        Quantity::from(10_000),
    );
    let first = cache.borrow().order_owned(&first_id).unwrap();

    let actions = manager.handle_contingencies_update(&first);

    // Both spawned legs remain open, so the sibling tracks their combined 90,000 leaves
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == sibling_id
                && *quantity == Quantity::from(90_000)
    ));
}

#[rstest]
fn test_handle_contingencies_update_does_not_sync_quantity_for_oco_sibling() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let instrument = audusd_sim();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-CHILD"))
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(50_000))
        .build();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![child.client_order_id()])
        .build();

    let actions = manager.handle_contingencies_update(&parent);

    assert!(actions.is_empty());
}

#[derive(Clone, Copy, Debug)]
enum TerminalEvent {
    Canceled,
    Expired,
    Rejected,
}

fn apply_fill(
    cache: &Rc<RefCell<Cache>>,
    order: &OrderAny,
    instrument: &InstrumentAny,
    trade_id: &str,
    last_qty: Quantity,
) -> OrderEventAny {
    let event = OrderFilledTestBuilder::new(order, instrument)
        .trade_id(TradeId::from(trade_id))
        .last_qty(last_qty)
        .account_id(AccountId::from("ACCOUNT-001"))
        .without_position_id()
        .build();
    cache.borrow_mut().update_order(&event).unwrap();
    event
}

fn apply_position_fill(
    cache: &Rc<RefCell<Cache>>,
    order: &OrderAny,
    instrument: &InstrumentAny,
    position_id: PositionId,
    trade_id: &str,
    last_qty: Quantity,
    commission: Option<Money>,
) -> OrderEventAny {
    let mut builder = OrderFilledTestBuilder::new(order, instrument);
    builder
        .trade_id(TradeId::from(trade_id))
        .position_id(position_id)
        .last_qty(last_qty)
        .account_id(AccountId::from("ACCOUNT-001"));

    if let Some(commission) = commission {
        builder.commission(commission);
    } else {
        builder.without_commission();
    }

    let event = builder.build();
    cache.borrow_mut().update_order(&event).unwrap();

    let OrderEventAny::Filled(fill) = &event else {
        unreachable!();
    };

    if cache.borrow().position_exists(&position_id) {
        cache
            .borrow_mut()
            .update_position_from_fill(position_id, fill)
            .unwrap();
    } else {
        let position = Position::new(instrument, fill.clone());
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Netting)
            .unwrap();
    }

    event
}

fn apply_accepted(cache: &Rc<RefCell<Cache>>, order: &OrderAny, venue_order_id: &str) {
    let event = TestOrderEventStubs::accepted(
        order,
        AccountId::from("ACCOUNT-001"),
        VenueOrderId::from(venue_order_id),
    );
    cache.borrow_mut().update_order(&event).unwrap();
}

fn apply_update(cache: &Rc<RefCell<Cache>>, order: &OrderAny, quantity: Quantity) -> OrderEventAny {
    apply_update_for_command(cache, order, quantity, None, None)
}

fn apply_update_for_command(
    cache: &Rc<RefCell<Cache>>,
    order: &OrderAny,
    quantity: Quantity,
    causation_id: Option<UUID4>,
    price: Option<Price>,
) -> OrderEventAny {
    let venue_order_id = cache
        .borrow()
        .order(&order.client_order_id())
        .and_then(|order| order.venue_order_id())
        .unwrap_or_else(|| {
            let value = format!("V-{}", order.client_order_id());
            VenueOrderId::new(value)
        });

    let mut updated = OrderUpdatedSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(order.client_order_id())
        .quantity(quantity)
        .maybe_price(price)
        .venue_order_id(venue_order_id)
        .account_id(AccountId::from("ACCOUNT-001"))
        .build();
    updated.causation_id = causation_id;
    let event = OrderEventAny::Updated(updated);
    cache.borrow_mut().update_order(&event).unwrap();
    event
}

fn apply_terminal(
    cache: &Rc<RefCell<Cache>>,
    order: &OrderAny,
    terminal: TerminalEvent,
) -> OrderEventAny {
    let event = match terminal {
        TerminalEvent::Canceled => OrderEventAny::Canceled(
            OrderCanceledSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .account_id(AccountId::from("ACCOUNT-001"))
                .build(),
        ),
        TerminalEvent::Expired => OrderEventAny::Expired(
            OrderExpiredSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .account_id(AccountId::from("ACCOUNT-001"))
                .build(),
        ),
        TerminalEvent::Rejected => OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .account_id(AccountId::from("ACCOUNT-001"))
                .reason("test rejection".into())
                .build(),
        ),
    };

    cache.borrow_mut().update_order(&event).unwrap();
    event
}

#[rstest]
fn test_should_manage_order_selects_symmetric_ownership_classes() {
    let (clock, cache) = create_test_components();
    let active_local = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .build();
    let non_active_local = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim().id())
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    let emulator_manager = OrderManager::new(clock.clone(), cache.clone(), true);
    let strategy_manager = OrderManager::new(clock, cache, false);

    assert!(emulator_manager.should_manage_order(&active_local));
    assert!(!emulator_manager.should_manage_order(&non_active_local));
    assert!(!strategy_manager.should_manage_order(&active_local));
    assert!(strategy_manager.should_manage_order(&non_active_local));
}

#[rstest]
#[case::strategy(false, true, false)]
#[case::emulator(true, false, true)]
fn test_handle_oto_partial_fill_resizes_once_and_submits_only_for_active_local(
    #[case] active_local: bool,
    #[case] child_submitted: bool,
    #[case] expects_submit: bool,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), active_local);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(child_submitted)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    let event = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARTIAL",
        Quantity::from(40_000),
    );

    let actions = manager.handle_event(&event);
    let repeated_actions = manager.handle_event(&event);

    assert_eq!(actions.len(), if expects_submit { 2 } else { 1 });
    assert!(matches!(
        &actions[0],
        OrderManagerAction::ModifyLocalQuantity { order, quantity }
            if order.client_order_id() == child_id
                && *quantity == Quantity::from(40_000)
    ));

    if expects_submit {
        assert!(matches!(
            &actions[1],
            OrderManagerAction::SubmitToRisk(command)
                if command.client_order_id == child_id
        ));
    }

    assert!(repeated_actions.is_empty());

    let modify_rejected = OrderEventAny::ModifyRejected(
        OrderModifyRejectedSpec::builder()
            .trader_id(child.trader_id())
            .strategy_id(child.strategy_id())
            .instrument_id(child.instrument_id())
            .client_order_id(child_id)
            .reason("test rejection".into())
            .build(),
    );
    assert!(manager.handle_event(&modify_rejected).is_empty());
    let retry_actions = manager.handle_event(&event);
    assert!(matches!(
        retry_actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id
                && *quantity == Quantity::from(40_000)
    ));

    let next_event = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARTIAL-2",
        Quantity::from(60_000),
    );
    let next_actions = manager.handle_event(&next_event);

    assert!(next_actions.is_empty());
}

#[rstest]
fn test_handle_oto_spread_fill_preserves_positionless_sizing() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::FuturesSpread(futures_spread_es());
    let position_id = PositionId::from("P-SPREAD");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("100.00"))
        .quantity(Quantity::from(10))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("101.00"))
        .quantity(Quantity::from(10))
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let mut builder = OrderFilledTestBuilder::new(&parent, &instrument);
    let event = builder
        .trade_id(TradeId::from("T-SPREAD"))
        .position_id(position_id)
        .last_qty(Quantity::from(4))
        .account_id(AccountId::from("ACCOUNT-001"))
        .without_commission()
        .build();
    cache.borrow_mut().update_order(&event).unwrap();

    let actions = manager.handle_event(&event);
    let repeated_actions = manager.handle_event(&event);
    let cached_parent = cache.borrow().order_owned(&parent_id).unwrap();

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id
                && *quantity == Quantity::from(4)
    ));
    assert!(repeated_actions.is_empty());
    assert_eq!(cached_parent.position_id(), Some(position_id));
    assert!(!cache.borrow().position_exists(&position_id));
    assert!(manager.handle_contingencies(&cached_parent).is_empty());
    assert!(
        manager
            .handle_contingencies_update(&cached_parent)
            .is_empty()
    );
}

#[rstest]
fn test_handle_oto_sizes_mixed_instrument_child_to_its_increment() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut parent_instrument = currency_pair_btcusdt();
    parent_instrument.size_increment = Quantity::from("0.005000");
    let mut child_instrument = parent_instrument.clone();
    child_instrument.id = InstrumentId::from("BTC-USDT-EXIT.OKX");
    child_instrument.size_increment = Quantity::from("0.010000");
    let parent_instrument = InstrumentAny::CurrencyPair(parent_instrument);
    let child_instrument = InstrumentAny::CurrencyPair(child_instrument);
    let position_id = PositionId::from("P-MIXED");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(parent_instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(child_instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .submit(true)
        .build();

    for instrument in [&parent_instrument, &child_instrument] {
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
    }

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let event = apply_position_fill(
        &cache,
        &parent,
        &parent_instrument,
        position_id,
        "T-PARENT",
        Quantity::from("1.000000"),
        Some(Money::from("0.00040000 BTC")),
    );

    let actions = manager.handle_event(&event);
    let position = cache.borrow().position_owned(&position_id).unwrap();

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id
                && *quantity == Quantity::from("0.990000")
                && quantity.raw().is_multiple_of(child_instrument.size_increment().raw())
                && order.instrument_id() == child_instrument.id()
    ));

    let OrderManagerAction::ModifyLocalQuantity { order, quantity } = &actions[0] else {
        unreachable!();
    };

    let mut resized = order.clone();
    resized.set_quantity(*quantity);
    resized.set_leaves_qty(*quantity);

    assert_eq!(position.quantity, Quantity::from("0.999600"));
    assert!(resized.would_reduce_only(position.side, position.quantity));
}

#[rstest]
fn test_handle_oto_base_commission_sizes_both_exits_to_net_position() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-COMMISSION");
    let parent_id = ClientOrderId::from("O-PARENT");
    let stop_id = ClientOrderId::from("O-STOP");
    let take_id = ClientOrderId::from("O-TAKE");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![stop_id, take_id])
        .submit(true)
        .build();
    let stop = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(stop_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![stop_id, take_id])
        .parent_order_id(parent_id)
        .build();
    let take = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(take_id)
        .side(OrderSide::Sell)
        .price(Price::from("51000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .contingency_type(ContingencyType::Oco)
        .linked_order_ids(vec![stop_id, take_id])
        .parent_order_id(parent_id)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &stop, &take] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let first = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-1",
        Quantity::from("0.600000"),
        Some(Money::from("0.00040000 BTC")),
    );

    let first_actions = manager.handle_event(&first);
    let repeated_first_actions = manager.handle_event(&first);
    let first_position = cache.borrow().position_owned(&position_id).unwrap();

    assert_eq!(first_position.quantity, Quantity::from("0.599600"));
    assert_eq!(first_actions.len(), 4);

    for (actions, child_id) in first_actions
        .as_chunks::<2>()
        .0
        .iter()
        .zip([stop_id, take_id])
    {
        let OrderManagerAction::ModifyLocalQuantity { order, quantity } = &actions[0] else {
            panic!("expected child quantity update");
        };

        let mut resized = order.clone();
        resized.set_quantity(*quantity);
        resized.set_leaves_qty(*quantity);

        assert_eq!(order.client_order_id(), child_id);
        assert_eq!(*quantity, Quantity::from("0.595000"));
        assert!(resized.would_reduce_only(first_position.side, first_position.quantity));
        assert!(matches!(
            &actions[1],
            OrderManagerAction::SubmitToRisk(command)
                if command.client_order_id == child_id
                    && command.position_id == Some(position_id)
        ));
    }

    assert!(repeated_first_actions.is_empty());

    let second = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-2",
        Quantity::from("0.400000"),
        Some(Money::from("0.00040000 BTC")),
    );

    let second_actions = manager.handle_event(&second);
    let repeated_second_actions = manager.handle_event(&second);
    let second_position = cache.borrow().position_owned(&position_id).unwrap();

    assert_eq!(second_position.quantity, Quantity::from("0.999200"));
    assert_eq!(second_actions.len(), 2);

    for (action, child_id) in second_actions.iter().zip([stop_id, take_id]) {
        let OrderManagerAction::ModifyLocalQuantity { order, quantity } = action else {
            panic!("expected child quantity update");
        };

        let mut resized = order.clone();
        resized.set_quantity(*quantity);
        resized.set_leaves_qty(*quantity);

        assert_eq!(order.client_order_id(), child_id);
        assert_eq!(*quantity, Quantity::from("0.995000"));
        assert!(resized.would_reduce_only(second_position.side, second_position.quantity));
    }

    assert!(repeated_second_actions.is_empty());
    assert_eq!(manager.get_submit_order_commands().len(), 2);

    let cached_parent = cache.borrow().order_owned(&parent_id).unwrap();
    assert!(manager.handle_contingencies(&cached_parent).is_empty());
    assert!(
        manager
            .handle_contingencies_update(&cached_parent)
            .is_empty()
    );
}

#[rstest]
fn test_handle_oto_sizes_partially_filled_child_by_leaves_quantity() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-COMMISSION");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let first_parent_fill = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-1",
        Quantity::from("0.600000"),
        Some(Money::from("0.00040000 BTC")),
    );
    let first_actions = manager.handle_event(&first_parent_fill);
    assert!(matches!(
        first_actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { quantity, .. }]
            if *quantity == Quantity::from("0.595000")
    ));

    apply_accepted(&cache, &child, "V-CHILD");
    apply_update(&cache, &child, Quantity::from("0.595000"));
    let child = cache.borrow().order_owned(&child_id).unwrap();
    let child_fill = apply_position_fill(
        &cache,
        &child,
        &instrument,
        position_id,
        "T-CHILD",
        Quantity::from("0.400000"),
        None,
    );
    manager.handle_event(&child_fill);
    let position = cache.borrow().position_owned(&position_id).unwrap();
    assert_eq!(position.quantity, Quantity::from("0.199600"));

    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let second_parent_fill = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-2",
        Quantity::from("0.400000"),
        Some(Money::from("0.00040000 BTC")),
    );
    let actions = manager.handle_event(&second_parent_fill);
    let position = cache.borrow().position_owned(&position_id).unwrap();

    let [OrderManagerAction::ModifyLocalQuantity { order, quantity }] = actions.as_slice() else {
        panic!("expected child quantity update");
    };

    let leaves_qty = *quantity - order.filled_qty();
    let mut resized = order.clone();
    resized.set_quantity(*quantity);
    resized.set_leaves_qty(leaves_qty);

    assert_eq!(position.quantity, Quantity::from("0.599200"));
    assert_eq!(order.filled_qty(), Quantity::from("0.400000"));
    assert_eq!(*quantity, Quantity::from("0.995000"));
    assert_eq!(leaves_qty, Quantity::from("0.595000"));
    assert!(resized.would_reduce_only(position.side, position.quantity));
}

#[rstest]
fn test_handle_oto_child_base_commission_reduces_total_target() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-CHILD-COMMISSION");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    apply_accepted(&cache, &child, "V-CHILD");
    let parent_fill = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT",
        Quantity::from("1.000000"),
        None,
    );
    assert!(manager.handle_event(&parent_fill).is_empty());

    let child = cache.borrow().order_owned(&child_id).unwrap();
    let child_fill = apply_position_fill(
        &cache,
        &child,
        &instrument,
        position_id,
        "T-CHILD",
        Quantity::from("0.400000"),
        Some(Money::from("0.00100000 BTC")),
    );
    assert!(manager.handle_event(&child_fill).is_empty());

    let position = cache.borrow().position_owned(&position_id).unwrap();
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let actions = manager.handle_contingencies(&parent);

    assert_eq!(position.quantity, Quantity::from("0.599000"));
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id
                && order.filled_qty() == Quantity::from("0.400000")
                && *quantity == Quantity::from("0.995000")
    ));
}

#[rstest]
fn test_handle_oto_non_reduce_only_child_uses_parent_fill_quantity() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
    let position_id = PositionId::from("P-REENTRY");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let entry = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-ENTRY"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000000"))
        .submit(true)
        .build();
    let parent = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.500000"))
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_order(entry.clone(), Some(position_id), None, false)
        .unwrap();
    apply_accepted(&cache, &entry, "V-ENTRY");
    let entry = cache
        .borrow()
        .order_owned(&entry.client_order_id())
        .unwrap();
    apply_position_fill(
        &cache,
        &entry,
        &instrument,
        position_id,
        "T-ENTRY",
        Quantity::from("1.000000"),
        None,
    );
    cache
        .borrow_mut()
        .add_order(parent.clone(), Some(position_id), None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child, Some(position_id), None, false)
        .unwrap();
    apply_accepted(&cache, &parent, "V-PARENT");
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let event = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT",
        Quantity::from("1.000000"),
        None,
    );

    let actions = manager.handle_event(&event);

    assert!(cache.borrow().position(&position_id).unwrap().is_closed());
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id
                && *quantity == Quantity::from("1.000000")
    ));
}

#[rstest]
fn test_handle_oto_zero_target_clears_stored_positive_target() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-CLEAR-TARGET");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .submit(true)
        .build();
    let external_exit = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-EXTERNAL-EXIT"))
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.598000"))
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child, &external_exit] {
        cache
            .borrow_mut()
            .add_order(order.clone(), Some(position_id), None, false)
            .unwrap();
    }

    apply_accepted(&cache, &parent, "V-PARENT");
    apply_accepted(&cache, &external_exit, "V-EXTERNAL-EXIT");
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let external_exit = cache
        .borrow()
        .order_owned(&external_exit.client_order_id())
        .unwrap();
    let first = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-1",
        Quantity::from("0.600000"),
        Some(Money::from("0.00040000 BTC")),
    );
    let first_actions = manager.handle_event(&first);
    assert!(matches!(
        first_actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { quantity, .. }]
            if *quantity == Quantity::from("0.595000")
    ));

    apply_position_fill(
        &cache,
        &external_exit,
        &instrument,
        position_id,
        "T-EXTERNAL-EXIT",
        Quantity::from("0.598000"),
        None,
    );
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let second = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-2",
        Quantity::from("0.001000"),
        None,
    );
    let second_actions = manager.handle_event(&second);

    assert_eq!(
        cache.borrow().position(&position_id).unwrap().quantity,
        Quantity::from("0.002600")
    );
    assert!(second_actions.is_empty());
    apply_accepted(&cache, &child, "V-CHILD");
    let update = apply_update(&cache, &child, Quantity::from("0.500000"));
    assert!(manager.handle_event(&update).is_empty());
}

#[rstest]
#[case::none(None)]
#[case::zero_base(Some(Money::from("0 BTC")))]
#[case::quote(Some(Money::from("10 USDT")))]
fn test_oto_quantity_preserves_gross_without_base_commission(#[case] commission: Option<Money>) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-COMMISSION");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.600000"))
        .reduce_only(true)
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![ClientOrderId::from("O-CHILD")])
        .submit(true)
        .build();

    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-CHILD"))
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    let event = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT",
        Quantity::from("0.600000"),
        commission,
    );
    let position = cache.borrow().position_owned(&position_id).unwrap();

    let actions = manager.handle_event(&event);

    assert_eq!(position.quantity, Quantity::from("0.600000"));
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order == &child && *quantity == Quantity::from("0.600000")
    ));
}

#[rstest]
#[case::position(true, false)]
#[case::instrument(false, true)]
fn test_oto_handlers_require_complete_position_state(
    #[case] add_instrument: bool,
    #[case] add_position: bool,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
    let position_id = PositionId::from("P-MISSING");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .build();
    let event = TestOrderEventStubs::filled(
        &parent,
        &instrument,
        Some(TradeId::from("T-PARENT")),
        Some(position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::from("ACCOUNT-001")),
    );

    let OrderEventAny::Filled(fill) = &event else {
        unreachable!();
    };

    cache
        .borrow_mut()
        .add_order(parent, Some(position_id), None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child, None, None, false)
        .unwrap();
    cache.borrow_mut().update_order(&event).unwrap();
    if add_instrument {
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
    }

    if add_position {
        let position = Position::new(&instrument, fill.clone());
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Netting)
            .unwrap();
    }

    let fill_actions = manager.handle_event(&event);
    let cached_parent = cache.borrow().order_owned(&parent_id).unwrap();
    let contingency_actions = manager.handle_contingencies(&cached_parent);
    let update_actions = manager.handle_contingencies_update(&cached_parent);

    assert!(fill_actions.is_empty());
    assert!(contingency_actions.is_empty());
    assert!(update_actions.is_empty());
    assert!(manager.get_submit_order_commands().is_empty());
}

#[rstest]
#[case::valid(Quantity::from("0.005000"), Some(Quantity::from("0.600000")))]
#[case::zero(Quantity::from("0.000000"), None)]
fn test_oto_quantity_rejects_zero_size_increment(
    #[case] increment: Quantity,
    #[case] expected: Option<Quantity>,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = increment;
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-INCREMENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let fill = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT",
        Quantity::from("0.600000"),
        None,
    );

    let actions = manager.handle_event(&fill);

    match expected {
        Some(expected) => assert!(matches!(
            actions.as_slice(),
            [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
                if order == &child && *quantity == expected
        )),
        None => assert!(actions.is_empty()),
    }
}

#[rstest]
fn test_handle_oto_waits_for_instrument_minimum_quantity() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    instrument.min_quantity = Some(Quantity::from("0.010000"));
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-MINIMUM");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.012000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.012000"))
        .reduce_only(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let first = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-1",
        Quantity::from("0.006000"),
        None,
    );

    let first_actions = manager.handle_event(&first);

    assert!(first_actions.is_empty());
    assert!(manager.get_submit_order_commands().is_empty());

    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let second = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-2",
        Quantity::from("0.006000"),
        None,
    );
    let second_actions = manager.handle_event(&second);

    assert!(matches!(
        second_actions.as_slice(),
        [
            OrderManagerAction::ModifyLocalQuantity { order, quantity },
            OrderManagerAction::SubmitToRisk(command),
        ] if order.client_order_id() == child_id
            && *quantity == Quantity::from("0.010000")
            && command.client_order_id == child_id
    ));
}

#[rstest]
fn test_handle_oto_waits_for_executable_quantity_and_preserves_residual() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-RESIDUAL");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.010000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.010000"))
        .reduce_only(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let first = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-1",
        Quantity::from("0.003000"),
        Some(Money::from("0.00040000 BTC")),
    );

    let first_actions = manager.handle_event(&first);
    let first_position = cache.borrow().position_owned(&position_id).unwrap();

    assert!(first_actions.is_empty());
    assert_eq!(first_position.quantity, Quantity::from("0.002600"));
    assert!(manager.get_submit_order_commands().is_empty());

    let second = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-2",
        Quantity::from("0.007000"),
        Some(Money::from("0.00040000 BTC")),
    );

    let second_actions = manager.handle_event(&second);
    let position = cache.borrow().position_owned(&position_id).unwrap();

    assert_eq!(position.quantity, Quantity::from("0.009200"));
    assert!(matches!(
        second_actions.as_slice(),
        [
            OrderManagerAction::ModifyLocalQuantity { order, quantity },
            OrderManagerAction::SubmitToRisk(command),
        ] if order.client_order_id() == child_id
            && *quantity == Quantity::from("0.005000")
            && command.client_order_id == child_id
    ));
    assert_eq!(
        position.quantity - Quantity::from("0.005000"),
        Quantity::from("0.004200"),
    );
}

#[rstest]
#[case::accepted(false)]
#[case::emulated(true)]
fn test_handle_oto_zero_target_waits_for_more_executable_quantity(#[case] active_local: bool) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), active_local);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-WAIT");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.010000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.010000"))
        .reduce_only(true)
        .submit(!active_local)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    if active_local {
        let event = OrderEventAny::Emulated(
            OrderEmulatedSpec::builder()
                .trader_id(child.trader_id())
                .strategy_id(child.strategy_id())
                .instrument_id(child.instrument_id())
                .client_order_id(child_id)
                .build(),
        );
        cache.borrow_mut().update_order(&event).unwrap();
    } else {
        apply_accepted(&cache, &child, "V-CHILD");
    }

    let first = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-1",
        Quantity::from("0.003000"),
        Some(Money::from("0.00040000 BTC")),
    );

    let first_actions = manager.handle_event(&first);
    let cached_child = cache.borrow().order_owned(&child_id).unwrap();

    assert!(first_actions.is_empty());
    assert_eq!(
        cached_child.status(),
        if active_local {
            OrderStatus::Emulated
        } else {
            OrderStatus::Accepted
        }
    );

    let second = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT-2",
        Quantity::from("0.007000"),
        Some(Money::from("0.00040000 BTC")),
    );
    let second_actions = manager.handle_event(&second);

    assert_eq!(second_actions.len(), if active_local { 2 } else { 1 });
    assert!(matches!(
        second_actions.first(),
        Some(OrderManagerAction::ModifyLocalQuantity { order, quantity })
            if order.client_order_id() == child_id
                && *quantity == Quantity::from("0.005000")
    ));
}

#[rstest]
fn test_handle_oto_closed_spawn_slice_waits_while_spawn_remains_active() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-SPAWN-WAIT");
    let spawn_id = ClientOrderId::from("O-SPAWN");
    let first_id = ClientOrderId::from("O-SPAWN-1");
    let second_id = ClientOrderId::from("O-SPAWN-2");
    let child_id = ClientOrderId::from("O-CHILD");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let first = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(first_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.003000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let second = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(second_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.007000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.010000"))
        .reduce_only(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&first, &second, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    apply_accepted(&cache, &first, "V-SPAWN-1");
    apply_accepted(&cache, &second, "V-SPAWN-2");
    let first = cache.borrow().order_owned(&first_id).unwrap();
    let event = apply_position_fill(
        &cache,
        &first,
        &instrument,
        position_id,
        "T-SPAWN-1",
        Quantity::from("0.003000"),
        Some(Money::from("0.00040000 BTC")),
    );

    let first_actions = manager.handle_event(&event);

    assert!(first_actions.is_empty());

    let second = cache.borrow().order_owned(&second_id).unwrap();
    let event = apply_position_fill(
        &cache,
        &second,
        &instrument,
        position_id,
        "T-SPAWN-2",
        Quantity::from("0.007000"),
        Some(Money::from("0.00040000 BTC")),
    );
    let second_actions = manager.handle_event(&event);

    assert!(matches!(
        second_actions.as_slice(),
        [
            OrderManagerAction::ModifyLocalQuantity { order, quantity },
            OrderManagerAction::SubmitToRisk(command),
        ] if order.client_order_id() == child_id
            && *quantity == Quantity::from("0.005000")
            && command.client_order_id == child_id
    ));
}

#[rstest]
#[case::missing_primary(None)]
#[case::active_primary(Some(false))]
#[case::closed_primary(Some(true))]
fn test_handle_oto_last_spawn_cancellation_respects_primary_state(
    #[case] primary_closed: Option<bool>,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-SPAWN-CANCEL");
    let spawn_id = ClientOrderId::from("O-SPAWN");
    let first_id = ClientOrderId::from("O-SPAWN-1");
    let second_id = ClientOrderId::from("O-SPAWN-2");
    let child_id = ClientOrderId::from("O-CHILD");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");

    if let Some(closed) = primary_closed {
        let primary = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(spawn_id)
            .side(OrderSide::Buy)
            .price(Price::from("50000.00"))
            .quantity(Quantity::from("0.010000"))
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![child_id])
            .exec_algorithm_id(exec_algorithm_id)
            .exec_spawn_id(spawn_id)
            .build();
        cache
            .borrow_mut()
            .add_order(primary.clone(), None, None, false)
            .unwrap();

        if closed {
            apply_terminal(&cache, &primary, TerminalEvent::Canceled);
        }
    }

    let first = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(first_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.003000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let second = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(second_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.007000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.010000"))
        .reduce_only(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&first, &second, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    apply_accepted(&cache, &first, "V-SPAWN-1");
    apply_accepted(&cache, &second, "V-SPAWN-2");
    let first = cache.borrow().order_owned(&first_id).unwrap();
    let first_fill = apply_position_fill(
        &cache,
        &first,
        &instrument,
        position_id,
        "T-SPAWN-1",
        Quantity::from("0.003000"),
        Some(Money::from("0.00040000 BTC")),
    );

    assert!(manager.handle_event(&first_fill).is_empty());

    let second = cache.borrow().order_owned(&second_id).unwrap();
    let canceled = apply_terminal(&cache, &second, TerminalEvent::Canceled);
    let actions = manager.handle_event(&canceled);

    if primary_closed == Some(false) {
        assert!(actions.is_empty());
    } else {
        assert!(matches!(
            actions.as_slice(),
            [OrderManagerAction::CancelLocal(order)]
                if order.client_order_id() == child_id
        ));
    }
}

#[rstest]
fn test_handle_oto_missing_child_instrument_does_not_block_siblings() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-SIBLINGS");
    let missing_id = ClientOrderId::from("O-MISSING");
    let valid_id = ClientOrderId::from("O-VALID");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.010000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![missing_id, valid_id])
        .submit(true)
        .build();
    let missing = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(InstrumentId::from("BTC-USDT-MISSING.OKX"))
        .client_order_id(missing_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.010000"))
        .reduce_only(true)
        .submit(true)
        .build();
    let valid = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(valid_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.010000"))
        .reduce_only(true)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &missing, &valid] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let event = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT",
        Quantity::from("0.010000"),
        Some(Money::from("0.00040000 BTC")),
    );

    let actions = manager.handle_event(&event);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == valid_id
                && *quantity == Quantity::from("0.005000")
    ));
}

#[rstest]
fn test_handle_oto_parent_cancel_cancels_child_with_zero_target() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-CANCEL");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.010000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.010000"))
        .reduce_only(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let fill = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT",
        Quantity::from("0.003000"),
        Some(Money::from("0.00040000 BTC")),
    );
    assert!(manager.handle_event(&fill).is_empty());

    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let canceled = apply_terminal(&cache, &parent, TerminalEvent::Canceled);
    let actions = manager.handle_event(&canceled);

    assert_eq!(
        cache.borrow().position(&position_id).unwrap().quantity,
        Quantity::from("0.002600")
    );
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == child_id
    ));
}

#[rstest]
fn test_handle_oto_unfilled_terminal_parent_cancels_child_without_cached_position() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
    let position_id = PositionId::from("P-NOT-OPENED");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .build();

    cache.borrow_mut().add_instrument(instrument).unwrap();
    cache
        .borrow_mut()
        .add_order(parent.clone(), Some(position_id), None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child, Some(position_id), None, false)
        .unwrap();
    let canceled = apply_terminal(&cache, &parent, TerminalEvent::Canceled);

    let actions = manager.handle_event(&canceled);

    assert!(!cache.borrow().position_exists(&position_id));
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == child_id
    ));
}

#[rstest]
fn test_handle_oto_terminal_fill_cancels_child_when_position_is_below_increment() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-ZERO");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.004000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("0.005000"))
        .reduce_only(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    let event = apply_position_fill(
        &cache,
        &parent,
        &instrument,
        position_id,
        "T-PARENT",
        Quantity::from("0.004000"),
        Some(Money::from("0.00400000 BTC")),
    );

    let actions = manager.handle_event(&event);

    assert!(cache.borrow().position(&position_id).unwrap().is_closed());
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == child_id
    ));
    assert!(manager.get_submit_order_commands().is_empty());
}

#[rstest]
fn test_handle_oto_fill_rejects_conflicting_position_ids() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
    let cached_position_id = PositionId::from("P-CACHED");
    let event_position_id = PositionId::from("P-EVENT");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("1.000000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let event = TestOrderEventStubs::filled(
        &parent,
        &instrument,
        Some(TradeId::from("T-PARENT")),
        Some(event_position_id),
        None,
        None,
        None,
        None,
        None,
        Some(AccountId::from("ACCOUNT-001")),
    );
    cache
        .borrow_mut()
        .add_order(parent, Some(cached_position_id), None, false)
        .unwrap();

    let actions = manager.handle_event(&event);

    assert!(actions.is_empty());
    assert!(manager.get_submit_order_commands().is_empty());
}

#[rstest]
fn test_handle_oto_chained_child_releases_its_child() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let root_id = ClientOrderId::from("O-ROOT");
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .parent_order_id(root_id)
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .parent_order_id(parent_id)
        .emulation_trigger(TriggerType::BidAsk)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child, None, None, false)
        .unwrap();
    apply_accepted(&cache, &parent, "V-PARENT");
    let fill = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARENT",
        Quantity::from(100_000),
    );

    let actions = manager.handle_event(&fill);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::SubmitToEmulator(command)]
            if command.client_order_id == child_id
    ));
}

#[rstest]
fn test_handle_oto_cancels_child_filled_to_target() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &parent, "V-PARENT");
    apply_accepted(&cache, &child, "V-CHILD");
    apply_fill(
        &cache,
        &child,
        &instrument,
        "T-CHILD",
        Quantity::from(60_000),
    );
    let parent_fill = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARENT",
        Quantity::from(40_000),
    );

    let actions = manager.handle_event(&parent_fill);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == child_id
    ));
}

#[rstest]
fn test_handle_oto_out_of_order_updates_reassert_latest_target() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &child, "V-CHILD");

    let first_fill = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-OUT-OF-ORDER-1",
        Quantity::from(40_000),
    );
    manager.handle_event(&first_fill);
    let second_fill = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-OUT-OF-ORDER-2",
        Quantity::from(60_000),
    );
    manager.handle_event(&second_fill);

    let latest_update = apply_update(&cache, &child, Quantity::from(100_000));
    let latest_actions = manager.handle_event(&latest_update);
    let stale_update = apply_update(&cache, &child, Quantity::from(40_000));
    let corrective_actions = manager.handle_event(&stale_update);

    assert!(latest_actions.is_empty());
    assert!(matches!(
        corrective_actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id
                && *quantity == Quantity::from(100_000)
    ));
}

#[rstest]
fn test_handle_oto_child_fill_waits_for_parent_target_refresh() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![parent_id])
        .parent_order_id(parent_id)
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &parent, "V-PARENT");
    apply_accepted(&cache, &child, "V-CHILD");
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let child = cache.borrow().order_owned(&child_id).unwrap();
    let parent_fill = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARENT",
        Quantity::from(40_000),
    );
    manager.handle_event(&parent_fill);
    let child_fill = apply_fill(
        &cache,
        &child,
        &instrument,
        "T-CHILD",
        Quantity::from(60_000),
    );

    let actions = manager.handle_event(&child_fill);

    assert!(actions.is_empty());

    let child_update = apply_update(&cache, &child, Quantity::from(90_000));
    assert!(manager.handle_event(&child_update).is_empty());

    let cached_parent = cache.borrow().order_owned(&parent_id).unwrap();
    let final_parent_fill = apply_fill(
        &cache,
        &cached_parent,
        &instrument,
        "T-PARENT-FINAL",
        Quantity::from(60_000),
    );
    let final_actions = manager.handle_event(&final_parent_fill);

    assert!(matches!(
        final_actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id && *quantity == Quantity::from(100_000)
    ));
    let child = cache.borrow().order_owned(&child_id).unwrap();
    let stale_update = apply_update(&cache, &child, Quantity::from(90_000));
    let corrective = manager.handle_event(&stale_update);

    assert!(matches!(
        corrective.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id && *quantity == Quantity::from(100_000)
    ));
}

#[rstest]
fn test_handle_oto_parent_update_preserves_partial_fill_target() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-PARENT"))
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(child, None, None, false)
        .unwrap();
    let fill = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARTIAL",
        Quantity::from(40_000),
    );
    manager.handle_event(&fill);
    let parent_update = apply_update(&cache, &parent, Quantity::from(120_000));

    let actions = manager.handle_event(&parent_update);

    assert!(actions.is_empty());

    let terminal = apply_terminal(&cache, &parent, TerminalEvent::Canceled);
    assert!(manager.handle_event(&terminal).is_empty());
    let child = cache.borrow().order_owned(&child_id).unwrap();
    let stale_update = apply_update(&cache, &child, Quantity::from(80_000));
    let corrective = manager.handle_event(&stale_update);

    assert!(matches!(
        corrective.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id && *quantity == Quantity::from(40_000)
    ));
}

#[rstest]
fn test_handle_oto_exec_spawn_fill_uses_commission_adjusted_position() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-SPAWN");
    let spawn_id = ClientOrderId::from("O-SPAWN");
    let first_id = ClientOrderId::from("O-SPAWN-1");
    let second_id = ClientOrderId::from("O-SPAWN-2");
    let child_id = ClientOrderId::from("O-CHILD");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let first = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(first_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.600000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let second = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(second_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.400000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&first, &second, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    apply_accepted(&cache, &first, "V-SPAWN-1");
    apply_accepted(&cache, &second, "V-SPAWN-2");
    let first = cache.borrow().order_owned(&first_id).unwrap();
    let second = cache.borrow().order_owned(&second_id).unwrap();
    apply_position_fill(
        &cache,
        &first,
        &instrument,
        position_id,
        "T-SPAWN-1",
        Quantity::from("0.600000"),
        Some(Money::from("0.00040000 BTC")),
    );
    let event = apply_position_fill(
        &cache,
        &second,
        &instrument,
        position_id,
        "T-SPAWN-2",
        Quantity::from("0.100000"),
        Some(Money::from("0.00040000 BTC")),
    );

    let actions = manager.handle_event(&event);
    let repeated_actions = manager.handle_event(&event);
    let position = cache.borrow().position_owned(&position_id).unwrap();

    assert_eq!(position.quantity, Quantity::from("0.699200"));
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id
                && *quantity == Quantity::from("0.695000")
    ));

    let OrderManagerAction::ModifyLocalQuantity { order, quantity } = &actions[0] else {
        unreachable!();
    };

    let mut resized = order.clone();
    resized.set_quantity(*quantity);
    resized.set_leaves_qty(*quantity);

    assert!(resized.would_reduce_only(position.side, position.quantity));
    assert!(repeated_actions.is_empty());

    let second = cache.borrow().order_owned(&second_id).unwrap();
    assert_eq!(second.position_id(), Some(position_id));
    assert!(manager.handle_contingencies(&second).is_empty());
    assert!(manager.handle_contingencies_update(&second).is_empty());
}

#[rstest]
fn test_handle_oto_exec_spawn_update_uses_filled_sibling_position() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let mut instrument = currency_pair_btcusdt();
    instrument.size_increment = Quantity::from("0.005000");
    let instrument = InstrumentAny::CurrencyPair(instrument);
    let position_id = PositionId::from("P-SPAWN");
    let spawn_id = ClientOrderId::from("O-SPAWN");
    let first_id = ClientOrderId::from("O-SPAWN-1");
    let second_id = ClientOrderId::from("O-SPAWN-2");
    let child_id = ClientOrderId::from("O-CHILD");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let first = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(first_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.600000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let second = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(second_id)
        .side(OrderSide::Buy)
        .price(Price::from("50000.00"))
        .quantity(Quantity::from("0.400000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("49000.00"))
        .quantity(Quantity::from("1.000000"))
        .reduce_only(true)
        .submit(true)
        .build();

    cache
        .borrow_mut()
        .add_instrument(instrument.clone())
        .unwrap();

    for order in [&first, &second, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    apply_accepted(&cache, &first, "V-SPAWN-1");
    apply_accepted(&cache, &second, "V-SPAWN-2");
    let first = cache.borrow().order_owned(&first_id).unwrap();
    let first_fill = apply_position_fill(
        &cache,
        &first,
        &instrument,
        position_id,
        "T-SPAWN-1",
        Quantity::from("0.600000"),
        Some(Money::from("0.00040000 BTC")),
    );
    let first_actions = manager.handle_event(&first_fill);
    assert!(matches!(
        first_actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { quantity, .. }]
            if *quantity == Quantity::from("0.595000")
    ));
    apply_update(&cache, &child, Quantity::from("0.595000"));

    let second = cache.borrow().order_owned(&second_id).unwrap();
    assert_eq!(second.position_id(), None);
    let update = OrderEventAny::Updated(
        OrderUpdatedSpec::builder()
            .trader_id(second.trader_id())
            .strategy_id(second.strategy_id())
            .instrument_id(second.instrument_id())
            .client_order_id(second.client_order_id())
            .quantity(Quantity::from("0.500000"))
            .venue_order_id(VenueOrderId::from("V-SPAWN-2"))
            .account_id(AccountId::from("ACCOUNT-001"))
            .build(),
    );
    cache.borrow_mut().update_order(&update).unwrap();
    let actions = manager.handle_event(&update);

    assert!(actions.is_empty());
    let child = cache.borrow().order_owned(&child_id).unwrap();
    let stale_update = apply_update(&cache, &child, Quantity::from("0.500000"));
    let corrective = manager.handle_event(&stale_update);

    assert!(matches!(
        corrective.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id && *quantity == Quantity::from("0.595000")
    ));
}

#[rstest]
#[case::members_only(false, false)]
#[case::purge_primary(true, false)]
#[case::purge_closed_orders(true, true)]
fn test_handle_oto_fill_uses_completed_and_active_spawn_totals(
    #[case] purge_primary: bool,
    #[case] bulk_purge: bool,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let spawn_id = ClientOrderId::from("O-SPAWN");
    let first_id = if purge_primary {
        spawn_id
    } else {
        ClientOrderId::from("O-SPAWN-1")
    };

    let second_id = ClientOrderId::from("O-SPAWN-2");
    let child_id = ClientOrderId::from("O-CHILD");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");

    let spawn_order = |id, quantity| {
        OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(instrument.id())
            .client_order_id(id)
            .side(OrderSide::Buy)
            .price(Price::from("1.00000"))
            .quantity(quantity)
            .contingency_type(ContingencyType::Oto)
            .linked_order_ids(vec![child_id])
            .exec_algorithm_id(exec_algorithm_id)
            .exec_spawn_id(spawn_id)
            .submit(true)
            .build()
    };

    let first = spawn_order(first_id, Quantity::from(60_000));
    let second = spawn_order(second_id, Quantity::from(40_000));
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();

    for order in [&first, &second, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    apply_accepted(&cache, &first, "V-SPAWN-1");
    apply_accepted(&cache, &second, "V-SPAWN-2");
    apply_fill(
        &cache,
        &first,
        &instrument,
        "T-SPAWN-1",
        Quantity::from(60_000),
    );

    let expected_filled_qty = if bulk_purge {
        let completed_id = ClientOrderId::from("O-SPAWN-COMPLETED");
        let completed = spawn_order(completed_id, Quantity::from(20_000));
        cache
            .borrow_mut()
            .add_order(completed.clone(), None, None, false)
            .unwrap();
        apply_accepted(&cache, &completed, "V-SPAWN-COMPLETED");
        apply_fill(
            &cache,
            &completed,
            &instrument,
            "T-SPAWN-COMPLETED",
            completed.quantity(),
        );
        Quantity::from(90_000)
    } else {
        Quantity::from(70_000)
    };

    let purge = |cache: &mut Cache| {
        if bulk_purge {
            cache
                .purge_closed_orders(UnixNanos::from(1), 0, false)
                .unwrap();
        } else {
            cache.purge_order(first_id, false).unwrap();
        }
    };

    if purge_primary {
        purge(&mut cache.borrow_mut());
    }

    let event = apply_fill(
        &cache,
        &second,
        &instrument,
        "T-SPAWN-2",
        Quantity::from(10_000),
    );

    let actions = manager.handle_event(&event);

    assert!(matches!(
        actions.first(),
        Some(OrderManagerAction::ModifyLocalQuantity { order, quantity })
            if order.client_order_id() == child_id
                && *quantity == expected_filled_qty
    ));

    let update = apply_update(&cache, &second, Quantity::from(50_000));
    assert!(manager.handle_event(&update).is_empty());

    let cached_second = cache.borrow().order_owned(&second_id).unwrap();
    assert!(manager.handle_contingencies(&cached_second).is_empty());
    let child = cache.borrow().order_owned(&child_id).unwrap();
    let stale_update = apply_update(&cache, &child, Quantity::from(80_000));
    let corrective = manager.handle_event(&stale_update);

    assert!(matches!(
        corrective.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id && *quantity == expected_filled_qty
    ));

    if purge_primary {
        assert!(cache.borrow().order_exists(&first_id));
        apply_accepted(&cache, &child, "V-OTO-CHILD");
        let canceled = TestOrderEventStubs::canceled(
            &child,
            AccountId::from("ACCOUNT-001"),
            Some(VenueOrderId::from("V-OTO-CHILD")),
        );
        let mut cache = cache.borrow_mut();
        cache.update_order(&canceled).unwrap();
        purge(&mut cache);

        assert!(!cache.order_exists(&first_id));
        assert_eq!(
            cache.exec_spawn_total_filled_qty(&spawn_id, false),
            Some(Quantity::from(10_000)),
        );
    }
}

#[rstest]
fn test_handle_ouo_partial_fill_resizes_open_sibling() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![parent_id, sibling_id])
        .submit(true)
        .build();
    let sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling, None, None, false)
        .unwrap();
    let event = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-OUO",
        Quantity::from(25_000),
    );

    let actions = manager.handle_event(&event);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == sibling_id
                && *quantity == Quantity::from(75_000)
    ));
}

#[rstest]
fn test_handle_ouo_update_after_source_filled_leaves_sibling_to_fill_event(
    #[values(false, true)] replayed: bool,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![parent_id, sibling_id])
        .submit(true)
        .build();
    let sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling, None, None, false)
        .unwrap();

    // The update reaches the manager only after the source has fully filled
    let updated = apply_update(&cache, &parent, Quantity::from(100_000));
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let filled = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-OUO",
        Quantity::from(100_000),
    );

    if replayed {
        cache.borrow_mut().update_order(&updated).unwrap();
    }

    let update_actions = manager.handle_event(&updated);
    let fill_actions = manager.handle_event(&filled);

    assert!(update_actions.is_empty());
    assert!(matches!(
        fill_actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
}

#[rstest]
fn test_handle_ouo_reconciliation_update_closing_source_cancels_sibling() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![parent_id, sibling_id])
        .submit(true)
        .build();
    let sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling.clone(), None, None, false)
        .unwrap();
    let account_id = AccountId::from("ACCOUNT-001");
    let sibling = cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &sibling,
            account_id,
            VenueOrderId::from("V-SIBLING"),
        ))
        .unwrap();
    let parent = cache
        .borrow_mut()
        .update_order(&TestOrderEventStubs::accepted(
            &parent,
            account_id,
            VenueOrderId::from("V-PARENT"),
        ))
        .unwrap();
    apply_fill(
        &cache,
        &sibling,
        &instrument,
        "T-SIBLING",
        Quantity::from(50_000),
    );
    apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARENT",
        Quantity::from(40_000),
    );

    // The venue reduces the source to its filled quantity, so this update alone closes it
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let updated = OrderEventAny::Updated(
        OrderUpdatedSpec::builder()
            .trader_id(parent.trader_id())
            .strategy_id(parent.strategy_id())
            .instrument_id(parent.instrument_id())
            .client_order_id(parent_id)
            .quantity(Quantity::from(40_000))
            .venue_order_id(VenueOrderId::from("V-PARENT"))
            .account_id(account_id)
            .reconciliation(true)
            .build(),
    );
    cache.borrow_mut().update_order(&updated).unwrap();
    let status = cache.borrow().order(&parent_id).unwrap().status();

    let actions = manager.handle_event(&updated);

    assert_eq!(status, OrderStatus::Filled);
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
}

#[rstest]
#[case::amendment_then_closing_update(false)]
#[case::closing_update_replayed(true)]
fn test_handle_ouo_update_before_reconciliation_update_closing_source_leaves_sibling(
    #[case] replayed: bool,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![parent_id, sibling_id])
        .submit(true)
        .build();
    let sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &sibling, "V-SIBLING");
    apply_accepted(&cache, &parent, "V-PARENT");
    apply_fill(
        &cache,
        &sibling,
        &instrument,
        "T-SIBLING",
        Quantity::from(50_000),
    );
    apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARENT",
        Quantity::from(40_000),
    );

    // Both updates reach the manager only after a reconciliation update has closed the source
    let [amended, closing] = [(80_000, false), (40_000, true)].map(|(quantity, reconciliation)| {
        OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .trader_id(parent.trader_id())
                .strategy_id(parent.strategy_id())
                .instrument_id(parent.instrument_id())
                .client_order_id(parent_id)
                .quantity(Quantity::from(quantity))
                .event_id(UUID4::new())
                .venue_order_id(VenueOrderId::from("V-PARENT"))
                .account_id(AccountId::from("ACCOUNT-001"))
                .reconciliation(reconciliation)
                .build(),
        )
    });

    let first = if replayed { closing.clone() } else { amended };
    for event in [&first, &closing] {
        cache.borrow_mut().update_order(event).unwrap();
    }

    let status = cache.borrow().order(&parent_id).unwrap().status();

    let first_actions = manager.handle_event(&first);
    let closing_actions = manager.handle_event(&closing);

    assert_eq!(status, OrderStatus::Filled);
    assert_eq!(first_actions.is_empty(), !replayed);
    assert!(matches!(
        closing_actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
}

#[rstest]
fn test_handle_oto_update_after_parent_canceled_leaves_child_to_cancel_event() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = audusd_sim();
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(child, None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &parent, "V-PARENT");

    // The emulator can queue an amendment's event behind a cancel command already queued
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let updated = apply_update(&cache, &parent, Quantity::from(120_000));
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let canceled = TestOrderEventStubs::canceled(&parent, AccountId::from("ACCOUNT-001"), None);
    cache.borrow_mut().update_order(&canceled).unwrap();

    let update_actions = manager.handle_event(&updated);
    let cancel_actions = manager.handle_event(&canceled);

    assert!(update_actions.is_empty());
    assert!(matches!(
        cancel_actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == child_id
    ));
}

#[rstest]
fn test_handle_oto_spawn_update_after_slice_filled_syncs_child_while_spawn_active() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let spawn_id = ClientOrderId::from("O-SPAWN");
    let first_id = ClientOrderId::from("O-SPAWN-1");
    let second_id = ClientOrderId::from("O-SPAWN-2");
    let child_id = ClientOrderId::from("O-CHILD");
    let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
    let first = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(first_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(60_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let second = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(second_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(40_000))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .exec_algorithm_id(exec_algorithm_id)
        .exec_spawn_id(spawn_id)
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();

    for order in [&first, &second, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    apply_accepted(&cache, &first, "V-SPAWN-1");
    apply_accepted(&cache, &second, "V-SPAWN-2");

    // The first slice fills before its earlier update is handled, while the second stays working
    let first = cache.borrow().order_owned(&first_id).unwrap();
    let updated = apply_update(&cache, &first, Quantity::from(60_000));
    let first = cache.borrow().order_owned(&first_id).unwrap();
    apply_fill(
        &cache,
        &first,
        &instrument,
        "T-SPAWN-1",
        Quantity::from(60_000),
    );

    let actions = manager.handle_event(&updated);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == child_id && *quantity == Quantity::from(60_000)
    ));
}

#[rstest]
fn test_handle_ouo_partial_fill_cancels_sibling_filled_past_target() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let sibling_id = ClientOrderId::from("O-SIBLING");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(ContingencyType::Ouo)
        .linked_order_ids(vec![parent_id, sibling_id])
        .submit(true)
        .build();
    let sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling.clone(), None, None, false)
        .unwrap();
    apply_accepted(&cache, &parent, "V-PARENT");
    apply_accepted(&cache, &sibling, "V-SIBLING");
    apply_fill(
        &cache,
        &sibling,
        &instrument,
        "T-SIBLING",
        Quantity::from(30_000),
    );
    let parent_fill = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARENT",
        Quantity::from(90_000),
    );

    let actions = manager.handle_event(&parent_fill);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == sibling_id
    ));
}

#[rstest]
#[case(ContingencyType::Oto, TerminalEvent::Rejected)]
#[case(ContingencyType::Oco, TerminalEvent::Canceled)]
#[case(ContingencyType::Oco, TerminalEvent::Expired)]
#[case(ContingencyType::Oco, TerminalEvent::Rejected)]
#[case(ContingencyType::Ouo, TerminalEvent::Canceled)]
fn test_terminal_contingent_event_cancels_open_sibling(
    #[case] contingency_type: ContingencyType,
    #[case] terminal: TerminalEvent,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let parent_id = ClientOrderId::from("O-PARENT");
    let sibling_id = ClientOrderId::from("O-SIBLING");

    let linked_order_ids = if contingency_type == ContingencyType::Oto {
        vec![sibling_id]
    } else {
        vec![parent_id, sibling_id]
    };

    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim().id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(contingency_type)
        .linked_order_ids(linked_order_ids)
        .submit(true)
        .build();
    let sibling = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(audusd_sim().id())
        .client_order_id(sibling_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(sibling, None, None, false)
        .unwrap();

    if matches!(terminal, TerminalEvent::Expired) {
        apply_accepted(&cache, &parent, "V-PARENT");
    }

    let event = apply_terminal(&cache, &parent, terminal);

    let actions = manager.handle_event(&event);

    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)]
            if order.client_order_id() == sibling_id
    ));
}

#[rstest]
#[case(ContingencyType::Oto)]
#[case(ContingencyType::Ouo)]
fn test_strategy_manager_excludes_active_local_and_closed_siblings(
    #[case] contingency_type: ContingencyType,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let active_local_id = ClientOrderId::from("O-ACTIVE-LOCAL");
    let closed_id = ClientOrderId::from("O-CLOSED");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("1.00000"))
        .quantity(Quantity::from(100_000))
        .contingency_type(contingency_type)
        .linked_order_ids(vec![active_local_id, closed_id])
        .submit(true)
        .build();
    let active_local = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(active_local_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .build();
    let closed = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(closed_id)
        .side(OrderSide::Sell)
        .price(Price::from("1.00100"))
        .quantity(Quantity::from(100_000))
        .submit(true)
        .build();
    cache
        .borrow_mut()
        .add_order(parent.clone(), None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(active_local, None, None, false)
        .unwrap();
    cache
        .borrow_mut()
        .add_order(closed.clone(), None, None, false)
        .unwrap();
    apply_terminal(&cache, &closed, TerminalEvent::Canceled);
    let event = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-EXCLUSION",
        Quantity::from(100_000),
    );

    let actions = manager.handle_event(&event);

    assert!(actions.is_empty());
}

#[rstest]
#[case::child_fill(OwnershipEvent::ChildFilled)]
#[case::child_update(OwnershipEvent::ChildUpdated)]
#[case::parent_cancel(OwnershipEvent::ParentCanceled)]
#[case::parent_update(OwnershipEvent::ParentUpdated)]
fn test_handle_oto_stops_managing_child_after_submission(#[case] event: OwnershipEvent) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), true);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00000"))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();
    let child = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(100_000))
        .price(Price::from("1.00100"))
        .build();

    for order in [&parent, &child] {
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
    }

    apply_accepted(&cache, &parent, "V-PARENT");
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let fill = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARENT-1",
        Quantity::from(40_000),
    );
    let initial = manager.handle_event(&fill);
    assert!(matches!(
        initial.as_slice(),
        [
            OrderManagerAction::ModifyLocalQuantity { order, quantity },
            OrderManagerAction::SubmitToRisk(command),
        ] if order == &child
            && *quantity == Quantity::from(40_000)
            && command.client_order_id == child_id
    ));
    assert!(manager.handle_event(&fill).is_empty());

    let submitted = TestOrderEventStubs::submitted(&child, AccountId::from("ACCOUNT-001"));
    cache.borrow_mut().update_order(&submitted).unwrap();
    apply_accepted(&cache, &child, "V-CHILD");
    let child = cache.borrow().order_owned(&child_id).unwrap();

    let child_fill_qty = match event {
        OwnershipEvent::ChildFilled | OwnershipEvent::ChildUpdated => Quantity::from(10_000),
        OwnershipEvent::ParentCanceled | OwnershipEvent::ParentUpdated => Quantity::from(60_000),
    };

    let child_fill = apply_fill(&cache, &child, &instrument, "T-CHILD", child_fill_qty);
    let child = cache.borrow().order_owned(&child_id).unwrap();
    let parent = cache.borrow().order_owned(&parent_id).unwrap();

    let event = match event {
        OwnershipEvent::ChildFilled => child_fill,
        OwnershipEvent::ChildUpdated => apply_update(&cache, &child, Quantity::from(80_000)),
        OwnershipEvent::ParentCanceled => apply_terminal(&cache, &parent, TerminalEvent::Canceled),
        OwnershipEvent::ParentUpdated => apply_update(&cache, &parent, Quantity::from(120_000)),
    };

    let actions = manager.handle_event(&event);
    let child = cache.borrow().order_owned(&child_id).unwrap();
    let late_update = apply_update(&cache, &child, Quantity::from(90_000));
    let update_actions = manager.handle_event(&late_update);
    let parent = cache.borrow().order_owned(&parent_id).unwrap();
    let late_fill = apply_fill(
        &cache,
        &parent,
        &instrument,
        "T-PARENT-2",
        Quantity::from(20_000),
    );
    let fill_actions = manager.handle_event(&late_fill);

    assert!(!manager.should_manage_order(&child));
    assert!(actions.is_empty());
    assert!(update_actions.is_empty());
    assert!(fill_actions.is_empty());
}

#[derive(Clone, Copy, Debug)]
enum OwnershipEvent {
    ChildFilled,
    ChildUpdated,
    ParentCanceled,
    ParentUpdated,
}

fn apply_ouo_pending_update(
    cache: &Rc<RefCell<Cache>>,
    order: &OrderAny,
    command_id: UUID4,
    quantity: u64,
) {
    let pending = OrderEventAny::PendingUpdate(
        OrderPendingUpdateSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .account_id(order.account_id().unwrap())
            .venue_order_id(order.venue_order_id().unwrap())
            .causation_id(command_id)
            .quantity(Quantity::from(quantity))
            .build(),
    );
    cache.borrow_mut().update_order(&pending).unwrap();
}

#[rstest]
fn test_ouo_amendment_fill_downsize_closure_cancels_sibling() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (first, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let first_id = first.client_order_id();
    let sibling_id = sibling.client_order_id();

    apply_fill(
        &cache,
        &first,
        &instrument,
        "T-OUO-1",
        Quantity::from(40_000),
    );

    let downsize = apply_update(&cache, &first, Quantity::from(40_000));
    assert_eq!(
        cache.borrow().order(&first_id).unwrap().status(),
        OrderStatus::Filled
    );

    let actions = manager.handle_event(&downsize);
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
}

#[rstest]
fn test_ouo_amendment_fill_direct_upsize_holds_sibling_until_refusal() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (first, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let first_id = first.client_order_id();
    let sibling_id = sibling.client_order_id();

    let command_id = UUID4::new();
    apply_ouo_pending_update(&cache, &first, command_id, 150_000);

    let first = cache.borrow().order_owned(&first_id).unwrap();
    let fill = apply_fill(
        &cache,
        &first,
        &instrument,
        "T-OUO-UP-1",
        Quantity::from(100_000),
    );
    assert_eq!(
        cache.borrow().order(&first_id).unwrap().status(),
        OrderStatus::PendingUpdate
    );

    // Sibling must neither be canceled nor upsized before the upsize confirms or fails
    assert!(manager.handle_event(&fill).is_empty());

    let rejected = OrderEventAny::ModifyRejected(OrderModifyRejected {
        causation_id: Some(command_id),
        ..OrderModifyRejectedSpec::builder()
            .trader_id(first.trader_id())
            .strategy_id(first.strategy_id())
            .instrument_id(first.instrument_id())
            .client_order_id(first_id)
            .account_id(first.account_id().unwrap())
            .venue_order_id(first.venue_order_id().unwrap())
            .build()
    });

    cache.borrow_mut().update_order(&rejected).unwrap();
    assert_eq!(
        cache.borrow().order(&first_id).unwrap().status(),
        OrderStatus::Filled
    );

    let refusal_actions = manager.handle_event(&rejected);
    assert!(matches!(
        refusal_actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
}

#[rstest]
fn test_ouo_amendment_fill_intermediate_zero_leaves_update_holds_sibling() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (first, _sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let first_id = first.client_order_id();

    let cmd1 = UUID4::new();
    let cmd2 = UUID4::new();
    apply_ouo_pending_update(&cache, &first, cmd1, 150_000);
    apply_ouo_pending_update(&cache, &first, cmd2, 200_000);

    let first = cache.borrow().order_owned(&first_id).unwrap();
    apply_fill(
        &cache,
        &first,
        &instrument,
        "T-OUO-OVLP-1",
        Quantity::from(150_000),
    );

    let intermediate =
        apply_update_for_command(&cache, &first, Quantity::from(150_000), Some(cmd1), None);
    assert_eq!(
        cache.borrow().order(&first_id).unwrap().status(),
        OrderStatus::PendingUpdate
    );
    assert!(manager.handle_event(&intermediate).is_empty());
}

#[rstest]
fn test_ouo_amendment_fill_to_pending_downsize_target_still_cancels_sibling() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (first, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let first_id = first.client_order_id();
    let sibling_id = sibling.client_order_id();

    // Sibling fills 40_000, prompting OrderManager to track a downsize of first to 60_000
    let sibling_fill = apply_fill(
        &cache,
        &sibling,
        &instrument,
        "T-OUO-DN-SIB",
        Quantity::from(40_000),
    );
    let resize_actions = manager.handle_event(&sibling_fill);
    assert!(matches!(
        resize_actions.as_slice(),
        [OrderManagerAction::ModifyLocalQuantity { order, quantity }]
            if order.client_order_id() == first_id && *quantity == Quantity::from(60_000)
    ));

    apply_ouo_pending_update(&cache, &first, UUID4::new(), 60_000);

    // First fills 60_000 before its downsize ack -> total OUO filled is 100_000, must cancel sibling
    let first = cache.borrow().order_owned(&first_id).unwrap();
    let first_fill = apply_fill(
        &cache,
        &first,
        &instrument,
        "T-OUO-DN-1",
        Quantity::from(60_000),
    );
    let cancel_actions = manager.handle_event(&first_fill);
    assert!(matches!(
        cancel_actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
}

#[rstest]
#[case::late_venue_reject(false)]
#[case::terminal_reconciliation_update(true)]
fn test_ouo_amendment_timeout_unresolved_upsize_cancels_sibling_when_settled(
    #[case] terminal_update: bool,
) {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (first, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let first_id = first.client_order_id();
    let sibling_id = sibling.client_order_id();

    let cmd_id = UUID4::new();
    apply_ouo_pending_update(&cache, &first, cmd_id, 150_000);

    // Early fill hits old quantity while upsize is pending: hold sibling working
    let first = cache.borrow().order_owned(&first_id).unwrap();
    let early_fill = apply_fill(
        &cache,
        &first,
        &instrument,
        "T-OUO-TO-1",
        Quantity::from(100_000),
    );
    assert!(manager.handle_event(&early_fill).is_empty());

    // Local timeout unsticks status while preserving unresolved upsize: sibling stays working
    let timeout_reject = OrderEventAny::ModifyRejected(
        OrderModifyRejectedSpec::builder()
            .trader_id(first.trader_id())
            .strategy_id(first.strategy_id())
            .instrument_id(first.instrument_id())
            .client_order_id(first_id)
            .account_id(first.account_id().unwrap())
            .venue_order_id(first.venue_order_id().unwrap())
            .reason("INFLIGHT_TIMEOUT".into())
            .reconciliation(true)
            .build(),
    );
    cache.borrow_mut().update_order(&timeout_reject).unwrap();
    assert!(manager.handle_event(&timeout_reject).is_empty());
    assert!(!cache.borrow().order(&first_id).unwrap().is_closed());

    // Once venue rejects or reconciliation closes the order, OrderManager cancels the sibling
    let settling_event = if terminal_update {
        OrderEventAny::Updated(
            OrderUpdatedSpec::builder()
                .trader_id(first.trader_id())
                .strategy_id(first.strategy_id())
                .instrument_id(first.instrument_id())
                .client_order_id(first_id)
                .account_id(first.account_id().unwrap())
                .venue_order_id(first.venue_order_id().unwrap())
                .quantity(Quantity::from(100_000))
                .reconciliation(true)
                .build(),
        )
    } else {
        OrderEventAny::ModifyRejected(OrderModifyRejected {
            causation_id: Some(cmd_id),
            ..OrderModifyRejectedSpec::builder()
                .trader_id(first.trader_id())
                .strategy_id(first.strategy_id())
                .instrument_id(first.instrument_id())
                .client_order_id(first_id)
                .account_id(first.account_id().unwrap())
                .venue_order_id(first.venue_order_id().unwrap())
                .build()
        })
    };

    cache.borrow_mut().update_order(&settling_event).unwrap();
    assert_eq!(
        cache.borrow().order(&first_id).unwrap().status(),
        OrderStatus::Filled
    );

    let cancel_actions = manager.handle_event(&settling_event);
    assert!(matches!(
        cancel_actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
}

#[rstest]
fn test_modify_denied_on_already_closed_order_does_not_rerun_contingencies() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (first, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let first_id = first.client_order_id();
    let sibling_id = sibling.client_order_id();

    let full_fill = apply_fill(
        &cache,
        &first,
        &instrument,
        "T-ALREADY-CLOSED-1",
        Quantity::from(100_000),
    );
    let first_actions = manager.handle_event(&full_fill);
    assert!(matches!(
        first_actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));

    let late_modify_denied = OrderEventAny::ModifyDenied(
        OrderModifyDeniedSpec::builder()
            .trader_id(first.trader_id())
            .strategy_id(first.strategy_id())
            .instrument_id(first.instrument_id())
            .client_order_id(first_id)
            .reason("Order already closed".into())
            .build(),
    );
    cache
        .borrow_mut()
        .update_order(&late_modify_denied)
        .unwrap();

    assert!(manager.handle_event(&late_modify_denied).is_empty());
}

#[rstest]
fn test_late_modify_denied_after_closing_update_does_not_suppress_ouo_sibling_cancel() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (first, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let first_id = first.client_order_id();
    let sibling_id = sibling.client_order_id();

    let partial_fill = apply_fill(
        &cache,
        &first,
        &instrument,
        "T-CLOSE-UPD-DENY-1",
        Quantity::from(60_000),
    );
    let _ = manager.handle_event(&partial_fill);

    let closing_update = OrderEventAny::Updated(
        OrderUpdatedSpec::builder()
            .trader_id(first.trader_id())
            .strategy_id(first.strategy_id())
            .instrument_id(first.instrument_id())
            .client_order_id(first_id)
            .quantity(Quantity::from(60_000))
            .build(),
    );
    cache.borrow_mut().update_order(&closing_update).unwrap();

    // Late ModifyDenied lands in cache before handle_event delivers the closing OrderUpdated
    let late_modify_denied = OrderEventAny::ModifyDenied(
        OrderModifyDeniedSpec::builder()
            .trader_id(first.trader_id())
            .strategy_id(first.strategy_id())
            .instrument_id(first.instrument_id())
            .client_order_id(first_id)
            .reason("Order already closed".into())
            .build(),
    );
    cache
        .borrow_mut()
        .update_order(&late_modify_denied)
        .unwrap();

    let actions = manager.handle_event(&closing_update);
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
    assert!(manager.handle_event(&late_modify_denied).is_empty());
}

#[rstest]
fn test_ouo_modify_rejected_settling_non_reopened_fill_void_cancels_sibling() {
    use nautilus_model::{enums::LiquiditySide, events::OrderFillVoided};
    use ustr::Ustr;

    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (first, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let first_id = first.client_order_id();
    let sibling_id = sibling.client_order_id();

    let first_fill = apply_fill(
        &cache,
        &first,
        &instrument,
        "T-VOID-OUO-1",
        Quantity::from(40_000),
    );
    let _ = manager.handle_event(&first_fill);

    let OrderEventAny::Filled(filled) = first_fill else {
        panic!("expected fill event");
    };

    let voided = OrderEventAny::FillVoided(OrderFillVoided::new(
        first.trader_id(),
        first.strategy_id(),
        first.instrument_id(),
        first_id,
        filled.venue_order_id,
        filled.account_id,
        Ustr::from("VOID-1"),
        filled.trade_id,
        Quantity::from(10_000),
        None,
        filled.order_side,
        filled.order_type,
        filled.last_px,
        filled.currency,
        LiquiditySide::Maker,
        filled.position_id,
        None,
        None,
        UUID4::new(),
        UnixNanos::from(1),
        UnixNanos::from(1),
        false,
        false,
        None,
    ));
    cache.borrow_mut().update_order(&voided).unwrap();

    let cmd_id = UUID4::new();
    let pending_upsize = OrderEventAny::PendingUpdate(
        OrderPendingUpdateSpec::builder()
            .trader_id(first.trader_id())
            .strategy_id(first.strategy_id())
            .instrument_id(first.instrument_id())
            .client_order_id(first_id)
            .account_id(first.account_id().unwrap())
            .quantity(Quantity::from(150_000))
            .causation_id(cmd_id)
            .build(),
    );
    cache.borrow_mut().update_order(&pending_upsize).unwrap();

    let second_fill = apply_fill(
        &cache,
        &first,
        &instrument,
        "T-VOID-OUO-2",
        Quantity::from(60_000),
    );
    assert!(manager.handle_event(&second_fill).is_empty());

    let mut rejected = OrderModifyRejectedSpec::builder()
        .trader_id(first.trader_id())
        .strategy_id(first.strategy_id())
        .instrument_id(first.instrument_id())
        .client_order_id(first_id)
        .build();
    rejected.causation_id = Some(cmd_id);
    let rejected = OrderEventAny::ModifyRejected(rejected);
    cache.borrow_mut().update_order(&rejected).unwrap();
    assert_eq!(
        cache.borrow().order(&first_id).unwrap().status(),
        OrderStatus::Voided
    );

    let actions = manager.handle_event(&rejected);
    assert!(matches!(
        actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
}

#[rstest]
fn test_ouo_released_emulated_order_refusal_closure_cancels_sibling() {
    let (clock, cache) = create_test_components();
    let mut manager = OrderManager::new(clock, cache.clone(), false);
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let (mut first, sibling) = accepted_ouo_pair(&cache, &instrument, Quantity::from(100_000));
    let first_id = first.client_order_id();
    let sibling_id = sibling.client_order_id();

    // Simulate OrderEmulator release prepending the pre-transform OrderInitialized event
    let pre_release_init = OrderEventAny::Initialized(first.init_event().clone());
    if let OrderAny::Limit(limit) = &mut first {
        limit.prepend_events([pre_release_init]);
    }

    cache
        .borrow_mut()
        .add_order(first.clone(), None, None, true)
        .unwrap();

    let cmd_id = UUID4::new();
    apply_ouo_pending_update(&cache, &first, cmd_id, 150_000);

    let first = cache.borrow().order_owned(&first_id).unwrap();
    let early_fill = apply_fill(
        &cache,
        &first,
        &instrument,
        "T-EMULATED-OUO-1",
        Quantity::from(100_000),
    );
    assert!(manager.handle_event(&early_fill).is_empty());

    let modify_rejected = OrderEventAny::ModifyRejected(OrderModifyRejected {
        causation_id: Some(cmd_id),
        ..OrderModifyRejectedSpec::builder()
            .trader_id(first.trader_id())
            .strategy_id(first.strategy_id())
            .instrument_id(first.instrument_id())
            .client_order_id(first_id)
            .account_id(first.account_id().unwrap())
            .venue_order_id(first.venue_order_id().unwrap())
            .build()
    });

    cache.borrow_mut().update_order(&modify_rejected).unwrap();

    let cancel_actions = manager.handle_event(&modify_rejected);
    assert!(matches!(
        cancel_actions.as_slice(),
        [OrderManagerAction::CancelLocal(order)] if order.client_order_id() == sibling_id
    ));
}
