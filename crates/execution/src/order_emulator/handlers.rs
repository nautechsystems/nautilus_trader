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

use std::{any::Any, collections::VecDeque};

use nautilus_common::{messages::execution::TradingCommand, msgbus::Handler};
use nautilus_core::WeakCell;
use nautilus_model::events::OrderEventAny;
use ustr::Ustr;

use super::{PendingMessage, emulator::OrderEmulator};

#[derive(Debug)]
pub struct OrderEmulatorExecuteHandler {
    id: Ustr,
    emulator: WeakCell<OrderEmulator>,
}

impl OrderEmulatorExecuteHandler {
    #[inline]
    #[must_use]
    pub const fn new(id: Ustr, emulator: WeakCell<OrderEmulator>) -> Self {
        Self { id, emulator }
    }
}

impl Handler<dyn Any> for OrderEmulatorExecuteHandler {
    fn id(&self) -> Ustr {
        self.id
    }

    fn handle(&self, msg: &dyn Any) {
        if let Some(emulator) = self.emulator.upgrade() {
            if let Some(command) = msg.downcast_ref::<TradingCommand>() {
                emulator.borrow_mut().execute(command.clone());
            } else {
                log::error!("OrderEmulator received unexpected message type");
            }
        }
    }
}

#[derive(Debug)]
pub struct OrderEmulatorOnEventHandler {
    id: Ustr,
    emulator: WeakCell<OrderEmulator>,
    pending_messages: WeakCell<VecDeque<PendingMessage>>,
}

impl OrderEmulatorOnEventHandler {
    #[inline]
    #[must_use]
    pub(crate) const fn new(
        id: Ustr,
        emulator: WeakCell<OrderEmulator>,
        pending_messages: WeakCell<VecDeque<PendingMessage>>,
    ) -> Self {
        Self {
            id,
            emulator,
            pending_messages,
        }
    }
}

impl Handler<OrderEventAny> for OrderEmulatorOnEventHandler {
    fn id(&self) -> Ustr {
        self.id
    }

    fn handle(&self, event: &OrderEventAny) {
        let Some(emulator) = self.emulator.upgrade() else {
            return;
        };

        if let Ok(mut emulator) = emulator.try_borrow_mut() {
            emulator.on_event(event);
            return;
        }

        // The emulator published this event while handling another
        // call; defer it so contingency handling is not dropped.
        let Some(pending) = self.pending_messages.upgrade() else {
            return;
        };

        let message = PendingMessage::Event(Box::new(event.clone()));
        let mut pending = pending.borrow_mut();

        // Denial must cancel linked orders before queued callbacks can release them
        if matches!(event, OrderEventAny::Denied(_)) {
            pending.push_front(message);
        } else {
            pending.push_back(message);
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::VecDeque, rc::Rc};

    use nautilus_common::{cache::Cache, clock::VirtualClock, msgbus::Handler};
    use nautilus_core::{UUID4, WeakCell};
    use nautilus_model::{
        enums::{OrderSide, OrderType, TriggerType},
        events::{OrderCanceled, OrderDenied, OrderEventAny},
        identifiers::{ClientOrderId, InstrumentId, StrategyId, TraderId},
        orders::{Order, OrderTestBuilder},
        types::{Price, Quantity},
    };
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;

    #[rstest]
    fn test_on_event_handler_defers_reentrant_events_with_denied_first() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        let emulator = Rc::new(RefCell::new(OrderEmulator::new(clock, cache.clone())));
        let pending = Rc::new(RefCell::new(VecDeque::new()));

        let handler = OrderEmulatorOnEventHandler::new(
            Ustr::from("test-handler"),
            WeakCell::from(Rc::downgrade(&emulator)),
            WeakCell::from(Rc::downgrade(&pending)),
        );

        let trader_id = TraderId::from("TRADER-001");
        let strategy_id = StrategyId::from("STRATEGY-001");
        let instrument_id = InstrumentId::from("ETHUSDT-PERP.BINANCE");
        let canceled = OrderEventAny::Canceled(OrderCanceled::new(
            trader_id,
            strategy_id,
            instrument_id,
            ClientOrderId::from("O-CANCELED"),
            UUID4::new(),
            0.into(),
            0.into(),
            false,
            None,
            None,
            None,
            None,
        ));
        let denied = OrderEventAny::Denied(OrderDenied::new(
            trader_id,
            strategy_id,
            instrument_id,
            ClientOrderId::from("O-DENIED"),
            Ustr::from("risk denied"),
            UUID4::new(),
            0.into(),
            0.into(),
            None,
        ));

        {
            let _active_borrow = emulator.borrow_mut();
            handler.handle(&canceled);
            handler.handle(&denied);
        }

        let queued = pending.borrow();
        assert_eq!(queued.len(), 2);
        assert!(matches!(
            &queued[0],
            PendingMessage::Event(event) if matches!(event.as_ref(), OrderEventAny::Denied(e) if e.client_order_id == ClientOrderId::from("O-DENIED"))
        ));
        assert!(matches!(
            &queued[1],
            PendingMessage::Event(event) if matches!(event.as_ref(), OrderEventAny::Canceled(e) if e.client_order_id == ClientOrderId::from("O-CANCELED"))
        ));
        drop(queued);

        // When unborrowed, handle dispatches directly to OrderEmulator::on_event
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-DIRECT"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("5100.00"))
            .quantity(Quantity::from(1))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let direct_cancel = OrderEventAny::Canceled(OrderCanceled::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            UUID4::new(),
            0.into(),
            0.into(),
            false,
            None,
            None,
            None,
            None,
        ));
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        handler.handle(&direct_cancel);

        assert_eq!(pending.borrow().len(), 2);
    }
}
