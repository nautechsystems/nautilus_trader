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
    messages::{
        data::DataCommand,
        execution::{SubmitOrder, TradingCommand},
    },
    msgbus::{
        self, MessagingSwitchboard, TypedHandler, TypedIntoHandler,
        stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
        switchboard::get_order_canceled_topic,
    },
};
use nautilus_core::UUID4;
use nautilus_model::{
    data::{QuoteTick, TradeTick},
    enums::{AggressorSide, ContingencyType, OrderSide, OrderStatus, OrderType, TriggerType},
    events::{OrderEmulated, OrderEventAny, OrderFilled},
    identifiers::{ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, TraderId},
    instruments::{CryptoPerpetual, Instrument, InstrumentAny, stubs::crypto_perpetual_ethusdt},
    orders::{Order, OrderAny, OrderTestBuilder, stubs::OrderFilledTestBuilder},
    types::{Price, Quantity},
};
use rstest::fixture;
use ustr::Ustr;

use super::OrderEmulator;

#[fixture]
pub(super) fn instrument() -> CryptoPerpetual {
    crypto_perpetual_ethusdt()
}

#[expect(clippy::type_complexity)]
pub(super) fn create_emulator() -> (
    Rc<RefCell<dyn Clock>>,
    Rc<RefCell<Cache>>,
    Rc<RefCell<OrderEmulator>>,
) {
    let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
    let cache = Rc::new(RefCell::new(Cache::new(None, None)));

    let emulator = Rc::new(RefCell::new(OrderEmulator::new(
        clock.clone(),
        cache.clone(),
    )));

    OrderEmulator::register_msgbus_handlers(&emulator);

    (clock, cache, emulator)
}

pub(super) fn create_stop_market_order(
    instrument: &CryptoPerpetual,
    trigger: TriggerType,
) -> OrderAny {
    OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .trigger_price(Price::from("5100.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(trigger)
        .build()
}

pub(super) fn create_submit_order(instrument: &CryptoPerpetual, order: &OrderAny) -> SubmitOrder {
    SubmitOrder::new(
        TraderId::from("TRADER-001"),
        None,
        StrategyId::from("STRATEGY-001"),
        instrument.id(),
        order.client_order_id(),
        order.init_event().clone(),
        None,
        None,
        None,
        UUID4::new(),
        0.into(),
        None, // correlation_id
        None, // causation_id
    )
}

pub(super) fn create_quote_tick(instrument: &CryptoPerpetual, bid: &str, ask: &str) -> QuoteTick {
    QuoteTick::new(
        instrument.id(),
        Price::from(bid),
        Price::from(ask),
        Quantity::from(10),
        Quantity::from(10),
        0.into(),
        0.into(),
    )
}

pub(super) fn create_trade_tick(instrument: &CryptoPerpetual, price: &str) -> TradeTick {
    TradeTick::new(
        instrument.id(),
        Price::from(price),
        Quantity::from(1),
        AggressorSide::Buy,
        TradeId::from("T-001"),
        0.into(),
        0.into(),
    )
}

pub(super) fn add_instrument_to_cache(cache: &Rc<RefCell<Cache>>, instrument: &CryptoPerpetual) {
    cache
        .borrow_mut()
        .add_instrument(InstrumentAny::CryptoPerpetual(instrument.clone()))
        .unwrap();
}

pub(super) fn register_risk_event_handler(
    id: &str,
) -> TypedIntoMessageSavingHandler<OrderEventAny> {
    let (handler, saving_handler) =
        get_typed_into_message_saving_handler::<OrderEventAny>(Some(Ustr::from(id)));
    msgbus::register_order_event_endpoint(MessagingSwitchboard::risk_engine_process(), handler);
    saving_handler
}

pub(super) fn register_exec_event_handler(
    cache: Rc<RefCell<Cache>>,
    id: &str,
) -> TypedIntoMessageSavingHandler<OrderEventAny> {
    let messages = Rc::new(RefCell::new(Vec::new()));
    let messages_for_handler = messages.clone();
    msgbus::register_order_event_endpoint(
        MessagingSwitchboard::exec_engine_process(),
        TypedIntoHandler::from(move |event: OrderEventAny| {
            cache.borrow_mut().update_order(&event).unwrap();
            messages_for_handler.borrow_mut().push(event);
        }),
    );

    TypedIntoMessageSavingHandler::new_with_messages(Some(Ustr::from(id)), messages)
}

pub(super) fn register_portfolio_event_handler(
    id: &str,
) -> TypedIntoMessageSavingHandler<OrderEventAny> {
    let (handler, saving_handler) =
        get_typed_into_message_saving_handler::<OrderEventAny>(Some(Ustr::from(id)));
    msgbus::register_order_event_endpoint(MessagingSwitchboard::portfolio_update_order(), handler);
    saving_handler
}

pub(super) fn register_data_command_handler(
    id: &str,
) -> TypedIntoMessageSavingHandler<DataCommand> {
    let (handler, saving_handler) =
        get_typed_into_message_saving_handler::<DataCommand>(Some(Ustr::from(id)));
    msgbus::register_data_command_endpoint(
        MessagingSwitchboard::data_engine_queue_execute(),
        handler,
    );
    saving_handler
}

pub(super) fn subscribe_order_topic(
    strategy_id: StrategyId,
) -> (TypedHandler<OrderEventAny>, Rc<RefCell<Vec<OrderEventAny>>>) {
    let events = Rc::new(RefCell::new(Vec::new()));

    let handler = TypedHandler::from({
        let events = events.clone();
        move |event: &OrderEventAny| {
            events.borrow_mut().push(event.clone());
        }
    });

    msgbus::subscribe_order_events(
        format!("events.order.{strategy_id}").into(),
        handler.clone(),
        None,
    );
    (handler, events)
}

pub(super) fn subscribe_order_cancel_topic(
    instrument_id: InstrumentId,
) -> (TypedHandler<OrderEventAny>, Rc<RefCell<Vec<OrderEventAny>>>) {
    let events = Rc::new(RefCell::new(Vec::new()));

    let handler = TypedHandler::from({
        let events = events.clone();
        move |event: &OrderEventAny| {
            events.borrow_mut().push(event.clone());
        }
    });

    msgbus::subscribe_order_events(
        get_order_canceled_topic(instrument_id).into(),
        handler.clone(),
        None,
    );
    (handler, events)
}

pub(super) fn register_risk_command_handler(
    id: &str,
) -> TypedIntoMessageSavingHandler<TradingCommand> {
    let (handler, saving_handler) =
        get_typed_into_message_saving_handler::<TradingCommand>(Some(Ustr::from(id)));
    msgbus::register_trading_command_endpoint(
        MessagingSwitchboard::risk_engine_queue_execute(),
        handler,
    );
    saving_handler
}

pub(super) fn submit_to_emulator(
    cache: &Rc<RefCell<Cache>>,
    emulator: &Rc<RefCell<OrderEmulator>>,
    instrument: &CryptoPerpetual,
    order: &OrderAny,
) {
    let command = create_submit_order(instrument, order);
    cache
        .borrow_mut()
        .add_order(order.clone(), None, None, false)
        .unwrap();
    emulator
        .borrow_mut()
        .cache_submit_order_command(command.clone());
    emulator.borrow_mut().handle_submit_order(&command);
}

pub(super) fn cache_emulated_oto_pair(
    cache: &mut Cache,
    instrument: &InstrumentAny,
    position_id: PositionId,
    update_fill: impl FnOnce(&mut OrderFilled),
) -> (ClientOrderId, ClientOrderId) {
    let parent_id = ClientOrderId::from("O-PARENT");
    let child_id = ClientOrderId::from("O-CHILD");
    let mut parent = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(parent_id)
        .side(OrderSide::Buy)
        .price(Price::from("5000.00"))
        .quantity(Quantity::from(1))
        .contingency_type(ContingencyType::Oto)
        .linked_order_ids(vec![child_id])
        .submit(true)
        .build();

    let OrderEventAny::Filled(mut fill) = OrderFilledTestBuilder::new(&parent, instrument)
        .trade_id(TradeId::from("T-OPEN"))
        .position_id(position_id)
        .last_px(Price::from("5000.00"))
        .ts_event(1.into())
        .build()
    else {
        unreachable!()
    };

    update_fill(&mut fill);

    let parent_position_id = fill.position_id;
    parent.apply(OrderEventAny::Filled(fill)).unwrap();
    let mut child = OrderTestBuilder::new(OrderType::StopMarket)
        .instrument_id(instrument.id())
        .client_order_id(child_id)
        .side(OrderSide::Sell)
        .trigger_price(Price::from("4900.00"))
        .quantity(Quantity::from(1))
        .emulation_trigger(TriggerType::BidAsk)
        .parent_order_id(parent_id)
        .reduce_only(true)
        .build();

    let emulated = OrderEmulated::new(
        child.trader_id(),
        child.strategy_id(),
        child.instrument_id(),
        child_id,
        UUID4::new(),
        0.into(),
        0.into(),
        None,
    );

    child.apply(OrderEventAny::Emulated(emulated)).unwrap();
    let position_id = (!instrument.is_spread()).then_some(position_id);
    cache.add_instrument(instrument.clone()).unwrap();
    cache
        .add_order(parent, position_id.and(parent_position_id), None, false)
        .unwrap();
    cache.add_order(child, position_id, None, false).unwrap();
    (parent_id, child_id)
}

pub(super) fn assert_emulated_oto_recovery(
    cache: &Rc<RefCell<Cache>>,
    emulator: &Rc<RefCell<OrderEmulator>>,
    instrument_id: InstrumentId,
    child_id: ClientOrderId,
    expected_status: OrderStatus,
) {
    let cache = cache.borrow();
    let child = cache.order_ref(&child_id).unwrap();
    assert_eq!(child.status(), expected_status);

    let is_emulated = expected_status == OrderStatus::Emulated;
    assert_eq!(cache.is_order_emulated(&child_id), is_emulated);
    assert_eq!(
        emulator
            .borrow()
            .get_matching_core(&instrument_id)
            .is_some_and(|core| core.order_exists(child_id)),
        is_emulated,
    );
}
