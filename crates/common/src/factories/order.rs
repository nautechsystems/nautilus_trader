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

//! Factory for constructing order objects.

use std::{cell::RefCell, rc::Rc};

use indexmap::IndexMap;
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::{ContingencyType, OrderSide, OrderType, TimeInForce, TrailingOffsetType, TriggerType},
    identifiers::{
        ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, StrategyId, TraderId,
    },
    orders::{
        LimitIfTouchedOrder, LimitOrder, MarketIfTouchedOrder, MarketOrder, MarketToLimitOrder,
        Order, OrderAny, OrderList, StopLimitOrder, StopMarketOrder, TrailingStopLimitOrder,
        TrailingStopMarketOrder,
    },
    types::{Price, Quantity},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use crate::{
    cache::Cache,
    clock::Clock,
    generators::{client_order_id::ClientOrderIdGenerator, order_list_id::OrderListIdGenerator},
};

/// Factory for creating validated orders with sequential or UUID client order IDs.
///
/// Omitting `client_order_id` on any order builder generates a fresh client order ID.
#[derive(Debug)]
pub struct OrderFactory {
    clock: Rc<RefCell<dyn Clock>>,
    trader_id: TraderId,
    strategy_id: StrategyId,
    order_id_generator: ClientOrderIdGenerator,
    order_list_id_generator: OrderListIdGenerator,
}

#[bon::bon]
impl OrderFactory {
    /// Creates a new [`OrderFactory`] instance.
    pub fn new(
        trader_id: TraderId,
        strategy_id: StrategyId,
        init_order_id_count: Option<usize>,
        init_order_list_id_count: Option<usize>,
        clock: Rc<RefCell<dyn Clock>>,
        use_uuids_for_client_order_ids: bool,
        use_hyphens_in_client_order_ids: bool,
    ) -> Self {
        let order_id_generator = ClientOrderIdGenerator::new(
            trader_id,
            strategy_id,
            init_order_id_count.unwrap_or(0),
            clock.clone(),
            use_uuids_for_client_order_ids,
            use_hyphens_in_client_order_ids,
        );

        let order_list_id_generator = OrderListIdGenerator::new(
            trader_id,
            strategy_id,
            init_order_list_id_count.unwrap_or(0),
            clock.clone(),
        );

        Self {
            clock,
            trader_id,
            strategy_id,
            order_id_generator,
            order_list_id_generator,
        }
    }

    /// Returns the trader ID.
    #[must_use]
    pub const fn trader_id(&self) -> TraderId {
        self.trader_id
    }

    /// Returns the strategy ID.
    #[must_use]
    pub const fn strategy_id(&self) -> StrategyId {
        self.strategy_id
    }

    /// Sets the client order ID generator count.
    pub const fn set_client_order_id_count(&mut self, count: usize) {
        self.order_id_generator.set_count(count);
    }

    /// Returns the client order ID generator count.
    #[must_use]
    pub const fn client_order_id_count(&self) -> usize {
        self.order_id_generator.count()
    }

    /// Sets the order list ID generator count.
    pub const fn set_order_list_id_count(&mut self, count: usize) {
        self.order_list_id_generator.set_count(count);
    }

    /// Returns the order list ID generator count.
    #[must_use]
    pub const fn order_list_id_count(&self) -> usize {
        self.order_list_id_generator.count()
    }

    /// Restores the ID generator counts from the order and order list IDs in the cache.
    ///
    /// Each count continues from the highest sequence that matches this factory's ID format and
    /// its trader and strategy tags, whichever strategy owns the order. A count never moves
    /// backwards.
    pub fn restore_id_counts(&mut self, cache: &Cache) {
        let client_order_ids = cache.iter_client_order_ids(None, None, None, None);
        self.order_id_generator.restore_count(client_order_ids);

        let order_lists = cache.order_lists(None, None, None, None);
        let order_list_ids = order_lists.into_iter().map(|order_list| order_list.id);
        self.order_list_id_generator.restore_count(order_list_ids);
    }

    /// Generates a new client order ID.
    pub fn generate_client_order_id(&mut self) -> ClientOrderId {
        self.order_id_generator.generate()
    }

    /// Generates a new order list ID.
    pub fn generate_order_list_id(&mut self) -> OrderListId {
        self.order_list_id_generator.generate()
    }

    /// Resets the factory by resetting all ID generators.
    pub const fn reset_factory(&mut self) {
        self.order_id_generator.reset();
        self.order_list_id_generator.reset();
    }

    /// Creates a new market order.
    ///
    /// Defaults `time_in_force` to [`TimeInForce::Gtc`], `reduce_only` to `false`, and
    /// `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation.
    #[must_use]
    #[builder]
    pub fn market(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        time_in_force: Option<TimeInForce>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> OrderAny {
        self.try_market()
            .instrument_id(instrument_id)
            .order_side(order_side)
            .quantity(quantity)
            .maybe_time_in_force(time_in_force)
            .maybe_reduce_only(reduce_only)
            .maybe_quote_quantity(quote_quantity)
            .maybe_exec_algorithm_id(exec_algorithm_id)
            .maybe_exec_algorithm_params(exec_algorithm_params)
            .maybe_tags(tags)
            .maybe_client_order_id(client_order_id)
            .call()
            .unwrap_or_else(|e| panic!("{e}"))
    }

    /// Creates a new market order, returning an error instead of panicking on invalid parameters.
    ///
    /// Defaults `time_in_force` to [`TimeInForce::Gtc`], `reduce_only` to `false`, and
    /// `quote_quantity` to `false`.
    ///
    /// # Errors
    ///
    /// Returns an error if the parameters fail [`MarketOrder::new_checked`] validation.
    #[builder]
    pub fn try_market(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        time_in_force: Option<TimeInForce>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<OrderAny> {
        let client_order_id = client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let exec_spawn_id: Option<ClientOrderId> = if exec_algorithm_id.is_none() {
            None
        } else {
            Some(client_order_id)
        };

        let order = MarketOrder::new_checked(
            self.trader_id,
            self.strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            time_in_force.unwrap_or(TimeInForce::Gtc),
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
            reduce_only.unwrap_or(false),
            quote_quantity.unwrap_or(false),
            None,
            None,
            None,
            None,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
        )?;
        Ok(OrderAny::Market(order))
    }

    /// Creates a new limit order.
    ///
    /// Defaults `time_in_force` to [`TimeInForce::Gtc`], and `post_only`, `reduce_only`, and
    /// `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation.
    #[must_use]
    #[builder]
    pub fn limit(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        price: Price,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<UnixNanos>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> OrderAny {
        self.try_limit(
            instrument_id,
            order_side,
            quantity,
            price,
            time_in_force,
            expire_time,
            post_only,
            reduce_only,
            quote_quantity,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            exec_algorithm_id,
            exec_algorithm_params,
            tags,
            client_order_id,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn try_limit(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        price: Price,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<nautilus_core::UnixNanos>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<OrderAny> {
        let client_order_id = client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let exec_spawn_id: Option<ClientOrderId> = if exec_algorithm_id.is_none() {
            None
        } else {
            Some(client_order_id)
        };

        let order = LimitOrder::new_checked(
            self.trader_id,
            self.strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            price,
            time_in_force.unwrap_or(TimeInForce::Gtc),
            expire_time,
            post_only.unwrap_or(false),
            reduce_only.unwrap_or(false),
            quote_quantity.unwrap_or(false),
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            None,
            None,
            None,
            None,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
        )?;
        Ok(OrderAny::Limit(order))
    }

    /// Creates a new stop-market order.
    ///
    /// Defaults `trigger_type` to [`TriggerType::Default`], `time_in_force` to
    /// [`TimeInForce::Gtc`], and `reduce_only` and `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation.
    #[must_use]
    #[builder]
    pub fn stop_market(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        trigger_price: Price,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<UnixNanos>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> OrderAny {
        self.try_stop_market(
            instrument_id,
            order_side,
            quantity,
            trigger_price,
            trigger_type,
            time_in_force,
            expire_time,
            reduce_only,
            quote_quantity,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            exec_algorithm_id,
            exec_algorithm_params,
            tags,
            client_order_id,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn try_stop_market(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        trigger_price: Price,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<nautilus_core::UnixNanos>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<OrderAny> {
        let client_order_id = client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let exec_spawn_id: Option<ClientOrderId> = if exec_algorithm_id.is_none() {
            None
        } else {
            Some(client_order_id)
        };

        let order = StopMarketOrder::new_checked(
            self.trader_id,
            self.strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            trigger_price,
            trigger_type.unwrap_or(TriggerType::Default),
            time_in_force.unwrap_or(TimeInForce::Gtc),
            expire_time,
            reduce_only.unwrap_or(false),
            quote_quantity.unwrap_or(false),
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            None,
            None,
            None,
            None,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
        )?;
        Ok(OrderAny::StopMarket(order))
    }

    /// Creates a new stop-limit order.
    ///
    /// Defaults `trigger_type` to [`TriggerType::Default`], `time_in_force` to
    /// [`TimeInForce::Gtc`], and `post_only`, `reduce_only`, and `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation.
    #[must_use]
    #[builder]
    pub fn stop_limit(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        price: Price,
        trigger_price: Price,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<UnixNanos>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> OrderAny {
        self.try_stop_limit(
            instrument_id,
            order_side,
            quantity,
            price,
            trigger_price,
            trigger_type,
            time_in_force,
            expire_time,
            post_only,
            reduce_only,
            quote_quantity,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            exec_algorithm_id,
            exec_algorithm_params,
            tags,
            client_order_id,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn try_stop_limit(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        price: Price,
        trigger_price: Price,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<nautilus_core::UnixNanos>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<OrderAny> {
        let client_order_id = client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let exec_spawn_id: Option<ClientOrderId> = if exec_algorithm_id.is_none() {
            None
        } else {
            Some(client_order_id)
        };

        let order = StopLimitOrder::new_checked(
            self.trader_id,
            self.strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            price,
            trigger_price,
            trigger_type.unwrap_or(TriggerType::Default),
            time_in_force.unwrap_or(TimeInForce::Gtc),
            expire_time,
            post_only.unwrap_or(false),
            reduce_only.unwrap_or(false),
            quote_quantity.unwrap_or(false),
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            None,
            None,
            None,
            None,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
        )?;
        Ok(OrderAny::StopLimit(order))
    }

    /// Creates a new market-to-limit order.
    ///
    /// Defaults `time_in_force` to [`TimeInForce::Gtc`], and `reduce_only` and `quote_quantity`
    /// to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation.
    #[must_use]
    #[builder]
    pub fn market_to_limit(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<UnixNanos>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> OrderAny {
        self.try_market_to_limit(
            instrument_id,
            order_side,
            quantity,
            time_in_force,
            expire_time,
            reduce_only,
            quote_quantity,
            display_qty,
            exec_algorithm_id,
            exec_algorithm_params,
            tags,
            client_order_id,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn try_market_to_limit(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<nautilus_core::UnixNanos>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<OrderAny> {
        let client_order_id = client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let exec_spawn_id: Option<ClientOrderId> = if exec_algorithm_id.is_none() {
            None
        } else {
            Some(client_order_id)
        };

        let order = MarketToLimitOrder::new_checked(
            self.trader_id,
            self.strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            time_in_force.unwrap_or(TimeInForce::Gtc),
            expire_time,
            false, // post_only
            reduce_only.unwrap_or(false),
            quote_quantity.unwrap_or(false),
            display_qty,
            None,
            None,
            None,
            None,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
        )?;
        Ok(OrderAny::MarketToLimit(order))
    }

    /// Creates a new market-if-touched order.
    ///
    /// Defaults `trigger_type` to [`TriggerType::Default`], `time_in_force` to
    /// [`TimeInForce::Gtc`], and `reduce_only` and `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation.
    #[must_use]
    #[builder]
    pub fn market_if_touched(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        trigger_price: Price,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<UnixNanos>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> OrderAny {
        self.try_market_if_touched(
            instrument_id,
            order_side,
            quantity,
            trigger_price,
            trigger_type,
            time_in_force,
            expire_time,
            reduce_only,
            quote_quantity,
            emulation_trigger,
            trigger_instrument_id,
            exec_algorithm_id,
            exec_algorithm_params,
            tags,
            client_order_id,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn try_market_if_touched(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        trigger_price: Price,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<nautilus_core::UnixNanos>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<OrderAny> {
        let client_order_id = client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let exec_spawn_id: Option<ClientOrderId> = if exec_algorithm_id.is_none() {
            None
        } else {
            Some(client_order_id)
        };

        let order = MarketIfTouchedOrder::new_checked(
            self.trader_id,
            self.strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            trigger_price,
            trigger_type.unwrap_or(TriggerType::Default),
            time_in_force.unwrap_or(TimeInForce::Gtc),
            expire_time,
            reduce_only.unwrap_or(false),
            quote_quantity.unwrap_or(false),
            emulation_trigger,
            trigger_instrument_id,
            None,
            None,
            None,
            None,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
        )?;
        Ok(OrderAny::MarketIfTouched(order))
    }

    /// Creates a new limit-if-touched order.
    ///
    /// Defaults `trigger_type` to [`TriggerType::Default`], `time_in_force` to
    /// [`TimeInForce::Gtc`], and `post_only`, `reduce_only`, and `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation.
    #[must_use]
    #[builder]
    pub fn limit_if_touched(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        price: Price,
        trigger_price: Price,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<UnixNanos>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> OrderAny {
        self.try_limit_if_touched(
            instrument_id,
            order_side,
            quantity,
            price,
            trigger_price,
            trigger_type,
            time_in_force,
            expire_time,
            post_only,
            reduce_only,
            quote_quantity,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            exec_algorithm_id,
            exec_algorithm_params,
            tags,
            client_order_id,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn try_limit_if_touched(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        price: Price,
        trigger_price: Price,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<nautilus_core::UnixNanos>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<OrderAny> {
        let client_order_id = client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let exec_spawn_id: Option<ClientOrderId> = if exec_algorithm_id.is_none() {
            None
        } else {
            Some(client_order_id)
        };

        let order = LimitIfTouchedOrder::new_checked(
            self.trader_id,
            self.strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            price,
            trigger_price,
            trigger_type.unwrap_or(TriggerType::Default),
            time_in_force.unwrap_or(TimeInForce::Gtc),
            expire_time,
            post_only.unwrap_or(false),
            reduce_only.unwrap_or(false),
            quote_quantity.unwrap_or(false),
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            None,
            None,
            None,
            None,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
        )?;
        Ok(OrderAny::LimitIfTouched(order))
    }

    /// Creates a new trailing-stop-market order.
    ///
    /// Defaults `trailing_offset_type` to [`TrailingOffsetType::Price`], `trigger_type` to
    /// [`TriggerType::Default`], `time_in_force` to [`TimeInForce::Gtc`], and `reduce_only` and
    /// `quote_quantity` to `false`. Omitting both `activation_price` and `trigger_price`
    /// activates at market and derives the initial trigger from `trailing_offset` on the first
    /// update.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation.
    #[must_use]
    #[builder]
    pub fn trailing_stop_market(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        trailing_offset: Decimal,
        trailing_offset_type: Option<TrailingOffsetType>,
        activation_price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<UnixNanos>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> OrderAny {
        self.try_trailing_stop_market(
            instrument_id,
            order_side,
            quantity,
            trailing_offset,
            trailing_offset_type,
            activation_price,
            trigger_price,
            trigger_type,
            time_in_force,
            expire_time,
            reduce_only,
            quote_quantity,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            exec_algorithm_id,
            exec_algorithm_params,
            tags,
            client_order_id,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn try_trailing_stop_market(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        trailing_offset: Decimal,
        trailing_offset_type: Option<TrailingOffsetType>,
        activation_price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<nautilus_core::UnixNanos>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<OrderAny> {
        let client_order_id = client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let exec_spawn_id: Option<ClientOrderId> = if exec_algorithm_id.is_none() {
            None
        } else {
            Some(client_order_id)
        };

        // Both `trigger_price` and `activation_price` may be `None`: the order then activates at
        // market and its initial trigger materializes from `trailing_offset` on the first update.
        // To make activation serve as the initial trigger (OKX), pass it explicitly as `trigger_price`.
        let order = TrailingStopMarketOrder::new_checked(
            self.trader_id,
            self.strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            activation_price,
            trigger_price,
            trigger_type.unwrap_or(TriggerType::Default),
            trailing_offset,
            trailing_offset_type.unwrap_or(TrailingOffsetType::Price),
            time_in_force.unwrap_or(TimeInForce::Gtc),
            expire_time,
            reduce_only.unwrap_or(false),
            quote_quantity.unwrap_or(false),
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            None,
            None,
            None,
            None,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
        )?;

        Ok(OrderAny::TrailingStopMarket(order))
    }

    /// Creates a new trailing-stop-limit order.
    ///
    /// Defaults `trailing_offset_type` to [`TrailingOffsetType::Price`], `trigger_type` to
    /// [`TriggerType::Default`], `time_in_force` to [`TimeInForce::Gtc`], and `post_only`,
    /// `reduce_only`, and `quote_quantity` to `false`. Omitting `price`, `trigger_price`, and
    /// `activation_price` activates at market and derives the initial trigger and limit prices
    /// from the offsets on the first update.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation.
    #[must_use]
    #[builder]
    pub fn trailing_stop_limit(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        price: Option<Price>,
        limit_offset: Decimal,
        trailing_offset: Decimal,
        trailing_offset_type: Option<TrailingOffsetType>,
        activation_price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<UnixNanos>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> OrderAny {
        self.try_trailing_stop_limit(
            instrument_id,
            order_side,
            quantity,
            price,
            limit_offset,
            trailing_offset,
            trailing_offset_type,
            activation_price,
            trigger_price,
            trigger_type,
            time_in_force,
            expire_time,
            post_only,
            reduce_only,
            quote_quantity,
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            exec_algorithm_id,
            exec_algorithm_params,
            tags,
            client_order_id,
        )
        .unwrap_or_else(|e| panic!("{e}"))
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn try_trailing_stop_limit(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        price: Option<Price>,
        limit_offset: Decimal,
        trailing_offset: Decimal,
        trailing_offset_type: Option<TrailingOffsetType>,
        activation_price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        time_in_force: Option<TimeInForce>,
        expire_time: Option<nautilus_core::UnixNanos>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        exec_algorithm_id: Option<ExecAlgorithmId>,
        exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tags: Option<Vec<Ustr>>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<OrderAny> {
        let client_order_id = client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let exec_spawn_id: Option<ClientOrderId> = if exec_algorithm_id.is_none() {
            None
        } else {
            Some(client_order_id)
        };

        // Both `trigger_price` and `activation_price` may be `None`: the order then activates at
        // market and its initial trigger (and limit price) materialize from the offsets on the first
        // update. To make activation serve as the initial trigger (OKX), pass it as `trigger_price`.
        let order = TrailingStopLimitOrder::new_checked(
            self.trader_id,
            self.strategy_id,
            instrument_id,
            client_order_id,
            order_side,
            quantity,
            activation_price,
            price,
            trigger_price,
            trigger_type.unwrap_or(TriggerType::Default),
            limit_offset,
            trailing_offset,
            trailing_offset_type.unwrap_or(TrailingOffsetType::Price),
            time_in_force.unwrap_or(TimeInForce::Gtc),
            expire_time,
            post_only.unwrap_or(false),
            reduce_only.unwrap_or(false),
            quote_quantity.unwrap_or(false),
            display_qty,
            emulation_trigger,
            trigger_instrument_id,
            None,
            None,
            None,
            None,
            exec_algorithm_id,
            exec_algorithm_params,
            exec_spawn_id,
            tags,
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
        )?;

        Ok(OrderAny::TrailingStopLimit(order))
    }

    /// Creates a new [`OrderList`] from the given orders, generating a fresh
    /// order list ID and propagating it back to each order.
    ///
    /// All orders must share the same venue; the caller is responsible for
    /// passing orders with the factory's `strategy_id`. The returned list's
    /// invariants are checked by [`OrderList::validate`] at submission time.
    ///
    /// # Panics
    ///
    /// Panics if `orders` is empty or if orders span more than one venue.
    /// Callers are expected to guard non-empty input; `Strategy::submit_order_list`
    /// filters out the empty case and bails on mixed venues before reaching
    /// this constructor.
    #[must_use]
    pub fn create_list(&mut self, orders: &mut [OrderAny], ts_init: UnixNanos) -> OrderList {
        let instrument_id = orders
            .first()
            .expect("OrderFactory::create_list requires non-empty orders")
            .instrument_id();
        let venue = instrument_id.venue;

        for order in orders.iter() {
            assert!(
                order.instrument_id().venue == venue,
                "OrderFactory::create_list requires all orders to share the same venue; \
                 expected {venue}, found {} on {}",
                order.instrument_id().venue,
                order.client_order_id(),
            );
        }

        let order_list_id = self.generate_order_list_id();
        let order_ids: Vec<ClientOrderId> = orders.iter().map(OrderAny::client_order_id).collect();
        for order in orders.iter_mut() {
            order.set_order_list_id(order_list_id);
        }

        OrderList::new(
            order_list_id,
            instrument_id,
            self.strategy_id,
            order_ids,
            ts_init,
        )
    }

    /// Creates a bracket order with an entry order and attached take-profit and stop-loss legs.
    ///
    /// Defaults:
    /// - `contingency_type`: `Ouo` for the TP/SL legs.
    /// - `entry_order_type`: `Market`; `tp_order_type`: `Limit`; `sl_order_type`: `StopMarket`.
    /// - `entry_tags`: `["ENTRY"]`; `tp_tags`: `["TAKE_PROFIT"]`; `sl_tags`: `["STOP_LOSS"]`.
    /// - `tp_post_only`: `true` for `Limit` and `LimitIfTouched`; `entry_post_only`: `false`.
    /// - `tp_reduce_only` and `sl_reduce_only`: `true`; the entry is always `reduce_only = false`.
    /// - TP and SL legs do not inherit `expire_time` from the entry.
    ///
    /// Setting `tp_reduce_only` or `sl_reduce_only` to `false` gives up the reduce-only guarantee
    /// for that leg. If the position is closed separately, the leg can still fill and open a
    /// position in the opposite direction.
    ///
    /// # Panics
    ///
    /// Panics if `entry_order_type`, `tp_order_type`, or `sl_order_type` is not one of the
    /// supported variants, or if a required price/trigger field is missing for the chosen type.
    #[builder]
    pub fn bracket(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        #[builder(default = false)] quote_quantity: bool,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        #[builder(default = ContingencyType::Ouo)] contingency_type: ContingencyType,
        // Entry order
        #[builder(default = OrderType::Market)] entry_order_type: OrderType,
        entry_price: Option<Price>,
        entry_trigger_price: Option<Price>,
        expire_time: Option<nautilus_core::UnixNanos>,
        #[builder(default = TimeInForce::Gtc)] time_in_force: TimeInForce,
        #[builder(default = false)] entry_post_only: bool,
        entry_exec_algorithm_id: Option<ExecAlgorithmId>,
        entry_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        #[builder(default = vec![Ustr::from("ENTRY")])] entry_tags: Vec<Ustr>,
        entry_client_order_id: Option<ClientOrderId>,
        // Take-profit order
        #[builder(default = OrderType::Limit)] tp_order_type: OrderType,
        tp_price: Option<Price>,
        tp_trigger_price: Option<Price>,
        #[builder(default = TriggerType::Default)] tp_trigger_type: TriggerType,
        tp_activation_price: Option<Price>,
        tp_trailing_offset: Option<Decimal>,
        #[builder(default = TrailingOffsetType::Price)] tp_trailing_offset_type: TrailingOffsetType,
        tp_limit_offset: Option<Decimal>,
        #[builder(default = TimeInForce::Gtc)] tp_time_in_force: TimeInForce,
        #[builder(default = true)] tp_post_only: bool,
        #[builder(default = true)] tp_reduce_only: bool,
        tp_exec_algorithm_id: Option<ExecAlgorithmId>,
        tp_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        #[builder(default = vec![Ustr::from("TAKE_PROFIT")])] tp_tags: Vec<Ustr>,
        tp_client_order_id: Option<ClientOrderId>,
        // Stop-loss order
        #[builder(default = OrderType::StopMarket)] sl_order_type: OrderType,
        sl_trigger_price: Option<Price>,
        #[builder(default = TriggerType::Default)] sl_trigger_type: TriggerType,
        sl_activation_price: Option<Price>,
        sl_trailing_offset: Option<Decimal>,
        #[builder(default = TrailingOffsetType::Price)] sl_trailing_offset_type: TrailingOffsetType,
        #[builder(default = TimeInForce::Gtc)] sl_time_in_force: TimeInForce,
        #[builder(default = true)] sl_reduce_only: bool,
        sl_exec_algorithm_id: Option<ExecAlgorithmId>,
        sl_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        #[builder(default = vec![Ustr::from("STOP_LOSS")])] sl_tags: Vec<Ustr>,
        sl_client_order_id: Option<ClientOrderId>,
    ) -> Vec<OrderAny> {
        self.try_bracket()
            .instrument_id(instrument_id)
            .order_side(order_side)
            .quantity(quantity)
            .quote_quantity(quote_quantity)
            .maybe_emulation_trigger(emulation_trigger)
            .maybe_trigger_instrument_id(trigger_instrument_id)
            .contingency_type(contingency_type)
            .entry_order_type(entry_order_type)
            .maybe_entry_price(entry_price)
            .maybe_entry_trigger_price(entry_trigger_price)
            .maybe_expire_time(expire_time)
            .time_in_force(time_in_force)
            .entry_post_only(entry_post_only)
            .maybe_entry_exec_algorithm_id(entry_exec_algorithm_id)
            .maybe_entry_exec_algorithm_params(entry_exec_algorithm_params)
            .entry_tags(entry_tags)
            .maybe_entry_client_order_id(entry_client_order_id)
            .tp_order_type(tp_order_type)
            .maybe_tp_price(tp_price)
            .maybe_tp_trigger_price(tp_trigger_price)
            .tp_trigger_type(tp_trigger_type)
            .maybe_tp_activation_price(tp_activation_price)
            .maybe_tp_trailing_offset(tp_trailing_offset)
            .tp_trailing_offset_type(tp_trailing_offset_type)
            .maybe_tp_limit_offset(tp_limit_offset)
            .tp_time_in_force(tp_time_in_force)
            .tp_post_only(tp_post_only)
            .tp_reduce_only(tp_reduce_only)
            .maybe_tp_exec_algorithm_id(tp_exec_algorithm_id)
            .maybe_tp_exec_algorithm_params(tp_exec_algorithm_params)
            .tp_tags(tp_tags)
            .maybe_tp_client_order_id(tp_client_order_id)
            .sl_order_type(sl_order_type)
            .maybe_sl_trigger_price(sl_trigger_price)
            .sl_trigger_type(sl_trigger_type)
            .maybe_sl_activation_price(sl_activation_price)
            .maybe_sl_trailing_offset(sl_trailing_offset)
            .sl_trailing_offset_type(sl_trailing_offset_type)
            .sl_time_in_force(sl_time_in_force)
            .sl_reduce_only(sl_reduce_only)
            .maybe_sl_exec_algorithm_id(sl_exec_algorithm_id)
            .maybe_sl_exec_algorithm_params(sl_exec_algorithm_params)
            .sl_tags(sl_tags)
            .maybe_sl_client_order_id(sl_client_order_id)
            .call()
            .unwrap_or_else(|e| panic!("{e}"))
    }

    #[expect(clippy::too_many_lines)]
    #[builder]
    pub(crate) fn try_bracket(
        &mut self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        #[builder(default = false)] quote_quantity: bool,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        #[builder(default = ContingencyType::Ouo)] contingency_type: ContingencyType,
        // Entry order
        #[builder(default = OrderType::Market)] entry_order_type: OrderType,
        entry_price: Option<Price>,
        entry_trigger_price: Option<Price>,
        expire_time: Option<nautilus_core::UnixNanos>,
        #[builder(default = TimeInForce::Gtc)] time_in_force: TimeInForce,
        #[builder(default = false)] entry_post_only: bool,
        entry_exec_algorithm_id: Option<ExecAlgorithmId>,
        entry_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        #[builder(default = vec![Ustr::from("ENTRY")])] entry_tags: Vec<Ustr>,
        entry_client_order_id: Option<ClientOrderId>,
        // Take-profit order
        #[builder(default = OrderType::Limit)] tp_order_type: OrderType,
        tp_price: Option<Price>,
        tp_trigger_price: Option<Price>,
        #[builder(default = TriggerType::Default)] tp_trigger_type: TriggerType,
        tp_activation_price: Option<Price>,
        tp_trailing_offset: Option<Decimal>,
        #[builder(default = TrailingOffsetType::Price)] tp_trailing_offset_type: TrailingOffsetType,
        tp_limit_offset: Option<Decimal>,
        #[builder(default = TimeInForce::Gtc)] tp_time_in_force: TimeInForce,
        #[builder(default = true)] tp_post_only: bool,
        #[builder(default = true)] tp_reduce_only: bool,
        tp_exec_algorithm_id: Option<ExecAlgorithmId>,
        tp_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        #[builder(default = vec![Ustr::from("TAKE_PROFIT")])] tp_tags: Vec<Ustr>,
        tp_client_order_id: Option<ClientOrderId>,
        // Stop-loss order
        #[builder(default = OrderType::StopMarket)] sl_order_type: OrderType,
        sl_trigger_price: Option<Price>,
        #[builder(default = TriggerType::Default)] sl_trigger_type: TriggerType,
        sl_activation_price: Option<Price>,
        sl_trailing_offset: Option<Decimal>,
        #[builder(default = TrailingOffsetType::Price)] sl_trailing_offset_type: TrailingOffsetType,
        #[builder(default = TimeInForce::Gtc)] sl_time_in_force: TimeInForce,
        #[builder(default = true)] sl_reduce_only: bool,
        sl_exec_algorithm_id: Option<ExecAlgorithmId>,
        sl_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        #[builder(default = vec![Ustr::from("STOP_LOSS")])] sl_tags: Vec<Ustr>,
        sl_client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<Vec<OrderAny>> {
        let order_list_id = self.generate_order_list_id();
        let ts_init = self.clock.borrow().timestamp_ns();

        let entry_client_order_id =
            entry_client_order_id.unwrap_or_else(|| self.generate_client_order_id());
        let sl_client_order_id =
            sl_client_order_id.unwrap_or_else(|| self.generate_client_order_id());
        let tp_client_order_id =
            tp_client_order_id.unwrap_or_else(|| self.generate_client_order_id());

        let entry_exec_spawn_id = entry_exec_algorithm_id
            .as_ref()
            .map(|_| entry_client_order_id);
        let tp_exec_spawn_id = tp_exec_algorithm_id.as_ref().map(|_| tp_client_order_id);
        let sl_exec_spawn_id = sl_exec_algorithm_id.as_ref().map(|_| sl_client_order_id);

        let entry_tags = Some(entry_tags);
        let tp_tags = Some(tp_tags);
        let sl_tags = Some(sl_tags);

        let entry_contingency_type = Some(ContingencyType::Oto);
        let entry_order_list_id = Some(order_list_id);
        let entry_linked_order_ids = Some(vec![sl_client_order_id, tp_client_order_id]);
        let entry_parent_order_id: Option<ClientOrderId> = None;

        let entry_order = match entry_order_type {
            OrderType::Market => OrderAny::Market(MarketOrder::new_checked(
                self.trader_id,
                self.strategy_id,
                instrument_id,
                entry_client_order_id,
                order_side,
                quantity,
                time_in_force,
                UUID4::new(),
                ts_init,
                false, // reduce_only
                quote_quantity,
                entry_contingency_type,
                entry_order_list_id,
                entry_linked_order_ids,
                entry_parent_order_id,
                entry_exec_algorithm_id,
                entry_exec_algorithm_params,
                entry_exec_spawn_id,
                entry_tags,
            )?),
            OrderType::Limit => OrderAny::Limit(LimitOrder::new_checked(
                self.trader_id,
                self.strategy_id,
                instrument_id,
                entry_client_order_id,
                order_side,
                quantity,
                required(entry_price, "`entry_price` is required for a LIMIT entry")?,
                time_in_force,
                expire_time,
                entry_post_only,
                false, // reduce_only
                quote_quantity,
                None, // display_qty
                emulation_trigger,
                trigger_instrument_id,
                entry_contingency_type,
                entry_order_list_id,
                entry_linked_order_ids,
                entry_parent_order_id,
                entry_exec_algorithm_id,
                entry_exec_algorithm_params,
                entry_exec_spawn_id,
                entry_tags,
                UUID4::new(),
                ts_init,
            )?),
            OrderType::MarketIfTouched => {
                OrderAny::MarketIfTouched(MarketIfTouchedOrder::new_checked(
                    self.trader_id,
                    self.strategy_id,
                    instrument_id,
                    entry_client_order_id,
                    order_side,
                    quantity,
                    required(
                        entry_trigger_price,
                        "`entry_trigger_price` is required for a MARKET_IF_TOUCHED entry",
                    )?,
                    TriggerType::Default,
                    time_in_force,
                    expire_time,
                    false, // reduce_only
                    quote_quantity,
                    emulation_trigger,
                    trigger_instrument_id,
                    entry_contingency_type,
                    entry_order_list_id,
                    entry_linked_order_ids,
                    entry_parent_order_id,
                    entry_exec_algorithm_id,
                    entry_exec_algorithm_params,
                    entry_exec_spawn_id,
                    entry_tags,
                    UUID4::new(),
                    ts_init,
                )?)
            }
            OrderType::LimitIfTouched => {
                OrderAny::LimitIfTouched(LimitIfTouchedOrder::new_checked(
                    self.trader_id,
                    self.strategy_id,
                    instrument_id,
                    entry_client_order_id,
                    order_side,
                    quantity,
                    required(
                        entry_price,
                        "`entry_price` is required for a LIMIT_IF_TOUCHED entry",
                    )?,
                    required(
                        entry_trigger_price,
                        "`entry_trigger_price` is required for a LIMIT_IF_TOUCHED entry",
                    )?,
                    TriggerType::Default,
                    time_in_force,
                    expire_time,
                    entry_post_only,
                    false, // reduce_only
                    quote_quantity,
                    None, // display_qty
                    emulation_trigger,
                    trigger_instrument_id,
                    entry_contingency_type,
                    entry_order_list_id,
                    entry_linked_order_ids,
                    entry_parent_order_id,
                    entry_exec_algorithm_id,
                    entry_exec_algorithm_params,
                    entry_exec_spawn_id,
                    entry_tags,
                    UUID4::new(),
                    ts_init,
                )?)
            }
            OrderType::StopLimit => OrderAny::StopLimit(StopLimitOrder::new_checked(
                self.trader_id,
                self.strategy_id,
                instrument_id,
                entry_client_order_id,
                order_side,
                quantity,
                required(
                    entry_price,
                    "`entry_price` is required for a STOP_LIMIT entry",
                )?,
                required(
                    entry_trigger_price,
                    "`entry_trigger_price` is required for a STOP_LIMIT entry",
                )?,
                TriggerType::Default,
                time_in_force,
                expire_time,
                entry_post_only,
                false, // reduce_only
                quote_quantity,
                None, // display_qty
                emulation_trigger,
                trigger_instrument_id,
                entry_contingency_type,
                entry_order_list_id,
                entry_linked_order_ids,
                entry_parent_order_id,
                entry_exec_algorithm_id,
                entry_exec_algorithm_params,
                entry_exec_spawn_id,
                entry_tags,
                UUID4::new(),
                ts_init,
            )?),
            other => anyhow::bail!("invalid `entry_order_type`, was {other}"),
        };

        let sl_tp_side = match order_side {
            OrderSide::Buy => OrderSide::Sell,
            OrderSide::Sell => OrderSide::Buy,
        };

        let tp_contingency_type = Some(contingency_type);
        let tp_order_list_id = Some(order_list_id);
        let tp_linked_order_ids = Some(vec![sl_client_order_id]);
        let tp_parent_order_id = Some(entry_client_order_id);

        let tp_order = match tp_order_type {
            OrderType::Limit => OrderAny::Limit(LimitOrder::new_checked(
                self.trader_id,
                self.strategy_id,
                instrument_id,
                tp_client_order_id,
                sl_tp_side,
                quantity,
                required(tp_price, "`tp_price` is required for a LIMIT take-profit")?,
                tp_time_in_force,
                None, // expire_time
                tp_post_only,
                tp_reduce_only,
                quote_quantity,
                None, // display_qty
                emulation_trigger,
                trigger_instrument_id,
                tp_contingency_type,
                tp_order_list_id,
                tp_linked_order_ids,
                tp_parent_order_id,
                tp_exec_algorithm_id,
                tp_exec_algorithm_params,
                tp_exec_spawn_id,
                tp_tags,
                UUID4::new(),
                ts_init,
            )?),
            OrderType::LimitIfTouched => {
                OrderAny::LimitIfTouched(LimitIfTouchedOrder::new_checked(
                    self.trader_id,
                    self.strategy_id,
                    instrument_id,
                    tp_client_order_id,
                    sl_tp_side,
                    quantity,
                    required(
                        tp_price,
                        "`tp_price` is required for a LIMIT_IF_TOUCHED take-profit",
                    )?,
                    required(
                        tp_trigger_price,
                        "`tp_trigger_price` is required for a LIMIT_IF_TOUCHED take-profit",
                    )?,
                    tp_trigger_type,
                    tp_time_in_force,
                    None, // expire_time
                    tp_post_only,
                    tp_reduce_only,
                    quote_quantity,
                    None, // display_qty
                    emulation_trigger,
                    trigger_instrument_id,
                    tp_contingency_type,
                    tp_order_list_id,
                    tp_linked_order_ids,
                    tp_parent_order_id,
                    tp_exec_algorithm_id,
                    tp_exec_algorithm_params,
                    tp_exec_spawn_id,
                    tp_tags,
                    UUID4::new(),
                    ts_init,
                )?)
            }
            OrderType::MarketIfTouched => {
                OrderAny::MarketIfTouched(MarketIfTouchedOrder::new_checked(
                    self.trader_id,
                    self.strategy_id,
                    instrument_id,
                    tp_client_order_id,
                    sl_tp_side,
                    quantity,
                    required(
                        tp_trigger_price,
                        "`tp_trigger_price` is required for a MARKET_IF_TOUCHED take-profit",
                    )?,
                    tp_trigger_type,
                    tp_time_in_force,
                    None, // expire_time
                    tp_reduce_only,
                    quote_quantity,
                    emulation_trigger,
                    trigger_instrument_id,
                    tp_contingency_type,
                    tp_order_list_id,
                    tp_linked_order_ids,
                    tp_parent_order_id,
                    tp_exec_algorithm_id,
                    tp_exec_algorithm_params,
                    tp_exec_spawn_id,
                    tp_tags,
                    UUID4::new(),
                    ts_init,
                )?)
            }
            OrderType::TrailingStopMarket => {
                let tp_trailing_offset = required(
                    tp_trailing_offset,
                    "`tp_trailing_offset` is required for a TRAILING_STOP_MARKET take-profit",
                )?;
                let trigger_price = required(
                    tp_trigger_price.or(tp_activation_price),
                    "TRAILING_STOP_MARKET take-profit requires `tp_trigger_price` or `tp_activation_price`",
                )?;
                let order = TrailingStopMarketOrder::new_checked(
                    self.trader_id,
                    self.strategy_id,
                    instrument_id,
                    tp_client_order_id,
                    sl_tp_side,
                    quantity,
                    tp_activation_price,
                    Some(trigger_price),
                    tp_trigger_type,
                    tp_trailing_offset,
                    tp_trailing_offset_type,
                    tp_time_in_force,
                    None, // expire_time
                    tp_reduce_only,
                    quote_quantity,
                    None, // display_qty
                    emulation_trigger,
                    trigger_instrument_id,
                    tp_contingency_type,
                    tp_order_list_id,
                    tp_linked_order_ids,
                    tp_parent_order_id,
                    tp_exec_algorithm_id,
                    tp_exec_algorithm_params,
                    tp_exec_spawn_id,
                    tp_tags,
                    UUID4::new(),
                    ts_init,
                )?;
                OrderAny::TrailingStopMarket(order)
            }
            OrderType::TrailingStopLimit => {
                let tp_trailing_offset = required(
                    tp_trailing_offset,
                    "`tp_trailing_offset` is required for a TRAILING_STOP_LIMIT take-profit",
                )?;
                let tp_limit_offset = required(
                    tp_limit_offset,
                    "`tp_limit_offset` is required for a TRAILING_STOP_LIMIT take-profit",
                )?;
                let trigger_price = required(
                    tp_trigger_price.or(tp_activation_price),
                    "TRAILING_STOP_LIMIT take-profit requires `tp_trigger_price` or `tp_activation_price`",
                )?;
                let price = required(
                    tp_price,
                    "`tp_price` is required for a TRAILING_STOP_LIMIT take-profit",
                )?;
                let order = TrailingStopLimitOrder::new_checked(
                    self.trader_id,
                    self.strategy_id,
                    instrument_id,
                    tp_client_order_id,
                    sl_tp_side,
                    quantity,
                    tp_activation_price,
                    Some(price),
                    Some(trigger_price),
                    tp_trigger_type,
                    tp_limit_offset,
                    tp_trailing_offset,
                    tp_trailing_offset_type,
                    tp_time_in_force,
                    None,  // expire_time
                    false, // post_only (TRAILING_STOP_LIMIT TP must not be post-only)
                    tp_reduce_only,
                    quote_quantity,
                    None, // display_qty
                    emulation_trigger,
                    trigger_instrument_id,
                    tp_contingency_type,
                    tp_order_list_id,
                    tp_linked_order_ids,
                    tp_parent_order_id,
                    tp_exec_algorithm_id,
                    tp_exec_algorithm_params,
                    tp_exec_spawn_id,
                    tp_tags,
                    UUID4::new(),
                    ts_init,
                )?;
                OrderAny::TrailingStopLimit(order)
            }
            other => anyhow::bail!("invalid `tp_order_type`, was {other}"),
        };

        let sl_contingency_type = Some(contingency_type);
        let sl_order_list_id = Some(order_list_id);
        let sl_linked_order_ids = Some(vec![tp_client_order_id]);
        let sl_parent_order_id = Some(entry_client_order_id);

        let sl_order = match sl_order_type {
            OrderType::StopMarket => OrderAny::StopMarket(StopMarketOrder::new_checked(
                self.trader_id,
                self.strategy_id,
                instrument_id,
                sl_client_order_id,
                sl_tp_side,
                quantity,
                required(
                    sl_trigger_price,
                    "`sl_trigger_price` is required for a STOP_MARKET stop-loss",
                )?,
                sl_trigger_type,
                sl_time_in_force,
                None, // expire_time
                sl_reduce_only,
                quote_quantity,
                None, // display_qty
                emulation_trigger,
                trigger_instrument_id,
                sl_contingency_type,
                sl_order_list_id,
                sl_linked_order_ids,
                sl_parent_order_id,
                sl_exec_algorithm_id,
                sl_exec_algorithm_params,
                sl_exec_spawn_id,
                sl_tags,
                UUID4::new(),
                ts_init,
            )?),
            OrderType::TrailingStopMarket => {
                let sl_trailing_offset = required(
                    sl_trailing_offset,
                    "`sl_trailing_offset` is required for a TRAILING_STOP_MARKET stop-loss",
                )?;
                let trigger_price = required(
                    sl_trigger_price.or(sl_activation_price),
                    "TRAILING_STOP_MARKET stop-loss requires `sl_trigger_price` or `sl_activation_price`",
                )?;
                let order = TrailingStopMarketOrder::new_checked(
                    self.trader_id,
                    self.strategy_id,
                    instrument_id,
                    sl_client_order_id,
                    sl_tp_side,
                    quantity,
                    sl_activation_price,
                    Some(trigger_price),
                    sl_trigger_type,
                    sl_trailing_offset,
                    sl_trailing_offset_type,
                    sl_time_in_force,
                    None, // expire_time
                    sl_reduce_only,
                    quote_quantity,
                    None, // display_qty
                    emulation_trigger,
                    trigger_instrument_id,
                    sl_contingency_type,
                    sl_order_list_id,
                    sl_linked_order_ids,
                    sl_parent_order_id,
                    sl_exec_algorithm_id,
                    sl_exec_algorithm_params,
                    sl_exec_spawn_id,
                    sl_tags,
                    UUID4::new(),
                    ts_init,
                )?;
                OrderAny::TrailingStopMarket(order)
            }
            other => anyhow::bail!("invalid `sl_order_type`, was {other}"),
        };

        Ok(vec![entry_order, sl_order, tp_order])
    }
}

fn required<T>(value: Option<T>, message: &'static str) -> anyhow::Result<T> {
    value.ok_or_else(|| anyhow::anyhow!(message))
}

#[cfg(test)]
pub mod tests {
    use std::{cell::RefCell, rc::Rc};

    use indexmap::IndexMap;
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        enums::{
            ContingencyType, OrderSide, OrderType, TimeInForce, TrailingOffsetType, TriggerType,
        },
        identifiers::{
            ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, StrategyId,
            stubs::{strategy_id_ema_cross, trader_id},
        },
        orders::{Order, OrderList, builder::OrderTestBuilder},
        types::{Price, Quantity},
    };
    use rstest::{fixture, rstest};
    use rust_decimal::Decimal;
    use ustr::Ustr;

    use crate::{cache::Cache, clock::VirtualClock, factories::OrderFactory};

    #[fixture]
    pub fn order_factory() -> OrderFactory {
        let trader_id = trader_id();
        let strategy_id = strategy_id_ema_cross();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        OrderFactory::new(
            trader_id,
            strategy_id,
            None,
            None,
            clock,
            false, // use_uuids_for_client_order_ids
            true,  // use_hyphens_in_client_order_ids
        )
    }

    #[rstest]
    fn test_order_factory_identity(order_factory: OrderFactory) {
        assert_eq!(order_factory.trader_id(), trader_id());
        assert_eq!(order_factory.strategy_id(), strategy_id_ema_cross());
    }

    #[rstest]
    fn test_generate_client_order_id(mut order_factory: OrderFactory) {
        let client_order_id = order_factory.generate_client_order_id();
        assert_eq!(
            client_order_id,
            ClientOrderId::new("O-19700101-000000-001-001-1")
        );
    }

    #[rstest]
    fn test_generate_order_list_id(mut order_factory: OrderFactory) {
        let order_list_id = order_factory.generate_order_list_id();
        assert_eq!(
            order_list_id,
            OrderListId::new("OL-19700101-000000-001-001-1")
        );
    }

    #[rstest]
    fn test_set_client_order_id_count(mut order_factory: OrderFactory) {
        order_factory.set_client_order_id_count(10);
        let client_order_id = order_factory.generate_client_order_id();
        assert_eq!(
            client_order_id,
            ClientOrderId::new("O-19700101-000000-001-001-11")
        );
    }

    #[rstest]
    fn test_set_order_list_id_count(mut order_factory: OrderFactory) {
        order_factory.set_order_list_id_count(10);
        let order_list_id = order_factory.generate_order_list_id();
        assert_eq!(
            order_list_id,
            OrderListId::new("OL-19700101-000000-001-001-11")
        );
    }

    #[rstest]
    fn test_reset_factory(mut order_factory: OrderFactory) {
        order_factory.generate_order_list_id();
        order_factory.generate_client_order_id();
        order_factory.reset_factory();
        let client_order_id = order_factory.generate_client_order_id();
        let order_list_id = order_factory.generate_order_list_id();
        assert_eq!(
            client_order_id,
            ClientOrderId::new("O-19700101-000000-001-001-1")
        );
        assert_eq!(
            order_list_id,
            OrderListId::new("OL-19700101-000000-001-001-1")
        );
    }

    #[rstest]
    #[case::contiguous("EMACross-001", &["001-001-1", "001-001-2"], 2)]
    #[case::gaps("EMACross-001", &["001-001-3", "001-001-10", "001-001-9"], 10)]
    #[case::reconciled_as_external("EXTERNAL", &["001-001-4"], 4)]
    #[case::other_tags("EMACross-002", &["001-002-5", "002-001-6", "001-0011-7"], 0)]
    fn test_restore_id_counts_continues_from_highest_cached_sequence(
        mut order_factory: OrderFactory,
        #[case] strategy_id: StrategyId,
        #[case] suffixes: &[&str],
        #[case] expected: usize,
    ) {
        let mut cache = Cache::default();
        let instrument_id = InstrumentId::from("AUD/USD.SIM");

        for suffix in suffixes {
            let client_order_id = ClientOrderId::from(format!("O-19700101-000000-{suffix}"));
            let order_list_id = OrderListId::from(format!("OL-19700101-000000-{suffix}").as_str());
            let order = OrderTestBuilder::new(OrderType::Market)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(client_order_id)
                .order_list_id(order_list_id)
                .quantity(Quantity::from(1))
                .build();

            let order_list = OrderList::new(
                order_list_id,
                instrument_id,
                strategy_id,
                vec![client_order_id],
                UnixNanos::default(),
            );

            cache.add_order(order, None, None, false).unwrap();
            cache.add_order_list(order_list).unwrap();
        }

        order_factory.restore_id_counts(&cache);

        let counts = (
            order_factory.client_order_id_count(),
            order_factory.order_list_id_count(),
        );

        let client_order_id = order_factory.generate_client_order_id();
        let order_list_id = order_factory.generate_order_list_id();

        let next = expected + 1;
        assert_eq!(counts, (expected, expected));
        assert_eq!(
            client_order_id,
            ClientOrderId::from(format!("O-19700101-000000-001-001-{next}"))
        );
        assert_eq!(
            order_list_id,
            OrderListId::from(format!("OL-19700101-000000-001-001-{next}").as_str())
        );
    }

    #[rstest]
    fn test_restore_id_counts_never_lowers_counts(mut order_factory: OrderFactory) {
        order_factory.set_client_order_id_count(7);
        order_factory.set_order_list_id_count(9);

        order_factory.restore_id_counts(&Cache::default());

        assert_eq!(order_factory.client_order_id_count(), 7);
        assert_eq!(order_factory.order_list_id_count(), 9);
    }

    #[fixture]
    pub fn order_factory_with_uuids() -> OrderFactory {
        let trader_id = trader_id();
        let strategy_id = strategy_id_ema_cross();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        OrderFactory::new(
            trader_id,
            strategy_id,
            None,
            None,
            clock,
            true, // use_uuids_for_client_order_ids
            true, // use_hyphens_in_client_order_ids
        )
    }

    #[fixture]
    pub fn order_factory_with_hyphens_removed() -> OrderFactory {
        let trader_id = trader_id();
        let strategy_id = strategy_id_ema_cross();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        OrderFactory::new(
            trader_id,
            strategy_id,
            None,
            None,
            clock,
            false, // use_uuids_for_client_order_ids
            false, // use_hyphens_in_client_order_ids
        )
    }

    #[fixture]
    pub fn order_factory_with_uuids_and_hyphens_removed() -> OrderFactory {
        let trader_id = trader_id();
        let strategy_id = strategy_id_ema_cross();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        OrderFactory::new(
            trader_id,
            strategy_id,
            None,
            None,
            clock,
            true,  // use_uuids_for_client_order_ids
            false, // use_hyphens_in_client_order_ids
        )
    }

    #[rstest]
    fn test_generate_client_order_id_with_uuids(mut order_factory_with_uuids: OrderFactory) {
        let client_order_id = order_factory_with_uuids.generate_client_order_id();

        // UUID should be 36 characters with hyphens
        assert_eq!(client_order_id.as_str().len(), 36);
        assert!(client_order_id.as_str().contains('-'));
    }

    #[rstest]
    fn test_generate_client_order_id_with_hyphens_removed(
        mut order_factory_with_hyphens_removed: OrderFactory,
    ) {
        let client_order_id = order_factory_with_hyphens_removed.generate_client_order_id();

        assert_eq!(
            client_order_id,
            ClientOrderId::new("O197001010000000010011")
        );
        assert!(!client_order_id.as_str().contains('-'));
    }

    #[rstest]
    fn test_generate_client_order_id_with_uuids_and_hyphens_removed(
        mut order_factory_with_uuids_and_hyphens_removed: OrderFactory,
    ) {
        let client_order_id =
            order_factory_with_uuids_and_hyphens_removed.generate_client_order_id();

        // UUID without hyphens should be 32 characters
        assert_eq!(client_order_id.as_str().len(), 32);
        assert!(!client_order_id.as_str().contains('-'));
    }

    #[rstest]
    #[case::reduce_only(true, false)]
    #[case::quote_quantity(false, true)]
    fn test_market_order(
        mut order_factory: OrderFactory,
        #[case] reduce_only: bool,
        #[case] quote_quantity: bool,
    ) {
        let tags = [Ustr::from("entry")];
        let market_order = order_factory
            .market()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(reduce_only)
            .quote_quantity(quote_quantity)
            .tags(tags.to_vec())
            .call();

        assert_eq!(market_order.instrument_id(), "BTCUSDT.BINANCE".into());
        assert_eq!(market_order.order_side(), OrderSide::Buy);
        assert_eq!(market_order.quantity(), 100.into());
        assert_eq!(market_order.time_in_force(), TimeInForce::Ioc);
        assert_eq!(market_order.is_reduce_only(), reduce_only);
        assert_eq!(market_order.is_quote_quantity(), quote_quantity);
        assert_eq!(market_order.exec_algorithm_id(), None);
        assert_eq!(market_order.exec_algorithm_params(), None);
        assert_eq!(market_order.exec_spawn_id(), None);
        assert_eq!(market_order.tags(), Some(tags.as_slice()));
        assert_eq!(
            market_order.client_order_id(),
            ClientOrderId::new("O-19700101-000000-001-001-1")
        );
        assert_eq!(market_order.order_list_id(), None);
    }

    #[rstest]
    fn test_market_order_preserves_primary_exec_algorithm_metadata(
        mut order_factory: OrderFactory,
    ) {
        let client_order_id = ClientOrderId::from("O-PRIMARY");
        let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
        let exec_algorithm_params =
            IndexMap::from([(Ustr::from("interval_secs"), Ustr::from("10"))]);
        let order = order_factory
            .market()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .exec_algorithm_id(exec_algorithm_id)
            .exec_algorithm_params(exec_algorithm_params.clone())
            .client_order_id(client_order_id)
            .call();

        assert_eq!(order.client_order_id(), client_order_id);
        assert_eq!(order.exec_algorithm_id(), Some(exec_algorithm_id));
        assert_eq!(order.exec_algorithm_params(), Some(&exec_algorithm_params));
        assert_eq!(order.exec_spawn_id(), Some(client_order_id));
        assert!(order.is_primary());
        assert!(!order.is_spawned());
    }

    #[rstest]
    fn test_limit_order(mut order_factory: OrderFactory) {
        let limit_order = order_factory
            .limit()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .price(Price::from("50000.00"))
            .call();

        assert_eq!(limit_order.instrument_id(), "BTCUSDT.BINANCE".into());
        assert_eq!(limit_order.order_side(), OrderSide::Buy);
        assert_eq!(limit_order.quantity(), 100.into());
        assert_eq!(limit_order.price(), Some(Price::from("50000.00")));
        assert_eq!(limit_order.time_in_force(), TimeInForce::Gtc);
        assert!(!limit_order.is_post_only());
        assert!(!limit_order.is_reduce_only());
        assert!(!limit_order.is_quote_quantity());
        assert_eq!(
            limit_order.client_order_id(),
            ClientOrderId::new("O-19700101-000000-001-001-1")
        );
    }

    #[rstest]
    fn test_limit_order_with_post_only(mut order_factory: OrderFactory) {
        let limit_order = order_factory
            .limit()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .price(Price::from("50000.00"))
            .post_only(true)
            .call();

        assert!(limit_order.is_post_only());
    }

    #[rstest]
    fn test_limit_order_with_display_qty(mut order_factory: OrderFactory) {
        let limit_order = order_factory
            .limit()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .price(Price::from("50000.00"))
            .display_qty(50.into())
            .call();

        assert_eq!(limit_order.display_qty(), Some(50.into()));
    }

    #[rstest]
    fn test_stop_market_order(mut order_factory: OrderFactory) {
        let stop_order = order_factory
            .stop_market()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .trigger_price(Price::from("45000.00"))
            .trigger_type(TriggerType::LastPrice)
            .call();

        assert_eq!(stop_order.instrument_id(), "BTCUSDT.BINANCE".into());
        assert_eq!(stop_order.order_side(), OrderSide::Sell);
        assert_eq!(stop_order.quantity(), 100.into());
        assert_eq!(stop_order.trigger_price(), Some(Price::from("45000.00")));
        assert_eq!(stop_order.trigger_type(), Some(TriggerType::LastPrice));
        assert_eq!(stop_order.time_in_force(), TimeInForce::Gtc);
        assert!(!stop_order.is_reduce_only());
    }

    #[rstest]
    fn test_stop_limit_order(mut order_factory: OrderFactory) {
        let stop_limit_order = order_factory
            .stop_limit()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .price(Price::from("45100.00"))
            .trigger_price(Price::from("45000.00"))
            .trigger_type(TriggerType::LastPrice)
            .call();

        assert_eq!(stop_limit_order.instrument_id(), "BTCUSDT.BINANCE".into());
        assert_eq!(stop_limit_order.order_side(), OrderSide::Sell);
        assert_eq!(stop_limit_order.quantity(), 100.into());
        assert_eq!(stop_limit_order.price(), Some(Price::from("45100.00")));
        assert_eq!(
            stop_limit_order.trigger_price(),
            Some(Price::from("45000.00"))
        );
        assert_eq!(
            stop_limit_order.trigger_type(),
            Some(TriggerType::LastPrice)
        );
    }

    #[rstest]
    fn test_market_if_touched_order(mut order_factory: OrderFactory) {
        let mit_order = order_factory
            .market_if_touched()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .trigger_price(Price::from("48000.00"))
            .trigger_type(TriggerType::LastPrice)
            .call();

        assert_eq!(mit_order.instrument_id(), "BTCUSDT.BINANCE".into());
        assert_eq!(mit_order.order_side(), OrderSide::Buy);
        assert_eq!(mit_order.quantity(), 100.into());
        assert_eq!(mit_order.trigger_price(), Some(Price::from("48000.00")));
        assert_eq!(mit_order.trigger_type(), Some(TriggerType::LastPrice));
    }

    #[rstest]
    fn test_limit_if_touched_order(mut order_factory: OrderFactory) {
        let lit_order = order_factory
            .limit_if_touched()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .price(Price::from("48100.00"))
            .trigger_price(Price::from("48000.00"))
            .trigger_type(TriggerType::LastPrice)
            .call();

        assert_eq!(lit_order.instrument_id(), "BTCUSDT.BINANCE".into());
        assert_eq!(lit_order.order_side(), OrderSide::Buy);
        assert_eq!(lit_order.quantity(), 100.into());
        assert_eq!(lit_order.price(), Some(Price::from("48100.00")));
        assert_eq!(lit_order.trigger_price(), Some(Price::from("48000.00")));
        assert_eq!(lit_order.trigger_type(), Some(TriggerType::LastPrice));
    }

    #[rstest]
    fn test_market_to_limit_order(mut order_factory: OrderFactory) {
        let mtl_order = order_factory
            .market_to_limit()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .call();

        assert_eq!(mtl_order.instrument_id(), "BTCUSDT.BINANCE".into());
        assert_eq!(mtl_order.order_side(), OrderSide::Buy);
        assert_eq!(mtl_order.quantity(), 100.into());
        assert_eq!(mtl_order.order_type(), OrderType::MarketToLimit);
        assert_eq!(mtl_order.time_in_force(), TimeInForce::Gtc);
        assert_eq!(
            mtl_order.client_order_id(),
            ClientOrderId::new("O-19700101-000000-001-001-1")
        );
    }

    #[rstest]
    fn test_trailing_stop_market_order_defaults_and_overrides(mut order_factory: OrderFactory) {
        let default_order = order_factory
            .trailing_stop_market()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .trailing_offset(Decimal::new(50, 2))
            .call();

        assert_eq!(default_order.order_type(), OrderType::TrailingStopMarket);
        assert_eq!(default_order.time_in_force(), TimeInForce::Gtc);
        assert_eq!(default_order.trigger_type(), Some(TriggerType::Default));
        assert_eq!(
            default_order.trailing_offset_type(),
            Some(TrailingOffsetType::Price)
        );
        assert!(!default_order.is_reduce_only());
        assert!(!default_order.is_quote_quantity());

        let custom_order = order_factory
            .trailing_stop_market()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .trailing_offset(Decimal::new(25, 2))
            .trailing_offset_type(TrailingOffsetType::BasisPoints)
            .activation_price(Price::from("45000.00"))
            .trigger_price(Price::from("44900.00"))
            .trigger_type(TriggerType::LastPrice)
            .time_in_force(TimeInForce::Gtd)
            .expire_time(UnixNanos::from(100))
            .reduce_only(true)
            .call();

        assert_eq!(
            custom_order.trailing_offset_type(),
            Some(TrailingOffsetType::BasisPoints)
        );
        assert_eq!(
            custom_order.activation_price(),
            Some(Price::from("45000.00"))
        );
        assert_eq!(custom_order.trigger_price(), Some(Price::from("44900.00")));
        assert_eq!(custom_order.trigger_type(), Some(TriggerType::LastPrice));
        assert_eq!(custom_order.time_in_force(), TimeInForce::Gtd);
        assert_eq!(custom_order.expire_time(), Some(UnixNanos::from(100)));
        assert!(custom_order.is_reduce_only());
    }

    #[rstest]
    fn test_trailing_stop_limit_order(mut order_factory: OrderFactory) {
        let tsl_order = order_factory
            .trailing_stop_limit()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .price(Price::from("45100.00"))
            .limit_offset(Decimal::new(10, 2))
            .trailing_offset(Decimal::new(50, 2))
            .activation_price(Price::from("45000.00"))
            .trigger_price(Price::from("45000.00"))
            .trigger_type(TriggerType::LastPrice)
            .reduce_only(true)
            .call();

        assert_eq!(tsl_order.instrument_id(), "BTCUSDT.BINANCE".into());
        assert_eq!(tsl_order.order_side(), OrderSide::Sell);
        assert_eq!(tsl_order.order_type(), OrderType::TrailingStopLimit);
        assert_eq!(tsl_order.price(), Some(Price::from("45100.00")));
        assert_eq!(tsl_order.activation_price(), Some(Price::from("45000.00")));
        assert_eq!(tsl_order.trigger_price(), Some(Price::from("45000.00")));
        assert_eq!(tsl_order.trigger_type(), Some(TriggerType::LastPrice));
        assert_eq!(tsl_order.trailing_offset(), Some(Decimal::new(50, 2)));
        assert_eq!(tsl_order.limit_offset(), Some(Decimal::new(10, 2)));
        assert!(tsl_order.is_reduce_only());
        assert!(!tsl_order.is_post_only());
    }

    #[rstest]
    fn test_order_factory_builder_defaults(mut order_factory: OrderFactory) {
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

        let market = order_factory
            .market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .call();
        assert_eq!(market.time_in_force(), TimeInForce::Gtc);
        assert!(!market.is_reduce_only());
        assert!(!market.is_quote_quantity());

        let try_market = order_factory
            .try_market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .call()
            .unwrap();
        assert_eq!(try_market.time_in_force(), TimeInForce::Gtc);
        assert!(!try_market.is_reduce_only());
        assert!(!try_market.is_quote_quantity());

        let invalid = order_factory
            .try_market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .time_in_force(TimeInForce::Gtd)
            .call()
            .unwrap_err();
        assert!(
            invalid.to_string().contains("GTD"),
            "expected GTD validation error, was: {invalid}",
        );

        let stop_market = order_factory
            .stop_market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .trigger_price(Price::from("45000.00"))
            .call();
        assert_eq!(stop_market.trigger_type(), Some(TriggerType::Default));
        assert_eq!(stop_market.time_in_force(), TimeInForce::Gtc);
        assert!(!stop_market.is_reduce_only());
        assert!(!stop_market.is_quote_quantity());

        let stop_limit = order_factory
            .stop_limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .price(Price::from("45100.00"))
            .trigger_price(Price::from("45000.00"))
            .call();
        assert_eq!(stop_limit.trigger_type(), Some(TriggerType::Default));
        assert_eq!(stop_limit.time_in_force(), TimeInForce::Gtc);
        assert!(!stop_limit.is_post_only());
        assert!(!stop_limit.is_reduce_only());
        assert!(!stop_limit.is_quote_quantity());

        let mit = order_factory
            .market_if_touched()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .trigger_price(Price::from("48000.00"))
            .call();
        assert_eq!(mit.trigger_type(), Some(TriggerType::Default));
        assert_eq!(mit.time_in_force(), TimeInForce::Gtc);
        assert!(!mit.is_reduce_only());
        assert!(!mit.is_quote_quantity());

        let lit = order_factory
            .limit_if_touched()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .price(Price::from("48100.00"))
            .trigger_price(Price::from("48000.00"))
            .call();
        assert_eq!(lit.trigger_type(), Some(TriggerType::Default));
        assert_eq!(lit.time_in_force(), TimeInForce::Gtc);
        assert!(!lit.is_post_only());
        assert!(!lit.is_reduce_only());
        assert!(!lit.is_quote_quantity());

        let trailing_limit = order_factory
            .trailing_stop_limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .limit_offset(Decimal::new(10, 2))
            .trailing_offset(Decimal::new(50, 2))
            .call();
        assert_eq!(trailing_limit.price(), None);
        assert_eq!(
            trailing_limit.trailing_offset_type(),
            Some(TrailingOffsetType::Price)
        );
        assert_eq!(trailing_limit.trigger_type(), Some(TriggerType::Default));
        assert_eq!(trailing_limit.time_in_force(), TimeInForce::Gtc);
        assert!(!trailing_limit.is_post_only());
        assert!(!trailing_limit.is_reduce_only());
        assert!(!trailing_limit.is_quote_quantity());
    }

    #[rstest]
    fn test_bracket_order_with_market_entry(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders.len(), 3);
        assert_eq!(orders[0].instrument_id(), "BTCUSDT.BINANCE".into());

        // Entry should be market order
        assert_eq!(orders[0].order_side(), OrderSide::Buy);

        // SL should be opposite side stop-market
        assert_eq!(orders[1].order_side(), OrderSide::Sell);
        assert_eq!(orders[1].trigger_price(), Some(Price::from("45000.00")));

        // TP should be opposite side limit
        assert_eq!(orders[2].order_side(), OrderSide::Sell);
        assert_eq!(orders[2].price(), Some(Price::from("55000.00")));
    }

    #[rstest]
    fn test_bracket_order_with_limit_entry(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::Limit)
            .entry_price(Price::from("49000.00"))
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders.len(), 3);
        assert_eq!(orders[0].price(), Some(Price::from("49000.00")));
    }

    #[rstest]
    fn test_bracket_order_with_stop_limit_entry(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::StopLimit)
            .entry_price(Price::from("51500.00"))
            .entry_trigger_price(Price::from("51000.00"))
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders.len(), 3);
        assert_eq!(orders[0].trigger_price(), Some(Price::from("51000.00")));
        assert_eq!(orders[0].price(), Some(Price::from("51500.00")));
    }

    #[rstest]
    fn test_bracket_order_sell_side(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .entry_order_type(OrderType::Limit)
            .entry_price(Price::from("51000.00"))
            .tp_price(Price::from("45000.00"))
            .sl_trigger_price(Price::from("55000.00"))
            .call();

        assert_eq!(orders.len(), 3);
        assert_eq!(orders[0].order_side(), OrderSide::Sell);
        assert_eq!(orders[1].order_side(), OrderSide::Buy);
        assert_eq!(orders[2].order_side(), OrderSide::Buy);
    }

    #[rstest]
    fn test_bracket_order_sets_contingencies(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::Limit)
            .entry_price(Price::from("50000.00"))
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        let entry = &orders[0];
        let stop = &orders[1];
        let take = &orders[2];

        let order_list_id = entry
            .order_list_id()
            .expect("Entry should have order_list_id");
        assert_eq!(entry.contingency_type(), Some(ContingencyType::Oto));
        assert_eq!(
            entry.linked_order_ids().unwrap(),
            &[stop.client_order_id(), take.client_order_id()]
        );

        assert_eq!(stop.order_list_id(), Some(order_list_id));
        assert_eq!(stop.contingency_type(), Some(ContingencyType::Ouo));
        assert_eq!(stop.parent_order_id(), Some(entry.client_order_id()));
        assert_eq!(stop.linked_order_ids().unwrap(), &[take.client_order_id()]);

        assert_eq!(take.order_list_id(), Some(order_list_id));
        assert_eq!(take.contingency_type(), Some(ContingencyType::Ouo));
        assert_eq!(take.parent_order_id(), Some(entry.client_order_id()));
        assert_eq!(take.linked_order_ids().unwrap(), &[stop.client_order_id()]);
    }

    #[rstest]
    fn test_bracket_order_default_tags(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[0].tags(), Some(&vec![Ustr::from("ENTRY")][..]));
        assert_eq!(orders[1].tags(), Some(&vec![Ustr::from("STOP_LOSS")][..]));
        assert_eq!(orders[2].tags(), Some(&vec![Ustr::from("TAKE_PROFIT")][..]));
    }

    #[rstest]
    fn test_bracket_order_custom_tags(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .entry_tags(vec![Ustr::from("ALPHA"), Ustr::from("ENTRY-V2")])
            .tp_tags(vec![Ustr::from("TP-V2")])
            .sl_tags(vec![Ustr::from("SL-V2")])
            .call();

        assert_eq!(
            orders[0].tags(),
            Some(&vec![Ustr::from("ALPHA"), Ustr::from("ENTRY-V2")][..])
        );
        assert_eq!(orders[1].tags(), Some(&vec![Ustr::from("SL-V2")][..]));
        assert_eq!(orders[2].tags(), Some(&vec![Ustr::from("TP-V2")][..]));
    }

    #[rstest]
    fn test_bracket_order_custom_contingency_type(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .contingency_type(ContingencyType::Oco)
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[1].contingency_type(), Some(ContingencyType::Oco));
        assert_eq!(orders[2].contingency_type(), Some(ContingencyType::Oco));
    }

    #[rstest]
    fn test_bracket_order_custom_client_order_ids(mut order_factory: OrderFactory) {
        let entry_id = ClientOrderId::new("CUSTOM-ENTRY");
        let tp_id = ClientOrderId::new("CUSTOM-TP");
        let sl_id = ClientOrderId::new("CUSTOM-SL");

        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .entry_client_order_id(entry_id)
            .tp_client_order_id(tp_id)
            .sl_client_order_id(sl_id)
            .call();

        assert_eq!(orders[0].client_order_id(), entry_id);
        assert_eq!(orders[1].client_order_id(), sl_id);
        assert_eq!(orders[2].client_order_id(), tp_id);
    }

    #[rstest]
    fn test_bracket_order_per_leg_order_types(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::Limit)
            .entry_price(Price::from("50000.00"))
            .tp_order_type(OrderType::MarketIfTouched)
            .tp_trigger_price(Price::from("55000.00"))
            .tp_trigger_type(TriggerType::LastPrice)
            .sl_order_type(OrderType::TrailingStopMarket)
            .sl_trigger_price(Price::from("45000.00"))
            .sl_activation_price(Price::from("44000.00"))
            .sl_trailing_offset(Decimal::new(50, 2))
            .sl_trailing_offset_type(TrailingOffsetType::BasisPoints)
            .call();

        // Entry: limit
        assert_eq!(orders[0].order_type(), OrderType::Limit);
        // SL: trailing stop market with non-default offset type
        assert_eq!(orders[1].order_type(), OrderType::TrailingStopMarket);
        assert_eq!(orders[1].trigger_price(), Some(Price::from("45000.00")));
        assert_eq!(orders[1].activation_price(), Some(Price::from("44000.00")));
        assert_eq!(orders[1].trailing_offset(), Some(Decimal::new(50, 2)));
        assert_eq!(
            orders[1].trailing_offset_type(),
            Some(TrailingOffsetType::BasisPoints)
        );
        // TP: market-if-touched with non-default trigger type
        assert_eq!(orders[2].order_type(), OrderType::MarketIfTouched);
        assert_eq!(orders[2].trigger_price(), Some(Price::from("55000.00")));
        assert_eq!(orders[2].trigger_type(), Some(TriggerType::LastPrice));
    }

    #[rstest]
    fn test_bracket_order_reduce_only_flags(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::Limit)
            .entry_price(Price::from("50000.00"))
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert!(!orders[0].is_reduce_only(), "entry must not be reduce-only");
        assert!(orders[1].is_reduce_only(), "SL must be reduce-only");
        assert!(orders[2].is_reduce_only(), "TP must be reduce-only");
    }

    #[rstest]
    #[case::tp_disabled(false, true)]
    #[case::sl_disabled(true, false)]
    #[case::both_disabled(false, false)]
    #[case::both_enabled(true, true)]
    fn test_bracket_order_reduce_only_overrides(
        mut order_factory: OrderFactory,
        #[case] tp_reduce_only: bool,
        #[case] sl_reduce_only: bool,
    ) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::Limit)
            .entry_price(Price::from("50000.00"))
            .tp_price(Price::from("55000.00"))
            .tp_reduce_only(tp_reduce_only)
            .sl_trigger_price(Price::from("45000.00"))
            .sl_reduce_only(sl_reduce_only)
            .call();

        assert!(!orders[0].is_reduce_only(), "entry must not be reduce-only");
        assert_eq!(orders[1].is_reduce_only(), sl_reduce_only);
        assert_eq!(orders[2].is_reduce_only(), tp_reduce_only);
    }

    #[rstest]
    #[case::limit(OrderType::Limit, Some("55000.00"), None, None, None, None)]
    #[case::limit_if_touched(
        OrderType::LimitIfTouched,
        Some("54500.00"),
        Some("55000.00"),
        None,
        None,
        None
    )]
    #[case::market_if_touched(OrderType::MarketIfTouched, None, Some("55000.00"), None, None, None)]
    #[case::trailing_stop_market(
        OrderType::TrailingStopMarket,
        None,
        Some("55000.00"),
        Some("54500.00"),
        Some(Decimal::new(75, 2)),
        None
    )]
    #[case::trailing_stop_limit(
        OrderType::TrailingStopLimit,
        Some("55000.00"),
        Some("54000.00"),
        Some("53500.00"),
        Some(Decimal::new(50, 2)),
        Some(Decimal::new(10, 2))
    )]
    fn test_bracket_order_tp_reduce_only_disabled_for_each_tp_order_type(
        mut order_factory: OrderFactory,
        #[case] tp_order_type: OrderType,
        #[case] tp_price: Option<&str>,
        #[case] tp_trigger_price: Option<&str>,
        #[case] tp_activation_price: Option<&str>,
        #[case] tp_trailing_offset: Option<Decimal>,
        #[case] tp_limit_offset: Option<Decimal>,
    ) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_order_type(tp_order_type)
            .maybe_tp_price(tp_price.map(Price::from))
            .maybe_tp_trigger_price(tp_trigger_price.map(Price::from))
            .maybe_tp_activation_price(tp_activation_price.map(Price::from))
            .maybe_tp_trailing_offset(tp_trailing_offset)
            .maybe_tp_limit_offset(tp_limit_offset)
            .tp_reduce_only(false)
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[2].order_type(), tp_order_type);
        assert!(!orders[2].is_reduce_only(), "TP must not be reduce-only");
        assert!(orders[1].is_reduce_only(), "SL must remain reduce-only");
    }

    #[rstest]
    #[case::stop_market(OrderType::StopMarket, None, None)]
    #[case::trailing_stop_market(
        OrderType::TrailingStopMarket,
        Some("44000.00"),
        Some(Decimal::new(50, 2))
    )]
    fn test_bracket_order_sl_reduce_only_disabled_for_each_sl_order_type(
        mut order_factory: OrderFactory,
        #[case] sl_order_type: OrderType,
        #[case] sl_activation_price: Option<&str>,
        #[case] sl_trailing_offset: Option<Decimal>,
    ) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_price(Price::from("55000.00"))
            .sl_order_type(sl_order_type)
            .sl_trigger_price(Price::from("45000.00"))
            .maybe_sl_activation_price(sl_activation_price.map(Price::from))
            .maybe_sl_trailing_offset(sl_trailing_offset)
            .sl_reduce_only(false)
            .call();

        assert_eq!(orders[1].order_type(), sl_order_type);
        assert!(!orders[1].is_reduce_only(), "SL must not be reduce-only");
        assert!(orders[2].is_reduce_only(), "TP must remain reduce-only");
    }

    #[rstest]
    fn test_bracket_order_default_post_only(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::Limit)
            .entry_price(Price::from("50000.00"))
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert!(!orders[0].is_post_only(), "entry default is not post-only");
        assert!(orders[2].is_post_only(), "Limit TP default is post-only");
    }

    #[rstest]
    fn test_bracket_order_trailing_stop_limit_tp_forces_no_post_only(
        mut order_factory: OrderFactory,
    ) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_order_type(OrderType::TrailingStopLimit)
            .tp_price(Price::from("55000.00"))
            .tp_trigger_price(Price::from("54000.00"))
            .tp_trailing_offset(Decimal::new(50, 2))
            .tp_limit_offset(Decimal::new(10, 2))
            .tp_post_only(true) // explicitly true; constructor must override to false
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[2].order_type(), OrderType::TrailingStopLimit);
        assert!(
            !orders[2].is_post_only(),
            "TRAILING_STOP_LIMIT TP must never be post-only"
        );
    }

    #[rstest]
    fn test_bracket_order_expire_time_entry_only(mut order_factory: OrderFactory) {
        let expire_time = UnixNanos::from(1_700_000_000_000_000_000_u64);
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::Limit)
            .entry_price(Price::from("50000.00"))
            .expire_time(expire_time)
            .time_in_force(TimeInForce::Gtd)
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[0].expire_time(), Some(expire_time));
        assert_eq!(orders[1].expire_time(), None);
        assert_eq!(orders[2].expire_time(), None);
    }

    #[rstest]
    fn test_bracket_order_with_market_if_touched_entry(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::MarketIfTouched)
            .entry_trigger_price(Price::from("51000.00"))
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[0].order_type(), OrderType::MarketIfTouched);
        assert_eq!(orders[0].trigger_price(), Some(Price::from("51000.00")));
    }

    #[rstest]
    fn test_bracket_order_with_limit_if_touched_entry(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::LimitIfTouched)
            .entry_price(Price::from("51500.00"))
            .entry_trigger_price(Price::from("51000.00"))
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[0].order_type(), OrderType::LimitIfTouched);
        assert_eq!(orders[0].price(), Some(Price::from("51500.00")));
        assert_eq!(orders[0].trigger_price(), Some(Price::from("51000.00")));
    }

    #[rstest]
    fn test_bracket_order_with_limit_if_touched_tp(mut order_factory: OrderFactory) {
        // BUY entry => SELL TP; SELL LimitIfTouched requires trigger_price >= price.
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_order_type(OrderType::LimitIfTouched)
            .tp_price(Price::from("54500.00"))
            .tp_trigger_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[2].order_type(), OrderType::LimitIfTouched);
        assert_eq!(orders[2].price(), Some(Price::from("54500.00")));
        assert_eq!(orders[2].trigger_price(), Some(Price::from("55000.00")));
        assert!(
            orders[2].is_post_only(),
            "LimitIfTouched TP default is post-only"
        );
    }

    #[rstest]
    fn test_bracket_order_with_trailing_stop_market_tp(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_order_type(OrderType::TrailingStopMarket)
            .tp_trigger_price(Price::from("55000.00"))
            .tp_activation_price(Price::from("54500.00"))
            .tp_trailing_offset(Decimal::new(75, 2))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[2].order_type(), OrderType::TrailingStopMarket);
        assert_eq!(orders[2].trigger_price(), Some(Price::from("55000.00")));
        assert_eq!(orders[2].activation_price(), Some(Price::from("54500.00")));
        assert_eq!(orders[2].trailing_offset(), Some(Decimal::new(75, 2)));
    }

    #[rstest]
    fn test_bracket_order_with_trailing_stop_limit_tp(mut order_factory: OrderFactory) {
        let orders = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_order_type(OrderType::TrailingStopLimit)
            .tp_price(Price::from("55000.00"))
            .tp_trigger_price(Price::from("54000.00"))
            .tp_activation_price(Price::from("53500.00"))
            .tp_trailing_offset(Decimal::new(50, 2))
            .tp_limit_offset(Decimal::new(10, 2))
            .sl_trigger_price(Price::from("45000.00"))
            .call();

        assert_eq!(orders[2].order_type(), OrderType::TrailingStopLimit);
        assert_eq!(orders[2].price(), Some(Price::from("55000.00")));
        assert_eq!(orders[2].trigger_price(), Some(Price::from("54000.00")));
        assert_eq!(orders[2].activation_price(), Some(Price::from("53500.00")));
        assert_eq!(orders[2].trailing_offset(), Some(Decimal::new(50, 2)));
        assert_eq!(orders[2].limit_offset(), Some(Decimal::new(10, 2)));
    }

    #[rstest]
    #[should_panic(expected = "`tp_price` is required for a LIMIT take-profit")]
    fn test_bracket_order_panics_on_missing_tp_price(mut order_factory: OrderFactory) {
        let _ = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .sl_trigger_price(Price::from("45000.00"))
            .call();
    }

    #[rstest]
    #[should_panic(expected = "`sl_trigger_price` is required for a STOP_MARKET stop-loss")]
    fn test_bracket_order_panics_on_missing_sl_trigger_price(mut order_factory: OrderFactory) {
        let _ = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_price(Price::from("55000.00"))
            .call();
    }

    #[rstest]
    #[should_panic(
        expected = "`tp_trailing_offset` is required for a TRAILING_STOP_MARKET take-profit"
    )]
    fn test_bracket_order_panics_on_missing_tp_trailing_offset(mut order_factory: OrderFactory) {
        let _ = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_order_type(OrderType::TrailingStopMarket)
            .tp_trigger_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();
    }

    #[rstest]
    #[should_panic(expected = "invalid `entry_order_type`")]
    fn test_bracket_order_panics_on_invalid_entry_order_type(mut order_factory: OrderFactory) {
        let _ = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .entry_order_type(OrderType::MarketToLimit)
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();
    }

    #[rstest]
    #[should_panic(expected = "invalid `tp_order_type`")]
    fn test_bracket_order_panics_on_invalid_tp_order_type(mut order_factory: OrderFactory) {
        let _ = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .tp_order_type(OrderType::StopMarket)
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();
    }

    #[rstest]
    #[should_panic(expected = "invalid `sl_order_type`")]
    fn test_bracket_order_panics_on_invalid_sl_order_type(mut order_factory: OrderFactory) {
        let _ = order_factory
            .bracket()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .sl_order_type(OrderType::Limit)
            .tp_price(Price::from("55000.00"))
            .sl_trigger_price(Price::from("45000.00"))
            .call();
    }

    #[rstest]
    #[should_panic(expected = "share the same venue")]
    fn test_create_list_panics_on_mixed_venues(mut order_factory: OrderFactory) {
        let binance = order_factory
            .market()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .call();
        let bybit = order_factory
            .market()
            .instrument_id(InstrumentId::from("BTCUSDT.BYBIT"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .call();

        let mut orders = vec![binance, bybit];
        let _ = order_factory.create_list(&mut orders, UnixNanos::default());
    }

    #[rstest]
    fn test_create_list_from_plain_orders(mut order_factory: OrderFactory) {
        let entry = order_factory
            .limit()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Buy)
            .quantity(100.into())
            .price(Price::from("50000.00"))
            .call();
        let sl = order_factory
            .stop_market()
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .order_side(OrderSide::Sell)
            .quantity(100.into())
            .trigger_price(Price::from("45000.00"))
            .call();

        let mut orders = vec![entry.clone(), sl.clone()];
        let order_list = order_factory.create_list(&mut orders, UnixNanos::default());

        assert_eq!(order_list.len(), 2);
        assert_eq!(
            order_list.instrument_id,
            InstrumentId::from("BTCUSDT.BINANCE")
        );
        assert_eq!(order_list.client_order_ids[0], entry.client_order_id());
        assert_eq!(order_list.client_order_ids[1], sl.client_order_id());
        assert_eq!(
            order_list.id,
            OrderListId::new("OL-19700101-000000-001-001-1"),
        );
        assert_eq!(orders[0].order_list_id(), Some(order_list.id));
        assert_eq!(orders[1].order_list_id(), Some(order_list.id));
        assert_eq!(orders[0].init_event().order_list_id, Some(order_list.id));
        assert_eq!(orders[1].init_event().order_list_id, Some(order_list.id));
    }
}
