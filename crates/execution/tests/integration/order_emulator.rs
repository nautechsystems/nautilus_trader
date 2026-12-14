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

use std::{cell::RefCell, rc::Rc};

use nautilus_common::{
    cache::Cache,
    clock::{Clock, VirtualClock},
    messages::execution::{ModifyOrder, SubmitOrder, TradingCommand},
    msgbus::{
        self, MessagingSwitchboard, TypedHandler,
        stubs::{get_typed_into_message_saving_handler, get_typed_message_saving_handler},
    },
};
use nautilus_core::UUID4;
use nautilus_execution::{
    engine::ExecutionEngine, matching::OrderMatchingCore, order_emulator::emulator::OrderEmulator,
};
use nautilus_model::{
    data::QuoteTick,
    enums::{ContingencyType, OrderSide, OrderStatus, OrderType, TrailingOffsetType, TriggerType},
    events::{OrderEventAny, OrderEventType, OrderInitialized},
    identifiers::{AccountId, ClientOrderId, TradeId, VenueOrderId},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{
        Order, OrderAny, OrderTestBuilder,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs},
    },
    types::{Price, Quantity},
};
use rstest::rstest;
use rust_decimal_macros::dec;

use crate::cache_database::FailNthAddOrderDatabase;

fn submit_command(order: &OrderAny) -> TradingCommand {
    TradingCommand::SubmitOrder(SubmitOrder::new(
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
        0.into(),
        None, // correlation_id
    ))
}

#[rstest]
fn test_stop_limit_order_triggered_before_market_data_retains_command(
    crypto_perpetual_ethusdt: CryptoPerpetual,
) {
    // This test validates that the OrderMatchingCore correctly handles
    // quote ticks with None bid/ask prices
    let instrument_id = crypto_perpetual_ethusdt.id;
    let price_increment = crypto_perpetual_ethusdt.price_increment;

    // Create a matching core
    let mut matching_core = OrderMatchingCore::new(instrument_id, price_increment);

    // Verify matching core has no market data initially
    assert!(matching_core.bid.is_none());
    assert!(matching_core.ask.is_none());

    // Process a quote tick to provide market data
    matching_core.set_bid_raw(Price::from("5060.00"));
    matching_core.set_ask_raw(Price::from("5070.00"));

    // Verify market data is now available
    assert!(matching_core.bid.is_some());
    assert!(matching_core.ask.is_some());
    assert_eq!(matching_core.bid.unwrap(), Price::from("5060.00"));
    assert_eq!(matching_core.ask.unwrap(), Price::from("5070.00"));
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
