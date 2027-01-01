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

use enum_dispatch::enum_dispatch;
use nautilus_core::{UUID4, UnixNanos};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::{
    FillTotals, Order, OrderCore, OrderError, limit::LimitOrder,
    limit_if_touched::LimitIfTouchedOrder, market::MarketOrder,
    market_if_touched::MarketIfTouchedOrder, market_to_limit::MarketToLimitOrder,
    stop_limit::StopLimitOrder, stop_market::StopMarketOrder,
    trailing_stop_limit::TrailingStopLimitOrder, trailing_stop_market::TrailingStopMarketOrder,
};
use crate::{
    enums::{LiquiditySide, OrderStatus},
    events::OrderEventAny,
    identifiers::OrderListId,
    types::{Price, Quantity},
};

/// Error returned when [`OrderAny::from_events`] cannot replay order events.
#[derive(Debug, Error)]
pub enum OrderReplayError {
    /// No events were supplied.
    #[error("No order events provided to create OrderAny")]
    EmptyInput,
    /// The first event was not an initialization event.
    #[error("First event must be `OrderInitialized`")]
    WrongFirstEvent,
    /// The initialization event could not be converted into an order.
    #[error("Invalid `OrderInitialized` event: {source}")]
    InvalidInitialization {
        /// The source order conversion error.
        #[source]
        source: OrderError,
    },
    /// A later event could not be applied to the initialized order.
    #[error("{source}")]
    ApplyFailed {
        /// The source event application error.
        #[source]
        source: OrderError,
    },
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[enum_dispatch(Order)]
pub enum OrderAny {
    Limit(LimitOrder),
    LimitIfTouched(LimitIfTouchedOrder),
    Market(MarketOrder),
    MarketIfTouched(MarketIfTouchedOrder),
    MarketToLimit(MarketToLimitOrder),
    StopLimit(StopLimitOrder),
    StopMarket(StopMarketOrder),
    TrailingStopLimit(TrailingStopLimitOrder),
    TrailingStopMarket(TrailingStopMarketOrder),
}

impl OrderAny {
    /// Creates a new [`OrderAny`] instance from the given `events`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The `events` is empty.
    /// - The first event is not `OrderInitialized`.
    /// - The initialization event violates an order invariant
    ///   (e.g. missing required price/trigger fields, invalid quantity, invalid TIF/expire combo).
    /// - Any subsequent event has an invalid state transition when applied to the order.
    pub fn from_events(events: Vec<OrderEventAny>) -> Result<Self, OrderReplayError> {
        let mut events = events.into_iter();
        let init = match events.next() {
            Some(OrderEventAny::Initialized(init)) => init,
            Some(_) => return Err(OrderReplayError::WrongFirstEvent),
            None => return Err(OrderReplayError::EmptyInput),
        };

        let mut order = Self::try_from(init)
            .map_err(|source| OrderReplayError::InvalidInitialization { source })?;

        for event in events {
            order
                .apply(event)
                .map_err(|source| OrderReplayError::ApplyFailed { source })?;
        }

        Ok(order)
    }

    /// Returns a reference to the [`crate::events::OrderInitialized`] event.
    ///
    /// This is always the first event in the order's event list (invariant).
    ///
    /// # Panics
    ///
    /// Panics if the first event is not `OrderInitialized` (violates invariant).
    #[must_use]
    pub fn init_event(&self) -> &crate::events::OrderInitialized {
        match self
            .events_ref()
            .first()
            .expect("Order invariant violated: no events")
        {
            OrderEventAny::Initialized(init) => init,
            _ => panic!("Order invariant violated: first event must be OrderInitialized"),
        }
    }

    /// Borrows the order events in application order.
    #[must_use]
    pub fn events_ref(&self) -> &[OrderEventAny] {
        self.core().events()
    }

    /// Returns the quantity and average price of trades executed at or before `ts`.
    ///
    /// Uses the latest price and void corrections for each trade.
    #[must_use]
    pub fn fill_totals_through(&self, ts: UnixNanos) -> (Quantity, Option<Decimal>) {
        if !self
            .events_ref()
            .iter()
            .any(|event| matches!(event, OrderEventAny::Filled(fill) if fill.ts_event > ts))
        {
            return (self.filled_qty(), self.avg_px());
        }

        let mut quantity = Quantity::zero(self.quantity().precision);
        let mut totals = FillTotals::default();

        for (ts_event, qty, price) in self.core().effective_fills() {
            if ts_event <= ts {
                quantity = quantity.saturating_add(qty);
                totals.add(qty.as_decimal(), price);
            }
        }

        (quantity, totals.average())
    }

    /// Returns the liquidity side for simulated matching, falling back to the order's recorded side.
    #[must_use]
    pub fn matching_liquidity_side(&self) -> Option<LiquiditySide> {
        let core = self.core();
        core.matching_liquidity_side.or(core.liquidity_side)
    }

    /// Sets the in-memory liquidity side for simulated matching.
    ///
    /// A new fill or a fill void clears the override.
    pub fn set_matching_liquidity_side(&mut self, liquidity_side: LiquiditySide) {
        self.core_mut().matching_liquidity_side = Some(liquidity_side);
    }

    /// Returns whether standalone venue fills determine this synthetic order's quantity.
    ///
    /// Each distinct fill can increase the quantity, including after the order is filled.
    /// Requires a never-submitted market order that reconciliation initialized with
    /// [`super::FILL_REPORT_ORDER_TAG`]; a user tag alone does not qualify.
    #[must_use]
    pub fn is_fill_report_order(&self) -> bool {
        matches!(self, Self::Market(order) if order.is_fill_report_order())
    }

    /// Assigns the order to the list identified by `id`.
    ///
    /// # Panics
    ///
    /// Panics if the order has no events or its first event is not `OrderInitialized`.
    pub fn set_order_list_id(&mut self, id: OrderListId) {
        let order = self.core_mut();
        let init = match order
            .events
            .first_mut()
            .expect("Order invariant violated: no events")
        {
            OrderEventAny::Initialized(init) => init,
            _ => panic!("Order invariant violated: first event must be OrderInitialized"),
        };

        order.order_list_id = Some(id);
        init.order_list_id = Some(id);
    }

    /// Returns the maximum fill quantity permitted by the confirmed quantity and any pending
    /// modification requests.
    #[must_use]
    pub fn pending_fill_quantity_limit(&self) -> Quantity {
        self.core().pending_fill_quantity_limit()
    }

    /// Normalizes a requested modification quantity for [`crate::events::OrderPendingUpdate`],
    /// keeping it when it differs from the confirmed quantity or when another update command is
    /// already pending.
    #[must_use]
    pub fn pending_update_quantity(&self, quantity: Option<Quantity>) -> Option<Quantity> {
        quantity.filter(|&qty| qty != self.quantity() || self.has_pending_update_command())
    }

    /// Returns the pending update command IDs resolved by an uncorrelated update to `quantity`,
    /// preserving `None` entries for pending updates recorded without a causation ID.
    #[doc(hidden)]
    #[must_use]
    pub fn resolved_pending_update_command_ids(&self, quantity: Quantity) -> Vec<Option<UUID4>> {
        self.core().resolved_pending_update_command_ids(quantity)
    }

    /// Returns the causation ID of the oldest pending update command, if recorded.
    #[doc(hidden)]
    #[must_use]
    pub fn oldest_pending_update_command_id(&self) -> Option<UUID4> {
        self.core().oldest_pending_update_command_id()
    }

    /// Returns the causation IDs of pending commands currently tracked on the order,
    /// optionally filtered by command status.
    #[doc(hidden)]
    #[must_use]
    pub fn pending_command_ids(&self, status: Option<OrderStatus>) -> Vec<UUID4> {
        self.core().pending_command_ids(status)
    }

    /// Returns whether any timed-out or superseded quantity upsizes remain awaiting a venue outcome.
    #[doc(hidden)]
    #[must_use]
    pub fn has_pending_quantity_upsizes(&self) -> bool {
        self.core().has_pending_quantity_upsizes()
    }

    fn core(&self) -> &OrderCore {
        match self {
            Self::Limit(order) => order,
            Self::LimitIfTouched(order) => order,
            Self::Market(order) => order,
            Self::MarketIfTouched(order) => order,
            Self::MarketToLimit(order) => order,
            Self::StopLimit(order) => order,
            Self::StopMarket(order) => order,
            Self::TrailingStopLimit(order) => order,
            Self::TrailingStopMarket(order) => order,
        }
    }

    fn core_mut(&mut self) -> &mut OrderCore {
        match self {
            Self::Limit(order) => order,
            Self::LimitIfTouched(order) => order,
            Self::Market(order) => order,
            Self::MarketIfTouched(order) => order,
            Self::MarketToLimit(order) => order,
            Self::StopLimit(order) => order,
            Self::StopMarket(order) => order,
            Self::TrailingStopLimit(order) => order,
            Self::TrailingStopMarket(order) => order,
        }
    }
}

impl PartialEq for OrderAny {
    fn eq(&self, other: &Self) -> bool {
        self.client_order_id() == other.client_order_id()
    }
}

impl Eq for OrderAny {}

impl Display for OrderAny {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Limit(order) => write!(f, "{order}"),
            Self::LimitIfTouched(order) => write!(f, "{order}"),
            Self::Market(order) => write!(f, "{order}"),
            Self::MarketIfTouched(order) => write!(f, "{order}"),
            Self::MarketToLimit(order) => write!(f, "{order}"),
            Self::StopLimit(order) => write!(f, "{order}"),
            Self::StopMarket(order) => write!(f, "{order}"),
            Self::TrailingStopLimit(order) => write!(f, "{order}"),
            Self::TrailingStopMarket(order) => write!(f, "{order}"),
        }
    }
}

impl TryFrom<OrderAny> for PassiveOrderAny {
    type Error = String;

    fn try_from(order: OrderAny) -> Result<Self, Self::Error> {
        match order {
            OrderAny::Limit(_) => Ok(Self::Limit(LimitOrderAny::try_from(order)?)),
            OrderAny::LimitIfTouched(_) => Ok(Self::Stop(StopOrderAny::try_from(order)?)),
            OrderAny::MarketIfTouched(_) => Ok(Self::Stop(StopOrderAny::try_from(order)?)),
            OrderAny::StopLimit(_) => Ok(Self::Stop(StopOrderAny::try_from(order)?)),
            OrderAny::StopMarket(_) => Ok(Self::Stop(StopOrderAny::try_from(order)?)),
            OrderAny::TrailingStopLimit(_) => Ok(Self::Stop(StopOrderAny::try_from(order)?)),
            OrderAny::TrailingStopMarket(_) => Ok(Self::Stop(StopOrderAny::try_from(order)?)),
            OrderAny::MarketToLimit(_) => Ok(Self::Limit(LimitOrderAny::try_from(order)?)),
            OrderAny::Market(_) => Ok(Self::Limit(LimitOrderAny::try_from(order)?)),
        }
    }
}

impl From<PassiveOrderAny> for OrderAny {
    fn from(order: PassiveOrderAny) -> Self {
        match order {
            PassiveOrderAny::Limit(order) => order.into(),
            PassiveOrderAny::Stop(order) => order.into(),
        }
    }
}

impl TryFrom<OrderAny> for StopOrderAny {
    type Error = String;

    fn try_from(order: OrderAny) -> Result<Self, Self::Error> {
        match order {
            OrderAny::LimitIfTouched(order) => Ok(Self::LimitIfTouched(order)),
            OrderAny::MarketIfTouched(order) => Ok(Self::MarketIfTouched(order)),
            OrderAny::StopLimit(order) => Ok(Self::StopLimit(order)),
            OrderAny::StopMarket(order) => Ok(Self::StopMarket(order)),
            OrderAny::TrailingStopLimit(order) => Ok(Self::TrailingStopLimit(order)),
            OrderAny::TrailingStopMarket(order) => Ok(Self::TrailingStopMarket(order)),
            _ => Err(format!(
                "Cannot convert {:?} order to StopOrderAny: order type does not have a stop/trigger price",
                order.order_type()
            )),
        }
    }
}

impl From<StopOrderAny> for OrderAny {
    fn from(order: StopOrderAny) -> Self {
        match order {
            StopOrderAny::LimitIfTouched(order) => Self::LimitIfTouched(order),
            StopOrderAny::MarketIfTouched(order) => Self::MarketIfTouched(order),
            StopOrderAny::StopLimit(order) => Self::StopLimit(order),
            StopOrderAny::StopMarket(order) => Self::StopMarket(order),
            StopOrderAny::TrailingStopLimit(order) => Self::TrailingStopLimit(order),
            StopOrderAny::TrailingStopMarket(order) => Self::TrailingStopMarket(order),
        }
    }
}

impl TryFrom<OrderAny> for LimitOrderAny {
    type Error = String;

    fn try_from(order: OrderAny) -> Result<Self, Self::Error> {
        match order {
            OrderAny::Limit(order) => Ok(Self::Limit(order)),
            OrderAny::MarketToLimit(order) => Ok(Self::MarketToLimit(order)),
            OrderAny::StopLimit(order) => Ok(Self::StopLimit(order)),
            OrderAny::TrailingStopLimit(order) => Ok(Self::TrailingStopLimit(order)),
            OrderAny::Market(order) => Ok(Self::MarketOrderWithProtection(order)),
            _ => Err(format!(
                "Cannot convert {:?} order to LimitOrderAny: order type does not have a limit price",
                order.order_type()
            )),
        }
    }
}

impl From<LimitOrderAny> for OrderAny {
    fn from(order: LimitOrderAny) -> Self {
        match order {
            LimitOrderAny::Limit(order) => Self::Limit(order),
            LimitOrderAny::MarketToLimit(order) => Self::MarketToLimit(order),
            LimitOrderAny::StopLimit(order) => Self::StopLimit(order),
            LimitOrderAny::TrailingStopLimit(order) => Self::TrailingStopLimit(order),
            LimitOrderAny::MarketOrderWithProtection(order) => Self::Market(order),
        }
    }
}

#[derive(Clone, Debug)]
#[enum_dispatch(Order)]
pub enum PassiveOrderAny {
    Limit(LimitOrderAny),
    Stop(StopOrderAny),
}

impl PassiveOrderAny {
    #[must_use]
    pub fn to_any(&self) -> OrderAny {
        match self {
            Self::Limit(order) => order.clone().into(),
            Self::Stop(order) => order.clone().into(),
        }
    }
}

impl PartialEq for PassiveOrderAny {
    fn eq(&self, rhs: &Self) -> bool {
        self.client_order_id() == rhs.client_order_id()
    }
}

#[derive(Clone, Debug)]
#[enum_dispatch(Order)]
pub enum LimitOrderAny {
    Limit(LimitOrder),
    MarketToLimit(MarketToLimitOrder),
    StopLimit(StopLimitOrder),
    TrailingStopLimit(TrailingStopLimitOrder),
    MarketOrderWithProtection(MarketOrder),
}

impl LimitOrderAny {
    /// Returns the limit price for this order.
    ///
    /// # Panics
    ///
    /// Panics if the `MarketToLimit` order price is not set.
    #[must_use]
    pub fn limit_px(&self) -> Price {
        match self {
            Self::Limit(order) => order.price,
            Self::MarketToLimit(order) => order.price.expect("MarketToLimit order price not set"),
            Self::StopLimit(order) => order.price,
            Self::TrailingStopLimit(order) => {
                order.price.expect("TrailingStopLimit order price not set")
            }
            Self::MarketOrderWithProtection(order) => {
                order.protection_price.expect("No price for order")
            }
        }
    }
}

impl PartialEq for LimitOrderAny {
    fn eq(&self, rhs: &Self) -> bool {
        self.client_order_id() == rhs.client_order_id()
    }
}

#[derive(Clone, Debug)]
#[enum_dispatch(Order)]
pub enum StopOrderAny {
    LimitIfTouched(LimitIfTouchedOrder),
    MarketIfTouched(MarketIfTouchedOrder),
    StopLimit(StopLimitOrder),
    StopMarket(StopMarketOrder),
    TrailingStopLimit(TrailingStopLimitOrder),
    TrailingStopMarket(TrailingStopMarketOrder),
}

impl StopOrderAny {
    /// Returns the activation price when set on an unactivated trailing stop, otherwise the stop
    /// trigger price.
    #[must_use]
    pub fn stop_px(&self) -> Option<Price> {
        match self {
            Self::LimitIfTouched(o) => Some(o.trigger_price),
            Self::MarketIfTouched(o) => Some(o.trigger_price),
            Self::StopLimit(o) => Some(o.trigger_price),
            Self::StopMarket(o) => Some(o.trigger_price),
            Self::TrailingStopLimit(o) => {
                if o.is_activated {
                    o.trigger_price
                } else {
                    o.activation_price.or(o.trigger_price)
                }
            }
            Self::TrailingStopMarket(o) => {
                if o.is_activated {
                    o.trigger_price
                } else {
                    o.activation_price.or(o.trigger_price)
                }
            }
        }
    }
}

impl PartialEq for StopOrderAny {
    fn eq(&self, rhs: &Self) -> bool {
        self.client_order_id() == rhs.client_order_id()
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::{UUID4, UnixNanos};
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        enums::{OrderSide, OrderType, TrailingOffsetType, TriggerType},
        events::{
            OrderEventAny, OrderInitialized, OrderUpdated, order::spec::OrderInitializedSpec,
        },
        identifiers::{AccountId, ClientOrderId, InstrumentId, StrategyId},
        orders::{OrderError, builder::OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Price, Quantity},
    };

    #[rstest]
    fn test_matching_liquidity_side_survives_clone_and_is_omitted_from_serialization() {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .price(Price::from("99.00"))
            .build();
        let before = serde_json::to_value(&order).unwrap();
        order.set_matching_liquidity_side(LiquiditySide::Maker);

        let clone = order.clone();
        let result = serde_json::to_value(&order).unwrap();
        let decoded: OrderAny = serde_json::from_value(result.clone()).unwrap();

        assert_eq!(clone.matching_liquidity_side(), Some(LiquiditySide::Maker));
        assert_eq!(order.liquidity_side(), Some(LiquiditySide::NoLiquiditySide));
        assert_eq!(result, before);
        assert_eq!(
            decoded.matching_liquidity_side(),
            Some(LiquiditySide::NoLiquiditySide)
        );
    }

    #[rstest]
    #[should_panic(expected = "Order invariant violated: first event must be OrderInitialized")]
    fn test_init_event_panics_when_first_event_is_not_initialized() {
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .build();

        let OrderAny::Market(inner) = &mut order else {
            panic!("expected a market order");
        };

        inner.events[0] =
            OrderEventAny::Denied(crate::events::order::spec::OrderDeniedSpec::builder().build());

        let _ = order.init_event();
    }

    #[rstest]
    fn test_order_any_equality() {
        // Create two orders with different types but same client_order_id
        let client_order_id = ClientOrderId::from("ORDER-001");

        let market_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .client_order_id(client_order_id)
            .build();

        let limit_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .price(Price::new(100.0, 2))
            .client_order_id(client_order_id)
            .build();

        // They should be equal because they have the same client_order_id
        assert_eq!(market_order, limit_order);
    }

    #[rstest]
    fn test_order_any_conversion_from_events() {
        // Create an OrderInitialized event
        let init_event = OrderInitializedSpec::builder()
            .order_type(OrderType::Market)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .build();

        // Create a vector of events
        let initialized = OrderEventAny::Initialized(init_event.clone());

        // Create OrderAny from events
        let mut order = OrderAny::from_events(vec![initialized.clone()]).unwrap();
        let submitted = TestOrderEventStubs::submitted(&order, AccountId::from("BINANCE-007"));
        order.apply(submitted.clone()).unwrap();

        // Verify the order was created properly
        assert_eq!(order.order_type(), OrderType::Market);
        assert_eq!(order.instrument_id(), init_event.instrument_id);
        assert_eq!(order.quantity(), init_event.quantity);
        assert_eq!(order.events_ref(), &[initialized, submitted]);
    }

    #[rstest]
    #[case::limit(OrderType::Limit)]
    #[case::limit_if_touched(OrderType::LimitIfTouched)]
    #[case::market(OrderType::Market)]
    #[case::market_if_touched(OrderType::MarketIfTouched)]
    #[case::market_to_limit(OrderType::MarketToLimit)]
    #[case::stop_limit(OrderType::StopLimit)]
    #[case::stop_market(OrderType::StopMarket)]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
    #[case::trailing_stop_market(OrderType::TrailingStopMarket)]
    fn test_set_order_list_id_updates_init_event_and_replay(#[case] order_type: OrderType) {
        let mut order = order_for_list_id_test(order_type);
        let init_before = order.init_event().clone();
        let event_count = order.event_count();
        let order_list_id = OrderListId::from("OL-SET-LIST-001");

        order.set_order_list_id(order_list_id);

        let mut expected_init = init_before;
        expected_init.order_list_id = Some(order_list_id);
        assert_eq!(order.order_list_id(), Some(order_list_id));
        assert_eq!(order.init_event(), &expected_init);
        assert_eq!(order.event_count(), event_count);

        let persisted_events: Vec<_> = order.events().into_iter().cloned().collect();
        assert_eq!(
            persisted_events,
            vec![OrderEventAny::Initialized(expected_init.clone())]
        );
        assert_eq!(order.events_ref(), persisted_events.as_slice());

        let replayed = OrderAny::from_events(persisted_events).unwrap();
        assert_eq!(replayed.order_list_id(), Some(order_list_id));
        assert_eq!(replayed.init_event(), &expected_init);
    }

    #[rstest]
    #[case::limit(OrderType::Limit)]
    #[case::limit_if_touched(OrderType::LimitIfTouched)]
    #[case::market(OrderType::Market)]
    #[case::market_if_touched(OrderType::MarketIfTouched)]
    #[case::market_to_limit(OrderType::MarketToLimit)]
    #[case::stop_limit(OrderType::StopLimit)]
    #[case::stop_market(OrderType::StopMarket)]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
    #[case::trailing_stop_market(OrderType::TrailingStopMarket)]
    fn test_order_any_from_events_preserves_init_metadata(
        #[case] order_type: OrderType,
        #[values(false, true)] reconciliation: bool,
        #[values(None, Some(UUID4::from("775e3ce7-e768-43ad-859a-14b42d8a4ab0")))]
        causation_id: Option<UUID4>,
    ) {
        let mut init = order_for_list_id_test(order_type).init_event().clone();
        init.ts_init = UnixNanos::from(987_654_321);
        init.reconciliation = reconciliation;
        init.causation_id = causation_id;

        let converted = OrderAny::try_from(init.clone()).unwrap();
        let order = OrderAny::from_events(vec![OrderEventAny::Initialized(init.clone())]).unwrap();

        assert_eq!(converted.init_event(), &init);
        assert_eq!(order.init_event(), &init);
        assert_eq!(converted.ts_init(), init.ts_event);
        assert_eq!(order.ts_init(), init.ts_event);
        assert_eq!(converted.ts_last(), init.ts_event);
        assert_eq!(order.ts_last(), init.ts_event);
    }

    fn assert_last_event_views(order: &OrderAny) {
        fn generic_last_event<T: Order + ?Sized>(order: &T) -> &OrderEventAny {
            order.last_event()
        }

        let events = order.events();
        let expected = *events.last().unwrap();
        assert!(std::ptr::eq(order.last_event(), expected));
        assert!(std::ptr::eq(generic_last_event(order), expected));

        let concrete: &dyn Order = match order {
            OrderAny::Limit(order) => order,
            OrderAny::LimitIfTouched(order) => order,
            OrderAny::Market(order) => order,
            OrderAny::MarketIfTouched(order) => order,
            OrderAny::MarketToLimit(order) => order,
            OrderAny::StopLimit(order) => order,
            OrderAny::StopMarket(order) => order,
            OrderAny::TrailingStopLimit(order) => order,
            OrderAny::TrailingStopMarket(order) => order,
        };

        assert!(std::ptr::eq(concrete.last_event(), expected));
    }

    #[rstest]
    #[case::limit(OrderType::Limit)]
    #[case::limit_if_touched(OrderType::LimitIfTouched)]
    #[case::market(OrderType::Market)]
    #[case::market_if_touched(OrderType::MarketIfTouched)]
    #[case::market_to_limit(OrderType::MarketToLimit)]
    #[case::stop_limit(OrderType::StopLimit)]
    #[case::stop_market(OrderType::StopMarket)]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
    #[case::trailing_stop_market(OrderType::TrailingStopMarket)]
    fn test_order_event_accessors_preserve_initial_and_latest_events(
        #[case] order_type: OrderType,
    ) {
        let mut order = order_for_list_id_test(order_type);
        let initialized = order.init_event().clone();
        assert_last_event_views(&order);

        let denied = crate::events::OrderDenied::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            "Risk denied".into(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
            None,
        );

        order.apply(OrderEventAny::Denied(denied)).unwrap();
        assert_last_event_views(&order);
        assert_eq!(order.init_event(), &initialized);
    }

    #[rstest]
    #[case::limit(OrderType::Limit)]
    #[case::limit_if_touched(OrderType::LimitIfTouched)]
    #[case::market(OrderType::Market)]
    #[case::market_if_touched(OrderType::MarketIfTouched)]
    #[case::market_to_limit(OrderType::MarketToLimit)]
    #[case::stop_limit(OrderType::StopLimit)]
    #[case::stop_market(OrderType::StopMarket)]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
    #[case::trailing_stop_market(OrderType::TrailingStopMarket)]
    #[should_panic(expected = "Order invariant violated: no events")]
    fn test_last_event_preserves_empty_history_panic(#[case] order_type: OrderType) {
        let mut order = order_for_list_id_test(order_type);
        let core: &mut OrderCore = match &mut order {
            OrderAny::Limit(order) => order,
            OrderAny::LimitIfTouched(order) => order,
            OrderAny::Market(order) => order,
            OrderAny::MarketIfTouched(order) => order,
            OrderAny::MarketToLimit(order) => order,
            OrderAny::StopLimit(order) => order,
            OrderAny::StopMarket(order) => order,
            OrderAny::TrailingStopLimit(order) => order,
            OrderAny::TrailingStopMarket(order) => order,
        };

        core.events.clear();

        let _ = Order::last_event(&order);
    }

    fn order_for_list_id_test(order_type: OrderType) -> OrderAny {
        OrderTestBuilder::new(order_type)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .client_order_id(ClientOrderId::from("ORDER-LIST-001"))
            .quantity(Quantity::from(10))
            .price(Price::from("101.00"))
            .trigger_price(Price::from("100.00"))
            .trigger_type(TriggerType::LastPrice)
            .limit_offset(dec!(1))
            .trailing_offset(dec!(1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .init_id(UUID4::from("16578139-a945-4b65-b46c-bc131a15d8e7"))
            .ts_init(UnixNanos::from(123_456_789))
            .build()
    }

    #[rstest]
    fn test_order_any_from_events_empty_error() {
        let events: Vec<OrderEventAny> = vec![];
        let err = OrderAny::from_events(events).expect_err("empty events should fail");

        assert!(matches!(err, OrderReplayError::EmptyInput));
        assert_eq!(
            err.to_string(),
            "No order events provided to create OrderAny"
        );
    }

    #[rstest]
    fn test_order_any_from_events_invalid_init_returns_error() {
        // Limit order with `price = None` violates `LimitOrder` invariants. Previously this
        // panicked inside `From<OrderInitialized>`; `from_events` must now surface it as `Err`.
        let init_event = OrderInitializedSpec::builder()
            .order_type(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .build();

        let events = vec![OrderEventAny::Initialized(init_event)];
        let err =
            OrderAny::from_events(events).expect_err("invalid initialization should fail replay");

        match &err {
            OrderReplayError::InvalidInitialization { source } => {
                assert_eq!(
                    source.to_string(),
                    "`price` is required for `LimitOrder` initialization",
                );
            }
            _ => panic!("expected InvalidInitialization, was {err:?}"),
        }

        assert_eq!(
            err.to_string(),
            "Invalid `OrderInitialized` event: `price` is required for `LimitOrder` initialization",
        );
    }

    #[rstest]
    #[case::buy(
        OrderSide::Buy,
        Price::from("100.00"),
        Price::from("101.00"),
        "BUY Limit-If-Touched"
    )]
    #[case::sell(
        OrderSide::Sell,
        Price::from("100.00"),
        Price::from("99.00"),
        "SELL Limit-If-Touched"
    )]
    fn test_order_any_from_events_invalid_predicate_returns_error(
        #[case] side: OrderSide,
        #[case] price: Price,
        #[case] trigger_price: Price,
        #[case] expected_msg: &str,
    ) {
        // LimitIfTouched enforces `trigger_price <= price` for BUY and `trigger_price >= price`
        // for SELL inside `new_checked`. Reconciliation must see violations as `Err` rather
        // than panicking, on either side.
        let init_event = OrderInitializedSpec::builder()
            .order_type(OrderType::LimitIfTouched)
            .order_side(side)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .price(price)
            .trigger_price(trigger_price)
            .trigger_type(TriggerType::LastPrice)
            .build();

        let events = vec![OrderEventAny::Initialized(init_event)];
        let err =
            OrderAny::from_events(events).expect_err("invalid initialization should fail replay");

        assert!(matches!(
            err,
            OrderReplayError::InvalidInitialization { .. }
        ));
        let msg = err.to_string();
        assert!(
            msg.contains("Invalid `OrderInitialized` event") && msg.contains(expected_msg),
            "unexpected error message: {msg}"
        );
    }

    fn make_init_with_optional_fields(
        order_type: OrderType,
        price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        limit_offset: Option<Decimal>,
        trailing_offset: Option<Decimal>,
        trailing_offset_type: Option<TrailingOffsetType>,
    ) -> OrderInitialized {
        OrderInitializedSpec::builder()
            .order_type(order_type)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .maybe_price(price)
            .maybe_trigger_price(trigger_price)
            .maybe_trigger_type(trigger_type)
            .maybe_limit_offset(limit_offset)
            .maybe_trailing_offset(trailing_offset)
            .maybe_trailing_offset_type(trailing_offset_type)
            .build()
    }

    #[rstest]
    #[case::lit_missing_price(
        make_init_with_optional_fields(
            OrderType::LimitIfTouched,
            None,
            Some(Price::from("100.00")),
            Some(TriggerType::LastPrice),
            None,
            None,
            None,
        ),
        "`price` is required for `LimitIfTouchedOrder`"
    )]
    #[case::lit_missing_trigger_price(
        make_init_with_optional_fields(
            OrderType::LimitIfTouched,
            Some(Price::from("100.00")),
            None,
            Some(TriggerType::LastPrice),
            None,
            None,
            None,
        ),
        "`trigger_price` is required for `LimitIfTouchedOrder`"
    )]
    #[case::lit_missing_trigger_type(
        make_init_with_optional_fields(
            OrderType::LimitIfTouched,
            Some(Price::from("100.00")),
            Some(Price::from("99.00")),
            None,
            None,
            None,
            None,
        ),
        "`trigger_type` is required for `LimitIfTouchedOrder`"
    )]
    #[case::stop_limit_missing_price(
        make_init_with_optional_fields(
            OrderType::StopLimit,
            None,
            Some(Price::from("100.00")),
            Some(TriggerType::LastPrice),
            None,
            None,
            None,
        ),
        "`price` is required for `StopLimitOrder`"
    )]
    #[case::stop_limit_missing_trigger_price(
        make_init_with_optional_fields(
            OrderType::StopLimit,
            Some(Price::from("100.00")),
            None,
            Some(TriggerType::LastPrice),
            None,
            None,
            None,
        ),
        "`trigger_price` is required for `StopLimitOrder`"
    )]
    #[case::stop_limit_missing_trigger_type(
        make_init_with_optional_fields(
            OrderType::StopLimit,
            Some(Price::from("100.00")),
            Some(Price::from("99.00")),
            None,
            None,
            None,
            None,
        ),
        "`trigger_type` is required for `StopLimitOrder`"
    )]
    #[case::stop_market_missing_trigger_price(
        make_init_with_optional_fields(
            OrderType::StopMarket,
            None,
            None,
            Some(TriggerType::LastPrice),
            None,
            None,
            None,
        ),
        "`trigger_price` is required for `StopMarketOrder`"
    )]
    #[case::stop_market_missing_trigger_type(
        make_init_with_optional_fields(
            OrderType::StopMarket,
            None,
            Some(Price::from("100.00")),
            None,
            None,
            None,
            None,
        ),
        "`trigger_type` is required for `StopMarketOrder`"
    )]
    #[case::mit_missing_trigger_price(
        make_init_with_optional_fields(
            OrderType::MarketIfTouched,
            None,
            None,
            Some(TriggerType::LastPrice),
            None,
            None,
            None,
        ),
        "`trigger_price` is required for `MarketIfTouchedOrder`"
    )]
    #[case::mit_missing_trigger_type(
        make_init_with_optional_fields(
            OrderType::MarketIfTouched,
            None,
            Some(Price::from("100.00")),
            None,
            None,
            None,
            None,
        ),
        "`trigger_type` is required for `MarketIfTouchedOrder`"
    )]
    #[case::tsl_missing_trigger_type(
        make_init_with_optional_fields(
            OrderType::TrailingStopLimit,
            Some(Price::from("100.00")), Some(Price::from("99.00")), None,
            Some(dec!(1)), Some(dec!(1)), Some(TrailingOffsetType::Price),
        ),
        "`trigger_type` is required for `TrailingStopLimitOrder`",
    )]
    #[case::tsl_missing_limit_offset(
        make_init_with_optional_fields(
            OrderType::TrailingStopLimit,
            Some(Price::from("100.00")), Some(Price::from("99.00")), Some(TriggerType::LastPrice),
            None, Some(dec!(1)), Some(TrailingOffsetType::Price),
        ),
        "`limit_offset` is required for `TrailingStopLimitOrder`",
    )]
    #[case::tsl_missing_trailing_offset(
        make_init_with_optional_fields(
            OrderType::TrailingStopLimit,
            Some(Price::from("100.00")), Some(Price::from("99.00")), Some(TriggerType::LastPrice),
            Some(dec!(1)), None, Some(TrailingOffsetType::Price),
        ),
        "`trailing_offset` is required for `TrailingStopLimitOrder`",
    )]
    #[case::tsl_missing_trailing_offset_type(
        make_init_with_optional_fields(
            OrderType::TrailingStopLimit,
            Some(Price::from("100.00")), Some(Price::from("99.00")), Some(TriggerType::LastPrice),
            Some(dec!(1)), Some(dec!(1)), None,
        ),
        "`trailing_offset_type` is required for `TrailingStopLimitOrder`",
    )]
    #[case::tsm_missing_trigger_type(
        make_init_with_optional_fields(
            OrderType::TrailingStopMarket,
            None, Some(Price::from("100.00")), None,
            None, Some(dec!(1)), Some(TrailingOffsetType::Price),
        ),
        "`trigger_type` is required for `TrailingStopMarketOrder`",
    )]
    #[case::tsm_missing_trailing_offset(
        make_init_with_optional_fields(
            OrderType::TrailingStopMarket,
            None,
            Some(Price::from("100.00")),
            Some(TriggerType::LastPrice),
            None,
            None,
            Some(TrailingOffsetType::Price),
        ),
        "`trailing_offset` is required for `TrailingStopMarketOrder`"
    )]
    #[case::tsm_missing_trailing_offset_type(
        make_init_with_optional_fields(
            OrderType::TrailingStopMarket,
            None, Some(Price::from("100.00")), Some(TriggerType::LastPrice),
            None, Some(dec!(1)), None,
        ),
        "`trailing_offset_type` is required for `TrailingStopMarketOrder`",
    )]
    fn test_order_any_from_events_missing_required_field_returns_error(
        #[case] init: OrderInitialized,
        #[case] expected_field_msg: &str,
    ) {
        // Each case omits exactly one required field for its order type. `from_events` must
        // surface the per-type `TryFrom` error rather than panicking inside `OrderAny::from`.
        let events = vec![OrderEventAny::Initialized(init)];
        let err =
            OrderAny::from_events(events).expect_err("invalid initialization should fail replay");

        assert!(matches!(
            err,
            OrderReplayError::InvalidInitialization { .. }
        ));
        let msg = err.to_string();
        assert!(
            msg.contains("Invalid `OrderInitialized` event") && msg.contains(expected_field_msg),
            "unexpected error message: {msg}"
        );
    }

    #[rstest]
    fn test_order_any_from_events_wrong_first_event() {
        // Create an event that is not OrderInitialized
        let client_order_id = ClientOrderId::from("ORDER-001");
        let strategy_id = StrategyId::from("STRATEGY-001");

        let update_event = OrderUpdated {
            client_order_id,
            strategy_id,
            quantity: Quantity::from(20),
            ..Default::default()
        };

        // Create a vector with a non-initialization event first
        let events = vec![OrderEventAny::Updated(update_event)];

        // Attempt to create order should fail
        let err = OrderAny::from_events(events).expect_err("wrong first event should fail replay");
        assert!(matches!(err, OrderReplayError::WrongFirstEvent));
        assert_eq!(err.to_string(), "First event must be `OrderInitialized`");
    }

    #[rstest]
    fn test_order_any_from_events_apply_failure() {
        let init_event = OrderInitializedSpec::builder()
            .order_type(OrderType::Market)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .build();

        let events = vec![
            OrderEventAny::Initialized(init_event.clone()),
            OrderEventAny::Initialized(init_event),
        ];
        let err =
            OrderAny::from_events(events).expect_err("later invalid event should fail replay");

        match &err {
            OrderReplayError::ApplyFailed { source } => {
                assert!(matches!(source, OrderError::AlreadyInitialized));
            }
            _ => panic!("expected ApplyFailed, was {err:?}"),
        }

        assert_eq!(err.to_string(), "Order was already initialized");
    }

    #[rstest]
    fn test_passive_order_any_conversion() {
        // Create a limit order
        let limit_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .price(Price::new(100.0, 2))
            .build();

        // Convert to PassiveOrderAny and back
        let passive_order = PassiveOrderAny::try_from(limit_order).unwrap();
        let order_any: OrderAny = passive_order.into();

        // Verify it maintained its properties
        assert_eq!(order_any.order_type(), OrderType::Limit);
        assert_eq!(order_any.quantity(), Quantity::from(10));
    }

    #[rstest]
    fn test_stop_order_any_conversion() {
        // Create a stop market order
        let stop_order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .trigger_price(Price::new(100.0, 2))
            .build();

        // Convert to StopOrderAny and back
        let stop_order_any = StopOrderAny::try_from(stop_order).unwrap();
        let order_any: OrderAny = stop_order_any.into();

        // Verify it maintained its properties
        assert_eq!(order_any.order_type(), OrderType::StopMarket);
        assert_eq!(order_any.quantity(), Quantity::from(10));
        assert_eq!(order_any.trigger_price(), Some(Price::new(100.0, 2)));
    }

    #[rstest]
    fn test_limit_order_any_conversion() {
        // Create a limit order
        let limit_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .price(Price::new(100.0, 2))
            .build();

        // Convert to LimitOrderAny and back
        let limit_order_any = LimitOrderAny::try_from(limit_order).unwrap();
        let order_any: OrderAny = limit_order_any.into();

        // Verify it maintained its properties
        assert_eq!(order_any.order_type(), OrderType::Limit);
        assert_eq!(order_any.quantity(), Quantity::from(10));
    }

    #[rstest]
    fn test_limit_order_any_limit_price() {
        // Create a limit order
        let limit_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .price(Price::new(100.0, 2))
            .build();

        // Convert to LimitOrderAny
        let limit_order_any = LimitOrderAny::try_from(limit_order).unwrap();

        // Check limit price accessor
        let limit_px = limit_order_any.limit_px();
        assert_eq!(limit_px, Price::new(100.0, 2));
    }

    #[rstest]
    fn test_stop_order_any_stop_price() {
        // Create a stop market order
        let stop_order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .trigger_price(Price::new(100.0, 2))
            .build();

        // Convert to StopOrderAny
        let stop_order_any = StopOrderAny::try_from(stop_order).unwrap();

        // Check stop price accessor
        let stop_px = stop_order_any.stop_px();
        assert_eq!(stop_px, Some(Price::new(100.0, 2)));
    }

    #[rstest]
    #[case::trailing_stop_market(OrderType::TrailingStopMarket)]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
    fn test_stop_order_any_stop_px_trailing_stop_activation(#[case] order_type: OrderType) {
        let activation_price = Price::from("105.00");
        let trigger_price = Price::from("102.00");

        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .activation_price(activation_price)
            .trigger_price(trigger_price)
            .trigger_type(TriggerType::LastPrice)
            .trailing_offset(dec!(1))
            .trailing_offset_type(TrailingOffsetType::Price);

        if order_type == OrderType::TrailingStopLimit {
            builder.price(Price::from("101.00")).limit_offset(dec!(1));
        }

        let order = builder.build();
        let mut stop_order = StopOrderAny::try_from(order).unwrap();

        assert_eq!(stop_order.stop_px(), Some(activation_price));

        let mut unactivated_no_activation = stop_order.clone();
        match &mut unactivated_no_activation {
            StopOrderAny::TrailingStopMarket(inner) => inner.activation_price = None,
            StopOrderAny::TrailingStopLimit(inner) => inner.activation_price = None,
            _ => unreachable!(),
        }

        assert_eq!(unactivated_no_activation.stop_px(), Some(trigger_price));

        match &mut stop_order {
            StopOrderAny::TrailingStopMarket(inner) => inner.set_activated(),
            StopOrderAny::TrailingStopLimit(inner) => inner.set_activated(),
            _ => unreachable!(),
        }

        assert_eq!(stop_order.stop_px(), Some(trigger_price));

        match &mut stop_order {
            StopOrderAny::TrailingStopMarket(inner) => inner.trigger_price = None,
            StopOrderAny::TrailingStopLimit(inner) => inner.trigger_price = None,
            _ => unreachable!(),
        }

        assert_eq!(stop_order.stop_px(), None);
    }

    #[rstest]
    fn test_trailing_stop_market_order_conversion() {
        // Create a trailing stop market order
        let trailing_stop_order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .trigger_price(Price::new(100.0, 2))
            .trailing_offset(Decimal::new(5, 1)) // 0.5
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();

        // Convert to StopOrderAny
        let stop_order_any = StopOrderAny::try_from(trailing_stop_order).unwrap();

        // And back to OrderAny
        let order_any: OrderAny = stop_order_any.into();

        // Verify properties are preserved
        assert_eq!(order_any.order_type(), OrderType::TrailingStopMarket);
        assert_eq!(order_any.quantity(), Quantity::from(10));
        assert_eq!(order_any.trigger_price(), Some(Price::new(100.0, 2)));
        assert_eq!(order_any.trailing_offset(), Some(dec!(0.5)));
        assert_eq!(
            order_any.trailing_offset_type(),
            Some(TrailingOffsetType::Price)
        );
    }

    #[rstest]
    fn test_trailing_stop_limit_order_conversion() {
        // Create a trailing stop limit order
        let trailing_stop_limit = OrderTestBuilder::new(OrderType::TrailingStopLimit)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .price(Price::new(99.0, 2))
            .trigger_price(Price::new(100.0, 2))
            .limit_offset(Decimal::new(10, 1)) // 1.0
            .trailing_offset(Decimal::new(5, 1)) // 0.5
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();

        // Convert to LimitOrderAny
        let limit_order_any = LimitOrderAny::try_from(trailing_stop_limit).unwrap();

        // Check limit price
        assert_eq!(limit_order_any.limit_px(), Price::new(99.0, 2));

        // Convert back to OrderAny
        let order_any: OrderAny = limit_order_any.into();

        // Verify properties are preserved
        assert_eq!(order_any.order_type(), OrderType::TrailingStopLimit);
        assert_eq!(order_any.quantity(), Quantity::from(10));
        assert_eq!(order_any.price(), Some(Price::new(99.0, 2)));
        assert_eq!(order_any.trigger_price(), Some(Price::new(100.0, 2)));
        assert_eq!(order_any.trailing_offset(), Some(dec!(0.5)));
    }

    #[rstest]
    fn test_passive_order_any_to_any() {
        // Create a limit order
        let limit_order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .price(Price::new(100.0, 2))
            .build();

        // Convert to PassiveOrderAny
        let passive_order = PassiveOrderAny::try_from(limit_order).unwrap();

        // Use to_any method
        let order_any = passive_order.to_any();

        // Verify it maintained its properties
        assert_eq!(order_any.order_type(), OrderType::Limit);
        assert_eq!(order_any.quantity(), Quantity::from(10));
        assert_eq!(order_any.price(), Some(Price::new(100.0, 2)));
    }

    #[rstest]
    #[case::same_id("O-1", true)]
    #[case::different_id("O-2", false)]
    fn test_order_wrappers_compare_by_client_order_id(
        #[case] client_order_id: &str,
        #[case] expected: bool,
    ) {
        let build = |order_type, id: &str, quantity: u64| {
            OrderTestBuilder::new(order_type)
                .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
                .client_order_id(ClientOrderId::from(id))
                .quantity(Quantity::from(quantity))
                .price(Price::from("100.00"))
                .trigger_price(Price::from("99.00"))
                .build()
        };

        let limit = build(OrderType::Limit, "O-1", 10);
        let stop = build(OrderType::StopMarket, "O-1", 10);
        let stop_limit = build(OrderType::StopLimit, client_order_id, 20);

        let results = [
            PassiveOrderAny::try_from(limit.clone()).unwrap()
                == PassiveOrderAny::try_from(stop_limit.clone()).unwrap(),
            LimitOrderAny::try_from(limit).unwrap()
                == LimitOrderAny::try_from(stop_limit.clone()).unwrap(),
            StopOrderAny::try_from(stop).unwrap() == StopOrderAny::try_from(stop_limit).unwrap(),
        ];

        assert_eq!(results, [expected; 3]);
    }
}
