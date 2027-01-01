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
/// Calls use a borrowed [`OrderFactory`], a handler that provides access to one, or a backend
/// implementation. With a handler, a call panics if the handler panics or does not run the
/// operation exactly once. Omitting `client_order_id` on any order builder generates a fresh
/// client order ID.
#[derive(Debug)]
pub struct OrderApi<'a> {
    order_factory: ApiBacking<'a, OrderFactory, dyn OrderApiBackend + 'a>,
}

#[bon::bon]
impl<'a> OrderApi<'a> {
    pub(crate) const fn new(order_factory: &'a RefCell<OrderFactory>) -> Self {
        Self {
            order_factory: ApiBacking::Cell(CellBacking::Native(order_factory)),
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
            order_factory: ApiBacking::Cell(CellBacking::Handler(handler)),
        }
    }

    /// Creates an order API that delegates each operation to `backend` instead of a native
    /// [`OrderFactory`].
    #[doc(hidden)]
    #[must_use]
    pub const fn from_backend(backend: &'a (dyn OrderApiBackend + 'a)) -> Self {
        Self {
            order_factory: ApiBacking::Backend(backend),
        }
    }

    /// Generates a new client order ID.
    ///
    /// # Panics
    ///
    /// Panics if the order factory is already mutably borrowed.
    #[must_use]
    pub fn generate_client_order_id(&self) -> ClientOrderId {
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.generate_client_order_id(),
            ApiBacking::Cell(ref cell) => {
                cell.with_mut(|factory| factory.generate_client_order_id())
            }
        }
    }

    /// Generates a new order list ID.
    ///
    /// # Panics
    ///
    /// Panics if the order factory is already mutably borrowed.
    #[must_use]
    pub fn generate_order_list_id(&self) -> OrderListId {
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.generate_order_list_id(),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| factory.generate_order_list_id()),
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.market(
                instrument_id,
                order_side,
                quantity,
                time_in_force,
                reduce_only,
                quote_quantity,
                exec_algorithm_id,
                exec_algorithm_params,
                tags,
                client_order_id,
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.limit(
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
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.stop_market(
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
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.stop_limit(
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
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.market_to_limit(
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
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.market_if_touched(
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
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.limit_if_touched(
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
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.trailing_stop_market(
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
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.trailing_stop_limit(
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
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
    }

    /// Creates a new order list from the given orders.
    ///
    /// # Panics
    ///
    /// Panics if the list parameters fail validation or the order factory is already mutably
    /// borrowed.
    #[must_use]
    pub fn create_list(&self, orders: &mut [OrderAny], ts_init: UnixNanos) -> OrderList {
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.create_list(orders, ts_init),
            ApiBacking::Cell(ref cell) => {
                cell.with_mut(|factory| factory.create_list(orders, ts_init))
            }
        }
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
        match self.order_factory {
            ApiBacking::Backend(backend) => backend.bracket(
                instrument_id,
                order_side,
                quantity,
                quote_quantity,
                emulation_trigger,
                trigger_instrument_id,
                contingency_type,
                entry_order_type,
                entry_price,
                entry_trigger_price,
                expire_time,
                time_in_force,
                entry_post_only,
                entry_exec_algorithm_id,
                entry_exec_algorithm_params,
                entry_tags,
                entry_client_order_id,
                tp_order_type,
                tp_price,
                tp_trigger_price,
                tp_trigger_type,
                tp_activation_price,
                tp_trailing_offset,
                tp_trailing_offset_type,
                tp_limit_offset,
                tp_time_in_force,
                tp_post_only,
                tp_reduce_only,
                tp_exec_algorithm_id,
                tp_exec_algorithm_params,
                tp_tags,
                tp_client_order_id,
                sl_order_type,
                sl_trigger_price,
                sl_trigger_type,
                sl_activation_price,
                sl_trailing_offset,
                sl_trailing_offset_type,
                sl_time_in_force,
                sl_reduce_only,
                sl_exec_algorithm_id,
                sl_exec_algorithm_params,
                sl_tags,
                sl_client_order_id,
            ),
            ApiBacking::Cell(ref cell) => cell.with_mut(|factory| {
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
            }),
        }
    }
}

/// Backend for [`OrderApi`] operations without a native [`OrderFactory`].
///
/// Single-order builders on [`OrderApi`] forward omitted optional fields (including
/// `client_order_id`, `time_in_force`, `reduce_only`, and `trigger_type`) as `None`;
/// implementations must generate a fresh client order ID and apply the documented [`OrderApi`]
/// defaults in those cases. [`OrderApiBackend::bracket`] receives already-resolved defaults.
#[doc(hidden)]
#[allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::too_many_arguments,
    reason = "mirrors the OrderApi builder surface"
)]
pub trait OrderApiBackend {
    fn generate_client_order_id(&self) -> ClientOrderId;

    fn generate_order_list_id(&self) -> OrderListId;

    fn market(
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
    ) -> OrderAny;

    fn limit(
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
    ) -> OrderAny;

    fn stop_market(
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
    ) -> OrderAny;

    fn stop_limit(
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
    ) -> OrderAny;

    fn market_to_limit(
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
    ) -> OrderAny;

    fn market_if_touched(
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
    ) -> OrderAny;

    fn limit_if_touched(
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
    ) -> OrderAny;

    fn trailing_stop_market(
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
    ) -> OrderAny;

    fn trailing_stop_limit(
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
    ) -> OrderAny;

    fn create_list(&self, orders: &mut [OrderAny], ts_init: UnixNanos) -> OrderList;

    #[expect(
        clippy::fn_params_excessive_bools,
        reason = "matches OrderFactory::bracket signature"
    )]
    fn bracket(
        &self,
        instrument_id: InstrumentId,
        order_side: OrderSide,
        quantity: Quantity,
        quote_quantity: bool,
        emulation_trigger: Option<TriggerType>,
        trigger_instrument_id: Option<InstrumentId>,
        contingency_type: ContingencyType,
        entry_order_type: OrderType,
        entry_price: Option<Price>,
        entry_trigger_price: Option<Price>,
        expire_time: Option<UnixNanos>,
        time_in_force: TimeInForce,
        entry_post_only: bool,
        entry_exec_algorithm_id: Option<ExecAlgorithmId>,
        entry_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        entry_tags: Vec<Ustr>,
        entry_client_order_id: Option<ClientOrderId>,
        tp_order_type: OrderType,
        tp_price: Option<Price>,
        tp_trigger_price: Option<Price>,
        tp_trigger_type: TriggerType,
        tp_activation_price: Option<Price>,
        tp_trailing_offset: Option<Decimal>,
        tp_trailing_offset_type: TrailingOffsetType,
        tp_limit_offset: Option<Decimal>,
        tp_time_in_force: TimeInForce,
        tp_post_only: bool,
        tp_reduce_only: bool,
        tp_exec_algorithm_id: Option<ExecAlgorithmId>,
        tp_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        tp_tags: Vec<Ustr>,
        tp_client_order_id: Option<ClientOrderId>,
        sl_order_type: OrderType,
        sl_trigger_price: Option<Price>,
        sl_trigger_type: TriggerType,
        sl_activation_price: Option<Price>,
        sl_trailing_offset: Option<Decimal>,
        sl_trailing_offset_type: TrailingOffsetType,
        sl_time_in_force: TimeInForce,
        sl_reduce_only: bool,
        sl_exec_algorithm_id: Option<ExecAlgorithmId>,
        sl_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
        sl_tags: Vec<Ustr>,
        sl_client_order_id: Option<ClientOrderId>,
    ) -> Vec<OrderAny>;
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
/// Calls use a borrowed [`Portfolio`], a handler that provides access to one, or a backend
/// implementation. With a handler, a call panics if the handler panics or does not run the
/// operation exactly once.
#[derive(Debug)]
pub struct PortfolioApi<'a> {
    portfolio: ApiBacking<'a, Portfolio, dyn PortfolioApiBackend + 'a>,
}

impl<'a> PortfolioApi<'a> {
    pub(crate) const fn new(portfolio: &'a RefCell<Portfolio>) -> Self {
        Self {
            portfolio: ApiBacking::Cell(CellBacking::Native(portfolio)),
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
            portfolio: ApiBacking::Cell(CellBacking::Handler(handler)),
        }
    }

    /// Creates a portfolio API that delegates each query to `backend` instead of a native
    /// [`Portfolio`].
    #[doc(hidden)]
    #[must_use]
    pub const fn from_backend(backend: &'a (dyn PortfolioApiBackend + 'a)) -> Self {
        Self {
            portfolio: ApiBacking::Backend(backend),
        }
    }

    /// Returns `true` if the portfolio has been initialized.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.read(
            Portfolio::is_initialized,
            PortfolioApiBackend::is_initialized,
        )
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
        self.read(
            |portfolio| portfolio.balances_locked(venue, account_id),
            |backend| backend.balances_locked(venue, account_id),
        )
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
        self.read(
            |portfolio| portfolio.instrument_initial_margins(venue, account_id),
            |backend| backend.instrument_initial_margins(venue, account_id),
        )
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
        self.read(
            |portfolio| portfolio.instrument_maintenance_margins(venue, account_id),
            |backend| backend.instrument_maintenance_margins(venue, account_id),
        )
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
        self.update(
            |portfolio| portfolio.unrealized_pnls(venue, account_id, None),
            |backend| backend.unrealized_pnls(venue, account_id),
        )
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
        self.update(
            |portfolio| portfolio.realized_pnls(venue, account_id, None),
            |backend| backend.realized_pnls(venue, account_id),
        )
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
        self.read(
            |portfolio| portfolio.net_exposures(venue, account_id, None),
            |backend| backend.net_exposures(venue, account_id),
        )
    }

    /// Returns the unrealized PnL for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn unrealized_pnl(&self, instrument_id: &InstrumentId) -> Option<Money> {
        self.update(
            |portfolio| portfolio.unrealized_pnl(instrument_id),
            |backend| backend.unrealized_pnl(instrument_id),
        )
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
        self.update(
            |portfolio| portfolio.unrealized_pnl_for_account(instrument_id, None, account_id, None),
            |backend| backend.unrealized_pnl_for_account(instrument_id, account_id),
        )
    }

    /// Returns the realized PnL for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn realized_pnl(&self, instrument_id: &InstrumentId) -> Option<Money> {
        self.update(
            |portfolio| portfolio.realized_pnl(instrument_id),
            |backend| backend.realized_pnl(instrument_id),
        )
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
        self.update(
            |portfolio| portfolio.realized_pnl_for_account(instrument_id, account_id, None),
            |backend| backend.realized_pnl_for_account(instrument_id, account_id),
        )
    }

    /// Returns the total PnL for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn total_pnl(&self, instrument_id: &InstrumentId) -> Option<Money> {
        self.update(
            |portfolio| portfolio.total_pnl(instrument_id),
            |backend| backend.total_pnl(instrument_id),
        )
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
        self.update(
            |portfolio| portfolio.total_pnl_for_account(instrument_id, None, account_id, None),
            |backend| backend.total_pnl_for_account(instrument_id, account_id),
        )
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
        self.update(
            |portfolio| portfolio.total_pnls(venue, account_id, None),
            |backend| backend.total_pnls(venue, account_id),
        )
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
        self.update(
            |portfolio| portfolio.mark_values(venue, account_id),
            |backend| backend.mark_values(venue, account_id),
        )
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
        self.update(
            |portfolio| portfolio.equity(venue, account_id),
            |backend| backend.equity(venue, account_id),
        )
    }

    /// Builds a portfolio snapshot for the given account.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already borrowed.
    #[must_use]
    pub fn build_snapshot(&self, account_id: &AccountId) -> Option<PortfolioSnapshot> {
        self.update(
            |portfolio| portfolio.build_snapshot(account_id),
            |backend| backend.build_snapshot(account_id),
        )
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
        self.read(Portfolio::statistics, PortfolioApiBackend::statistics)
    }

    /// Returns the recorded portfolio snapshots for the given account.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn snapshots(&self, account_id: &AccountId) -> Vec<PortfolioSnapshot> {
        self.read(
            |portfolio| portfolio.snapshots(account_id),
            |backend| backend.snapshots(account_id),
        )
    }

    /// Returns the instruments currently flagged as unpriced for the given venue.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn missing_price_instruments(&self, venue: &Venue) -> Vec<InstrumentId> {
        self.read(
            |portfolio| portfolio.missing_price_instruments(venue, None),
            |backend| backend.missing_price_instruments(venue),
        )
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
        self.read(
            |portfolio| portfolio.net_exposure(instrument_id, None, account_id, None),
            |backend| backend.net_exposure(instrument_id, account_id),
        )
    }

    /// Returns the net position for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn net_position(&self, instrument_id: &InstrumentId) -> Decimal {
        self.read(
            |portfolio| portfolio.net_position(instrument_id),
            |backend| backend.net_position(instrument_id),
        )
    }

    /// Returns whether the net position is long for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_net_long(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |portfolio| portfolio.is_net_long(instrument_id),
            |backend| backend.is_net_long(instrument_id),
        )
    }

    /// Returns whether the net position is short for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_net_short(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |portfolio| portfolio.is_net_short(instrument_id),
            |backend| backend.is_net_short(instrument_id),
        )
    }

    /// Returns whether the net position is flat for the given instrument ID.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_net_flat(&self, instrument_id: &InstrumentId) -> bool {
        self.read(
            |portfolio| portfolio.is_net_flat(instrument_id),
            |backend| backend.is_net_flat(instrument_id),
        )
    }

    /// Returns whether every net position is flat.
    ///
    /// # Panics
    ///
    /// Panics if the portfolio is already mutably borrowed.
    #[must_use]
    pub fn is_completely_net_flat(&self) -> bool {
        self.read(
            Portfolio::is_completely_net_flat,
            PortfolioApiBackend::is_completely_net_flat,
        )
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
        self.read(
            Portfolio::recorded_realized_pnls,
            PortfolioApiBackend::recorded_realized_pnls,
        )
    }

    fn read<R>(
        &self,
        with_portfolio: impl FnOnce(&Portfolio) -> R,
        with_backend: impl FnOnce(&'a (dyn PortfolioApiBackend + 'a)) -> R,
    ) -> R {
        match self.portfolio {
            ApiBacking::Backend(backend) => with_backend(backend),
            ApiBacking::Cell(ref cell) => cell.with_ref(with_portfolio),
        }
    }

    fn update<R>(
        &self,
        with_portfolio: impl FnOnce(&mut Portfolio) -> R,
        with_backend: impl FnOnce(&'a (dyn PortfolioApiBackend + 'a)) -> R,
    ) -> R {
        match self.portfolio {
            ApiBacking::Backend(backend) => with_backend(backend),
            ApiBacking::Cell(ref cell) => cell.with_mut(with_portfolio),
        }
    }
}

/// Backend for [`PortfolioApi`] queries without a native [`Portfolio`].
#[doc(hidden)]
#[allow(
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    reason = "mirrors the PortfolioApi read surface"
)]
pub trait PortfolioApiBackend {
    fn is_initialized(&self) -> bool;

    fn balances_locked(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<Currency, Money>;

    fn instrument_initial_margins(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<InstrumentId, Money>;

    fn instrument_maintenance_margins(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<InstrumentId, Money>;

    fn unrealized_pnls(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> Option<IndexMap<Currency, Money>>;

    fn realized_pnls(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> Option<IndexMap<Currency, Money>>;

    fn net_exposures(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> Option<IndexMap<Currency, Money>>;

    fn unrealized_pnl(&self, instrument_id: &InstrumentId) -> Option<Money>;

    fn unrealized_pnl_for_account(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
    ) -> Option<Money>;

    fn realized_pnl(&self, instrument_id: &InstrumentId) -> Option<Money>;

    fn realized_pnl_for_account(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
    ) -> Option<Money>;

    fn total_pnl(&self, instrument_id: &InstrumentId) -> Option<Money>;

    fn total_pnl_for_account(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
    ) -> Option<Money>;

    fn total_pnls(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> Option<IndexMap<Currency, Money>>;

    fn mark_values(
        &self,
        venue: &Venue,
        account_id: Option<&AccountId>,
    ) -> IndexMap<Currency, Money>;

    fn equity(&self, venue: &Venue, account_id: Option<&AccountId>) -> IndexMap<Currency, Money>;

    fn build_snapshot(&self, account_id: &AccountId) -> Option<PortfolioSnapshot>;

    fn statistics(&self) -> PortfolioStatistics;

    fn snapshots(&self, account_id: &AccountId) -> Vec<PortfolioSnapshot>;

    fn missing_price_instruments(&self, venue: &Venue) -> Vec<InstrumentId>;

    fn net_exposure(
        &self,
        instrument_id: &InstrumentId,
        account_id: Option<&AccountId>,
    ) -> Option<Money>;

    fn net_position(&self, instrument_id: &InstrumentId) -> Decimal;

    fn is_net_long(&self, instrument_id: &InstrumentId) -> bool;

    fn is_net_short(&self, instrument_id: &InstrumentId) -> bool;

    fn is_net_flat(&self, instrument_id: &InstrumentId) -> bool;

    fn is_completely_net_flat(&self) -> bool;

    fn recorded_realized_pnls(&self) -> AHashMap<Currency, Vec<(PositionId, UnixNanos, f64)>>;
}

enum CellBacking<'a, T> {
    Native(&'a RefCell<T>),
    Handler(&'a ApiHandler<'a, T>),
}

impl<T> CellBacking<'_, T> {
    fn with_cell<R>(&self, operation: impl FnOnce(&RefCell<T>) -> R) -> R {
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

    fn with_ref<R>(&self, operation: impl FnOnce(&T) -> R) -> R {
        self.with_cell(|cell| operation(&cell.borrow()))
    }

    fn with_mut<R>(&self, operation: impl FnOnce(&mut T) -> R) -> R {
        self.with_cell(|cell| operation(&mut cell.borrow_mut()))
    }
}

impl<T: Debug> Debug for CellBacking<'_, T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Native(cell) => cell.fmt(f),
            Self::Handler(_) => f.write_str("Handler"),
        }
    }
}

enum ApiBacking<'a, T, B: ?Sized> {
    Cell(CellBacking<'a, T>),
    Backend(&'a B),
}

type ApiHandler<'a, T> = dyn Fn(&mut dyn FnMut(&RefCell<T>)) + 'a;

impl<T: Debug, B: ?Sized> Debug for ApiBacking<'_, T, B> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Cell(cell) => cell.fmt(f),
            Self::Backend(_) => f.write_str("Backend"),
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

    #[rstest]
    fn test_order_api_backend_forwards_every_operation() {
        struct RecordingOrderBackend {
            factory: RefCell<OrderFactory>,
            calls: RefCell<Vec<&'static str>>,
        }

        impl OrderApiBackend for RecordingOrderBackend {
            fn generate_client_order_id(&self) -> ClientOrderId {
                self.calls.borrow_mut().push("generate_client_order_id");
                self.factory.borrow_mut().generate_client_order_id()
            }

            fn generate_order_list_id(&self) -> OrderListId {
                self.calls.borrow_mut().push("generate_order_list_id");
                self.factory.borrow_mut().generate_order_list_id()
            }

            fn market(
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
                self.calls.borrow_mut().push("market");
                self.factory
                    .borrow_mut()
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
            }

            fn limit(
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
                self.calls.borrow_mut().push("limit");
                self.factory
                    .borrow_mut()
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
            }

            fn stop_market(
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
                self.calls.borrow_mut().push("stop_market");
                self.factory
                    .borrow_mut()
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
            }

            fn stop_limit(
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
                self.calls.borrow_mut().push("stop_limit");
                self.factory
                    .borrow_mut()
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
            }

            fn market_to_limit(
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
                self.calls.borrow_mut().push("market_to_limit");
                self.factory
                    .borrow_mut()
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
            }

            fn market_if_touched(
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
                self.calls.borrow_mut().push("market_if_touched");
                self.factory
                    .borrow_mut()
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
            }

            fn limit_if_touched(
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
                self.calls.borrow_mut().push("limit_if_touched");
                self.factory
                    .borrow_mut()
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
            }

            fn trailing_stop_market(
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
                self.calls.borrow_mut().push("trailing_stop_market");
                self.factory
                    .borrow_mut()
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
            }

            fn trailing_stop_limit(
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
                self.calls.borrow_mut().push("trailing_stop_limit");
                self.factory
                    .borrow_mut()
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
            }

            fn create_list(&self, orders: &mut [OrderAny], ts_init: UnixNanos) -> OrderList {
                self.calls.borrow_mut().push("create_list");
                self.factory.borrow_mut().create_list(orders, ts_init)
            }

            fn bracket(
                &self,
                instrument_id: InstrumentId,
                order_side: OrderSide,
                quantity: Quantity,
                quote_quantity: bool,
                emulation_trigger: Option<TriggerType>,
                trigger_instrument_id: Option<InstrumentId>,
                contingency_type: ContingencyType,
                entry_order_type: OrderType,
                entry_price: Option<Price>,
                entry_trigger_price: Option<Price>,
                expire_time: Option<UnixNanos>,
                time_in_force: TimeInForce,
                entry_post_only: bool,
                entry_exec_algorithm_id: Option<ExecAlgorithmId>,
                entry_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
                entry_tags: Vec<Ustr>,
                entry_client_order_id: Option<ClientOrderId>,
                tp_order_type: OrderType,
                tp_price: Option<Price>,
                tp_trigger_price: Option<Price>,
                tp_trigger_type: TriggerType,
                tp_activation_price: Option<Price>,
                tp_trailing_offset: Option<Decimal>,
                tp_trailing_offset_type: TrailingOffsetType,
                tp_limit_offset: Option<Decimal>,
                tp_time_in_force: TimeInForce,
                tp_post_only: bool,
                tp_reduce_only: bool,
                tp_exec_algorithm_id: Option<ExecAlgorithmId>,
                tp_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
                tp_tags: Vec<Ustr>,
                tp_client_order_id: Option<ClientOrderId>,
                sl_order_type: OrderType,
                sl_trigger_price: Option<Price>,
                sl_trigger_type: TriggerType,
                sl_activation_price: Option<Price>,
                sl_trailing_offset: Option<Decimal>,
                sl_trailing_offset_type: TrailingOffsetType,
                sl_time_in_force: TimeInForce,
                sl_reduce_only: bool,
                sl_exec_algorithm_id: Option<ExecAlgorithmId>,
                sl_exec_algorithm_params: Option<IndexMap<Ustr, Ustr>>,
                sl_tags: Vec<Ustr>,
                sl_client_order_id: Option<ClientOrderId>,
            ) -> Vec<OrderAny> {
                self.calls.borrow_mut().push("bracket");
                self.factory
                    .borrow_mut()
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
            }
        }

        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let backend = RecordingOrderBackend {
            factory: RefCell::new(OrderFactory::new(
                TraderId::from("TRADER-001"),
                StrategyId::from("S-001"),
                None,
                None,
                clock,
                false,
                true,
            )),
            calls: RefCell::new(Vec::new()),
        };

        let api = OrderApi::from_backend(&backend);
        assert_eq!(format!("{api:?}"), "OrderApi { order_factory: Backend }");

        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let qty = Quantity::from("10");
        let price = Price::from("1.0500");
        let trigger = Price::from("1.0200");
        let expire = UnixNanos::from(1_800_000_000_000_000_000);
        let display = Quantity::from("3");
        let custom_tag = vec![Ustr::from("CUSTOM")];
        let exec_algo_id = ExecAlgorithmId::from("TWAP");
        let exec_algo_params = IndexMap::from([(Ustr::from("horizon_secs"), Ustr::from("60"))]);
        let tp_algo_id = ExecAlgorithmId::from("TWAP-TP");
        let tp_algo_params = IndexMap::from([(Ustr::from("leg"), Ustr::from("tp"))]);
        let sl_algo_id = ExecAlgorithmId::from("TWAP-SL");
        let sl_algo_params = IndexMap::from([(Ustr::from("leg"), Ustr::from("sl"))]);

        let client_id_1 = api.generate_client_order_id();
        let client_id_2 = api.generate_client_order_id();
        assert_ne!(client_id_1, client_id_2);
        let list_id_1 = api.generate_order_list_id();
        let list_id_2 = api.generate_order_list_id();
        assert_ne!(list_id_1, list_id_2);

        let mut market = api
            .market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(qty)
            .time_in_force(TimeInForce::Ioc)
            .reduce_only(true)
            .quote_quantity(true)
            .exec_algorithm_id(exec_algo_id)
            .exec_algorithm_params(exec_algo_params.clone())
            .tags(custom_tag.clone())
            .client_order_id(ClientOrderId::from("O-MKT"))
            .call();
        assert_eq!(market.client_order_id(), ClientOrderId::from("O-MKT"));
        assert_eq!(market.time_in_force(), TimeInForce::Ioc);
        assert!(market.is_reduce_only());
        assert!(market.is_quote_quantity());
        assert_eq!(market.exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(market.exec_algorithm_params(), Some(&exec_algo_params));
        assert_eq!(market.tags(), Some(custom_tag.as_slice()));

        let limit = api
            .limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(qty)
            .price(price)
            .time_in_force(TimeInForce::Gtd)
            .expire_time(expire)
            .post_only(true)
            .reduce_only(false)
            .display_qty(display)
            .emulation_trigger(TriggerType::BidAsk)
            .exec_algorithm_id(exec_algo_id)
            .exec_algorithm_params(exec_algo_params.clone())
            .client_order_id(ClientOrderId::from("O-LMT"))
            .call();
        assert_eq!(limit.client_order_id(), ClientOrderId::from("O-LMT"));
        assert_eq!(limit.price(), Some(price));
        assert_eq!(limit.expire_time(), Some(expire));
        assert!(limit.is_post_only());
        assert!(!limit.is_reduce_only());
        assert_eq!(limit.display_qty(), Some(display));
        assert_eq!(limit.emulation_trigger(), Some(TriggerType::BidAsk));
        assert_eq!(limit.exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(limit.exec_algorithm_params(), Some(&exec_algo_params));

        let stop_market = api
            .stop_market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(qty)
            .trigger_price(trigger)
            .trigger_type(TriggerType::LastPrice)
            .reduce_only(true)
            .exec_algorithm_id(exec_algo_id)
            .exec_algorithm_params(exec_algo_params.clone())
            .call();
        assert_eq!(stop_market.trigger_price(), Some(trigger));
        assert_eq!(stop_market.trigger_type(), Some(TriggerType::LastPrice));
        assert!(stop_market.is_reduce_only());
        assert_eq!(stop_market.exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(stop_market.exec_algorithm_params(), Some(&exec_algo_params));

        let stop_limit = api
            .stop_limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(qty)
            .price(price)
            .trigger_price(trigger)
            .trigger_type(TriggerType::MarkPrice)
            .post_only(true)
            .reduce_only(false)
            .exec_algorithm_id(exec_algo_id)
            .exec_algorithm_params(exec_algo_params.clone())
            .call();
        assert_eq!(stop_limit.price(), Some(price));
        assert_eq!(stop_limit.trigger_price(), Some(trigger));
        assert_eq!(stop_limit.trigger_type(), Some(TriggerType::MarkPrice));
        assert!(stop_limit.is_post_only());
        assert!(!stop_limit.is_reduce_only());
        assert_eq!(stop_limit.exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(stop_limit.exec_algorithm_params(), Some(&exec_algo_params));

        let mtl = api
            .market_to_limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(qty)
            .display_qty(display)
            .exec_algorithm_id(exec_algo_id)
            .exec_algorithm_params(exec_algo_params.clone())
            .call();
        assert_eq!(mtl.display_qty(), Some(display));
        assert_eq!(mtl.exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(mtl.exec_algorithm_params(), Some(&exec_algo_params));

        let mit = api
            .market_if_touched()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(qty)
            .trigger_price(trigger)
            .exec_algorithm_id(exec_algo_id)
            .exec_algorithm_params(exec_algo_params.clone())
            .call();
        assert_eq!(mit.trigger_price(), Some(trigger));
        assert_eq!(mit.exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(mit.exec_algorithm_params(), Some(&exec_algo_params));

        let lit = api
            .limit_if_touched()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(qty)
            .price(price)
            .trigger_price(trigger)
            .post_only(true)
            .exec_algorithm_id(exec_algo_id)
            .exec_algorithm_params(exec_algo_params.clone())
            .call();
        assert_eq!(lit.price(), Some(price));
        assert_eq!(lit.trigger_price(), Some(trigger));
        assert!(lit.is_post_only());
        assert_eq!(lit.exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(lit.exec_algorithm_params(), Some(&exec_algo_params));

        let tsm = api
            .trailing_stop_market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(qty)
            .activation_price(price)
            .trailing_offset(Decimal::new(50, 2))
            .exec_algorithm_id(exec_algo_id)
            .exec_algorithm_params(exec_algo_params.clone())
            .call();
        assert_eq!(tsm.activation_price(), Some(price));
        assert_eq!(tsm.trailing_offset(), Some(Decimal::new(50, 2)));
        assert_eq!(tsm.exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(tsm.exec_algorithm_params(), Some(&exec_algo_params));

        let tsl = api
            .trailing_stop_limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(qty)
            .activation_price(trigger)
            .limit_offset(Decimal::new(10, 2))
            .trailing_offset(Decimal::new(50, 2))
            .post_only(true)
            .reduce_only(false)
            .exec_algorithm_id(exec_algo_id)
            .exec_algorithm_params(exec_algo_params.clone())
            .call();
        assert_eq!(tsl.activation_price(), Some(trigger));
        assert_eq!(tsl.limit_offset(), Some(Decimal::new(10, 2)));
        assert_eq!(tsl.trailing_offset(), Some(Decimal::new(50, 2)));
        assert!(tsl.is_post_only());
        assert!(!tsl.is_reduce_only());
        assert_eq!(tsl.exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(tsl.exec_algorithm_params(), Some(&exec_algo_params));

        let list = api.create_list(std::slice::from_mut(&mut market), UnixNanos::from(10));
        assert_eq!(list.client_order_ids, vec![ClientOrderId::from("O-MKT")]);
        assert_eq!(market.order_list_id(), Some(list.id));
        assert_eq!(list.ts_init, UnixNanos::from(10));

        let trigger_instrument_id = InstrumentId::from("GBP/USD.SIM");
        let bracket = api
            .bracket()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(qty)
            .quote_quantity(true)
            .emulation_trigger(TriggerType::LastPrice)
            .trigger_instrument_id(trigger_instrument_id)
            .contingency_type(ContingencyType::Oco)
            .entry_order_type(OrderType::StopLimit)
            .entry_price(Price::from("1.0050"))
            .entry_trigger_price(Price::from("1.0020"))
            .expire_time(UnixNanos::from(99))
            .time_in_force(TimeInForce::Gtd)
            .entry_post_only(true)
            .entry_exec_algorithm_id(exec_algo_id)
            .entry_exec_algorithm_params(exec_algo_params.clone())
            .entry_tags(vec![Ustr::from("E-TAG")])
            .entry_client_order_id(ClientOrderId::from("O-BRK-ENTRY"))
            .tp_order_type(OrderType::LimitIfTouched)
            .tp_price(Price::from("1.1000"))
            .tp_trigger_price(Price::from("1.1050"))
            .tp_trigger_type(TriggerType::MidPoint)
            .tp_time_in_force(TimeInForce::Day)
            .tp_post_only(false)
            .tp_reduce_only(false)
            .tp_exec_algorithm_id(tp_algo_id)
            .tp_exec_algorithm_params(tp_algo_params.clone())
            .tp_tags(vec![Ustr::from("TP-TAG")])
            .tp_client_order_id(ClientOrderId::from("O-BRK-TP"))
            .sl_trigger_price(Price::from("0.9000"))
            .sl_trigger_type(TriggerType::MarkPrice)
            .sl_time_in_force(TimeInForce::Gtc)
            .sl_reduce_only(true)
            .sl_exec_algorithm_id(sl_algo_id)
            .sl_exec_algorithm_params(sl_algo_params.clone())
            .sl_tags(vec![Ustr::from("SL-TAG")])
            .sl_client_order_id(ClientOrderId::from("O-BRK-SL"))
            .call();
        assert_eq!(bracket.len(), 3);
        assert_eq!(
            bracket[0].client_order_id(),
            ClientOrderId::from("O-BRK-ENTRY")
        );
        assert_eq!(bracket[0].order_type(), OrderType::StopLimit);
        assert_eq!(bracket[0].price(), Some(Price::from("1.0050")));
        assert_eq!(bracket[0].trigger_price(), Some(Price::from("1.0020")));
        assert_eq!(bracket[0].expire_time(), Some(UnixNanos::from(99)));
        assert_eq!(bracket[0].time_in_force(), TimeInForce::Gtd);
        assert!(bracket[0].is_post_only());
        assert!(bracket[0].is_quote_quantity());
        assert_eq!(bracket[0].emulation_trigger(), Some(TriggerType::LastPrice));
        assert_eq!(
            bracket[0].trigger_instrument_id(),
            Some(trigger_instrument_id)
        );
        assert_eq!(bracket[0].tags(), Some(&[Ustr::from("E-TAG")][..]));
        assert_eq!(bracket[0].exec_algorithm_id(), Some(exec_algo_id));
        assert_eq!(bracket[0].exec_algorithm_params(), Some(&exec_algo_params));

        assert_eq!(
            bracket[1].client_order_id(),
            ClientOrderId::from("O-BRK-SL")
        );
        assert_eq!(bracket[1].contingency_type(), Some(ContingencyType::Oco));
        assert_eq!(bracket[1].trigger_price(), Some(Price::from("0.9000")));
        assert_eq!(bracket[1].trigger_type(), Some(TriggerType::MarkPrice));
        assert_eq!(bracket[1].time_in_force(), TimeInForce::Gtc);
        assert!(bracket[1].is_reduce_only());
        assert_eq!(bracket[1].tags(), Some(&[Ustr::from("SL-TAG")][..]));
        assert_eq!(bracket[1].exec_algorithm_id(), Some(sl_algo_id));
        assert_eq!(bracket[1].exec_algorithm_params(), Some(&sl_algo_params));

        assert_eq!(
            bracket[2].client_order_id(),
            ClientOrderId::from("O-BRK-TP")
        );
        assert_eq!(bracket[2].order_type(), OrderType::LimitIfTouched);
        assert_eq!(bracket[2].contingency_type(), Some(ContingencyType::Oco));
        assert_eq!(bracket[2].price(), Some(Price::from("1.1000")));
        assert_eq!(bracket[2].trigger_price(), Some(Price::from("1.1050")));
        assert_eq!(bracket[2].trigger_type(), Some(TriggerType::MidPoint));
        assert_eq!(bracket[2].time_in_force(), TimeInForce::Day);
        assert!(!bracket[2].is_post_only());
        assert!(!bracket[2].is_reduce_only());
        assert_eq!(bracket[2].tags(), Some(&[Ustr::from("TP-TAG")][..]));
        assert_eq!(bracket[2].exec_algorithm_id(), Some(tp_algo_id));
        assert_eq!(bracket[2].exec_algorithm_params(), Some(&tp_algo_params));

        assert_eq!(
            backend.calls.borrow().as_slice(),
            &[
                "generate_client_order_id",
                "generate_client_order_id",
                "generate_order_list_id",
                "generate_order_list_id",
                "market",
                "limit",
                "stop_market",
                "stop_limit",
                "market_to_limit",
                "market_if_touched",
                "limit_if_touched",
                "trailing_stop_market",
                "trailing_stop_limit",
                "create_list",
                "bracket",
            ]
        );
    }

    #[rstest]
    fn test_portfolio_api_backend_forwards_every_operation() {
        struct RecordingPortfolioBackend {
            portfolio: RefCell<Portfolio>,
            calls: RefCell<Vec<String>>,
        }

        fn fmt_account(account_id: Option<&AccountId>) -> String {
            account_id.map_or_else(|| "None".to_string(), ToString::to_string)
        }

        impl PortfolioApiBackend for RecordingPortfolioBackend {
            fn is_initialized(&self) -> bool {
                self.calls.borrow_mut().push("is_initialized".to_string());
                self.portfolio.borrow().is_initialized()
            }

            fn balances_locked(
                &self,
                venue: &Venue,
                account_id: Option<&AccountId>,
            ) -> IndexMap<Currency, Money> {
                self.calls.borrow_mut().push(format!(
                    "balances_locked:{venue}:{}",
                    fmt_account(account_id)
                ));
                self.portfolio.borrow().balances_locked(venue, account_id)
            }

            fn instrument_initial_margins(
                &self,
                venue: &Venue,
                account_id: Option<&AccountId>,
            ) -> IndexMap<InstrumentId, Money> {
                self.calls.borrow_mut().push(format!(
                    "instrument_initial_margins:{venue}:{}",
                    fmt_account(account_id)
                ));
                self.portfolio
                    .borrow()
                    .instrument_initial_margins(venue, account_id)
            }

            fn instrument_maintenance_margins(
                &self,
                venue: &Venue,
                account_id: Option<&AccountId>,
            ) -> IndexMap<InstrumentId, Money> {
                self.calls.borrow_mut().push(format!(
                    "instrument_maintenance_margins:{venue}:{}",
                    fmt_account(account_id)
                ));
                self.portfolio
                    .borrow()
                    .instrument_maintenance_margins(venue, account_id)
            }

            fn unrealized_pnls(
                &self,
                venue: &Venue,
                account_id: Option<&AccountId>,
            ) -> Option<IndexMap<Currency, Money>> {
                self.calls.borrow_mut().push(format!(
                    "unrealized_pnls:{venue}:{}",
                    fmt_account(account_id)
                ));
                self.portfolio
                    .borrow_mut()
                    .unrealized_pnls(venue, account_id, None)
            }

            fn realized_pnls(
                &self,
                venue: &Venue,
                account_id: Option<&AccountId>,
            ) -> Option<IndexMap<Currency, Money>> {
                self.calls
                    .borrow_mut()
                    .push(format!("realized_pnls:{venue}:{}", fmt_account(account_id)));
                self.portfolio
                    .borrow_mut()
                    .realized_pnls(venue, account_id, None)
            }

            fn net_exposures(
                &self,
                venue: &Venue,
                account_id: Option<&AccountId>,
            ) -> Option<IndexMap<Currency, Money>> {
                self.calls
                    .borrow_mut()
                    .push(format!("net_exposures:{venue}:{}", fmt_account(account_id)));
                self.portfolio
                    .borrow()
                    .net_exposures(venue, account_id, None)
            }

            fn unrealized_pnl(&self, instrument_id: &InstrumentId) -> Option<Money> {
                self.calls
                    .borrow_mut()
                    .push(format!("unrealized_pnl:{instrument_id}"));
                self.portfolio.borrow_mut().unrealized_pnl(instrument_id)
            }

            fn unrealized_pnl_for_account(
                &self,
                instrument_id: &InstrumentId,
                account_id: Option<&AccountId>,
            ) -> Option<Money> {
                self.calls.borrow_mut().push(format!(
                    "unrealized_pnl_for_account:{instrument_id}:{}",
                    fmt_account(account_id)
                ));
                self.portfolio.borrow_mut().unrealized_pnl_for_account(
                    instrument_id,
                    None,
                    account_id,
                    None,
                )
            }

            fn realized_pnl(&self, instrument_id: &InstrumentId) -> Option<Money> {
                self.calls
                    .borrow_mut()
                    .push(format!("realized_pnl:{instrument_id}"));
                self.portfolio.borrow_mut().realized_pnl(instrument_id)
            }

            fn realized_pnl_for_account(
                &self,
                instrument_id: &InstrumentId,
                account_id: Option<&AccountId>,
            ) -> Option<Money> {
                self.calls.borrow_mut().push(format!(
                    "realized_pnl_for_account:{instrument_id}:{}",
                    fmt_account(account_id)
                ));
                self.portfolio.borrow_mut().realized_pnl_for_account(
                    instrument_id,
                    account_id,
                    None,
                )
            }

            fn total_pnl(&self, instrument_id: &InstrumentId) -> Option<Money> {
                self.calls
                    .borrow_mut()
                    .push(format!("total_pnl:{instrument_id}"));
                self.portfolio.borrow_mut().total_pnl(instrument_id)
            }

            fn total_pnl_for_account(
                &self,
                instrument_id: &InstrumentId,
                account_id: Option<&AccountId>,
            ) -> Option<Money> {
                self.calls.borrow_mut().push(format!(
                    "total_pnl_for_account:{instrument_id}:{}",
                    fmt_account(account_id)
                ));
                self.portfolio.borrow_mut().total_pnl_for_account(
                    instrument_id,
                    None,
                    account_id,
                    None,
                )
            }

            fn total_pnls(
                &self,
                venue: &Venue,
                account_id: Option<&AccountId>,
            ) -> Option<IndexMap<Currency, Money>> {
                self.calls
                    .borrow_mut()
                    .push(format!("total_pnls:{venue}:{}", fmt_account(account_id)));
                self.portfolio
                    .borrow_mut()
                    .total_pnls(venue, account_id, None)
            }

            fn mark_values(
                &self,
                venue: &Venue,
                account_id: Option<&AccountId>,
            ) -> IndexMap<Currency, Money> {
                self.calls
                    .borrow_mut()
                    .push(format!("mark_values:{venue}:{}", fmt_account(account_id)));
                self.portfolio.borrow_mut().mark_values(venue, account_id)
            }

            fn equity(
                &self,
                venue: &Venue,
                account_id: Option<&AccountId>,
            ) -> IndexMap<Currency, Money> {
                self.calls
                    .borrow_mut()
                    .push(format!("equity:{venue}:{}", fmt_account(account_id)));
                self.portfolio.borrow_mut().equity(venue, account_id)
            }

            fn build_snapshot(&self, account_id: &AccountId) -> Option<PortfolioSnapshot> {
                self.calls
                    .borrow_mut()
                    .push(format!("build_snapshot:{account_id}"));
                self.portfolio.borrow_mut().build_snapshot(account_id)
            }

            fn statistics(&self) -> PortfolioStatistics {
                self.calls.borrow_mut().push("statistics".to_string());
                self.portfolio.borrow().statistics()
            }

            fn snapshots(&self, account_id: &AccountId) -> Vec<PortfolioSnapshot> {
                self.calls
                    .borrow_mut()
                    .push(format!("snapshots:{account_id}"));
                self.portfolio.borrow().snapshots(account_id)
            }

            fn missing_price_instruments(&self, venue: &Venue) -> Vec<InstrumentId> {
                self.calls
                    .borrow_mut()
                    .push(format!("missing_price_instruments:{venue}"));
                self.portfolio
                    .borrow()
                    .missing_price_instruments(venue, None)
            }

            fn net_exposure(
                &self,
                instrument_id: &InstrumentId,
                account_id: Option<&AccountId>,
            ) -> Option<Money> {
                self.calls.borrow_mut().push(format!(
                    "net_exposure:{instrument_id}:{}",
                    fmt_account(account_id)
                ));
                self.portfolio
                    .borrow()
                    .net_exposure(instrument_id, None, account_id, None)
            }

            fn net_position(&self, instrument_id: &InstrumentId) -> Decimal {
                self.calls
                    .borrow_mut()
                    .push(format!("net_position:{instrument_id}"));
                self.portfolio.borrow().net_position(instrument_id)
            }

            fn is_net_long(&self, instrument_id: &InstrumentId) -> bool {
                self.calls
                    .borrow_mut()
                    .push(format!("is_net_long:{instrument_id}"));
                self.portfolio.borrow().is_net_long(instrument_id)
            }

            fn is_net_short(&self, instrument_id: &InstrumentId) -> bool {
                self.calls
                    .borrow_mut()
                    .push(format!("is_net_short:{instrument_id}"));
                self.portfolio.borrow().is_net_short(instrument_id)
            }

            fn is_net_flat(&self, instrument_id: &InstrumentId) -> bool {
                self.calls
                    .borrow_mut()
                    .push(format!("is_net_flat:{instrument_id}"));
                self.portfolio.borrow().is_net_flat(instrument_id)
            }

            fn is_completely_net_flat(&self) -> bool {
                self.calls
                    .borrow_mut()
                    .push("is_completely_net_flat".to_string());
                self.portfolio.borrow().is_completely_net_flat()
            }

            fn recorded_realized_pnls(
                &self,
            ) -> AHashMap<Currency, Vec<(PositionId, UnixNanos, f64)>> {
                self.calls
                    .borrow_mut()
                    .push("recorded_realized_pnls".to_string());
                self.portfolio.borrow().recorded_realized_pnls()
            }
        }

        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let portfolio = RefCell::new(Portfolio::new(clock, cache, None));
        let venue = Venue::from("SIM");
        let account_id = AccountId::from("SIM-002");
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let total = Money::from("1000 USD");

        for (id, locked, initial, maintenance) in [
            ("SIM-001", "100 USD", "30 USD", "15 USD"),
            ("SIM-002", "250 USD", "70 USD", "35 USD"),
        ] {
            let locked = Money::from(locked);

            let state = AccountState::new(
                AccountId::from(id),
                AccountType::Margin,
                vec![AccountBalance::new(total, locked, total - locked)],
                vec![MarginBalance::new(
                    Money::from(initial),
                    Money::from(maintenance),
                    Some(instrument_id),
                )],
                true,
                UUID4::new(),
                UnixNanos::default(),
                UnixNanos::default(),
                None,
            );

            portfolio.borrow_mut().update_account(&state);
        }

        let backend = RecordingPortfolioBackend {
            portfolio,
            calls: RefCell::new(Vec::new()),
        };

        let api = PortfolioApi::from_backend(&backend);
        assert_eq!(format!("{api:?}"), "PortfolioApi { portfolio: Backend }");

        assert!(!api.is_initialized());
        assert_eq!(
            api.balances_locked(&venue, Some(&account_id))
                .get(&Currency::USD())
                .copied(),
            Some(Money::from("250 USD")),
        );
        assert_eq!(
            api.instrument_initial_margins(&venue, Some(&account_id))
                .get(&instrument_id)
                .copied(),
            Some(Money::from("70 USD")),
        );
        assert_eq!(
            api.instrument_maintenance_margins(&venue, Some(&account_id))
                .get(&instrument_id)
                .copied(),
            Some(Money::from("35 USD")),
        );
        assert_eq!(
            api.unrealized_pnls(&venue, Some(&account_id)),
            Some(IndexMap::new())
        );
        assert_eq!(
            api.realized_pnls(&venue, Some(&account_id)),
            Some(IndexMap::new())
        );
        assert_eq!(
            api.net_exposures(&venue, Some(&account_id)),
            Some(IndexMap::new())
        );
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
        assert_eq!(
            api.total_pnls(&venue, Some(&account_id)),
            Some(IndexMap::new())
        );
        assert!(api.mark_values(&venue, Some(&account_id)).is_empty());
        assert_eq!(
            api.equity(&venue, Some(&account_id))
                .get(&Currency::USD())
                .copied(),
            Some(Money::from("1000 USD")),
        );
        assert!(api.build_snapshot(&account_id).is_some());
        let _ = api.statistics();
        assert_eq!(api.snapshots(&account_id).len(), 1);
        assert!(api.missing_price_instruments(&venue).is_empty());
        assert_eq!(api.net_exposure(&instrument_id, Some(&account_id)), None);
        assert_eq!(api.net_position(&instrument_id), Decimal::ZERO);
        assert!(!api.is_net_long(&instrument_id));
        assert!(!api.is_net_short(&instrument_id));
        assert!(api.is_net_flat(&instrument_id));
        assert!(api.is_completely_net_flat());
        assert!(api.recorded_realized_pnls().is_empty());

        assert_eq!(
            backend.calls.borrow().as_slice(),
            &[
                "is_initialized",
                "balances_locked:SIM:SIM-002",
                "instrument_initial_margins:SIM:SIM-002",
                "instrument_maintenance_margins:SIM:SIM-002",
                "unrealized_pnls:SIM:SIM-002",
                "realized_pnls:SIM:SIM-002",
                "net_exposures:SIM:SIM-002",
                "unrealized_pnl:AUD/USD.SIM",
                "unrealized_pnl_for_account:AUD/USD.SIM:SIM-002",
                "realized_pnl:AUD/USD.SIM",
                "realized_pnl_for_account:AUD/USD.SIM:SIM-002",
                "total_pnl:AUD/USD.SIM",
                "total_pnl_for_account:AUD/USD.SIM:SIM-002",
                "total_pnls:SIM:SIM-002",
                "mark_values:SIM:SIM-002",
                "equity:SIM:SIM-002",
                "build_snapshot:SIM-002",
                "statistics",
                "snapshots:SIM-002",
                "missing_price_instruments:SIM",
                "net_exposure:AUD/USD.SIM:SIM-002",
                "net_position:AUD/USD.SIM",
                "is_net_long:AUD/USD.SIM",
                "is_net_short:AUD/USD.SIM",
                "is_net_flat:AUD/USD.SIM",
                "is_completely_net_flat",
                "recorded_realized_pnls",
            ]
        );
    }
}
