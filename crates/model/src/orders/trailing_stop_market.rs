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

use std::{
    fmt::Display,
    ops::{Deref, DerefMut},
};

use indexmap::IndexMap;
use nautilus_core::{
    UUID4, UnixNanos,
    correctness::{CorrectnessError, FAILED},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use ustr::Ustr;

use super::{Order, OrderAny, OrderCore};
use crate::{
    enums::{
        ContingencyType, LiquiditySide, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce, TrailingOffsetType, TriggerType,
    },
    events::{OrderEventAny, OrderInitialized, OrderUpdated},
    identifiers::{
        AccountId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, PositionId,
        StrategyId, Symbol, TradeId, TraderId, Venue, VenueOrderId,
    },
    orders::{OrderError, check_display_qty, check_time_in_force},
    types::{Currency, Money, Price, Quantity, quantity::check_positive_quantity},
};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct TrailingStopMarketOrder {
    core: OrderCore,
    pub activation_price: Option<Price>,
    pub trigger_price: Option<Price>,
    pub trigger_type: TriggerType,
    pub trailing_offset: Decimal,
    pub trailing_offset_type: TrailingOffsetType,
    pub expire_time: Option<UnixNanos>,
    pub display_qty: Option<Quantity>,
    pub trigger_instrument_id: Option<InstrumentId>,
    pub is_activated: bool,
    pub is_triggered: bool,
    pub ts_triggered: Option<UnixNanos>,
}

impl TrailingStopMarketOrder {
    /// Creates a new [`TrailingStopMarketOrder`] instance.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The `quantity` is not positive.
    /// - The `display_qty` (when provided) exceeds `quantity`.
    /// - The `time_in_force` is `GTD` **and** `expire_time` is `None` or zero.
    /// - The order metadata violates an [`OrderInitialized::new_checked`] invariant.
    #[expect(clippy::too_many_arguments)]
    pub fn new_checked(
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        quantity: Quantity,
        activation_price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: TriggerType,
        trailing_offset: Decimal,
        trailing_offset_type: TrailingOffsetType,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        reduce_only: bool,
        quote_quantity: bool,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        contingency_type: Option<ContingencyType>,
        order_list_id: Option<OrderListId>,
        linked_order_ids: Option<Vec<ClientOrderId>>,
        parent_order_id: Option<ClientOrderId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        exec_spawn_id: Option<ClientOrderId>,
        tags: Option<Vec<Ustr>>,
        init_id: UUID4,
        ts_init: UnixNanos,
    ) -> Result<Self, OrderError> {
        check_positive_quantity(quantity, stringify!(quantity))?;
        check_display_qty(display_qty, quantity)?;
        check_time_in_force(time_in_force, expire_time)?;

        let init_order = OrderInitialized::new_checked(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            OrderType::TrailingStopMarket,
            quantity,
            time_in_force,
            /*post_only=*/ false,
            reduce_only,
            quote_quantity,
            /*is_close=*/ false,
            init_id,
            ts_init,
            ts_init,
            /*price=*/ None,
            activation_price,
            trigger_price,
            Some(trigger_type),
            /*limit_offset=*/ None,
            Some(trailing_offset),
            Some(trailing_offset_type),
            expire_time,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            contingency_type,
            order_list_id,
            linked_order_ids,
            parent_order_id,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            None,
        )?;

        Ok(Self {
            core: OrderCore::new(init_order),
            activation_price,
            trigger_price,
            trigger_type,
            trailing_offset,
            trailing_offset_type,
            expire_time,
            display_qty,
            trigger_instrument_id,
            is_activated: false,
            is_triggered: false,
            ts_triggered: None,
        })
    }

    /// Creates a new [`TrailingStopMarketOrder`] instance.
    ///
    /// # Panics
    ///
    /// Panics if any order validation fails (see [`TrailingStopMarketOrder::new_checked`]).
    #[expect(clippy::too_many_arguments)]
    #[must_use]
    pub fn new(
        trader_id: TraderId,
        strategy_id: StrategyId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        quantity: Quantity,
        activation_price: Option<Price>,
        trigger_price: Price,
        trigger_type: TriggerType,
        trailing_offset: Decimal,
        trailing_offset_type: TrailingOffsetType,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        reduce_only: bool,
        quote_quantity: bool,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        contingency_type: Option<ContingencyType>,
        order_list_id: Option<OrderListId>,
        linked_order_ids: Option<Vec<ClientOrderId>>,
        parent_order_id: Option<ClientOrderId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        exec_spawn_id: Option<ClientOrderId>,
        tags: Option<Vec<Ustr>>,
        init_id: UUID4,
        ts_init: UnixNanos,
    ) -> Self {
        Self::new_checked(
            trader_id,
            strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            activation_price,
            Some(trigger_price),
            trigger_type,
            trailing_offset,
            trailing_offset_type,
            time_in_force,
            expire_time,
            reduce_only,
            quote_quantity,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            contingency_type,
            order_list_id,
            linked_order_ids,
            parent_order_id,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            init_id,
            ts_init,
        )
        .unwrap_or_else(|e| panic!("{FAILED}: {e}"))
    }

    #[must_use]
    pub fn has_activation_price(&self) -> bool {
        self.activation_price.is_some()
    }

    pub fn set_activated(&mut self) {
        debug_assert!(!self.is_activated, "double activation");
        self.is_activated = true;
    }
}

impl PartialEq for TrailingStopMarketOrder {
    fn eq(&self, other: &Self) -> bool {
        self.client_order_id == other.client_order_id
    }
}

impl Deref for TrailingStopMarketOrder {
    type Target = OrderCore;

    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl DerefMut for TrailingStopMarketOrder {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

impl Order for TrailingStopMarketOrder {
    fn into_any(self) -> OrderAny {
        OrderAny::TrailingStopMarket(self)
    }

    fn status(&self) -> OrderStatus {
        self.status
    }

    fn trader_id(&self) -> TraderId {
        self.trader_id
    }

    fn strategy_id(&self) -> StrategyId {
        self.strategy_id
    }

    fn instrument_id(&self) -> InstrumentId {
        self.instrument_id
    }

    fn symbol(&self) -> Symbol {
        self.instrument_id.symbol
    }

    fn venue(&self) -> Venue {
        self.instrument_id.venue
    }

    fn client_order_id(&self) -> ClientOrderId {
        self.client_order_id
    }

    fn venue_order_id(&self) -> Option<VenueOrderId> {
        self.venue_order_id
    }

    fn position_id(&self) -> Option<PositionId> {
        self.position_id
    }

    fn account_id(&self) -> Option<AccountId> {
        self.account_id
    }

    fn last_trade_id(&self) -> Option<TradeId> {
        self.last_trade_id
    }

    fn order_side(&self) -> OrderSide {
        self.side
    }

    fn order_type(&self) -> OrderType {
        self.order_type
    }

    fn quantity(&self) -> Quantity {
        self.quantity
    }

    fn time_in_force(&self) -> TimeInForce {
        self.time_in_force
    }

    fn expire_time(&self) -> Option<UnixNanos> {
        self.expire_time
    }

    fn price(&self) -> Option<Price> {
        None
    }

    fn trigger_price(&self) -> Option<Price> {
        self.trigger_price
    }

    fn activation_price(&self) -> Option<Price> {
        self.activation_price
    }

    fn trigger_type(&self) -> Option<TriggerType> {
        Some(self.trigger_type)
    }

    fn liquidity_side(&self) -> Option<LiquiditySide> {
        self.liquidity_side
    }

    fn is_post_only(&self) -> bool {
        false
    }

    fn is_reduce_only(&self) -> bool {
        self.is_reduce_only
    }

    fn is_quote_quantity(&self) -> bool {
        self.is_quote_quantity
    }

    fn has_price(&self) -> bool {
        false
    }

    fn display_qty(&self) -> Option<Quantity> {
        self.display_qty
    }

    fn limit_offset(&self) -> Option<Decimal> {
        None
    }

    fn trailing_offset(&self) -> Option<Decimal> {
        Some(self.trailing_offset)
    }

    fn trailing_offset_type(&self) -> Option<TrailingOffsetType> {
        Some(self.trailing_offset_type)
    }

    fn emulation_trigger(&self) -> Option<TriggerType> {
        self.emulation_trigger
    }

    fn trigger_instrument_id(&self) -> Option<InstrumentId> {
        self.trigger_instrument_id
    }

    fn contingency_type(&self) -> Option<ContingencyType> {
        self.contingency_type
    }

    fn order_list_id(&self) -> Option<OrderListId> {
        self.order_list_id
    }

    fn linked_order_ids(&self) -> Option<&[ClientOrderId]> {
        self.linked_order_ids.as_deref()
    }

    fn parent_order_id(&self) -> Option<ClientOrderId> {
        self.parent_order_id
    }

    fn exec_algorithm_id(&self) -> Option<ExecAlgorithmId> {
        self.exec_algorithm_id
    }

    fn exec_algorithm_params(&self) -> Option<&IndexMap<Ustr, Ustr>> {
        self.exec_algorithm_params.as_ref()
    }

    fn exec_spawn_id(&self) -> Option<ClientOrderId> {
        self.exec_spawn_id
    }

    fn tags(&self) -> Option<&[Ustr]> {
        self.tags.as_deref()
    }

    fn filled_qty(&self) -> Quantity {
        self.filled_qty
    }

    fn voided_qty(&self) -> Quantity {
        self.voided_qty
    }

    fn non_reopened_voided_qty(&self) -> Quantity {
        self.non_reopened_voided_qty
    }

    fn leaves_qty(&self) -> Quantity {
        self.leaves_qty
    }

    fn overfill_qty(&self) -> Quantity {
        self.overfill_qty
    }

    fn avg_px(&self) -> Option<Decimal> {
        self.avg_px
    }

    fn slippage(&self) -> Option<Decimal> {
        self.slippage
    }

    fn init_id(&self) -> UUID4 {
        self.init_id
    }

    fn ts_init(&self) -> UnixNanos {
        self.ts_init
    }

    fn ts_submitted(&self) -> Option<UnixNanos> {
        self.ts_submitted
    }

    fn ts_accepted(&self) -> Option<UnixNanos> {
        self.ts_accepted
    }

    fn ts_closed(&self) -> Option<UnixNanos> {
        self.ts_closed
    }

    fn ts_last(&self) -> UnixNanos {
        self.ts_last
    }

    fn has_pending_update_command(&self) -> bool {
        self.core.has_pending_update_command()
    }

    fn has_pending_cancel_command(&self) -> bool {
        self.core.has_pending_cancel_command()
    }

    fn events(&self) -> Vec<&OrderEventAny> {
        self.events.iter().collect()
    }

    fn last_event(&self) -> &OrderEventAny {
        self.events
            .last()
            .expect("Order invariant violated: no events")
    }

    fn venue_order_ids(&self) -> Vec<&VenueOrderId> {
        self.venue_order_ids.iter().collect()
    }

    fn trade_ids(&self) -> Vec<&TradeId> {
        self.trade_ids.iter().collect()
    }

    fn commissions(&self) -> &IndexMap<Currency, Money> {
        &self.commissions
    }

    fn apply(&mut self, event: OrderEventAny) -> Result<(), OrderError> {
        let updates_slippage = matches!(
            event,
            OrderEventAny::Filled(_) | OrderEventAny::FillVoided(_),
        );
        let is_order_triggered = matches!(event, OrderEventAny::Triggered(_));
        let ts_event = if is_order_triggered {
            Some(event.ts_event())
        } else {
            None
        };

        self.core.apply(event.clone())?;

        if let OrderEventAny::Updated(ref event) = event {
            self.update(event);
        }

        if is_order_triggered {
            self.is_triggered = true;
            self.ts_triggered = ts_event;
        }

        if updates_slippage && let Some(trigger_price) = self.trigger_price {
            self.core.set_slippage(trigger_price);
        }

        Ok(())
    }

    fn update(&mut self, event: &OrderUpdated) {
        assert!(event.price.is_none(), "{}", OrderError::InvalidOrderEvent);

        if event.trigger_price.is_some() {
            self.trigger_price = event.trigger_price;
        }

        self.core.apply_updated_quantity(event.quantity);
    }

    fn is_triggered(&self) -> Option<bool> {
        Some(self.is_triggered)
    }

    fn set_position_id(&mut self, position_id: Option<PositionId>) {
        self.position_id = position_id;
    }

    fn set_quantity(&mut self, quantity: Quantity) {
        self.quantity = quantity;
    }

    fn set_leaves_qty(&mut self, leaves_qty: Quantity) {
        self.leaves_qty = leaves_qty;
    }

    fn set_emulation_trigger(&mut self, emulation_trigger: Option<TriggerType>) {
        self.emulation_trigger = emulation_trigger;
    }

    fn set_is_quote_quantity(&mut self, is_quote_quantity: bool) {
        self.is_quote_quantity = is_quote_quantity;
    }

    fn set_liquidity_side(&mut self, liquidity_side: LiquiditySide) {
        self.liquidity_side = Some(liquidity_side);
    }

    fn would_reduce_only(&self, side: PositionSide, position_qty: Quantity) -> bool {
        self.core.would_reduce_only(side, position_qty)
    }

    fn previous_status(&self) -> Option<OrderStatus> {
        self.core.previous_status
    }
}

impl Display for TrailingStopMarketOrder {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "TrailingStopMarketOrder({} {} {} {} {}, status={}, client_order_id={}, venue_order_id={}, position_id={}, exec_algorithm_id={}, exec_spawn_id={}, tags={:?}, activation_price={:?}, is_activated={})",
            self.side,
            self.quantity.to_formatted_string(),
            self.instrument_id,
            self.order_type,
            self.time_in_force,
            self.status,
            self.client_order_id,
            self.venue_order_id
                .map_or_else(|| "None".to_string(), |id| format!("{id}")),
            self.position_id
                .map_or_else(|| "None".to_string(), |id| format!("{id}")),
            self.exec_algorithm_id
                .map_or_else(|| "None".to_string(), |id| format!("{id}")),
            self.exec_spawn_id
                .map_or_else(|| "None".to_string(), |id| format!("{id}")),
            self.tags,
            self.activation_price,
            self.is_activated
        )
    }
}

impl TryFrom<OrderInitialized> for TrailingStopMarketOrder {
    type Error = OrderError;

    fn try_from(event: OrderInitialized) -> Result<Self, Self::Error> {
        let trigger_type =
            event
                .trigger_type
                .ok_or_else(|| CorrectnessError::PredicateViolation {
                    message:
                        "`trigger_type` is required for `TrailingStopMarketOrder` initialization"
                            .to_string(),
                })?;

        let trailing_offset =
            event
                .trailing_offset
                .ok_or_else(|| CorrectnessError::PredicateViolation {
                    message:
                        "`trailing_offset` is required for `TrailingStopMarketOrder` initialization"
                            .to_string(),
                })?;

        let trailing_offset_type = event.trailing_offset_type.ok_or_else(|| {
            CorrectnessError::PredicateViolation {
                message: "`trailing_offset_type` is required for `TrailingStopMarketOrder` initialization"
                    .to_string(),
            }
        })?;

        let mut order = Self::new_checked(
            event.trader_id,
            event.strategy_id,
            event.instrument_id,
            event.client_order_id,
            event.order_side,
            event.quantity,
            event.activation_price,
            event.trigger_price,
            trigger_type,
            trailing_offset,
            trailing_offset_type,
            event.time_in_force,
            event.expire_time,
            event.reduce_only,
            event.quote_quantity,
            event.display_qty,
            event.emulation_trigger,
            event.trigger_instrument_id,
            event.contingency_type,
            event.order_list_id,
            event.linked_order_ids,
            event.parent_order_id,
            event.exec_algorithm_id,
            event.exec_algorithm_params,
            event.exec_spawn_id,
            event.tags,
            event.event_id,
            event.ts_event,
        )?;
        order.set_init_metadata(event.reconciliation, event.causation_id, event.ts_init);
        Ok(order)
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal::Decimal;
    use rust_decimal_macros::dec;

    use super::*;
    use crate::{
        enums::{TimeInForce, TrailingOffsetType, TriggerType},
        events::order::spec::{OrderFilledSpec, OrderInitializedSpec},
        identifiers::InstrumentId,
        instruments::{CurrencyPair, stubs::*},
        orders::{builder::OrderTestBuilder, stubs::TestOrderStubs},
        types::{Price, Quantity},
    };

    #[rstest]
    fn test_initialize(audusd_sim: CurrencyPair) {
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(audusd_sim.id)
            .side(OrderSide::Buy)
            .trigger_price(Price::from("0.68000"))
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .quantity(Quantity::from(1))
            .build();

        assert_eq!(order.trigger_price(), Some(Price::from("0.68000")));
        assert_eq!(order.price(), None);

        assert_eq!(order.time_in_force(), TimeInForce::Gtc);

        assert_eq!(order.is_triggered(), Some(false));
        assert_eq!(order.filled_qty(), Quantity::from(0));
        assert_eq!(order.leaves_qty(), Quantity::from(1));

        assert_eq!(order.display_qty(), None);
        assert_eq!(order.trigger_instrument_id(), None);
        assert_eq!(order.order_list_id(), None);
    }

    #[rstest]
    fn test_display(audusd_sim: CurrencyPair) {
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(audusd_sim.id)
            .side(OrderSide::Buy)
            .trigger_price(Price::from("0.68000"))
            .trigger_type(TriggerType::LastPrice)
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .quantity(Quantity::from(1))
            .build();

        assert_eq!(
            order.to_string(),
            "TrailingStopMarketOrder(BUY 1 AUD/USD.SIM TRAILING_STOP_MARKET GTC, status=INITIALIZED, client_order_id=O-19700101-000000-001-001-1, venue_order_id=None, position_id=None, exec_algorithm_id=None, exec_spawn_id=None, tags=None, activation_price=None, is_activated=false)"
        );
    }

    #[rstest]
    #[should_panic(expected = "Condition failed: `display_qty` may not exceed `quantity`")]
    fn test_display_qty_gt_quantity_err(audusd_sim: CurrencyPair) {
        let _ = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(audusd_sim.id)
            .side(OrderSide::Buy)
            .trigger_price(Price::from("0.68000"))
            .trigger_type(TriggerType::LastPrice)
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .quantity(Quantity::from(1))
            .display_qty(Quantity::from(2))
            .build();
    }

    #[rstest]
    #[should_panic(
        expected = "Condition failed: invalid `Quantity` for 'quantity' not positive, was 0"
    )]
    fn test_quantity_zero_err(audusd_sim: CurrencyPair) {
        let _ = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(audusd_sim.id)
            .side(OrderSide::Buy)
            .trigger_price(Price::from("0.68000"))
            .trigger_type(TriggerType::LastPrice)
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .quantity(Quantity::from(0))
            .build();
    }

    #[rstest]
    #[should_panic(expected = "Condition failed: `expire_time` is required for `GTD` order")]
    fn test_gtd_without_expire_err(audusd_sim: CurrencyPair) {
        let _ = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(audusd_sim.id)
            .side(OrderSide::Buy)
            .trigger_price(Price::from("0.68000"))
            .trigger_type(TriggerType::LastPrice)
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .time_in_force(TimeInForce::Gtd)
            .quantity(Quantity::from(1))
            .build();
    }

    #[rstest]
    fn test_trailing_stop_market_order_update() {
        // Create and accept a basic trailing stop market order
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .trigger_price(Price::new(100.0, 2))
            .trailing_offset(Decimal::new(5, 1)) // 0.5
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();

        let mut accepted_order = TestOrderStubs::make_accepted_order(&order);

        // Update with new values
        let updated_trigger_price = Price::new(95.0, 2);
        let updated_quantity = Quantity::from(5);

        let event = OrderUpdated {
            client_order_id: accepted_order.client_order_id(),
            strategy_id: accepted_order.strategy_id(),
            trigger_price: Some(updated_trigger_price),
            quantity: updated_quantity,
            ..Default::default()
        };

        accepted_order.apply(OrderEventAny::Updated(event)).unwrap();

        // Verify updates were applied correctly
        assert_eq!(accepted_order.quantity(), updated_quantity);
        assert_eq!(accepted_order.trigger_price(), Some(updated_trigger_price));
    }

    #[rstest]
    fn test_trailing_stop_market_order_rejects_invalid_update_atomically() {
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .trigger_price(Price::new(100.0, 2))
            .trailing_offset(Decimal::new(5, 1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();
        let mut accepted_order = TestOrderStubs::make_accepted_order(&order);

        let state = (
            accepted_order.status(),
            accepted_order.previous_status(),
            accepted_order.ts_last(),
            accepted_order.events().len(),
        );

        let event = OrderUpdated {
            client_order_id: accepted_order.client_order_id(),
            strategy_id: accepted_order.strategy_id(),
            price: Some(Price::new(95.0, 2)),
            ..Default::default()
        };

        let result = accepted_order.apply(OrderEventAny::Updated(event));

        assert!(matches!(result, Err(OrderError::InvalidOrderEvent)));
        assert_eq!(accepted_order.status(), state.0);
        assert_eq!(accepted_order.previous_status(), state.1);
        assert_eq!(accepted_order.ts_last(), state.2);
        assert_eq!(accepted_order.events().len(), state.3);
    }

    #[rstest]
    fn test_trailing_stop_market_order_expire_time() {
        // Create a new TrailingStopMarketOrder with an expire time
        let expire_time = UnixNanos::from(1_234_567_890);
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .trigger_price(Price::new(100.0, 2))
            .trailing_offset(Decimal::new(5, 1)) // 0.5
            .trailing_offset_type(TrailingOffsetType::Price)
            .expire_time(expire_time)
            .build();

        // Assert that the expire time is set correctly
        assert_eq!(order.expire_time(), Some(expire_time));
    }

    #[rstest]
    fn test_trailing_stop_market_order_trigger_instrument_id() {
        // Create a new TrailingStopMarketOrder with a trigger instrument ID
        let trigger_instrument_id = InstrumentId::from("ETH-USDT.BINANCE");
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .trigger_price(Price::new(100.0, 2))
            .trailing_offset(Decimal::new(5, 1)) // 0.5
            .trailing_offset_type(TrailingOffsetType::Price)
            .trigger_instrument_id(trigger_instrument_id)
            .build();

        // Assert that the trigger instrument ID is set correctly
        assert_eq!(order.trigger_instrument_id(), Some(trigger_instrument_id));
    }

    #[rstest]
    fn test_trailing_stop_market_order_from_order_initialized() {
        // Create an OrderInitialized event with all required fields for a TrailingStopMarketOrder
        let order_initialized = OrderInitializedSpec::builder()
            .trigger_price(Price::new(100.0, 2))
            .trigger_type(TriggerType::Default)
            .trailing_offset(Decimal::new(5, 1)) // 0.5
            .trailing_offset_type(TrailingOffsetType::Price)
            .order_type(OrderType::TrailingStopMarket)
            .build();

        // Convert the OrderInitialized event into a TrailingStopMarketOrder
        let order: TrailingStopMarketOrder = order_initialized.clone().try_into().unwrap();

        // Assert essential fields match the OrderInitialized fields
        assert_eq!(order.trader_id(), order_initialized.trader_id);
        assert_eq!(order.strategy_id(), order_initialized.strategy_id);
        assert_eq!(order.instrument_id(), order_initialized.instrument_id);
        assert_eq!(order.client_order_id(), order_initialized.client_order_id);
        assert_eq!(order.order_side(), order_initialized.order_side);
        assert_eq!(order.quantity(), order_initialized.quantity);

        // Assert specific fields for TrailingStopMarketOrder
        assert_eq!(order.trigger_price, order_initialized.trigger_price);
        assert_eq!(order.trigger_type, order_initialized.trigger_type.unwrap());
        assert_eq!(
            order.trailing_offset,
            order_initialized.trailing_offset.unwrap()
        );
        assert_eq!(
            order.trailing_offset_type,
            order_initialized.trailing_offset_type.unwrap()
        );
    }

    #[rstest]
    fn test_activation_price_round_trips_through_event(audusd_sim: CurrencyPair) {
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(audusd_sim.id)
            .side(OrderSide::Buy)
            .activation_price(Price::from("0.68500"))
            .trigger_price(Price::from("0.68000"))
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .quantity(Quantity::from(1))
            .build();

        assert_eq!(order.activation_price(), Some(Price::from("0.68500")));

        // The seed event carries `activation_price`, so a replay preserves it
        let init = order.init_event().clone();
        assert_eq!(init.activation_price, Some(Price::from("0.68500")));

        let rebuilt: TrailingStopMarketOrder = init.try_into().unwrap();
        assert_eq!(rebuilt.activation_price, Some(Price::from("0.68500")));
        assert_eq!(rebuilt.trigger_price, Some(Price::from("0.68000")));
    }

    #[rstest]
    fn test_reconstruct_with_trigger_and_activation_none() {
        let init = OrderInitializedSpec::builder()
            .order_type(OrderType::TrailingStopMarket)
            .trigger_type(TriggerType::Default)
            .trailing_offset(dec!(10))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();

        let order: TrailingStopMarketOrder = init.try_into().unwrap();

        assert_eq!(order.trigger_price(), None);
        assert_eq!(order.activation_price(), None);
    }

    #[rstest]
    fn test_trailing_stop_market_order_sets_slippage_when_filled() {
        // Create a trailing stop market order
        let order = OrderTestBuilder::new(OrderType::TrailingStopMarket)
            .instrument_id(InstrumentId::from("BTC-USDT.BINANCE"))
            .quantity(Quantity::from(10))
            .side(OrderSide::Buy) // Explicitly setting Buy side
            .trigger_price(Price::new(90.0, 2)) // Trigger price LOWER than fill price
            .trailing_offset(Decimal::new(5, 1)) // 0.5
            .trailing_offset_type(TrailingOffsetType::Price)
            .build();

        // Accept the order first
        let mut accepted_order = TestOrderStubs::make_accepted_order(&order);

        // Create a filled event with the correct quantity
        let fill_quantity = accepted_order.quantity(); // Use the same quantity as the order
        let fill_price = Price::new(98.50, 2); // Use a price HIGHER than trigger price

        let order_filled_event = OrderFilledSpec::builder()
            .client_order_id(accepted_order.client_order_id())
            .strategy_id(accepted_order.strategy_id())
            .instrument_id(accepted_order.instrument_id())
            .order_side(accepted_order.order_side())
            .last_qty(fill_quantity)
            .last_px(fill_price)
            .venue_order_id(VenueOrderId::from("TEST-001"))
            .trade_id(TradeId::from("TRADE-001"))
            .build();

        // Apply the fill event
        accepted_order
            .apply(OrderEventAny::Filled(order_filled_event))
            .unwrap();

        // The fill triggers the slippage calculation: 98.50 - 90.0 for a buy order
        assert_eq!(accepted_order.slippage(), Some(dec!(8.50)));
    }
}
