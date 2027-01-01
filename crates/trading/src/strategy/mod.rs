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

pub mod api;
#[doc(hidden)]
pub mod binding;
pub mod config;
pub mod core;

#[cfg(test)]
pub(crate) mod stubs;

pub use core::{StrategyCore, StrategyNative};
use std::{
    cell::RefCell,
    fmt::{Debug, Display},
    marker::PhantomData,
    panic::{AssertUnwindSafe, catch_unwind},
    rc::Rc,
};

use ahash::AHashSet;
pub use api::{OrderApi, PortfolioApi, SubmitOrderBuilder, SubmitOrderListBuilder};
use binding::{
    StrategyBatchModifyBinding, StrategyBinding, StrategyCancelBinding,
    StrategyExternalOrderBinding, StrategyGtdBinding, StrategyIdentityBinding,
    StrategyMarketExitBinding, StrategyOrderFactoryBinding, StrategyOrderListBinding,
    StrategyPortfolioBinding, StrategyPositionBinding, StrategyQueryBinding,
};
pub use config::{ImportableStrategyConfig, StrategyConfig};
use nautilus_common::{
    actor::{
        Actor, DataActor,
        registry::{ActorAccessError, ActorEntry},
    },
    cache::OrderLookupError,
    component::{Component, with_component_borrow},
    enums::ComponentState,
    logging::{CMD, EVT, RECV, SEND},
    messages::execution::{
        BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder, ModifyOrder,
        QueryAccount, QueryOrder, SubmitOrder, SubmitOrderList, TradingCommand,
    },
    msgbus::{self, MessagingSwitchboard},
    timer::TimeEvent,
};
use nautilus_core::{DurationNanos, Params, UUID4};
use nautilus_execution::order_manager::OrderManagerAction;
use nautilus_model::{
    enums::{OrderSide, OrderStatus, OrderType, PositionSide, TimeInForce},
    events::{
        OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDenied,
        OrderDeniedCode, OrderDeniedReason, OrderEmulated, OrderEventAny, OrderExpired,
        OrderFillVoided, OrderFilled, OrderInitialized, OrderModifyDenied, OrderModifyRejected,
        OrderPendingCancel, OrderPendingUpdate, OrderRejected, OrderReleased, OrderSubmitted,
        OrderTriggered, OrderUpdated, PositionChanged, PositionClosed, PositionEvent,
        PositionOpened,
    },
    identifiers::{
        AccountId, ActorId, ClientId, ClientOrderId, ExecAlgorithmId, InstrumentId, PositionId,
        StrategyId, TraderId,
    },
    instruments::Instrument,
    orders::{
        LIMIT_ORDER_TYPES, Order, OrderAny, OrderCore, OrderError, OrderList, STOP_ORDER_TYPES,
    },
    position::Position,
    types::{Price, Quantity},
};
use ustr::Ustr;

/// Describes one child update in a batch modify request.
pub type BatchModifyOrder = (
    ClientOrderId,
    Option<Quantity>,
    Option<Price>,
    Option<Price>,
);

/// Core trait for implementing trading strategies in NautilusTrader.
///
/// Strategies are specialized [`DataActor`]s that combine data ingestion capabilities with
/// order and position management functionality. By implementing this trait,
/// custom strategies gain access to the full trading execution stack including order
/// submission, modification, cancellation, and position management.
///
/// # Key Capabilities
///
/// - All [`DataActor`] capabilities (data subscriptions, event handling, timers).
/// - Order lifecycle management (submit, modify, cancel).
/// - Position management (open, close, monitor).
/// - Access to the trading cache and portfolio.
/// - Event routing for orders and emulator events.
///
/// # Implementation
///
/// Use the `nautilus_strategy!` macro to generate the native runtime wiring
/// and `Strategy` implementations. Normal strategy logic should call facade
/// methods such as `strategy_id()`, `clock()`, `cache()`, `order()`, and
/// `portfolio()`. Native runtime code that needs the internal core should use
/// [`StrategyNative`]. For strategies that override additional trait methods,
/// pass them in a block:
///
/// ```ignore
/// nautilus_strategy!(MyStrategy, {
///     fn on_order_rejected(&mut self, event: OrderRejected) {
///         // custom handling
///     }
/// });
/// ```
///
/// - **Facade methods** (such as order submission and market exit) require only the binding for
///   the capability they use, so an implementation without a native core can call them through its
///   own binding. Overriding a facade method affects only direct calls to that method; internal
///   and runtime operations use the canonical implementation while still invoking eligible author
///   callbacks.
/// - **Native runtime methods** (such as [`Strategy::handle_order_event`],
///   [`Strategy::handle_position_event`], and order denial) require [`StrategyNative`], and some
///   also require [`Component`].
/// - **Behavioral callbacks** require no native core; [`dispatch_order_event`] and
///   [`dispatch_position_event`] require only `Strategy`.
pub trait Strategy: DataActor {
    /// Returns the instrument IDs this strategy intends to claim for external order routing.
    ///
    /// Live strategy registration materializes this configuration intent as active cache claims.
    fn external_order_instrument_ids(&self) -> Option<Vec<InstrumentId>> {
        None
    }

    /// Replaces this strategy's active external order claims with `instrument_ids`.
    ///
    /// External orders, fills, and materialized reconciliation activity for matching instrument
    /// IDs are assigned to the strategy. Passing an empty vector releases every claim owned by the
    /// strategy. Existing cached orders keep their assigned strategy ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered, the cache is already borrowed, an
    /// instrument is repeated, or an instrument is claimed by another strategy.
    fn set_external_order_instrument_ids(
        &mut self,
        instrument_ids: Vec<InstrumentId>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyExternalOrderBinding,
    {
        self.binding_set_external_order_instrument_ids(instrument_ids)
    }

    /// Returns the runtime strategy ID, when configured or registered.
    fn strategy_id(&self) -> Option<StrategyId>
    where
        Self: StrategyIdentityBinding,
    {
        self.binding_strategy_id()
    }

    /// Returns the user-facing order creation API.
    fn order(&self) -> OrderApi<'_>
    where
        Self: StrategyOrderFactoryBinding,
    {
        self.binding_order()
    }

    /// Returns the user-facing portfolio read API.
    fn portfolio(&self) -> PortfolioApi<'_>
    where
        Self: StrategyPortfolioBinding,
    {
        self.binding_portfolio()
    }

    /// Submits an order.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The strategy is not registered.
    /// - The supplied order is not `INITIALIZED`.
    /// - A cached order with the same client order ID is not `INITIALIZED`, `EMULATED`,
    ///   or `RELEASED`.
    /// - Order submission fails.
    fn submit_order(
        &mut self,
        order: OrderAny,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyBinding,
    {
        self.binding_submit_order(order, position_id, client_id, params)
    }

    /// Returns a builder for submitting an order with optional routing and execution parameters.
    ///
    /// Calling `.call()` forwards to [`submit_order`](Self::submit_order). Because the builder
    /// holds `&mut self`, bind any fields read from `self` into local variables before starting
    /// the chain (or call [`submit_order`](Self::submit_order) directly).
    fn submit_order_with(&mut self, order: OrderAny) -> SubmitOrderBuilder<'_, Self>
    where
        Self: StrategyBinding,
    {
        SubmitOrderBuilder::new(self, order)
    }

    /// Submits an order list.
    ///
    /// The first order selects the execution algorithm for a native list.
    /// The emulator routes each leg separately.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered, the order list is invalid,
    /// or order list submission fails.
    fn submit_order_list(
        &mut self,
        orders: Vec<OrderAny>,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyOrderListBinding,
    {
        self.binding_submit_order_list(orders, position_id, client_id, params)
    }

    /// Returns a builder for submitting an order list with optional routing and execution
    /// parameters.
    ///
    /// Calling `.call()` forwards to [`submit_order_list`](Self::submit_order_list). Because the
    /// builder holds `&mut self`, bind any fields read from `self` into local variables before
    /// starting the chain (or call [`submit_order_list`](Self::submit_order_list) directly).
    fn submit_order_list_with(&mut self, orders: Vec<OrderAny>) -> SubmitOrderListBuilder<'_, Self>
    where
        Self: StrategyOrderListBinding,
    {
        SubmitOrderListBuilder::new(self, orders)
    }

    /// Modifies an order.
    ///
    /// For algorithm orders, the native strategy uses the cached execution client when
    /// `client_id` is omitted. After dispatch, modifications go through risk even if the
    /// execution client has yet to acknowledge the order.
    ///
    /// A supplied `quantity`, `price`, or `trigger_price` counts as an update if it differs from
    /// the order's current value. A supplied quantity also counts while the order is pending
    /// update, even when it is unchanged.
    ///
    /// The strategy checks for an update before the closed and pending-cancel checks. For a
    /// closed or pending-cancel order, an otherwise valid modification logs a warning and
    /// returns successfully without sending a command.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    ///
    /// - The strategy is not registered or the order is absent from the cache.
    /// - The order type does not support a supplied limit or trigger price.
    /// - No supplied value counts as an update.
    /// - Order modification fails.
    fn modify_order(
        &mut self,
        client_order_id: ClientOrderId,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyBinding,
    {
        self.binding_modify_order(
            client_order_id,
            quantity,
            price,
            trigger_price,
            client_id,
            params,
        )
    }

    /// Batch modifies multiple orders for the same instrument.
    ///
    /// Each tuple is `(client_order_id, quantity, price, trigger_price)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered, the orders span multiple instruments,
    /// contain emulated/local orders, or a child modify is invalid.
    fn modify_orders(
        &mut self,
        updates: Vec<BatchModifyOrder>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyBatchModifyBinding,
    {
        self.binding_modify_orders(updates, client_id, params)
    }

    /// Cancels an order.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered or order cancellation fails.
    fn cancel_order(
        &mut self,
        client_order_id: ClientOrderId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyCancelBinding,
    {
        self.binding_cancel_order(client_order_id, client_id, params)
    }

    /// Batch cancels multiple orders for the same instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered, the orders span multiple instruments,
    /// or contain emulated/local orders.
    fn cancel_orders(
        &mut self,
        client_order_ids: Vec<ClientOrderId>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyCancelBinding,
    {
        self.binding_cancel_orders(client_order_ids, client_id, params)
    }

    /// Marks an order as pending update locally before the modify command leaves the strategy.
    ///
    /// # Errors
    ///
    /// Returns an error if applying the pending update event to the cache fails.
    fn mark_order_pending_update(
        &mut self,
        order: &OrderAny,
        command_id: UUID4,
        quantity: Option<Quantity>,
    ) -> anyhow::Result<bool>
    where
        Self: StrategyNative,
    {
        mark_order_pending_update_native(
            StrategyNative::strategy_core_mut(self),
            order,
            command_id,
            quantity,
        )
    }

    /// Marks an order as pending cancel locally before the cancel command leaves the strategy.
    ///
    /// # Errors
    ///
    /// Returns an error if applying the pending cancel event to the cache fails.
    fn mark_order_pending_cancel(
        &mut self,
        order: &OrderAny,
        command_id: UUID4,
    ) -> anyhow::Result<bool>
    where
        Self: StrategyNative,
    {
        mark_order_pending_cancel_native(StrategyNative::strategy_core_mut(self), order, command_id)
    }

    /// Generates an `OrderPendingUpdate` event for an order.
    fn generate_order_pending_update(
        &mut self,
        order: &OrderAny,
        command_id: UUID4,
        quantity: Option<Quantity>,
    ) -> OrderPendingUpdate
    where
        Self: StrategyNative,
    {
        generate_order_pending_update_native(
            StrategyNative::strategy_core_mut(self),
            order,
            command_id,
            quantity,
        )
    }

    /// Generates an `OrderPendingCancel` event for an order.
    fn generate_order_pending_cancel(
        &mut self,
        order: &OrderAny,
        command_id: UUID4,
    ) -> OrderPendingCancel
    where
        Self: StrategyNative,
    {
        generate_order_pending_cancel_native(
            StrategyNative::strategy_core_mut(self),
            order,
            command_id,
        )
    }

    /// Cancels all open orders for the given instrument.
    ///
    /// When `strategy_only` is `true`, only orders associated with this strategy are canceled. When
    /// `false`, one [`CancelAllOrders`] command is sent even when the cache has no matching order.
    /// The execution engine selects the explicit, venue-routed, or default client and may cancel
    /// orders associated with other strategies for the same instrument, client, and account. It
    /// does not broadcast across execution clients.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered or order cancellation fails.
    fn cancel_all_orders(
        &mut self,
        instrument_id: InstrumentId,
        order_side: Option<OrderSide>,
        client_id: Option<ClientId>,
        strategy_only: bool,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyCancelBinding,
    {
        self.binding_cancel_all_orders(instrument_id, order_side, client_id, strategy_only, params)
    }

    /// Closes a position by submitting a market order for the opposite side.
    ///
    /// Quantities round down to a multiple of the instrument's size increment.
    /// Any remaining dust stays in the position; no order is submitted for dust alone.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The strategy is not registered.
    /// - A required instrument is not cached.
    /// - The closing quantity cannot be aligned to the instrument size increment.
    /// - Market order validation fails for a position that requires a close order.
    ///   [`TimeInForce::Gtd`] fails before any close order is submitted.
    /// - A closing order cannot be submitted.
    #[expect(clippy::too_many_arguments)]
    fn close_position(
        &mut self,
        position: &Position,
        client_id: Option<ClientId>,
        tags: Option<Vec<Ustr>>,
        time_in_force: Option<TimeInForce>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyPositionBinding,
    {
        self.binding_close_position(
            position,
            client_id,
            tags,
            time_in_force,
            reduce_only,
            quote_quantity,
            params,
        )
    }

    /// Closes all open positions for the given instrument.
    ///
    /// Quantities round down to a multiple of the instrument's size increment.
    /// Positions with only dust remain open without an order.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The strategy is not registered.
    /// - A required instrument is not cached.
    /// - The closing quantity cannot be aligned to the instrument size increment.
    /// - Market order validation fails for a position that requires a close order.
    ///   [`TimeInForce::Gtd`] fails before any close order is submitted.
    /// - A closing order cannot be submitted.
    #[expect(clippy::too_many_arguments)]
    fn close_all_positions(
        &mut self,
        instrument_id: InstrumentId,
        position_side: Option<PositionSide>,
        client_id: Option<ClientId>,
        tags: Option<Vec<Ustr>>,
        time_in_force: Option<TimeInForce>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyPositionBinding,
    {
        self.binding_close_all_positions(
            instrument_id,
            position_side,
            client_id,
            tags,
            time_in_force,
            reduce_only,
            quote_quantity,
            params,
        )
    }

    /// Queries account state from the execution client.
    ///
    /// Creates a [`QueryAccount`] command and sends it to the execution engine,
    /// which will request the current account state from the execution client.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered.
    fn query_account(
        &mut self,
        account_id: AccountId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyQueryBinding,
    {
        self.binding_query_account(account_id, client_id, params)
    }

    /// Queries order state from the execution client.
    ///
    /// Creates a [`QueryOrder`] command and sends it to the execution engine,
    /// which will request the current order state from the execution client.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy is not registered.
    fn query_order(
        &mut self,
        order: &OrderAny,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()>
    where
        Self: StrategyQueryBinding,
    {
        self.binding_query_order(order, client_id, params)
    }

    /// Handles an order event, dispatching to the appropriate handler.
    fn handle_order_event(&mut self, event: OrderEventAny)
    where
        Self: StrategyNative,
    {
        if !maintain_order_event(self, &event, true) {
            return;
        }

        dispatch_order_event(self, event);
    }

    fn dispatch_manager_actions(
        &mut self,
        actions: Vec<OrderManagerAction>,
        causation_id: Option<UUID4>,
    ) where
        Self: StrategyNative,
    {
        dispatch_manager_actions_native(self, actions, causation_id);
    }

    /// Handles a position event, dispatching to the appropriate handler.
    fn handle_position_event(&mut self, event: PositionEvent)
    where
        Self: StrategyNative,
    {
        if !maintain_position_event(self, &event, true) {
            return;
        }

        dispatch_position_event(self, event);
    }

    // -- LIFECYCLE METHODS -----------------------------------------------------------------------

    /// Called when the strategy is started.
    ///
    /// Override this method to implement custom initialization logic.
    /// The default implementation reactivates GTD timers if `manage_gtd_expiry` is enabled.
    /// An override replaces this step: when `manage_gtd_expiry` is enabled, it must call
    /// [`Strategy::reactivate_gtd_timers`] to keep managed expiry for open GTD orders restored from
    /// the cache. Implementing [`DataActor::on_start`] does not replace this step.
    ///
    /// This step runs only on a strategy with a native core. Without one, implement
    /// [`DataActor::on_start`] instead.
    ///
    /// # Errors
    ///
    /// Returns an error if strategy initialization fails.
    fn on_start(&mut self) -> anyhow::Result<()>
    where
        Self: StrategyNative,
    {
        let core = StrategyNative::strategy_core_mut(self);
        let strategy_id = registered_strategy_id(core)?;
        log::info!("Starting {strategy_id}");

        if core.config.manage_gtd_expiry {
            reactivate_gtd_timers_native(self);
        }

        Ok(())
    }

    /// Routes a time event through the framework-managed strategy handlers when called directly.
    ///
    /// Framework timer dispatch never calls this method. Implement [`DataActor::on_time_event`] for
    /// user timer callbacks. Runtime hosts call [`route_time_event`] directly so an override cannot
    /// replace framework-managed GTD expiry or market exit routing.
    ///
    /// # Errors
    ///
    /// Returns an error if time event handling fails.
    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()>
    where
        Self: StrategyNative + Component,
    {
        route_time_event(self, event);
        Ok(())
    }

    // -- EVENT HANDLERS --------------------------------------------------------------------------

    /// Called when an order is initialized.
    ///
    /// Override this method to implement custom logic when an order is first created.
    #[allow(unused_variables)]
    fn on_order_initialized(&mut self, event: OrderInitialized) {}

    /// Called when any order event is received after the specific order handler runs.
    ///
    /// Override this method to implement custom logic for all order events.
    #[allow(unused_variables)]
    fn on_order_event(&mut self, event: OrderEventAny) {}

    /// Called when an order is denied by the system.
    ///
    /// Override this method to implement custom logic when an order is denied before submission.
    #[allow(unused_variables)]
    fn on_order_denied(&mut self, event: OrderDenied) {}

    /// Called when an order is emulated.
    ///
    /// Override this method to implement custom logic when an order is taken over by the emulator.
    #[allow(unused_variables)]
    fn on_order_emulated(&mut self, event: OrderEmulated) {}

    /// Called when an order is released from emulation.
    ///
    /// Override this method to implement custom logic when an emulated order is released.
    #[allow(unused_variables)]
    fn on_order_released(&mut self, event: OrderReleased) {}

    /// Called when an order is submitted to the venue.
    ///
    /// Override this method to implement custom logic when an order is submitted.
    #[allow(unused_variables)]
    fn on_order_submitted(&mut self, event: OrderSubmitted) {}

    /// Called when an order is rejected by the venue.
    ///
    /// Override this method to implement custom logic when an order is rejected.
    #[allow(unused_variables)]
    fn on_order_rejected(&mut self, event: OrderRejected) {}

    /// Called when an order is accepted by the venue.
    ///
    /// Override this method to implement custom logic when an order is accepted.
    #[allow(unused_variables)]
    fn on_order_accepted(&mut self, event: OrderAccepted) {}

    /// Called when an order expires.
    ///
    /// Override this method to implement custom logic when an order expires.
    #[allow(unused_variables)]
    fn on_order_expired(&mut self, event: OrderExpired) {}

    /// Called when an order is triggered.
    ///
    /// Override this method to implement custom logic when a stop or conditional order is triggered.
    #[allow(unused_variables)]
    fn on_order_triggered(&mut self, event: OrderTriggered) {}

    /// Called when an order modification is pending.
    ///
    /// Override this method to implement custom logic when an order is pending modification.
    #[allow(unused_variables)]
    fn on_order_pending_update(&mut self, event: OrderPendingUpdate) {}

    /// Called when an order cancellation is pending.
    ///
    /// Override this method to implement custom logic when an order is pending cancellation.
    #[allow(unused_variables)]
    fn on_order_pending_cancel(&mut self, event: OrderPendingCancel) {}

    /// Called when a modify command is proven not sent; the order remains otherwise unchanged.
    #[allow(unused_variables)]
    fn on_order_modify_denied(&mut self, event: OrderModifyDenied) {}

    /// Called when an order modification is rejected.
    ///
    /// Override this method to implement custom logic when an order modification is rejected.
    #[allow(unused_variables)]
    fn on_order_modify_rejected(&mut self, event: OrderModifyRejected) {}

    /// Called when a cancel command is proven not sent; the order remains otherwise unchanged.
    #[allow(unused_variables)]
    fn on_order_cancel_denied(&mut self, event: OrderCancelDenied) {}

    /// Called when an order cancellation is rejected.
    ///
    /// Override this method to implement custom logic when an order cancellation is rejected.
    #[allow(unused_variables)]
    fn on_order_cancel_rejected(&mut self, event: OrderCancelRejected) {}

    /// Called when an order is updated.
    ///
    /// Override this method to implement custom logic when an order is modified.
    #[allow(unused_variables)]
    fn on_order_updated(&mut self, event: OrderUpdated) {}

    /// Called when an order is canceled.
    ///
    /// Override this method to implement custom logic when an order is canceled.
    #[allow(unused_variables)]
    fn on_order_canceled(&mut self, event: &OrderCanceled) {}

    /// Called when an order is filled.
    ///
    /// Override this method to implement custom logic when an order is filled.
    #[allow(unused_variables)]
    fn on_order_filled(&mut self, event: &OrderFilled) {}

    /// Called when an applied order fill is partly or fully voided.
    #[allow(unused_variables)]
    fn on_order_fill_voided(&mut self, event: &OrderFillVoided) {}

    /// Called when a position is opened.
    ///
    /// Override this method to implement custom logic when a position is opened.
    #[allow(unused_variables)]
    fn on_position_opened(&mut self, event: PositionOpened) {}

    /// Called after a position opened, changed, or closed handler runs.
    ///
    /// Override this method to implement custom logic for all position events.
    #[allow(unused_variables)]
    fn on_position_event(&mut self, event: PositionEvent) {}

    /// Called when a position is changed (quantity or price updated).
    ///
    /// Override this method to implement custom logic when a position changes.
    #[allow(unused_variables)]
    fn on_position_changed(&mut self, event: PositionChanged) {}

    /// Called when a position is closed.
    ///
    /// Override this method to implement custom logic when a position is closed.
    #[allow(unused_variables)]
    fn on_position_closed(&mut self, event: PositionClosed) {}

    /// Called when a market exit has been initiated.
    ///
    /// Override this method to implement custom logic when a market exit begins.
    fn on_market_exit(&mut self) {}

    /// Called after a market exit has completed.
    ///
    /// Override this method to implement custom logic after a market exit completes.
    fn post_market_exit(&mut self) {}

    /// Returns whether the strategy is currently executing a market exit.
    ///
    /// Strategies can check this to avoid submitting new orders during exit.
    fn is_exiting(&self) -> bool
    where
        Self: StrategyMarketExitBinding,
    {
        self.binding_is_exiting()
    }

    /// Initiates an iterative market exit for the strategy.
    ///
    /// Cancels open, in-flight, emulated, and active-local orders and closes open positions.
    /// Waits for orders to resolve and positions to close, up to `market_exit_max_attempts`.
    /// The strategy remains running after the exit completes.
    ///
    /// The `on_market_exit` hook is called when the exit process begins.
    /// The `post_market_exit` hook is called when the exit process completes.
    ///
    /// Uses `market_exit_time_in_force` and `market_exit_reduce_only` from
    /// the strategy config for closing market orders.
    ///
    /// # Errors
    ///
    /// Returns an error if the market exit cannot be initiated.
    fn market_exit(&mut self) -> anyhow::Result<()>
    where
        Self: StrategyMarketExitBinding,
    {
        market_exit_with_binding(self)
    }

    /// Runs the canonical market exit for a synchronous entry, bypassing overrides of
    /// [`market_exit`](Self::market_exit) while still invoking [`on_market_exit`](Self::on_market_exit).
    ///
    /// The provided implementation holds access to the strategy for the whole call. A strategy
    /// whose hooks run Python must override this to call `on_market_exit` after releasing that
    /// access.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be accessed or the market exit cannot be initiated.
    #[doc(hidden)]
    fn run_market_exit(entry: &ActorEntry<Self>) -> anyhow::Result<()>
    where
        Self: StrategyNative + Actor + Sized,
    {
        entry.step(market_exit_with_binding)?
    }

    /// Checks if the market exit is complete and finalizes if so.
    ///
    /// Managed market exit timers run the canonical check directly via [`route_time_event`];
    /// calling this method directly runs that same check.
    fn check_market_exit(&mut self, _event: TimeEvent)
    where
        Self: StrategyNative + Component,
    {
        check_market_exit_native(self);
    }

    /// Finalizes the market exit process.
    ///
    /// Cancels the market exit timer, resets state, calls the `post_market_exit` hook,
    /// and stops the strategy if a stop was pending.
    fn finalize_market_exit(&mut self)
    where
        Self: StrategyNative + Component,
    {
        finalize_market_exit_native(self);
    }

    /// Cancels an active market exit without calling hooks.
    ///
    /// Used when `stop()` is called during an active market exit to avoid state leaks.
    /// Also clears a stop that is waiting for the exit, so the strategy keeps running. If `stop()`
    /// started the exit and `on_market_exit` cancels it, the stop proceeds instead.
    fn cancel_market_exit(&mut self)
    where
        Self: StrategyMarketExitBinding,
    {
        self.binding_cancel_market_exit();
    }

    /// Stops the strategy with optional managed stop behavior.
    ///
    /// If `manage_stop` is enabled in the config, the strategy will first complete
    /// any active market exit (or initiate one) before stopping. If `manage_stop`
    /// is disabled, the strategy stops immediately, cleaning up any active market
    /// exit state.
    ///
    /// # Returns
    ///
    /// Returns `true` if the strategy should proceed with stopping, `false` if
    /// the stop is being deferred until market exit completes.
    fn stop(&mut self) -> bool
    where
        Self: StrategyMarketExitBinding,
    {
        stop_with_binding(self)
    }

    /// Prepares a canonical stop for a synchronous entry, bypassing overrides of
    /// [`stop`](Self::stop) and [`market_exit`](Self::market_exit).
    ///
    /// Returns `Ok(true)` when the caller can proceed with stopping and `Ok(false)` when the stop
    /// is deferred until a managed market exit completes (matching [`Strategy::stop`]).
    ///
    /// The provided implementation holds access to the strategy for the whole call. A strategy
    /// whose hooks run Python must override this to call `on_market_exit` after releasing that
    /// access.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be accessed.
    #[doc(hidden)]
    fn run_stop(entry: &ActorEntry<Self>) -> Result<bool, ActorAccessError>
    where
        Self: StrategyNative + Actor + Sized,
    {
        entry.step(|strategy| {
            let id = StrategyNative::strategy_core(strategy).actor_id().inner();
            with_component_borrow(id, |acquired| {
                if !acquired {
                    return Err(ActorAccessError::Busy);
                }

                Ok(stop_with_binding(strategy))
            })
        })?
    }

    /// Denies an order by generating an `OrderDenied` event.
    ///
    /// This method creates an `OrderDenied` event, applies it to the order,
    /// and updates the cache.
    fn deny_order(&mut self, order: &OrderAny, reason: Ustr)
    where
        Self: StrategyNative,
    {
        deny_order_native(StrategyNative::strategy_core_mut(self), order, reason);
    }

    /// Denies all orders in an order list.
    ///
    /// This method denies each non-closed order in the list.
    fn deny_order_list(&mut self, orders: &[OrderAny], reason: Ustr)
    where
        Self: StrategyNative,
    {
        deny_order_list_native(StrategyNative::strategy_core_mut(self), orders, reason);
    }

    // -- GTD EXPIRY MANAGEMENT -------------------------------------------------------------------

    /// Sets a GTD expiry timer for an order.
    ///
    /// Creates a timer that will automatically cancel the order when it expires.
    ///
    /// # Errors
    ///
    /// Returns an error if timer creation fails.
    fn set_gtd_expiry(&mut self, order: &OrderAny) -> anyhow::Result<()>
    where
        Self: StrategyNative,
    {
        set_gtd_expiry_native(self, order)
    }

    /// Cancels a GTD expiry timer for an order.
    fn cancel_gtd_expiry(&mut self, client_order_id: &ClientOrderId)
    where
        Self: StrategyGtdBinding,
    {
        self.binding_cancel_gtd_expiry(client_order_id);
    }

    /// Checks if a GTD expiry timer exists for an order.
    fn has_gtd_expiry_timer(&mut self, client_order_id: &ClientOrderId) -> bool
    where
        Self: StrategyNative,
    {
        let core = StrategyNative::strategy_core_mut(self);
        core.gtd_timers.contains_key(client_order_id)
    }

    /// Handles GTD order expiry by canceling the order.
    ///
    /// Managed GTD expiry timers run canonical expiry directly via [`route_time_event`]; calling
    /// this method directly runs that same expiry.
    fn expire_gtd_order(&mut self, event: TimeEvent)
    where
        Self: StrategyNative,
    {
        expire_gtd_order_native(self, &event);
    }

    /// Reactivates GTD timers for open orders on strategy start.
    ///
    /// Queries the cache for all open GTD orders and creates timers for those
    /// that haven't expired yet. Orders that have already expired are canceled immediately.
    fn reactivate_gtd_timers(&mut self)
    where
        Self: StrategyNative,
    {
        reactivate_gtd_timers_native(self);
    }
}

impl<T> StrategyBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_submit_order(
        &mut self,
        order: OrderAny,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        submit_order_native(self, &order, position_id, client_id, params)
    }

    fn binding_modify_order(
        &mut self,
        client_order_id: ClientOrderId,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        modify_order_with_causation(
            self,
            client_order_id,
            quantity,
            price,
            trigger_price,
            client_id,
            params,
            None,
        )
    }
}

#[expect(clippy::too_many_arguments)]
fn modify_order_with_causation<T>(
    strategy: &mut T,
    client_order_id: ClientOrderId,
    quantity: Option<Quantity>,
    price: Option<Price>,
    trigger_price: Option<Price>,
    client_id: Option<ClientId>,
    params: Option<Params>,
    causation_id: Option<UUID4>,
) -> anyhow::Result<()>
where
    T: Strategy + StrategyNative + ?Sized,
{
    let (trader_id, strategy_id) = {
        let core = StrategyNative::strategy_core_mut(strategy);
        (registered_trader_id(core)?, registered_strategy_id(core)?)
    };

    let params = params.filter(|params| !params.is_empty());

    let (order, local_algo_id, client_id) = order_for_command(
        StrategyNative::strategy_core(strategy),
        client_order_id,
        client_id,
    )
    .map_err(|e| anyhow::anyhow!("Cannot modify order: {e}"))?;

    let mut updating = false;
    if quantity.is_some_and(|q| q != order.quantity() || order.is_pending_update()) {
        updating = true;
    }

    if let Some(price) = price {
        if !LIMIT_ORDER_TYPES.contains(&order.order_type()) {
            anyhow::bail!("{} orders do not have a LIMIT price", order.order_type());
        }

        if Some(price) != order.price() {
            updating = true;
        }
    }

    if let Some(trigger_price) = trigger_price {
        if !has_trigger_price(order.order_type()) {
            anyhow::bail!(
                "{} orders do not have a STOP trigger price",
                order.order_type()
            );
        }

        if Some(trigger_price) != order.trigger_price() {
            updating = true;
        }
    }

    if !updating {
        anyhow::bail!(
            "Cannot create command ModifyOrder: quantity, price, and trigger were either None \
            or the same as existing values"
        );
    }

    if order.is_closed() || order.is_pending_cancel() {
        log::warn!(
            "Cannot create command ModifyOrder: state is {:?}, {order:?}",
            order.status()
        );
        return Ok(());
    }

    let command_id = UUID4::new();
    let pending_quantity = order.pending_update_quantity(quantity);

    if !mark_order_pending_update_native(
        StrategyNative::strategy_core_mut(strategy),
        &order,
        command_id,
        pending_quantity,
    )? {
        return Ok(());
    }

    let command = ModifyOrder::new(
        trader_id,
        client_id,
        strategy_id,
        order.instrument_id(),
        order.client_order_id(),
        order.venue_order_id(),
        quantity,
        price,
        trigger_price,
        command_id,
        StrategyNative::strategy_core_mut(strategy)
            .clock_mut()
            .timestamp_ns(),
        params,
        None, // correlation_id
        causation_id,
    );

    if order.emulation_trigger().is_some() || order.is_emulated() {
        send_emulator_command(TradingCommand::ModifyOrder(command));
    } else if let Some(algo_id) = local_algo_id {
        let endpoint = format!("{algo_id}.execute");
        msgbus::send_any(endpoint.into(), &TradingCommand::ModifyOrder(command));
    } else {
        send_risk_command(TradingCommand::ModifyOrder(command));
    }

    Ok(())
}

impl<T> StrategyIdentityBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_strategy_id(&self) -> Option<StrategyId> {
        StrategyNative::strategy_core(self).strategy_id()
    }
}

impl<T> StrategyExternalOrderBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_set_external_order_instrument_ids(
        &mut self,
        instrument_ids: Vec<InstrumentId>,
    ) -> anyhow::Result<()> {
        let core = StrategyNative::strategy_core_mut(self);
        let strategy_id = registered_strategy_id(core)?;

        if !core.actor.is_registered() {
            anyhow::bail!("Strategy {strategy_id} is not registered with a trader");
        }

        let cache = core.cache_rc();
        cache
            .try_borrow_mut()
            .map_err(|e| anyhow::anyhow!("Cannot set external order claims: {e}"))?
            .set_external_order_claims(strategy_id, &instrument_ids)?;
        core.config.external_order_instrument_ids = Some(instrument_ids);
        Ok(())
    }
}

impl<T> StrategyOrderFactoryBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_order(&self) -> OrderApi<'_> {
        StrategyNative::strategy_core(self).order()
    }
}

impl<T> StrategyPortfolioBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_portfolio(&self) -> PortfolioApi<'_> {
        StrategyNative::strategy_core(self).portfolio_api()
    }
}

impl<T> StrategyOrderListBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_submit_order_list(
        &mut self,
        mut orders: Vec<OrderAny>,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        if orders.is_empty() {
            anyhow::bail!("OrderList denied: no orders to submit");
        }

        for order in &orders {
            if order.status() != OrderStatus::Initialized {
                anyhow::bail!(
                    "Order in list denied: invalid status for {}, expected INITIALIZED",
                    order.client_order_id()
                );
            }
        }

        let first_venue = orders[0].instrument_id().venue;
        for order in &orders {
            if order.instrument_id().venue != first_venue {
                anyhow::bail!(
                    "OrderList denied: orders must share the same venue; \
                     expected {first_venue}, found {} on {}",
                    order.instrument_id().venue,
                    order.client_order_id(),
                );
            }
        }

        let has_emulated_order = orders
            .iter()
            .any(|o| o.emulation_trigger().is_some() || o.is_emulated());

        let exec_algorithm_id = orders[0].exec_algorithm_id();

        let should_deny = {
            let core = StrategyNative::strategy_core_mut(self);
            let tag = core.market_exit_tag;
            core.is_exiting
                && orders.iter().any(|o| {
                    !o.is_reduce_only() && !o.tags().is_some_and(|tags| tags.contains(&tag))
                })
        };

        if should_deny {
            let code = OrderDeniedCode::from(&OrderDeniedReason::MarketExitInProgress);
            deny_order_list_native(
                StrategyNative::strategy_core_mut(self),
                &orders,
                Ustr::from(code.as_ref()),
            );
            return Ok(());
        }

        let core = StrategyNative::strategy_core_mut(self);

        let trader_id = registered_trader_id(core)?;
        let strategy_id = registered_strategy_id(core)?;
        let ts_init = core.clock_mut().timestamp_ns();

        // TODO: Replace with fluent builder API for order list construction
        let order_list = if orders.first().is_some_and(|o| o.order_list_id().is_some()) {
            OrderList::from_orders(&orders, ts_init)
        } else {
            core.order_factory().create_list(&mut orders, ts_init)
        };

        if let Err(e) = order_list.validate() {
            anyhow::bail!("OrderList denied: {e}");
        }

        {
            let cache_rc = core.cache_rc();

            let mut cache = cache_rc.try_borrow_mut().map_err(|_| {
                anyhow::anyhow!(
                    "Cannot submit order list {}: cache is currently borrowed",
                    order_list.id
                )
            })?;

            if cache.order_list_exists(&order_list.id) {
                anyhow::bail!("OrderList denied: duplicate {}", order_list.id);
            }

            for order in &orders {
                if cache.order_exists(&order.client_order_id()) {
                    anyhow::bail!(
                        "Order in list denied: duplicate {}",
                        order.client_order_id()
                    );
                }
            }

            cache.add_order_list(order_list.clone())?;

            for order in &orders {
                cache.add_order(order.clone(), position_id, client_id, true)?;
            }
        }

        for order in &orders {
            publish_order_initialized(order);
        }

        let params = params.filter(|params| !params.is_empty());

        let order_inits: Vec<_> = orders.iter().map(|o| o.init_event().clone()).collect();

        let command = SubmitOrderList::new(
            trader_id,
            client_id,
            strategy_id,
            order_list,
            order_inits,
            exec_algorithm_id,
            position_id,
            params,
            UUID4::new(),
            ts_init,
            None, // correlation_id
            None, // causation_id
        );

        if has_emulated_order {
            send_emulator_command(TradingCommand::SubmitOrderList(command));
        } else if let Some(algo_id) = exec_algorithm_id {
            let endpoint = format!("{algo_id}.execute");
            msgbus::send_any(endpoint.into(), &TradingCommand::SubmitOrderList(command));
        } else {
            send_risk_command(TradingCommand::SubmitOrderList(command));
        }

        for order in &orders {
            set_gtd_expiry_native(self, order)?;
        }

        Ok(())
    }
}

impl<T> StrategyBatchModifyBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_modify_orders(
        &mut self,
        updates: Vec<BatchModifyOrder>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        if updates.is_empty() {
            anyhow::bail!("Cannot batch modify empty order list");
        }

        let (trader_id, strategy_id, ts_init) = {
            let core = StrategyNative::strategy_core_mut(self);

            (
                registered_trader_id(core)?,
                registered_strategy_id(core)?,
                core.clock_mut().timestamp_ns(),
            )
        };

        let orders: Vec<OrderAny> = {
            let cache_rc = StrategyNative::strategy_core_mut(self).cache_rc();
            let cache = cache_rc.borrow();
            updates
                .iter()
                .map(|(client_order_id, _, _, _)| {
                    cache
                        .try_order_owned(client_order_id)
                        .map_err(|e| anyhow::anyhow!("Cannot modify order: {e}"))
                })
                .collect::<Result<_, _>>()?
        };

        let instrument_id = orders[0].instrument_id();
        for (order, (_, quantity, price, trigger_price)) in orders.iter().zip(updates.iter()) {
            if order.instrument_id() != instrument_id {
                anyhow::bail!(
                    "Cannot batch modify orders for different instruments: {} vs {}",
                    instrument_id,
                    order.instrument_id()
                );
            }

            if order.is_emulated() || order.is_active_local() {
                anyhow::bail!("Cannot include emulated or local orders in batch modify");
            }

            let mut updating = false;
            if quantity.is_some_and(|q| q != order.quantity()) {
                updating = true;
            }

            if let Some(price) = price {
                if !LIMIT_ORDER_TYPES.contains(&order.order_type()) {
                    anyhow::bail!("{} orders do not have a LIMIT price", order.order_type());
                }

                if Some(*price) != order.price() {
                    updating = true;
                }
            }

            if let Some(trigger_price) = trigger_price {
                if !has_trigger_price(order.order_type()) {
                    anyhow::bail!(
                        "{} orders do not have a STOP trigger price",
                        order.order_type()
                    );
                }

                if Some(*trigger_price) != order.trigger_price() {
                    updating = true;
                }
            }

            if !updating {
                anyhow::bail!(
                    "Cannot create command BatchModifyOrders: quantity, price, and trigger were \
                    either None or the same as existing values for {}",
                    order.client_order_id()
                );
            }

            if order.is_closed() || order.is_pending_cancel() {
                anyhow::bail!(
                    "Cannot create command BatchModifyOrders: state is {:?}, {order:?}",
                    order.status()
                );
            }
        }

        let params = params.filter(|params| !params.is_empty());
        let batch_command_id = UUID4::new();
        let mut modifies = Vec::with_capacity(orders.len());

        for (order, (_, quantity, price, trigger_price)) in orders.into_iter().zip(updates) {
            let command_id = UUID4::new();
            let pending_quantity = order.pending_update_quantity(quantity);

            if !mark_order_pending_update_native(
                StrategyNative::strategy_core_mut(self),
                &order,
                command_id,
                pending_quantity,
            )? {
                continue;
            }

            let modify = ModifyOrder::new(
                trader_id,
                client_id,
                strategy_id,
                instrument_id,
                order.client_order_id(),
                order.venue_order_id(),
                quantity,
                price,
                trigger_price,
                command_id,
                ts_init,
                params.clone(),
                None, // correlation_id
                Some(batch_command_id),
            );

            modifies.push(modify);
        }

        if modifies.is_empty() {
            log::warn!("Cannot send `BatchModifyOrders`, no valid modify commands");
            return Ok(());
        }

        let command = BatchModifyOrders::new(
            trader_id,
            client_id,
            strategy_id,
            instrument_id,
            modifies,
            batch_command_id,
            ts_init,
            params,
            None, // correlation_id
            None, // causation_id
        );

        send_risk_command(TradingCommand::ModifyOrders(command));
        Ok(())
    }
}

fn cancel_order_with_causation<T>(
    strategy: &mut T,
    client_order_id: ClientOrderId,
    client_id: Option<ClientId>,
    params: Option<Params>,
    causation_id: Option<UUID4>,
) -> anyhow::Result<()>
where
    T: Strategy + StrategyNative + ?Sized,
{
    let (trader_id, strategy_id, ts_init) = {
        let core = StrategyNative::strategy_core_mut(strategy);

        (
            registered_trader_id(core)?,
            registered_strategy_id(core)?,
            core.clock_mut().timestamp_ns(),
        )
    };

    let params = params.filter(|params| !params.is_empty());

    let (order, local_algo_id, client_id) = order_for_command(
        StrategyNative::strategy_core(strategy),
        client_order_id,
        client_id,
    )
    .map_err(|e| anyhow::anyhow!("Cannot cancel order: {e}"))?;

    let command_id = UUID4::new();

    if !mark_order_pending_cancel_native(
        StrategyNative::strategy_core_mut(strategy),
        &order,
        command_id,
    )? {
        return Ok(());
    }

    let command = CancelOrder::new(
        trader_id,
        client_id,
        strategy_id,
        order.instrument_id(),
        order.client_order_id(),
        order.venue_order_id(),
        command_id,
        ts_init,
        params,
        None, // correlation_id
        causation_id,
    );

    if order.emulation_trigger().is_some() || order.is_emulated() {
        send_emulator_command(TradingCommand::CancelOrder(command));
    } else if let Some(algo_id) = local_algo_id {
        let endpoint = format!("{algo_id}.execute");
        msgbus::send_any(endpoint.into(), &TradingCommand::CancelOrder(command));
    } else {
        send_exec_command(TradingCommand::CancelOrder(command));
    }

    let core = StrategyNative::strategy_core_mut(strategy);
    if core.config.manage_gtd_expiry
        && order.time_in_force() == TimeInForce::Gtd
        && core
            .cache_ref()
            .is_order_pending_cancel_local(&order.client_order_id())
    {
        cancel_gtd_expiry_native(core, order.client_order_id());
    }

    Ok(())
}

impl<T> StrategyCancelBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_cancel_order(
        &mut self,
        client_order_id: ClientOrderId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        cancel_order_with_causation(self, client_order_id, client_id, params, None)
    }

    fn binding_cancel_orders(
        &mut self,
        client_order_ids: Vec<ClientOrderId>,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        if client_order_ids.is_empty() {
            anyhow::bail!("Cannot batch cancel empty order list");
        }

        let (trader_id, strategy_id, ts_init) = {
            let core = StrategyNative::strategy_core_mut(self);

            (
                registered_trader_id(core)?,
                registered_strategy_id(core)?,
                core.clock_mut().timestamp_ns(),
            )
        };

        let orders: Vec<OrderAny> = {
            let cache_rc = StrategyNative::strategy_core_mut(self).cache_rc();
            let cache = cache_rc.borrow();
            client_order_ids
                .iter()
                .map(|id| {
                    cache
                        .try_order_owned(id)
                        .map_err(|e| anyhow::anyhow!("Cannot cancel order: {e}"))
                })
                .collect::<Result<_, _>>()?
        };

        let instrument_id = orders[0].instrument_id();
        for order in &orders {
            if order.instrument_id() != instrument_id {
                anyhow::bail!(
                    "Cannot batch cancel orders for different instruments: {} vs {}",
                    instrument_id,
                    order.instrument_id()
                );
            }

            if order.is_emulated() || order.is_active_local() {
                anyhow::bail!("Cannot include emulated or local orders in batch cancel");
            }
        }

        let batch_command_id = UUID4::new();
        let mut cancels = Vec::with_capacity(orders.len());

        for order in orders {
            let command_id = UUID4::new();

            if !mark_order_pending_cancel_native(
                StrategyNative::strategy_core_mut(self),
                &order,
                command_id,
            )? {
                continue;
            }

            let cancel = CancelOrder::new(
                trader_id,
                client_id,
                strategy_id,
                instrument_id,
                order.client_order_id(),
                order.venue_order_id(),
                command_id,
                ts_init,
                params.clone(),
                None, // correlation_id
                Some(batch_command_id),
            );

            cancels.push(cancel);
        }

        if cancels.is_empty() {
            log::warn!("Cannot send `BatchCancelOrders`, no valid cancel commands");
            return Ok(());
        }

        let command = BatchCancelOrders::new(
            trader_id,
            client_id,
            strategy_id,
            instrument_id,
            cancels,
            batch_command_id,
            ts_init,
            params,
            None, // correlation_id
            None, // causation_id
        );

        send_exec_command(TradingCommand::CancelOrders(command));
        Ok(())
    }

    fn binding_cancel_all_orders(
        &mut self,
        instrument_id: InstrumentId,
        order_side: Option<OrderSide>,
        client_id: Option<ClientId>,
        strategy_only: bool,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        let params = params.filter(|params| !params.is_empty());
        let core = StrategyNative::strategy_core_mut(self);

        let trader_id = registered_trader_id(core)?;
        let strategy_id = registered_strategy_id(core)?;
        let ts_init = core.clock_mut().timestamp_ns();

        if !strategy_only {
            let command_id = UUID4::new();

            let command = CancelAllOrders::new(
                trader_id,
                client_id,
                strategy_id,
                instrument_id,
                order_side,
                command_id,
                ts_init,
                params,
                Some(command_id),
                None,
            );

            send_exec_command(TradingCommand::CancelAllOrders(command));
            return Ok(());
        }

        let cache = core.cache_ref();

        let mut open_order_ids: Vec<ClientOrderId> = cache
            .orders_open(
                None,
                Some(&instrument_id),
                Some(&strategy_id),
                None,
                order_side,
            )
            .into_iter()
            .map(|order| order.client_order_id())
            .collect();

        let mut emulated_order_ids: Vec<ClientOrderId> = cache
            .orders_emulated(
                None,
                Some(&instrument_id),
                Some(&strategy_id),
                None,
                order_side,
            )
            .into_iter()
            .map(|order| order.client_order_id())
            .collect();

        let mut inflight_order_ids: Vec<ClientOrderId> = cache
            .orders_inflight(
                None,
                Some(&instrument_id),
                Some(&strategy_id),
                None,
                order_side,
            )
            .into_iter()
            .map(|order| order.client_order_id())
            .collect();

        // An order submitted earlier in the same handler stays local until its queued
        // command is processed, so it is not yet open or in flight
        let mut local_order_ids: Vec<ClientOrderId> = cache
            .orders_active_local(
                None,
                Some(&instrument_id),
                Some(&strategy_id),
                None,
                order_side,
            )
            .into_iter()
            .map(|order| order.client_order_id())
            .collect();

        // Sort the algorithm IDs so the per-algo cancel cascade fires msgbus
        // events in a deterministic order across runs; the cache returns an
        // unordered AHashSet.
        let mut exec_algorithm_ids: Vec<_> = cache.exec_algorithm_ids().into_iter().collect();
        exec_algorithm_ids.sort();
        let mut algo_order_ids: Vec<ClientOrderId> = Vec::new();
        for algo_id in &exec_algorithm_ids {
            algo_order_ids.extend(
                cache
                    .orders_for_exec_algorithm(
                        algo_id,
                        None,
                        Some(&instrument_id),
                        Some(&strategy_id),
                        None,
                        order_side,
                    )
                    .into_iter()
                    .map(|order| order.client_order_id()),
            );
        }

        let matches_client = |client_order_id: &ClientOrderId| {
            client_id.is_none_or(|client_id| {
                cache
                    .client_id(client_order_id)
                    .is_none_or(|order_client_id| *order_client_id == client_id)
            })
        };

        open_order_ids.retain(&matches_client);
        emulated_order_ids.retain(&matches_client);
        inflight_order_ids.retain(&matches_client);
        local_order_ids.retain(&matches_client);
        algo_order_ids.retain(&matches_client);

        let open_count = open_order_ids.len();
        let emulated_count = emulated_order_ids.len();
        let inflight_count = inflight_order_ids.len();
        let local_count = local_order_ids.len();
        let algo_count = algo_order_ids.len();

        let mut cancel_routes: Vec<_> = open_order_ids
            .iter()
            .chain(&emulated_order_ids)
            .chain(&inflight_order_ids)
            .chain(&local_order_ids)
            .chain(&algo_order_ids)
            .map(|client_order_id| {
                (
                    *client_order_id,
                    client_id.or_else(|| cache.client_id(client_order_id).copied()),
                )
            })
            .collect();

        cancel_routes.sort_by_key(|(client_order_id, _)| *client_order_id);
        cancel_routes.dedup_by_key(|(client_order_id, _)| *client_order_id);

        drop(cache);

        if open_count == 0
            && emulated_count == 0
            && inflight_count == 0
            && local_count == 0
            && algo_count == 0
        {
            let side_str = order_side.map_or_default(|s| format!(" {s}"));
            log::info!("No {instrument_id} open, emulated, or inflight{side_str} orders to cancel");
            return Ok(());
        }

        let side_str = order_side.map_or_default(|s| format!(" {s}"));

        if open_count > 0 {
            log::info!(
                "Canceling {open_count} open{side_str} {instrument_id} order{}",
                if open_count == 1 { "" } else { "s" }
            );
        }

        if emulated_count > 0 {
            log::info!(
                "Canceling {emulated_count} emulated{side_str} {instrument_id} order{}",
                if emulated_count == 1 { "" } else { "s" }
            );
        }

        if inflight_count > 0 {
            log::info!(
                "Canceling {inflight_count} inflight{side_str} {instrument_id} order{}",
                if inflight_count == 1 { "" } else { "s" }
            );
        }

        let mut error = None;

        for (client_order_id, client_id) in cancel_routes {
            if let Err(e) = self.binding_cancel_order(client_order_id, client_id, params.clone()) {
                error = Some(match error {
                    Some(previous) => anyhow::anyhow!("{previous}; {e}"),
                    None => e,
                });
            }
        }

        error.map_or(Ok(()), Err)
    }
}

impl<T> StrategyPositionBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_close_position(
        &mut self,
        position: &Position,
        client_id: Option<ClientId>,
        tags: Option<Vec<Ustr>>,
        time_in_force: Option<TimeInForce>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        let core = StrategyNative::strategy_core_mut(self);

        if position.is_closed() {
            log::warn!("Cannot close position (already closed): {}", position.id);
            return Ok(());
        }

        let Some(closing_side) = OrderCore::closing_side(position.side) else {
            log::warn!("Cannot close flat position: {}", position.id);
            return Ok(());
        };

        let Some(quantity) = closing_qty(core, position.instrument_id, position.quantity)? else {
            return Ok(());
        };

        let order = core
            .order_factory()
            .try_market()
            .instrument_id(position.instrument_id)
            .order_side(closing_side)
            .quantity(quantity)
            .maybe_time_in_force(time_in_force)
            .maybe_reduce_only(reduce_only.or(Some(true)))
            .maybe_quote_quantity(quote_quantity)
            .maybe_tags(tags)
            .call()?;

        self.binding_submit_order(order, Some(position.id), client_id, params)
    }

    fn binding_close_all_positions(
        &mut self,
        instrument_id: InstrumentId,
        position_side: Option<PositionSide>,
        client_id: Option<ClientId>,
        tags: Option<Vec<Ustr>>,
        time_in_force: Option<TimeInForce>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        let core = StrategyNative::strategy_core_mut(self);
        let strategy_id = registered_strategy_id(core)?;
        let cache = core.cache_ref();

        let positions_open = cache.positions_open(
            None,
            Some(&instrument_id),
            Some(&strategy_id),
            None,
            position_side,
        );

        let side_str = position_side.map_or_default(|s| format!(" {s}"));

        if positions_open.is_empty() {
            log::info!("No {instrument_id} open{side_str} positions to close");
            return Ok(());
        }

        let count = positions_open.len();
        log::info!(
            "Closing {count} open{side_str} position{}",
            if count == 1 { "" } else { "s" }
        );

        let positions_data: Vec<_> = positions_open
            .iter()
            .map(|p| (p.id, p.instrument_id, p.side, p.quantity, p.is_closed()))
            .collect();
        drop(positions_open);

        drop(cache);

        for (pos_id, pos_instrument_id, pos_side, pos_quantity, is_closed) in positions_data {
            if is_closed {
                continue;
            }

            let core = StrategyNative::strategy_core_mut(self);

            let Some(closing_side) = OrderCore::closing_side(pos_side) else {
                continue;
            };

            let Some(quantity) = closing_qty(core, pos_instrument_id, pos_quantity)? else {
                continue;
            };

            let order = core
                .order_factory()
                .try_market()
                .instrument_id(pos_instrument_id)
                .order_side(closing_side)
                .quantity(quantity)
                .maybe_time_in_force(time_in_force)
                .maybe_reduce_only(reduce_only.or(Some(true)))
                .maybe_quote_quantity(quote_quantity)
                .maybe_tags(tags.clone())
                .call()?;

            self.binding_submit_order(order, Some(pos_id), client_id, params.clone())?;
        }

        Ok(())
    }
}

impl<T> StrategyQueryBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_query_account(
        &mut self,
        account_id: AccountId,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        let core = StrategyNative::strategy_core_mut(self);

        let trader_id = registered_trader_id(core)?;
        let ts_init = core.clock_mut().timestamp_ns();

        let command = QueryAccount::new(
            trader_id,
            client_id,
            account_id,
            UUID4::new(),
            ts_init,
            params,
            None, // correlation_id
            None, // causation_id
        );

        send_exec_command(TradingCommand::QueryAccount(command));
        Ok(())
    }

    fn binding_query_order(
        &mut self,
        order: &OrderAny,
        client_id: Option<ClientId>,
        params: Option<Params>,
    ) -> anyhow::Result<()> {
        let core = StrategyNative::strategy_core_mut(self);

        let trader_id = registered_trader_id(core)?;
        let strategy_id = registered_strategy_id(core)?;
        let ts_init = core.clock_mut().timestamp_ns();

        let command = QueryOrder::new(
            trader_id,
            client_id,
            strategy_id,
            order.instrument_id(),
            order.client_order_id(),
            order.venue_order_id(),
            UUID4::new(),
            ts_init,
            params,
            None, // correlation_id
            None, // causation_id
        );

        send_exec_command(TradingCommand::QueryOrder(command));
        Ok(())
    }
}

impl<T> StrategyMarketExitBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_is_exiting(&self) -> bool {
        StrategyNative::strategy_core(self).is_exiting
    }

    fn binding_begin_market_exit(&mut self) -> anyhow::Result<Option<ExitOrders>> {
        begin_market_exit(self)
    }

    fn binding_complete_market_exit(&mut self, orders: ExitOrders) -> anyhow::Result<()> {
        complete_market_exit(self, orders)
    }

    fn binding_cancel_market_exit(&mut self) {
        cancel_market_exit_native(StrategyNative::strategy_core_mut(self));
    }

    fn binding_begin_stop(&mut self) -> StopStep {
        begin_stop(self)
    }

    fn binding_complete_stop(&mut self, result: anyhow::Result<()>) -> bool {
        complete_stop(self, result)
    }
}

impl<T> StrategyGtdBinding for T
where
    T: Strategy + StrategyNative + ?Sized,
{
    fn binding_cancel_gtd_expiry(&mut self, client_order_id: &ClientOrderId) {
        cancel_gtd_expiry_native(StrategyNative::strategy_core_mut(self), *client_order_id);
    }
}

/// Dispatches an order event to the specific [`Strategy`] hook and then
/// [`Strategy::on_order_event`].
///
/// Runtime hosts and adapters call this after framework maintenance admits the event.
pub fn dispatch_order_event<T>(strategy: &mut T, event: OrderEventAny)
where
    T: Strategy + ?Sized,
{
    match &event {
        OrderEventAny::Initialized(e) => strategy.on_order_initialized(e.clone()),
        OrderEventAny::Denied(e) => strategy.on_order_denied(*e),
        OrderEventAny::Emulated(e) => strategy.on_order_emulated(*e),
        OrderEventAny::Released(e) => strategy.on_order_released(*e),
        OrderEventAny::Submitted(e) => strategy.on_order_submitted(*e),
        OrderEventAny::Rejected(e) => strategy.on_order_rejected(*e),
        OrderEventAny::Accepted(e) => strategy.on_order_accepted(*e),
        OrderEventAny::Canceled(e) => strategy.on_order_canceled(e),
        OrderEventAny::Expired(e) => strategy.on_order_expired(*e),
        OrderEventAny::Triggered(e) => strategy.on_order_triggered(*e),
        OrderEventAny::PendingUpdate(e) => strategy.on_order_pending_update(*e),
        OrderEventAny::PendingCancel(e) => strategy.on_order_pending_cancel(*e),
        OrderEventAny::ModifyDenied(e) => strategy.on_order_modify_denied(*e),
        OrderEventAny::ModifyRejected(e) => strategy.on_order_modify_rejected(*e),
        OrderEventAny::CancelDenied(e) => strategy.on_order_cancel_denied(*e),
        OrderEventAny::CancelRejected(e) => strategy.on_order_cancel_rejected(*e),
        OrderEventAny::Updated(e) => strategy.on_order_updated(*e),
        OrderEventAny::Filled(e) => strategy.on_order_filled(e),
        OrderEventAny::FillVoided(e) => strategy.on_order_fill_voided(e),
    }

    strategy.on_order_event(event);
}

/// Dispatches a position opened, changed, or closed event to its specific [`Strategy`] hook and
/// then [`Strategy::on_position_event`], skipping [`PositionEvent::PositionAdjusted`].
///
/// Runtime hosts and adapters call this after framework maintenance admits the event.
pub fn dispatch_position_event<T>(strategy: &mut T, event: PositionEvent)
where
    T: Strategy + ?Sized,
{
    match &event {
        PositionEvent::PositionOpened(e) => strategy.on_position_opened(e.clone()),
        PositionEvent::PositionChanged(e) => strategy.on_position_changed(e.clone()),
        PositionEvent::PositionClosed(e) => strategy.on_position_closed(e.clone()),
        PositionEvent::PositionAdjusted(_) => return,
    }

    strategy.on_position_event(event);
}

/// Requests cancellation of the strategy's working execution algorithm orders if
/// [`StrategyConfig::cancel_algo_orders_on_start`] is enabled.
///
/// Runtime hosts call this before [`Strategy::on_start`], so an override cannot skip it. A failed
/// request is logged and does not prevent the remaining requests.
///
/// # Errors
///
/// Returns an error if the option is enabled and the strategy is not registered.
#[doc(hidden)]
pub fn cancel_algo_orders_on_start<T>(strategy: &mut T) -> anyhow::Result<()>
where
    T: Strategy + StrategyNative + ?Sized,
{
    let core = StrategyNative::strategy_core_mut(strategy);
    if !core.config.cancel_algo_orders_on_start {
        return Ok(());
    }

    let strategy_id = registered_strategy_id(core)?;

    if !core.actor.is_registered() {
        anyhow::bail!("Strategy {strategy_id} is not registered with a trader");
    }

    let client_order_ids: Vec<ClientOrderId> = core
        .cache_ref()
        .orders_open(None, None, Some(&strategy_id), None, None)
        .into_iter()
        .filter(|order| order.exec_algorithm_id().is_some() && order.status().is_cancellable())
        .map(|order| order.client_order_id())
        .collect();

    if !client_order_ids.is_empty() {
        log::info!(
            "Canceling {} working execution algorithm order{} for {strategy_id}",
            client_order_ids.len(),
            if client_order_ids.len() == 1 { "" } else { "s" }
        );
    }

    for client_order_id in client_order_ids {
        if let Err(e) = strategy.binding_cancel_order(client_order_id, None, None) {
            log::error!("Failed to cancel execution algorithm order {client_order_id}: {e}");
        }
    }

    Ok(())
}

/// Routes a time event through framework-managed strategy handlers.
///
/// Runtime hosts call this before [`DataActor::on_time_event`] so overrides of
/// [`Strategy::on_time_event`], [`Strategy::expire_gtd_order`], [`Strategy::check_market_exit`],
/// or [`Strategy::finalize_market_exit`] cannot replace GTD expiry or market exit checks.
pub fn route_time_event<T>(strategy: &mut T, event: &TimeEvent)
where
    T: Strategy + StrategyNative + Component + ?Sized,
{
    match managed_timer(strategy, event) {
        Some(ManagedTimer::GtdExpiry) => expire_gtd_order_native(strategy, event),
        Some(ManagedTimer::MarketExit) => check_market_exit_native(strategy),
        None => {}
    }
}

/// Classifies a strategy-managed time event.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ManagedTimer {
    GtdExpiry,
    MarketExit,
}

/// Claims `event` when it fires a strategy-managed timer and no handler has claimed it.
#[doc(hidden)]
pub fn managed_timer<T>(strategy: &mut T, event: &TimeEvent) -> Option<ManagedTimer>
where
    T: Strategy + StrategyNative + ?Sized,
{
    let (gtd_order_id, is_market_exit) = {
        let core = StrategyNative::strategy_core(strategy);
        let gtd_order_id = event
            .name
            .strip_prefix("GTD-EXPIRY:")
            .and_then(|value| ClientOrderId::new_checked(value).ok())
            .filter(|client_order_id| core.gtd_timers.get(client_order_id) == Some(&event.name));
        let is_market_exit = event.name == core.market_exit_timer_name;
        (gtd_order_id, is_market_exit)
    };

    if gtd_order_id.is_none() && !is_market_exit {
        return None;
    }

    let core = StrategyNative::strategy_core_mut(strategy);
    if core.managed_time_event_last_id == Some(event.event_id) {
        return None;
    }

    core.managed_time_event_last_id = Some(event.event_id);

    if gtd_order_id.is_some() {
        Some(ManagedTimer::GtdExpiry)
    } else {
        Some(ManagedTimer::MarketExit)
    }
}

/// The time in force and reduce-only flag of the orders that close positions in a market exit.
#[doc(hidden)]
pub type ExitOrders = (TimeInForce, bool);

// Returns the exit orders when the exit started, which the hook cannot change;
// `on_market_exit` and `complete_market_exit` then follow
pub(crate) fn begin_market_exit<T: Strategy + StrategyNative + ?Sized>(
    strategy: &mut T,
) -> anyhow::Result<Option<ExitOrders>> {
    let core = StrategyNative::strategy_core_mut(strategy);
    let strategy_id = registered_strategy_id(core)?;
    if core.actor.state() != ComponentState::Running {
        log::warn!("{strategy_id} Cannot market exit: strategy is not running");
        return Ok(None);
    }

    if core.is_exiting {
        log::warn!("{strategy_id} Market exit called when already in progress");
        return Ok(None);
    }

    core.is_exiting = true;
    core.market_exit_attempts = 0;
    let time_in_force = core.config.market_exit_time_in_force;
    let reduce_only = core.config.market_exit_reduce_only;

    log::info!("{strategy_id} Initiating market exit...");

    Ok(Some((time_in_force, reduce_only)))
}

pub(crate) fn complete_market_exit<T: Strategy + StrategyNative + ?Sized>(
    strategy: &mut T,
    (time_in_force, reduce_only): ExitOrders,
) -> anyhow::Result<()> {
    let core = StrategyNative::strategy_core_mut(strategy);

    // The hook can end the exit or stop the strategy
    if !core.is_exiting {
        return Ok(());
    }

    // A stop that the hook deferred has no exit left to complete it
    if core.actor.state() != ComponentState::Running {
        cancel_market_exit_native(core);
        return Ok(());
    }

    let strategy_id = registered_strategy_id(core)?;
    let cache = core.cache_ref();

    let mut instruments: AHashSet<InstrumentId> = AHashSet::new();

    for client_order_id in cache
        .iter_client_order_ids_open(None, None, Some(&strategy_id), None)
        .chain(cache.iter_client_order_ids_inflight(None, None, Some(&strategy_id), None))
        .chain(cache.iter_client_order_ids_emulated(None, None, Some(&strategy_id), None))
        .chain(cache.iter_client_order_ids_active_local(None, None, Some(&strategy_id), None))
    {
        if let Some(order) = cache.order(&client_order_id) {
            instruments.insert(order.instrument_id());
        }
    }

    for position_id in cache.iter_position_open_ids(None, None, Some(&strategy_id), None) {
        if let Some(position) = cache.position(&position_id) {
            instruments.insert(position.instrument_id);
        }
    }

    let market_exit_tag = core.market_exit_tag;
    // Sort so the per-instrument cancel_all_orders/close_all_positions
    // cascade fires msgbus commands in a deterministic sequence; the
    // upstream dedup is AHash-backed.
    let mut instruments: Vec<_> = instruments.into_iter().collect();
    instruments.sort();
    drop(cache);

    for instrument_id in instruments {
        if let Err(e) = strategy.binding_cancel_all_orders(instrument_id, None, None, true, None) {
            log::error!("Error canceling orders for {instrument_id}: {e}");
        }

        if let Err(e) = strategy.binding_close_all_positions(
            instrument_id,
            None,
            None,
            Some(vec![market_exit_tag]),
            Some(time_in_force),
            Some(reduce_only),
            None,
            None,
        ) {
            log::error!("Error closing positions for {instrument_id}: {e}");
        }
    }

    let core = StrategyNative::strategy_core_mut(strategy);
    let interval_ms = core.config.market_exit_interval_ms;
    let timer_name = core.market_exit_timer_name;

    log::info!("{strategy_id} Setting market exit timer at {interval_ms}ms intervals");

    // A stop deferred behind the exit has no timer to complete it
    let Ok(interval_ns) = DurationNanos::try_from_millis(interval_ms) else {
        cancel_market_exit_native(core);
        anyhow::bail!("Market exit timer interval exceeds the nanosecond range");
    };

    let result = core.clock_mut().set_timer_ns(
        timer_name.as_str(),
        interval_ns,
        None,
        None,
        None,
        None,
        None,
    );

    if let Err(e) = result {
        cancel_market_exit_native(core);
        return Err(e);
    }

    Ok(())
}

/// Returns whether the strategy's active market exit is ready to finalize.
///
/// Returns `false` when no exit is active. While below `market_exit_max_attempts`, waits for
/// open, inflight, emulated, and active-local orders to settle before retrying closes for any
/// remaining open positions. Returns `true` when no orders or tradeable positions remain
/// (including when every remaining position is smaller than its instrument's size increment), or
/// once `market_exit_max_attempts` is reached even if orders or positions remain. Callers must
/// not treat `true` as proof that the strategy is flat.
#[doc(hidden)]
pub fn market_exit_finished<T: Strategy + StrategyNative + ?Sized>(strategy: &mut T) -> bool {
    // Guard against stale timer events after cancel_market_exit
    if !StrategyNative::strategy_core(strategy).is_exiting {
        return false;
    }

    let core = StrategyNative::strategy_core_mut(strategy);

    let Some(strategy_id) = core.strategy_id() else {
        log::error!("Cannot check market exit: strategy_id is not set");
        return false;
    };

    core.market_exit_attempts += 1;
    let attempts = core.market_exit_attempts;
    let max_attempts = core.config.market_exit_max_attempts;

    log::debug!("{strategy_id} Market exit check triggered (attempt {attempts}/{max_attempts})");

    if attempts >= max_attempts {
        let cache = core.cache_ref();
        let open_orders_count = cache.orders_open_count(None, None, Some(&strategy_id), None, None);
        let inflight_orders_count =
            cache.orders_inflight_count(None, None, Some(&strategy_id), None, None);
        let emulated_orders_count =
            cache.orders_emulated_count(None, None, Some(&strategy_id), None, None);
        let local_orders_count =
            cache.orders_active_local_count(None, None, Some(&strategy_id), None, None);
        let open_positions_count =
            cache.positions_open_count(None, None, Some(&strategy_id), None, None);

        drop(cache);

        log::warn!(
            "{strategy_id} Market exit max attempts ({max_attempts}) reached, \
            completing with open orders: {open_orders_count}, \
            inflight orders: {inflight_orders_count}, \
            emulated orders: {emulated_orders_count}, \
            active-local orders: {local_orders_count}, \
            open positions: {open_positions_count}"
        );

        return true;
    }

    let cache = core.cache_ref();
    let has_open_orders = cache.has_orders_open(None, None, Some(&strategy_id), None, None);
    let has_inflight_orders = cache.has_orders_inflight(None, None, Some(&strategy_id), None, None);
    let has_emulated_orders = cache.has_orders_emulated(None, None, Some(&strategy_id), None, None);
    let has_local_orders =
        cache.has_orders_active_local(None, None, Some(&strategy_id), None, None);

    if has_open_orders || has_inflight_orders || has_emulated_orders || has_local_orders {
        return false;
    }

    let mut instrument_ids: Vec<_> = cache
        .positions_open(None, None, Some(&strategy_id), None, None)
        .iter()
        .filter_map(|position| {
            // Keep failed conversions pending so close_all_positions reports the error
            match closing_qty(core, position.instrument_id, position.quantity) {
                Ok(None) => None,
                Ok(Some(_)) | Err(_) => Some(position.instrument_id),
            }
        })
        .collect();

    instrument_ids.sort();
    instrument_ids.dedup();

    let time_in_force = core.config.market_exit_time_in_force;
    let reduce_only = core.config.market_exit_reduce_only;
    let market_exit_tag = core.market_exit_tag;
    drop(cache);

    if instrument_ids.is_empty() {
        return true;
    }

    for instrument_id in instrument_ids {
        if let Err(e) = strategy.binding_close_all_positions(
            instrument_id,
            None,
            None,
            Some(vec![market_exit_tag]),
            Some(time_in_force),
            Some(reduce_only),
            None,
            None,
        ) {
            log::error!("Error re-submitting close orders for {instrument_id}: {e}");
        }
    }

    false
}

/// The next step of a [`Strategy::stop`] request.
#[doc(hidden)]
#[derive(Debug)]
pub enum StopStep {
    /// The runtime can stop the strategy.
    Proceed,
    /// An active market exit completes the stop.
    Defer,
    /// The strategy must start a market exit and pass its result to the completion step.
    ExitMarket,
}

// `ExitMarket` asks for a market exit, whose result goes to `complete_stop`
pub(crate) fn begin_stop<T: Strategy + StrategyNative + ?Sized>(strategy: &mut T) -> StopStep {
    let core = StrategyNative::strategy_core_mut(strategy);
    let actor_id = core.actor_id();
    if !core.config.manage_stop {
        // manage_stop is false - clean up any active market exit
        if core.is_exiting {
            cancel_market_exit_native(core);
        }

        return StopStep::Proceed;
    }

    if core.actor.state() != ComponentState::Running {
        return StopStep::Proceed;
    }

    if core.pending_stop {
        return StopStep::Defer; // Already waiting for market exit
    }

    core.pending_stop = true;
    if core.is_exiting {
        return StopStep::Defer;
    }

    log::info!("{actor_id} Initiating market exit before stop");
    StopStep::ExitMarket
}

// Returns whether to proceed with the stop, or defer it until the market exit completes
pub(crate) fn complete_stop<T: Strategy + StrategyNative + ?Sized>(
    strategy: &mut T,
    result: anyhow::Result<()>,
) -> bool {
    let core = StrategyNative::strategy_core_mut(strategy);

    if let Err(e) = result {
        log::warn!("Market exit failed during stop: {e}, proceeding with stop");
        core.pending_stop = false;
        return true;
    }

    // The exit hook can end the exit, which leaves no exit to wait for, and can complete the stop
    if !core.is_exiting {
        core.pending_stop = false;
        return core.actor.state() != ComponentState::Stopped;
    }

    false
}

/// Pending stop dependencies captured when a market exit begins finalization.
#[doc(hidden)]
#[must_use]
pub struct MarketExitStop(Option<core::StopDependencies>);

impl Debug for MarketExitStop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(MarketExitStop))
            .field("has_stop_dependencies", &self.0.is_some())
            .finish()
    }
}

impl MarketExitStop {
    /// Records any stop failure and runs the captured stop dependencies even after a stop error.
    pub fn finish(self, actor_id: ActorId, result: anyhow::Result<()>) {
        if let Err(e) = result {
            report_market_exit_stop_failure(actor_id, &e);
        }

        if let Some(stop) = self.0
            && let Err(e) = stop(Some(actor_id))
        {
            report_market_exit_stop_failure(actor_id, &e);
        }
    }
}

/// Cancels the market-exit timer, resets exit state, and returns any pending stop.
///
/// Detached callers finalize in order:
/// 1. Run `post_market_exit` outside the host borrow, containing any hook failure (as the native
///    finalizer does) so the pending stop step still runs.
/// 2. When `Some(stop)` was returned, check the fatal callback-failure latch and re-acquire
///    checked access to confirm the original registration is still active (so a strategy
///    re-registered during `post_market_exit` is not stopped, while the same registration still
///    stops if `post_market_exit` stopped and resumed it; lifecycle generation still governs
///    delivery of the timer hook). If the failure latch is set or the original registration is no
///    longer current, drop the token without stopping; otherwise check whether
///    `ComponentTrigger::Stop` is currently valid.
/// 3. Release checked access before attempting the registry stop: if the stop transition is
///    valid, call [`log_market_exit_stop`] and `stop_component` and pass that result to
///    [`MarketExitStop::finish`]; whenever `ComponentTrigger::Stop` is invalid (for example, if
///    `post_market_exit` already stopped or faulted the strategy), still call
///    `stop.finish(actor_id, Ok(()))` so the token's deferred shutdown dependencies run instead
///    of being dropped.
#[doc(hidden)]
#[must_use]
pub fn begin_market_exit_finalize<T: Strategy + StrategyNative + ?Sized>(
    strategy: &mut T,
) -> Option<MarketExitStop> {
    let core = StrategyNative::strategy_core_mut(strategy);
    let stop = core
        .pending_stop
        .then(|| MarketExitStop(core.replace_stop_dependencies(None)));
    cancel_market_exit_native(core);
    stop
}

/// Logs that market exit completed and the strategy is stopping.
#[doc(hidden)]
pub fn log_market_exit_stop(actor_id: ActorId) {
    log::info!("{actor_id} Market exit complete, stopping strategy");
}

pub(crate) fn report_market_exit_stop_failure(actor_id: ActorId, e: &anyhow::Error) {
    log::error!("{actor_id} Failed to stop: {e}");
    MarketExitStopErrors::record(format_args!(
        "{actor_id} Failed to stop after market exit: {e:#}"
    ));
}

thread_local! {
    static MARKET_EXIT_STOP_ERRORS: RefCell<Option<Vec<String>>> = const { RefCell::new(None) };
}

/// Collects failures from stops that complete after market exit on the current thread.
#[doc(hidden)]
#[derive(Debug)]
#[must_use]
pub struct MarketExitStopErrors {
    previous: Option<Vec<String>>,
    owning_thread: PhantomData<Rc<()>>,
}

impl MarketExitStopErrors {
    /// Starts collecting errors until the scope is dropped.
    pub fn enter() -> Self {
        Self {
            previous: MARKET_EXIT_STOP_ERRORS.replace(Some(Vec::new())),
            owning_thread: PhantomData,
        }
    }

    /// Records a deferred stop failure for the active shutdown, if any.
    pub fn record(error: impl Display) {
        MARKET_EXIT_STOP_ERRORS.with_borrow_mut(|errors| {
            if let Some(errors) = errors {
                errors.push(format!("{error:#}"));
            }
        });
    }

    /// Returns whether a deferred stop has failed in this scope.
    #[must_use]
    pub fn has_errors(&self) -> bool {
        MARKET_EXIT_STOP_ERRORS
            .with_borrow(|errors| errors.as_ref().is_some_and(|errors| !errors.is_empty()))
    }

    /// Adds the collected errors to the result of the operation.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation or a deferred stop failed.
    pub fn finish(self, result: anyhow::Result<()>) -> anyhow::Result<()> {
        let errors = MARKET_EXIT_STOP_ERRORS.take().unwrap_or_default();
        if errors.is_empty() {
            return result;
        }

        let errors = errors.join("\n");

        match result {
            Ok(()) => anyhow::bail!("{errors}"),
            Err(e) => {
                let message = format!("{e:#}\n{errors}");
                Err(e.context(message))
            }
        }
    }
}

impl Drop for MarketExitStopErrors {
    fn drop(&mut self) {
        MARKET_EXIT_STOP_ERRORS.replace(self.previous.take());
    }
}

pub(super) fn submit_order_native<T>(
    strategy: &mut T,
    order: &OrderAny,
    position_id: Option<PositionId>,
    client_id: Option<ClientId>,
    params: Option<Params>,
) -> anyhow::Result<()>
where
    T: Strategy + StrategyNative + ?Sized,
{
    let core = StrategyNative::strategy_core_mut(strategy);

    let trader_id = registered_trader_id(core)?;
    let strategy_id = registered_strategy_id(core)?;
    let ts_init = core.clock_mut().timestamp_ns();

    if order.status() != OrderStatus::Initialized {
        anyhow::bail!(
            "Order denied: invalid status for {}, expected INITIALIZED",
            order.client_order_id()
        );
    }

    let market_exit_tag = core.market_exit_tag;
    let is_market_exit_order = order
        .tags()
        .is_some_and(|tags| tags.contains(&market_exit_tag));
    let should_deny_for_market_exit =
        core.is_exiting && !order.is_reduce_only() && !is_market_exit_order;

    let params = params.filter(|params| !params.is_empty());

    let normalized;

    let order = {
        let cache_rc = core.cache_rc();
        let mut cache = cache_rc.try_borrow_mut().map_err(|_| {
            anyhow::anyhow!(
                "Cannot submit order {}: cache is currently borrowed",
                order.client_order_id()
            )
        })?;

        let client_order_id = order.client_order_id();
        if cache.order(&client_order_id).is_some_and(|cached_order| {
            !cached_order.is_active_local()
                || (cached_order.is_primary()
                    && cached_order
                        .events_ref()
                        .iter()
                        .any(|event| matches!(event, OrderEventAny::Updated(_))))
        }) || cache.is_order_algorithm_handed_off(&client_order_id)
            || cache.is_order_dispatched(&client_order_id)
        {
            anyhow::bail!("Order denied: duplicate {client_order_id}");
        }

        // Persist an exact initialization so replay can construct the primary before any reductions
        let quantity = order.quantity();
        let order = if order.is_primary()
            && order.event_count() == 1
            && quantity.checked_rescale(quantity.precision).is_none()
            && let Some(instrument) = cache.instrument(&order.instrument_id())
            && let Some(exact) = quantity.checked_rescale(instrument.size_precision())
        {
            let mut init = order.init_event().clone();
            init.quantity = exact;
            normalized = OrderAny::try_from(init)?;
            &normalized
        } else {
            order
        };

        if !should_deny_for_market_exit {
            cache.add_order(order.clone(), position_id, client_id, true)?;
        }

        order
    };

    if should_deny_for_market_exit {
        let code = OrderDeniedCode::from(&OrderDeniedReason::MarketExitInProgress);
        deny_order_native(
            StrategyNative::strategy_core_mut(strategy),
            order,
            Ustr::from(code.as_ref()),
        );
        return Ok(());
    }

    publish_order_initialized(order);

    let command = SubmitOrder::new(
        trader_id,
        client_id,
        strategy_id,
        order.instrument_id(),
        order.client_order_id(),
        order.init_event().clone(),
        order.exec_algorithm_id(),
        position_id,
        params,
        UUID4::new(),
        ts_init,
        None, // correlation_id
        None, // causation_id
    );

    if order.emulation_trigger().is_some() {
        send_emulator_command(TradingCommand::SubmitOrder(command));
    } else if let Some(exec_algorithm_id) = order.exec_algorithm_id() {
        send_algo_command(command, exec_algorithm_id);
    } else {
        send_risk_command(TradingCommand::SubmitOrder(command));
    }

    set_gtd_expiry_native(strategy, order)?;
    Ok(())
}

// Returns whether author hooks can run; `current` is false after a lifecycle change since admission
pub(crate) fn maintain_order_event<T: Strategy + StrategyNative + ?Sized>(
    strategy: &mut T,
    event: &OrderEventAny,
    current: bool,
) -> bool {
    let running = {
        let core = StrategyNative::strategy_core_mut(strategy);
        let id = &core.actor.actor_id;

        let is_warning = match event {
            OrderEventAny::Rejected(event) => {
                !event.due_post_only || core.config.log_rejected_due_post_only_as_warning
            }
            OrderEventAny::Denied(_)
            | OrderEventAny::ModifyDenied(_)
            | OrderEventAny::CancelDenied(_)
            | OrderEventAny::CancelRejected(_)
            | OrderEventAny::ModifyRejected(_) => true,
            _ => false,
        };

        if is_warning {
            log::warn!("{id} {RECV}{EVT} {event}");
        } else if core.actor.config.log_events {
            log::info!("{id} {RECV}{EVT} {event}");
        }

        core.actor.is_running()
    };

    let client_order_id = event.client_order_id();

    let cached_order_is_closed = {
        let core = StrategyNative::strategy_core_mut(strategy);
        core.cache_ref()
            .order(&client_order_id)
            .map(|order| order.is_closed())
    };

    let is_terminal = match event {
        OrderEventAny::FillVoided(event) => cached_order_is_closed.unwrap_or(!event.is_reopened),
        OrderEventAny::Filled(_) => cached_order_is_closed.unwrap_or(true),
        OrderEventAny::Updated(_)
        | OrderEventAny::ModifyRejected(_)
        | OrderEventAny::ModifyDenied(_) => cached_order_is_closed.unwrap_or(false),
        OrderEventAny::Canceled(_)
        | OrderEventAny::Rejected(_)
        | OrderEventAny::Expired(_)
        | OrderEventAny::Denied(_) => true,
        _ => false,
    };

    // GTD timer cleanup runs regardless of state so timers do not leak when
    // terminal events arrive during the post-stop delay.
    if is_terminal {
        strategy.binding_cancel_gtd_expiry(&client_order_id);
    }

    // A slice spawned during start or resume may initialize before the transition
    // completes or arrive queued after the lifecycle generation advances
    let dispatch = running && current;
    if dispatch
        || (matches!(event, OrderEventAny::Initialized(_))
            && matches!(
                StrategyNative::strategy_core(strategy).actor.state(),
                ComponentState::Starting | ComponentState::Resuming | ComponentState::Running
            ))
    {
        maintain_gtd_timer(strategy, event);
    }

    if !dispatch {
        return false;
    }

    let manager_actions = {
        let core = StrategyNative::strategy_core_mut(strategy);
        if core.config.manage_contingent_orders {
            core.order_manager
                .as_mut()
                .map_or_else(Vec::new, |manager| manager.handle_event(event))
        } else {
            Vec::new()
        }
    };

    dispatch_manager_actions_native(strategy, manager_actions, Some(event.event_id()));

    true
}

// Returns whether author hooks can run; `current` is false after a lifecycle change since admission
pub(crate) fn maintain_position_event<T: Strategy + StrategyNative + ?Sized>(
    strategy: &T,
    event: &PositionEvent,
    current: bool,
) -> bool {
    let core = StrategyNative::strategy_core(strategy);
    if core.actor.config.log_events {
        let id = &core.actor.actor_id;
        log::info!("{id} {RECV}{EVT} {event:?}");
    }

    // An adjustment has no author hook
    current && core.actor.is_running() && !matches!(event, PositionEvent::PositionAdjusted(_))
}

fn maintain_gtd_timer<T: Strategy + StrategyNative + ?Sized>(
    strategy: &mut T,
    event: &OrderEventAny,
) {
    match event {
        OrderEventAny::Initialized(init) if init.time_in_force == TimeInForce::Gtd => {}
        OrderEventAny::CancelDenied(_) | OrderEventAny::CancelRejected(_) => {}
        OrderEventAny::FillVoided(event) if event.is_reopened => {}
        _ => return,
    }

    let client_order_id = event.client_order_id();
    let order = StrategyNative::strategy_core_mut(strategy)
        .cache_ref()
        .order(&client_order_id)
        .map(|order| order.clone());

    let Some(order) = order else {
        return;
    };

    let needs_timer = match event {
        OrderEventAny::Initialized(init) => order.is_spawned() && order.init_id() == init.event_id,
        OrderEventAny::CancelDenied(_) | OrderEventAny::CancelRejected(_) => {
            (order.is_open() || order.is_inflight()) && !order.has_pending_cancel_command()
        }
        OrderEventAny::FillVoided(_) => order.is_open(),
        _ => false,
    };

    if !needs_timer
        || StrategyNative::strategy_core(strategy)
            .gtd_timers
            .contains_key(&client_order_id)
    {
        return;
    }

    let now = StrategyNative::strategy_core_mut(strategy)
        .clock_mut()
        .timestamp_ns();

    if matches!(event, OrderEventAny::CancelDenied(_))
        && order.expire_time().is_some_and(|expiry| expiry <= now)
    {
        log::warn!("GTD cancel denied for expired order {client_order_id}; order remains open");
        return;
    }

    if let Err(e) = set_gtd_expiry_native(strategy, &order) {
        log::error!("Failed to set GTD expiry for {client_order_id}: {e}");
    }
}

fn market_exit_with_binding<T: Strategy + StrategyMarketExitBinding + ?Sized>(
    strategy: &mut T,
) -> anyhow::Result<()> {
    let Some(orders) = strategy.binding_begin_market_exit()? else {
        return Ok(());
    };

    strategy.on_market_exit();
    strategy.binding_complete_market_exit(orders)
}

fn stop_with_binding<T: Strategy + StrategyMarketExitBinding + ?Sized>(strategy: &mut T) -> bool {
    match strategy.binding_begin_stop() {
        StopStep::Proceed => true,
        StopStep::Defer => false,
        StopStep::ExitMarket => {
            let result = market_exit_with_binding(strategy);
            strategy.binding_complete_stop(result)
        }
    }
}

fn check_market_exit_native<T: Strategy + StrategyNative + Component + ?Sized>(strategy: &mut T) {
    if market_exit_finished(strategy) {
        finalize_market_exit_native(strategy);
    }
}

fn finalize_market_exit_native<T: Strategy + StrategyNative + Component + ?Sized>(
    strategy: &mut T,
) {
    let actor_id = StrategyNative::strategy_core(strategy).actor_id();
    let stop = begin_market_exit_finalize(strategy);

    let hook_result = catch_unwind(AssertUnwindSafe(|| {
        strategy.post_market_exit();
    }));

    if let Err(e) = hook_result {
        log::error!("{actor_id} Error in post_market_exit: {e:?}");
    }

    if let Some(stop) = stop {
        log_market_exit_stop(actor_id);

        // An exit finalized from on_market_exit already holds the registry borrow
        let result = with_component_borrow(actor_id.inner(), |_| Component::stop(strategy));
        stop.finish(actor_id, result);
    }

    let core = StrategyNative::strategy_core_mut(strategy);
    debug_assert!(
        !(core.pending_stop && !core.is_exiting && core.actor.state() == ComponentState::Running),
        "INVARIANT: stuck state after finalize_market_exit"
    );
}

fn cancel_market_exit_native(core: &mut StrategyCore) {
    let timer_name = core.market_exit_timer_name;
    if core
        .clock_mut()
        .timer_names()
        .contains(&timer_name.as_str())
    {
        core.clock_mut().cancel_timer(timer_name.as_str());
    }

    core.reset_market_exit_state();
}

fn cancel_gtd_expiry_native(core: &mut StrategyCore, client_order_id: ClientOrderId) {
    if let Some(timer_name) = core.gtd_timers.remove(&client_order_id) {
        core.clock_mut().cancel_timer(timer_name.as_str());
        log::debug!("Canceled GTD expiry timer for {client_order_id}");
    }
}

fn set_gtd_expiry_native<T: Strategy + StrategyNative + ?Sized>(
    strategy: &mut T,
    order: &OrderAny,
) -> anyhow::Result<()> {
    let core = StrategyNative::strategy_core_mut(strategy);
    if !core.config.manage_gtd_expiry || order.time_in_force() != TimeInForce::Gtd {
        return Ok(());
    }

    let Some(expire_time) = order.expire_time() else {
        return Ok(());
    };

    let client_order_id = order.client_order_id();

    if core
        .cache_ref()
        .order(&client_order_id)
        .is_some_and(|cached| cached.is_closed() || cached.has_pending_cancel_command())
    {
        return Ok(());
    }

    let timer_name = format!("GTD-EXPIRY:{client_order_id}");

    let current_time_ns = {
        let clock = core.clock_mut();
        clock.timestamp_ns()
    };

    if current_time_ns >= expire_time.as_u64() {
        log::info!("GTD order {client_order_id} already expired, canceling immediately");
        return strategy.binding_cancel_order(order.client_order_id(), None, None);
    }

    {
        let mut clock = core.clock_mut();
        clock.set_time_alert_ns(&timer_name, expire_time, None, None)?;
    }

    core.gtd_timers
        .insert(client_order_id, Ustr::from(&timer_name));

    log::debug!("Set GTD expiry timer for {client_order_id} at {expire_time}");
    Ok(())
}

/// Cancels the GTD order named by `event` when its timer is still tracked by `strategy`.
#[doc(hidden)]
pub fn expire_gtd_order_native<T: Strategy + StrategyNative + ?Sized>(
    strategy: &mut T,
    event: &TimeEvent,
) {
    let timer_name = event.name;

    let Some(client_order_id) = timer_name
        .strip_prefix("GTD-EXPIRY:")
        .and_then(|value| ClientOrderId::new_checked(value).ok())
    else {
        log::error!("Invalid GTD timer name format: {timer_name}");
        return;
    };

    let core = StrategyNative::strategy_core_mut(strategy);
    if core.gtd_timers.get(&client_order_id) != Some(&timer_name) {
        return;
    }

    core.gtd_timers.remove(&client_order_id);

    let order = core.cache_ref().order(&client_order_id).map(|o| o.clone());

    let Some(order) = order else {
        log::warn!("GTD order {client_order_id} not found in cache");
        return;
    };

    log::info!("GTD order {client_order_id} expired");

    if let Err(e) = cancel_order_with_causation(
        strategy,
        order.client_order_id(),
        None,
        None,
        Some(event.event_id),
    ) {
        log::error!("Failed to cancel expired GTD order {client_order_id}: {e}");
    }
}

fn reactivate_gtd_timers_native<T: Strategy + StrategyNative + ?Sized>(strategy: &mut T) {
    let core = StrategyNative::strategy_core_mut(strategy);

    let Some(strategy_id) = core.strategy_id() else {
        log::error!("Cannot reactivate GTD timers: strategy_id is not set");
        return;
    };

    let current_time_ns = core.clock_mut().timestamp_ns();

    let gtd_orders: Vec<OrderAny> = core
        .cache_ref()
        .orders_open(None, None, Some(&strategy_id), None, None)
        .into_iter()
        .filter(|o| o.time_in_force() == TimeInForce::Gtd)
        .map(|o| o.clone())
        .collect();

    for order in gtd_orders {
        let Some(expire_time) = order.expire_time() else {
            continue;
        };

        let expire_time_ns = expire_time.as_u64();
        let client_order_id = order.client_order_id();

        if current_time_ns >= expire_time_ns {
            log::info!("GTD order {client_order_id} already expired, canceling immediately");

            if let Err(e) = strategy.binding_cancel_order(order.client_order_id(), None, None) {
                log::error!("Failed to cancel expired GTD order {client_order_id}: {e}");
            }
        } else if let Err(e) = set_gtd_expiry_native(strategy, &order) {
            log::error!("Failed to set GTD expiry timer for {client_order_id}: {e}");
        }
    }
}

fn dispatch_manager_actions_native<T: Strategy + StrategyNative + ?Sized>(
    strategy: &mut T,
    actions: Vec<OrderManagerAction>,
    causation_id: Option<UUID4>,
) {
    for action in actions {
        match action {
            OrderManagerAction::PublishInitialized(event) => {
                let topic = msgbus::switchboard::get_event_order_topic(event.strategy_id());
                msgbus::publish_order_event(topic, &event);
            }
            OrderManagerAction::SubmitToEmulator(command) => {
                send_emulator_command(TradingCommand::SubmitOrder(command));
            }
            OrderManagerAction::SubmitToRisk(command) => {
                send_risk_command(TradingCommand::SubmitOrder(command));
            }
            OrderManagerAction::SubmitToAlgorithm {
                command,
                exec_algorithm_id,
            } => send_algo_command(command, exec_algorithm_id),
            OrderManagerAction::CancelLocal(order) => {
                let client_order_id = order.client_order_id();

                if let Err(e) =
                    cancel_order_with_causation(strategy, client_order_id, None, None, causation_id)
                {
                    log::error!("Failed to dispatch contingent cancel for {client_order_id}: {e}");
                }
            }
            OrderManagerAction::ModifyLocalQuantity { order, quantity } => {
                let client_order_id = order.client_order_id();

                if let Err(e) = modify_order_with_causation(
                    strategy,
                    client_order_id,
                    Some(quantity),
                    None,
                    None,
                    None,
                    None,
                    causation_id,
                ) {
                    log::error!("Failed to dispatch contingent modify for {client_order_id}: {e}");
                }
            }
        }
    }
}

fn mark_order_pending_update_native(
    core: &mut StrategyCore,
    order: &OrderAny,
    command_id: UUID4,
    quantity: Option<Quantity>,
) -> anyhow::Result<bool> {
    if order.is_active_local() {
        return Ok(true);
    }

    let strategy_id = order.strategy_id();
    required_account_id(order, "pending update")?;
    let event = OrderEventAny::PendingUpdate(generate_order_pending_update_native(
        core, order, command_id, quantity,
    ));

    {
        let cache_rc = core.cache_rc();
        let mut cache = cache_rc.borrow_mut();
        match cache.update_order(&event) {
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.downcast_ref::<OrderError>(),
                    Some(OrderError::InvalidStateTransition)
                ) =>
            {
                log::warn!("InvalidStateTrigger: {e}, did not apply pending update event");
                return Ok(false);
            }
            Err(e) => return Err(e),
        }
    }

    let topic = format!("events.order.{strategy_id}");
    msgbus::publish_order_event(topic.into(), &event);
    msgbus::publish_order_event(
        msgbus::switchboard::get_order_pending_update_topic(order.instrument_id()),
        &event,
    );

    Ok(true)
}

fn mark_order_pending_cancel_native(
    core: &mut StrategyCore,
    order: &OrderAny,
    command_id: UUID4,
) -> anyhow::Result<bool> {
    if order.is_closed() || order.is_pending_cancel() {
        log::warn!(
            "Cannot cancel order: state is {:?}, {order:?}",
            order.status()
        );
        return Ok(false);
    }

    if order.is_active_local() {
        return Ok(true);
    }

    let strategy_id = order.strategy_id();
    required_account_id(order, "pending cancel")?;
    let event = OrderEventAny::PendingCancel(generate_order_pending_cancel_native(
        core, order, command_id,
    ));

    {
        let cache_rc = core.cache_rc();
        let mut cache = cache_rc.borrow_mut();
        match cache.update_order(&event) {
            Ok(_) => {}
            Err(e)
                if matches!(
                    e.downcast_ref::<OrderError>(),
                    Some(OrderError::InvalidStateTransition)
                ) =>
            {
                log::warn!("InvalidStateTrigger: {e}, did not apply pending cancel event");
                return Ok(false);
            }
            Err(e) => return Err(e),
        }

        cache.update_order_pending_cancel_local(order);
    }

    let topic = format!("events.order.{strategy_id}");
    msgbus::publish_order_event(topic.into(), &event);
    msgbus::publish_order_event(
        msgbus::switchboard::get_order_pending_cancel_topic(order.instrument_id()),
        &event,
    );

    Ok(true)
}

fn generate_order_pending_update_native(
    core: &mut StrategyCore,
    order: &OrderAny,
    command_id: UUID4,
    quantity: Option<Quantity>,
) -> OrderPendingUpdate {
    let ts_now = core.clock_mut().timestamp_ns();

    OrderPendingUpdate::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.account_id(),
        UUID4::new(),
        ts_now,
        ts_now,
        false,
        order.venue_order_id(),
        quantity,
        Some(command_id),
    )
}

fn generate_order_pending_cancel_native(
    core: &mut StrategyCore,
    order: &OrderAny,
    command_id: UUID4,
) -> OrderPendingCancel {
    let ts_now = core.clock_mut().timestamp_ns();

    OrderPendingCancel::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        order.account_id(),
        UUID4::new(),
        ts_now,
        ts_now,
        false,
        order.venue_order_id(),
        Some(command_id),
    )
}

fn deny_order_native(core: &mut StrategyCore, order: &OrderAny, reason: Ustr) {
    let Some(trader_id) = core.trader_id() else {
        log::error!(
            "Cannot deny order {}: trader_id is not set",
            order.client_order_id()
        );
        return;
    };

    let Some(strategy_id) = core.strategy_id() else {
        log::error!(
            "Cannot deny order {}: strategy_id is not set",
            order.client_order_id()
        );
        return;
    };

    let ts_now = core.clock_mut().timestamp_ns();

    let event = OrderDenied::new(
        trader_id,
        strategy_id,
        order.instrument_id(),
        order.client_order_id(),
        reason,
        UUID4::new(),
        ts_now,
        ts_now,
        None,
    );

    log::warn!(
        "{strategy_id} Order {} denied: {reason}",
        order.client_order_id()
    );

    let publish_initialized = {
        let cache_rc = core.cache_rc();
        let mut cache = cache_rc.borrow_mut();
        if cache.order_exists(&order.client_order_id()) {
            false
        } else {
            match cache.add_order(order.clone(), None, None, true) {
                Ok(()) => true,
                Err(e) => {
                    log::warn!("Failed to add denied order to cache: {e}");
                    false
                }
            }
        }
    };

    if publish_initialized {
        publish_order_initialized(order);
    }

    let event = OrderEventAny::Denied(event);

    let applied = {
        let cache_rc = core.cache_rc();
        let mut cache = cache_rc.borrow_mut();
        if let Err(e) = cache.update_order(&event) {
            log::warn!("Failed to apply OrderDenied event: {e}");
            false
        } else {
            true
        }
    };

    if applied {
        let topic = format!("events.order.{strategy_id}");
        msgbus::publish_order_event(topic.into(), &event);
    }
}

fn deny_order_list_native(core: &mut StrategyCore, orders: &[OrderAny], reason: Ustr) {
    for order in orders {
        if !order.is_closed() {
            deny_order_native(core, order, reason);
        }
    }
}

fn publish_order_initialized(order: &OrderAny) {
    let topic = msgbus::switchboard::get_event_order_topic(order.strategy_id());
    let event = OrderEventAny::Initialized(order.init_event().clone());
    msgbus::publish_order_event(topic, &event);
}

fn send_emulator_command(command: TradingCommand) {
    log_cmd_send(&command);
    let endpoint = MessagingSwitchboard::order_emulator_execute();
    msgbus::send_trading_command(endpoint, command);
}

fn send_algo_command(command: SubmitOrder, exec_algorithm_id: ExecAlgorithmId) {
    let id = command.strategy_id;
    log::info!("{id} {CMD}{SEND} {command}");

    let endpoint = format!("{exec_algorithm_id}.execute");
    msgbus::send_any(endpoint.into(), &TradingCommand::SubmitOrder(command));
}

fn send_risk_command(command: TradingCommand) {
    log_cmd_send(&command);
    let endpoint = MessagingSwitchboard::risk_engine_queue_execute();
    msgbus::send_trading_command(endpoint, command);
}

fn send_exec_command(command: TradingCommand) {
    log_cmd_send(&command);
    let endpoint = MessagingSwitchboard::exec_engine_queue_execute();
    msgbus::send_trading_command(endpoint, command);
}

fn log_cmd_send(command: &TradingCommand) {
    if let Some(id) = command.strategy_id() {
        log::info!("{id} {CMD}{SEND} {command}");
    } else {
        log::info!("{CMD}{SEND} {command}");
    }
}

fn closing_qty(
    core: &StrategyCore,
    instrument_id: InstrumentId,
    quantity: Quantity,
) -> anyhow::Result<Option<Quantity>> {
    let cache = core.cache_ref();

    let instrument = cache.instrument(&instrument_id).ok_or_else(|| {
        anyhow::anyhow!("Cannot close position: instrument {instrument_id} is not cached")
    })?;

    let Some(rounded) = quantity.checked_floor_to_increment(instrument.size_increment()) else {
        anyhow::bail!("close quantity cannot be aligned to the size increment");
    };

    if rounded.is_zero() {
        log::warn!(
            "Cannot close {instrument_id} position: quantity {quantity} is below the size increment"
        );
        return Ok(None);
    }

    Ok(Some(rounded))
}

fn order_for_command(
    core: &StrategyCore,
    client_order_id: ClientOrderId,
    client_id: Option<ClientId>,
) -> Result<(OrderAny, Option<ExecAlgorithmId>, Option<ClientId>), OrderLookupError> {
    let cache = core.cache_ref();
    let order = cache.try_order_owned(&client_order_id)?;
    let algo_id = order.exec_algorithm_id();
    let local_algo_id =
        algo_id.filter(|_| order.is_active_local() && !cache.is_order_dispatched(&client_order_id));
    let client_id = if algo_id.is_some() {
        client_id.or_else(|| cache.client_id(&client_order_id).copied())
    } else {
        client_id
    };

    Ok((order, local_algo_id, client_id))
}

fn registered_trader_id(core: &StrategyCore) -> anyhow::Result<TraderId> {
    core.trader_id()
        .ok_or_else(|| anyhow::anyhow!("Strategy not registered: trader_id is not set"))
}

fn registered_strategy_id(core: &StrategyCore) -> anyhow::Result<StrategyId> {
    core.strategy_id()
        .ok_or_else(|| anyhow::anyhow!("Strategy not registered: strategy_id is not set"))
}

// Trailing stops carry a venue-maintained trigger that a modify can reset, matching the risk
// engine's modify projection.
fn has_trigger_price(order_type: OrderType) -> bool {
    STOP_ORDER_TYPES.contains(&order_type)
        || matches!(
            order_type,
            OrderType::TrailingStopMarket | OrderType::TrailingStopLimit
        )
}

fn required_account_id(order: &OrderAny, operation: &str) -> anyhow::Result<AccountId> {
    order.account_id().ok_or_else(|| {
        anyhow::anyhow!(
            "Cannot generate {operation} event for {}: account_id is not set",
            order.client_order_id()
        )
    })
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, fmt::Debug, rc::Rc, sync::Mutex};

    use nautilus_common::{
        actor::{
            DataActor, drain_callbacks,
            registry::{deregister_actor, try_get_actor_unchecked},
        },
        cache::{Cache, ORDER_NOT_FOUND},
        clock::{Clock, VirtualClock},
        component::{Component, deregister_component, register_component_actor},
        enums::ComponentState,
        factories::OrderFactory,
        logging::{
            arm_shutdown_on_error, disarm_shutdown_on_error, init_logging, logger::LoggerConfig,
            take_shutdown_on_error_trigger, writer::FileWriterConfig,
        },
        msgbus::{
            self, MessagingSwitchboard, TypedHandler, TypedIntoHandler,
            stubs::{
                TypedIntoMessageSavingHandler, TypedMessageSavingHandler, get_any_saving_handler,
                get_typed_into_message_saving_handler, get_typed_message_saving_handler,
            },
        },
        timer::{TimeEvent, TimeEventCallback},
    };
    use nautilus_core::{DurationNanos, UnixNanos};
    use nautilus_execution::{engine::ExecutionEngine, order_emulator::emulator::OrderEmulator};
    use nautilus_model::{
        data::QuoteTick,
        enums::{
            ContingencyType, LiquiditySide, OmsType, OrderSide, OrderStatus, OrderType,
            PositionAdjustmentType, PositionSide, TrailingOffsetType, TriggerType,
        },
        events::{
            OrderAccepted, OrderCanceled, OrderFilled, OrderRejected, PositionAdjusted,
            order::spec::{
                OrderAcceptedSpec, OrderCancelDeniedSpec, OrderCancelRejectedSpec,
                OrderCanceledSpec, OrderEmulatedSpec, OrderExpiredSpec, OrderFillVoidedSpec,
                OrderFilledSpec, OrderModifyRejectedSpec, OrderPendingCancelSpec,
                OrderPendingUpdateSpec, OrderRejectedSpec, OrderReleasedSpec, OrderTriggeredSpec,
                OrderUpdatedSpec,
            },
        },
        identifiers::{
            AccountId, ActorId, ClientOrderId, InstrumentId, OrderListId, PositionId, StrategyId,
            TradeId, TraderId, VenueOrderId,
        },
        instruments::{InstrumentAny, stubs::currency_pair_btcusdt},
        orderbook::own::OwnOrderBook,
        orders::{LimitOrder, MarketOrder, OrderTestBuilder, stubs::TestOrderEventStubs},
        stubs::TestDefault,
        types::{Currency, Money, Price},
    };
    use nautilus_portfolio::portfolio::Portfolio;
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde_json::Value;

    use super::{stubs::run_with_queued_order_events, *};
    use crate::{cache_database::FailNthAddOrderDatabase, nautilus_strategy};

    #[derive(Debug)]
    struct TestStrategy {
        core: StrategyCore,
        start_calls: usize,
        on_order_rejected_called: bool,
        on_order_event_called: bool,
        on_order_accepted_called: bool,
        on_order_canceled_called: bool,
        on_order_filled_called: bool,
        on_order_fill_voided_called: bool,
        on_order_expired_called: bool,
        order_event_timeline: Rc<RefCell<Vec<&'static str>>>,
        on_position_event_called: bool,
        on_position_opened_called: bool,
        on_position_changed_called: bool,
        on_position_closed_called: bool,
    }

    #[derive(Debug)]
    struct ModifyRejectionStrategy {
        core: StrategyCore,
        rejections: Vec<(OrderModifyRejected, OrderAny)>,
    }

    #[derive(Debug)]
    struct CoreFreeStrategy {
        started: bool,
    }

    #[derive(Debug)]
    struct InitializedModifyStrategy {
        core: StrategyCore,
        modified_quantity: Quantity,
    }

    #[derive(Debug)]
    struct StartOverrideStrategy {
        core: StrategyCore,
        open_statuses_on_start: Vec<OrderStatus>,
    }

    #[derive(Debug)]
    struct TimerOverrideStrategy {
        core: StrategyCore,
        gtd_expiries: usize,
        market_exit_checks: usize,
    }

    impl DataActor for ModifyRejectionStrategy {}

    nautilus_strategy!(ModifyRejectionStrategy, {
        fn on_order_modify_rejected(&mut self, event: OrderModifyRejected) {
            let order = self.cache().order(&event.client_order_id).unwrap();
            self.rejections.push((event, order));
        }
    });

    impl DataActor for CoreFreeStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.started = true;
            Ok(())
        }
    }

    impl Strategy for CoreFreeStrategy {}

    impl DataActor for InitializedModifyStrategy {}

    nautilus_strategy!(InitializedModifyStrategy, {
        fn on_order_initialized(&mut self, event: OrderInitialized) {
            self.modify_order(
                event.client_order_id,
                Some(self.modified_quantity),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        }
    });

    impl DataActor for StartOverrideStrategy {}

    nautilus_strategy!(StartOverrideStrategy, {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.open_statuses_on_start = self
                .core
                .cache_ref()
                .orders_open(None, None, None, None, None)
                .iter()
                .map(|order| order.status())
                .collect();
            Ok(())
        }
    });

    impl DataActor for TimerOverrideStrategy {
        fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
            Strategy::on_time_event(self, event)
        }
    }

    nautilus_strategy!(TimerOverrideStrategy, {
        fn check_market_exit(&mut self, _event: TimeEvent) {
            self.market_exit_checks += 1;
        }

        fn expire_gtd_order(&mut self, _event: TimeEvent) {
            self.gtd_expiries += 1;
        }
    });

    impl TestStrategy {
        fn new(config: StrategyConfig) -> Self {
            Self {
                core: StrategyCore::new(config),
                start_calls: 0,
                on_order_rejected_called: false,
                on_order_event_called: false,
                on_order_accepted_called: false,
                on_order_canceled_called: false,
                on_order_filled_called: false,
                on_order_fill_voided_called: false,
                on_order_expired_called: false,
                order_event_timeline: Rc::new(RefCell::new(Vec::new())),
                on_position_event_called: false,
                on_position_opened_called: false,
                on_position_changed_called: false,
                on_position_closed_called: false,
            }
        }
    }

    impl DataActor for TestStrategy {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.start_calls += 1;
            Ok(())
        }
    }

    nautilus_strategy!(TestStrategy, {
        fn on_order_canceled(&mut self, _event: &OrderCanceled) {
            self.on_order_canceled_called = true;
        }

        fn on_order_filled(&mut self, _event: &OrderFilled) {
            self.on_order_filled_called = true;
            self.order_event_timeline.borrow_mut().push("specific");
        }

        fn on_order_fill_voided(&mut self, _event: &OrderFillVoided) {
            self.on_order_fill_voided_called = true;
        }

        fn on_order_rejected(&mut self, _event: OrderRejected) {
            self.on_order_rejected_called = true;
        }

        fn on_order_event(&mut self, _event: OrderEventAny) {
            self.on_order_event_called = true;
            self.order_event_timeline.borrow_mut().push("aggregate");
        }

        fn on_order_accepted(&mut self, _event: OrderAccepted) {
            self.on_order_accepted_called = true;
        }

        fn on_order_expired(&mut self, _event: OrderExpired) {
            self.on_order_expired_called = true;
        }

        fn on_position_opened(&mut self, _event: PositionOpened) {
            self.on_position_opened_called = true;
        }

        fn on_position_event(&mut self, _event: PositionEvent) {
            self.on_position_event_called = true;
        }

        fn on_position_changed(&mut self, _event: PositionChanged) {
            self.on_position_changed_called = true;
        }

        fn on_position_closed(&mut self, _event: PositionClosed) {
            self.on_position_closed_called = true;
        }
    });

    fn create_test_strategy() -> TestStrategy {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        TestStrategy::new(config)
    }

    fn create_gtd_managed_strategy() -> TestStrategy {
        TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_gtd_expiry: true,
            ..Default::default()
        })
    }

    fn register_strategy(strategy: &mut TestStrategy) {
        let _clock = register_strategy_with_clock(strategy);
    }

    fn register_strategy_with_clock(strategy: &mut TestStrategy) -> Rc<RefCell<VirtualClock>> {
        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(trader_id, clock.clone(), cache, portfolio)
            .unwrap();
        strategy.initialize().unwrap();
        clock
    }

    fn register_gtd_strategy(strategy: &mut TestStrategy) -> Rc<RefCell<VirtualClock>> {
        let clock = register_strategy_with_clock(strategy);
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        clock
    }

    fn start_strategy(strategy: &mut TestStrategy) {
        strategy.start().unwrap();
    }

    fn stop_strategy(strategy: &mut TestStrategy) {
        Component::stop(strategy).unwrap();
    }

    fn make_filled(client_order_id: ClientOrderId) -> OrderEventAny {
        OrderEventAny::Filled(
            OrderFilledSpec::builder()
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("TEST-001"))
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .client_order_id(client_order_id)
                .venue_order_id(VenueOrderId::test_default())
                .account_id(AccountId::from("ACC-001"))
                .trade_id(TradeId::test_default())
                .last_qty(Quantity::default())
                .last_px(Price::default())
                .currency(Currency::from("USD"))
                .liquidity_side(LiquiditySide::Taker)
                .event_id(UUID4::default())
                .build(),
        )
    }

    fn make_fill_voided(client_order_id: ClientOrderId, is_reopened: bool) -> OrderEventAny {
        OrderEventAny::FillVoided(
            OrderFillVoidedSpec::builder()
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("TEST-001"))
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .client_order_id(client_order_id)
                .venue_order_id(VenueOrderId::test_default())
                .account_id(AccountId::from("ACC-001"))
                .is_reopened(is_reopened)
                .build(),
        )
    }

    fn make_terminal_fill_voided(client_order_id: ClientOrderId) -> OrderEventAny {
        make_fill_voided(client_order_id, false)
    }

    fn make_canceled(client_order_id: ClientOrderId) -> OrderEventAny {
        OrderEventAny::Canceled(
            OrderCanceledSpec::builder()
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("TEST-001"))
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .client_order_id(client_order_id)
                .account_id(AccountId::from("ACC-001"))
                .event_id(UUID4::default())
                .build(),
        )
    }

    fn make_rejected(client_order_id: ClientOrderId) -> OrderEventAny {
        OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("TEST-001"))
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .client_order_id(client_order_id)
                .account_id(AccountId::from("ACC-001"))
                .reason("Test rejection".into())
                .event_id(UUID4::default())
                .build(),
        )
    }

    fn make_cancel_denied(client_order_id: ClientOrderId) -> OrderEventAny {
        OrderEventAny::CancelDenied(
            OrderCancelDeniedSpec::builder()
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("TEST-001"))
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .client_order_id(client_order_id)
                .reason("Test denial".into())
                .venue_order_id(VenueOrderId::from(client_order_id.as_str()))
                .account_id(AccountId::from("ACC-001"))
                .build(),
        )
    }

    fn make_cancel_rejected(client_order_id: ClientOrderId) -> OrderEventAny {
        OrderEventAny::CancelRejected(
            OrderCancelRejectedSpec::builder()
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("TEST-001"))
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .client_order_id(client_order_id)
                .reason("Test rejection".into())
                .venue_order_id(VenueOrderId::from(client_order_id.as_str()))
                .account_id(AccountId::from("ACC-001"))
                .build(),
        )
    }

    fn make_expired(client_order_id: ClientOrderId) -> OrderEventAny {
        OrderEventAny::Expired(
            OrderExpiredSpec::builder()
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("TEST-001"))
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .client_order_id(client_order_id)
                .account_id(AccountId::from("ACC-001"))
                .event_id(UUID4::default())
                .build(),
        )
    }

    fn make_accepted(client_order_id: ClientOrderId) -> OrderEventAny {
        OrderEventAny::Accepted(
            OrderAcceptedSpec::builder()
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("TEST-001"))
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .client_order_id(client_order_id)
                .venue_order_id(VenueOrderId::test_default())
                .account_id(AccountId::from("ACC-001"))
                .event_id(UUID4::default())
                .build(),
        )
    }

    fn make_accepted_market_order(client_order_id: &str) -> OrderAny {
        let mut order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("TEST-001"),
            InstrumentId::from("BTCUSDT.BINANCE"),
            ClientOrderId::from(client_order_id),
            OrderSide::Buy,
            Quantity::from(100_000),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));
        let account_id = AccountId::from("ACC-001");
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                // Derived per order: a venue order ID has a single owning client order, so
                // batch tests holding two accepted orders cannot share the default.
                VenueOrderId::from(client_order_id),
            ))
            .unwrap();
        order
    }

    fn make_accepted_limit_order(client_order_id: &str) -> OrderAny {
        let mut order = OrderAny::Limit(LimitOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("TEST-001"),
            InstrumentId::from("BTCUSDT.BINANCE"),
            ClientOrderId::from(client_order_id),
            OrderSide::Buy,
            Quantity::from("1.0"),
            Price::from("50000.0"),
            TimeInForce::Gtc,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ));
        let account_id = AccountId::from("ACC-001");
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                // Derived per order, as above.
                VenueOrderId::from(client_order_id),
            ))
            .unwrap();
        order
    }

    fn make_submitted_gtd_limit_order(client_order_id: &str, expire_time: UnixNanos) -> OrderAny {
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from(client_order_id))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("50000.0"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(expire_time)
            .build();
        let account_id = AccountId::from("ACC-001");
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        order
    }

    fn make_accepted_gtd_limit_order(client_order_id: &str, expire_time: UnixNanos) -> OrderAny {
        let mut order = make_submitted_gtd_limit_order(client_order_id, expire_time);
        let account_id = AccountId::from("ACC-001");
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                VenueOrderId::from(client_order_id),
            ))
            .unwrap();
        order
    }

    fn make_initialized_market_order(client_order_id: &str) -> OrderAny {
        OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("TEST-001"),
            InstrumentId::from("BTCUSDT.BINANCE"),
            ClientOrderId::from(client_order_id),
            OrderSide::Buy,
            Quantity::from(100_000),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ))
    }

    fn make_initialized_trailing_stop_order(
        order_type: OrderType,
        client_order_id: &str,
    ) -> OrderAny {
        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from(client_order_id))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(100_000))
            .trigger_price(Price::from("49000.0"))
            .trailing_offset(Decimal::from(100))
            .trailing_offset_type(TrailingOffsetType::Price);

        if order_type == OrderType::TrailingStopLimit {
            builder
                .price(Price::from("48900.0"))
                .limit_offset(Decimal::from(100));
        }

        builder.build()
    }

    fn make_initialized_algorithm_order(client_order_id: &str) -> OrderAny {
        OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("TEST-001"),
            InstrumentId::from("BTCUSDT.BINANCE"),
            ClientOrderId::from(client_order_id),
            OrderSide::Buy,
            Quantity::from(100_000),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
            false,
            false,
            None,
            None,
            None,
            None,
            Some(ExecAlgorithmId::from("TWAP")),
            None,
            Some(ClientOrderId::from(client_order_id)),
            None,
        ))
    }

    fn make_algorithm_order(
        client_order_id: &str,
        strategy_id: &str,
        exec_algorithm_id: Option<&str>,
        status: OrderStatus,
    ) -> OrderAny {
        let client_order_id = ClientOrderId::from(client_order_id);
        let mut builder = OrderTestBuilder::new(OrderType::StopLimit);
        builder
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from(strategy_id))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("50000.0"))
            .trigger_price(Price::from("49000.0"));

        if let Some(exec_algorithm_id) = exec_algorithm_id {
            builder
                .exec_algorithm_id(ExecAlgorithmId::from(exec_algorithm_id))
                .exec_spawn_id(ClientOrderId::from("O-1"));
        }

        let mut order = builder.build();
        if status == OrderStatus::Initialized {
            return order;
        }

        let account_id = AccountId::from("ACC-001");
        let venue_order_id = VenueOrderId::from(client_order_id.as_str());
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        if status == OrderStatus::Submitted {
            return order;
        }

        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                venue_order_id,
            ))
            .unwrap();

        let trader_id = order.trader_id();
        let strategy_id = order.strategy_id();
        let instrument_id = order.instrument_id();

        let event = match status {
            OrderStatus::Accepted => return order,
            OrderStatus::Triggered => OrderEventAny::Triggered(
                OrderTriggeredSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(client_order_id)
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .build(),
            ),
            OrderStatus::PendingUpdate => OrderEventAny::PendingUpdate(
                OrderPendingUpdateSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(client_order_id)
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .build(),
            ),
            OrderStatus::PendingCancel => OrderEventAny::PendingCancel(
                OrderPendingCancelSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(client_order_id)
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .build(),
            ),
            OrderStatus::PartiallyFilled => OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(client_order_id)
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .order_side(OrderSide::Buy)
                    .order_type(OrderType::StopLimit)
                    .last_qty(Quantity::from("0.4"))
                    .last_px(Price::from("50000.0"))
                    .build(),
            ),
            OrderStatus::Canceled => make_canceled(client_order_id),
            _ => panic!("Unsupported order status {status}"),
        };

        order.apply(event).unwrap();
        assert_eq!(order.status(), status);
        order
    }

    fn save_exec_commands() -> TypedIntoMessageSavingHandler<TradingCommand> {
        let (handler, messages) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            handler,
        );
        messages
    }

    fn canceled_order_ids(commands: &[TradingCommand]) -> Vec<String> {
        commands
            .iter()
            .map(|command| match command {
                TradingCommand::CancelOrder(command) => command.client_order_id.to_string(),
                _ => panic!("Expected CancelOrder, was {command:?}"),
            })
            .collect()
    }

    fn add_order_to_cache(strategy: &TestStrategy, order: &OrderAny) {
        let cache_rc = strategy.core.cache_rc();
        let mut cache = cache_rc.borrow_mut();
        cache.add_order(order.clone(), None, None, true).unwrap();
    }

    fn make_submit_command(order: &OrderAny) -> SubmitOrder {
        SubmitOrder::new(
            order.trader_id(),
            None,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            order.exec_algorithm_id(),
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None, // correlation_id
            None, // causation_id
        )
    }

    fn add_order_to_cache_and_own_book(strategy: &TestStrategy, order: &OrderAny) {
        let cache_rc = strategy.core.cache_rc();
        let mut cache = cache_rc.borrow_mut();
        cache.add_order(order.clone(), None, None, true).unwrap();
        cache
            .add_own_order_book(OwnOrderBook::new(order.instrument_id()))
            .unwrap();
        cache.update_own_order_book(order);
    }

    fn make_position_opened() -> PositionEvent {
        PositionEvent::PositionOpened(PositionOpened {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("TEST-001"),
            instrument_id: InstrumentId::from("BTCUSDT.BINANCE"),
            position_id: PositionId::test_default(),
            account_id: AccountId::from("ACC-001"),
            opening_order_id: ClientOrderId::from("O-001"),
            entry: OrderSide::Buy,
            side: PositionSide::Long,
            signed_qty: 1.into(),
            quantity: Quantity::default(),
            last_qty: Quantity::default(),
            last_px: Price::default(),
            currency: Currency::from("USD"),
            avg_px_open: 0.into(),
            realized_pnl: None,
            event_id: UUID4::default(),
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        })
    }

    fn make_position_changed() -> PositionEvent {
        let currency = Currency::from("USD");
        PositionEvent::PositionChanged(PositionChanged {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("TEST-001"),
            instrument_id: InstrumentId::from("BTCUSDT.BINANCE"),
            position_id: PositionId::test_default(),
            account_id: AccountId::from("ACC-001"),
            opening_order_id: ClientOrderId::from("O-001"),
            entry: OrderSide::Buy,
            side: PositionSide::Long,
            signed_qty: 2.into(),
            quantity: Quantity::default(),
            peak_quantity: Quantity::default(),
            last_qty: Quantity::default(),
            last_px: Price::default(),
            currency,
            avg_px_open: 0.into(),
            avg_px_close: None,
            realized_return: 0.0,
            realized_pnl: None,
            unrealized_pnl: Money::zero(currency),
            event_id: UUID4::default(),
            ts_opened: UnixNanos::default(),
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        })
    }

    fn make_position_closed() -> PositionEvent {
        let currency = Currency::from("USD");
        PositionEvent::PositionClosed(PositionClosed {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("TEST-001"),
            instrument_id: InstrumentId::from("BTCUSDT.BINANCE"),
            position_id: PositionId::test_default(),
            account_id: AccountId::from("ACC-001"),
            opening_order_id: ClientOrderId::from("O-001"),
            closing_order_id: Some(ClientOrderId::from("O-002")),
            entry: OrderSide::Buy,
            side: PositionSide::Flat,
            signed_qty: 0.into(),
            quantity: Quantity::default(),
            peak_quantity: Quantity::default(),
            last_qty: Quantity::default(),
            last_px: Price::default(),
            currency,
            avg_px_open: 0.into(),
            avg_px_close: None,
            realized_return: 0.0,
            realized_pnl: None,
            unrealized_pnl: Money::zero(currency),
            duration: DurationNanos::default(),
            event_id: UUID4::default(),
            ts_opened: UnixNanos::default(),
            ts_closed: None,
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        })
    }

    fn make_position_adjusted() -> PositionEvent {
        PositionEvent::PositionAdjusted(PositionAdjusted {
            trader_id: TraderId::from("TRADER-001"),
            strategy_id: StrategyId::from("TEST-001"),
            instrument_id: InstrumentId::from("BTCUSDT.BINANCE"),
            position_id: PositionId::test_default(),
            account_id: AccountId::from("ACC-001"),
            adjustment_type: PositionAdjustmentType::Funding,
            quantity_change: None,
            pnl_change: None,
            reason: None,
            event_id: UUID4::default(),
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        })
    }

    #[rstest]
    fn test_strategy_creation() {
        let strategy = create_test_strategy();
        assert_eq!(strategy.strategy_id(), Some(StrategyId::from("TEST-001")));
        assert!(!strategy.on_order_rejected_called);
        assert!(!strategy.on_position_opened_called);
    }

    #[rstest]
    fn test_strategy_registration() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        assert!(strategy.is_registered());
        let _ = strategy.order().generate_client_order_id();
        let _ = strategy.portfolio().is_initialized();
    }

    #[rstest]
    fn test_set_external_order_instrument_ids_replaces_claims_atomically() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let cache = strategy.core.cache_rc();
        let strategy_id = StrategyId::from("TEST-001");
        let other_strategy_id = StrategyId::from("OTHER-001");
        let audusd = InstrumentId::from("AUDUSD.SIM");
        let eurusd = InstrumentId::from("EURUSD.SIM");
        let gbpusd = InstrumentId::from("GBPUSD.SIM");

        strategy
            .set_external_order_instrument_ids(vec![audusd, eurusd])
            .unwrap();
        cache
            .borrow_mut()
            .set_external_order_claims(other_strategy_id, &[gbpusd])
            .unwrap();

        let result = strategy.set_external_order_instrument_ids(vec![eurusd, gbpusd]);

        assert_eq!(
            result.unwrap_err().to_string(),
            "External order claim for GBPUSD.SIM already exists for OTHER-001"
        );
        assert_eq!(
            cache.borrow().external_order_claim(&audusd),
            Some(strategy_id)
        );
        assert_eq!(
            cache.borrow().external_order_claim(&eurusd),
            Some(strategy_id)
        );
        assert_eq!(
            cache.borrow().external_order_claim(&gbpusd),
            Some(other_strategy_id)
        );
        assert_eq!(
            strategy.core.config.external_order_instrument_ids,
            Some(vec![audusd, eurusd])
        );

        strategy
            .set_external_order_instrument_ids(vec![eurusd])
            .unwrap();

        assert_eq!(cache.borrow().external_order_claim(&audusd), None);
        assert_eq!(
            cache.borrow().external_order_claim(&eurusd),
            Some(strategy_id)
        );
        assert_eq!(
            cache.borrow().external_order_claim(&gbpusd),
            Some(other_strategy_id)
        );
        assert_eq!(
            strategy.core.config.external_order_instrument_ids,
            Some(vec![eurusd])
        );
    }

    #[rstest]
    fn test_set_external_order_instrument_ids_rejects_unregistered_strategy() {
        let mut strategy = create_test_strategy();

        let error = strategy
            .set_external_order_instrument_ids(vec![InstrumentId::from("AUDUSD.SIM")])
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Strategy TEST-001 is not registered with a trader"
        );
        assert!(strategy.core.config.external_order_instrument_ids.is_none());
    }

    #[rstest]
    fn test_strategy_native_methods_are_available_on_strategy_type() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        drop(strategy.order_factory());

        assert!(Rc::ptr_eq(
            &strategy.order_factory_rc(),
            strategy.core.order_factory.as_ref().unwrap()
        ));
        assert!(Rc::ptr_eq(
            &strategy.portfolio_rc(),
            strategy.core.portfolio.as_ref().unwrap()
        ));
    }

    #[rstest]
    #[case(false, false, false, Some(log::Level::Warn))]
    #[case(false, false, true, Some(log::Level::Warn))]
    #[case(false, true, false, Some(log::Level::Warn))]
    #[case(false, true, true, Some(log::Level::Warn))]
    #[case(true, false, false, None)]
    #[case(true, false, true, Some(log::Level::Info))]
    #[case(true, true, false, Some(log::Level::Warn))]
    #[case(true, true, true, Some(log::Level::Warn))]
    fn test_handle_order_event_logs_and_dispatches_rejection(
        #[case] due_post_only: bool,
        #[case] log_rejected_due_post_only_as_warning: bool,
        #[case] log_events: bool,
        #[case] expected_level: Option<log::Level>,
    ) {
        static LOG_CAPTURE: OrderEventLogCapture = OrderEventLogCapture(Mutex::new(Vec::new()));

        let mut strategy = create_test_strategy();
        strategy.core.config.log_rejected_due_post_only_as_warning =
            log_rejected_due_post_only_as_warning;
        strategy.core.actor.config.log_events = log_events;
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        let event = OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .strategy_id(StrategyId::from("TEST-001"))
                .client_order_id(ClientOrderId::from("O-001"))
                .due_post_only(due_post_only)
                .build(),
        );

        log::set_logger(&LOG_CAPTURE).unwrap();
        log::set_max_level(log::LevelFilter::Info);
        let expected_records: Vec<_> = expected_level
            .map(|level| (level, format!("TEST-001 {RECV}{EVT} {event}")))
            .into_iter()
            .collect();

        strategy.handle_order_event(event);

        assert_eq!(*LOG_CAPTURE.0.lock().unwrap(), expected_records);
        assert!(strategy.on_order_rejected_called);
        assert!(strategy.on_order_event_called);
    }

    struct OrderEventLogCapture(Mutex<Vec<(log::Level, String)>>);

    impl log::Log for OrderEventLogCapture {
        fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
            metadata.target() == "nautilus_trading::strategy"
        }

        fn log(&self, record: &log::Record<'_>) {
            if self.enabled(record.metadata()) {
                self.0
                    .lock()
                    .unwrap()
                    .push((record.level(), record.args().to_string()));
            }
        }

        fn flush(&self) {}
    }

    #[rstest]
    fn test_dispatch_manager_actions_routes_every_action() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let strategy_id = StrategyId::from("TEST-001");
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let initialized_order = make_initialized_market_order("O-MANAGER-INIT");
        let emulator_order = OrderTestBuilder::new(OrderType::StopMarket)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-MANAGER-EMULATOR"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("51000.0"))
            .quantity(Quantity::from(100_000))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let risk_order = make_initialized_market_order("O-MANAGER-RISK");
        let algorithm_order = make_initialized_algorithm_order("O-MANAGER-ALGORITHM");
        let cancel_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-MANAGER-CANCEL"))
            .side(OrderSide::Buy)
            .price(Price::from("50000.0"))
            .quantity(Quantity::from(100_000))
            .submit(true)
            .build();
        let missing_cancel_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-MANAGER-MISSING-CANCEL"))
            .side(OrderSide::Buy)
            .price(Price::from("50000.0"))
            .quantity(Quantity::from(100_000))
            .submit(true)
            .build();
        let modify_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-MANAGER-MODIFY"))
            .side(OrderSide::Buy)
            .price(Price::from("50000.0"))
            .quantity(Quantity::from(100_000))
            .submit(true)
            .build();
        add_order_to_cache(&strategy, &cancel_order);
        add_order_to_cache(&strategy, &modify_order);

        let (order_handler, order_events) =
            get_typed_message_saving_handler(Some(Ustr::from("manager-action-order-events")));
        let order_topic = format!("events.order.{strategy_id}");
        msgbus::subscribe_order_events(order_topic.clone().into(), order_handler.clone(), None);
        let (emulator_handler, emulator_messages): (
            _,
            TypedIntoMessageSavingHandler<TradingCommand>,
        ) = get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );
        let (algorithm_handler, algorithm_messages) =
            get_any_saving_handler::<TradingCommand>(Some(Ustr::from("TWAP.execute")));
        msgbus::register_any("TWAP.execute".into(), algorithm_handler);

        strategy.dispatch_manager_actions(
            vec![
                OrderManagerAction::CancelLocal(missing_cancel_order),
                OrderManagerAction::PublishInitialized(OrderEventAny::Initialized(
                    initialized_order.init_event().clone(),
                )),
                OrderManagerAction::SubmitToEmulator(make_submit_command(&emulator_order)),
                OrderManagerAction::SubmitToRisk(make_submit_command(&risk_order)),
                OrderManagerAction::SubmitToAlgorithm {
                    command: make_submit_command(&algorithm_order),
                    exec_algorithm_id: ExecAlgorithmId::from("TWAP"),
                },
                OrderManagerAction::CancelLocal(cancel_order.clone()),
                OrderManagerAction::ModifyLocalQuantity {
                    order: modify_order.clone(),
                    quantity: Quantity::from(50_000),
                },
                OrderManagerAction::ModifyLocalQuantity {
                    order: modify_order.clone(),
                    quantity: Quantity::from(100_000),
                },
            ],
            None,
        );
        msgbus::unsubscribe_order_events(order_topic.into(), &order_handler);

        let order_events = order_events.get_messages();
        assert_eq!(order_events.len(), 4);
        assert!(matches!(
            &order_events[0],
            OrderEventAny::Initialized(event)
                if event.client_order_id == initialized_order.client_order_id()
        ));
        assert!(matches!(
            &order_events[1],
            OrderEventAny::PendingCancel(event)
                if event.client_order_id == cancel_order.client_order_id()
        ));
        assert!(matches!(
            &order_events[2],
            OrderEventAny::PendingUpdate(event)
                if event.client_order_id == modify_order.client_order_id()
        ));
        assert!(matches!(
            &order_events[3],
            OrderEventAny::PendingUpdate(event)
                if event.client_order_id == modify_order.client_order_id()
        ));

        let pending_ids: Vec<_> = order_events
            .iter()
            .filter_map(|event| match event {
                OrderEventAny::PendingUpdate(event) => event.causation_id,
                _ => None,
            })
            .collect();

        let dispatched_ids: Vec<_> = risk_messages
            .get_messages()
            .iter()
            .filter_map(|command| match command {
                TradingCommand::ModifyOrder(command) => Some(command.command_id),
                _ => None,
            })
            .collect();

        assert_eq!(pending_ids, dispatched_ids);
        assert!(matches!(
            emulator_messages.get_messages().as_slice(),
            [TradingCommand::SubmitOrder(command)]
                if command.client_order_id == emulator_order.client_order_id()
        ));
        assert!(matches!(
            risk_messages.get_messages().as_slice(),
            [
                TradingCommand::SubmitOrder(submit),
                TradingCommand::ModifyOrder(first_modify),
                TradingCommand::ModifyOrder(second_modify),
            ]

                if submit.client_order_id == risk_order.client_order_id()
                    && first_modify.client_order_id == modify_order.client_order_id()
                    && first_modify.quantity == Some(Quantity::from(50_000))
                    && second_modify.client_order_id == modify_order.client_order_id()
                    && second_modify.quantity == Some(Quantity::from(100_000))
        ));
        assert!(matches!(
            algorithm_messages.get_messages().as_slice(),
            [TradingCommand::SubmitOrder(command)]
                if command.client_order_id == algorithm_order.client_order_id()
        ));
        assert!(matches!(
            exec_messages.get_messages().as_slice(),
            [TradingCommand::CancelOrder(command)]
                if command.client_order_id == cancel_order.client_order_id()
        ));
    }

    #[rstest]
    #[case::disabled(false)]
    #[case::enabled(true)]
    fn test_contingent_manager_dispatch_precedes_user_handlers_and_is_idempotent(
        #[case] manage_contingent_orders: bool,
    ) {
        let mut strategy = TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_contingent_orders,
            ..Default::default()
        });
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let timeline = strategy.order_event_timeline.clone();
        let endpoint_timeline = timeline.clone();
        let exec_handler = TypedIntoHandler::from(move |command: TradingCommand| {
            assert!(matches!(command, TradingCommand::CancelOrder(_)));
            endpoint_timeline.borrow_mut().push("endpoint");
        });
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let parent_id = ClientOrderId::from("O-CONTINGENT-PARENT");
        let sibling_id = ClientOrderId::from("O-CONTINGENT-SIBLING");
        let parent = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(instrument_id)
            .client_order_id(parent_id)
            .side(OrderSide::Buy)
            .price(Price::from("50000.0"))
            .quantity(Quantity::from(100_000))
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![parent_id, sibling_id])
            .submit(true)
            .build();
        let sibling = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(instrument_id)
            .client_order_id(sibling_id)
            .side(OrderSide::Sell)
            .price(Price::from("51000.0"))
            .quantity(Quantity::from(100_000))
            .submit(true)
            .build();
        add_order_to_cache(&strategy, &parent);
        add_order_to_cache(&strategy, &sibling);
        let event = OrderEventAny::Filled(
            OrderFilledSpec::builder()
                .trader_id(parent.trader_id())
                .strategy_id(parent.strategy_id())
                .instrument_id(parent.instrument_id())
                .client_order_id(parent.client_order_id())
                .venue_order_id(VenueOrderId::from("V-CONTINGENT-PARENT"))
                .account_id(AccountId::from("ACCOUNT-001"))
                .trade_id(TradeId::from("T-CONTINGENT-PARENT"))
                .order_side(parent.order_side())
                .order_type(parent.order_type())
                .last_qty(parent.quantity())
                .last_px(Price::from("50000.0"))
                .liquidity_side(LiquiditySide::Taker)
                .build(),
        );
        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&event)
            .unwrap();

        strategy.handle_order_event(event.clone());
        strategy.handle_order_event(event);

        let timeline = timeline.borrow();
        let sibling_status = strategy
            .core
            .cache_ref()
            .order(&sibling_id)
            .unwrap()
            .status();

        if manage_contingent_orders {
            assert_eq!(
                timeline.as_slice(),
                ["endpoint", "specific", "aggregate", "specific", "aggregate"]
            );
            assert_eq!(sibling_status, OrderStatus::PendingCancel);
        } else {
            assert_eq!(
                timeline.as_slice(),
                ["specific", "aggregate", "specific", "aggregate"]
            );
            assert_eq!(sibling_status, OrderStatus::Submitted);
        }
    }

    #[rstest]
    fn test_queued_amendment_leaves_contingencies_to_later_closing_update() {
        let mut strategy = TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_contingent_orders: true,
            ..Default::default()
        });

        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(trader_id, clock, cache.clone(), portfolio)
            .unwrap();
        let timeline = strategy.order_event_timeline.clone();
        let endpoint_timeline = timeline.clone();

        let exec_handler = TypedIntoHandler::from(move |command: TradingCommand| {
            assert!(matches!(command, TradingCommand::CancelOrder(_)));
            endpoint_timeline.borrow_mut().push("endpoint");
        });

        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );
        let strategy_id = strategy.strategy_id().unwrap();
        let (_, _queued_delivery) = run_with_queued_order_events(strategy);
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let account_id = AccountId::from("ACCOUNT-001");
        let parent_id = ClientOrderId::from("O-CONTINGENT-PARENT");
        let sibling_id = ClientOrderId::from("O-CONTINGENT-SIBLING");
        let parent = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(parent_id)
            .side(OrderSide::Buy)
            .price(Price::from("50000.0"))
            .quantity(Quantity::from(100_000))
            .contingency_type(ContingencyType::Ouo)
            .linked_order_ids(vec![parent_id, sibling_id])
            .submit(true)
            .build();
        let sibling = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(sibling_id)
            .side(OrderSide::Sell)
            .price(Price::from("51000.0"))
            .quantity(Quantity::from(100_000))
            .submit(true)
            .build();

        for (order, venue_order_id, filled_qty) in [
            (&sibling, VenueOrderId::from("V-SIBLING"), 50_000),
            (&parent, VenueOrderId::from("V-PARENT"), 40_000),
        ] {
            let accepted = TestOrderEventStubs::accepted(order, account_id, venue_order_id);
            let filled = OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(order.client_order_id())
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .trade_id(TradeId::from(venue_order_id.as_str()))
                    .order_side(order.order_side())
                    .order_type(order.order_type())
                    .last_qty(Quantity::from(filled_qty))
                    .last_px(order.price().unwrap())
                    .liquidity_side(LiquiditySide::Maker)
                    .build(),
            );
            let mut cache = cache.borrow_mut();
            cache.add_order(order.clone(), None, None, true).unwrap();
            cache.update_order(&accepted).unwrap();
            cache.update_order(&filled).unwrap();
        }

        // The cache holds the amendment and the closing reconciliation update before delivery
        for (quantity, reconciliation) in [(80_000, false), (40_000, true)] {
            let updated = OrderEventAny::Updated(
                OrderUpdatedSpec::builder()
                    .trader_id(trader_id)
                    .strategy_id(strategy_id)
                    .instrument_id(instrument_id)
                    .client_order_id(parent_id)
                    .quantity(Quantity::from(quantity))
                    .event_id(UUID4::new())
                    .venue_order_id(VenueOrderId::from("V-PARENT"))
                    .account_id(account_id)
                    .reconciliation(reconciliation)
                    .build(),
            );
            cache.borrow_mut().update_order(&updated).unwrap();
            let topic = msgbus::switchboard::get_event_order_topic(strategy_id);
            msgbus::publish_order_event(topic, &updated);
        }

        let pending = drain_callbacks(8);

        let cache = cache.borrow();
        assert_eq!(pending, Ok(false));
        assert_eq!(
            cache.order(&parent_id).unwrap().status(),
            OrderStatus::Filled
        );
        assert_eq!(
            cache.order(&sibling_id).unwrap().status(),
            OrderStatus::PendingCancel
        );
        // The sibling's pending cancel is the last delivery
        assert_eq!(
            timeline.borrow().as_slice(),
            ["aggregate", "endpoint", "aggregate", "aggregate"]
        );
    }

    #[rstest]
    fn test_handle_order_fill_voided_dispatches_to_specific_handler() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        strategy.handle_order_event(make_fill_voided(ClientOrderId::from("O-001"), false));

        assert!(strategy.on_order_fill_voided_called);
        assert!(strategy.on_order_event_called);
    }

    #[rstest]
    #[case::opened(make_position_opened())]
    #[case::changed(make_position_changed())]
    #[case::closed(make_position_closed())]
    fn test_handle_position_event_dispatches_to_handler(#[case] event: PositionEvent) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        let expected_opened = matches!(event, PositionEvent::PositionOpened(_));
        let expected_changed = matches!(event, PositionEvent::PositionChanged(_));
        let expected_closed = matches!(event, PositionEvent::PositionClosed(_));

        strategy.handle_position_event(event);

        assert_eq!(strategy.on_position_opened_called, expected_opened);
        assert_eq!(strategy.on_position_changed_called, expected_changed);
        assert_eq!(strategy.on_position_closed_called, expected_closed);
        assert!(strategy.on_position_event_called);
    }

    #[rstest]
    fn test_handle_position_event_skips_dispatch_when_stopped() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        stop_strategy(&mut strategy);
        assert_eq!(strategy.state(), ComponentState::Stopped);

        strategy.handle_position_event(make_position_opened());

        assert!(!strategy.on_position_event_called);
        assert!(!strategy.on_position_opened_called);
    }

    #[rstest]
    fn test_handle_position_event_skips_dispatch_for_adjusted() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        strategy.handle_position_event(make_position_adjusted());

        assert!(!strategy.on_position_event_called);
        assert!(!strategy.on_position_opened_called);
        assert!(!strategy.on_position_changed_called);
        assert!(!strategy.on_position_closed_called);
    }

    #[rstest]
    fn test_strategy_default_handlers_do_not_panic() {
        let mut strategy = create_test_strategy();

        strategy.on_order_initialized(OrderInitialized::default());
        strategy.on_order_event(OrderEventAny::Accepted(OrderAccepted::default()));
        strategy.on_order_denied(OrderDenied::default());
        strategy.on_order_emulated(OrderEmulated::default());
        strategy.on_order_released(OrderReleased::default());
        strategy.on_order_submitted(OrderSubmitted::default());
        strategy.on_order_rejected(OrderRejected::default());
        strategy.on_order_canceled(&OrderCanceled::default());
        strategy.on_order_expired(OrderExpired::default());
        strategy.on_order_triggered(OrderTriggered::default());
        strategy.on_order_pending_update(OrderPendingUpdate::default());
        strategy.on_order_pending_cancel(OrderPendingCancel::default());
        strategy.on_order_modify_rejected(OrderModifyRejected::default());
        strategy.on_order_cancel_rejected(OrderCancelRejected::default());
        strategy.on_order_updated(OrderUpdated::default());
        strategy.on_order_filled(&OrderFilledSpec::builder().build());
        strategy.on_order_fill_voided(&OrderFillVoidedSpec::builder().build());
        strategy.on_position_event(make_position_opened());
    }

    #[rstest]
    #[case::submitted(OrderStatus::Submitted, false)]
    #[case::accepted(OrderStatus::Accepted, false)]
    #[case::accepted_exiting(OrderStatus::Accepted, true)]
    #[case::canceled(OrderStatus::Canceled, false)]
    fn test_submit_order_rejects_retained_initialized_order_with_non_local_cached_order(
        #[case] status: OrderStatus,
        #[case] exiting: bool,
    ) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let order = make_initialized_market_order("O-RETAINED-ACCEPTED");
        let client_order_id = order.client_order_id();
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let topic = format!("events.order.{}", order.strategy_id());
        let (event_handler, event_messages): (_, TypedMessageSavingHandler<OrderEventAny>) =
            get_typed_message_saving_handler(Some(Ustr::from("events.order.retained")));
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);

        strategy
            .submit_order(order.clone(), None, None, None)
            .unwrap();
        let cache_rc = strategy.core.cache_rc();
        let submitted = TestOrderEventStubs::submitted(&order, AccountId::from("ACC-001"));
        cache_rc.borrow_mut().update_order(&submitted).unwrap();
        if status != OrderStatus::Submitted {
            cache_rc
                .borrow_mut()
                .update_order(&make_accepted(client_order_id))
                .unwrap();
        }

        if status == OrderStatus::Canceled {
            cache_rc
                .borrow_mut()
                .update_order(&make_canceled(client_order_id))
                .unwrap();
        }

        let before = cache_rc.borrow().order(&client_order_id).unwrap().clone();
        let snapshot = serde_json::to_value(&before).unwrap();

        strategy.core.is_exiting = exiting;
        let result = strategy.submit_order(order.clone(), None, None, None);

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);
        let cache = cache_rc.borrow();
        let cached = cache.order(&client_order_id).unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Order denied: duplicate {client_order_id}")
        );
        assert_eq!(risk_messages.get_messages().len(), 1);
        assert_eq!(
            event_messages.get_messages(),
            vec![OrderEventAny::Initialized(order.init_event().clone())]
        );
        assert_eq!(cached.status(), status);
        assert_eq!(cached.events(), before.events());
        assert_eq!(serde_json::to_value(&*cached).unwrap(), snapshot);
    }

    #[rstest]
    #[case::initialized(OrderStatus::Initialized)]
    #[case::emulated(OrderStatus::Emulated)]
    #[case::released(OrderStatus::Released)]
    fn test_submit_order_replaces_active_local_cached_order(#[case] status: OrderStatus) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let client_order_id = ClientOrderId::from("O-LOCAL-REPLACE");
        let mut local = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .strategy_id(StrategyId::from("TEST-001"))
            .client_order_id(client_order_id)
            .side(OrderSide::Sell)
            .quantity(Quantity::from("1.25"))
            .trigger_price(Price::from("51000.0"))
            .emulation_trigger(TriggerType::BidAsk)
            .build();

        if status == OrderStatus::Emulated {
            let event = OrderEmulatedSpec::builder()
                .trader_id(local.trader_id())
                .strategy_id(local.strategy_id())
                .instrument_id(local.instrument_id())
                .client_order_id(client_order_id)
                .build();
            local.apply(OrderEventAny::Emulated(event)).unwrap();
        } else if status == OrderStatus::Released {
            let event = OrderReleasedSpec::builder()
                .trader_id(local.trader_id())
                .strategy_id(local.strategy_id())
                .instrument_id(local.instrument_id())
                .client_order_id(client_order_id)
                .released_price(Price::from("51001.0"))
                .build();
            local.apply(OrderEventAny::Released(event)).unwrap();
        }

        let cache_rc = strategy.core.cache_rc();
        cache_rc
            .borrow_mut()
            .add_order(local.clone(), None, None, false)
            .unwrap();
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(local.instrument_id())
            .strategy_id(local.strategy_id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from("2.50"))
            .build();
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        strategy
            .submit_order(order.clone(), None, None, None)
            .unwrap();

        let cache = cache_rc.borrow();
        let cached = cache.order(&client_order_id).unwrap();
        assert_eq!(local.status(), status);
        assert_eq!(cached.status(), OrderStatus::Initialized);
        assert_eq!(cached.events(), order.events());
        assert_eq!(
            serde_json::to_value(&*cached).unwrap(),
            serde_json::to_value(&order).unwrap()
        );
        let messages = risk_messages.get_messages();
        assert_eq!(messages.len(), 1);

        let TradingCommand::SubmitOrder(command) = &messages[0] else {
            panic!("Expected SubmitOrder");
        };

        assert_eq!(command.order_init, *order.init_event());
    }

    #[rstest]
    fn test_submit_order_publishes_order_initialized_after_cache_insert_before_send() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let order = make_initialized_market_order("O-20250208-INIT-001");
        let client_order_id = order.client_order_id();
        let cache_rc = strategy.core.cache_rc();
        let old_instrument_id = InstrumentId::from("ETHUSDT.KRAKEN");
        let old_order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(old_instrument_id)
            .client_order_id(client_order_id)
            .strategy_id(order.strategy_id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(1))
            .build();
        cache_rc
            .borrow_mut()
            .add_order(old_order, None, None, false)
            .unwrap();
        let new_instrument_id = order.instrument_id();
        let timeline = Rc::new(RefCell::new(Vec::new()));
        let event_messages = Rc::new(RefCell::new(Vec::new()));

        let event_handler = {
            let event_messages = event_messages.clone();
            let timeline = timeline.clone();
            TypedHandler::from_with_id("events.order.initialized", move |event: &OrderEventAny| {
                assert!(cache_rc.borrow().order_exists(&client_order_id));
                assert!(
                    cache_rc
                        .borrow()
                        .orders(None, Some(&old_instrument_id), None, None, None)
                        .is_empty()
                );
                assert_eq!(
                    cache_rc
                        .borrow()
                        .orders(None, Some(&new_instrument_id), None, None, None)
                        .len(),
                    1,
                );
                assert!(matches!(event, OrderEventAny::Initialized(_)));
                event_messages.borrow_mut().push(event.clone());
                timeline.borrow_mut().push("init");
            })
        };
        let risk_handler = {
            let timeline = timeline.clone();
            TypedIntoHandler::from_with_id(
                "RiskEngine.queue_execute",
                move |command: TradingCommand| {
                    assert!(matches!(command, TradingCommand::SubmitOrder(_)));
                    timeline.borrow_mut().push("command");
                },
            )
        };
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let topic = format!("events.order.{}", order.strategy_id());
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);

        strategy
            .submit_order(order.clone(), None, None, None)
            .unwrap();

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        let event_messages = event_messages.borrow();
        assert_eq!(event_messages.len(), 1);
        assert_eq!(
            event_messages[0],
            OrderEventAny::Initialized(order.init_event().clone())
        );
        assert_eq!(timeline.borrow().as_slice(), &["init", "command"]);
    }

    #[rstest]
    #[case::single("single", "1.234570", "0.00000211 BTC", "0.000001", Some("1.234567"))]
    #[case::all("all", "1.234570", "0.00000211 BTC", "0.000001", Some("1.234567"))]
    #[case::single_dust("single", "0.000001", "0.00000011 BTC", "0.000001", None)]
    #[case::all_dust("all", "0.000001", "0.00000011 BTC", "0.000001", None)]
    #[case::retry("retry", "1.234570", "0.00000211 BTC", "0.000001", Some("1.234567"))]
    #[case::retry_dust("retry", "0.000001", "0.00000011 BTC", "0.000001", None)]
    #[case::single_increment("single", "1.00", "0.001 BTC", "0.50", Some("0.50"))]
    #[case::all_increment("all", "1.00", "0.001 BTC", "0.50", Some("0.50"))]
    #[case::retry_increment("retry", "1.00", "0.001 BTC", "0.50", Some("0.50"))]
    #[case::single_increment_dust("single", "0.50", "0.001 BTC", "0.50", None)]
    #[case::all_increment_dust("all", "0.50", "0.001 BTC", "0.50", None)]
    #[case::retry_increment_dust("retry", "0.50", "0.001 BTC", "0.50", None)]
    #[case::single_increment_same_precision("single", "1.00", "0.25 BTC", "0.50", Some("0.50"))]
    fn test_close_positions_retains_fee_dust(
        #[case] operation: &str,
        #[case] qty: &str,
        #[case] fee: &str,
        #[case] increment: &str,
        #[case] expected_qty: Option<&str>,
    ) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let mut pair = currency_pair_btcusdt();
        pair.size_increment = Quantity::from(increment);
        pair.size_precision = pair.size_increment.precision;
        let instrument = InstrumentAny::CurrencyPair(pair);
        let fill = OrderFilledSpec::builder()
            .strategy_id(strategy.core.strategy_id().unwrap())
            .instrument_id(instrument.id())
            .position_id(PositionId::from("P-CLOSE-DUST"))
            .last_qty(Quantity::from(qty))
            .last_px(Price::from("10000.00"))
            .commission(Money::from_str_exact(fee).unwrap())
            .build();
        let position = Position::new(&instrument, fill);
        let cache = strategy.core.cache_rc();
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );

        match operation {
            "all" => strategy
                .close_all_positions(instrument.id(), None, None, None, None, None, None, None)
                .unwrap(),
            "retry" => {
                strategy.core.is_exiting = true;

                let event = TimeEvent::new(
                    strategy.core.market_exit_timer_name,
                    UUID4::new(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                );
                strategy.check_market_exit(event);
            }
            _ => strategy
                .close_position(&position, None, None, None, None, None, None)
                .unwrap(),
        }

        assert_eq!(
            strategy.core.is_exiting,
            operation == "retry" && expected_qty.is_some()
        );
        let messages = messages.get_messages();

        if let Some(expected) = expected_qty {
            assert_eq!(messages.len(), 1);

            let TradingCommand::SubmitOrder(command) = &messages[0] else {
                panic!("expected close order")
            };

            let cache = cache.borrow();
            let order = cache.order(&command.client_order_id).unwrap();
            assert_eq!(order.quantity(), Quantity::from(expected));
            assert_eq!(order.order_side(), OrderSide::Sell);
            assert!(order.is_reduce_only());
            assert_eq!(command.position_id, Some(position.id));
        } else {
            assert!(messages.is_empty());
        }

        assert_eq!(
            cache.borrow().position(&position.id).unwrap().signed_qty,
            position.signed_qty
        );
    }

    #[rstest]
    fn test_market_exit_retry_sorts_and_deduplicates_instruments() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let cache = strategy.core.cache_rc();

        for index in (0..12).rev() {
            let mut pair = currency_pair_btcusdt();
            pair.id = InstrumentId::from(format!("BTCUSDT.VENUE{index:02}"));
            let instrument = InstrumentAny::CurrencyPair(pair);
            cache
                .borrow_mut()
                .add_instrument(instrument.clone())
                .unwrap();
            let fill = OrderFilledSpec::builder()
                .strategy_id(strategy.core.strategy_id().unwrap())
                .instrument_id(instrument.id())
                .client_order_id(ClientOrderId::from(format!("O-SORT-{index:02}")))
                .position_id(PositionId::from(format!("P-SORT-{:02}", 11 - index)))
                .last_qty(Quantity::from(1))
                .last_px(Price::from("10000.00"))
                .currency(instrument.quote_currency())
                .commission(Money::zero(instrument.quote_currency()))
                .build();
            let position = Position::new(&instrument, fill.clone());
            cache
                .borrow_mut()
                .add_position(&position, OmsType::Hedging)
                .unwrap();

            if index == 0 {
                let mut duplicate = fill;
                duplicate.position_id = Some(PositionId::from("Z-SORT-DUP"));
                duplicate.client_order_id = ClientOrderId::from("O-SORT-DUP");
                let position = Position::new(&instrument, duplicate);
                cache
                    .borrow_mut()
                    .add_position(&position, OmsType::Hedging)
                    .unwrap();
            }
        }

        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        strategy.core.is_exiting = true;

        let event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        strategy.check_market_exit(event);

        let commands: Vec<_> = messages
            .get_messages()
            .iter()
            .map(|message| {
                let TradingCommand::SubmitOrder(command) = message else {
                    panic!("expected close command")
                };

                (command.instrument_id, command.position_id.unwrap())
            })
            .collect();

        let mut expected = vec![
            (
                InstrumentId::from("BTCUSDT.VENUE00"),
                PositionId::from("P-SORT-11"),
            ),
            (
                InstrumentId::from("BTCUSDT.VENUE00"),
                PositionId::from("Z-SORT-DUP"),
            ),
        ];
        expected.extend((1..12).map(|index| {
            (
                InstrumentId::from(format!("BTCUSDT.VENUE{index:02}")),
                PositionId::from(format!("P-SORT-{:02}", 11 - index)),
            )
        }));

        assert_eq!(commands, expected);
    }

    #[rstest]
    fn test_submit_order_routes_emulated_order_to_order_emulator() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let (emulator_handler, emulator_messages): (
            _,
            TypedIntoMessageSavingHandler<TradingCommand>,
        ) = get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-20250208-EMULATED-001"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("51000.0"))
            .quantity(Quantity::from(100_000))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();

        strategy.submit_order(order, None, None, None).unwrap();

        let emulator_messages = emulator_messages.get_messages();
        assert_eq!(emulator_messages.len(), 1);
        assert!(matches!(
            emulator_messages.first(),
            Some(TradingCommand::SubmitOrder(command))
                if command.client_order_id == client_order_id
        ));
        assert!(risk_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_submit_order_errors_when_strategy_not_registered() {
        let mut strategy = create_test_strategy();
        let order = make_initialized_market_order("O-20250208-UNREGISTERED-001");

        let err = strategy
            .submit_order(order, None, None, None)
            .unwrap_err()
            .to_string();

        assert_eq!(err, "Strategy not registered: trader_id is not set");
    }

    #[rstest]
    fn test_submit_order_uses_stored_strategy_id_when_actor_id_diverges() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        // A hyphenless actor ID has no strategy ID form, so any re-parse of it panics
        strategy.core.actor.actor_id = ActorId::from("Strategy");
        let order = make_initialized_market_order("O-20250208-DIVERGED-001");

        strategy.submit_order(order, None, None, None).unwrap();

        let risk_messages = risk_messages.get_messages();
        assert_eq!(risk_messages.len(), 1);
        let Some(TradingCommand::SubmitOrder(command)) = risk_messages.first() else {
            panic!("Expected a SubmitOrder command, was {risk_messages:?}");
        };
        assert_eq!(command.strategy_id, StrategyId::from("TEST-001"));
        assert_eq!(
            command.client_order_id,
            ClientOrderId::from("O-20250208-DIVERGED-001")
        );
    }

    #[rstest]
    fn test_required_account_id_errors_when_missing_for_strategy_event() {
        let order = make_initialized_market_order("O-20250208-NO-ACCOUNT-001");

        let err = required_account_id(&order, "pending cancel")
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            "Cannot generate pending cancel event for O-20250208-NO-ACCOUNT-001: \
             account_id is not set"
        );
    }

    #[rstest]
    fn test_submit_order_rejects_non_initialized_without_events() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let order = make_accepted_market_order("O-20250208-ACCEPTED-001");
        let topic = format!("events.order.{}", order.strategy_id());
        let (event_handler, event_messages): (_, TypedMessageSavingHandler<OrderEventAny>) =
            get_typed_message_saving_handler(Some(Ustr::from("events.order.invalid")));

        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);
        let result = strategy.submit_order(order, None, None, None);

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("expected INITIALIZED")
        );
        assert!(event_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_submit_order_returns_error_when_cache_already_borrowed() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let order = make_initialized_market_order("O-20250208-BORROWED-001");
        let cache_rc = strategy.core.cache_rc();
        let _cache = cache_rc.borrow();

        let result = catch_unwind(AssertUnwindSafe(|| {
            strategy.submit_order(order, None, None, None)
        }));

        let err = result
            .expect("submit_order should not panic")
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            "Cannot submit order O-20250208-BORROWED-001: cache is currently borrowed"
        );
    }

    #[rstest]
    fn test_submit_order_list_routes_mixed_orders_to_order_emulator() {
        let mut strategy = create_test_strategy();
        let clock = register_strategy_with_clock(&mut strategy);
        let ts_init = UnixNanos::from(10);
        clock.borrow_mut().set_time(ts_init);

        let (emulator_handler, emulator_messages) =
            get_typed_into_message_saving_handler::<TradingCommand>(None);
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );
        let (risk_handler, risk_messages) =
            get_typed_into_message_saving_handler::<TradingCommand>(None);
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let mut entry = make_initialized_market_order("O-LIST-ENTRY");
        let order_list_id = OrderListId::from("OL-MIXED-EMULATION");
        entry.set_order_list_id(order_list_id);
        let stop = OrderTestBuilder::new(OrderType::StopMarket)
            .trader_id(entry.trader_id())
            .strategy_id(entry.strategy_id())
            .instrument_id(entry.instrument_id())
            .client_order_id(ClientOrderId::from("O-LIST-STOP"))
            .order_list_id(order_list_id)
            .side(OrderSide::Sell)
            .trigger_price(Price::from("49000.0"))
            .quantity(Quantity::from(100_000))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let orders = vec![entry, stop];
        let order_list = OrderList::from_orders(&orders, ts_init);
        let order_inits = orders
            .iter()
            .map(|order| order.init_event().clone())
            .collect();
        let position_id = PositionId::from("P-EMULATED-LIST");
        let client_id = ClientId::from("EXEC-EMULATED-LIST");
        let params = Params::new([("source".to_string(), serde_json::json!("test"))].into());

        strategy
            .submit_order_list(
                orders,
                Some(position_id),
                Some(client_id),
                Some(params.clone()),
            )
            .unwrap();

        let commands = emulator_messages.get_messages();

        let [TradingCommand::SubmitOrderList(command)] = commands.as_slice() else {
            panic!("Expected one emulator order list submission, was {commands:?}");
        };

        assert_eq!(
            command.order_list.client_order_ids,
            order_list.client_order_ids
        );
        assert_eq!(command.order_list.instrument_id, order_list.instrument_id);
        assert_eq!(command.order_list.strategy_id, order_list.strategy_id);
        assert_eq!(command.order_list.ts_init, order_list.ts_init);
        assert_eq!(
            *command,
            SubmitOrderList::new(
                TraderId::from("TRADER-001"),
                Some(client_id),
                StrategyId::from("TEST-001"),
                order_list,
                order_inits,
                None,
                Some(position_id),
                Some(params),
                command.command_id,
                ts_init,
                None,
                None,
            ),
        );
        assert!(risk_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_submit_order_list_publishes_order_initialized_after_cache_insert_before_send() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let order_list_id = OrderListId::from("OL-20250208-LIST-INIT");
        let mut orders = vec![
            make_initialized_market_order("O-20250208-LIST-INIT-001"),
            make_initialized_market_order("O-20250208-LIST-INIT-002"),
        ];

        for order in &mut orders {
            order.set_order_list_id(order_list_id);
        }

        let client_order_id1 = orders[0].client_order_id();
        let client_order_id2 = orders[1].client_order_id();
        let cache_rc = strategy.core.cache_rc();
        let timeline = Rc::new(RefCell::new(Vec::new()));
        let event_messages = Rc::new(RefCell::new(Vec::new()));

        let event_handler = {
            let event_messages = event_messages.clone();
            let timeline = timeline.clone();
            TypedHandler::from_with_id(
                "events.order.list_initialized",
                move |event: &OrderEventAny| {
                    match event {
                        OrderEventAny::Initialized(e) if e.client_order_id == client_order_id1 => {
                            let cache = cache_rc.borrow();
                            assert!(cache.order_exists(&client_order_id1));
                            assert!(cache.order_exists(&client_order_id2));
                            assert!(cache.order_list_exists(&order_list_id));
                            let order_list = cache.order_list(&order_list_id).unwrap();
                            assert_eq!(
                                order_list.client_order_ids.as_slice(),
                                &[client_order_id1, client_order_id2]
                            );
                            timeline.borrow_mut().push("init1");
                        }
                        OrderEventAny::Initialized(e) if e.client_order_id == client_order_id2 => {
                            assert!(cache_rc.borrow().order_exists(&client_order_id2));
                            timeline.borrow_mut().push("init2");
                        }
                        _ => panic!("unexpected order event {event:?}"),
                    }
                    event_messages.borrow_mut().push(event.clone());
                },
            )
        };
        let risk_handler = {
            let timeline = timeline.clone();
            TypedIntoHandler::from_with_id(
                "RiskEngine.queue_execute",
                move |command: TradingCommand| {
                    assert!(matches!(command, TradingCommand::SubmitOrderList(_)));
                    timeline.borrow_mut().push("command");
                },
            )
        };
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let topic = format!("events.order.{}", orders[0].strategy_id());
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);

        strategy
            .submit_order_list(orders.clone(), None, None, None)
            .unwrap();

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        let event_messages = event_messages.borrow();
        assert_eq!(event_messages.len(), 2);
        assert_eq!(
            event_messages[0],
            OrderEventAny::Initialized(orders[0].init_event().clone())
        );
        assert_eq!(
            event_messages[1],
            OrderEventAny::Initialized(orders[1].init_event().clone())
        );
        assert_eq!(timeline.borrow().as_slice(), &["init1", "init2", "command"]);
    }

    #[rstest]
    fn test_submission_persistence_failure_does_not_block_dispatch(
        #[values(false, true)] fail_position_index: bool,
        #[values(false, true)] list: bool,
    ) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let (database, control) = FailNthAddOrderDatabase::create();
        let cache_rc = strategy.core.cache_rc();
        cache_rc.borrow_mut().set_database(Box::new(database));

        let order_count = if list { 2 } else { 1 };
        if fail_position_index {
            control.set_fail_index_order_position_on(Some(order_count));
        } else {
            control.set_fail_add_order_on(Some(order_count));
        }

        let position_id = PositionId::from("P-LIST-RETRY");
        let client_id = ClientId::from("EXEC-LIST-RETRY");
        let order_list_id = OrderListId::from("OL-LIST-RETRY");
        let mut orders = vec![
            make_initialized_market_order("O-LIST-RETRY-001"),
            make_initialized_market_order("O-LIST-RETRY-002"),
        ];

        orders.truncate(order_count);
        if list {
            for order in &mut orders {
                order.set_order_list_id(order_list_id);
            }
        }

        let topic = format!("events.order.{}", orders[0].strategy_id());
        let (event_handler, event_messages): (_, TypedMessageSavingHandler<OrderEventAny>) =
            get_typed_message_saving_handler(Some(Ustr::from("events.order.list_retry")));
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("risk.list_retry")));
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        if list {
            strategy
                .submit_order_list(orders.clone(), Some(position_id), Some(client_id), None)
                .unwrap();
        } else {
            strategy
                .submit_order(orders[0].clone(), Some(position_id), Some(client_id), None)
                .unwrap();
        }

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        let cache = cache_rc.borrow();
        assert_eq!(control.calls(), (order_count, order_count));
        assert_eq!(
            cache.order_lists(None, None, None, None).len(),
            usize::from(list)
        );

        if list {
            assert_eq!(
                cache.order_list(&order_list_id).unwrap().client_order_ids,
                orders
                    .iter()
                    .map(Order::client_order_id)
                    .collect::<Vec<_>>()
            );
        }

        for order in &orders {
            let cached = cache.order(&order.client_order_id()).unwrap();
            assert_eq!(
                serde_json::to_value(&*cached).unwrap(),
                serde_json::to_value(order).unwrap()
            );
            assert_eq!(
                cache.position_id(&order.client_order_id()),
                Some(&position_id)
            );
            assert_eq!(cache.client_id(&order.client_order_id()), Some(&client_id));
        }

        assert_eq!(cache.orders_for_position(&position_id).len(), order_count);
        assert_eq!(
            event_messages.get_messages(),
            orders
                .iter()
                .map(|order| OrderEventAny::Initialized(order.init_event().clone()))
                .collect::<Vec<_>>()
        );
        let commands = risk_messages.get_messages();
        assert_eq!(commands.len(), 1);

        match (&commands[0], list) {
            (TradingCommand::SubmitOrderList(command), true) => {
                assert_eq!(command.order_list.id, order_list_id);
                assert_eq!(command.position_id, Some(position_id));
                assert_eq!(command.client_id, Some(client_id));
                assert_eq!(
                    command.order_inits,
                    orders
                        .iter()
                        .map(|order| order.init_event().clone())
                        .collect::<Vec<_>>()
                );
            }
            (TradingCommand::SubmitOrder(command), false) => {
                assert_eq!(command.position_id, Some(position_id));
                assert_eq!(command.client_id, Some(client_id));
                assert_eq!(command.order_init, orders[0].init_event().clone());
            }
            _ => panic!("unexpected submission command"),
        }
    }

    #[rstest]
    fn test_submit_order_list_returns_error_when_cache_already_borrowed() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let order_list_id = OrderListId::from("OL-20250208-BORROWED");
        let mut orders = vec![
            make_initialized_market_order("O-20250208-LIST-BORROWED-001"),
            make_initialized_market_order("O-20250208-LIST-BORROWED-002"),
        ];

        for order in &mut orders {
            order.set_order_list_id(order_list_id);
        }

        let cache_rc = strategy.core.cache_rc();
        let _cache = cache_rc.borrow();

        let result = catch_unwind(AssertUnwindSafe(|| {
            strategy.submit_order_list(orders, None, None, None)
        }));

        let err = result
            .expect("submit_order_list should not panic")
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            "Cannot submit order list OL-20250208-BORROWED: cache is currently borrowed"
        );
    }

    #[rstest]
    fn test_start_restores_order_id_count_when_strategy_overrides_on_start() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        let order = make_initialized_market_order("O-19700101-000000-001-001-3");
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();

        let mut strategy = StartOverrideStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("TEST-001")),
                order_id_tag: Some("001".to_string()),
                ..Default::default()
            }),
            open_statuses_on_start: Vec::new(),
        };

        strategy
            .core
            .register(TraderId::from("TRADER-001"), clock, cache, portfolio)
            .unwrap();
        strategy.initialize().unwrap();

        strategy.start().unwrap();

        let client_order_id = strategy.core.order_factory().generate_client_order_id();
        assert_eq!(
            client_order_id,
            ClientOrderId::from("O-19700101-000000-001-001-4")
        );
    }

    #[rstest]
    fn test_start_cancels_algorithm_orders_when_strategy_overrides_on_start() {
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        let order = make_algorithm_order("O-1", "TEST-001", Some("TWAP"), OrderStatus::Accepted);
        cache
            .borrow_mut()
            .add_order(order, None, None, false)
            .unwrap();
        cache.borrow_mut().build_index();
        let exec_messages = save_exec_commands();

        let mut strategy = StartOverrideStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("TEST-001")),
                order_id_tag: Some("001".to_string()),
                cancel_algo_orders_on_start: true,
                ..Default::default()
            }),
            open_statuses_on_start: Vec::new(),
        };

        strategy
            .core
            .register(TraderId::from("TRADER-001"), clock, cache, portfolio)
            .unwrap();
        strategy.initialize().unwrap();

        strategy.start().unwrap();

        assert_eq!(canceled_order_ids(&exec_messages.get_messages()), ["O-1"]);
        assert_eq!(
            strategy.open_statuses_on_start,
            [OrderStatus::PendingCancel]
        );
    }

    #[rstest]
    fn test_submit_order_list_create_list_branch_publishes_init_after_cache_insert() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let orders = vec![
            make_initialized_market_order("O-20250208-LIST-CREATE-001"),
            make_initialized_market_order("O-20250208-LIST-CREATE-002"),
        ];

        let client_order_id1 = orders[0].client_order_id();
        let client_order_id2 = orders[1].client_order_id();
        let cache_rc = strategy.core.cache_rc();
        let timeline = Rc::new(RefCell::new(Vec::new()));
        let event_messages = Rc::new(RefCell::new(Vec::new()));

        let event_handler = {
            let event_messages = event_messages.clone();
            let timeline = timeline.clone();
            TypedHandler::from_with_id(
                "events.order.list_create_initialized",
                move |event: &OrderEventAny| {
                    match event {
                        OrderEventAny::Initialized(e) if e.client_order_id == client_order_id1 => {
                            let cache = cache_rc.borrow();
                            let cached_order1 = cache.order(&client_order_id1).unwrap();
                            let cached_order2 = cache.order(&client_order_id2).unwrap();
                            let order_list_id = cached_order1.order_list_id().unwrap();
                            assert_eq!(cached_order2.order_list_id(), Some(order_list_id));
                            assert_eq!(e.order_list_id, Some(order_list_id));
                            assert!(cache.order_list_exists(&order_list_id));
                            let order_list = cache.order_list(&order_list_id).unwrap();
                            assert_eq!(
                                order_list.client_order_ids.as_slice(),
                                &[client_order_id1, client_order_id2]
                            );
                            timeline.borrow_mut().push("init1");
                        }
                        OrderEventAny::Initialized(e) if e.client_order_id == client_order_id2 => {
                            let cache = cache_rc.borrow();
                            let cached_order = cache.order(&client_order_id2).unwrap();
                            assert_eq!(e.order_list_id, cached_order.order_list_id());
                            timeline.borrow_mut().push("init2");
                        }
                        _ => panic!("unexpected order event {event:?}"),
                    }
                    event_messages.borrow_mut().push(event.clone());
                },
            )
        };
        let risk_handler = {
            let timeline = timeline.clone();
            TypedIntoHandler::from_with_id(
                "RiskEngine.queue_execute",
                move |command: TradingCommand| {
                    let TradingCommand::SubmitOrderList(command) = command else {
                        panic!("expected SubmitOrderList command");
                    };
                    assert!(
                        command
                            .order_inits
                            .iter()
                            .all(|init| init.order_list_id == Some(command.order_list.id))
                    );
                    timeline.borrow_mut().push("command");
                },
            )
        };
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let topic = format!("events.order.{}", orders[0].strategy_id());
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);

        strategy
            .submit_order_list(orders, None, None, None)
            .unwrap();

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        let cache = strategy.cache();
        let cached_order1 = cache.order(&client_order_id1).unwrap();
        let cached_order2 = cache.order(&client_order_id2).unwrap();
        let order_list_id = cached_order1.order_list_id().unwrap();
        assert_eq!(cached_order2.order_list_id(), Some(order_list_id));

        let event_messages = event_messages.borrow();
        assert_eq!(event_messages.len(), 2);
        let OrderEventAny::Initialized(init1) = &event_messages[0] else {
            panic!("expected first OrderInitialized event");
        };
        let OrderEventAny::Initialized(init2) = &event_messages[1] else {
            panic!("expected second OrderInitialized event");
        };
        assert_eq!(init1.order_list_id, Some(order_list_id));
        assert_eq!(init2.order_list_id, Some(order_list_id));
        assert_eq!(timeline.borrow().as_slice(), &["init1", "init2", "command"]);

        let order_list = cache.order_list(&order_list_id).unwrap();
        assert_eq!(
            order_list.client_order_ids.as_slice(),
            &[client_order_id1, client_order_id2]
        );
    }

    #[rstest]
    fn test_submit_order_list_routes_optional_params_to_risk() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let no_params_orders = vec![
            make_initialized_market_order("O-20250208-LIST-001"),
            make_initialized_market_order("O-20250208-LIST-002"),
        ];
        strategy
            .submit_order_list(no_params_orders, None, None, None)
            .unwrap();

        let params = Params::new(
            [(
                "routing_hint".to_string(),
                Value::String("prefer_batch".to_string()),
            )]
            .into(),
        );
        let param_orders = vec![
            make_initialized_market_order("O-20250208-LIST-003"),
            make_initialized_market_order("O-20250208-LIST-004"),
        ];
        strategy
            .submit_order_list(param_orders, None, None, Some(params.clone()))
            .unwrap();

        let risk_messages = risk_messages.get_messages();
        assert_eq!(risk_messages.len(), 2);
        let Some(TradingCommand::SubmitOrderList(no_params_command)) = risk_messages.first() else {
            panic!("expected SubmitOrderList command");
        };
        let Some(TradingCommand::SubmitOrderList(param_command)) = risk_messages.get(1) else {
            panic!("expected SubmitOrderList command");
        };
        assert!(no_params_command.params.is_none());
        assert_eq!(param_command.params.as_ref(), Some(&params));
    }

    #[rstest]
    fn test_modify_order_routes_non_emulated_orders_to_risk() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("TEST-001"),
            InstrumentId::from("BTCUSDT.BINANCE"),
            ClientOrderId::from("O-20250208-0003"),
            OrderSide::Buy,
            Quantity::from(100_000),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));
        add_order_to_cache(&strategy, &order);

        let quantity = Some(Quantity::from(200_000));
        let client_id = Some(ClientId::from("ROUTE-4"));
        let params = Some(Params::new([("priority".to_string(), 7.into())].into()));

        strategy
            .modify_order(
                order.client_order_id(),
                quantity,
                None,
                None,
                client_id,
                params.clone(),
            )
            .unwrap();

        let risk_messages = risk_messages.get_messages();
        let exec_messages = exec_messages.get_messages();

        let [TradingCommand::ModifyOrder(command)] = risk_messages.as_slice() else {
            panic!("expected one ModifyOrder command, was {risk_messages:?}");
        };

        assert_eq!(command.client_order_id, order.client_order_id());
        assert_eq!(command.quantity, quantity);
        assert_eq!(command.price, None);
        assert_eq!(command.trigger_price, None);
        assert_eq!(command.client_id, client_id);
        assert_eq!(command.params, params);
        assert!(exec_messages.is_empty());
    }

    #[rstest]
    #[case::trailing_stop_market(OrderType::TrailingStopMarket)]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
    fn test_modify_order_changes_trailing_stop_trigger(#[case] order_type: OrderType) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let order = make_initialized_trailing_stop_order(order_type, "O-TRAILING-MODIFY");
        add_order_to_cache(&strategy, &order);

        strategy
            .modify_order(
                order.client_order_id(),
                None,
                None,
                Some(Price::from("49500.0")),
                None,
                None,
            )
            .unwrap();

        let risk_messages = risk_messages.get_messages();

        let [TradingCommand::ModifyOrder(command)] = risk_messages.as_slice() else {
            panic!("expected one ModifyOrder command, was {risk_messages:?}");
        };

        assert_eq!(command.client_order_id, order.client_order_id());
        assert_eq!(command.quantity, None);
        assert_eq!(command.price, None);
        assert_eq!(command.trigger_price, Some(Price::from("49500.0")));
    }

    #[rstest]
    #[case::trailing_stop_market(OrderType::TrailingStopMarket)]
    #[case::trailing_stop_limit(OrderType::TrailingStopLimit)]
    fn test_modify_orders_changes_trailing_stop_trigger(#[case] order_type: OrderType) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let mut order = make_initialized_trailing_stop_order(order_type, "O-TRAILING-BATCH-MODIFY");
        let account_id = AccountId::from("ACC-001");
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                VenueOrderId::from("V-TRAILING-BATCH-MODIFY"),
            ))
            .unwrap();
        add_order_to_cache(&strategy, &order);

        strategy
            .modify_orders(
                vec![(
                    order.client_order_id(),
                    None,
                    None,
                    Some(Price::from("49500.0")),
                )],
                None,
                None,
            )
            .unwrap();

        let risk_messages = risk_messages.get_messages();

        let [TradingCommand::ModifyOrders(command)] = risk_messages.as_slice() else {
            panic!("expected one BatchModifyOrders command, was {risk_messages:?}");
        };

        let [modify] = command.modifies.as_slice() else {
            panic!("expected one ModifyOrder, was {:?}", command.modifies);
        };

        assert_eq!(modify.client_order_id, order.client_order_id());
        assert_eq!(
            modify.venue_order_id,
            Some(VenueOrderId::from("V-TRAILING-BATCH-MODIFY"))
        );
        assert_eq!(modify.quantity, None);
        assert_eq!(modify.price, None);
        assert_eq!(modify.trigger_price, Some(Price::from("49500.0")));
    }

    #[rstest]
    #[case::market(OrderType::Market)]
    #[case::limit(OrderType::Limit)]
    #[case::market_to_limit(OrderType::MarketToLimit)]
    fn test_modify_order_rejects_trigger_for_order_without_trigger(#[case] order_type: OrderType) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let mut builder = OrderTestBuilder::new(order_type);
        builder
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-NO-TRIGGER-MODIFY"))
            .quantity(Quantity::from(100_000));

        if order_type == OrderType::Limit {
            builder.price(Price::from("50000.0"));
        }

        let order = builder.build();
        add_order_to_cache(&strategy, &order);

        let result = strategy.modify_order(
            order.client_order_id(),
            None,
            None,
            Some(Price::from("49500.0")),
            None,
            None,
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            format!("{order_type} orders do not have a STOP trigger price")
        );
        assert!(risk_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_modify_order_routes_active_local_algorithm_order_to_algorithm() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );
        let (algo_handler, algo_messages) =
            get_any_saving_handler::<TradingCommand>(Some(Ustr::from("TWAP.execute")));
        msgbus::register_any("TWAP.execute".into(), algo_handler);

        let order = make_initialized_algorithm_order("O-20250208-ALGO-MODIFY-001");
        add_order_to_cache(&strategy, &order);

        strategy
            .modify_order(
                order.client_order_id(),
                Some(Quantity::from(200_000)),
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let algo_messages = algo_messages.get_messages();
        assert_eq!(algo_messages.len(), 1);
        assert!(matches!(
            algo_messages.first(),
            Some(TradingCommand::ModifyOrder(command))
                if command.client_order_id == order.client_order_id()
        ));
        assert!(risk_messages.get_messages().is_empty());
        assert!(exec_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_modify_order_routes_accepted_algorithm_order_to_risk() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let (algo_handler, algo_messages) =
            get_any_saving_handler::<TradingCommand>(Some(Ustr::from("TWAP.execute")));
        msgbus::register_any("TWAP.execute".into(), algo_handler);

        let mut order = make_initialized_algorithm_order("O-20250208-ALGO-MODIFY-002");
        let account_id = AccountId::from("ACC-001");
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();
        order
            .apply(TestOrderEventStubs::accepted(
                &order,
                account_id,
                VenueOrderId::from("O-20250208-ALGO-MODIFY-002"),
            ))
            .unwrap();
        add_order_to_cache(&strategy, &order);

        strategy
            .modify_order(
                order.client_order_id(),
                Some(Quantity::from(200_000)),
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let risk_messages = risk_messages.get_messages();
        assert_eq!(risk_messages.len(), 1);
        assert!(matches!(
            risk_messages.first(),
            Some(TradingCommand::ModifyOrder(command))
                if command.client_order_id == order.client_order_id()
        ));
        assert!(algo_messages.get_messages().is_empty());
        assert_eq!(
            strategy
                .cache()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::PendingUpdate
        );
    }

    #[rstest]
    fn test_modify_order_routes_emulated_order_to_order_emulator() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (emulator_handler, emulator_messages): (
            _,
            TypedIntoMessageSavingHandler<TradingCommand>,
        ) = get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let mut order = OrderTestBuilder::new(OrderType::StopMarket)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-20250208-EMULATED-MODIFY-001"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("51000.0"))
            .quantity(Quantity::from(100_000))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        order
            .apply(OrderEventAny::Emulated(
                OrderEmulatedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .build(),
            ))
            .unwrap();
        add_order_to_cache(&strategy, &order);

        strategy
            .modify_order(
                order.client_order_id(),
                None,
                None,
                Some(Price::from("52000.0")),
                None,
                None,
            )
            .unwrap();

        let emulator_messages = emulator_messages.get_messages();
        assert_eq!(emulator_messages.len(), 1);
        assert!(matches!(
            emulator_messages.first(),
            Some(TradingCommand::ModifyOrder(command))
                if command.client_order_id == order.client_order_id()
        ));
        assert!(risk_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_modify_order_routes_initialized_trigger_order_to_emulator_reentrantly() {
        let strategy_id = StrategyId::from("REENTRANT-001");
        let modified_quantity = Quantity::from(200_000);
        let mut strategy = InitializedModifyStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                ..Default::default()
            }),
            modified_quantity,
        };
        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));
        strategy
            .core
            .register(trader_id, clock, cache, portfolio)
            .unwrap();
        strategy.initialize().unwrap();
        strategy.start().unwrap();

        let actor_id = strategy.actor_id().inner();
        register_component_actor(strategy);
        let order_handler = TypedHandler::from(move |event: &OrderEventAny| {
            let mut strategy =
                try_get_actor_unchecked::<InitializedModifyStrategy>(&actor_id).unwrap();
            strategy.handle_order_event(event.clone());
        });
        let topic = format!("events.order.{strategy_id}");
        msgbus::subscribe_order_events(topic.clone().into(), order_handler.clone(), None);

        let (emulator_handler, emulator_messages): (
            _,
            TypedIntoMessageSavingHandler<TradingCommand>,
        ) = get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let (algo_handler, algo_messages) =
            get_any_saving_handler::<TradingCommand>(Some(Ustr::from("TWAP.execute")));
        msgbus::register_any("TWAP.execute".into(), algo_handler);

        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-REENTRANT-001"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("51000.0"))
            .quantity(Quantity::from(100_000))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let client_order_id = order.client_order_id();

        let mut strategy = try_get_actor_unchecked::<InitializedModifyStrategy>(&actor_id).unwrap();
        strategy.submit_order(order, None, None, None).unwrap();
        drop(strategy);

        msgbus::unsubscribe_order_events(topic.into(), &order_handler);
        deregister_component(&strategy_id.inner());
        deregister_actor(&actor_id);

        let emulator_messages = emulator_messages.get_messages();
        assert_eq!(emulator_messages.len(), 2);
        assert!(matches!(
            emulator_messages.first(),
            Some(TradingCommand::ModifyOrder(command))
                if command.client_order_id == client_order_id
                    && command.quantity == Some(modified_quantity)
        ));
        assert!(
            risk_messages
                .get_messages()
                .iter()
                .all(|command| !matches!(command, TradingCommand::ModifyOrder(_)))
        );
        assert!(
            algo_messages
                .get_messages()
                .iter()
                .all(|command| !matches!(command, TradingCommand::ModifyOrder(_)))
        );
        assert!(matches!(
            emulator_messages.get(1),
            Some(TradingCommand::SubmitOrder(command))
                if command.client_order_id == client_order_id
        ));
    }

    #[rstest]
    fn test_modify_order_prefers_emulator_over_algorithm_for_emulated_algorithm_order() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (emulator_handler, emulator_messages): (
            _,
            TypedIntoMessageSavingHandler<TradingCommand>,
        ) = get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let (algo_handler, algo_messages) =
            get_any_saving_handler::<TradingCommand>(Some(Ustr::from("TWAP.execute")));
        msgbus::register_any("TWAP.execute".into(), algo_handler);

        let mut order = OrderTestBuilder::new(OrderType::StopMarket)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-20250208-EMULATED-ALGO-MODIFY-001"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("51000.0"))
            .quantity(Quantity::from(100_000))
            .emulation_trigger(TriggerType::BidAsk)
            .exec_algorithm_id(ExecAlgorithmId::from("TWAP"))
            .exec_spawn_id(ClientOrderId::from("O-20250208-EMULATED-ALGO-MODIFY-001"))
            .build();
        order
            .apply(OrderEventAny::Emulated(
                OrderEmulatedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .build(),
            ))
            .unwrap();

        // An `Emulated` order satisfies both `is_emulated` and `is_active_local`, so this
        // order matches the emulator branch and the algorithm branch at once.
        assert!(order.is_emulated());
        assert!(order.is_active_local());
        assert!(order.exec_algorithm_id().is_some());

        add_order_to_cache(&strategy, &order);

        strategy
            .modify_order(
                order.client_order_id(),
                None,
                None,
                Some(Price::from("52000.0")),
                None,
                None,
            )
            .unwrap();

        let emulator_messages = emulator_messages.get_messages();
        assert_eq!(emulator_messages.len(), 1);
        assert!(matches!(
            emulator_messages.first(),
            Some(TradingCommand::ModifyOrder(command))
                if command.client_order_id == order.client_order_id()
        ));
        assert!(algo_messages.get_messages().is_empty());
        assert!(risk_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_modify_order_marks_order_pending_update_locally_before_send() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let (event_handler, event_messages): (_, TypedMessageSavingHandler<OrderEventAny>) =
            get_typed_message_saving_handler(Some(Ustr::from("events.order.pending_update")));
        let order = make_accepted_limit_order("O-20250208-UPDATE-001");
        let topic = format!("events.order.{}", order.strategy_id());
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);
        add_order_to_cache(&strategy, &order);

        strategy
            .modify_order(
                order.client_order_id(),
                None,
                Some(Price::from("51000.0")),
                None,
                None,
                None,
            )
            .unwrap();

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        let cache = strategy.cache();
        let cached_order = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(cached_order.status(), OrderStatus::PendingUpdate);

        let risk_messages = risk_messages.get_messages();
        assert_eq!(risk_messages.len(), 1);
        assert!(matches!(
            risk_messages.first(),
            Some(TradingCommand::ModifyOrder(_))
        ));

        let event_messages = event_messages.get_messages();
        assert_eq!(event_messages.len(), 1);
        assert!(matches!(
            event_messages.first(),
            Some(OrderEventAny::PendingUpdate(_))
        ));
    }

    #[rstest]
    fn test_late_modify_rejection_reaches_running_strategy_before_acceptance() {
        let mut strategy = ModifyRejectionStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("TEST-001")),
                ..Default::default()
            }),
            rejections: Vec::new(),
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));
        strategy
            .core
            .register(
                TraderId::from("TRADER-001"),
                clock.clone(),
                cache.clone(),
                portfolio,
            )
            .unwrap();
        strategy.initialize().unwrap();
        strategy.start().unwrap();
        let mut engine = ExecutionEngine::new(clock, cache.clone(), None);
        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-LATE-MODIFY-001"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(10))
            .price(Price::from("50000.00"))
            .build();
        cache
            .borrow_mut()
            .add_order(order.clone(), None, None, false)
            .unwrap();
        let account_id = AccountId::from("ACC-001");
        engine.process(&TestOrderEventStubs::submitted(&order, account_id));
        assert_eq!(
            cache
                .borrow()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::Submitted
        );

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        for (quantity, price) in [(30, "52000.00"), (20, "51000.00")] {
            strategy
                .modify_order(
                    order.client_order_id(),
                    Some(Quantity::from(quantity)),
                    Some(Price::from(price)),
                    None,
                    None,
                    None,
                )
                .unwrap();
        }

        let commands = risk_messages.get_messages();
        assert_eq!(commands.len(), 2);

        let causes: Vec<_> = commands
            .iter()
            .map(|command| {
                let TradingCommand::ModifyOrder(command) = command else {
                    panic!("expected modify command");
                };

                command.command_id
            })
            .collect();

        for (command, quantity, price) in [
            (&commands[0], 30, "52000.00"),
            (&commands[1], 20, "51000.00"),
        ] {
            let TradingCommand::ModifyOrder(command) = command else {
                panic!("Expected ModifyOrder command");
            };

            assert_eq!(command.client_order_id, order.client_order_id());
            assert_eq!(command.venue_order_id, None);
            assert_eq!(command.quantity, Some(Quantity::from(quantity)));
            assert_eq!(command.price, Some(Price::from(price)));
        }

        assert_eq!(
            cache
                .borrow()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::PendingUpdate
        );
        let strategy = Rc::new(RefCell::new(strategy));

        let handler = TypedHandler::from({
            let strategy = strategy.clone();
            move |event: &OrderEventAny| strategy.borrow_mut().handle_order_event(event.clone())
        });

        let topic = msgbus::switchboard::get_event_order_topic(order.strategy_id());
        msgbus::subscribe_order_events(topic.into(), handler.clone(), None);
        let mut updated = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(VenueOrderId::from("V-AMENDED-001"))
            .account_id(account_id)
            .quantity(Quantity::from(20))
            .price(Price::from("51000.00"))
            .build();
        updated.causation_id = Some(causes[1]);
        engine.process(&OrderEventAny::Updated(updated));
        assert_eq!(
            cache
                .borrow()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::PendingUpdate
        );
        let mut rejection = OrderModifyRejectedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .account_id(account_id)
            .reason(Ustr::from("First amend rejected"))
            .event_id(UUID4::new())
            .ts_event(UnixNanos::from(123))
            .ts_init(UnixNanos::from(456))
            .build();
        rejection.causation_id = Some(causes[0]);
        engine.process(&OrderEventAny::ModifyRejected(rejection));
        msgbus::unsubscribe_order_events(topic.into(), &handler);

        let strategy = strategy.borrow();
        assert_eq!(strategy.state(), ComponentState::Running);
        assert_eq!(strategy.rejections.len(), 1);
        let (received, cached) = &strategy.rejections[0];
        assert_eq!(*received, rejection);
        assert_eq!(cached.status(), OrderStatus::Submitted);
        assert_eq!(cached.previous_status(), Some(OrderStatus::Submitted));
        assert_eq!(cached.quantity(), Quantity::from(20));
        assert_eq!(cached.price(), Some(Price::from("51000.00")));
        assert_eq!(cached.filled_qty(), Quantity::from(0));
        assert_eq!(cached.leaves_qty(), Quantity::from(20));
        assert_eq!(
            cached.venue_order_id(),
            Some(VenueOrderId::from("V-AMENDED-001"))
        );
        assert_eq!(cached.events().len(), 6);

        for (event, cause) in cached.events()[2..4].iter().zip(causes) {
            let OrderEventAny::PendingUpdate(event) = event else {
                panic!("expected command marker");
            };

            assert_eq!(event.causation_id, Some(cause));
        }

        assert_eq!(
            cached.last_event(),
            &OrderEventAny::ModifyRejected(rejection)
        );
    }

    #[rstest]
    fn test_modify_orders_marks_orders_pending_update_locally_before_send() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let (event_handler, event_messages): (_, TypedMessageSavingHandler<OrderEventAny>) =
            get_typed_message_saving_handler(Some(Ustr::from("events.order.batch_pending_update")));
        let order1 = make_accepted_limit_order("O-20250208-BATCH-UPDATE-001");
        let order2 = make_accepted_limit_order("O-20250208-BATCH-UPDATE-002");
        let topic = format!("events.order.{}", order1.strategy_id());
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);
        add_order_to_cache(&strategy, &order1);
        add_order_to_cache(&strategy, &order2);

        strategy
            .modify_orders(
                vec![
                    (
                        order1.client_order_id(),
                        None,
                        Some(Price::from("51000.0")),
                        None,
                    ),
                    (
                        order2.client_order_id(),
                        Some(Quantity::from("2.0")),
                        None,
                        None,
                    ),
                ],
                None,
                None,
            )
            .unwrap();

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        let cache = strategy.cache();
        let cached_order1 = cache.order(&order1.client_order_id()).unwrap();
        let cached_order2 = cache.order(&order2.client_order_id()).unwrap();
        assert_eq!(cached_order1.status(), OrderStatus::PendingUpdate);
        assert_eq!(cached_order2.status(), OrderStatus::PendingUpdate);

        let risk_messages = risk_messages.get_messages();
        assert_eq!(risk_messages.len(), 1);
        let Some(TradingCommand::ModifyOrders(command)) = risk_messages.first() else {
            panic!("expected BatchModifyOrders command");
        };
        assert_eq!(command.modifies.len(), 2);
        assert_eq!(
            command
                .modifies
                .iter()
                .map(|modify| modify.client_order_id)
                .collect::<Vec<_>>(),
            vec![order1.client_order_id(), order2.client_order_id()]
        );

        let event_messages = event_messages.get_messages();
        assert_eq!(event_messages.len(), 2);
        assert!(
            event_messages
                .iter()
                .all(|event| matches!(event, OrderEventAny::PendingUpdate(_)))
        );
    }

    #[rstest]
    fn test_cancel_order_marks_order_pending_cancel_locally_before_send() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let (event_handler, event_messages): (_, TypedMessageSavingHandler<OrderEventAny>) =
            get_typed_message_saving_handler(Some(Ustr::from("events.order.pending_cancel")));
        let order = make_accepted_market_order("O-20250208-CANCEL-001");
        let topic = format!("events.order.{}", order.strategy_id());
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);
        add_order_to_cache(&strategy, &order);

        strategy
            .cancel_order(order.client_order_id(), None, None)
            .unwrap();

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        let cache = strategy.cache();
        let cached_order = cache.order(&order.client_order_id()).unwrap();
        assert_eq!(cached_order.status(), OrderStatus::PendingCancel);
        let cache = strategy.core.cache_ref();
        assert!(cache.is_order_pending_cancel_local(&order.client_order_id()));

        let exec_messages = exec_messages.get_messages();
        assert_eq!(exec_messages.len(), 1);
        assert!(matches!(
            exec_messages.first(),
            Some(TradingCommand::CancelOrder(_))
        ));

        let event_messages = event_messages.get_messages();
        assert_eq!(event_messages.len(), 1);
        assert!(matches!(
            event_messages.first(),
            Some(OrderEventAny::PendingCancel(_))
        ));
    }

    #[rstest]
    fn test_cancel_all_orders_strategy_only_sends_only_caller_strategy_cancels() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = make_accepted_market_order("O-20250208-CANCEL-ALL-001");
        let mut sibling_order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("SIBLING-001"))
            .instrument_id(order.instrument_id())
            .client_order_id(ClientOrderId::from("O-20250208-CANCEL-ALL-002"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .build();
        let account_id = AccountId::from("ACC-001");
        sibling_order
            .apply(TestOrderEventStubs::submitted(&sibling_order, account_id))
            .unwrap();
        sibling_order
            .apply(TestOrderEventStubs::accepted(
                &sibling_order,
                account_id,
                VenueOrderId::from("2"),
            ))
            .unwrap();
        add_order_to_cache(&strategy, &order);
        add_order_to_cache(&strategy, &sibling_order);
        strategy.core.cache_rc().borrow_mut().build_index();

        strategy
            .cancel_all_orders(order.instrument_id(), None, None, true, None)
            .unwrap();

        let messages = exec_messages.get_messages();
        let cache = strategy.cache();
        let cached_order = cache.order(&order.client_order_id()).unwrap();
        let cached_sibling = cache.order(&sibling_order.client_order_id()).unwrap();
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            messages.first(),
            Some(TradingCommand::CancelOrder(command))
                if command.client_order_id == order.client_order_id()
        ));
        assert_eq!(cached_order.status(), OrderStatus::PendingCancel);
        assert_eq!(cached_sibling.status(), OrderStatus::Accepted);
    }

    #[rstest]
    fn test_cancel_all_orders_strategy_only_deduplicates_emulated_inflight_order() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (emulator_handler, emulator_messages): (
            _,
            TypedIntoMessageSavingHandler<TradingCommand>,
        ) = get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let client_order_id = ClientOrderId::from("O-20250208-CANCEL-ALL-EMULATED-001");
        let order = OrderTestBuilder::new(OrderType::StopMarket)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .trigger_price(Price::from("51000.0"))
            .quantity(Quantity::from(100_000))
            .emulation_trigger(TriggerType::BidAsk)
            .exec_algorithm_id(ExecAlgorithmId::from("ALGO-001"))
            .exec_spawn_id(client_order_id)
            .build();
        add_order_to_cache(&strategy, &order);
        strategy.core.cache_rc().borrow_mut().build_index();

        strategy
            .cancel_all_orders(order.instrument_id(), None, None, true, None)
            .unwrap();

        let emulator_messages = emulator_messages.get_messages();
        assert_eq!(emulator_messages.len(), 1);
        assert!(matches!(
            emulator_messages.first(),
            Some(TradingCommand::CancelOrder(command))
                if command.client_order_id == order.client_order_id()
        ));
        assert!(exec_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_cancel_all_orders_without_strategy_only_sends_cancel_all_command() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");

        strategy
            .cancel_all_orders(instrument_id, None, None, false, None)
            .unwrap();

        let messages = exec_messages.get_messages();
        assert_eq!(messages.len(), 1);
        let Some(TradingCommand::CancelAllOrders(command)) = messages.first() else {
            panic!("Expected a CancelAllOrders command, was {messages:?}");
        };
        assert_eq!(command.strategy_id, StrategyId::from("TEST-001"));
        assert_eq!(command.instrument_id, instrument_id);
        assert_eq!(command.client_id, None);
        assert_eq!(command.order_side, None);
        assert_eq!(command.correlation_id, Some(command.command_id));
        assert_eq!(command.causation_id, None);
    }

    #[rstest]
    fn test_cancel_all_orders_without_strategy_only_delegates_local_routing_with_params() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );
        let (emulator_handler, emulator_messages): (
            _,
            TypedIntoMessageSavingHandler<TradingCommand>,
        ) = get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );
        let exec_algorithm_id = ExecAlgorithmId::from("ALGO-001");
        let algorithm_endpoint = format!("{exec_algorithm_id}.execute");
        let (algorithm_handler, algorithm_messages) =
            get_any_saving_handler::<TradingCommand>(Some(Ustr::from("ALGO-001.execute")));
        msgbus::register_any(algorithm_endpoint.into(), algorithm_handler);

        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let sibling_strategy_id = StrategyId::from("SIBLING-001");
        let selected_client = ClientId::from("CLIENT-001");
        let account_id = AccountId::from("ACC-001");

        let mut open_order = OrderTestBuilder::new(OrderType::Limit)
            .strategy_id(sibling_strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-BROAD-OPEN-001"))
            .side(OrderSide::Buy)
            .price(Price::from("49000.0"))
            .quantity(Quantity::from(100_000))
            .build();
        open_order
            .apply(TestOrderEventStubs::submitted(&open_order, account_id))
            .unwrap();
        open_order
            .apply(TestOrderEventStubs::accepted(
                &open_order,
                account_id,
                VenueOrderId::from("V-BROAD-OPEN-001"),
            ))
            .unwrap();
        let emulated_order = OrderTestBuilder::new(OrderType::StopMarket)
            .strategy_id(sibling_strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-BROAD-EMULATED-001"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("51000.0"))
            .quantity(Quantity::from(100_000))
            .emulation_trigger(TriggerType::BidAsk)
            .build();
        let algorithm_order_id = ClientOrderId::from("O-BROAD-ALGO-001");
        let algorithm_order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(sibling_strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(algorithm_order_id)
            .side(OrderSide::Buy)
            .quantity(Quantity::from(100_000))
            .exec_algorithm_id(exec_algorithm_id)
            .exec_spawn_id(algorithm_order_id)
            .build();

        {
            let cache_rc = strategy.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            for order in [&open_order, &emulated_order, &algorithm_order] {
                cache
                    .add_order(order.clone(), None, Some(selected_client), true)
                    .unwrap();
            }
            cache.build_index();
        }

        let params = Params::new(
            [(
                "routing_hint".to_string(),
                Value::String("broad_cancel".to_string()),
            )]
            .into(),
        );
        strategy
            .cancel_all_orders(
                instrument_id,
                Some(OrderSide::Buy),
                Some(selected_client),
                false,
                Some(params.clone()),
            )
            .unwrap();

        let exec_messages = exec_messages.get_messages();
        let Some(TradingCommand::CancelAllOrders(exec_command)) = exec_messages.first() else {
            panic!("Expected an execution CancelAllOrders command, was {exec_messages:?}");
        };

        assert_eq!(exec_messages.len(), 1);
        assert!(emulator_messages.get_messages().is_empty());
        assert!(algorithm_messages.get_messages().is_empty());
        assert_eq!(exec_command.client_id, Some(selected_client));
        assert_eq!(exec_command.strategy_id, StrategyId::from("TEST-001"));
        assert_eq!(exec_command.instrument_id, instrument_id);
        assert_eq!(exec_command.order_side, Some(OrderSide::Buy));
        assert_eq!(exec_command.params.as_ref(), Some(&params));
        assert_eq!(exec_command.correlation_id, Some(exec_command.command_id));
        assert_eq!(exec_command.causation_id, None);
    }

    #[rstest]
    fn test_cancel_all_orders_strategy_only_filters_by_client() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let selected_client = ClientId::from("CLIENT-001");
        let other_client = ClientId::from("CLIENT-002");
        let selected_order = make_accepted_market_order("O-20250208-CANCEL-CLIENT-001");
        let other_order = make_accepted_market_order("O-20250208-CANCEL-CLIENT-002");
        let cache_rc = strategy.core.cache_rc();
        {
            let mut cache = cache_rc.borrow_mut();
            cache
                .add_order(selected_order.clone(), None, Some(selected_client), true)
                .unwrap();
            cache
                .add_order(other_order.clone(), None, Some(other_client), true)
                .unwrap();
            cache.build_index();
        }

        strategy
            .cancel_all_orders(
                selected_order.instrument_id(),
                None,
                Some(selected_client),
                true,
                None,
            )
            .unwrap();

        let messages = exec_messages.get_messages();
        let cache = strategy.cache();
        let cached_selected = cache.order(&selected_order.client_order_id()).unwrap();
        let cached_other = cache.order(&other_order.client_order_id()).unwrap();
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            messages.first(),
            Some(TradingCommand::CancelOrder(command))
                if command.client_id == Some(selected_client)
                    && command.client_order_id == selected_order.client_order_id()
        ));
        assert_eq!(cached_selected.status(), OrderStatus::PendingCancel);
        assert_eq!(cached_other.status(), OrderStatus::Accepted);
    }

    #[rstest]
    fn test_cancel_all_orders_strategy_only_filters_by_side_and_preserves_params() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let buy_order = make_accepted_market_order("O-20250208-CANCEL-SIDE-001");
        let mut sell_order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(buy_order.instrument_id())
            .client_order_id(ClientOrderId::from("O-20250208-CANCEL-SIDE-002"))
            .side(OrderSide::Sell)
            .quantity(Quantity::from(100_000))
            .build();
        let account_id = AccountId::from("ACC-001");
        sell_order
            .apply(TestOrderEventStubs::submitted(&sell_order, account_id))
            .unwrap();
        sell_order
            .apply(TestOrderEventStubs::accepted(
                &sell_order,
                account_id,
                VenueOrderId::from("O-20250208-CANCEL-SIDE-002"),
            ))
            .unwrap();
        add_order_to_cache(&strategy, &buy_order);
        add_order_to_cache(&strategy, &sell_order);
        strategy.core.cache_rc().borrow_mut().build_index();

        let params = Params::new(
            [(
                "routing_hint".to_string(),
                Value::String("strategy_only".to_string()),
            )]
            .into(),
        );
        strategy
            .cancel_all_orders(
                buy_order.instrument_id(),
                Some(OrderSide::Buy),
                None,
                true,
                Some(params.clone()),
            )
            .unwrap();

        let messages = exec_messages.get_messages();
        let Some(TradingCommand::CancelOrder(command)) = messages.first() else {
            panic!("Expected a CancelOrder command, was {messages:?}");
        };
        let cache = strategy.cache();
        let cached_buy = cache.order(&buy_order.client_order_id()).unwrap();
        let cached_sell = cache.order(&sell_order.client_order_id()).unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(command.trader_id, TraderId::from("TRADER-001"));
        assert_eq!(command.client_id, None);
        assert_eq!(command.strategy_id, StrategyId::from("TEST-001"));
        assert_eq!(command.instrument_id, buy_order.instrument_id());
        assert_eq!(command.client_order_id, buy_order.client_order_id());
        assert_eq!(command.venue_order_id, buy_order.venue_order_id());
        assert_eq!(command.params.as_ref(), Some(&params));
        assert_eq!(cached_buy.status(), OrderStatus::PendingCancel);
        assert_eq!(cached_sell.status(), OrderStatus::Accepted);
    }

    #[rstest]
    fn test_cancel_all_orders_strategy_only_continues_after_error_and_returns_error() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let mut failing_order = make_accepted_market_order("O-20250208-CANCEL-ERROR-001");
        let OrderAny::Market(order) = &mut failing_order else {
            panic!("Expected a MarketOrder");
        };
        order.account_id = None;
        let succeeding_order = make_accepted_market_order("O-20250208-CANCEL-ERROR-002");
        add_order_to_cache(&strategy, &failing_order);
        add_order_to_cache(&strategy, &succeeding_order);
        strategy.core.cache_rc().borrow_mut().build_index();

        let error = strategy
            .cancel_all_orders(failing_order.instrument_id(), None, None, true, None)
            .unwrap_err()
            .to_string();

        let messages = exec_messages.get_messages();
        let cache = strategy.cache();
        let cached_failing = cache.order(&failing_order.client_order_id()).unwrap();
        let cached_succeeding = cache.order(&succeeding_order.client_order_id()).unwrap();
        assert_eq!(
            error,
            "Cannot generate pending cancel event for O-20250208-CANCEL-ERROR-001: \
             account_id is not set"
        );
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            messages.first(),
            Some(TradingCommand::CancelOrder(command))
                if command.client_order_id == succeeding_order.client_order_id()
        ));
        assert_eq!(cached_failing.status(), OrderStatus::Accepted);
        assert_eq!(cached_succeeding.status(), OrderStatus::PendingCancel);
    }

    #[rstest]
    fn test_cancel_all_orders_strategy_only_cancels_order_submitted_in_same_handler() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, _risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-20250208-CANCEL-ALL-LOCAL-001"))
            .side(OrderSide::Buy)
            .price(Price::from("50000.0"))
            .quantity(Quantity::from(100_000))
            .build();
        let sibling_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("SIBLING-001"))
            .instrument_id(order.instrument_id())
            .client_order_id(ClientOrderId::from("O-20250208-CANCEL-ALL-LOCAL-002"))
            .side(OrderSide::Buy)
            .price(Price::from("50000.0"))
            .quantity(Quantity::from(100_000))
            .build();
        add_order_to_cache(&strategy, &sibling_order);

        // The submit command is queued, so the order is still INITIALIZED when canceled
        strategy
            .submit_order(order.clone(), None, None, None)
            .unwrap();
        strategy
            .cancel_all_orders(order.instrument_id(), None, None, true, None)
            .unwrap();

        let messages = exec_messages.get_messages();
        assert_eq!(messages.len(), 1);
        assert!(matches!(
            messages.first(),
            Some(TradingCommand::CancelOrder(command))
                if command.client_order_id == order.client_order_id()
        ));
    }

    #[rstest]
    fn test_cancel_orders_marks_orders_pending_cancel_locally_before_send() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let (event_handler, event_messages): (_, TypedMessageSavingHandler<OrderEventAny>) =
            get_typed_message_saving_handler(Some(Ustr::from("events.order.batch_pending_cancel")));
        let order1 = make_accepted_market_order("O-20250208-CANCEL-001");
        let order2 = make_accepted_market_order("O-20250208-CANCEL-002");
        let topic = format!("events.order.{}", order1.strategy_id());
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);
        add_order_to_cache(&strategy, &order1);
        add_order_to_cache(&strategy, &order2);

        strategy
            .cancel_orders(
                vec![order1.client_order_id(), order2.client_order_id()],
                None,
                None,
            )
            .unwrap();

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        let cache = strategy.cache();
        let cached_order1 = cache.order(&order1.client_order_id()).unwrap();
        let cached_order2 = cache.order(&order2.client_order_id()).unwrap();
        assert_eq!(cached_order1.status(), OrderStatus::PendingCancel);
        assert_eq!(cached_order2.status(), OrderStatus::PendingCancel);
        let cache = strategy.core.cache_ref();
        assert!(cache.is_order_pending_cancel_local(&order1.client_order_id()));
        assert!(cache.is_order_pending_cancel_local(&order2.client_order_id()));

        let exec_messages = exec_messages.get_messages();
        assert_eq!(exec_messages.len(), 1);
        let Some(TradingCommand::CancelOrders(command)) = exec_messages.first() else {
            panic!("expected BatchCancelOrders command");
        };
        assert_eq!(command.cancels.len(), 2);

        let event_messages = event_messages.get_messages();
        assert_eq!(event_messages.len(), 2);
        assert!(
            event_messages
                .iter()
                .all(|event| matches!(event, OrderEventAny::PendingCancel(_)))
        );
    }

    #[rstest]
    fn test_cancel_order_updates_own_book_status_before_send() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, _exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = make_accepted_limit_order("O-20250208-CANCEL-OWN-BOOK-001");
        add_order_to_cache_and_own_book(&strategy, &order);

        strategy
            .cancel_order(order.client_order_id(), None, None)
            .unwrap();

        let mut accepted = AHashSet::new();
        accepted.insert(OrderStatus::Accepted);
        let mut pending_cancel = AHashSet::new();
        pending_cancel.insert(OrderStatus::PendingCancel);

        let cache = strategy.cache();
        let own_book = cache.own_order_book(&order.instrument_id()).unwrap();
        assert!(own_book.bids_as_map(Some(&accepted), None, None).is_empty());
        let pending_bids = own_book.bids_as_map(Some(&pending_cancel), None, None);
        assert_eq!(pending_bids.values().map(Vec::len).sum::<usize>(), 1);
    }

    #[rstest]
    fn test_cancel_order_returns_error_when_not_in_cache() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let missing_id = ClientOrderId::from("O-MISSING");
        let err = strategy
            .cancel_order(missing_id, None, None)
            .expect_err("expected cancel_order to fail when order is not in cache");

        assert_eq!(
            err.to_string(),
            format!("Cannot cancel order: {ORDER_NOT_FOUND}: {missing_id}")
        );
        assert!(exec_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_modify_order_returns_error_when_not_in_cache() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let missing_id = ClientOrderId::from("O-MISSING");
        let err = strategy
            .modify_order(missing_id, Some(Quantity::from(1)), None, None, None, None)
            .expect_err("expected modify_order to fail when order is not in cache");

        assert_eq!(
            err.to_string(),
            format!("Cannot modify order: {ORDER_NOT_FOUND}: {missing_id}")
        );
        assert!(risk_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_modify_orders_returns_error_when_any_id_missing() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let order = make_accepted_limit_order("O-PRESENT");
        add_order_to_cache(&strategy, &order);

        let missing_id = ClientOrderId::from("O-MISSING");
        let err = strategy
            .modify_orders(
                vec![
                    (
                        order.client_order_id(),
                        None,
                        Some(Price::from("51000.0")),
                        None,
                    ),
                    (missing_id, Some(Quantity::from("2.0")), None, None),
                ],
                None,
                None,
            )
            .expect_err("expected modify_orders to fail when any id is missing");

        assert_eq!(
            err.to_string(),
            format!("Cannot modify order: {ORDER_NOT_FOUND}: {missing_id}")
        );
        assert!(risk_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_cancel_orders_returns_error_when_any_id_missing() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = make_accepted_limit_order("O-PRESENT");
        add_order_to_cache(&strategy, &order);

        let missing_id = ClientOrderId::from("O-MISSING");
        let err = strategy
            .cancel_orders(vec![order.client_order_id(), missing_id], None, None)
            .expect_err("expected cancel_orders to fail when any id is missing");

        assert_eq!(
            err.to_string(),
            format!("Cannot cancel order: {ORDER_NOT_FOUND}: {missing_id}")
        );
        assert!(exec_messages.get_messages().is_empty());
    }

    // -- GTD EXPIRY TESTS ----------------------------------------------------------------------------

    #[rstest]
    fn test_has_gtd_expiry_timer_when_timer_not_set() {
        let mut strategy = create_test_strategy();
        let client_order_id = ClientOrderId::from("O-001");

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
    }

    #[rstest]
    fn test_has_gtd_expiry_timer_when_timer_set() {
        let mut strategy = create_test_strategy();
        let client_order_id = ClientOrderId::from("O-001");

        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        assert!(strategy.has_gtd_expiry_timer(&client_order_id));
    }

    #[rstest]
    fn test_cancel_gtd_expiry_removes_timer() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let client_order_id = ClientOrderId::from("O-001");
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        strategy.cancel_gtd_expiry(&client_order_id);

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
    }

    #[rstest]
    fn test_cancel_gtd_expiry_when_timer_not_set() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let client_order_id = ClientOrderId::from("O-001");

        strategy.cancel_gtd_expiry(&client_order_id);

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
    }

    #[rstest]
    #[case::matching_order(Ustr::from("GTD-EXPIRY:O-PRESENT"))]
    #[case::empty_order_id(Ustr::from("GTD-EXPIRY:"))]
    fn test_route_time_event_ignores_unregistered_gtd_timer(#[case] timer_name: Ustr) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let order = make_accepted_limit_order("O-PRESENT");
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);
        let event = TimeEvent::new(
            timer_name,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        route_time_event(&mut strategy, &event);

        let cache = strategy.core.cache_ref();
        let cached_order = cache.order(&client_order_id).unwrap();
        assert_eq!(cached_order.status(), OrderStatus::Accepted);
        assert!(!strategy.core.gtd_timers.contains_key(&client_order_id));
    }

    #[rstest]
    #[case::filled(make_filled)]
    #[case::canceled(make_canceled)]
    #[case::rejected(make_rejected)]
    #[case::expired(make_expired)]
    #[case::fill_voided(make_terminal_fill_voided)]
    fn test_handle_order_event_cancels_gtd_timer_for_terminal_event(
        #[case] make_event: fn(ClientOrderId) -> OrderEventAny,
    ) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        let client_order_id = ClientOrderId::from("O-001");
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        strategy.handle_order_event(make_event(client_order_id));

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
    }

    #[rstest]
    #[case::partial_fill(make_filled)]
    #[case::non_reopened_fill_void(make_terminal_fill_voided)]
    fn test_handle_order_event_keeps_gtd_timer_when_cached_order_remains_open(
        #[case] make_event: fn(ClientOrderId) -> OrderEventAny,
    ) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        let client_order_id = ClientOrderId::from("O-001");
        let order = make_accepted_limit_order(client_order_id.as_str());
        add_order_to_cache(&strategy, &order);
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        strategy.handle_order_event(make_event(client_order_id));

        assert!(strategy.has_gtd_expiry_timer(&client_order_id));
    }

    #[rstest]
    #[case::filled(make_filled)]
    #[case::canceled(make_canceled)]
    #[case::rejected(make_rejected)]
    #[case::expired(make_expired)]
    #[case::fill_voided(make_terminal_fill_voided)]
    fn test_handle_order_event_cancels_gtd_timer_when_stopped(
        #[case] make_event: fn(ClientOrderId) -> OrderEventAny,
    ) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        let client_order_id = ClientOrderId::from("O-001");
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        stop_strategy(&mut strategy);
        assert_eq!(strategy.state(), ComponentState::Stopped);

        strategy.handle_order_event(make_event(client_order_id));

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
    }

    #[rstest]
    fn test_handle_order_event_skips_gtd_cancel_for_non_terminal() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        let client_order_id = ClientOrderId::from("O-001");
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        strategy.handle_order_event(make_accepted(client_order_id));

        assert!(strategy.has_gtd_expiry_timer(&client_order_id));
    }

    #[rstest]
    fn test_handle_reopened_fill_void_keeps_gtd_timer() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        let client_order_id = ClientOrderId::from("O-001");
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        strategy.handle_order_event(make_fill_voided(client_order_id, true));

        assert!(strategy.has_gtd_expiry_timer(&client_order_id));
    }

    #[rstest]
    fn test_cancel_denied_after_expiry_does_not_resubmit_cancel() {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        clock.borrow_mut().set_time(UnixNanos::from(1_000_000_000));
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );
        let order = make_accepted_gtd_limit_order("O-001", UnixNanos::from(1));
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);
        strategy.handle_order_event(make_cancel_denied(client_order_id));
        assert!(exec_messages.get_messages().is_empty());
        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
        assert_eq!(
            strategy
                .core
                .cache_ref()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Accepted
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_handle_cancel_refusal_restores_future_gtd_timer(#[case] denied: bool) {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let expire_time = UnixNanos::from(clock.borrow().timestamp_ns().as_u64() + 1_000_000_000);

        let order = make_accepted_gtd_limit_order("O-001", expire_time);
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);

        strategy.handle_order_event(if denied {
            make_cancel_denied(client_order_id)
        } else {
            make_cancel_rejected(client_order_id)
        });

        assert_eq!(
            strategy.core.gtd_timers.get(&client_order_id),
            Some(&Ustr::from("GTD-EXPIRY:O-001"))
        );
    }

    #[rstest]
    fn test_cancel_rejected_restores_timer_after_cancel_order_removes_it() {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let expire_time = UnixNanos::from(clock.borrow().timestamp_ns().as_u64() + 1_000_000_000);
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = make_accepted_gtd_limit_order("O-001", expire_time);
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        strategy.cancel_order(client_order_id, None, None).unwrap();
        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));

        let event = make_cancel_rejected(client_order_id);
        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&event)
            .unwrap();
        assert_eq!(
            strategy
                .core
                .cache_ref()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Accepted
        );

        strategy.handle_order_event(event);

        assert_eq!(
            strategy.core.gtd_timers.get(&client_order_id),
            Some(&Ustr::from("GTD-EXPIRY:O-001"))
        );
        assert_eq!(exec_messages.get_messages().len(), 1);
    }

    #[rstest]
    fn test_cancel_rejected_while_submitted_restores_timer_through_acceptance() {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let expire_time = UnixNanos::from(clock.borrow().timestamp_ns().as_u64() + 1_000_000_000);
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = make_submitted_gtd_limit_order("O-001", expire_time);
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);
        strategy.set_gtd_expiry(&order).unwrap();

        strategy.cancel_order(client_order_id, None, None).unwrap();
        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));

        let cancel_rejected = make_cancel_rejected(client_order_id);
        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&cancel_rejected)
            .unwrap();
        assert_eq!(
            strategy
                .core
                .cache_ref()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::Submitted
        );
        strategy.handle_order_event(cancel_rejected);
        assert_eq!(
            strategy.core.gtd_timers.get(&client_order_id),
            Some(&Ustr::from("GTD-EXPIRY:O-001"))
        );
        assert_eq!(strategy.core.gtd_timers.len(), 1);

        let accepted = make_accepted(client_order_id);
        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();
        strategy.handle_order_event(accepted);

        assert_eq!(
            strategy.core.gtd_timers.get(&client_order_id),
            Some(&Ustr::from("GTD-EXPIRY:O-001"))
        );
        assert_eq!(strategy.core.gtd_timers.len(), 1);
        assert_eq!(exec_messages.get_messages().len(), 1);
    }

    #[rstest]
    #[case::future_expiry(false)]
    #[case::elapsed_expiry(true)]
    fn test_cancel_rejected_after_acceptance_restores_gtd_expiry(#[case] expired: bool) {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let expire_time = UnixNanos::from(1_000_000_000);
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );
        let order = make_submitted_gtd_limit_order("O-001", expire_time);
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);
        strategy.set_gtd_expiry(&order).unwrap();

        strategy.cancel_order(client_order_id, None, None).unwrap();
        let accepted = make_accepted(client_order_id);
        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&accepted)
            .unwrap();
        strategy.handle_order_event(accepted);
        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
        assert_eq!(exec_messages.get_messages().len(), 1);

        if expired {
            clock.borrow_mut().set_time(expire_time);
        }
        let cancel_rejected = make_cancel_rejected(client_order_id);
        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&cancel_rejected)
            .unwrap();
        strategy.handle_order_event(cancel_rejected);

        if !expired {
            assert_eq!(
                strategy.core.gtd_timers.get(&client_order_id),
                Some(&Ustr::from("GTD-EXPIRY:O-001"))
            );
            assert_eq!(
                strategy
                    .core
                    .cache_ref()
                    .order(&client_order_id)
                    .unwrap()
                    .status(),
                OrderStatus::Accepted
            );
            assert_eq!(exec_messages.get_messages().len(), 1);
            let events = clock.borrow_mut().advance_time(expire_time, true);
            assert_eq!(events.len(), 1);
            route_time_event(&mut strategy, &events[0]);
        }

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
        assert_eq!(
            strategy
                .core
                .cache_ref()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::PendingCancel
        );
        let commands = exec_messages.get_messages();
        assert_eq!(commands.len(), 2);
        for command in commands {
            assert!(matches!(
                command,
                TradingCommand::CancelOrder(command) if command.client_order_id == client_order_id
            ));
        }
    }

    #[rstest]
    fn test_cancel_rejected_while_submitted_retries_already_expired_gtd_order() {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        clock.borrow_mut().set_time(UnixNanos::from(1_000_000_000));
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = make_submitted_gtd_limit_order("O-001", UnixNanos::from(1));
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);

        strategy.handle_order_event(make_cancel_rejected(client_order_id));

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
        assert!(matches!(
            exec_messages.get_messages().as_slice(),
            [TradingCommand::CancelOrder(command)]
                if command.client_order_id == client_order_id
        ));
        assert_eq!(
            strategy
                .core
                .cache_ref()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::PendingCancel
        );
    }

    #[rstest]
    fn test_cancel_rejected_while_submitted_preserves_existing_gtd_timer() {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order =
            make_submitted_gtd_limit_order("O-001", UnixNanos::from(2_000_000_000_000_000_000));
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);
        let timer_name = Ustr::from("GTD-EXPIRY:O-001");
        strategy.core.gtd_timers.insert(client_order_id, timer_name);

        strategy.handle_order_event(make_cancel_rejected(client_order_id));

        assert_eq!(
            strategy.core.gtd_timers.get(&client_order_id),
            Some(&timer_name)
        );
        assert_eq!(strategy.core.gtd_timers.len(), 1);
        // The map entry is seeded without a clock alert, so an unintended
        // re-arm is observable only as a new alert on the clock.
        assert!(!clock.borrow().timer_names().contains(&timer_name.as_str()));
        assert!(exec_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_handle_cancel_rejected_retries_already_expired_gtd_order() {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        clock.borrow_mut().set_time(UnixNanos::from(1_000_000_000));
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = make_accepted_gtd_limit_order("O-001", UnixNanos::from(1));
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);

        strategy.handle_order_event(make_cancel_rejected(client_order_id));

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
        assert!(matches!(
            exec_messages.get_messages().as_slice(),
            [TradingCommand::CancelOrder(command)]
                if command.client_order_id == client_order_id
        ));
        assert_eq!(
            strategy
                .core
                .cache_ref()
                .order(&client_order_id)
                .unwrap()
                .status(),
            OrderStatus::PendingCancel
        );
    }

    #[rstest]
    fn test_handle_cancel_rejected_preserves_existing_gtd_timer() {
        let mut strategy = create_gtd_managed_strategy();
        let _clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order =
            make_accepted_gtd_limit_order("O-001", UnixNanos::from(2_000_000_000_000_000_000));
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        strategy.handle_order_event(make_cancel_rejected(client_order_id));

        assert_eq!(
            strategy.core.gtd_timers.get(&client_order_id),
            Some(&Ustr::from("GTD-EXPIRY:O-001"))
        );
        assert!(exec_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_handle_cancel_rejected_preserves_existing_timer_for_expired_order() {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        clock.borrow_mut().set_time(UnixNanos::from(1_000_000_000));
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = make_accepted_gtd_limit_order("O-001", UnixNanos::from(1));
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, Ustr::from("GTD-EXPIRY:O-001"));

        strategy.handle_order_event(make_cancel_rejected(client_order_id));

        assert_eq!(
            strategy.core.gtd_timers.get(&client_order_id),
            Some(&Ustr::from("GTD-EXPIRY:O-001"))
        );
        assert!(exec_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_restored_gtd_timer_event_cancels_order() {
        let mut strategy = create_gtd_managed_strategy();
        let clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let expire_time = UnixNanos::from(clock.borrow().timestamp_ns().as_u64() + 1_000_000_000);
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order = make_accepted_gtd_limit_order("O-001", expire_time);
        let client_order_id = order.client_order_id();
        add_order_to_cache(&strategy, &order);

        strategy.handle_order_event(make_cancel_rejected(client_order_id));
        assert!(strategy.has_gtd_expiry_timer(&client_order_id));

        let events = clock.borrow_mut().advance_time(expire_time, true);
        for event in &events {
            route_time_event(&mut strategy, event);
        }

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
        assert!(matches!(
            exec_messages.get_messages().as_slice(),
            [TradingCommand::CancelOrder(command)]
                if command.client_order_id == client_order_id
        ));
    }

    enum IneligibleRestoreCase {
        MissingOrder,
        ClosedOrder,
        NonGtdOrder,
        ManagementDisabled,
        Stopped,
        Emulated,
    }

    fn assert_cancel_rejected_does_not_restore(case: &IneligibleRestoreCase) {
        let mut strategy = match case {
            IneligibleRestoreCase::ManagementDisabled => create_test_strategy(),
            _ => create_gtd_managed_strategy(),
        };
        let _clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let client_order_id = ClientOrderId::from("O-001");
        let order = match case {
            IneligibleRestoreCase::MissingOrder => None,
            IneligibleRestoreCase::NonGtdOrder => {
                Some(make_accepted_limit_order(client_order_id.as_str()))
            }
            IneligibleRestoreCase::ClosedOrder => {
                let mut order = make_accepted_gtd_limit_order(
                    client_order_id.as_str(),
                    UnixNanos::from(2_000_000_000_000_000_000),
                );
                order.apply(make_canceled(client_order_id)).unwrap();
                Some(order)
            }
            IneligibleRestoreCase::Emulated => {
                let mut order = make_submitted_gtd_limit_order(
                    client_order_id.as_str(),
                    UnixNanos::from(2_000_000_000_000_000_000),
                );
                order.set_emulation_trigger(Some(TriggerType::BidAsk));
                Some(order)
            }
            IneligibleRestoreCase::ManagementDisabled | IneligibleRestoreCase::Stopped => {
                Some(make_accepted_gtd_limit_order(
                    client_order_id.as_str(),
                    UnixNanos::from(2_000_000_000_000_000_000),
                ))
            }
        };

        if let Some(order) = order {
            add_order_to_cache(&strategy, &order);
        }

        if matches!(case, IneligibleRestoreCase::Stopped) {
            stop_strategy(&mut strategy);
        }

        strategy.handle_order_event(make_cancel_rejected(client_order_id));

        assert!(!strategy.has_gtd_expiry_timer(&client_order_id));
        assert!(exec_messages.get_messages().is_empty());
    }

    #[rstest]
    #[case(true)]
    #[case(false)]
    fn test_maintain_order_event_restores_gtd_timer_only_in_the_current_lifecycle(
        #[case] current: bool,
    ) {
        let mut strategy = create_gtd_managed_strategy();
        let _clock = register_gtd_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let client_order_id = ClientOrderId::from("O-001");
        let order = make_accepted_gtd_limit_order(
            client_order_id.as_str(),
            UnixNanos::from(2_000_000_000_000_000_000),
        );
        add_order_to_cache(&strategy, &order);
        let event = make_cancel_rejected(client_order_id);

        let eligible = maintain_order_event(&mut strategy, &event, current);

        assert_eq!(eligible, current);
        assert_eq!(strategy.has_gtd_expiry_timer(&client_order_id), current);
    }

    #[rstest]
    fn test_handle_cancel_rejected_does_not_restore_missing_order() {
        assert_cancel_rejected_does_not_restore(&IneligibleRestoreCase::MissingOrder);
    }

    #[rstest]
    fn test_handle_cancel_rejected_does_not_restore_closed_order() {
        assert_cancel_rejected_does_not_restore(&IneligibleRestoreCase::ClosedOrder);
    }

    #[rstest]
    fn test_handle_cancel_rejected_does_not_restore_non_gtd_order() {
        assert_cancel_rejected_does_not_restore(&IneligibleRestoreCase::NonGtdOrder);
    }

    #[rstest]
    fn test_handle_cancel_rejected_does_not_restore_when_disabled() {
        assert_cancel_rejected_does_not_restore(&IneligibleRestoreCase::ManagementDisabled);
    }

    #[rstest]
    fn test_handle_cancel_rejected_does_not_restore_when_stopped() {
        assert_cancel_rejected_does_not_restore(&IneligibleRestoreCase::Stopped);
    }

    #[rstest]
    fn test_handle_cancel_rejected_does_not_restore_emulated_order() {
        assert_cancel_rejected_does_not_restore(&IneligibleRestoreCase::Emulated);
    }

    #[rstest]
    fn test_handle_order_event_skips_dispatch_when_stopped() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        stop_strategy(&mut strategy);
        assert_eq!(strategy.state(), ComponentState::Stopped);

        strategy.handle_order_event(make_rejected(ClientOrderId::from("O-001")));

        assert!(!strategy.on_order_event_called);
        assert!(!strategy.on_order_rejected_called);
    }

    #[rstest]
    #[case::enabled(true)]
    #[case::disabled(false)]
    fn test_component_start_reactivates_cached_gtd_orders(#[case] enabled: bool) {
        let mut strategy = create_gtd_managed_strategy();
        strategy.core.config.manage_gtd_expiry = enabled;
        let clock = register_gtd_strategy(&mut strategy);
        clock.borrow_mut().set_time(UnixNanos::from(2_000_000_000));
        let future = make_accepted_gtd_limit_order("O-FUTURE", UnixNanos::from(3_000_000_000));
        let expired = make_accepted_gtd_limit_order("O-EXPIRED", UnixNanos::from(1_000_000_000));
        add_order_to_cache(&strategy, &future);
        add_order_to_cache(&strategy, &expired);
        strategy.core.cache_rc().borrow_mut().build_index();
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        Component::start(&mut strategy).unwrap();

        assert_eq!(strategy.state(), ComponentState::Running);
        assert_eq!(strategy.start_calls, 1);
        assert_eq!(
            strategy.has_gtd_expiry_timer(&future.client_order_id()),
            enabled
        );
        assert!(!strategy.has_gtd_expiry_timer(&expired.client_order_id()));
        assert_eq!(
            clock.borrow().timer_names(),
            if enabled {
                vec!["GTD-EXPIRY:O-FUTURE"]
            } else {
                vec![]
            }
        );
        let commands = exec_messages.get_messages();

        if enabled {
            assert!(
                matches!(commands.as_slice(), [TradingCommand::CancelOrder(command)]
                if command.client_order_id == expired.client_order_id())
            );
            assert_eq!(
                strategy
                    .core
                    .cache_ref()
                    .order(&expired.client_order_id())
                    .unwrap()
                    .status(),
                OrderStatus::PendingCancel
            );
        } else {
            assert!(commands.is_empty());
            assert_eq!(
                strategy
                    .core
                    .cache_ref()
                    .order(&expired.client_order_id())
                    .unwrap()
                    .status(),
                OrderStatus::Accepted
            );
        }
    }

    #[rstest]
    #[case::enabled(true)]
    #[case::disabled(false)]
    fn test_component_start_cancels_working_algorithm_orders(#[case] enabled: bool) {
        let mut strategy = create_test_strategy();
        assert!(!strategy.core.config.cancel_algo_orders_on_start);
        strategy.core.config.cancel_algo_orders_on_start = enabled;
        register_strategy(&mut strategy);

        let selected = [
            ("O-1", OrderStatus::Accepted),
            ("O-2", OrderStatus::Triggered),
            ("O-3", OrderStatus::PendingUpdate),
            ("O-4", OrderStatus::PartiallyFilled),
        ];

        let skipped = [
            ("O-5", "TEST-001", Some("TWAP"), OrderStatus::Initialized),
            ("O-6", "TEST-001", Some("TWAP"), OrderStatus::Submitted),
            ("O-7", "TEST-001", Some("TWAP"), OrderStatus::PendingCancel),
            ("O-8", "TEST-001", Some("TWAP"), OrderStatus::Canceled),
            ("O-9", "TEST-001", None, OrderStatus::Accepted),
            ("O-10", "OTHER-002", Some("TWAP"), OrderStatus::Accepted),
        ];

        for (id, status) in selected {
            let order = make_algorithm_order(id, "TEST-001", Some("TWAP"), status);
            add_order_to_cache(&strategy, &order);
        }

        for (id, strategy_id, exec_algorithm_id, status) in skipped {
            let order = make_algorithm_order(id, strategy_id, exec_algorithm_id, status);
            add_order_to_cache(&strategy, &order);
        }

        strategy.core.cache_rc().borrow_mut().build_index();

        let exec_messages = save_exec_commands();
        let (algo_handler, algo_messages) =
            get_any_saving_handler::<TradingCommand>(Some(Ustr::from("TWAP.execute")));
        msgbus::register_any("TWAP.execute".into(), algo_handler);

        Component::start(&mut strategy).unwrap();

        let commands = exec_messages.get_messages();

        let expected_ids = if enabled {
            vec!["O-1", "O-2", "O-3", "O-4"]
        } else {
            vec![]
        };

        assert_eq!(strategy.state(), ComponentState::Running);
        assert_eq!(strategy.start_calls, 1);
        assert_eq!(canceled_order_ids(&commands), expected_ids);
        assert!(algo_messages.get_messages().is_empty());

        let cache = strategy.core.cache_ref();

        for (id, status) in selected {
            let expected = if enabled {
                OrderStatus::PendingCancel
            } else {
                status
            };

            let order = cache.order(&ClientOrderId::from(id)).unwrap();
            assert_eq!(order.status(), expected, "{id}");
        }

        for (id, _, _, status) in skipped {
            let order = cache.order(&ClientOrderId::from(id)).unwrap();
            assert_eq!(order.status(), status, "{id}");
        }
    }

    #[rstest]
    fn test_component_start_routes_algorithm_cancel_to_order_client() {
        let mut strategy = create_test_strategy();
        strategy.core.config.cancel_algo_orders_on_start = true;
        register_strategy(&mut strategy);
        let order = make_algorithm_order("O-1", "TEST-001", Some("TWAP"), OrderStatus::Accepted);
        let client_id = ClientId::from("BINANCE-2");
        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .add_order(order.clone(), None, Some(client_id), true)
            .unwrap();
        strategy.core.cache_rc().borrow_mut().build_index();
        let exec_messages = save_exec_commands();

        Component::start(&mut strategy).unwrap();

        let commands = exec_messages.get_messages();

        let [TradingCommand::CancelOrder(command)] = commands.as_slice() else {
            panic!("Expected one CancelOrder, was {commands:?}");
        };

        assert_eq!(command.trader_id, order.trader_id());
        assert_eq!(command.client_id, Some(client_id));
        assert_eq!(command.strategy_id, order.strategy_id());
        assert_eq!(command.instrument_id, order.instrument_id());
        assert_eq!(command.client_order_id, order.client_order_id());
        assert_eq!(command.venue_order_id, order.venue_order_id());
    }

    #[rstest]
    fn test_cancel_algo_orders_on_start_requires_registration() {
        let mut strategy = create_test_strategy();
        strategy.core.config.cancel_algo_orders_on_start = true;

        let error = cancel_algo_orders_on_start(&mut strategy).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Strategy TEST-001 is not registered with a trader"
        );
    }

    #[rstest]
    fn test_component_start_continues_after_algorithm_cancel_error() {
        let mut strategy = create_test_strategy();
        strategy.core.config.cancel_algo_orders_on_start = true;
        register_strategy(&mut strategy);
        let mut failing =
            make_algorithm_order("O-1", "TEST-001", Some("TWAP"), OrderStatus::Accepted);

        let OrderAny::StopLimit(order) = &mut failing else {
            panic!("Expected a StopLimitOrder");
        };

        order.account_id = None;
        let succeeding =
            make_algorithm_order("O-2", "TEST-001", Some("TWAP"), OrderStatus::Accepted);
        add_order_to_cache(&strategy, &failing);
        add_order_to_cache(&strategy, &succeeding);
        strategy.core.cache_rc().borrow_mut().build_index();
        let exec_messages = save_exec_commands();

        Component::start(&mut strategy).unwrap();

        let commands = exec_messages.get_messages();
        assert_eq!(strategy.state(), ComponentState::Running);
        assert_eq!(canceled_order_ids(&commands), ["O-2"]);
    }

    #[rstest]
    fn test_on_start_calls_reactivate_gtd_timers_when_enabled() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_gtd_expiry: true,
            ..Default::default()
        };
        let mut strategy = TestStrategy::new(config);
        register_strategy(&mut strategy);

        let result = Strategy::on_start(&mut strategy);
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_on_start_does_not_panic_when_gtd_disabled() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_gtd_expiry: false,
            ..Default::default()
        };
        let mut strategy = TestStrategy::new(config);
        register_strategy(&mut strategy);

        let result = Strategy::on_start(&mut strategy);
        assert!(result.is_ok());
    }

    #[rstest]
    fn test_on_start_errors_when_strategy_id_is_not_set() {
        let mut strategy = TestStrategy::new(StrategyConfig::default());

        let err = Strategy::on_start(&mut strategy).unwrap_err().to_string();

        assert_eq!(err, "Strategy not registered: strategy_id is not set");
    }

    // -- QUERY TESTS ---------------------------------------------------------------------------------

    #[rstest]
    fn test_query_account_when_registered() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let account_id = AccountId::from("ACC-001");

        let result = strategy.query_account(account_id, None, None);

        assert!(result.is_ok());
    }

    #[rstest]
    fn test_query_account_with_client_id() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let account_id = AccountId::from("ACC-001");
        let client_id = ClientId::from("BINANCE");

        let result = strategy.query_account(account_id, Some(client_id), None);

        assert!(result.is_ok());
    }

    #[rstest]
    fn test_query_order_when_registered() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let order = OrderAny::Market(MarketOrder::test_default());

        let result = strategy.query_order(&order, None, None);

        assert!(result.is_ok());
    }

    #[rstest]
    fn test_query_order_with_client_id() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        let order = OrderAny::Market(MarketOrder::test_default());
        let client_id = ClientId::from("BINANCE");

        let result = strategy.query_order(&order, Some(client_id), None);

        assert!(result.is_ok());
    }

    #[rstest]
    fn test_is_exiting_returns_false_by_default() {
        let strategy = create_test_strategy();
        assert!(!strategy.is_exiting());
    }

    #[rstest]
    fn test_is_exiting_returns_true_when_set_manually() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        // Manually set the exiting state (as market_exit would do)
        strategy.core.is_exiting = true;

        assert!(strategy.is_exiting());
    }

    #[rstest]
    fn test_market_exit_sets_is_exiting_flag() {
        // Test the state changes that market_exit would make
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        assert!(!strategy.core.is_exiting);

        // Simulate what market_exit does to the state
        strategy.core.is_exiting = true;
        strategy.core.market_exit_attempts = 0;

        assert!(strategy.core.is_exiting);
        assert_eq!(strategy.core.market_exit_attempts, 0);
    }

    #[rstest]
    fn test_market_exit_uses_config_time_in_force_and_reduce_only() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            market_exit_time_in_force: TimeInForce::Ioc,
            market_exit_reduce_only: false,
            ..Default::default()
        };
        let strategy = TestStrategy::new(config);

        assert_eq!(
            strategy.core.config.market_exit_time_in_force,
            TimeInForce::Ioc
        );
        assert!(!strategy.core.config.market_exit_reduce_only);
    }

    #[rstest]
    fn test_market_exit_resets_attempt_counter() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        // Manually set attempts to simulate prior exit
        strategy.core.market_exit_attempts = 50;

        // Reset via the reset method
        strategy.core.reset_market_exit_state();

        assert_eq!(strategy.core.market_exit_attempts, 0);
    }

    #[rstest]
    fn test_market_exit_second_call_returns_early_when_exiting() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        // First set exiting to true to simulate an in-progress exit
        strategy.core.is_exiting = true;

        // Second call should return Ok and not change state
        let result = strategy.market_exit();
        assert!(result.is_ok());
        assert!(strategy.core.is_exiting);
    }

    #[rstest]
    fn test_finalize_market_exit_resets_state() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        // Set up exiting state
        strategy.core.is_exiting = true;
        strategy.core.pending_stop = true;
        strategy.core.market_exit_attempts = 50;

        strategy.finalize_market_exit();

        assert!(!strategy.core.is_exiting);
        assert!(!strategy.core.pending_stop);
        assert_eq!(strategy.core.market_exit_attempts, 0);
    }

    #[rstest]
    fn test_market_exit_config_defaults() {
        let config = StrategyConfig::default();

        assert!(!config.manage_stop);
        assert_eq!(config.market_exit_interval_ms, 100);
        assert_eq!(config.market_exit_max_attempts, 100);
    }

    #[rstest]
    fn test_market_exit_with_custom_config() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            manage_stop: true,
            market_exit_interval_ms: 50,
            market_exit_max_attempts: 200,
            ..Default::default()
        };
        let strategy = TestStrategy::new(config);

        assert!(strategy.core.config.manage_stop);
        assert_eq!(strategy.core.config.market_exit_interval_ms, 50);
        assert_eq!(strategy.core.config.market_exit_max_attempts, 200);
    }

    #[derive(Debug)]
    struct MarketExitHookTrackingStrategy {
        core: StrategyCore,
        on_market_exit_called: bool,
        post_market_exit_called: bool,
        cancels_exit: bool,
        flips_reduce_only: bool,
    }

    impl MarketExitHookTrackingStrategy {
        fn new(config: StrategyConfig) -> Self {
            Self {
                core: StrategyCore::new(config),
                on_market_exit_called: false,
                post_market_exit_called: false,
                cancels_exit: false,
                flips_reduce_only: false,
            }
        }
    }

    impl DataActor for MarketExitHookTrackingStrategy {}

    nautilus_strategy!(MarketExitHookTrackingStrategy, {
        fn on_market_exit(&mut self) {
            self.on_market_exit_called = true;

            if self.cancels_exit {
                self.cancel_market_exit();
            }

            if self.flips_reduce_only {
                let config = &mut self.core.config;
                config.market_exit_reduce_only = !config.market_exit_reduce_only;
            }
        }

        fn post_market_exit(&mut self) {
            self.post_market_exit_called = true;
        }
    });

    #[rstest]
    fn test_market_exit_calls_on_market_exit_hook() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        let mut strategy = MarketExitHookTrackingStrategy::new(config);

        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(trader_id, clock, cache, portfolio)
            .unwrap();
        strategy.initialize().unwrap();
        strategy.start().unwrap();

        let _ = strategy.market_exit();

        assert!(strategy.on_market_exit_called);
    }

    #[rstest]
    #[case::market_exit(false)]
    #[case::managed_stop(true)]
    fn test_exit_ends_when_its_hook_cancels_it(#[case] manage_stop: bool) {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_stop,
            ..Default::default()
        };

        let mut strategy = MarketExitHookTrackingStrategy::new(config);
        strategy.cancels_exit = true;

        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(trader_id, clock.clone(), cache, portfolio)
            .unwrap();
        strategy.initialize().unwrap();
        strategy.start().unwrap();

        // A managed stop starts the exit, then proceeds because no exit remains to wait for
        let proceeds = if manage_stop {
            Strategy::stop(&mut strategy)
        } else {
            strategy.market_exit().unwrap();
            true
        };

        let timer_name = strategy.core.market_exit_timer_name;
        let has_exit_timer = clock.borrow().timer_names().contains(&timer_name.as_str());
        assert!(strategy.on_market_exit_called);
        assert!(proceeds);
        assert!(!strategy.core.is_exiting);
        assert!(!strategy.core.pending_stop);
        assert!(!has_exit_timer);
    }

    #[rstest]
    fn test_market_exit_orders_use_the_config_from_before_the_hook() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        let reduce_only = config.market_exit_reduce_only;

        let mut strategy = MarketExitHookTrackingStrategy::new(config);
        strategy.flips_reduce_only = true;

        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(trader_id, clock, cache.clone(), portfolio)
            .unwrap();
        strategy.initialize().unwrap();
        strategy.start().unwrap();

        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();
        let fill = OrderFilledSpec::builder()
            .strategy_id(strategy.core.strategy_id().unwrap())
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-EXIT-001"))
            .position_id(PositionId::from("P-EXIT-001"))
            .last_qty(Quantity::from(1))
            .last_px(Price::from("10000.00"))
            .currency(instrument.quote_currency())
            .commission(Money::zero(instrument.quote_currency()))
            .build();
        let position = Position::new(&instrument, fill);
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );

        strategy.market_exit().unwrap();

        let close_orders: Vec<_> = messages
            .get_messages()
            .iter()
            .filter_map(|message| match message {
                TradingCommand::SubmitOrder(command) => Some(command.order_init.reduce_only),
                _ => None,
            })
            .collect();

        assert_ne!(strategy.core.config.market_exit_reduce_only, reduce_only);
        assert_eq!(close_orders, [reduce_only]);
    }

    type ApiHandler<T> = Box<dyn Fn(&mut dyn FnMut(&RefCell<T>))>;

    struct DelegatingStrategy {
        host: Rc<RefCell<MarketExitHookTrackingStrategy>>,
        clock: Rc<RefCell<VirtualClock>>,
        order_handler: ApiHandler<OrderFactory>,
        portfolio_handler: ApiHandler<Portfolio>,
        exits_in_hook: Vec<(bool, usize)>,
        cancels_exit: bool,
    }

    impl DelegatingStrategy {
        fn new(host: MarketExitHookTrackingStrategy, clock: Rc<RefCell<VirtualClock>>) -> Self {
            let host = Rc::new(RefCell::new(host));
            let order_host = host.clone();
            let portfolio_host = host.clone();

            Self {
                host,
                clock,
                order_handler: Box::new(move |operation| {
                    operation(&order_host.borrow().order_factory_rc());
                }),
                portfolio_handler: Box::new(move |operation| {
                    operation(&portfolio_host.borrow().portfolio_rc());
                }),
                exits_in_hook: Vec::new(),
                cancels_exit: false,
            }
        }
    }

    impl DataActor for DelegatingStrategy {}

    impl Strategy for DelegatingStrategy {
        fn on_market_exit(&mut self) {
            let exit = (self.is_exiting(), self.clock.borrow().timer_count());
            self.exits_in_hook.push(exit);

            if self.cancels_exit {
                self.cancel_market_exit();
                return;
            }

            self.market_exit().unwrap();

            let mut host = self.host.borrow_mut();
            host.core.config.market_exit_reduce_only = true;
            host.core.config.market_exit_time_in_force = TimeInForce::Fok;
        }
    }

    impl StrategyMarketExitBinding for DelegatingStrategy {
        fn binding_is_exiting(&self) -> bool {
            self.host.borrow().is_exiting()
        }

        fn binding_begin_market_exit(&mut self) -> anyhow::Result<Option<ExitOrders>> {
            self.host.borrow_mut().binding_begin_market_exit()
        }

        fn binding_complete_market_exit(&mut self, orders: ExitOrders) -> anyhow::Result<()> {
            self.host.borrow_mut().binding_complete_market_exit(orders)
        }

        fn binding_cancel_market_exit(&mut self) {
            self.host.borrow_mut().binding_cancel_market_exit();
        }

        fn binding_begin_stop(&mut self) -> StopStep {
            self.host.borrow_mut().binding_begin_stop()
        }

        fn binding_complete_stop(&mut self, result: anyhow::Result<()>) -> bool {
            self.host.borrow_mut().binding_complete_stop(result)
        }
    }

    impl StrategyIdentityBinding for DelegatingStrategy {
        fn binding_strategy_id(&self) -> Option<StrategyId> {
            self.host.borrow().strategy_id()
        }
    }

    impl StrategyOrderFactoryBinding for DelegatingStrategy {
        fn binding_order(&self) -> OrderApi<'_> {
            OrderApi::from_handler(&self.order_handler)
        }
    }

    impl StrategyPortfolioBinding for DelegatingStrategy {
        fn binding_portfolio(&self) -> PortfolioApi<'_> {
            PortfolioApi::from_handler(&self.portfolio_handler)
        }
    }

    impl StrategyOrderListBinding for DelegatingStrategy {
        fn binding_submit_order_list(
            &mut self,
            orders: Vec<OrderAny>,
            position_id: Option<PositionId>,
            client_id: Option<ClientId>,
            params: Option<Params>,
        ) -> anyhow::Result<()> {
            self.host
                .borrow_mut()
                .submit_order_list(orders, position_id, client_id, params)
        }
    }

    impl StrategyGtdBinding for DelegatingStrategy {
        fn binding_cancel_gtd_expiry(&mut self, client_order_id: &ClientOrderId) {
            self.host.borrow_mut().cancel_gtd_expiry(client_order_id);
        }
    }

    fn create_delegating_strategy(config: StrategyConfig) -> DelegatingStrategy {
        let mut host = MarketExitHookTrackingStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            ..config
        });

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        host.core
            .register(
                TraderId::from("TRADER-001"),
                clock.clone(),
                cache,
                portfolio,
            )
            .unwrap();
        host.initialize().unwrap();
        host.start().unwrap();

        DelegatingStrategy::new(host, clock)
    }

    #[rstest]
    #[case::market_exit(false)]
    #[case::managed_stop(true)]
    fn test_core_free_exit_runs_the_author_hook_between_native_steps(#[case] manage_stop: bool) {
        let mut strategy = create_delegating_strategy(StrategyConfig {
            manage_stop,
            market_exit_reduce_only: false,
            market_exit_time_in_force: TimeInForce::Ioc,
            ..Default::default()
        });

        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let fill = OrderFilledSpec::builder()
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(instrument.id())
            .position_id(PositionId::from("P-EXIT-001"))
            .last_qty(Quantity::from(1))
            .last_px(Price::from("10000.00"))
            .currency(instrument.quote_currency())
            .commission(Money::zero(instrument.quote_currency()))
            .build();
        let position = Position::new(&instrument, fill);

        {
            let cache = strategy.host.borrow().core.cache_rc();
            let mut cache = cache.borrow_mut();
            cache.add_instrument(instrument).unwrap();
            cache.add_position(&position, OmsType::Hedging).unwrap();
        }

        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );

        let proceeds = if manage_stop {
            strategy.stop()
        } else {
            strategy.market_exit().unwrap();
            false
        };

        let close_orders: Vec<_> = messages
            .get_messages()
            .iter()
            .filter_map(|message| match message {
                TradingCommand::SubmitOrder(command) => Some((
                    command.position_id,
                    command.order_init.time_in_force,
                    command.order_init.reduce_only,
                )),
                _ => None,
            })
            .collect();

        let host = strategy.host.borrow();
        assert_eq!(strategy.exits_in_hook, [(true, 0)]);
        assert!(!host.on_market_exit_called);
        assert_eq!(close_orders, [(Some(position.id), TimeInForce::Ioc, false)]);
        assert!(!proceeds);
        assert!(strategy.is_exiting());
        assert_eq!(host.core.pending_stop, manage_stop);
        assert_eq!(
            strategy.clock.borrow().timer_names(),
            [host.core.market_exit_timer_name.as_str()]
        );
    }

    #[rstest]
    #[case::market_exit(false)]
    #[case::managed_stop(true)]
    fn test_core_free_exit_ends_when_its_hook_cancels_it(#[case] manage_stop: bool) {
        let mut strategy = create_delegating_strategy(StrategyConfig {
            manage_stop,
            ..Default::default()
        });

        strategy.cancels_exit = true;

        let proceeds = if manage_stop {
            strategy.stop()
        } else {
            strategy.market_exit().unwrap();
            true
        };

        assert_eq!(strategy.exits_in_hook, [(true, 0)]);
        assert!(proceeds);
        assert!(!strategy.is_exiting());
        assert!(!strategy.host.borrow().core.pending_stop);
        assert_eq!(strategy.clock.borrow().timer_count(), 0);
    }

    #[rstest]
    fn test_core_free_unmanaged_stop_proceeds_without_an_exit() {
        let mut strategy = create_delegating_strategy(StrategyConfig::default());

        let proceeds = strategy.stop();

        assert!(proceeds);
        assert!(!strategy.is_exiting());
        assert_eq!(strategy.exits_in_hook, []);
        assert_eq!(strategy.clock.borrow().timer_count(), 0);
    }

    #[rstest]
    fn test_core_free_exit_returns_the_native_error_before_the_hook() {
        let mut strategy = DelegatingStrategy::new(
            MarketExitHookTrackingStrategy::new(StrategyConfig::default()),
            Rc::new(RefCell::new(VirtualClock::new())),
        );

        let error = strategy.market_exit().unwrap_err();

        assert_eq!(
            error.to_string(),
            "Strategy not registered: strategy_id is not set"
        );
        assert_eq!(strategy.exits_in_hook, []);
    }

    #[rstest]
    fn test_core_free_order_list_keeps_one_native_gtd_timer_per_order() {
        let mut strategy = create_delegating_strategy(StrategyConfig {
            manage_gtd_expiry: true,
            ..Default::default()
        });

        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );

        let limit = || {
            strategy
                .order()
                .limit()
                .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from(1))
                .price(Price::from("10000.00"))
                .time_in_force(TimeInForce::Gtd)
                .expire_time(UnixNanos::from(1_000))
                .call()
        };

        let orders = vec![limit(), limit()];
        let timer_names: Vec<_> = orders
            .iter()
            .map(|order| format!("GTD-EXPIRY:{}", order.client_order_id()))
            .collect();
        let canceled_id = orders[0].client_order_id();

        strategy
            .submit_order_list(orders, None, None, None)
            .unwrap();
        let mut timers_submitted: Vec<_> = strategy
            .clock
            .borrow()
            .timer_names()
            .into_iter()
            .map(ToString::to_string)
            .collect();
        timers_submitted.sort();
        strategy.cancel_gtd_expiry(&canceled_id);

        assert_eq!(strategy.strategy_id(), Some(StrategyId::from("TEST-001")));
        assert_eq!(messages.get_messages().len(), 1);
        assert_eq!(timers_submitted, timer_names);
        assert_eq!(
            strategy.clock.borrow().timer_names(),
            [timer_names[1].as_str()]
        );
        assert!(!strategy.portfolio().is_initialized());
    }

    #[rstest]
    fn test_facades_release_the_strategy_borrow_after_last_use() {
        let mut strategy = create_delegating_strategy(StrategyConfig::default());
        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );

        let portfolio = strategy.portfolio();
        let initialized = portfolio.is_initialized();
        strategy
            .submit_order_list(
                vec![
                    strategy
                        .order()
                        .market()
                        .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                        .order_side(OrderSide::Buy)
                        .quantity(Quantity::from(1))
                        .call(),
                ],
                None,
                None,
                None,
            )
            .unwrap();
        strategy
            .submit_order_list_with(vec![
                strategy
                    .order()
                    .market()
                    .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
                    .order_side(OrderSide::Buy)
                    .quantity(Quantity::from(1))
                    .call(),
            ])
            .call()
            .unwrap();

        assert!(!initialized);
        assert_eq!(messages.get_messages().len(), 2);
    }

    #[derive(Debug)]
    struct CommandOverrideStrategy {
        core: StrategyCore,
        canceled: Vec<ClientOrderId>,
        modified: Vec<(ClientOrderId, Option<Quantity>)>,
        submitted: Vec<Option<PositionId>>,
    }

    impl DataActor for CommandOverrideStrategy {}

    nautilus_strategy!(CommandOverrideStrategy, {
        fn cancel_order(
            &mut self,
            client_order_id: ClientOrderId,
            _client_id: Option<ClientId>,
            _params: Option<Params>,
        ) -> anyhow::Result<()> {
            self.canceled.push(client_order_id);
            Ok(())
        }

        fn modify_order(
            &mut self,
            client_order_id: ClientOrderId,
            quantity: Option<Quantity>,
            _price: Option<Price>,
            _trigger_price: Option<Price>,
            _client_id: Option<ClientId>,
            _params: Option<Params>,
        ) -> anyhow::Result<()> {
            self.modified.push((client_order_id, quantity));
            Ok(())
        }

        fn submit_order(
            &mut self,
            _order: OrderAny,
            position_id: Option<PositionId>,
            _client_id: Option<ClientId>,
            _params: Option<Params>,
        ) -> anyhow::Result<()> {
            self.submitted.push(position_id);
            Ok(())
        }
    });

    #[rstest]
    fn test_native_bulk_operations_bypass_overridden_commands() {
        let mut strategy = CommandOverrideStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("TEST-001")),
                order_id_tag: Some("001".to_string()),
                ..Default::default()
            }),
            canceled: Vec::new(),
            modified: Vec::new(),
            submitted: Vec::new(),
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(
                TraderId::from("TRADER-001"),
                clock,
                cache.clone(),
                portfolio,
            )
            .unwrap();

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-OVERRIDE-001"))
            .quantity(Quantity::from(1))
            .build();
        let direct_order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from("O-DIRECT-001"))
            .quantity(Quantity::from(1))
            .build();
        let fill = OrderFilledSpec::builder()
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(instrument.id())
            .position_id(PositionId::from("P-OVERRIDE-001"))
            .last_qty(Quantity::from(1))
            .currency(instrument.quote_currency())
            .commission(Money::zero(instrument.quote_currency()))
            .build();
        let position = Position::new(&instrument, fill);

        {
            let mut cache = cache.borrow_mut();
            cache.add_instrument(instrument.clone()).unwrap();
            cache.add_order(order.clone(), None, None, false).unwrap();
            cache.add_position(&position, OmsType::Hedging).unwrap();
        }

        strategy
            .cancel_all_orders(instrument.id(), None, None, true, None)
            .unwrap();
        strategy
            .close_position(&position, None, None, None, None, None, None)
            .unwrap();
        strategy
            .close_all_positions(instrument.id(), None, None, None, None, None, None, None)
            .unwrap();

        assert!(strategy.canceled.is_empty());
        assert!(strategy.submitted.is_empty());
        assert_eq!(exec_messages.get_messages().len(), 1);
        assert_eq!(risk_messages.get_messages().len(), 2);

        strategy
            .cancel_order(order.client_order_id(), None, None)
            .unwrap();
        strategy
            .submit_order(direct_order, Some(position.id), None, None)
            .unwrap();

        assert_eq!(strategy.canceled, [order.client_order_id()]);
        assert_eq!(strategy.submitted, [Some(position.id)]);

        let gtd_timer = Ustr::from(&format!("GTD-EXPIRY:{}", order.client_order_id()));
        strategy
            .core
            .gtd_timers
            .insert(order.client_order_id(), gtd_timer);
        let gtd_event_id = UUID4::new();
        strategy.expire_gtd_order(TimeEvent::new(
            gtd_timer,
            gtd_event_id,
            UnixNanos::from(10),
            UnixNanos::from(10),
        ));
        let manager_cause = UUID4::new();
        strategy.dispatch_manager_actions(
            vec![
                OrderManagerAction::CancelLocal(order.clone()),
                OrderManagerAction::ModifyLocalQuantity {
                    order: order.clone(),
                    quantity: Quantity::from(2),
                },
            ],
            Some(manager_cause),
        );

        assert_eq!(strategy.canceled, [order.client_order_id()]);
        assert!(strategy.modified.is_empty());

        let exec_cmds = exec_messages.get_messages();
        assert_eq!(exec_cmds.len(), 3);

        match &exec_cmds[1] {
            TradingCommand::CancelOrder(cmd) => assert_eq!(cmd.causation_id, Some(gtd_event_id)),
            other => panic!("Expected CancelOrder, was {other:?}"),
        }

        match &exec_cmds[2] {
            TradingCommand::CancelOrder(cmd) => assert_eq!(cmd.causation_id, Some(manager_cause)),
            other => panic!("Expected CancelOrder, was {other:?}"),
        }

        let risk_cmds = risk_messages.get_messages();
        assert_eq!(risk_cmds.len(), 3);

        match &risk_cmds[2] {
            TradingCommand::ModifyOrder(cmd) => assert_eq!(cmd.causation_id, Some(manager_cause)),
            other => panic!("Expected ModifyOrder, was {other:?}"),
        }
    }

    #[rstest]
    fn test_finalize_market_exit_calls_post_market_exit_hook() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        let mut strategy = MarketExitHookTrackingStrategy::new(config);

        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));
        strategy
            .core
            .register(trader_id, clock, cache, portfolio)
            .unwrap();

        strategy.core.is_exiting = true;
        strategy.finalize_market_exit();

        assert!(strategy.post_market_exit_called);
    }

    #[derive(Debug)]
    struct FailingPostExitStrategy {
        core: StrategyCore,
    }

    impl FailingPostExitStrategy {
        fn new(config: StrategyConfig) -> Self {
            Self {
                core: StrategyCore::new(config),
            }
        }
    }

    impl DataActor for FailingPostExitStrategy {}

    nautilus_strategy!(FailingPostExitStrategy, {
        fn post_market_exit(&mut self) {
            panic!("Simulated error in post_market_exit");
        }
    });

    #[rstest]
    fn test_finalize_market_exit_handles_hook_panic() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        let mut strategy = FailingPostExitStrategy::new(config);

        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));
        strategy
            .core
            .register(trader_id, clock, cache, portfolio)
            .unwrap();

        strategy.core.is_exiting = true;
        strategy.core.pending_stop = true;

        // This should not panic - it should catch the panic in post_market_exit
        strategy.finalize_market_exit();

        // State should still be reset
        assert!(!strategy.core.is_exiting);
        assert!(!strategy.core.pending_stop);
    }

    #[rstest]
    fn test_check_market_exit_increments_attempts_before_finalizing() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        strategy.core.is_exiting = true;
        assert_eq!(strategy.core.market_exit_attempts, 0);

        let event = TimeEvent::new(
            Ustr::from("MARKET_EXIT_CHECK:TEST-001"),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );
        strategy.check_market_exit(event);

        // With no orders/positions, check_market_exit will finalize immediately
        // which resets attempts to 0. This is correct behavior.
        // The attempt WAS incremented to 1 during the check, then reset on finalize.
        assert!(!strategy.core.is_exiting);
        assert_eq!(strategy.core.market_exit_attempts, 0);
    }

    #[rstest]
    fn test_route_time_event_is_idempotent_when_callback_forwards() {
        let mut strategy = TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            ..Default::default()
        });
        register_strategy(&mut strategy);

        let order = make_accepted_limit_order("O-PRESENT");
        add_order_to_cache(&strategy, &order);
        strategy.core.cache_rc().borrow_mut().build_index();
        strategy.core.is_exiting = true;
        let event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        route_time_event(&mut strategy, &event);
        Strategy::on_time_event(&mut strategy, &event).unwrap();

        assert!(strategy.core.is_exiting);
        assert_eq!(strategy.core.market_exit_attempts, 1);
        assert_eq!(
            strategy.core.managed_time_event_last_id,
            Some(event.event_id)
        );
    }

    #[rstest]
    fn test_route_time_event_bypasses_overridden_managed_handlers_and_deduplicates() {
        let mut strategy = TimerOverrideStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(StrategyId::from("TEST-001")),
                manage_gtd_expiry: true,
                ..Default::default()
            }),
            gtd_expiries: 0,
            market_exit_checks: 0,
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(
                TraderId::from("TRADER-001"),
                clock,
                cache.clone(),
                portfolio,
            )
            .unwrap();

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let open_order = make_accepted_limit_order("O-EXIT-OPEN");
        let client_order_id = ClientOrderId::from("O-GTD-001");
        let gtd_order = make_accepted_limit_order("O-GTD-001");

        {
            let mut cache = cache.borrow_mut();
            cache.add_order(open_order, None, None, false).unwrap();
            cache.add_order(gtd_order, None, None, false).unwrap();
            cache.build_index();
        }

        strategy.core.is_exiting = true;

        let market_event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        route_time_event(&mut strategy, &market_event);
        DataActor::on_time_event(&mut strategy, &market_event).unwrap();

        assert_eq!(strategy.market_exit_checks, 0);
        assert_eq!(strategy.core.market_exit_attempts, 1);
        assert!(strategy.core.is_exiting);

        let gtd_timer_name = Ustr::from("GTD-EXPIRY:O-GTD-001");
        strategy
            .core
            .gtd_timers
            .insert(client_order_id, gtd_timer_name);
        let gtd_event = TimeEvent::new(
            gtd_timer_name,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        route_time_event(&mut strategy, &gtd_event);
        DataActor::on_time_event(&mut strategy, &gtd_event).unwrap();

        assert_eq!(strategy.gtd_expiries, 0);
        assert!(!strategy.core.gtd_timers.contains_key(&client_order_id));
        assert_eq!(exec_messages.get_messages().len(), 1);
        assert_eq!(
            strategy.core.managed_time_event_last_id,
            Some(gtd_event.event_id)
        );
    }

    #[rstest]
    fn test_route_time_event_ignores_unowned_market_exit_timer() {
        let mut strategy = TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            ..Default::default()
        });
        register_strategy(&mut strategy);

        let order = make_accepted_limit_order("O-PRESENT");
        add_order_to_cache(&strategy, &order);
        strategy.core.cache_rc().borrow_mut().build_index();
        strategy.core.is_exiting = true;
        let event = TimeEvent::new(
            Ustr::from("MARKET_EXIT_CHECK:OTHER-001"),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        route_time_event(&mut strategy, &event);

        assert!(strategy.core.is_exiting);
        assert_eq!(strategy.core.market_exit_attempts, 0);
        assert_eq!(strategy.core.managed_time_event_last_id, None);
    }

    #[rstest]
    #[case(OrderStatus::Accepted)]
    #[case(OrderStatus::Submitted)]
    fn test_check_market_exit_waits_for_open_or_inflight_order(#[case] status: OrderStatus) {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-EXIT-WORKING"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(3))
            .price(Price::from("50002.00"))
            .build();
        let account_id = AccountId::from("ACC-001");
        order
            .apply(TestOrderEventStubs::submitted(&order, account_id))
            .unwrap();

        if status == OrderStatus::Accepted {
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    VenueOrderId::from("V-EXIT-WORKING"),
                ))
                .unwrap();
        }

        add_order_to_cache(&strategy, &order);
        strategy.core.cache_rc().borrow_mut().build_index();
        strategy.core.is_exiting = true;

        let event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            0.into(),
            0.into(),
        );

        strategy.check_market_exit(event);

        assert!(strategy.is_exiting());
        assert_eq!(strategy.core.market_exit_attempts, 1);
        assert_eq!(strategy.state(), ComponentState::Running);
        assert_eq!(
            strategy
                .cache()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            status
        );

        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&make_canceled(order.client_order_id()))
            .unwrap();

        let event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            0.into(),
            0.into(),
        );
        strategy.check_market_exit(event);

        assert!(!strategy.is_exiting());
        assert_eq!(strategy.core.market_exit_attempts, 0);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_check_market_exit_finalizes_when_max_attempts_reached(#[case] pending_stop: bool) {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            market_exit_max_attempts: 3,
            ..Default::default()
        };
        let mut strategy = TestStrategy::new(config);
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .client_order_id(ClientOrderId::from("O-EXIT-MAX-LOCAL"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from(3))
            .build();
        add_order_to_cache(&strategy, &order);

        strategy.core.is_exiting = true;
        strategy.core.pending_stop = pending_stop;
        strategy.core.market_exit_attempts = 2; // One below max

        let event = TimeEvent::new(
            Ustr::from("MARKET_EXIT_CHECK:TEST-001"),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );
        strategy.check_market_exit(event);

        // Should have finalized since attempts >= max_attempts
        assert!(!strategy.core.is_exiting);
        assert!(!strategy.core.pending_stop);
        assert_eq!(strategy.core.market_exit_attempts, 0);
        assert_eq!(
            strategy.state(),
            if pending_stop {
                ComponentState::Stopped
            } else {
                ComponentState::Running
            }
        );
        assert_eq!(
            strategy
                .cache()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::Initialized
        );
    }

    #[rstest]
    #[case(OrderStatus::Initialized, false)]
    #[case(OrderStatus::Emulated, false)]
    #[case(OrderStatus::Released, false)]
    #[case(OrderStatus::Initialized, true)]
    #[case(OrderStatus::Emulated, true)]
    #[case(OrderStatus::Released, true)]
    fn test_market_exit_cancels_active_local_orders_before_finalizing(
        #[case] status: OrderStatus,
        #[case] manage_stop: bool,
    ) {
        let mut strategy = TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_stop,
            ..Default::default()
        });

        let clock = register_strategy_with_clock(&mut strategy);
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        start_strategy(&mut strategy);
        let (emulator_handler, emulator_messages): (
            _,
            TypedIntoMessageSavingHandler<TradingCommand>,
        ) = get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );
        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let mut order = OrderTestBuilder::new(OrderType::StopMarket)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("TEST-001"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-EXIT-LOCAL"))
            .side(OrderSide::Buy)
            .trigger_price(Price::from("51000.00"))
            .quantity(Quantity::from(2))
            .emulation_trigger(TriggerType::BidAsk)
            .build();

        match status {
            OrderStatus::Emulated => {
                let event = OrderEmulatedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .build();
                order.apply(OrderEventAny::Emulated(event)).unwrap();
                add_order_to_cache(&strategy, &order);
            }
            OrderStatus::Released => {
                let event = OrderReleasedSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .released_price(Price::from("51001.00"))
                    .build();
                order.apply(OrderEventAny::Released(event)).unwrap();
                order.set_emulation_trigger(None);
                add_order_to_cache(&strategy, &order);
            }
            OrderStatus::Initialized => {
                order.set_emulation_trigger(None);
                strategy
                    .submit_order(order.clone(), None, None, None)
                    .unwrap();
            }
            _ => unreachable!(),
        }

        assert_eq!(
            strategy
                .cache()
                .order(&order.client_order_id())
                .unwrap()
                .status(),
            status
        );

        if manage_stop {
            assert!(!Strategy::stop(&mut strategy));
        } else {
            strategy.market_exit().unwrap();
        }

        let event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            0.into(),
            0.into(),
        );
        strategy.check_market_exit(event);

        let emulator_messages = emulator_messages.get_messages();
        let exec_messages = exec_messages.get_messages();
        assert_eq!(emulator_messages.len() + exec_messages.len(), 1);
        let command = emulator_messages
            .iter()
            .chain(&exec_messages)
            .next()
            .unwrap();
        assert!(matches!(command, TradingCommand::CancelOrder(cancel)
            if cancel.client_order_id == order.client_order_id()
                && cancel.instrument_id == order.instrument_id()
                && cancel.strategy_id == order.strategy_id()));
        assert_eq!(
            emulator_messages.len(),
            usize::from(status == OrderStatus::Emulated)
        );
        assert_eq!(
            risk_messages.get_messages().len(),
            usize::from(status == OrderStatus::Initialized)
        );
        assert!(strategy.is_exiting());
        assert_eq!(strategy.core.pending_stop, manage_stop);
        assert_eq!(strategy.state(), ComponentState::Running);
        assert_eq!(strategy.core.market_exit_attempts, 1);

        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&make_canceled(order.client_order_id()))
            .unwrap();

        let event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            0.into(),
            0.into(),
        );
        strategy.check_market_exit(event);

        assert!(!strategy.is_exiting());
        assert!(!strategy.core.pending_stop);
        assert_eq!(strategy.core.market_exit_attempts, 0);
        assert_eq!(
            strategy.state(),
            if manage_stop {
                ComponentState::Stopped
            } else {
                ComponentState::Running
            }
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_market_exit_canceled_emulated_order_cannot_release_to_risk(#[case] manage_stop: bool) {
        let mut strategy = TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_stop,
            ..Default::default()
        });

        let clock = register_strategy_with_clock(&mut strategy);
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        start_strategy(&mut strategy);
        let cache = strategy.core.cache_rc();
        let instrument = currency_pair_btcusdt();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::CurrencyPair(instrument.clone()))
            .unwrap();
        let emulator = Rc::new(RefCell::new(OrderEmulator::new(clock, cache.clone())));
        OrderEmulator::register_msgbus_handlers(&emulator);
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let order_ids = [
            ClientOrderId::from("O-EXIT-EMULATED"),
            ClientOrderId::from("O-SIBLING-EMULATED"),
        ];

        for (client_order_id, strategy_id) in order_ids.into_iter().zip([
            StrategyId::from("TEST-001"),
            StrategyId::from("SIBLING-001"),
        ]) {
            let order = OrderTestBuilder::new(OrderType::StopMarket)
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(strategy_id)
                .instrument_id(instrument.id)
                .client_order_id(client_order_id)
                .side(OrderSide::Buy)
                .trigger_price(Price::from("51000.00"))
                .quantity(Quantity::from(2))
                .emulation_trigger(TriggerType::BidAsk)
                .build();

            if strategy_id == StrategyId::from("TEST-001") {
                strategy.submit_order(order, None, None, None).unwrap();
            } else {
                add_order_to_cache(&strategy, &order);
                let command = make_submit_command(&order);
                emulator
                    .borrow_mut()
                    .execute(TradingCommand::SubmitOrder(command));
            }
        }

        assert_eq!(
            cache.borrow().order(&order_ids[0]).unwrap().status(),
            OrderStatus::Emulated
        );
        assert_eq!(
            cache.borrow().order(&order_ids[1]).unwrap().status(),
            OrderStatus::Emulated
        );
        assert!(risk_messages.get_messages().is_empty());

        if manage_stop {
            assert!(!Strategy::stop(&mut strategy));
        } else {
            strategy.market_exit().unwrap();
        }

        assert!(strategy.is_exiting());
        assert_eq!(
            cache.borrow().order(&order_ids[0]).unwrap().status(),
            OrderStatus::Canceled
        );
        assert_eq!(
            cache.borrow().order(&order_ids[1]).unwrap().status(),
            OrderStatus::Emulated
        );
        assert!(
            !emulator
                .borrow()
                .get_submit_order_commands()
                .contains_key(&order_ids[0])
        );

        let event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            0.into(),
            0.into(),
        );
        strategy.check_market_exit(event);

        assert!(!strategy.is_exiting());
        assert_eq!(
            strategy.state(),
            if manage_stop {
                ComponentState::Stopped
            } else {
                ComponentState::Running
            }
        );

        let quote = QuoteTick::new(
            instrument.id,
            Price::from("51001.00"),
            Price::from("51002.00"),
            Quantity::from(3),
            Quantity::from(4),
            1.into(),
            1.into(),
        );
        emulator.borrow_mut().on_quote_tick(quote);

        assert_eq!(
            cache.borrow().order(&order_ids[0]).unwrap().status(),
            OrderStatus::Canceled
        );
        assert_eq!(
            cache.borrow().order(&order_ids[1]).unwrap().status(),
            OrderStatus::Released
        );
        let commands = risk_messages.get_messages();
        assert_eq!(commands.len(), 1);
        assert!(
            matches!(&commands[0], TradingCommand::SubmitOrder(command) if command.client_order_id == order_ids[1])
        );
    }

    #[rstest]
    fn test_check_market_exit_finalizes_when_no_orders_or_positions() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        strategy.core.is_exiting = true;

        let event = TimeEvent::new(
            Ustr::from("MARKET_EXIT_CHECK:TEST-001"),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );
        strategy.check_market_exit(event);

        // Should have finalized since there are no orders or positions
        assert!(!strategy.core.is_exiting);
    }

    #[rstest]
    fn test_market_exit_timer_name_format() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("MY-STRATEGY-001")),
            ..Default::default()
        };
        let strategy = TestStrategy::new(config);

        assert_eq!(
            strategy.core.market_exit_timer_name,
            "MARKET_EXIT_CHECK:MY-STRATEGY-001"
        );
    }

    #[rstest]
    fn test_reset_market_exit_state() {
        let mut strategy = create_test_strategy();

        strategy.core.is_exiting = true;
        strategy.core.pending_stop = true;
        strategy.core.market_exit_attempts = 50;

        strategy.core.reset_market_exit_state();

        assert!(!strategy.core.is_exiting);
        assert!(!strategy.core.pending_stop);
        assert_eq!(strategy.core.market_exit_attempts, 0);
    }

    #[rstest]
    fn test_cancel_market_exit_resets_state_without_hooks() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        let mut strategy = MarketExitHookTrackingStrategy::new(config);

        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));
        strategy
            .core
            .register(trader_id, clock, cache, portfolio)
            .unwrap();

        // Set up exiting state
        strategy.core.is_exiting = true;
        strategy.core.pending_stop = true;
        strategy.core.market_exit_attempts = 50;

        // Call cancel_market_exit
        strategy.cancel_market_exit();

        // State should be reset
        assert!(!strategy.core.is_exiting);
        assert!(!strategy.core.pending_stop);
        assert_eq!(strategy.core.market_exit_attempts, 0);

        // Hooks should NOT have been called
        assert!(!strategy.on_market_exit_called);
        assert!(!strategy.post_market_exit_called);
    }

    #[rstest]
    fn test_market_exit_returns_early_when_not_running() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);

        // State is not Running (default is PreInitialized)
        assert!(!strategy.is_running());

        let result = strategy.market_exit();

        // Should return Ok but not set is_exiting
        assert!(result.is_ok());
        assert!(!strategy.core.is_exiting);
    }

    #[rstest]
    fn test_stop_with_manage_stop_false_cleans_up_active_exit() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_stop: false,
            ..Default::default()
        };
        let mut strategy = TestStrategy::new(config);
        register_strategy(&mut strategy);

        // Simulate an active market exit
        strategy.core.is_exiting = true;
        strategy.core.market_exit_attempts = 5;

        // Call stop
        let should_proceed = Strategy::stop(&mut strategy);

        // Should clean up state and allow stop to proceed
        assert!(should_proceed);
        assert!(!strategy.core.is_exiting);
        assert_eq!(strategy.core.market_exit_attempts, 0);
    }

    #[rstest]
    fn test_stop_with_manage_stop_true_defers_when_running() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_stop: true,
            ..Default::default()
        };
        let mut strategy = TestStrategy::new(config);

        // Custom setup with a default callback so timer scheduling succeeds
        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        let cache = Rc::new(RefCell::new(Cache::default()));
        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));
        strategy
            .core
            .register(trader_id, clock, cache, portfolio)
            .unwrap();
        strategy.initialize().unwrap();
        strategy.start().unwrap();

        let should_proceed = Strategy::stop(&mut strategy);

        // Should set pending_stop and defer
        assert!(!should_proceed);
        assert!(strategy.core.pending_stop);
    }

    #[rstest]
    fn test_stop_with_manage_stop_true_returns_early_if_pending() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_stop: true,
            ..Default::default()
        };
        let mut strategy = TestStrategy::new(config);
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        strategy.core.pending_stop = true;

        // Call stop again
        let should_proceed = Strategy::stop(&mut strategy);

        // Should return early without changing state
        assert!(!should_proceed);
        assert!(strategy.core.pending_stop);
    }

    #[rstest]
    fn test_stop_with_manage_stop_true_proceeds_when_not_running() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_stop: true,
            ..Default::default()
        };
        let mut strategy = TestStrategy::new(config);
        register_strategy(&mut strategy);

        // State is not Running (default)
        assert!(!strategy.is_running());

        let should_proceed = Strategy::stop(&mut strategy);

        // Should proceed with stop
        assert!(should_proceed);
    }

    #[rstest]
    fn test_finalize_market_exit_stops_strategy_when_pending() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        let mut strategy = TestStrategy::new(config);
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        // Simulate a market exit with pending stop
        strategy.core.is_exiting = true;
        strategy.core.pending_stop = true;

        strategy.finalize_market_exit();

        // Should have transitioned to Stopped
        assert_eq!(strategy.state(), ComponentState::Stopped);
        assert!(!strategy.core.is_exiting);
        assert!(!strategy.core.pending_stop);
    }

    #[rstest]
    fn test_finalize_market_exit_stays_running_when_not_pending() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };
        let mut strategy = TestStrategy::new(config);
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        // Simulate a market exit without pending stop
        strategy.core.is_exiting = true;
        strategy.core.pending_stop = false;

        strategy.finalize_market_exit();

        // Should stay Running
        assert_eq!(strategy.state(), ComponentState::Running);
        assert!(!strategy.core.is_exiting);
    }

    #[rstest]
    fn test_submit_order_denied_during_market_exit_when_not_reduce_only() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        strategy.core.is_exiting = true;

        let (event_handler, event_messages): (_, TypedMessageSavingHandler<OrderEventAny>) =
            get_typed_message_saving_handler(Some(Ustr::from("events.order.denied")));
        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("TEST-001"),
            InstrumentId::from("BTCUSDT.BINANCE"),
            ClientOrderId::from("O-20250208-0001"),
            OrderSide::Buy,
            Quantity::from(100_000),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
            false, // not reduce_only
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));
        let topic = format!("events.order.{}", order.strategy_id());
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);
        let client_order_id = order.client_order_id();
        let result = strategy.submit_order(order.clone(), None, None, None);

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        assert!(result.is_ok());
        let cache = strategy.cache();
        let cached_order = cache.order(&client_order_id).unwrap();
        assert_eq!(cached_order.status(), OrderStatus::Denied);

        let event_messages = event_messages.get_messages();
        assert_eq!(event_messages.len(), 2);
        assert_eq!(
            event_messages[0],
            OrderEventAny::Initialized(order.init_event().clone())
        );
        let OrderEventAny::Denied(denied) = &event_messages[1] else {
            panic!("expected OrderDenied event");
        };

        assert_eq!(
            denied.reason,
            Ustr::from(&OrderDeniedReason::MarketExitInProgress.to_string())
        );
    }

    #[rstest]
    fn test_submit_order_list_denied_during_market_exit_publishes_init_then_denied_events() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        strategy.core.is_exiting = true;
        let reason = Ustr::from(&OrderDeniedReason::MarketExitInProgress.to_string());

        let orders = vec![
            make_initialized_market_order("O-20250208-LIST-DENY-001"),
            make_initialized_market_order("O-20250208-LIST-DENY-002"),
        ];
        let client_order_id1 = orders[0].client_order_id();
        let client_order_id2 = orders[1].client_order_id();
        let cache_rc = strategy.core.cache_rc();
        let timeline = Rc::new(RefCell::new(Vec::new()));
        let event_messages = Rc::new(RefCell::new(Vec::new()));

        let event_handler = {
            let event_messages = event_messages.clone();
            let timeline = timeline.clone();
            TypedHandler::from_with_id("events.order.list_denied", move |event: &OrderEventAny| {
                match event {
                    OrderEventAny::Initialized(e) if e.client_order_id == client_order_id1 => {
                        assert!(cache_rc.borrow().order_exists(&client_order_id1));
                        timeline.borrow_mut().push("init1");
                    }
                    OrderEventAny::Initialized(e) if e.client_order_id == client_order_id2 => {
                        assert!(cache_rc.borrow().order_exists(&client_order_id2));
                        timeline.borrow_mut().push("init2");
                    }
                    OrderEventAny::Denied(e) if e.client_order_id == client_order_id1 => {
                        assert_eq!(e.reason, reason);
                        let cache = cache_rc.borrow();
                        let cached_order = cache.order(&client_order_id1).unwrap();
                        assert_eq!(cached_order.status(), OrderStatus::Denied);
                        timeline.borrow_mut().push("denied1");
                    }
                    OrderEventAny::Denied(e) if e.client_order_id == client_order_id2 => {
                        assert_eq!(e.reason, reason);
                        let cache = cache_rc.borrow();
                        let cached_order = cache.order(&client_order_id2).unwrap();
                        assert_eq!(cached_order.status(), OrderStatus::Denied);
                        timeline.borrow_mut().push("denied2");
                    }
                    _ => panic!("unexpected order event {event:?}"),
                }
                event_messages.borrow_mut().push(event.clone());
            })
        };
        let risk_handler = {
            let timeline = timeline.clone();
            TypedIntoHandler::from_with_id(
                "RiskEngine.queue_execute",
                move |_command: TradingCommand| {
                    timeline.borrow_mut().push("command");
                },
            )
        };
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let topic = format!("events.order.{}", orders[0].strategy_id());
        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);
        let result = strategy.submit_order_list(orders.clone(), None, None, None);

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        assert!(result.is_ok());

        let cache = strategy.cache();
        let cached_order1 = cache.order(&client_order_id1).unwrap();
        let cached_order2 = cache.order(&client_order_id2).unwrap();
        assert_eq!(cached_order1.status(), OrderStatus::Denied);
        assert_eq!(cached_order2.status(), OrderStatus::Denied);

        let event_messages = event_messages.borrow();
        assert_eq!(event_messages.len(), 4);
        assert_eq!(
            event_messages[0],
            OrderEventAny::Initialized(orders[0].init_event().clone())
        );
        assert!(matches!(
            &event_messages[1],
            OrderEventAny::Denied(e)
                if e.client_order_id == client_order_id1 && e.reason == reason
        ));
        assert_eq!(
            event_messages[2],
            OrderEventAny::Initialized(orders[1].init_event().clone())
        );
        assert!(matches!(
            &event_messages[3],
            OrderEventAny::Denied(e)
                if e.client_order_id == client_order_id2 && e.reason == reason
        ));
        assert_eq!(
            timeline.borrow().as_slice(),
            &["init1", "denied1", "init2", "denied2"]
        );
    }

    #[rstest]
    fn test_submit_order_list_market_exit_rejects_non_initialized_without_events() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        strategy.core.is_exiting = true;

        let order = make_accepted_market_order("O-20250208-LIST-DENY-ACCEPTED");
        let topic = format!("events.order.{}", order.strategy_id());
        let (event_handler, event_messages): (_, TypedMessageSavingHandler<OrderEventAny>) =
            get_typed_message_saving_handler(Some(Ustr::from("events.order.list_invalid")));

        msgbus::subscribe_order_events(topic.clone().into(), event_handler.clone(), None);
        let result = strategy.submit_order_list(vec![order], None, None, None);

        msgbus::unsubscribe_order_events(topic.into(), &event_handler);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("expected INITIALIZED")
        );
        assert!(event_messages.get_messages().is_empty());
    }

    #[rstest]
    fn test_submit_order_list_rejects_mixed_venues_with_friendly_error() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);

        let binance_order = make_initialized_market_order("O-MIXED-VENUE-001");
        let bybit_order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("TEST-001"),
            InstrumentId::from("BTCUSDT.BYBIT"),
            ClientOrderId::from("O-MIXED-VENUE-002"),
            OrderSide::Buy,
            Quantity::from(100_000),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));

        let result = strategy.submit_order_list(vec![binance_order, bybit_order], None, None, None);

        let err = result.unwrap_err();
        let msg = err.to_string();
        assert!(
            msg.contains("OrderList denied: orders must share the same venue"),
            "unexpected error: {msg}",
        );
        assert!(msg.contains("BINANCE"), "expected BINANCE in error: {msg}");
        assert!(msg.contains("BYBIT"), "expected BYBIT in error: {msg}");
    }

    #[rstest]
    fn test_submit_order_allowed_during_market_exit_when_reduce_only() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        strategy.core.is_exiting = true;

        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("TEST-001"),
            InstrumentId::from("BTCUSDT.BINANCE"),
            ClientOrderId::from("O-20250208-0001"),
            OrderSide::Buy,
            Quantity::from(100_000),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
            true, // reduce_only
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        ));
        let client_order_id = order.client_order_id();
        let result = strategy.submit_order(order, None, None, None);

        assert!(result.is_ok());
        let cache = strategy.cache();
        let cached_order = cache.order(&client_order_id).unwrap();
        assert_ne!(cached_order.status(), OrderStatus::Denied);
    }

    #[rstest]
    fn test_submit_order_allowed_during_market_exit_when_tagged() {
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        start_strategy(&mut strategy);
        strategy.core.is_exiting = true;

        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("TEST-001"),
            InstrumentId::from("BTCUSDT.BINANCE"),
            ClientOrderId::from("O-20250208-0002"),
            OrderSide::Buy,
            Quantity::from(100_000),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
            false, // not reduce_only
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            Some(vec![Ustr::from("MARKET_EXIT")]),
        ));
        let client_order_id = order.client_order_id();
        let result = strategy.submit_order(order, None, None, None);

        assert!(result.is_ok());
        let cache = strategy.cache();
        let cached_order = cache.order(&client_order_id).unwrap();
        assert_ne!(cached_order.status(), OrderStatus::Denied);
    }

    #[derive(Debug)]
    struct MacroTestSimple {
        core: StrategyCore,
    }

    nautilus_strategy!(MacroTestSimple);

    impl DataActor for MacroTestSimple {}

    #[derive(Debug)]
    struct MacroTestWithHooks {
        core: StrategyCore,
        start_trace: Vec<&'static str>,
        start_fails: bool,
    }

    nautilus_strategy!(MacroTestWithHooks, {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.start_trace.push("strategy");
            anyhow::ensure!(!self.start_fails, "Strategy start failed");
            Ok(())
        }

        fn on_order_rejected(&mut self, _event: OrderRejected) {}
    });

    impl DataActor for MacroTestWithHooks {
        fn on_start(&mut self) -> anyhow::Result<()> {
            self.start_trace.push("actor");
            Ok(())
        }
    }

    #[rstest]
    #[case::success(false)]
    #[case::failure(true)]
    fn test_component_start_dispatches_strategy_before_actor(#[case] start_fails: bool) {
        let mut strategy = MacroTestWithHooks {
            core: create_test_strategy().core,
            start_trace: Vec::new(),
            start_fails,
        };

        strategy.initialize().unwrap();

        let result = Component::start(&mut strategy);

        if start_fails {
            assert_eq!(result.unwrap_err().to_string(), "Strategy start failed");
            assert_eq!(strategy.state(), ComponentState::Starting);
            assert_eq!(strategy.start_trace, vec!["strategy"]);
        } else {
            result.unwrap();
            assert_eq!(strategy.state(), ComponentState::Running);
            assert_eq!(strategy.start_trace, vec!["strategy", "actor"]);
        }
    }

    #[derive(Debug)]
    struct MacroTestCustomField {
        inner: StrategyCore,
    }

    nautilus_strategy!(MacroTestCustomField, inner, {
        fn external_order_instrument_ids(&self) -> Option<Vec<InstrumentId>> {
            None
        }
    });

    impl DataActor for MacroTestCustomField {}

    #[rstest]
    fn test_strategy_behavior_does_not_require_native_core_access() {
        fn assert_strategy<T: Strategy + DataActor>() {}

        assert_strategy::<CoreFreeStrategy>();

        let mut strategy = CoreFreeStrategy { started: false };
        DataActor::on_start(&mut strategy).unwrap();

        assert!(strategy.started);
    }

    #[rstest]
    fn test_nautilus_strategy_macro_forms() {
        let config = StrategyConfig {
            strategy_id: Some(StrategyId::from("MACRO-001")),
            order_id_tag: Some("001".to_string()),
            ..Default::default()
        };

        let simple = MacroTestSimple {
            core: StrategyCore::new(config.clone()),
        };
        assert_eq!(simple.strategy_id(), config.strategy_id);
        assert_eq!(simple.config().order_id_tag, config.order_id_tag);
        assert_eq!(simple.actor_id(), ActorId::from("MACRO-001"));

        let hooks = MacroTestWithHooks {
            core: StrategyCore::new(config.clone()),
            start_trace: Vec::new(),
            start_fails: false,
        };
        assert_eq!(hooks.strategy_id(), config.strategy_id);
        assert_eq!(hooks.config().order_id_tag, config.order_id_tag);
        assert_eq!(hooks.actor_id(), ActorId::from("MACRO-001"));

        let custom = MacroTestCustomField {
            inner: StrategyCore::new(config.clone()),
        };
        assert_eq!(custom.strategy_id(), config.strategy_id);
        assert_eq!(custom.config().order_id_tag, config.order_id_tag);
        assert_eq!(custom.actor_id(), ActorId::from("MACRO-001"));
        assert!(custom.external_order_instrument_ids().is_none());
    }

    #[rstest]
    fn test_cancel_all_orders_returns_all_errors_without_logging() {
        let _guard = init_logging(
            TraderId::from("TRADER-001"),
            UUID4::new(),
            LoggerConfig::default(),
            FileWriterConfig::default(),
        )
        .unwrap();
        let mut strategy = create_test_strategy();
        register_strategy(&mut strategy);
        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            handler,
        );
        let mut first = make_accepted_market_order("O-CANCEL-001");
        let mut second = make_accepted_market_order("O-CANCEL-002");
        for order in [&mut first, &mut second] {
            let OrderAny::Market(order) = order else {
                unreachable!()
            };

            order.account_id = None;
        }

        let third = make_accepted_market_order("O-CANCEL-003");
        for order in [&first, &second, &third] {
            add_order_to_cache(&strategy, order);
        }

        strategy.core.cache_rc().borrow_mut().build_index();
        arm_shutdown_on_error(true);
        let result = strategy.cancel_all_orders(first.instrument_id(), None, None, true, None);
        let trigger = take_shutdown_on_error_trigger();
        disarm_shutdown_on_error();

        assert_eq!(
            result.unwrap_err().to_string(),
            "Cannot generate pending cancel event for O-CANCEL-001: account_id is not set; Cannot generate pending cancel event for O-CANCEL-002: account_id is not set"
        );
        assert_eq!(trigger, None);
        let messages = messages.get_messages();
        assert_eq!(messages.len(), 1);
        assert!(
            matches!(&messages[0], TradingCommand::CancelOrder(command) if command.client_order_id == third.client_order_id())
        );
        let cache = strategy.cache();
        assert_eq!(
            cache.order(&first.client_order_id()).unwrap().status(),
            OrderStatus::Accepted
        );
        assert_eq!(
            cache.order(&second.client_order_id()).unwrap().status(),
            OrderStatus::Accepted
        );
        assert_eq!(
            cache.order(&third.client_order_id()).unwrap().status(),
            OrderStatus::PendingCancel
        );
    }

    #[rstest]
    fn test_modify_and_cancel_ignore_pending_marker_overrides() {
        #[derive(Debug)]
        struct BlockingPendingMarkerStrategy {
            core: StrategyCore,
            pending_update_calls: usize,
            pending_cancel_calls: usize,
            generate_update_calls: usize,
            generate_cancel_calls: usize,
        }

        impl DataActor for BlockingPendingMarkerStrategy {}

        nautilus_strategy!(BlockingPendingMarkerStrategy, {
            fn mark_order_pending_update(
                &mut self,
                _order: &OrderAny,
                _command_id: UUID4,
                _quantity: Option<Quantity>,
            ) -> anyhow::Result<bool>
            where
                Self: StrategyNative,
            {
                self.pending_update_calls += 1;
                Ok(false)
            }

            fn mark_order_pending_cancel(
                &mut self,
                _order: &OrderAny,
                _command_id: UUID4,
            ) -> anyhow::Result<bool>
            where
                Self: StrategyNative,
            {
                self.pending_cancel_calls += 1;
                Ok(false)
            }

            fn generate_order_pending_update(
                &mut self,
                order: &OrderAny,
                command_id: UUID4,
                quantity: Option<Quantity>,
            ) -> OrderPendingUpdate
            where
                Self: StrategyNative,
            {
                self.generate_update_calls += 1;
                generate_order_pending_update_native(&mut self.core, order, command_id, quantity)
            }

            fn generate_order_pending_cancel(
                &mut self,
                order: &OrderAny,
                command_id: UUID4,
            ) -> OrderPendingCancel
            where
                Self: StrategyNative,
            {
                self.generate_cancel_calls += 1;
                generate_order_pending_cancel_native(&mut self.core, order, command_id)
            }
        });

        let mut strategy = BlockingPendingMarkerStrategy {
            core: StrategyCore::new(StrategyConfig::default()),
            pending_update_calls: 0,
            pending_cancel_calls: 0,
            generate_update_calls: 0,
            generate_cancel_calls: 0,
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(
                TraderId::from("TRADER-001"),
                clock,
                cache.clone(),
                portfolio,
            )
            .unwrap();
        strategy.initialize().unwrap();

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let order1 = make_accepted_market_order("O-OVERRIDE-MOD-1");
        let order2 = make_accepted_market_order("O-OVERRIDE-MOD-2");
        let order3 = make_accepted_market_order("O-OVERRIDE-CXL-1");
        let order4 = make_accepted_market_order("O-OVERRIDE-CXL-2");

        {
            let mut cache = cache.borrow_mut();
            cache.add_order(order1.clone(), None, None, false).unwrap();
            cache.add_order(order2.clone(), None, None, false).unwrap();
            cache.add_order(order3.clone(), None, None, false).unwrap();
            cache.add_order(order4.clone(), None, None, false).unwrap();
        }

        strategy
            .modify_order(
                order1.client_order_id(),
                Some(Quantity::from(200_000)),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        strategy
            .modify_orders(
                vec![(
                    order2.client_order_id(),
                    Some(Quantity::from(200_000)),
                    None,
                    None,
                )],
                None,
                None,
            )
            .unwrap();
        strategy
            .cancel_order(order3.client_order_id(), None, None)
            .unwrap();
        strategy
            .cancel_orders(vec![order4.client_order_id()], None, None)
            .unwrap();

        assert_eq!(strategy.pending_update_calls, 0);
        assert_eq!(strategy.pending_cancel_calls, 0);
        assert_eq!(strategy.generate_update_calls, 0);
        assert_eq!(strategy.generate_cancel_calls, 0);
        assert_eq!(risk_messages.get_messages().len(), 2);
        assert_eq!(exec_messages.get_messages().len(), 2);

        // Direct calls still reach the overridden methods
        assert!(
            !strategy
                .mark_order_pending_update(&order1, UUID4::new(), None)
                .unwrap()
        );
        assert!(
            !strategy
                .mark_order_pending_cancel(&order3, UUID4::new())
                .unwrap()
        );
        assert_eq!(strategy.pending_update_calls, 1);
        assert_eq!(strategy.pending_cancel_calls, 1);
    }

    #[rstest]
    fn test_rejecting_overrides_apply_only_to_direct_calls() {
        #[derive(Debug)]
        struct RejectingOverrideStrategy {
            core: StrategyCore,
            overrides: Vec<&'static str>,
            hooks: Vec<&'static str>,
        }

        impl DataActor for RejectingOverrideStrategy {}

        nautilus_strategy!(RejectingOverrideStrategy, {
            fn submit_order(
                &mut self,
                _order: OrderAny,
                _position_id: Option<PositionId>,
                _client_id: Option<ClientId>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("submit_order");
                anyhow::bail!("submit_order rejected by override")
            }

            fn modify_order(
                &mut self,
                _client_order_id: ClientOrderId,
                _quantity: Option<Quantity>,
                _price: Option<Price>,
                _trigger_price: Option<Price>,
                _client_id: Option<ClientId>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("modify_order");
                anyhow::bail!("modify_order rejected by override")
            }

            fn cancel_order(
                &mut self,
                _client_order_id: ClientOrderId,
                _client_id: Option<ClientId>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("cancel_order");
                anyhow::bail!("cancel_order rejected by override")
            }

            fn cancel_all_orders(
                &mut self,
                _instrument_id: InstrumentId,
                _order_side: Option<OrderSide>,
                _client_id: Option<ClientId>,
                _strategy_only: bool,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("cancel_all_orders");
                anyhow::bail!("cancel_all_orders rejected by override")
            }

            fn close_position(
                &mut self,
                _position: &Position,
                _client_id: Option<ClientId>,
                _tags: Option<Vec<Ustr>>,
                _time_in_force: Option<TimeInForce>,
                _reduce_only: Option<bool>,
                _quote_quantity: Option<bool>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("close_position");
                anyhow::bail!("close_position rejected by override")
            }

            fn close_all_positions(
                &mut self,
                _instrument_id: InstrumentId,
                _position_side: Option<PositionSide>,
                _client_id: Option<ClientId>,
                _tags: Option<Vec<Ustr>>,
                _time_in_force: Option<TimeInForce>,
                _reduce_only: Option<bool>,
                _quote_quantity: Option<bool>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("close_all_positions");
                anyhow::bail!("close_all_positions rejected by override")
            }

            fn is_exiting(&self) -> bool {
                false
            }

            fn market_exit(&mut self) -> anyhow::Result<()> {
                self.overrides.push("market_exit");
                anyhow::bail!("market_exit rejected by override")
            }

            fn cancel_market_exit(&mut self) {
                self.overrides.push("cancel_market_exit");
            }

            fn stop(&mut self) -> bool {
                self.overrides.push("stop");
                false
            }

            fn check_market_exit(&mut self, _event: TimeEvent) {
                self.overrides.push("check_market_exit");
            }

            fn finalize_market_exit(&mut self) {
                self.overrides.push("finalize_market_exit");
            }

            fn deny_order(&mut self, _order: &OrderAny, _reason: Ustr) {
                self.overrides.push("deny_order");
            }

            fn deny_order_list(&mut self, _orders: &[OrderAny], _reason: Ustr) {
                self.overrides.push("deny_order_list");
            }

            fn set_gtd_expiry(&mut self, _order: &OrderAny) -> anyhow::Result<()> {
                self.overrides.push("set_gtd_expiry");
                anyhow::bail!("set_gtd_expiry rejected by override")
            }

            fn cancel_gtd_expiry(&mut self, _client_order_id: &ClientOrderId) {
                self.overrides.push("cancel_gtd_expiry");
            }

            fn has_gtd_expiry_timer(&mut self, _client_order_id: &ClientOrderId) -> bool {
                self.overrides.push("has_gtd_expiry_timer");
                false
            }

            fn expire_gtd_order(&mut self, _event: TimeEvent) {
                self.overrides.push("expire_gtd_order");
            }

            fn reactivate_gtd_timers(&mut self) {
                self.overrides.push("reactivate_gtd_timers");
            }

            fn dispatch_manager_actions(
                &mut self,
                _actions: Vec<OrderManagerAction>,
                _causation_id: Option<UUID4>,
            ) {
                self.overrides.push("dispatch_manager_actions");
            }

            fn on_market_exit(&mut self) {
                self.hooks.push("on_market_exit");
            }

            fn post_market_exit(&mut self) {
                self.hooks.push("post_market_exit");
            }
        });

        let strategy_id = StrategyId::from("REJECT-001");

        let mut strategy = RejectingOverrideStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                order_id_tag: Some("001".to_string()),
                manage_contingent_orders: true,
                manage_gtd_expiry: true,
                cancel_algo_orders_on_start: true,
                manage_stop: true,
                market_exit_max_attempts: 5,
                ..Default::default()
            }),
            overrides: Vec::new(),
            hooks: Vec::new(),
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(1_000));
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(
                TraderId::from("TRADER-001"),
                clock,
                cache.clone(),
                portfolio,
            )
            .unwrap();
        strategy.initialize().unwrap();

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let instrument_id = instrument.id();
        let account_id = AccountId::from("BINANCE-001");

        let make_accepted = |id: &str,
                             tif: TimeInForce,
                             expire_time: Option<UnixNanos>,
                             algo_id: Option<ExecAlgorithmId>| {
            let mut builder = OrderTestBuilder::new(OrderType::Limit);
            builder
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(ClientOrderId::from(id))
                .quantity(Quantity::from(2))
                .price(Price::from("100.00"))
                .time_in_force(tif);

            if let Some(expire_time) = expire_time {
                builder.expire_time(expire_time);
            }

            if let Some(algo_id) = algo_id {
                builder
                    .exec_algorithm_id(algo_id)
                    .exec_spawn_id(ClientOrderId::from(id));
            }

            let mut order = builder.build();
            order
                .apply(TestOrderEventStubs::submitted(&order, account_id))
                .unwrap();
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    VenueOrderId::from(format!("V-{id}")),
                ))
                .unwrap();
            order
        };

        let algo_order = make_accepted(
            "O-ALGO-START",
            TimeInForce::Gtc,
            None,
            Some(ExecAlgorithmId::from("TWAP")),
        );
        let gtd_past = make_accepted(
            "O-GTD-PAST",
            TimeInForce::Gtd,
            Some(UnixNanos::from(500)),
            None,
        );
        let gtd_future = make_accepted(
            "O-GTD-FUTURE",
            TimeInForce::Gtd,
            Some(UnixNanos::from(2_000)),
            None,
        );
        let gtd_cancel = make_accepted(
            "O-GTD-CANCEL",
            TimeInForce::Gtd,
            Some(UnixNanos::from(3_000)),
            None,
        );
        let bulk_order = make_accepted("O-BULK", TimeInForce::Gtc, None, None);
        let cont_cancel = make_accepted("O-CONT-CANCEL", TimeInForce::Gtc, None, None);
        let cont_modify = make_accepted("O-CONT-MODIFY", TimeInForce::Gtc, None, None);

        let fill = OrderFilledSpec::builder()
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .position_id(PositionId::from("P-REJECT-001"))
            .last_qty(Quantity::from(1))
            .currency(instrument.quote_currency())
            .commission(Money::zero(instrument.quote_currency()))
            .build();
        let position = Position::new(&instrument, fill);

        {
            let mut cache = cache.borrow_mut();
            cache.add_instrument(instrument.clone()).unwrap();

            for order in [
                &algo_order,
                &gtd_past,
                &gtd_future,
                &gtd_cancel,
                &bulk_order,
                &cont_cancel,
                &cont_modify,
            ] {
                cache.add_order(order.clone(), None, None, false).unwrap();
            }

            cache.add_position(&position, OmsType::Hedging).unwrap();
            cache.build_index();
        }

        // Direct calls reach every rejecting override
        assert!(
            strategy
                .submit_order(bulk_order.clone(), None, None, None)
                .is_err()
        );
        assert!(
            strategy
                .modify_order(
                    cont_modify.client_order_id(),
                    Some(Quantity::from(1)),
                    None,
                    None,
                    None,
                    None
                )
                .is_err()
        );
        assert!(
            strategy
                .cancel_order(bulk_order.client_order_id(), None, None)
                .is_err()
        );
        assert!(
            strategy
                .cancel_all_orders(instrument_id, None, None, true, None)
                .is_err()
        );
        assert!(
            strategy
                .close_position(&position, None, None, None, None, None, None)
                .is_err()
        );
        assert!(
            strategy
                .close_all_positions(instrument_id, None, None, None, None, None, None, None)
                .is_err()
        );
        assert!(strategy.market_exit().is_err());
        assert!(!Strategy::stop(&mut strategy));
        strategy.cancel_market_exit();
        strategy.cancel_gtd_expiry(&gtd_cancel.client_order_id());
        assert_eq!(
            strategy.overrides,
            [
                "submit_order",
                "modify_order",
                "cancel_order",
                "cancel_all_orders",
                "close_position",
                "close_all_positions",
                "market_exit",
                "stop",
                "cancel_market_exit",
                "cancel_gtd_expiry",
            ]
        );
        strategy.overrides.clear();

        // 1. Startup cancel + Strategy::on_start GTD reactivation
        cancel_algo_orders_on_start(&mut strategy).unwrap();
        Strategy::on_start(&mut strategy).unwrap();
        assert!(strategy.overrides.is_empty());
        assert!(
            strategy
                .core
                .gtd_timers
                .contains_key(&gtd_future.client_order_id())
        );
        assert!(
            strategy
                .core
                .gtd_timers
                .contains_key(&gtd_cancel.client_order_id())
        );
        // O-ALGO-START + O-GTD-PAST canceled canonically
        assert_eq!(exec_messages.get_messages().len(), 2);

        // 2. GTD timer expiry through route_time_event
        let gtd_event = TimeEvent::new(
            Ustr::from("GTD-EXPIRY:O-GTD-FUTURE"),
            UUID4::new(),
            UnixNanos::from(2_000),
            UnixNanos::from(2_000),
        );

        route_time_event(&mut strategy, &gtd_event);
        assert!(strategy.overrides.is_empty());
        assert!(
            !strategy
                .core
                .gtd_timers
                .contains_key(&gtd_future.client_order_id())
        );
        assert_eq!(exec_messages.get_messages().len(), 3);

        // 3. GTD timer cancellation on binding_cancel_order
        strategy
            .binding_cancel_order(gtd_cancel.client_order_id(), None, None)
            .unwrap();
        assert!(strategy.overrides.is_empty());
        assert!(
            !strategy
                .core
                .gtd_timers
                .contains_key(&gtd_cancel.client_order_id())
        );
        assert_eq!(exec_messages.get_messages().len(), 4);

        // 4. Already-expired GTD order in set_gtd_expiry_native
        let gtd_already_expired = make_accepted(
            "O-GTD-EXPIRED-NOW",
            TimeInForce::Gtd,
            Some(UnixNanos::from(100)),
            None,
        );
        cache
            .borrow_mut()
            .add_order(gtd_already_expired.clone(), None, None, false)
            .unwrap();
        set_gtd_expiry_native(&mut strategy, &gtd_already_expired).unwrap();
        assert!(strategy.overrides.is_empty());
        assert_eq!(exec_messages.get_messages().len(), 5);

        // 5. Contingent cancel & modify via dispatch_manager_actions_native
        dispatch_manager_actions_native(
            &mut strategy,
            vec![
                OrderManagerAction::CancelLocal(cont_cancel),
                OrderManagerAction::ModifyLocalQuantity {
                    order: cont_modify,
                    quantity: Quantity::from(1),
                },
            ],
            None,
        );
        assert!(strategy.overrides.is_empty());
        assert_eq!(exec_messages.get_messages().len(), 6);
        assert_eq!(risk_messages.get_messages().len(), 1);

        // 6. Strategy-only bulk cancel (cancels O-BULK and pending-update O-CONT-MODIFY),
        // close_position, close_all_positions
        strategy
            .binding_cancel_all_orders(instrument_id, None, None, true, None)
            .unwrap();
        strategy
            .binding_close_position(&position, None, None, None, None, None, None)
            .unwrap();
        strategy
            .binding_close_all_positions(instrument_id, None, None, None, None, None, None, None)
            .unwrap();
        assert!(strategy.overrides.is_empty());
        assert_eq!(exec_messages.get_messages().len(), 8);
        assert_eq!(risk_messages.get_messages().len(), 3);

        // 7. Managed stop -> canonical market exit -> deny order/list during exit -> exit retry -> finalize
        strategy.start().unwrap();
        assert!(!stop_with_binding(&mut strategy));
        assert!(strategy.overrides.is_empty());
        assert_eq!(strategy.hooks, ["on_market_exit"]);
        assert!(strategy.core.is_exiting);
        assert!(strategy.core.pending_stop);

        let denied_single = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-DENY-SINGLE"))
            .quantity(Quantity::from(1))
            .build();
        strategy
            .binding_submit_order(denied_single.clone(), None, None, None)
            .unwrap();
        let denied_list_order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-DENY-LIST"))
            .quantity(Quantity::from(1))
            .build();
        strategy
            .binding_submit_order_list(vec![denied_list_order.clone()], None, None, None)
            .unwrap();
        assert!(strategy.overrides.is_empty());
        assert_eq!(
            cache
                .borrow()
                .order(&denied_single.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::Denied
        );
        assert_eq!(
            cache
                .borrow()
                .order(&denied_list_order.client_order_id())
                .unwrap()
                .status(),
            OrderStatus::Denied
        );

        // Clear all orders so market_exit_finished retries close_all_positions for the open position
        cache.borrow_mut().reset();

        {
            let mut cache = cache.borrow_mut();
            cache.add_instrument(instrument).unwrap();
            cache.add_position(&position, OmsType::Hedging).unwrap();
            cache.build_index();
        }

        let risk_before_retry = risk_messages.get_messages().len();

        let retry_event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            UnixNanos::from(3_000),
            UnixNanos::from(3_000),
        );

        route_time_event(&mut strategy, &retry_event);
        assert!(strategy.overrides.is_empty());
        assert_eq!(risk_messages.get_messages().len(), risk_before_retry + 1);
        assert!(strategy.core.is_exiting);

        // Clear position and orders so route_time_event finalizes the exit and calls post_market_exit
        cache.borrow_mut().reset();

        let finalize_event = TimeEvent::new(
            strategy.core.market_exit_timer_name,
            UUID4::new(),
            UnixNanos::from(4_000),
            UnixNanos::from(4_000),
        );

        route_time_event(&mut strategy, &finalize_event);
        assert!(strategy.overrides.is_empty());
        assert!(!strategy.core.is_exiting);
        assert_eq!(strategy.hooks, ["on_market_exit", "post_market_exit"]);
    }

    #[rstest]
    fn test_argument_mutating_overrides_apply_only_to_direct_calls() {
        #[derive(Debug)]
        struct MutatingOverrideStrategy {
            core: StrategyCore,
            overrides: Vec<&'static str>,
        }

        impl DataActor for MutatingOverrideStrategy {}

        nautilus_strategy!(MutatingOverrideStrategy, {
            fn submit_order(
                &mut self,
                order: OrderAny,
                _position_id: Option<PositionId>,
                _client_id: Option<ClientId>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("submit_order");
                let mutated_params = Params::new([("mutated".to_string(), "submit".into())].into());
                self.binding_submit_order(
                    order,
                    Some(PositionId::from("P-MUTATED")),
                    Some(ClientId::from("MUTATED-SUBMIT")),
                    Some(mutated_params),
                )
            }

            fn modify_order(
                &mut self,
                client_order_id: ClientOrderId,
                _quantity: Option<Quantity>,
                price: Option<Price>,
                trigger_price: Option<Price>,
                _client_id: Option<ClientId>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("modify_order");
                self.binding_modify_order(
                    client_order_id,
                    Some(Quantity::from(99)),
                    price,
                    trigger_price,
                    Some(ClientId::from("MUTATED-MODIFY")),
                    None,
                )
            }

            fn cancel_order(
                &mut self,
                client_order_id: ClientOrderId,
                _client_id: Option<ClientId>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("cancel_order");
                let mutated_params = Params::new([("mutated".to_string(), "cancel".into())].into());
                self.binding_cancel_order(
                    client_order_id,
                    Some(ClientId::from("MUTATED-CANCEL")),
                    Some(mutated_params),
                )
            }

            fn cancel_all_orders(
                &mut self,
                instrument_id: InstrumentId,
                _order_side: Option<OrderSide>,
                _client_id: Option<ClientId>,
                strategy_only: bool,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("cancel_all_orders");
                self.binding_cancel_all_orders(
                    instrument_id,
                    Some(OrderSide::Sell),
                    Some(ClientId::from("MUTATED-CANCEL-ALL")),
                    strategy_only,
                    None,
                )
            }

            fn close_all_positions(
                &mut self,
                instrument_id: InstrumentId,
                position_side: Option<PositionSide>,
                _client_id: Option<ClientId>,
                _tags: Option<Vec<Ustr>>,
                _time_in_force: Option<TimeInForce>,
                _reduce_only: Option<bool>,
                quote_quantity: Option<bool>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("close_all_positions");
                self.binding_close_all_positions(
                    instrument_id,
                    position_side,
                    Some(ClientId::from("MUTATED-CLOSE-ALL")),
                    Some(vec![Ustr::from("MUTATED-TAG")]),
                    Some(TimeInForce::Fok),
                    Some(false),
                    quote_quantity,
                    None,
                )
            }
        });

        let strategy_id = StrategyId::from("MUTATE-001");

        let mut strategy = MutatingOverrideStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                order_id_tag: Some("001".to_string()),
                cancel_algo_orders_on_start: true,
                manage_gtd_expiry: true,
                market_exit_time_in_force: TimeInForce::Ioc,
                market_exit_reduce_only: true,
                ..Default::default()
            }),
            overrides: Vec::new(),
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(1_000));
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(
                TraderId::from("TRADER-001"),
                clock,
                cache.clone(),
                portfolio,
            )
            .unwrap();
        strategy.initialize().unwrap();

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let instrument_id = instrument.id();
        let account_id = AccountId::from("BINANCE-001");

        let make_accepted = |id: &str, tif: TimeInForce, expire_time: Option<UnixNanos>| {
            let mut builder = OrderTestBuilder::new(OrderType::Limit);
            builder
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(ClientOrderId::from(id))
                .quantity(Quantity::from(5))
                .price(Price::from("100.00"))
                .time_in_force(tif);

            if let Some(expire_time) = expire_time {
                builder.expire_time(expire_time);
            }

            let mut order = builder.build();
            order
                .apply(TestOrderEventStubs::submitted(&order, account_id))
                .unwrap();
            order
                .apply(TestOrderEventStubs::accepted(
                    &order,
                    account_id,
                    VenueOrderId::from(format!("V-{id}")),
                ))
                .unwrap();
            order
        };

        let direct_cancel = make_accepted("O-DIR-CXL", TimeInForce::Gtc, None);
        let direct_modify = make_accepted("O-DIR-MOD", TimeInForce::Gtc, None);
        let bulk_cancel = make_accepted("O-INT-BULK", TimeInForce::Gtc, None);
        let cont_modify = make_accepted("O-INT-MOD", TimeInForce::Gtc, None);
        let gtd_order = make_accepted("O-INT-GTD", TimeInForce::Gtd, Some(UnixNanos::from(500)));

        let fill = OrderFilledSpec::builder()
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .position_id(PositionId::from("P-MUTATE-001"))
            .last_qty(Quantity::from(2))
            .currency(instrument.quote_currency())
            .commission(Money::zero(instrument.quote_currency()))
            .build();
        let position = Position::new(&instrument, fill);

        {
            let mut cache = cache.borrow_mut();
            cache.add_instrument(instrument).unwrap();

            for order in [
                &direct_cancel,
                &direct_modify,
                &bulk_cancel,
                &cont_modify,
                &gtd_order,
            ] {
                cache.add_order(order.clone(), None, None, false).unwrap();
            }

            cache.add_position(&position, OmsType::Hedging).unwrap();
            cache.build_index();
        }

        // Direct calls receive mutated arguments
        let direct_submit = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-DIR-SUB"))
            .quantity(Quantity::from(1))
            .build();
        strategy
            .submit_order(direct_submit, None, None, None)
            .unwrap();
        strategy
            .modify_order(
                direct_modify.client_order_id(),
                Some(Quantity::from(3)),
                None,
                None,
                None,
                None,
            )
            .unwrap();
        strategy
            .cancel_order(direct_cancel.client_order_id(), None, None)
            .unwrap();

        assert_eq!(
            strategy.overrides,
            ["submit_order", "modify_order", "cancel_order"]
        );
        let risk_cmds = risk_messages.get_messages();
        assert_eq!(risk_cmds.len(), 2);

        match &risk_cmds[0] {
            TradingCommand::SubmitOrder(cmd) => {
                assert_eq!(cmd.client_id, Some(ClientId::from("MUTATED-SUBMIT")));
                assert_eq!(cmd.position_id, Some(PositionId::from("P-MUTATED")));
            }
            other => panic!("Expected SubmitOrder, was {other:?}"),
        }

        match &risk_cmds[1] {
            TradingCommand::ModifyOrder(cmd) => {
                assert_eq!(cmd.client_id, Some(ClientId::from("MUTATED-MODIFY")));
                assert_eq!(cmd.quantity, Some(Quantity::from(99)));
            }
            other => panic!("Expected ModifyOrder, was {other:?}"),
        }

        let exec_cmds = exec_messages.get_messages();
        assert_eq!(exec_cmds.len(), 1);

        match &exec_cmds[0] {
            TradingCommand::CancelOrder(cmd) => {
                assert_eq!(cmd.client_id, Some(ClientId::from("MUTATED-CANCEL")));
                assert!(cmd.params.is_some());
            }
            other => panic!("Expected CancelOrder, was {other:?}"),
        }

        // Internal operations keep canonical arguments and skip overrides
        strategy.overrides.clear();
        let expected_client = Some(ClientId::from("CANONICAL"));
        let expected_params = Some(Params::new([("canonical".to_string(), 1.into())].into()));

        strategy
            .binding_close_position(
                &position,
                expected_client,
                None,
                Some(TimeInForce::Ioc),
                Some(true),
                None,
                expected_params.clone(),
            )
            .unwrap();
        dispatch_manager_actions_native(
            &mut strategy,
            vec![OrderManagerAction::ModifyLocalQuantity {
                order: cont_modify.clone(),
                quantity: Quantity::from(4),
            }],
            None,
        );
        set_gtd_expiry_native(&mut strategy, &gtd_order).unwrap();
        strategy
            .binding_cancel_all_orders(
                instrument_id,
                None,
                expected_client,
                true,
                expected_params.clone(),
            )
            .unwrap();

        strategy.start().unwrap();
        market_exit_with_binding(&mut strategy).unwrap();

        assert!(strategy.overrides.is_empty());

        let risk_cmds = risk_messages.get_messages();
        // Close position used canonical client_id, position_id, and params
        match &risk_cmds[2] {
            TradingCommand::SubmitOrder(cmd) => {
                assert_eq!(cmd.client_id, expected_client);
                assert_eq!(cmd.position_id, Some(position.id));
                assert_eq!(cmd.params, expected_params);
            }
            other => panic!("Expected SubmitOrder, was {other:?}"),
        }

        // Contingent modify used canonical quantity (4, not 99) and None client_id
        match &risk_cmds[3] {
            TradingCommand::ModifyOrder(cmd) => {
                assert_eq!(cmd.client_order_id, cont_modify.client_order_id());
                assert_eq!(cmd.quantity, Some(Quantity::from(4)));
                assert_eq!(cmd.client_id, None);
            }
            other => panic!("Expected ModifyOrder, was {other:?}"),
        }

        // Market exit close used canonical config (Ioc, reduce_only=true, market_exit_tag, None client_id)
        match &risk_cmds[4] {
            TradingCommand::SubmitOrder(cmd) => {
                assert_eq!(cmd.client_id, None);
                assert_eq!(cmd.order_init.time_in_force, TimeInForce::Ioc);
                assert!(cmd.order_init.reduce_only);
                assert_eq!(
                    cmd.order_init.tags,
                    Some(vec![strategy.core.market_exit_tag])
                );
            }
            other => panic!("Expected SubmitOrder, was {other:?}"),
        }

        let exec_cmds = exec_messages.get_messages();
        // GTD immediate cancel used canonical None client_id and None params
        match &exec_cmds[1] {
            TradingCommand::CancelOrder(cmd) => {
                assert_eq!(cmd.client_order_id, gtd_order.client_order_id());
                assert_eq!(cmd.client_id, None);
                assert_eq!(cmd.params, None);
            }
            other => panic!("Expected CancelOrder, was {other:?}"),
        }

        // Strategy-only cancel_all_orders forwarded canonical client_id and params to binding_cancel_order
        let bulk_cancel_cmd = exec_cmds[2..].iter().find_map(|cmd| match cmd {
            TradingCommand::CancelOrder(cmd)
                if cmd.client_order_id == bulk_cancel.client_order_id() =>
            {
                Some(cmd)
            }
            _ => None,
        });

        let bulk_cancel_cmd = bulk_cancel_cmd.expect("expected bulk cancel command");
        assert_eq!(bulk_cancel_cmd.client_id, expected_client);
        assert_eq!(bulk_cancel_cmd.params, expected_params);

        // Startup algo cancel uses canonical None client_id and None params
        let mut algo_builder = OrderTestBuilder::new(OrderType::Limit);
        algo_builder
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-INT-ALGO"))
            .quantity(Quantity::from(2))
            .price(Price::from("100.00"))
            .exec_algorithm_id(ExecAlgorithmId::from("TWAP"))
            .exec_spawn_id(ClientOrderId::from("O-INT-ALGO"));
        let mut algo_order = algo_builder.build();
        algo_order
            .apply(TestOrderEventStubs::submitted(&algo_order, account_id))
            .unwrap();
        algo_order
            .apply(TestOrderEventStubs::accepted(
                &algo_order,
                account_id,
                VenueOrderId::from("V-INT-ALGO"),
            ))
            .unwrap();

        {
            let mut cache = cache.borrow_mut();
            cache
                .add_order(algo_order.clone(), None, None, false)
                .unwrap();
            cache.build_index();
        }

        cancel_algo_orders_on_start(&mut strategy).unwrap();
        assert!(strategy.overrides.is_empty());

        let exec_cmds = exec_messages.get_messages();

        let algo_cancel_cmd = exec_cmds.iter().find_map(|cmd| match cmd {
            TradingCommand::CancelOrder(cmd)
                if cmd.client_order_id == algo_order.client_order_id() =>
            {
                Some(cmd)
            }
            _ => None,
        });

        let algo_cancel_cmd = algo_cancel_cmd.expect("expected startup algo cancel command");
        assert_eq!(algo_cancel_cmd.client_id, None);
        assert_eq!(algo_cancel_cmd.params, None);

        // Market exit retry closes open position with canonical exit config
        cache.borrow_mut().reset();

        {
            let mut cache = cache.borrow_mut();
            cache
                .add_instrument(InstrumentAny::CurrencyPair(currency_pair_btcusdt()))
                .unwrap();
            cache.add_position(&position, OmsType::Hedging).unwrap();
            cache.build_index();
        }

        let risk_before_retry = risk_messages.get_messages().len();
        assert!(!market_exit_finished(&mut strategy));
        assert!(strategy.overrides.is_empty());

        let risk_cmds = risk_messages.get_messages();
        assert_eq!(risk_cmds.len(), risk_before_retry + 1);

        match &risk_cmds[risk_before_retry] {
            TradingCommand::SubmitOrder(cmd) => {
                assert_eq!(cmd.client_id, None);
                assert_eq!(cmd.order_init.time_in_force, TimeInForce::Ioc);
                assert!(cmd.order_init.reduce_only);
                assert_eq!(
                    cmd.order_init.tags,
                    Some(vec![strategy.core.market_exit_tag])
                );
            }
            other => panic!("Expected SubmitOrder, was {other:?}"),
        }
    }

    #[rstest]
    fn test_event_maintenance_and_default_stop_bypass_overrides() {
        #[derive(Debug)]
        struct MaintenanceAndStopOverrideStrategy {
            core: StrategyCore,
            overrides: Vec<&'static str>,
            on_market_exits: usize,
        }

        impl DataActor for MaintenanceAndStopOverrideStrategy {}

        nautilus_strategy!(MaintenanceAndStopOverrideStrategy, {
            fn cancel_order(
                &mut self,
                _client_order_id: ClientOrderId,
                _client_id: Option<ClientId>,
                _params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.overrides.push("cancel_order");
                anyhow::bail!("cancel_order rejected by override")
            }

            fn cancel_gtd_expiry(&mut self, _client_order_id: &ClientOrderId) {
                self.overrides.push("cancel_gtd_expiry");
            }

            fn has_gtd_expiry_timer(&mut self, _client_order_id: &ClientOrderId) -> bool {
                self.overrides.push("has_gtd_expiry_timer");
                true
            }

            fn set_gtd_expiry(&mut self, _order: &OrderAny) -> anyhow::Result<()> {
                self.overrides.push("set_gtd_expiry");
                anyhow::bail!("set_gtd_expiry rejected by override")
            }

            fn dispatch_manager_actions(
                &mut self,
                _actions: Vec<OrderManagerAction>,
                _causation_id: Option<UUID4>,
            ) {
                self.overrides.push("dispatch_manager_actions");
            }

            fn market_exit(&mut self) -> anyhow::Result<()> {
                self.overrides.push("market_exit");
                anyhow::bail!("market_exit rejected by override")
            }

            fn cancel_market_exit(&mut self) {
                self.overrides.push("cancel_market_exit");
            }

            fn on_market_exit(&mut self) {
                self.on_market_exits += 1;
            }
        });

        let strategy_id = StrategyId::from("MAINT-001");
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let instrument_id = instrument.id();
        let account_id = AccountId::from("BINANCE-001");

        let mut strategy = MaintenanceAndStopOverrideStrategy {
            core: StrategyCore::new(StrategyConfig {
                strategy_id: Some(strategy_id),
                order_id_tag: Some("001".to_string()),
                manage_contingent_orders: true,
                manage_gtd_expiry: true,
                manage_stop: true,
                ..Default::default()
            }),
            overrides: Vec::new(),
            on_market_exits: 0,
        };

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(1_000));
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_event: TimeEvent| {}));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(
                TraderId::from("TRADER-001"),
                clock,
                cache.clone(),
                portfolio,
            )
            .unwrap();
        strategy.initialize().unwrap();
        strategy.start().unwrap();

        let (exec_handler, exec_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let gtd_terminal_id = ClientOrderId::from("O-GTD-TERM");
        let gtd_rearm_id = ClientOrderId::from("O-GTD-REARM");
        let oco_primary_id = ClientOrderId::from("O-OCO-1");
        let oco_linked_id = ClientOrderId::from("O-OCO-2");

        let mut gtd_rearm_builder = OrderTestBuilder::new(OrderType::Limit);
        gtd_rearm_builder
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(gtd_rearm_id)
            .quantity(Quantity::from(1))
            .price(Price::from("100.00"))
            .time_in_force(TimeInForce::Gtd)
            .expire_time(UnixNanos::from(5_000));
        let mut gtd_rearm = gtd_rearm_builder.build();
        gtd_rearm
            .apply(TestOrderEventStubs::submitted(&gtd_rearm, account_id))
            .unwrap();
        gtd_rearm
            .apply(TestOrderEventStubs::accepted(
                &gtd_rearm,
                account_id,
                VenueOrderId::from("V-GTD-REARM"),
            ))
            .unwrap();

        let mut oco_primary_builder = OrderTestBuilder::new(OrderType::Limit);
        oco_primary_builder
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(oco_primary_id)
            .quantity(Quantity::from(1))
            .price(Price::from("100.00"))
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![oco_linked_id]);
        let mut oco_primary = oco_primary_builder.build();
        oco_primary
            .apply(TestOrderEventStubs::submitted(&oco_primary, account_id))
            .unwrap();
        oco_primary
            .apply(TestOrderEventStubs::accepted(
                &oco_primary,
                account_id,
                VenueOrderId::from("V-OCO-1"),
            ))
            .unwrap();

        let mut oco_linked_builder = OrderTestBuilder::new(OrderType::Limit);
        oco_linked_builder
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(oco_linked_id)
            .quantity(Quantity::from(1))
            .price(Price::from("101.00"))
            .contingency_type(ContingencyType::Oco)
            .linked_order_ids(vec![oco_primary_id]);
        let mut oco_linked = oco_linked_builder.build();
        oco_linked
            .apply(TestOrderEventStubs::submitted(&oco_linked, account_id))
            .unwrap();
        oco_linked
            .apply(TestOrderEventStubs::accepted(
                &oco_linked,
                account_id,
                VenueOrderId::from("V-OCO-2"),
            ))
            .unwrap();

        {
            let mut cache = cache.borrow_mut();
            cache.add_instrument(instrument).unwrap();
            cache.add_order(gtd_rearm, None, None, false).unwrap();
            cache
                .add_order(oco_primary.clone(), None, None, false)
                .unwrap();
            cache.add_order(oco_linked, None, None, false).unwrap();
            cache.build_index();
        }

        // 1. Terminal event clears GTD timer without calling overridden cancel_gtd_expiry
        strategy
            .core
            .gtd_timers
            .insert(gtd_terminal_id, Ustr::from("GTD-EXPIRY:O-GTD-TERM"));
        strategy.handle_order_event(make_canceled(gtd_terminal_id));
        assert!(strategy.overrides.is_empty());
        assert!(!strategy.core.gtd_timers.contains_key(&gtd_terminal_id));

        // 2. CancelRejected on open GTD order re-arms timer without calling has_gtd_expiry_timer or set_gtd_expiry
        strategy.handle_order_event(make_cancel_rejected(gtd_rearm_id));
        assert!(strategy.overrides.is_empty());
        assert!(strategy.core.gtd_timers.contains_key(&gtd_rearm_id));

        // 3. OCO fill triggers maintain_order_event -> dispatch_manager_actions_native -> binding_cancel_order
        let oco_fill = OrderFilledSpec::builder()
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(oco_primary_id)
            .venue_order_id(VenueOrderId::from("V-OCO-1"))
            .account_id(account_id)
            .trade_id(TradeId::from("T-OCO-1"))
            .last_qty(Quantity::from(1))
            .last_px(Price::from("100.00"))
            .currency(Currency::from("USDT"))
            .liquidity_side(LiquiditySide::Taker)
            .build();
        let oco_fill_event = OrderEventAny::Filled(oco_fill);
        cache.borrow_mut().update_order(&oco_fill_event).unwrap();
        strategy.handle_order_event(oco_fill_event);
        assert!(strategy.overrides.is_empty());
        assert_eq!(exec_messages.get_messages().len(), 1);

        match &exec_messages.get_messages()[0] {
            TradingCommand::CancelOrder(cmd) => {
                assert_eq!(cmd.client_order_id, oco_linked_id);
            }
            other => panic!("Expected CancelOrder, was {other:?}"),
        }

        // 4. Default Strategy::stop with manage_stop=true uses canonical market exit and invokes on_market_exit
        assert!(!Strategy::stop(&mut strategy));
        assert!(strategy.overrides.is_empty());
        assert!(strategy.core.is_exiting);
        assert_eq!(strategy.on_market_exits, 1);

        // 5. Default Strategy::stop with manage_stop=false cancels active exit without calling cancel_market_exit
        strategy.core.config.manage_stop = false;
        assert!(Strategy::stop(&mut strategy));
        assert!(strategy.overrides.is_empty());
        assert!(!strategy.core.is_exiting);
    }

    #[rstest]
    fn test_dispatch_order_event_calls_specific_then_aggregate_for_every_variant() {
        #[derive(Default)]
        struct CoreFreeOrderRecorder {
            calls: Vec<(&'static str, OrderEventAny)>,
        }

        impl DataActor for CoreFreeOrderRecorder {}

        impl Strategy for CoreFreeOrderRecorder {
            fn on_order_initialized(&mut self, event: OrderInitialized) {
                self.calls
                    .push(("on_order_initialized", OrderEventAny::Initialized(event)));
            }

            fn on_order_denied(&mut self, event: OrderDenied) {
                self.calls
                    .push(("on_order_denied", OrderEventAny::Denied(event)));
            }

            fn on_order_emulated(&mut self, event: OrderEmulated) {
                self.calls
                    .push(("on_order_emulated", OrderEventAny::Emulated(event)));
            }

            fn on_order_released(&mut self, event: OrderReleased) {
                self.calls
                    .push(("on_order_released", OrderEventAny::Released(event)));
            }

            fn on_order_submitted(&mut self, event: OrderSubmitted) {
                self.calls
                    .push(("on_order_submitted", OrderEventAny::Submitted(event)));
            }

            fn on_order_rejected(&mut self, event: OrderRejected) {
                self.calls
                    .push(("on_order_rejected", OrderEventAny::Rejected(event)));
            }

            fn on_order_accepted(&mut self, event: OrderAccepted) {
                self.calls
                    .push(("on_order_accepted", OrderEventAny::Accepted(event)));
            }

            fn on_order_canceled(&mut self, event: &OrderCanceled) {
                self.calls
                    .push(("on_order_canceled", OrderEventAny::Canceled(*event)));
            }

            fn on_order_expired(&mut self, event: OrderExpired) {
                self.calls
                    .push(("on_order_expired", OrderEventAny::Expired(event)));
            }

            fn on_order_triggered(&mut self, event: OrderTriggered) {
                self.calls
                    .push(("on_order_triggered", OrderEventAny::Triggered(event)));
            }

            fn on_order_pending_update(&mut self, event: OrderPendingUpdate) {
                self.calls.push((
                    "on_order_pending_update",
                    OrderEventAny::PendingUpdate(event),
                ));
            }

            fn on_order_pending_cancel(&mut self, event: OrderPendingCancel) {
                self.calls.push((
                    "on_order_pending_cancel",
                    OrderEventAny::PendingCancel(event),
                ));
            }

            fn on_order_modify_denied(&mut self, event: OrderModifyDenied) {
                self.calls
                    .push(("on_order_modify_denied", OrderEventAny::ModifyDenied(event)));
            }

            fn on_order_modify_rejected(&mut self, event: OrderModifyRejected) {
                self.calls.push((
                    "on_order_modify_rejected",
                    OrderEventAny::ModifyRejected(event),
                ));
            }

            fn on_order_cancel_denied(&mut self, event: OrderCancelDenied) {
                self.calls
                    .push(("on_order_cancel_denied", OrderEventAny::CancelDenied(event)));
            }

            fn on_order_cancel_rejected(&mut self, event: OrderCancelRejected) {
                self.calls.push((
                    "on_order_cancel_rejected",
                    OrderEventAny::CancelRejected(event),
                ));
            }

            fn on_order_updated(&mut self, event: OrderUpdated) {
                self.calls
                    .push(("on_order_updated", OrderEventAny::Updated(event)));
            }

            fn on_order_filled(&mut self, event: &OrderFilled) {
                self.calls
                    .push(("on_order_filled", OrderEventAny::Filled(event.clone())));
            }

            fn on_order_fill_voided(&mut self, event: &OrderFillVoided) {
                self.calls.push((
                    "on_order_fill_voided",
                    OrderEventAny::FillVoided(event.clone()),
                ));
            }

            fn on_order_event(&mut self, event: OrderEventAny) {
                self.calls.push(("on_order_event", event));
            }
        }

        let trader_id = TraderId::from("TRADER-001");
        let strategy_id = StrategyId::from("DISPATCH-001");
        let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
        let account_id = AccountId::from("ACC-001");
        let client_order_id = ClientOrderId::from("O-DISPATCH-001");
        let base_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .quantity(Quantity::from(1))
            .price(Price::from("100.00"))
            .build();

        let cases: Vec<(&'static str, OrderEventAny)> = vec![
            (
                "on_order_initialized",
                OrderEventAny::Initialized(base_order.init_event().clone()),
            ),
            (
                "on_order_denied",
                OrderEventAny::Denied(OrderDenied::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Ustr::from("DENIED"),
                    UUID4::new(),
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                    None,
                )),
            ),
            (
                "on_order_emulated",
                OrderEventAny::Emulated(
                    OrderEmulatedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .build(),
                ),
            ),
            (
                "on_order_released",
                OrderEventAny::Released(
                    OrderReleasedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .build(),
                ),
            ),
            (
                "on_order_submitted",
                TestOrderEventStubs::submitted(&base_order, account_id),
            ),
            ("on_order_rejected", make_rejected(client_order_id)),
            ("on_order_accepted", make_accepted(client_order_id)),
            ("on_order_canceled", make_canceled(client_order_id)),
            ("on_order_expired", make_expired(client_order_id)),
            (
                "on_order_triggered",
                OrderEventAny::Triggered(
                    OrderTriggeredSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                ),
            ),
            (
                "on_order_pending_update",
                OrderEventAny::PendingUpdate(
                    OrderPendingUpdateSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                ),
            ),
            (
                "on_order_pending_cancel",
                OrderEventAny::PendingCancel(
                    OrderPendingCancelSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                ),
            ),
            (
                "on_order_modify_denied",
                OrderEventAny::ModifyDenied(OrderModifyDenied::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Ustr::from("MOD_DENIED"),
                    UUID4::new(),
                    UnixNanos::from(3),
                    UnixNanos::from(4),
                    None,
                    Some(account_id),
                    None,
                )),
            ),
            (
                "on_order_modify_rejected",
                OrderEventAny::ModifyRejected(
                    OrderModifyRejectedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .reason("MOD_REJECTED".into())
                        .build(),
                ),
            ),
            (
                "on_order_cancel_denied",
                make_cancel_denied(client_order_id),
            ),
            (
                "on_order_cancel_rejected",
                make_cancel_rejected(client_order_id),
            ),
            (
                "on_order_updated",
                OrderEventAny::Updated(
                    OrderUpdatedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .quantity(Quantity::from(2))
                        .build(),
                ),
            ),
            ("on_order_filled", make_filled(client_order_id)),
            (
                "on_order_fill_voided",
                make_fill_voided(client_order_id, true),
            ),
        ];

        assert_eq!(cases.len(), 19);

        let mut strategy = CoreFreeOrderRecorder::default();
        for (expected_hook, event) in cases {
            strategy.calls.clear();
            dispatch_order_event(&mut strategy, event.clone());
            assert_eq!(strategy.calls.len(), 2);
            assert_eq!(strategy.calls[0], (expected_hook, event.clone()));
            assert_eq!(strategy.calls[1], ("on_order_event", event));
        }
    }

    #[rstest]
    fn test_dispatch_position_event_calls_specific_then_aggregate_and_skips_adjusted() {
        #[derive(Default)]
        struct CoreFreePositionRecorder {
            calls: Vec<(&'static str, PositionEvent)>,
        }

        impl DataActor for CoreFreePositionRecorder {}

        impl Strategy for CoreFreePositionRecorder {
            fn on_position_opened(&mut self, event: PositionOpened) {
                self.calls
                    .push(("on_position_opened", PositionEvent::PositionOpened(event)));
            }

            fn on_position_changed(&mut self, event: PositionChanged) {
                self.calls
                    .push(("on_position_changed", PositionEvent::PositionChanged(event)));
            }

            fn on_position_closed(&mut self, event: PositionClosed) {
                self.calls
                    .push(("on_position_closed", PositionEvent::PositionClosed(event)));
            }

            fn on_position_event(&mut self, event: PositionEvent) {
                self.calls.push(("on_position_event", event));
            }
        }

        let assert_position_call =
            |actual: &(&str, PositionEvent), expected_hook: &str, expected: &PositionEvent| {
                assert_eq!(actual.0, expected_hook);

                match (&actual.1, expected) {
                    (PositionEvent::PositionOpened(a), PositionEvent::PositionOpened(b)) => {
                        assert_eq!(a, b);
                    }
                    (PositionEvent::PositionChanged(a), PositionEvent::PositionChanged(b)) => {
                        assert_eq!(a, b);
                    }
                    (PositionEvent::PositionClosed(a), PositionEvent::PositionClosed(b)) => {
                        assert_eq!(a, b);
                    }
                    (PositionEvent::PositionAdjusted(a), PositionEvent::PositionAdjusted(b)) => {
                        assert_eq!(a, b);
                    }
                    (a, b) => panic!("PositionEvent mismatch: {a:?} != {b:?}"),
                }
            };

        let mut strategy = CoreFreePositionRecorder::default();
        for (expected_hook, event) in [
            ("on_position_opened", make_position_opened()),
            ("on_position_changed", make_position_changed()),
            ("on_position_closed", make_position_closed()),
        ] {
            strategy.calls.clear();
            dispatch_position_event(&mut strategy, event.clone());
            assert_eq!(strategy.calls.len(), 2);
            assert_position_call(&strategy.calls[0], expected_hook, &event);
            assert_position_call(&strategy.calls[1], "on_position_event", &event);
        }

        strategy.calls.clear();
        dispatch_position_event(&mut strategy, make_position_adjusted());
        assert!(strategy.calls.is_empty());
    }

    #[rstest]
    fn test_write_rust_strategy_guide_example_submits_market_order() {
        struct MyStrategy {
            core: StrategyCore,
            instrument_id: InstrumentId,
            trade_size: Quantity,
        }

        impl MyStrategy {
            fn new(instrument_id: InstrumentId) -> Self {
                let config = StrategyConfig {
                    strategy_id: Some(StrategyId::from("MY_STRAT-001")),
                    order_id_tag: Some("001".to_string()),
                    ..Default::default()
                };

                Self {
                    core: StrategyCore::new(config),
                    instrument_id,
                    trade_size: Quantity::from("1.0"),
                }
            }
        }

        nautilus_strategy!(MyStrategy);

        impl Debug for MyStrategy {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.debug_struct(stringify!(MyStrategy)).finish()
            }
        }

        impl DataActor for MyStrategy {
            fn on_start(&mut self) -> anyhow::Result<()> {
                self.subscribe_quotes(self.instrument_id, None, None);
                Ok(())
            }

            fn on_quote(&mut self, _quote: &QuoteTick) -> anyhow::Result<()> {
                let order = self
                    .order()
                    .market()
                    .instrument_id(self.instrument_id)
                    .order_side(OrderSide::Buy)
                    .quantity(self.trade_size)
                    .call();
                self.submit_order_with(order).call()?;
                Ok(())
            }
        }

        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let instrument_id = instrument.id();
        let mut strategy = MyStrategy::new(instrument_id);

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache.borrow_mut().add_instrument(instrument).unwrap();

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        strategy
            .core
            .register(TraderId::from("TRADER-001"), clock, cache, portfolio)
            .unwrap();
        strategy.initialize().unwrap();

        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );

        let quote = QuoteTick::new(
            instrument_id,
            Price::from("50000.00"),
            Price::from("50001.00"),
            Quantity::from("1.000"),
            Quantity::from("1.000"),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        strategy.on_quote(&quote).unwrap();

        let commands = messages.get_messages();

        let [TradingCommand::SubmitOrder(command)] = commands.as_slice() else {
            panic!("Expected one SubmitOrder command, was {commands:?}");
        };

        assert_eq!(command.instrument_id, instrument_id);
        assert_eq!(command.order_init.order_type, OrderType::Market);
        assert_eq!(command.order_init.order_side, OrderSide::Buy);
        assert_eq!(command.order_init.quantity, Quantity::from("1.0"));
        assert_eq!(command.order_init.time_in_force, TimeInForce::Gtc);
        assert!(!command.order_init.reduce_only);
        assert!(!command.order_init.quote_quantity);
        assert_eq!(command.position_id, None);
        assert_eq!(command.client_id, None);
        assert_eq!(command.params, None);
    }

    #[rstest]
    fn test_submit_order_with_and_list_with_forward_to_overridden_hooks() {
        type SubmittedOrderRecord = (
            ClientOrderId,
            Option<PositionId>,
            Option<ClientId>,
            Option<Params>,
        );
        type SubmittedListRecord = (
            Vec<ClientOrderId>,
            Option<PositionId>,
            Option<ClientId>,
            Option<Params>,
        );

        #[derive(Debug)]
        struct SubmitOverrideStrategy {
            core: StrategyCore,
            orders: Vec<SubmittedOrderRecord>,
            lists: Vec<SubmittedListRecord>,
        }

        impl DataActor for SubmitOverrideStrategy {}

        nautilus_strategy!(SubmitOverrideStrategy, {
            fn submit_order(
                &mut self,
                order: OrderAny,
                position_id: Option<PositionId>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<()> {
                self.orders
                    .push((order.client_order_id(), position_id, client_id, params));
                Ok(())
            }

            fn submit_order_list(
                &mut self,
                orders: Vec<OrderAny>,
                position_id: Option<PositionId>,
                client_id: Option<ClientId>,
                params: Option<Params>,
            ) -> anyhow::Result<()> {
                let ids = orders.iter().map(Order::client_order_id).collect();
                self.lists.push((ids, position_id, client_id, params));
                Ok(())
            }
        });

        let mut strategy = SubmitOverrideStrategy {
            core: StrategyCore::new(StrategyConfig::default()),
            orders: Vec::new(),
            lists: Vec::new(),
        };

        let pos_id = PositionId::from("P-BUILDER-1");
        let client_id = ClientId::from("EXEC-1");
        let params = Params::new([("tag".to_string(), serde_json::json!("v1"))].into());
        let order_1 = make_initialized_market_order("O-OVR-1");
        let order_2 = make_initialized_market_order("O-OVR-2");
        let order_3 = make_initialized_market_order("O-OVR-3");
        let order_4 = make_initialized_market_order("O-OVR-4");
        let order_5 = make_initialized_market_order("O-OVR-5");

        strategy.submit_order_with(order_1.clone()).call().unwrap();
        let builder = strategy
            .submit_order_with(order_2.clone())
            .position_id(pos_id)
            .maybe_position_id(None)
            .maybe_client_id(Some(client_id))
            .maybe_params(Some(params.clone()));
        assert!(format!("{builder:?}").contains("SubmitOrderBuilder"));
        builder.call().unwrap();

        strategy
            .submit_order_list_with(vec![order_3.clone()])
            .call()
            .unwrap();
        let list_builder = strategy
            .submit_order_list_with(vec![order_4.clone()])
            .maybe_position_id(Some(pos_id))
            .client_id(client_id)
            .maybe_client_id(None)
            .params(params.clone())
            .maybe_params(None);
        assert!(format!("{list_builder:?}").contains("SubmitOrderListBuilder"));
        list_builder.call().unwrap();
        strategy
            .submit_order_list_with(vec![order_5.clone()])
            .position_id(pos_id)
            .client_id(client_id)
            .params(params.clone())
            .call()
            .unwrap();

        assert_eq!(
            strategy.orders,
            vec![
                (order_1.client_order_id(), None, None, None),
                (
                    order_2.client_order_id(),
                    None,
                    Some(client_id),
                    Some(params.clone()),
                ),
            ]
        );
        assert_eq!(
            strategy.lists,
            vec![
                (vec![order_3.client_order_id()], None, None, None),
                (vec![order_4.client_order_id()], Some(pos_id), None, None),
                (
                    vec![order_5.client_order_id()],
                    Some(pos_id),
                    Some(client_id),
                    Some(params),
                ),
            ]
        );
    }

    #[rstest]
    #[case::market_exit_only(false)]
    #[case::managed_stop_records_error(true)]
    fn test_detached_market_exit_finalization_seam_drives_timers_and_stop(
        #[case] manage_stop: bool,
    ) {
        let mut strategy = TestStrategy::new(StrategyConfig {
            strategy_id: Some(StrategyId::from("TEST-001")),
            order_id_tag: Some("001".to_string()),
            manage_stop,
            manage_gtd_expiry: true,
            ..Default::default()
        });

        let clock = register_strategy_with_clock(&mut strategy);
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::from(|_: TimeEvent| {}));
        Component::start(&mut strategy).unwrap();
        let actor_id = strategy.actor_id();
        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            handler,
        );

        // Verify GTD managed timer classification and native expiry
        let order = make_accepted_market_order("O-SEAM-GTD");
        add_order_to_cache(&strategy, &order);
        let gtd_timer = Ustr::from(&format!("GTD-EXPIRY:{}", order.client_order_id()));
        strategy
            .core
            .gtd_timers
            .insert(order.client_order_id(), gtd_timer);
        let gtd_event = TimeEvent::new(gtd_timer, UUID4::new(), 10.into(), 10.into());
        assert_eq!(
            managed_timer(&mut strategy, &gtd_event),
            Some(ManagedTimer::GtdExpiry)
        );
        expire_gtd_order_native(&mut strategy, &gtd_event);
        assert!(
            !strategy
                .core
                .gtd_timers
                .contains_key(&order.client_order_id())
        );
        assert_eq!(messages.get_messages().len(), 1);

        // Verify market-exit managed timer, finalization, and detached MarketExitStop
        if manage_stop {
            let stop_step = strategy.binding_begin_stop();
            assert!(matches!(stop_step, StopStep::ExitMarket));
            let exit_orders = strategy.binding_begin_market_exit().unwrap().unwrap();
            strategy.binding_complete_market_exit(exit_orders).unwrap();
            assert!(!strategy.binding_complete_stop(Ok(())));
        } else {
            let exit_orders = strategy.binding_begin_market_exit().unwrap().unwrap();
            strategy.binding_complete_market_exit(exit_orders).unwrap();
        }

        assert!(strategy.is_exiting());

        let exit_timer = Ustr::from(&strategy.core.market_exit_timer_name);
        let exit_event = TimeEvent::new(exit_timer, UUID4::new(), 20.into(), 20.into());
        assert_eq!(
            managed_timer(&mut strategy, &exit_event),
            Some(ManagedTimer::MarketExit)
        );
        // Open GTD order keeps market exit in progress until canceled
        assert!(!market_exit_finished(&mut strategy));

        let canceled = OrderCanceledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .maybe_venue_order_id(order.venue_order_id())
            .maybe_account_id(order.account_id())
            .build();
        strategy
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(canceled))
            .unwrap();
        assert!(market_exit_finished(&mut strategy));

        let stop = begin_market_exit_finalize(&mut strategy);
        assert!(!strategy.is_exiting());
        assert!(!strategy.core.pending_stop);

        if manage_stop {
            let stop = stop.expect("pending stop expected");
            assert!(format!("{stop:?}").contains("MarketExitStop"));
            log_market_exit_stop(actor_id);

            let errors = MarketExitStopErrors::enter();
            stop.finish(actor_id, Err(anyhow::anyhow!("detached stop failed")));
            assert!(errors.has_errors());
            let err = errors.finish(Ok(())).unwrap_err();
            assert!(err.to_string().contains("detached stop failed"));
        } else {
            assert!(stop.is_none());
        }
    }
}
