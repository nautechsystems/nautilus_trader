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

use std::fmt::Display;

use nautilus_core::{UUID4, UnixNanos};
use serde::{Deserialize, Serialize};
use ustr::Ustr;

use super::{OrderEvent, OrderEventType};
use crate::{
    events::{
        OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDenied,
        OrderEmulated, OrderExpired, OrderFillVoided, OrderFilled, OrderInitialized,
        OrderModifyDenied, OrderModifyRejected, OrderPendingCancel, OrderPendingUpdate,
        OrderRejected, OrderReleased, OrderSubmitted, OrderTriggered, OrderUpdated,
    },
    identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId, TraderId, VenueOrderId},
};

/// Wraps an `OrderEvent` allowing polymorphism.
#[allow(
    clippy::large_enum_variant,
    reason = "lint fires only with high-precision feature"
)]
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OrderEventAny {
    Initialized(OrderInitialized),
    Denied(OrderDenied),
    Emulated(OrderEmulated),
    Released(OrderReleased),
    Submitted(OrderSubmitted),
    Accepted(OrderAccepted),
    Rejected(OrderRejected),
    Canceled(OrderCanceled),
    Expired(OrderExpired),
    Triggered(OrderTriggered),
    PendingUpdate(OrderPendingUpdate),
    PendingCancel(OrderPendingCancel),
    ModifyDenied(OrderModifyDenied),
    ModifyRejected(OrderModifyRejected),
    CancelDenied(OrderCancelDenied),
    CancelRejected(OrderCancelRejected),
    Updated(OrderUpdated),
    Filled(OrderFilled),
    FillVoided(OrderFillVoided),
}

impl OrderEventAny {
    #[must_use]
    pub fn into_boxed(self) -> Box<dyn OrderEvent> {
        match self {
            Self::Initialized(event) => Box::new(event),
            Self::Denied(event) => Box::new(event),
            Self::Emulated(event) => Box::new(event),
            Self::Released(event) => Box::new(event),
            Self::Submitted(event) => Box::new(event),
            Self::Accepted(event) => Box::new(event),
            Self::Rejected(event) => Box::new(event),
            Self::Canceled(event) => Box::new(event),
            Self::Expired(event) => Box::new(event),
            Self::Triggered(event) => Box::new(event),
            Self::PendingUpdate(event) => Box::new(event),
            Self::PendingCancel(event) => Box::new(event),
            Self::ModifyDenied(event) => Box::new(event),
            Self::ModifyRejected(event) => Box::new(event),
            Self::CancelDenied(event) => Box::new(event),
            Self::CancelRejected(event) => Box::new(event),
            Self::Updated(event) => Box::new(event),
            Self::Filled(event) => Box::new(event),
            Self::FillVoided(event) => Box::new(event),
        }
    }

    #[must_use]
    pub fn event_type(&self) -> OrderEventType {
        match self {
            Self::Initialized(_) => OrderEventType::Initialized,
            Self::Denied(_) => OrderEventType::Denied,
            Self::Emulated(_) => OrderEventType::Emulated,
            Self::Released(_) => OrderEventType::Released,
            Self::Submitted(_) => OrderEventType::Submitted,
            Self::Accepted(_) => OrderEventType::Accepted,
            Self::Rejected(_) => OrderEventType::Rejected,
            Self::Canceled(_) => OrderEventType::Canceled,
            Self::Expired(_) => OrderEventType::Expired,
            Self::Triggered(_) => OrderEventType::Triggered,
            Self::PendingUpdate(_) => OrderEventType::PendingUpdate,
            Self::PendingCancel(_) => OrderEventType::PendingCancel,
            Self::ModifyDenied(_) => OrderEventType::ModifyDenied,
            Self::ModifyRejected(_) => OrderEventType::ModifyRejected,
            Self::CancelDenied(_) => OrderEventType::CancelDenied,
            Self::CancelRejected(_) => OrderEventType::CancelRejected,
            Self::Updated(_) => OrderEventType::Updated,
            Self::Filled(_) => OrderEventType::Filled,
            Self::FillVoided(_) => OrderEventType::FillVoided,
        }
    }

    #[must_use]
    pub fn trader_id(&self) -> TraderId {
        match self {
            Self::Initialized(event) => event.trader_id,
            Self::Denied(event) => event.trader_id,
            Self::Emulated(event) => event.trader_id,
            Self::Released(event) => event.trader_id,
            Self::Submitted(event) => event.trader_id,
            Self::Accepted(event) => event.trader_id,
            Self::Rejected(event) => event.trader_id,
            Self::Canceled(event) => event.trader_id,
            Self::Expired(event) => event.trader_id,
            Self::Triggered(event) => event.trader_id,
            Self::PendingUpdate(event) => event.trader_id,
            Self::PendingCancel(event) => event.trader_id,
            Self::ModifyDenied(event) => event.trader_id,
            Self::ModifyRejected(event) => event.trader_id,
            Self::CancelDenied(event) => event.trader_id,
            Self::CancelRejected(event) => event.trader_id,
            Self::Updated(event) => event.trader_id,
            Self::Filled(event) => event.trader_id,
            Self::FillVoided(event) => event.trader_id,
        }
    }

    #[must_use]
    pub fn client_order_id(&self) -> ClientOrderId {
        match self {
            Self::Initialized(event) => event.client_order_id,
            Self::Denied(event) => event.client_order_id,
            Self::Emulated(event) => event.client_order_id,
            Self::Released(event) => event.client_order_id,
            Self::Submitted(event) => event.client_order_id,
            Self::Accepted(event) => event.client_order_id,
            Self::Rejected(event) => event.client_order_id,
            Self::Canceled(event) => event.client_order_id,
            Self::Expired(event) => event.client_order_id,
            Self::Triggered(event) => event.client_order_id,
            Self::PendingUpdate(event) => event.client_order_id,
            Self::PendingCancel(event) => event.client_order_id,
            Self::ModifyDenied(event) => event.client_order_id,
            Self::ModifyRejected(event) => event.client_order_id,
            Self::CancelDenied(event) => event.client_order_id,
            Self::CancelRejected(event) => event.client_order_id,
            Self::Updated(event) => event.client_order_id,
            Self::Filled(event) => event.client_order_id,
            Self::FillVoided(event) => event.client_order_id,
        }
    }

    #[must_use]
    pub fn with_client_order_id(mut self, client_order_id: ClientOrderId) -> Self {
        match &mut self {
            Self::Initialized(event) => event.client_order_id = client_order_id,
            Self::Denied(event) => event.client_order_id = client_order_id,
            Self::Emulated(event) => event.client_order_id = client_order_id,
            Self::Released(event) => event.client_order_id = client_order_id,
            Self::Submitted(event) => event.client_order_id = client_order_id,
            Self::Accepted(event) => event.client_order_id = client_order_id,
            Self::Rejected(event) => event.client_order_id = client_order_id,
            Self::Canceled(event) => event.client_order_id = client_order_id,
            Self::Expired(event) => event.client_order_id = client_order_id,
            Self::Triggered(event) => event.client_order_id = client_order_id,
            Self::PendingUpdate(event) => event.client_order_id = client_order_id,
            Self::PendingCancel(event) => event.client_order_id = client_order_id,
            Self::ModifyDenied(event) => event.client_order_id = client_order_id,
            Self::ModifyRejected(event) => event.client_order_id = client_order_id,
            Self::CancelDenied(event) => event.client_order_id = client_order_id,
            Self::CancelRejected(event) => event.client_order_id = client_order_id,
            Self::Updated(event) => event.client_order_id = client_order_id,
            Self::Filled(event) => event.client_order_id = client_order_id,
            Self::FillVoided(event) => event.client_order_id = client_order_id,
        }

        self
    }

    #[must_use]
    pub fn venue_order_id(&self) -> Option<VenueOrderId> {
        match self {
            Self::Initialized(event) => event.venue_order_id(),
            Self::Denied(event) => event.venue_order_id(),
            Self::Emulated(event) => event.venue_order_id(),
            Self::Released(event) => event.venue_order_id(),
            Self::Submitted(event) => event.venue_order_id(),
            Self::Accepted(event) => event.venue_order_id(),
            Self::Rejected(event) => event.venue_order_id(),
            Self::Canceled(event) => event.venue_order_id(),
            Self::Expired(event) => event.venue_order_id(),
            Self::Triggered(event) => event.venue_order_id(),
            Self::PendingUpdate(event) => event.venue_order_id(),
            Self::PendingCancel(event) => event.venue_order_id(),
            Self::ModifyDenied(event) => event.venue_order_id(),
            Self::ModifyRejected(event) => event.venue_order_id(),
            Self::CancelDenied(event) => event.venue_order_id(),
            Self::CancelRejected(event) => event.venue_order_id(),
            Self::Updated(event) => event.venue_order_id(),
            Self::Filled(event) => event.venue_order_id(),
            Self::FillVoided(event) => event.venue_order_id(),
        }
    }

    #[must_use]
    pub fn account_id(&self) -> Option<AccountId> {
        match self {
            Self::Initialized(event) => event.account_id(),
            Self::Denied(event) => event.account_id(),
            Self::Emulated(event) => event.account_id(),
            Self::Released(event) => event.account_id(),
            Self::Submitted(event) => event.account_id(),
            Self::Accepted(event) => event.account_id(),
            Self::Rejected(event) => event.account_id(),
            Self::Canceled(event) => event.account_id(),
            Self::Expired(event) => event.account_id(),
            Self::Triggered(event) => event.account_id(),
            Self::PendingUpdate(event) => event.account_id(),
            Self::PendingCancel(event) => event.account_id(),
            Self::ModifyDenied(event) => event.account_id(),
            Self::ModifyRejected(event) => event.account_id(),
            Self::CancelDenied(event) => event.account_id(),
            Self::CancelRejected(event) => event.account_id(),
            Self::Updated(event) => event.account_id(),
            Self::Filled(event) => event.account_id(),
            Self::FillVoided(event) => event.account_id(),
        }
    }

    #[must_use]
    pub fn instrument_id(&self) -> InstrumentId {
        match self {
            Self::Initialized(event) => event.instrument_id(),
            Self::Denied(event) => event.instrument_id(),
            Self::Emulated(event) => event.instrument_id(),
            Self::Released(event) => event.instrument_id(),
            Self::Submitted(event) => event.instrument_id(),
            Self::Accepted(event) => event.instrument_id(),
            Self::Rejected(event) => event.instrument_id(),
            Self::Canceled(event) => event.instrument_id(),
            Self::Expired(event) => event.instrument_id(),
            Self::Triggered(event) => event.instrument_id(),
            Self::PendingUpdate(event) => event.instrument_id(),
            Self::PendingCancel(event) => event.instrument_id(),
            Self::ModifyDenied(event) => event.instrument_id(),
            Self::ModifyRejected(event) => event.instrument_id(),
            Self::CancelDenied(event) => event.instrument_id(),
            Self::CancelRejected(event) => event.instrument_id(),
            Self::Updated(event) => event.instrument_id(),
            Self::Filled(event) => event.instrument_id(),
            Self::FillVoided(event) => event.instrument_id(),
        }
    }

    #[must_use]
    pub fn strategy_id(&self) -> StrategyId {
        match self {
            Self::Initialized(event) => event.strategy_id,
            Self::Denied(event) => event.strategy_id,
            Self::Emulated(event) => event.strategy_id,
            Self::Released(event) => event.strategy_id,
            Self::Submitted(event) => event.strategy_id,
            Self::Accepted(event) => event.strategy_id,
            Self::Rejected(event) => event.strategy_id,
            Self::Canceled(event) => event.strategy_id,
            Self::Expired(event) => event.strategy_id,
            Self::Triggered(event) => event.strategy_id,
            Self::PendingUpdate(event) => event.strategy_id,
            Self::PendingCancel(event) => event.strategy_id,
            Self::ModifyDenied(event) => event.strategy_id,
            Self::ModifyRejected(event) => event.strategy_id,
            Self::CancelDenied(event) => event.strategy_id,
            Self::CancelRejected(event) => event.strategy_id,
            Self::Updated(event) => event.strategy_id,
            Self::Filled(event) => event.strategy_id,
            Self::FillVoided(event) => event.strategy_id,
        }
    }

    #[must_use]
    pub fn ts_event(&self) -> UnixNanos {
        match self {
            Self::Initialized(event) => event.ts_event,
            Self::Denied(event) => event.ts_event,
            Self::Emulated(event) => event.ts_event,
            Self::Released(event) => event.ts_event,
            Self::Submitted(event) => event.ts_event,
            Self::Accepted(event) => event.ts_event,
            Self::Rejected(event) => event.ts_event,
            Self::Canceled(event) => event.ts_event,
            Self::Expired(event) => event.ts_event,
            Self::Triggered(event) => event.ts_event,
            Self::PendingUpdate(event) => event.ts_event,
            Self::PendingCancel(event) => event.ts_event,
            Self::ModifyDenied(event) => event.ts_event,
            Self::ModifyRejected(event) => event.ts_event,
            Self::CancelDenied(event) => event.ts_event,
            Self::CancelRejected(event) => event.ts_event,
            Self::Updated(event) => event.ts_event,
            Self::Filled(event) => event.ts_event,
            Self::FillVoided(event) => event.ts_event,
        }
    }

    #[must_use]
    pub fn message(&self) -> Option<Ustr> {
        match self {
            Self::Initialized(_) => None,
            Self::Denied(event) => Some(event.reason),
            Self::Emulated(_) => None,
            Self::Released(_) => None,
            Self::Submitted(_) => None,
            Self::Accepted(_) => None,
            Self::Rejected(event) => Some(event.reason),
            Self::Canceled(_) => None,
            Self::Expired(_) => None,
            Self::Triggered(_) => None,
            Self::PendingUpdate(_) => None,
            Self::PendingCancel(_) => None,
            Self::ModifyDenied(event) => Some(event.reason),
            Self::ModifyRejected(event) => Some(event.reason),
            Self::CancelDenied(event) => Some(event.reason),
            Self::CancelRejected(event) => Some(event.reason),
            Self::Updated(_) => None,
            Self::Filled(_) => None,
            Self::FillVoided(event) => event.reason,
        }
    }

    #[must_use]
    pub fn event_id(&self) -> UUID4 {
        match self {
            Self::Initialized(event) => event.event_id,
            Self::Denied(event) => event.event_id,
            Self::Emulated(event) => event.event_id,
            Self::Released(event) => event.event_id,
            Self::Submitted(event) => event.event_id,
            Self::Accepted(event) => event.event_id,
            Self::Rejected(event) => event.event_id,
            Self::Canceled(event) => event.event_id,
            Self::Expired(event) => event.event_id,
            Self::Triggered(event) => event.event_id,
            Self::PendingUpdate(event) => event.event_id,
            Self::PendingCancel(event) => event.event_id,
            Self::ModifyDenied(event) => event.event_id,
            Self::ModifyRejected(event) => event.event_id,
            Self::CancelDenied(event) => event.event_id,
            Self::CancelRejected(event) => event.event_id,
            Self::Updated(event) => event.event_id,
            Self::Filled(event) => event.event_id,
            Self::FillVoided(event) => event.event_id,
        }
    }

    #[must_use]
    pub fn causation_id(&self) -> Option<UUID4> {
        match self {
            Self::Initialized(event) => event.causation_id,
            Self::Denied(event) => event.causation_id,
            Self::Emulated(event) => event.causation_id,
            Self::Released(event) => event.causation_id,
            Self::Submitted(event) => event.causation_id,
            Self::Accepted(event) => event.causation_id,
            Self::Rejected(event) => event.causation_id,
            Self::Canceled(event) => event.causation_id,
            Self::Expired(event) => event.causation_id,
            Self::Triggered(event) => event.causation_id,
            Self::PendingUpdate(event) => event.causation_id,
            Self::PendingCancel(event) => event.causation_id,
            Self::ModifyDenied(event) => event.causation_id,
            Self::ModifyRejected(event) => event.causation_id,
            Self::CancelDenied(event) => event.causation_id,
            Self::CancelRejected(event) => event.causation_id,
            Self::Updated(event) => event.causation_id,
            Self::Filled(event) => event.causation_id,
            Self::FillVoided(event) => event.causation_id,
        }
    }
}

/// Converts an `OrderEventAny` into an `OrderFilled`.
///
/// # Panics
///
/// Panics if `event` is not a `Filled` variant.
impl From<OrderEventAny> for OrderFilled {
    #[inline]
    fn from(event: OrderEventAny) -> Self {
        match event {
            OrderEventAny::Filled(event) => event,
            _ => panic!("Invalid `OrderEventAny` not `OrderFilled`, was {event:?}"),
        }
    }
}

impl Display for OrderEventAny {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Initialized(e) => write!(f, "{e}"),
            Self::Denied(e) => write!(f, "{e}"),
            Self::Emulated(e) => write!(f, "{e}"),
            Self::Released(e) => write!(f, "{e}"),
            Self::Submitted(e) => write!(f, "{e}"),
            Self::Accepted(e) => write!(f, "{e}"),
            Self::Rejected(e) => write!(f, "{e}"),
            Self::Canceled(e) => write!(f, "{e}"),
            Self::Expired(e) => write!(f, "{e}"),
            Self::Triggered(e) => write!(f, "{e}"),
            Self::PendingUpdate(e) => write!(f, "{e}"),
            Self::PendingCancel(e) => write!(f, "{e}"),
            Self::ModifyDenied(e) => write!(f, "{e}"),
            Self::ModifyRejected(e) => write!(f, "{e}"),
            Self::CancelDenied(e) => write!(f, "{e}"),
            Self::CancelRejected(e) => write!(f, "{e}"),
            Self::Updated(e) => write!(f, "{e}"),
            Self::Filled(e) => write!(f, "{e}"),
            Self::FillVoided(e) => write!(f, "{e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::OrderEventAny;
    use crate::events::{OrderAccepted, OrderFilled, order::stubs::*};

    #[rstest]
    fn test_from_order_event_any_to_filled(order_filled: OrderFilled) {
        let expected_trade_id = order_filled.trade_id;
        let event = OrderEventAny::Filled(order_filled);
        let filled: OrderFilled = event.into();
        assert_eq!(filled.trade_id, expected_trade_id);
    }

    #[rstest]
    #[should_panic(expected = "Invalid `OrderEventAny` not `OrderFilled`")]
    fn test_from_order_event_any_to_filled_panics_on_wrong_variant(order_accepted: OrderAccepted) {
        let event = OrderEventAny::Accepted(order_accepted);
        let _filled: OrderFilled = event.into();
    }

    #[rstest]
    fn test_display_delegates_to_inner(order_filled: OrderFilled) {
        let inner_display = format!("{order_filled}");
        let event = OrderEventAny::Filled(order_filled);
        assert_eq!(format!("{event}"), inner_display);
    }
}
