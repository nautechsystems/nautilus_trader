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

//! User-facing strategy APIs.

use std::{cell::RefCell, fmt::Debug};

use ahash::AHashMap;
use indexmap::IndexMap;
use nautilus_analysis::snapshot::PortfolioStatistics;
use nautilus_common::factories::OrderFactory;
use nautilus_core::{Params, UnixNanos};
use nautilus_model::{
    enums::{ContingencyType, OrderSide, OrderType, TimeInForce, TrailingOffsetType, TriggerType},
    events::PortfolioSnapshot,
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, OrderListId, PositionId,
        Venue,
    },
    orders::{OrderAny, OrderList},
    types::{Currency, Money, Price, Quantity},
};
use nautilus_portfolio::Portfolio;
use rust_decimal::Decimal;
use ustr::Ustr;

use super::{
    Strategy,
    binding::{StrategyBinding, StrategyOrderListBinding},
};

/// User-facing order creation API.
///
/// Calls use either a borrowed [`OrderFactory`] or a handler that provides access to one.
/// With a handler, a call panics if the handler panics or does not run the operation exactly once.
/// Omitting `client_order_id` on any order builder generates a fresh client order ID.
#[derive(Debug)]
pub struct OrderApi<'a> {
    order_factory: ApiBacking<'a, OrderFactory>,
}

#[bon::bon]
impl<'a> OrderApi<'a> {
    pub(crate) const fn new(order_factory: &'a RefCell<OrderFactory>) -> Self {
        Self {
            order_factory: ApiBacking::Native(order_factory),
        }
    }

    /// Creates an order API that reaches its order factory through `handler`.
    ///
    /// Each call on the returned API invokes `handler` once. The handler must run the supplied
    /// operation exactly once against the strategy's order factory.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_handler(handler: &'a ApiHandler<'a, OrderFactory>) -> Self {
        Self {
            order_factory: ApiBacking::Handler(handler),
        }
    }

    /// Generates a new client order ID.
    ///
    /// # Panics
    ///
    /// Panics if the order factory is already mutably borrowed.
    #[must_use]
    pub fn generate_client_order_id(&self) -> ClientOrderId {
        self.with_factory(|factory| factory.generate_client_order_id())
    }

    /// Generates a new order list ID.
    ///
    /// # Panics
    ///
    /// Panics if the order factory is already mutably borrowed.
    #[must_use]
    pub fn generate_order_list_id(&self) -> OrderListId {
        self.with_factory(|factory| factory.generate_order_list_id())
    }

    /// Creates a new market order.
    ///
    /// Defaults `time_in_force` to [`TimeInForce::Gtc`], `reduce_only` to `false`, and
    /// `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn market(
        &self,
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
        self.with_factory(|factory| {
            factory
                .market()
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
        })
    }

    /// Creates a new limit order.
    ///
    /// Defaults `time_in_force` to [`TimeInForce::Gtc`], and `post_only`, `reduce_only`, and
    /// `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn limit(
        &self,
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
        self.with_factory(|factory| {
            factory
                .limit()
                .instrument_id(instrument_id)
                .order_side(order_side)
                .quantity(quantity)
                .price(price)
                .maybe_time_in_force(time_in_force)
                .maybe_expire_time(expire_time)
                .maybe_post_only(post_only)
                .maybe_reduce_only(reduce_only)
                .maybe_quote_quantity(quote_quantity)
                .maybe_display_qty(display_qty)
                .maybe_emulation_trigger(emulation_trigger)
                .maybe_trigger_instrument_id(trigger_instrument_id)
                .maybe_exec_algorithm_id(exec_algorithm_id)
                .maybe_exec_algorithm_params(exec_algorithm_params)
                .maybe_tags(tags)
                .maybe_client_order_id(client_order_id)
                .call()
        })
    }

    /// Creates a new stop-market order.
    ///
    /// Defaults `trigger_type` to [`TriggerType::Default`], `time_in_force` to
    /// [`TimeInForce::Gtc`], and `reduce_only` and `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn stop_market(
        &self,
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
        self.with_factory(|factory| {
            factory
                .stop_market()
                .instrument_id(instrument_id)
                .order_side(order_side)
                .quantity(quantity)
                .trigger_price(trigger_price)
                .maybe_trigger_type(trigger_type)
                .maybe_time_in_force(time_in_force)
                .maybe_expire_time(expire_time)
                .maybe_reduce_only(reduce_only)
                .maybe_quote_quantity(quote_quantity)
                .maybe_display_qty(display_qty)
                .maybe_emulation_trigger(emulation_trigger)
                .maybe_trigger_instrument_id(trigger_instrument_id)
                .maybe_exec_algorithm_id(exec_algorithm_id)
                .maybe_exec_algorithm_params(exec_algorithm_params)
                .maybe_tags(tags)
                .maybe_client_order_id(client_order_id)
                .call()
        })
    }

    /// Creates a new stop-limit order.
    ///
    /// Defaults `trigger_type` to [`TriggerType::Default`], `time_in_force` to
    /// [`TimeInForce::Gtc`], and `post_only`, `reduce_only`, and `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn stop_limit(
        &self,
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
        self.with_factory(|factory| {
            factory
                .stop_limit()
                .instrument_id(instrument_id)
                .order_side(order_side)
                .quantity(quantity)
                .price(price)
                .trigger_price(trigger_price)
                .maybe_trigger_type(trigger_type)
                .maybe_time_in_force(time_in_force)
                .maybe_expire_time(expire_time)
                .maybe_post_only(post_only)
                .maybe_reduce_only(reduce_only)
                .maybe_quote_quantity(quote_quantity)
                .maybe_display_qty(display_qty)
                .maybe_emulation_trigger(emulation_trigger)
                .maybe_trigger_instrument_id(trigger_instrument_id)
                .maybe_exec_algorithm_id(exec_algorithm_id)
                .maybe_exec_algorithm_params(exec_algorithm_params)
                .maybe_tags(tags)
                .maybe_client_order_id(client_order_id)
                .call()
        })
    }

    /// Creates a new market-to-limit order.
    ///
    /// Defaults `time_in_force` to [`TimeInForce::Gtc`], and `reduce_only` and `quote_quantity`
    /// to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn market_to_limit(
        &self,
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
        self.with_factory(|factory| {
            factory
                .market_to_limit()
                .instrument_id(instrument_id)
                .order_side(order_side)
                .quantity(quantity)
                .maybe_time_in_force(time_in_force)
                .maybe_expire_time(expire_time)
                .maybe_reduce_only(reduce_only)
                .maybe_quote_quantity(quote_quantity)
                .maybe_display_qty(display_qty)
                .maybe_exec_algorithm_id(exec_algorithm_id)
                .maybe_exec_algorithm_params(exec_algorithm_params)
                .maybe_tags(tags)
                .maybe_client_order_id(client_order_id)
                .call()
        })
    }

    /// Creates a new market-if-touched order.
    ///
    /// Defaults `trigger_type` to [`TriggerType::Default`], `time_in_force` to
    /// [`TimeInForce::Gtc`], and `reduce_only` and `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn market_if_touched(
        &self,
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
        self.with_factory(|factory| {
            factory
                .market_if_touched()
                .instrument_id(instrument_id)
                .order_side(order_side)
                .quantity(quantity)
                .trigger_price(trigger_price)
                .maybe_trigger_type(trigger_type)
                .maybe_time_in_force(time_in_force)
                .maybe_expire_time(expire_time)
                .maybe_reduce_only(reduce_only)
                .maybe_quote_quantity(quote_quantity)
                .maybe_emulation_trigger(emulation_trigger)
                .maybe_trigger_instrument_id(trigger_instrument_id)
                .maybe_exec_algorithm_id(exec_algorithm_id)
                .maybe_exec_algorithm_params(exec_algorithm_params)
                .maybe_tags(tags)
                .maybe_client_order_id(client_order_id)
                .call()
        })
    }

    /// Creates a new limit-if-touched order.
    ///
    /// Defaults `trigger_type` to [`TriggerType::Default`], `time_in_force` to
    /// [`TimeInForce::Gtc`], and `post_only`, `reduce_only`, and `quote_quantity` to `false`.
    ///
    /// # Panics
    ///
    /// Panics if the order parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn limit_if_touched(
        &self,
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
        self.with_factory(|factory| {
            factory
                .limit_if_touched()
                .instrument_id(instrument_id)
                .order_side(order_side)
                .quantity(quantity)
                .price(price)
                .trigger_price(trigger_price)
                .maybe_trigger_type(trigger_type)
                .maybe_time_in_force(time_in_force)
                .maybe_expire_time(expire_time)
                .maybe_post_only(post_only)
                .maybe_reduce_only(reduce_only)
                .maybe_quote_quantity(quote_quantity)
                .maybe_display_qty(display_qty)
                .maybe_emulation_trigger(emulation_trigger)
                .maybe_trigger_instrument_id(trigger_instrument_id)
                .maybe_exec_algorithm_id(exec_algorithm_id)
                .maybe_exec_algorithm_params(exec_algorithm_params)
                .maybe_tags(tags)
                .maybe_client_order_id(client_order_id)
                .call()
        })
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
    /// Panics if the order parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn trailing_stop_market(
        &self,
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
        self.with_factory(|factory| {
            factory
                .trailing_stop_market()
                .instrument_id(instrument_id)
                .order_side(order_side)
                .quantity(quantity)
                .trailing_offset(trailing_offset)
                .maybe_trailing_offset_type(trailing_offset_type)
                .maybe_activation_price(activation_price)
                .maybe_trigger_price(trigger_price)
                .maybe_trigger_type(trigger_type)
                .maybe_time_in_force(time_in_force)
                .maybe_expire_time(expire_time)
                .maybe_reduce_only(reduce_only)
                .maybe_quote_quantity(quote_quantity)
                .maybe_display_qty(display_qty)
                .maybe_emulation_trigger(emulation_trigger)
                .maybe_trigger_instrument_id(trigger_instrument_id)
                .maybe_exec_algorithm_id(exec_algorithm_id)
                .maybe_exec_algorithm_params(exec_algorithm_params)
                .maybe_tags(tags)
                .maybe_client_order_id(client_order_id)
                .call()
        })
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
    /// Panics if the order parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn trailing_stop_limit(
        &self,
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
        self.with_factory(|factory| {
            factory
                .trailing_stop_limit()
                .instrument_id(instrument_id)
                .order_side(order_side)
                .quantity(quantity)
                .maybe_price(price)
                .limit_offset(limit_offset)
                .trailing_offset(trailing_offset)
                .maybe_trailing_offset_type(trailing_offset_type)
                .maybe_activation_price(activation_price)
                .maybe_trigger_price(trigger_price)
                .maybe_trigger_type(trigger_type)
                .maybe_time_in_force(time_in_force)
                .maybe_expire_time(expire_time)
                .maybe_post_only(post_only)
                .maybe_reduce_only(reduce_only)
                .maybe_quote_quantity(quote_quantity)
                .maybe_display_qty(display_qty)
                .maybe_emulation_trigger(emulation_trigger)
                .maybe_trigger_instrument_id(trigger_instrument_id)
                .maybe_exec_algorithm_id(exec_algorithm_id)
                .maybe_exec_algorithm_params(exec_algorithm_params)
                .maybe_tags(tags)
                .maybe_client_order_id(client_order_id)
                .call()
        })
    }

    /// Creates a new order list from the given orders.
    ///
    /// # Panics
    ///
    /// Panics if the list parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    pub fn create_list(&self, orders: &mut [OrderAny], ts_init: UnixNanos) -> OrderList {
        self.with_factory(|factory| factory.create_list(orders, ts_init))
    }

    /// Creates a bracket order with an entry order and attached take-profit and stop-loss legs.
    ///
    /// # Panics
    ///
    /// Panics if the bracket parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    #[builder]
    pub fn bracket(
        &self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        #[builder(default = false)] quote_quantity: bool,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        #[builder(default = ContingencyType::Ouo)] contingency_type: ContingencyType,
        #[builder(default = OrderType::Market)] entry_order_type: OrderType,
        entry_price: Option<Price>,
        entry_trigger_price: Option<Price>,
        expire_time: Option<UnixNanos>,
        #[builder(default = TimeInForce::Gtc)] time_in_force: TimeInForce,
        #[builder(default = false)] entry_post_only: bool,
        entry_exec_algorithm_id: Option<ExecAlgorithmId>,
        entry_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        #[builder(default = vec![Ustr::from("ENTRY")])] entry_tags: Vec<Ustr>,
        entry_client_order_id: Option<ClientOrderId>,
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
        self.with_factory(|factory| {
            factory
                .bracket()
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
        })
    }

    fn with_factory<R>(&self, operation: impl FnOnce(&mut OrderFactory) -> R) -> R {
        self.order_factory
            .with(|factory| operation(&mut factory.borrow_mut()))
    }
}

/// Builder for submitting a single order with optional routing and execution parameters.
#[must_use = "order submission builders do nothing unless `.call()` is invoked"]
pub struct SubmitOrderBuilder<'a, S: ?Sized> {
    strategy: &'a mut S,
    order: OrderAny,
    position_id: Option<PositionId>,
    client_id: Option<ClientId>,
    params: Option<Params>,
}

impl<'a, S: ?Sized> SubmitOrderBuilder<'a, S> {
    pub(super) const fn new(strategy: &'a mut S, order: OrderAny) -> Self {
        Self {
            strategy,
            order,
            position_id: None,
            client_id: None,
            params: None,
        }
    }

    /// Sets the position ID associated with the order.
    pub const fn position_id(mut self, position_id: PositionId) -> Self {
        self.position_id = Some(position_id);
        self
    }

    /// Sets the optional position ID associated with the order.
    pub const fn maybe_position_id(mut self, position_id: Option<PositionId>) -> Self {
        self.position_id = position_id;
        self
    }

    /// Sets the execution client ID to route the order to.
    pub const fn client_id(mut self, client_id: ClientId) -> Self {
        self.client_id = Some(client_id);
        self
    }

    /// Sets the optional execution client ID to route the order to.
    pub const fn maybe_client_id(mut self, client_id: Option<ClientId>) -> Self {
        self.client_id = client_id;
        self
    }

    /// Sets venue-specific parameters for the submission.
    pub fn params(mut self, params: Params) -> Self {
        self.params = Some(params);
        self
    }

    /// Sets optional venue-specific parameters for the submission.
    pub fn maybe_params(mut self, params: Option<Params>) -> Self {
        self.params = params;
        self
    }

    /// Submits the order using the configured options.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The strategy is not registered.
    /// - The supplied order is not `INITIALIZED`.
    /// - A cached order with the same client order ID is not `INITIALIZED`, `EMULATED`,
    ///   or `RELEASED`.
    /// - Order submission fails.
    pub fn call(self) -> anyhow::Result<()>
    where
        S: Strategy + StrategyBinding,
    {
        self.strategy
            .submit_order(self.order, self.position_id, self.client_id, self.params)
    }
}

impl<S: ?Sized> Debug for SubmitOrderBuilder<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SubmitOrderBuilder))
            .field("order", &self.order)
            .field("position_id", &self.position_id)
            .field("client_id", &self.client_id)
            .field("params", &self.params)
            .finish()
    }
}

/// Builder for submitting an order list with optional routing and execution parameters.
#[must_use = "order list submission builders do nothing unless `.call()` is invoked"]
pub struct SubmitOrderListBuilder<'a, S: ?Sized> {
    strategy: &'a mut S,
    orders: Vec<OrderAny>,
    position_id: Option<PositionId>,
    client_id: Option<ClientId>,
    params: Option<Params>,
}

impl<'a, S: ?Sized> SubmitOrderListBuilder<'a, S> {
    pub(super) const fn new(strategy: &'a mut S, orders: Vec<OrderAny>) -> Self {
        Self {
            strategy,
            orders,
            position_id: None,
            client_id: None,
            params: None,
        }
    }

    /// Sets the position ID associated with the order list.
    pub const fn position_id(mut self, position_id: PositionId) -> Self {
        self.position_id = Some(position_id);
        self
    }

    /// Sets the optional position ID associated with the order list.
    pub const fn maybe_position_id(mut self, position_id: Option<PositionId>) -> Self {
        self.position_id = position_id;
        self
    }

    /// Sets the execution client ID to route the order list to.
    pub const fn client_id(mut self, client_id: ClientId) -> Self {
        self.client_id = Some(client_id);
        self
    }

    /// Sets the optional execution client ID to route the order list to.
    pub const fn maybe_client_id(mut self, client_id: Option<ClientId>) -> Self {
        self.client_id = client_id;
        self
    }

    /// Sets venue-specific parameters for the submission.
    pub fn params(mut self, params: Params) -> Self {
        self.params = Some(params);
        self
    }

    /// Sets optional venue-specific parameters for the submission.
    pub fn maybe_params(mut self, params: Option<Params>) -> Self {
        self.params = params;
        self
    }

    /// Submits the order list using the configured options.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered, the order list is invalid,
    /// or order list submission fails.
    pub fn call(self) -> anyhow::Result<()>
    where
        S: Strategy + StrategyOrderListBinding,
    {
        self.strategy
            .submit_order_list(self.orders, self.position_id, self.client_id, self.params)
    }
}

impl<S: ?Sized> Debug for SubmitOrderListBuilder<'_, S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SubmitOrderListBuilder))
            .field("orders", &self.orders)
            .field("position_id", &self.position_id)
            .field("client_id", &self.client_id)
            .field("params", &self.params)
            .finish()
    }
}

/// User-facing portfolio read API.
///
/// Calls use either a borrowed [`Portfolio`] or a handler that provides access to one.
/// With a handler, a call panics if the handler panics or does not run the operation exactly once.
#[derive(Debug)]
pub struct PortfolioApi<'a> {
    portfolio: ApiBacking<'a, Portfolio>,
}

impl<'a> PortfolioApi<'a> {
    pub(crate) const fn new(portfolio: &'a RefCell<Portfolio>) -> Self {
        Self {
            portfolio: ApiBacking::Native(portfolio),
        }
    }

    /// Creates a portfolio API that reaches its portfolio through `handler`.
    ///
    /// Each call on the returned API invokes `handler` once. The handler must run the supplied
    /// operation exactly once against the strategy's portfolio.
    #[doc(hidden)]
    #[must_use]
    pub const fn from_handler(handler: &'a ApiHandler<'a, Portfolio>) -> Self {
        Self {
            portfolio: ApiBacking::Handler(handler),
        }
    }

    /// Returns `true` if the portfolio has been initialized.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.read(|portfolio| portfolio.is_initialized())
    }

    /// Returns the locked balances for the `account_id`, or for the account issued under `venue`
    /// when no account ID is given.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn balances_locked(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<Currency, Money> {
        self.read(|portfolio| portfolio.balances_locked(venue, account_id))
    }

    /// Returns the initial margin requirements for the `account_id`, or for the account issued
    /// under `venue` when no account ID is given.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn instrument_initial_margins(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<InstrumentId, Money> {
        self.read(|portfolio| portfolio.instrument_initial_margins(venue, account_id))
    }

    /// Returns the maintenance margin requirements for the `account_id`, or for the account
    /// issued under `venue` when no account ID is given.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn instrument_maintenance_margins(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<InstrumentId, Money> {
        self.read(|portfolio| portfolio.instrument_maintenance_margins(venue, account_id))
    }

    /// Returns the unrealized PnLs for all positions at the given venue.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn unrealized_pnls(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> Option<IndexMap<Currency, Money>> {
        self.update(|portfolio| portfolio.unrealized_pnls(venue, account_id, None))
    }

    /// Returns the realized PnLs for all positions at the given venue.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn realized_pnls(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> Option<IndexMap<Currency, Money>> {
        self.update(|portfolio| portfolio.realized_pnls(venue, account_id, None))
    }

    /// Returns net exposures by currency for the given venue.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn net_exposures(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> Option<IndexMap<Currency, Money>> {
        self.read(|portfolio| portfolio.net_exposures(venue, account_id, None))
    }

    /// Returns the unrealized PnL for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn unrealized_pnl(&self, instrument_id: &InstrumentId) -> Option<Money> {
        self.update(|portfolio| portfolio.unrealized_pnl(instrument_id))
    }

    /// Returns the unrealized PnL for the given instrument ID and account filter.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn unrealized_pnl_for_account(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
    ) -> Option<Money> {
        self.update(|portfolio| {
            portfolio.unrealized_pnl_for_account(instrument_id, None, account_id, None)
        })
    }

    /// Returns the realized PnL for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn realized_pnl(&self, instrument_id: &InstrumentId) -> Option<Money> {
        self.update(|portfolio| portfolio.realized_pnl(instrument_id))
    }

    /// Returns the realized PnL for the given instrument ID and account filter.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn realized_pnl_for_account(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
    ) -> Option<Money> {
        self.update(|portfolio| portfolio.realized_pnl_for_account(instrument_id, account_id, None))
    }

    /// Returns the total PnL for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn total_pnl(&self, instrument_id: &InstrumentId) -> Option<Money> {
        self.update(|portfolio| portfolio.total_pnl(instrument_id))
    }

    /// Returns the total PnL for the given instrument ID and account filter.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn total_pnl_for_account(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
    ) -> Option<Money> {
        self.update(|portfolio| {
            portfolio.total_pnl_for_account(instrument_id, None, account_id, None)
        })
    }

    /// Returns the total PnLs for the given venue.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn total_pnls(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> Option<IndexMap<Currency, Money>> {
        self.update(|portfolio| portfolio.total_pnls(venue, account_id, None))
    }

    /// Returns the per-currency mark-to-market value of open positions at the given venue.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn mark_values(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<Currency, Money> {
        self.update(|portfolio| portfolio.mark_values(venue, account_id))
    }

    /// Returns the per-currency total equity for the given venue.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn equity(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<Currency, Money> {
        self.update(|portfolio| portfolio.equity(venue, account_id))
    }

    /// Builds a portfolio snapshot for the given account.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn build_snapshot(&self, account_id: &AccountId) -> Option<PortfolioSnapshot> {
        self.update(|portfolio| portfolio.build_snapshot(account_id))
    }

    /// Returns an owned snapshot of computed portfolio performance statistics.
    ///
    /// Logs and omits PnL statistics and equity series that need unsupported float precision.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn statistics(&self) -> PortfolioStatistics {
        self.read(|portfolio| portfolio.statistics())
    }

    /// Returns the recorded portfolio snapshots for the given account.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn snapshots(&self, account_id: &AccountId) -> Vec<PortfolioSnapshot> {
        self.read(|portfolio| portfolio.snapshots(account_id))
    }

    /// Returns the instruments currently flagged as unpriced for the given venue.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn missing_price_instruments(&self, venue: &Venue) -> Vec<InstrumentId> {
        self.read(|portfolio| portfolio.missing_price_instruments(venue, None))
    }

    /// Returns the net exposure for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn net_exposure(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
    ) -> Option<Money> {
        self.read(|portfolio| portfolio.net_exposure(instrument_id, None, account_id, None))
    }

    /// Returns the net position for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn net_position(&self, instrument_id: &InstrumentId) -> Decimal {
        self.read(|portfolio| portfolio.net_position(instrument_id))
    }

    /// Returns whether the net position is long for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_net_long(&self, instrument_id: &InstrumentId) -> bool {
        self.read(|portfolio| portfolio.is_net_long(instrument_id))
    }

    /// Returns whether the net position is short for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_net_short(&self, instrument_id: &InstrumentId) -> bool {
        self.read(|portfolio| portfolio.is_net_short(instrument_id))
    }

    /// Returns whether the net position is flat for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_net_flat(&self, instrument_id: &InstrumentId) -> bool {
        self.read(|portfolio| portfolio.is_net_flat(instrument_id))
    }

    /// Returns whether every net position is flat.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_completely_net_flat(&self) -> bool {
        self.read(|portfolio| portfolio.is_completely_net_flat())
    }

    /// Returns realized PnLs recorded during portfolio event processing.
    ///
    /// Each record is `(position_id, ts_event, realized_pnl)`.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn recorded_realized_pnls(&self) -> AHashMap<Currency, Vec<(PositionId, UnixNanos, f64)>> {
        self.read(|portfolio| portfolio.recorded_realized_pnls())
    }

    fn read<R>(&self, operation: impl FnOnce(&Portfolio) -> R) -> R {
        self.portfolio
            .with(|portfolio| operation(&portfolio.borrow()))
    }

    fn update<R>(&self, operation: impl FnOnce(&mut Portfolio) -> R) -> R {
        self.portfolio
            .with(|portfolio| operation(&mut portfolio.borrow_mut()))
    }
}

enum ApiBacking<'a, T> {
    Native(&'a RefCell<T>),
    Handler(&'a ApiHandler<'a, T>),
}

type ApiHandler<'a, T> = dyn Fn(&mut dyn FnMut(&RefCell<T>)) + 'a;

impl<T> ApiBacking<'_, T> {
    fn with<R>(&self, operation: impl FnOnce(&RefCell<T>) -> R) -> R {
        match self {
            Self::Native(cell) => operation(cell),
            Self::Handler(handler) => {
                let mut operation = Some(operation);
                let mut result = None;

                handler(&mut |cell| {
                    let operation = operation
                        .take()
                        .expect("handler must run the operation exactly once");
                    result = Some(operation(cell));
                });

                result.expect("handler must run the operation exactly once")
            }
        }
    }
}

impl<T: Debug> Debug for ApiBacking<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native(cell) => cell.fmt(f),
            Self::Handler(_) => f.write_str("Handler"),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::{cache::Cache, clock::VirtualClock, factories::OrderFactory};
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        enums::{AccountType, OrderSide, OrderType},
        events::AccountState,
        identifiers::{AccountId, InstrumentId, StrategyId, TraderId, Venue},
        orders::Order,
        types::{AccountBalance, MarginBalance},
    };
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_order_api_creates_market_order() {
        let trader_id = TraderId::from("TRADER-001");
        let strategy_id = StrategyId::from("S-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let order_factory = RefCell::new(OrderFactory::new(
            trader_id,
            strategy_id,
            None,
            None,
            clock,
            false,
            true,
        ));
        let api = OrderApi::new(&order_factory);
        let instrument_id = InstrumentId::from("AUD/USD.SIM");

        let order = api
            .market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("100000"))
            .call();

        assert_eq!(order.order_type(), OrderType::Market);
        assert_eq!(order.instrument_id(), instrument_id);
        assert_eq!(order.order_side(), OrderSide::Buy);
        assert_eq!(order.quantity(), Quantity::from("100000"));
        assert_eq!(order.time_in_force(), TimeInForce::Gtc);
        assert!(!order.is_reduce_only());
        assert!(!order.is_quote_quantity());
        assert_eq!(order.trader_id(), trader_id);
        assert_eq!(order.strategy_id(), strategy_id);
    }

    #[rstest]
    fn test_order_api_handler_uses_the_supplied_factory() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let order_factory = RefCell::new(OrderFactory::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-001"),
            None,
            None,
            clock,
            false,
            true,
        ));

        let native = OrderApi::new(&order_factory);
        let handler = |operation: &mut dyn FnMut(&RefCell<OrderFactory>)| operation(&order_factory);
        let api = OrderApi::from_handler(&handler);

        let first = native.generate_client_order_id();
        let order = api
            .market()
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .order_side(OrderSide::Sell)
            .quantity(Quantity::from("100000"))
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .tags(vec![Ustr::from("EXIT")])
            .call();
        let last = native.generate_client_order_id();

        assert_eq!(first, ClientOrderId::from("O-19700101-000000-001-001-1"));
        assert_eq!(
            order.client_order_id(),
            ClientOrderId::from("O-19700101-000000-001-001-2")
        );
        assert_eq!(last, ClientOrderId::from("O-19700101-000000-001-001-3"));
        assert_eq!(order.strategy_id(), StrategyId::from("S-001"));
        assert_eq!(order.order_side(), OrderSide::Sell);
        assert_eq!(order.time_in_force(), TimeInForce::Ioc);
        assert!(order.is_reduce_only());
        assert_eq!(order.tags(), Some([Ustr::from("EXIT")].as_slice()));
    }

    #[rstest]
    fn test_order_api_debug_shows_the_native_factory() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let order_factory = RefCell::new(OrderFactory::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-001"),
            None,
            None,
            clock,
            false,
            true,
        ));

        let output = format!("{:?}", OrderApi::new(&order_factory));

        assert_eq!(
            output,
            format!("OrderApi {{ order_factory: {order_factory:?} }}")
        );
    }

    #[rstest]
    #[case::skipped(0)]
    #[case::repeated(2)]
    #[should_panic(expected = "handler must run the operation exactly once")]
    fn test_order_api_handler_must_run_the_operation_once(#[case] runs: usize) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let order_factory = RefCell::new(OrderFactory::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-001"),
            None,
            None,
            clock,
            false,
            true,
        ));

        let handler = |operation: &mut dyn FnMut(&RefCell<OrderFactory>)| {
            for _ in 0..runs {
                operation(&order_factory);
            }
        };

        let api = OrderApi::from_handler(&handler);

        let _ = api.generate_client_order_id();
    }

    #[rstest]
    fn test_order_api_creates_bracket_orders() {
        let trader_id = TraderId::from("TRADER-001");
        let strategy_id = StrategyId::from("S-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let order_factory = RefCell::new(OrderFactory::new(
            trader_id,
            strategy_id,
            None,
            None,
            clock,
            false,
            true,
        ));
        let api = OrderApi::new(&order_factory);
        let instrument_id = InstrumentId::from("AUD/USD.SIM");

        let orders = api
            .bracket()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("100000"))
            .tp_price(Price::from("1.10000"))
            .sl_trigger_price(Price::from("0.90000"))
            .call();

        assert_eq!(orders.len(), 3);
        assert!(
            orders
                .iter()
                .all(|order| order.instrument_id() == instrument_id)
        );
        assert!(orders.iter().all(|order| order.trader_id() == trader_id));
        assert!(
            orders
                .iter()
                .all(|order| order.strategy_id() == strategy_id)
        );
        assert_eq!(orders[0].order_type(), OrderType::Market);
        assert_eq!(orders[0].order_side(), OrderSide::Buy);
        assert_eq!(orders[0].quantity(), Quantity::from("100000"));
        assert_eq!(orders[1].order_type(), OrderType::StopMarket);
        assert_eq!(orders[1].order_side(), OrderSide::Sell);
        assert_eq!(orders[1].trigger_price(), Some(Price::from("0.90000")));
        assert_eq!(orders[2].order_type(), OrderType::Limit);
        assert_eq!(orders[2].order_side(), OrderSide::Sell);
        assert_eq!(orders[2].price(), Some(Price::from("1.10000")));
    }

    #[rstest]
    fn test_order_api_bracket_exits_are_reduce_only_by_default() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let order_factory = RefCell::new(OrderFactory::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-001"),
            None,
            None,
            clock,
            false,
            true,
        ));
        let api = OrderApi::new(&order_factory);

        let orders = api
            .bracket()
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("100000"))
            .tp_price(Price::from("1.10000"))
            .sl_trigger_price(Price::from("0.90000"))
            .call();

        assert!(!orders[0].is_reduce_only(), "entry must not be reduce-only");
        assert!(orders[1].is_reduce_only(), "stop-loss must be reduce-only");
        assert!(
            orders[2].is_reduce_only(),
            "take-profit must be reduce-only"
        );
    }

    #[rstest]
    #[case::tp_disabled(false, true)]
    #[case::sl_disabled(true, false)]
    #[case::both_disabled(false, false)]
    #[case::both_enabled(true, true)]
    fn test_order_api_bracket_overrides_exit_reduce_only(
        #[case] tp_reduce_only: bool,
        #[case] sl_reduce_only: bool,
    ) {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let order_factory = RefCell::new(OrderFactory::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-001"),
            None,
            None,
            clock,
            false,
            true,
        ));
        let api = OrderApi::new(&order_factory);

        let orders = api
            .bracket()
            .instrument_id(InstrumentId::from("AUD/USD.SIM"))
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("100000"))
            .tp_price(Price::from("1.10000"))
            .tp_reduce_only(tp_reduce_only)
            .sl_trigger_price(Price::from("0.90000"))
            .sl_reduce_only(sl_reduce_only)
            .call();

        assert!(!orders[0].is_reduce_only(), "entry must not be reduce-only");
        assert_eq!(orders[1].is_reduce_only(), sl_reduce_only);
        assert_eq!(orders[2].is_reduce_only(), tp_reduce_only);
    }

    #[rstest]
    fn test_portfolio_api_empty_reads_return_empty_values() {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let portfolio = RefCell::new(Portfolio::new(clock, cache, None));
        let api = PortfolioApi::new(&portfolio);
        let venue = Venue::from("SIM");
        let account_id = AccountId::from("SIM-001");
        let instrument_id = InstrumentId::from("AUD/USD.SIM");

        assert!(!api.is_initialized());
        assert!(api.balances_locked(&venue, None).is_empty());
        assert!(api.instrument_initial_margins(&venue, None).is_empty());
        assert!(api.instrument_maintenance_margins(&venue, None).is_empty());
        assert_eq!(api.unrealized_pnls(&venue, None), Some(IndexMap::new()));
        assert_eq!(api.realized_pnls(&venue, None), Some(IndexMap::new()));
        assert_eq!(api.net_exposures(&venue, None), None);
        assert_eq!(api.unrealized_pnl(&instrument_id), None);
        assert_eq!(
            api.unrealized_pnl_for_account(&instrument_id, Some(&account_id)),
            None
        );
        assert_eq!(api.realized_pnl(&instrument_id), None);
        assert_eq!(
            api.realized_pnl_for_account(&instrument_id, Some(&account_id)),
            None
        );
        assert_eq!(api.total_pnl(&instrument_id), None);
        assert_eq!(
            api.total_pnl_for_account(&instrument_id, Some(&account_id)),
            None
        );
        assert_eq!(api.total_pnls(&venue, None), Some(IndexMap::new()));
        assert!(api.mark_values(&venue, None).is_empty());
        assert!(api.equity(&venue, None).is_empty());
        assert_eq!(api.build_snapshot(&account_id), None);
        assert!(api.snapshots(&account_id).is_empty());
        assert!(api.missing_price_instruments(&venue).is_empty());
        assert_eq!(api.net_exposure(&instrument_id, None), None);
        assert_eq!(api.net_position(&instrument_id), Decimal::ZERO);
        assert!(!api.is_net_long(&instrument_id));
        assert!(!api.is_net_short(&instrument_id));
        assert!(api.is_net_flat(&instrument_id));
        assert!(api.is_completely_net_flat());
        assert!(api.recorded_realized_pnls().is_empty());

        let _statistics = api.statistics();
    }

    #[rstest]
    #[case::native(false)]
    #[case::handler(true)]
    fn test_portfolio_api_account_queries_select_account_id(#[case] uses_handler: bool) {
        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let portfolio = RefCell::new(Portfolio::new(clock, cache, None));
        let venue = Venue::from("SIM");
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let total = Money::from("1000 USD");

        for (account_id, locked, initial, maintenance) in [
            ("SIM-001", "100 USD", "30 USD", "15 USD"),
            ("SIM-002", "250 USD", "70 USD", "35 USD"),
        ] {
            let account_id = AccountId::from(account_id);
            let locked = Money::from(locked);
            let initial = Money::from(initial);
            let maintenance = Money::from(maintenance);
            let balance = AccountBalance::new(total, locked, total - locked);
            let margin = MarginBalance::new(initial, maintenance, Some(instrument_id));
            let event_id = UUID4::new();

            let state = AccountState::new(
                account_id,
                AccountType::Margin,
                vec![balance],
                vec![margin],
                true,
                event_id,
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            );
            portfolio.borrow_mut().update_account(&state);
        }

        let handler = |operation: &mut dyn FnMut(&RefCell<Portfolio>)| operation(&portfolio);
        let api = if uses_handler {
            PortfolioApi::from_handler(&handler)
        } else {
            PortfolioApi::new(&portfolio)
        };

        let account_id = AccountId::from("SIM-002");
        let expected_locked = Money::from("250 USD");
        let expected_initial = Money::from("70 USD");
        let expected_maintenance = Money::from("35 USD");

        let balances_locked = api.balances_locked(&venue, Some(&account_id));
        let initial_margins = api.instrument_initial_margins(&venue, Some(&account_id));
        let maintenance_margins = api.instrument_maintenance_margins(&venue, Some(&account_id));

        assert_eq!(
            balances_locked,
            IndexMap::from([(Currency::USD(), expected_locked)])
        );
        assert_eq!(
            initial_margins,
            IndexMap::from([(instrument_id, expected_initial)])
        );
        assert_eq!(
            maintenance_margins,
            IndexMap::from([(instrument_id, expected_maintenance)])
        );
        assert_eq!(
            api.equity(&venue, Some(&account_id)),
            IndexMap::from([(Currency::USD(), total)])
        );
    }

    #[rstest]
    fn test_order_api_trailing_stop_limit_allows_omitted_price() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let order_factory = RefCell::new(OrderFactory::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-001"),
            None,
            None,
            clock,
            false,
            true,
        ));

        let api = OrderApi::new(&order_factory);
        let instrument_id = InstrumentId::from("AUD/USD.SIM");

        let order = api
            .trailing_stop_limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(Quantity::from("10"))
            .limit_offset(Decimal::new(10, 2))
            .trailing_offset(Decimal::new(50, 2))
            .call();

        assert_eq!(order.order_type(), OrderType::TrailingStopLimit);
        assert_eq!(order.price(), None);
        assert_eq!(
            order.trailing_offset_type(),
            Some(TrailingOffsetType::Price)
        );
        assert_eq!(order.trigger_type(), Some(TriggerType::Default));
        assert_eq!(order.time_in_force(), TimeInForce::Gtc);
    }

    #[rstest]
    fn test_order_api_forwards_optional_overrides() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let order_factory = RefCell::new(OrderFactory::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("S-001"),
            None,
            None,
            clock,
            false,
            true,
        ));

        let api = OrderApi::new(&order_factory);
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let exec_algorithm_id = ExecAlgorithmId::from("TWAP");
        let exec_algorithm_params =
            IndexMap::from([(Ustr::from("interval_secs"), Ustr::from("5"))]);
        let tags = vec![Ustr::from("ENTRY"), Ustr::from("ALGO")];
        let client_order_id = ClientOrderId::from("O-CUSTOM-API-1");

        let order = api
            .limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("25"))
            .price(Price::from("1.0500"))
            .time_in_force(TimeInForce::Ioc)
            .quote_quantity(true)
            .exec_algorithm_id(exec_algorithm_id)
            .exec_algorithm_params(exec_algorithm_params.clone())
            .tags(tags.clone())
            .client_order_id(client_order_id)
            .call();

        assert_eq!(order.client_order_id(), client_order_id);
        assert_eq!(order.time_in_force(), TimeInForce::Ioc);
        assert!(order.is_quote_quantity());
        assert_eq!(order.exec_algorithm_id(), Some(exec_algorithm_id));
        assert_eq!(order.exec_algorithm_params(), Some(&exec_algorithm_params));
        assert_eq!(order.tags(), Some(tags.as_slice()));
    }
}
