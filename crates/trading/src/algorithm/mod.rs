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

//! Execution algorithm infrastructure for order slicing and execution optimization.
//!
//! This module provides the [`ExecutionAlgorithm`] trait and supporting infrastructure
//! for implementing algorithms like TWAP (Time-Weighted Average Price) and VWAP
//! (Volume-Weighted Average Price) that slice large orders into smaller child orders.
//!
//! # Architecture
//!
//! Execution algorithms extend [`DataActor`] (not [`Strategy`](super::Strategy)) because:
//! - They don't own positions (the parent Strategy does).
//! - Spawned orders carry the parent Strategy's ID, not the algorithm's ID.
//! - They act as order processors/transformers, not position managers.
//!
//! # Order Flow
//!
//! 1. A Strategy submits an order with `exec_algorithm_id` set.
//! 2. The order is routed to the algorithm's `{id}.execute` endpoint.
//! 3. The algorithm receives the order via `on_order()`.
//! 4. The algorithm spawns child orders using `spawn_market()`, `spawn_limit()`, etc.
//! 5. Spawned orders are submitted through the `RiskEngine`.
//! 6. The algorithm receives fill events and manages remaining quantity.

use std::{
    cell::Cell,
    fmt::{Debug, Display},
    mem::DropGuard,
    ptr,
};

#[doc(hidden)]
pub mod binding;
pub mod config;
pub mod core;
pub mod split;
pub mod twap;

pub use core::{ExecutionAlgorithmCore, ExecutionAlgorithmNative, StrategyEventHandlers};

use binding::{
    ExecutionAlgorithmBinding, ExecutionAlgorithmIdentityBinding, ExecutionAlgorithmOrderBinding,
    ExecutionAlgorithmPrimaryBinding, ExecutionAlgorithmSpawnBinding,
    ExecutionAlgorithmSubmitParamsBinding, ExecutionAlgorithmSubscriptionBinding,
    ExecutionAlgorithmUnsubscribeBinding,
};
pub use config::{ExecutionAlgorithmConfig, ImportableExecutionAlgorithmConfig};
#[cfg(feature = "python")]
use nautilus_common::{actor::DataActorCore, python::actor::PyDataActorInner};
use nautilus_common::{
    actor::{
        DataActor, DataActorNative,
        data_actor::deliver,
        registry::{ActorEntry, actor_lifecycle_generation},
    },
    component::{component_state, reset_component},
    enums::{ComponentState, ComponentTrigger},
    logging::{CMD, EVT, RECV, SEND},
    messages::execution::{CancelOrder, ModifyOrder, SubmitOrder, TradingCommand},
    msgbus::{self, MessagingSwitchboard, TypedHandler},
    timer::TimeEvent,
};
use nautilus_core::{Params, UUID4, UnixNanos};
use nautilus_model::{
    enums::{OrderStatus, TimeInForce, TriggerType},
    events::{
        OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDenied,
        OrderEmulated, OrderEventAny, OrderExpired, OrderFillVoided, OrderFilled, OrderInitialized,
        OrderModifyDenied, OrderModifyRejected, OrderPendingCancel, OrderPendingUpdate,
        OrderRejected, OrderReleased, OrderSubmitted, OrderTriggered, OrderUpdated,
        PositionChanged, PositionClosed, PositionEvent, PositionOpened,
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, ExecAlgorithmId, PositionId, StrategyId, TraderId,
    },
    orders::{LimitOrder, MarketOrder, MarketToLimitOrder, Order, OrderAny, OrderError, OrderList},
    types::{Price, Quantity, quantity::QuantityRaw},
};
pub use split::{SplitAlgorithm, SplitAlgorithmConfig};
pub use twap::{TwapAlgorithm, TwapAlgorithmConfig};
use ustr::Ustr;

use crate::algorithm::core::SpawnReduction;

thread_local! {
    static PREPARED_RESET: Cell<Option<PreparedReset>> = const { Cell::new(None) };
}

#[derive(Clone, Copy)]
struct PreparedReset {
    id: Ustr,
    core: *const ExecutionAlgorithmCore,
    generation: u64,
}

/// Core trait for implementing execution algorithms in NautilusTrader.
///
/// Execution algorithms are specialized [`DataActor`]s that receive orders from strategies
/// and execute them by spawning child orders. They are used for order slicing algorithms
/// like TWAP and VWAP.
///
/// # Key Capabilities
///
/// - All [`DataActor`] capabilities (data subscriptions, event handling, timers)
/// - Order spawning (market, limit, market-to-limit)
/// - Order lifecycle management (submit, modify, cancel)
/// - Event filtering for algorithm-owned orders
///
/// When a reduced spawned order terminates with unfilled quantity, its reduction
/// is restored in primary quantity units while the primary remains locally
/// mutable. Submission handoff permanently ends restoration and late-fill
/// re-deduction. A caller-held primary value remains reduced and must be
/// discarded or refreshed from the cache before reuse.
///
/// # Implementation
///
/// Use the `nautilus_execution_algorithm!` macro to generate the native runtime
/// wiring and `ExecutionAlgorithm` implementation, including the required
/// `on_order()` method. Normal execution algorithm logic should call facade
/// methods such as `submit_order()`, `spawn_market()`, and
/// `unsubscribe_all_strategy_events()`. Native runtime code that needs the
/// internal core should use [`ExecutionAlgorithmNative`].
pub trait ExecutionAlgorithm: DataActor {
    /// Returns the execution algorithm ID.
    fn id(&self) -> ExecAlgorithmId
    where
        Self: ExecutionAlgorithmIdentityBinding,
    {
        self.binding_exec_algorithm_id()
    }

    /// Returns a clone of the submit command params stored for a primary order, if any.
    #[must_use]
    fn submit_params(&self, primary_id: &ClientOrderId) -> Option<Params>
    where
        Self: ExecutionAlgorithmSubmitParamsBinding,
    {
        self.binding_submit_params(primary_id)
    }

    /// Checks for scheduled work that cannot run after trader shutdown.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm has unfinished work.
    fn check_shutdown(&self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Executes a trading command.
    ///
    /// Dispatches `command` directly; trader-routed commands bypass overrides of this method and
    /// invoke [`on_order`](Self::on_order) or [`on_order_list`](Self::on_order_list).
    ///
    /// A registered algorithm outside `Running` denies submits, modifications, and cancellations.
    ///
    /// # Errors
    ///
    /// Returns an error if command handling fails.
    fn execute(&mut self, command: TradingCommand) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmNative,
        Self: 'static + std::fmt::Debug + Sized,
    {
        match with_denials(|events| begin_execute(self, command, events))? {
            Some(Primary::Order(order)) => self.on_order(order),
            Some(Primary::List(order_list, orders)) => self.on_order_list(order_list, orders),
            None => Ok(()),
        }
    }

    /// Runs canonical command execution for a synchronous entry, bypassing overrides of
    /// [`execute`](Self::execute) and invoking [`on_order`](Self::on_order) or
    /// [`on_order_list`](Self::on_order_list).
    ///
    /// The provided implementation holds access to the algorithm during command handling and
    /// submission hooks. Inactive-command denials publish after that step releases access; the
    /// default running modify and cancel handlers publish their own denials while the step holds
    /// access. An algorithm whose hooks run Python must override this to call `on_order` and
    /// `on_order_list` after releasing access.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm cannot be accessed or command handling fails.
    #[doc(hidden)]
    fn run_execute(entry: &ActorEntry<Self>, command: TradingCommand) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmNative + Debug + Sized + 'static,
    {
        with_denials(|events| {
            entry.step(|algo| match begin_execute(algo, command, events)? {
                Some(Primary::Order(order)) => algo.on_order(order),
                Some(Primary::List(order_list, orders)) => algo.on_order_list(order_list, orders),
                None => Ok(()),
            })?
        })
    }

    /// Called when a primary order is received for execution.
    ///
    /// Override this method to implement the algorithm's order slicing logic.
    ///
    /// # Errors
    ///
    /// Returns an error if order handling fails.
    fn on_order(&mut self, order: OrderAny) -> anyhow::Result<()>;

    /// Called when an order list is received for execution.
    ///
    /// Override this method to handle order lists. The default implementation
    /// processes each order individually.
    ///
    /// # Errors
    ///
    /// Returns an error if order list handling fails.
    fn on_order_list(
        &mut self,
        _order_list: OrderList,
        orders: Vec<OrderAny>,
    ) -> anyhow::Result<()> {
        for order in orders {
            self.on_order(order)?;
        }
        Ok(())
    }

    /// Denies an order by applying and publishing an `OrderDenied` event.
    ///
    /// An order absent from the cache is added first, with its `OrderInitialized` event published
    /// before the denial. A closed cached order is left unchanged. Use an `OrderDeniedReason`
    /// string for the standardized reason.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The algorithm is not registered with a trader.
    /// - The order cannot be added to the cache.
    /// - The denial cannot be applied, including an invalid order state transition.
    ///
    /// No event is published when the denial cannot be applied.
    fn deny_order(&mut self, order: &OrderAny, reason: Ustr) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmOrderBinding,
    {
        self.binding_deny_order(order, reason)
    }

    /// Handles a cancel order command for algorithm-managed orders.
    ///
    /// Cancels locally held orders and forwards direct cancels for dispatched orders
    /// to execution. The execution client already handles venue-wide cancellations.
    /// Unknown or closed orders produce `OrderCancelDenied`.
    ///
    /// # Errors
    ///
    /// Returns an error if cancellation fails.
    fn handle_cancel_order(&mut self, command: CancelOrder) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmNative,
    {
        handle_cancel_order(self, command)
    }

    /// Handles a modify order command for algorithm-managed orders.
    ///
    /// Active-local orders are left unchanged because the algorithm owns their execution state.
    ///
    /// # Errors
    ///
    /// Returns an error if command handling fails.
    fn handle_modify_order(&mut self, command: ModifyOrder) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmNative,
    {
        let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(self);

        let reason = {
            let cache = core.cache_ref();
            match cache.order(&command.client_order_id) {
                None => "Order not found in cache",
                Some(order) if order.is_closed() => "Order already closed",
                Some(order) if order.is_active_local() => {
                    "Order is being executed by this algorithm"
                }
                Some(_) => "Order is not active-local",
            }
        };

        with_denials(|events| deny_modify_command(core, &command, reason, events))
    }

    /// Generates an `OrderCanceled` event for an order.
    fn generate_order_canceled(
        &mut self,
        order: &OrderAny,
        causation_id: Option<UUID4>,
    ) -> OrderCanceled
    where
        Self: ExecutionAlgorithmNative,
    {
        generate_order_canceled_native(
            ExecutionAlgorithmNative::exec_algorithm_core_mut(self),
            order,
            causation_id,
        )
    }

    /// Generates an `OrderPendingUpdate` event for an order.
    fn generate_order_pending_update(
        &mut self,
        order: &OrderAny,
        command_id: UUID4,
        quantity: Option<Quantity>,
    ) -> OrderPendingUpdate
    where
        Self: ExecutionAlgorithmNative,
    {
        generate_order_pending_update_native(
            ExecutionAlgorithmNative::exec_algorithm_core_mut(self),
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
        Self: ExecutionAlgorithmNative,
    {
        generate_order_pending_cancel_native(
            ExecutionAlgorithmNative::exec_algorithm_core_mut(self),
            order,
            command_id,
        )
    }

    // panics-doc-ok
    /// Spawns a market order from a primary order.
    ///
    /// Creates a new market order with:
    /// - A client order ID derived from the primary's client order ID.
    ///   The native binding uses [`ExecutionAlgorithmCore::spawn_client_order_id`].
    /// - The primary order's trader ID, strategy ID, and instrument ID.
    /// - The algorithm's `exec_algorithm_id`.
    /// - `exec_spawn_id` set to the primary order's client order ID.
    ///
    /// If `reduce_primary` is true, the primary order's quantity is reduced by
    /// the spawned quantity. Unfilled quantity is restored when the spawn is
    /// denied, rejected, canceled, expired, or refused before submission while
    /// the primary remains locally mutable. Converted quote-quantity spawns are
    /// restored proportionally in primary units. Late fills re-deduct restored
    /// quantity until primary submission is handed off.
    ///
    /// # Errors
    ///
    /// Returns an error if the spawned order parameters are invalid. Failed
    /// construction leaves primary quantity and pending spawn reductions unchanged.
    /// The native binding consumes a child ID before it validates the order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - Construction succeeds on the native binding, `reduce_primary` is true, and
    ///   `quantity` exceeds the primary order's `leaves_qty`.
    /// - Construction succeeds on the native binding, `reduce_primary` is true, and
    ///   updating the primary order in the cache fails.
    fn spawn_market(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
        time_in_force: TimeInForce,
        reduce_only: bool,
        tags: Option<Vec<Ustr>>,
        reduce_primary: bool,
    ) -> Result<MarketOrder, OrderError>
    where
        Self: ExecutionAlgorithmSpawnBinding,
    {
        self.binding_spawn_market(
            primary,
            quantity,
            time_in_force,
            reduce_only,
            tags,
            reduce_primary,
        )
    }

    // panics-doc-ok
    /// Spawns a limit order from a primary order.
    ///
    /// Creates a new limit order with:
    /// - A child client order ID derived from the primary's client order ID.
    ///   The native binding uses [`ExecutionAlgorithmCore::spawn_client_order_id`]
    /// - The primary order's trader ID, strategy ID, and instrument ID
    /// - The algorithm's `exec_algorithm_id`
    /// - `exec_spawn_id` set to the primary order's client order ID
    ///
    /// `submit_order` refuses the returned order when `emulation_trigger` is
    /// `Some`; use `None` for an order that the execution algorithm will submit.
    ///
    /// If `reduce_primary` is true, the primary order's quantity is reduced by
    /// the spawned quantity. Unfilled quantity is restored when the spawn is
    /// denied, rejected, canceled, expired, or refused before submission while
    /// the primary remains locally mutable. Converted quote-quantity spawns are
    /// restored proportionally in primary units. Late fills re-deduct restored
    /// quantity until primary submission is handed off.
    ///
    /// # Errors
    ///
    /// Returns an error if the spawned order parameters are invalid. Failed
    /// construction leaves primary quantity and pending spawn reductions unchanged.
    /// The native binding consumes a child ID before it validates the order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - Construction succeeds on the native binding, `reduce_primary` is true, and
    ///   `quantity` exceeds the primary order's `leaves_qty`.
    /// - Construction succeeds on the native binding, `reduce_primary` is true, and
    ///   updating the primary order in the cache fails.
    #[expect(clippy::too_many_arguments)]
    fn spawn_limit(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
        price: Price,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        post_only: bool,
        reduce_only: bool,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        tags: Option<Vec<Ustr>>,
        reduce_primary: bool,
    ) -> Result<LimitOrder, OrderError>
    where
        Self: ExecutionAlgorithmBinding,
    {
        self.binding_spawn_limit(
            primary,
            quantity,
            price,
            time_in_force,
            expire_time,
            post_only,
            reduce_only,
            display_qty,
            emulation_trigger,
            tags,
            reduce_primary,
        )
    }

    // panics-doc-ok
    /// Spawns a market-to-limit order from a primary order.
    ///
    /// Creates a new market-to-limit order with:
    /// - A client order ID derived from the primary's client order ID.
    ///   The native binding uses [`ExecutionAlgorithmCore::spawn_client_order_id`].
    /// - The primary order's trader ID, strategy ID, and instrument ID.
    /// - The algorithm's `exec_algorithm_id`.
    /// - `exec_spawn_id` set to the primary order's client order ID.
    ///
    /// If `reduce_primary` is true, the primary order's quantity is reduced by
    /// the spawned quantity. Unfilled quantity is restored when the spawn is
    /// denied, rejected, canceled, expired, or refused before submission while
    /// the primary remains locally mutable. Converted quote-quantity spawns are
    /// restored proportionally in primary units. Late fills re-deduct restored
    /// quantity until primary submission is handed off.
    ///
    /// `emulation_trigger` is accepted for signature parity and is not applied:
    /// a `MARKET_TO_LIMIT` order is always initialized with no emulation trigger
    /// and cannot be emulated.
    ///
    /// # Errors
    ///
    /// Returns an error if the spawned order parameters are invalid. Failed
    /// construction leaves primary quantity and pending spawn reductions unchanged.
    /// The native binding consumes a child ID before it validates the order.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - Construction succeeds on the native binding, `reduce_primary` is true, and
    ///   `quantity` exceeds the primary order's `leaves_qty`.
    /// - Construction succeeds on the native binding, `reduce_primary` is true, and
    ///   updating the primary order in the cache fails.
    #[expect(clippy::too_many_arguments)]
    fn spawn_market_to_limit(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        reduce_only: bool,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        tags: Option<Vec<Ustr>>,
        reduce_primary: bool,
    ) -> Result<MarketToLimitOrder, OrderError>
    where
        Self: ExecutionAlgorithmSpawnBinding,
    {
        self.binding_spawn_market_to_limit(
            primary,
            quantity,
            time_in_force,
            expire_time,
            reduce_only,
            display_qty,
            emulation_trigger,
            tags,
            reduce_primary,
        )
    }

    // panics-doc-ok
    /// Reduces the primary order's quantity by the spawn quantity.
    ///
    /// Generates an `OrderUpdated` event and applies it to the primary order,
    /// then updates the order in the cache.
    ///
    /// # Panics
    ///
    /// Panics if:
    /// - `spawn_qty` exceeds the primary order's `leaves_qty` on the native binding.
    /// - Updating the primary order in the cache fails on the native binding.
    fn reduce_primary_order(&mut self, primary: &mut OrderAny, spawn_qty: Quantity)
    where
        Self: ExecutionAlgorithmPrimaryBinding,
    {
        self.binding_reduce_primary_order(primary, spawn_qty);
    }

    /// Restores a spawn reduction while the cached primary order remains local.
    ///
    /// The quantity deducted from the cached primary order is restored up to the
    /// spawned order's unfilled proportion in primary units. Tracked fill voids
    /// return only the additional budget released by the correction. Primaries handed
    /// off for submission retain their committed quantity. Uncompensated
    /// late-fill debt on the primary is discharged before quantity is returned.
    ///
    /// `refused_before_submission` selects whether the restoration log records a
    /// refusal or an order update.
    fn restore_primary_order_quantity(&mut self, order: &OrderAny, refused_before_submission: bool)
    where
        Self: ExecutionAlgorithmPrimaryBinding,
    {
        self.binding_restore_primary_order_quantity(order, refused_before_submission);
    }

    /// Re-deducts a late spawn fill from a previously restored local primary order.
    fn rededuct_late_spawn_fill(&mut self, order: &OrderAny)
    where
        Self: ExecutionAlgorithmPrimaryBinding,
    {
        self.binding_rededuct_late_spawn_fill(order);
    }

    /// Submits an order to the execution engine via the risk engine.
    ///
    /// The command's `order_init` carries the order's current values, so a quantity,
    /// price or trigger price changed in place before submission reaches the venue.
    ///
    /// Orders carrying a live emulation trigger are refused before submission.
    /// For new or locally active spawned orders with a pending primary reduction,
    /// emulation refusal restores unfilled quantity to a locally active primary
    /// that has not been handed off, publishing `OrderUpdated` when its quantity changes.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The algorithm is not registered.
    /// - A cached order with the same client order ID is not `INITIALIZED`, `EMULATED`,
    ///   or `RELEASED`.
    /// - The order carries a live emulation trigger.
    /// - Order submission fails.
    fn submit_order(
        &mut self,
        order: OrderAny,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
    ) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmBinding,
    {
        self.binding_submit_order(order, position_id, client_id)
    }

    /// Modifies an order.
    ///
    /// # Errors
    ///
    /// Returns an error if all supplied values are absent or unchanged, or if
    /// order modification fails.
    fn modify_order(
        &mut self,
        order: &mut OrderAny,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        client_id: Option<ClientId>,
    ) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmOrderBinding,
    {
        self.binding_modify_order(order, quantity, price, trigger_price, client_id)
    }

    /// Modifies an INITIALIZED or RELEASED order in place without sending a command.
    ///
    /// This is useful for adjusting order parameters before submission. The order
    /// is updated locally by applying an `OrderUpdated` event and updating the cache.
    ///
    /// At least one parameter must differ from the current order values.
    ///
    /// # Errors
    ///
    /// Returns an error if the order status is not INITIALIZED or RELEASED,
    /// or if no parameters would change.
    fn modify_order_in_place(
        &mut self,
        order: &mut OrderAny,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmOrderBinding,
    {
        self.binding_modify_order_in_place(order, quantity, price, trigger_price)
    }

    /// Cancels an order.
    ///
    /// # Errors
    ///
    /// Returns an error if order cancellation fails.
    fn cancel_order(
        &mut self,
        order: &mut OrderAny,
        client_id: Option<ClientId>,
    ) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmOrderBinding,
    {
        self.binding_cancel_order(order, client_id)
    }

    /// Subscribes to events from a strategy.
    ///
    /// Native command execution installs strategy subscriptions automatically without invoking
    /// overrides of this method.
    fn subscribe_to_strategy_events(&mut self, strategy_id: StrategyId)
    where
        Self: ExecutionAlgorithmSubscriptionBinding,
    {
        self.binding_subscribe_to_strategy_events(strategy_id);
    }

    /// Unsubscribes from all strategy event handlers.
    ///
    /// This should be called before reset to properly clean up msgbus subscriptions.
    fn unsubscribe_all_strategy_events(&mut self)
    where
        Self: ExecutionAlgorithmUnsubscribeBinding,
    {
        self.binding_unsubscribe_all_strategy_events();
    }

    /// Handles an order event, filtering for algorithm-owned orders.
    ///
    /// For registered algorithms, spawn accounting runs in every component state.
    /// Order callbacks require the running state before and after accounting.
    fn handle_order_event(&mut self, event: OrderEventAny)
    where
        Self: ExecutionAlgorithmNative,
    {
        if !maintain_order_event(self, &event, true) {
            return;
        }

        dispatch_order_event(self, event);
    }

    /// Handles a position event.
    fn handle_position_event(&mut self, event: PositionEvent)
    where
        Self: ExecutionAlgorithmNative,
    {
        if !maintain_position_event(self, &event, true) {
            return;
        }

        dispatch_position_event(self, event);
    }

    /// Called when the algorithm is started.
    ///
    /// Override this method to implement custom initialization logic.
    ///
    /// # Errors
    ///
    /// Returns an error if start fails.
    fn on_start(&mut self) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmNative,
    {
        let id = ExecutionAlgorithmNative::exec_algorithm_core(self).exec_algorithm_id;
        log::info!("Starting {id}");
        Ok(())
    }

    /// Called when the algorithm is stopped.
    ///
    /// # Errors
    ///
    /// Returns an error if stop fails.
    fn on_stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called when the algorithm is resumed.
    ///
    /// # Errors
    ///
    /// Returns an error if resume fails.
    fn on_resume(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called when the algorithm is reset.
    ///
    /// The default implementation unsubscribes from strategy events and resets the algorithm core.
    /// When the trader resets the algorithm, it clears this state before invoking the hook.
    /// Forwarding to the default during that reset preserves state set by the hook.
    ///
    /// # Errors
    ///
    /// Returns an error if reset fails.
    fn on_reset(&mut self) -> anyhow::Result<()>
    where
        Self: ExecutionAlgorithmNative,
    {
        reset_state_if_needed(self);
        Ok(())
    }

    /// Called when a time event is received.
    ///
    /// Override this method for timer-based algorithms like TWAP.
    ///
    /// # Errors
    ///
    /// Returns an error if time event handling fails.
    fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
        Ok(())
    }

    /// Called when an order is initialized.
    #[allow(unused_variables)]
    fn on_order_initialized(&mut self, event: OrderInitialized) {}

    /// Called when an order is denied.
    #[allow(unused_variables)]
    fn on_order_denied(&mut self, event: OrderDenied) {}

    /// Called when an order is emulated.
    #[allow(unused_variables)]
    fn on_order_emulated(&mut self, event: OrderEmulated) {}

    /// Called when an order is released from emulation.
    #[allow(unused_variables)]
    fn on_order_released(&mut self, event: OrderReleased) {}

    /// Called when an order is submitted.
    #[allow(unused_variables)]
    fn on_order_submitted(&mut self, event: OrderSubmitted) {}

    /// Called when an order is rejected.
    #[allow(unused_variables)]
    fn on_order_rejected(&mut self, event: OrderRejected) {}

    /// Called when an order is accepted.
    #[allow(unused_variables)]
    fn on_order_accepted(&mut self, event: OrderAccepted) {}

    /// Called when an order is canceled.
    #[allow(unused_variables)]
    fn on_algo_order_canceled(&mut self, event: OrderCanceled) {}

    /// Called when an order expires.
    #[allow(unused_variables)]
    fn on_order_expired(&mut self, event: OrderExpired) {}

    /// Called when an order is triggered.
    #[allow(unused_variables)]
    fn on_order_triggered(&mut self, event: OrderTriggered) {}

    /// Called when an order modification is pending.
    #[allow(unused_variables)]
    fn on_order_pending_update(&mut self, event: OrderPendingUpdate) {}

    /// Called when an order cancellation is pending.
    #[allow(unused_variables)]
    fn on_order_pending_cancel(&mut self, event: OrderPendingCancel) {}

    /// Called when a modify command is proven not sent; the order remains otherwise unchanged.
    #[allow(unused_variables)]
    fn on_order_modify_denied(&mut self, event: OrderModifyDenied) {}

    /// Called when an order modification is rejected.
    #[allow(unused_variables)]
    fn on_order_modify_rejected(&mut self, event: OrderModifyRejected) {}

    /// Called when a cancel command is proven not sent; the order remains otherwise unchanged.
    #[allow(unused_variables)]
    fn on_order_cancel_denied(&mut self, event: OrderCancelDenied) {}

    /// Called when an order cancellation is rejected.
    #[allow(unused_variables)]
    fn on_order_cancel_rejected(&mut self, event: OrderCancelRejected) {}

    /// Called when an order is updated.
    #[allow(unused_variables)]
    fn on_order_updated(&mut self, event: OrderUpdated) {}

    /// Called when an order is filled.
    #[allow(unused_variables)]
    fn on_algo_order_filled(&mut self, event: OrderFilled) {}

    /// Called when an applied order fill is partly or fully voided.
    #[allow(unused_variables)]
    fn on_order_fill_voided(&mut self, event: &OrderFillVoided) {}

    /// Called for any order event (after specific handler).
    #[allow(unused_variables)]
    fn on_order_event(&mut self, event: OrderEventAny) {}

    /// Called when a position is opened.
    #[allow(unused_variables)]
    fn on_position_opened(&mut self, event: PositionOpened) {}

    /// Called when a position is changed.
    #[allow(unused_variables)]
    fn on_position_changed(&mut self, event: PositionChanged) {}

    /// Called when a position is closed.
    #[allow(unused_variables)]
    fn on_position_closed(&mut self, event: PositionClosed) {}

    /// Called for any position event (after specific handler).
    #[allow(unused_variables)]
    fn on_position_event(&mut self, event: PositionEvent) {}
}

impl<T> ExecutionAlgorithmBinding for T
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    fn binding_spawn_limit(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
        price: Price,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        post_only: bool,
        reduce_only: bool,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        tags: Option<Vec<Ustr>>,
        reduce_primary: bool,
    ) -> Result<LimitOrder, OrderError> {
        let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(self);
        let client_order_id = core.spawn_client_order_id(&primary.client_order_id());
        let ts_init = core.clock_mut().timestamp_ns();
        let exec_algorithm_id = core.exec_algorithm_id;

        let spawned = LimitOrder::new_checked(
            primary.trader_id(),
            primary.strategy_id(),
            primary.instrument_id(),
            client_order_id,
            primary.order_side(),
            quantity,
            price,
            time_in_force,
            expire_time,
            post_only,
            reduce_only,
            primary.is_quote_quantity(),
            display_qty,
            emulation_trigger,
            None, // trigger_instrument_id
            primary.contingency_type(),
            primary.order_list_id(),
            primary.linked_order_ids().map(<[ClientOrderId]>::to_vec),
            primary.parent_order_id(),
            Some(exec_algorithm_id),
            primary.exec_algorithm_params().cloned(),
            Some(primary.client_order_id()),
            tags.or_else(|| primary.tags().map(<[Ustr]>::to_vec)),
            UUID4::new(),
            ts_init,
        )?;

        if reduce_primary {
            reduce_primary_for_spawn(self, primary, client_order_id, quantity);
        }

        Ok(spawned)
    }

    fn binding_submit_order(
        &mut self,
        order: OrderAny,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
    ) -> anyhow::Result<()> {
        let primary_id = order
            .exec_spawn_id()
            .unwrap_or_else(|| order.client_order_id());
        let params = self.exec_algorithm_core().submit_params(&primary_id);
        submit_order_with_params(self, &order, position_id, client_id, params)
    }
}

impl<T> ExecutionAlgorithmIdentityBinding for T
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    fn binding_exec_algorithm_id(&self) -> ExecAlgorithmId {
        ExecutionAlgorithmNative::exec_algorithm_core(self).exec_algorithm_id
    }
}

impl<T> ExecutionAlgorithmSubmitParamsBinding for T
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    fn binding_submit_params(&self, primary_id: &ClientOrderId) -> Option<Params> {
        ExecutionAlgorithmNative::exec_algorithm_core(self).submit_params(primary_id)
    }
}

impl<T> ExecutionAlgorithmSpawnBinding for T
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    fn binding_spawn_market(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
        time_in_force: TimeInForce,
        reduce_only: bool,
        tags: Option<Vec<Ustr>>,
        reduce_primary: bool,
    ) -> Result<MarketOrder, OrderError> {
        let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(self);
        let client_order_id = core.spawn_client_order_id(&primary.client_order_id());
        let ts_init = core.clock_mut().timestamp_ns();
        let exec_algorithm_id = core.exec_algorithm_id;

        let spawned = MarketOrder::new_checked(
            primary.trader_id(),
            primary.strategy_id(),
            primary.instrument_id(),
            client_order_id,
            primary.order_side(),
            quantity,
            time_in_force,
            UUID4::new(),
            ts_init,
            reduce_only,
            primary.is_quote_quantity(),
            primary.contingency_type(),
            primary.order_list_id(),
            primary.linked_order_ids().map(<[ClientOrderId]>::to_vec),
            primary.parent_order_id(),
            Some(exec_algorithm_id),
            primary.exec_algorithm_params().cloned(),
            Some(primary.client_order_id()),
            tags.or_else(|| primary.tags().map(<[Ustr]>::to_vec)),
        )?;

        if reduce_primary {
            reduce_primary_for_spawn(self, primary, client_order_id, quantity);
        }

        Ok(spawned)
    }

    fn binding_spawn_market_to_limit(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        reduce_only: bool,
        display_qty: Option<Quantity>,
        _emulation_trigger: Option<TriggerType>,
        tags: Option<Vec<Ustr>>,
        reduce_primary: bool,
    ) -> Result<MarketToLimitOrder, OrderError> {
        let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(self);
        let client_order_id = core.spawn_client_order_id(&primary.client_order_id());
        let ts_init = core.clock_mut().timestamp_ns();
        let exec_algorithm_id = core.exec_algorithm_id;

        let spawned = MarketToLimitOrder::new_checked(
            primary.trader_id(),
            primary.strategy_id(),
            primary.instrument_id(),
            client_order_id,
            primary.order_side(),
            quantity,
            time_in_force,
            expire_time,
            false, // post_only
            reduce_only,
            primary.is_quote_quantity(),
            display_qty,
            primary.contingency_type(),
            primary.order_list_id(),
            primary.linked_order_ids().map(<[ClientOrderId]>::to_vec),
            primary.parent_order_id(),
            Some(exec_algorithm_id),
            primary.exec_algorithm_params().cloned(),
            Some(primary.client_order_id()),
            tags.or_else(|| primary.tags().map(<[Ustr]>::to_vec)),
            UUID4::new(),
            ts_init,
        )?;

        if reduce_primary {
            reduce_primary_for_spawn(self, primary, client_order_id, quantity);
        }

        Ok(spawned)
    }
}

impl<T> ExecutionAlgorithmPrimaryBinding for T
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    fn binding_reduce_primary_order(&mut self, primary: &mut OrderAny, spawn_qty: Quantity) {
        reduce_primary_order_native(
            ExecutionAlgorithmNative::exec_algorithm_core_mut(self),
            primary,
            spawn_qty,
        );
    }

    fn binding_restore_primary_order_quantity(
        &mut self,
        order: &OrderAny,
        refused_before_submission: bool,
    ) {
        restore_primary_order_quantity_native(
            ExecutionAlgorithmNative::exec_algorithm_core_mut(self),
            order,
            refused_before_submission,
        );
    }

    fn binding_rededuct_late_spawn_fill(&mut self, order: &OrderAny) {
        rededuct_late_spawn_fill_native(
            ExecutionAlgorithmNative::exec_algorithm_core_mut(self),
            order,
        );
    }
}

impl<T> ExecutionAlgorithmOrderBinding for T
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    fn binding_deny_order(&mut self, order: &OrderAny, reason: Ustr) -> anyhow::Result<()> {
        let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(self);
        let cause = core.submit_command_id(&order.client_order_id());
        with_denials(|events| deny_primary(core, order, reason, cause, events))
    }

    fn binding_modify_order(
        &mut self,
        order: &mut OrderAny,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        client_id: Option<ClientId>,
    ) -> anyhow::Result<()> {
        let qty_changing = quantity.is_some_and(|q| q != order.quantity());
        let price_changing = price.is_some() && price != order.price();
        let trigger_changing = trigger_price.is_some() && trigger_price != order.trigger_price();
        if !qty_changing && !price_changing && !trigger_changing {
            anyhow::bail!(
                "Cannot create command ModifyOrder: \
                quantity, price, and trigger were either None \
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

        let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(self);
        let trader_id = registered_trader_id(core)?;
        let strategy_id = order.strategy_id();

        let command_id = UUID4::new();

        if !order.is_active_local() {
            required_account_id(order, "pending update")?;
            let pending_quantity = order.pending_update_quantity(quantity);
            let event =
                generate_order_pending_update_native(core, order, command_id, pending_quantity);
            let event = OrderEventAny::PendingUpdate(event);

            {
                let cache_rc = core.cache_rc();
                let mut cache = cache_rc.borrow_mut();
                match cache.update_order(&event) {
                    Ok(updated) => *order = updated,
                    Err(e)
                        if matches!(
                            e.downcast_ref::<OrderError>(),
                            Some(OrderError::InvalidStateTransition)
                        ) =>
                    {
                        log::warn!("InvalidStateTrigger: {e}, did not apply pending update event");
                        return Ok(());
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
        }

        let ts_init = core.clock_mut().timestamp_ns();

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
            ts_init,
            None, // params,
            None, // correlation_id
            None, // causation_id
        );

        if core.config.log_commands {
            let id = &core.actor.actor_id;
            log::info!("{id} {SEND}{CMD} {command}");
        }

        let has_emulation_trigger = order.emulation_trigger().is_some();
        if order.is_emulated() || has_emulation_trigger {
            msgbus::send_trading_command(
                MessagingSwitchboard::order_emulator_execute(),
                TradingCommand::ModifyOrder(command),
            );
        } else {
            msgbus::send_trading_command(
                MessagingSwitchboard::risk_engine_queue_execute(),
                TradingCommand::ModifyOrder(command),
            );
        }

        Ok(())
    }

    fn binding_modify_order_in_place(
        &mut self,
        order: &mut OrderAny,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) -> anyhow::Result<()> {
        let status = order.status();
        if status != OrderStatus::Initialized && status != OrderStatus::Released {
            anyhow::bail!(
                "Cannot modify order in place: status is {status:?}, expected INITIALIZED or RELEASED"
            );
        }

        if price.is_some() && order.price().is_none() {
            anyhow::bail!(
                "Cannot modify order in place: {} orders do not have a LIMIT price",
                order.order_type()
            );
        }

        if trigger_price.is_some() && order.trigger_price().is_none() {
            anyhow::bail!(
                "Cannot modify order in place: {} orders do not have a STOP trigger price",
                order.order_type()
            );
        }

        let qty_changing = quantity.is_some_and(|q| q != order.quantity());
        let price_changing = price.is_some() && price != order.price();
        let trigger_changing = trigger_price.is_some() && trigger_price != order.trigger_price();
        if !qty_changing && !price_changing && !trigger_changing {
            anyhow::bail!("Cannot modify order in place: no parameters differ from current values");
        }

        let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(self);
        let ts_now = core.clock_mut().timestamp_ns();

        let updated = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            quantity.unwrap_or_else(|| order.quantity()),
            UUID4::new(),
            ts_now,
            ts_now,
            false, // reconciliation
            order.venue_order_id(),
            order.account_id(),
            price,
            trigger_price,
            None, // protection_price
            order.is_quote_quantity(),
            None,
        );

        let event = OrderEventAny::Updated(updated);

        {
            let cache_rc = core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            *order = cache.update_order(&event)?;
        }

        publish_order_event(&event);

        Ok(())
    }

    fn binding_cancel_order(
        &mut self,
        order: &mut OrderAny,
        client_id: Option<ClientId>,
    ) -> anyhow::Result<()> {
        if order.is_closed() || order.is_pending_cancel() {
            log::warn!(
                "Cannot cancel order: state is {:?}, {order:?}",
                order.status()
            );
            return Ok(());
        }

        let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(self);
        let trader_id = registered_trader_id(core)?;
        let strategy_id = order.strategy_id();

        let command_id = UUID4::new();

        if !order.is_active_local() {
            required_account_id(order, "pending cancel")?;
            let event = generate_order_pending_cancel_native(core, order, command_id);
            let event = OrderEventAny::PendingCancel(event);

            {
                let cache_rc = core.cache_rc();
                let mut cache = cache_rc.borrow_mut();
                match cache.update_order(&event) {
                    Ok(updated) => *order = updated,
                    Err(e)
                        if matches!(
                            e.downcast_ref::<OrderError>(),
                            Some(OrderError::InvalidStateTransition)
                        ) =>
                    {
                        log::warn!("InvalidStateTrigger: {e}, did not apply pending cancel event");
                        return Ok(());
                    }
                    Err(e) => return Err(e),
                }
            }

            let topic = format!("events.order.{strategy_id}");
            msgbus::publish_order_event(topic.into(), &event);
            msgbus::publish_order_event(
                msgbus::switchboard::get_order_pending_cancel_topic(order.instrument_id()),
                &event,
            );
        }

        let ts_init = core.clock_mut().timestamp_ns();

        let command = CancelOrder::new(
            trader_id,
            client_id,
            strategy_id,
            order.instrument_id(),
            order.client_order_id(),
            order.venue_order_id(),
            command_id,
            ts_init,
            None, // params,
            None, // correlation_id
            None, // causation_id
        );

        if core.config.log_commands {
            let id = &core.actor.actor_id;
            log::info!("{id} {SEND}{CMD} {command}");
        }

        let has_emulation_trigger = order.emulation_trigger().is_some();
        if order.is_emulated() || order.status() == OrderStatus::Released || has_emulation_trigger {
            msgbus::send_trading_command(
                MessagingSwitchboard::order_emulator_execute(),
                TradingCommand::CancelOrder(command),
            );
        } else {
            msgbus::send_trading_command(
                MessagingSwitchboard::exec_engine_queue_execute(),
                TradingCommand::CancelOrder(command),
            );
        }

        Ok(())
    }
}

impl<T> ExecutionAlgorithmSubscriptionBinding for T
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + Debug + 'static,
{
    fn binding_subscribe_to_strategy_events(&mut self, strategy_id: StrategyId) {
        subscribe_to_strategy_events_native::<Self>(self.exec_algorithm_core_mut(), strategy_id);
    }
}

impl<T> ExecutionAlgorithmUnsubscribeBinding for T
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    fn binding_unsubscribe_all_strategy_events(&mut self) {
        unsubscribe_all_strategy_events_native(self.exec_algorithm_core_mut());
    }
}

/// Installs native strategy order and position event subscriptions using the algorithm core.
///
/// Delivers events through [`ExecutionAlgorithm::handle_order_event`] and
/// [`ExecutionAlgorithm::handle_position_event`] on the algorithm of type `T` registered under
/// the core's actor ID. A repeat call for a strategy that is already subscribed leaves the
/// existing handlers in place.
#[doc(hidden)]
pub fn subscribe_to_strategy_events_native<T>(
    core: &mut ExecutionAlgorithmCore,
    strategy_id: StrategyId,
) where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + Debug + 'static,
{
    if core.is_strategy_subscribed(&strategy_id) {
        return;
    }

    let actor_id = core.actor.actor_id.inner();

    let order_topic = format!("events.order.{strategy_id}");
    let order_actor_id = actor_id;

    let order_handler = TypedHandler::from(move |event: &OrderEventAny| {
        let delivered = deliver(
            order_actor_id,
            event,
            |algo: &mut T, event: &OrderEventAny| {
                algo.handle_order_event(event.clone());
            },
        );

        if !delivered {
            log::error!("ExecutionAlgorithm {order_actor_id} not found for order event handling");
        }
    });

    msgbus::subscribe_order_events(order_topic.clone().into(), order_handler.clone(), None);

    let position_topic = format!("events.position.{strategy_id}");

    let position_handler = TypedHandler::from(move |event: &PositionEvent| {
        let delivered = deliver(actor_id, event, |algo: &mut T, event: &PositionEvent| {
            algo.handle_position_event(event.clone());
        });

        if !delivered {
            log::error!("ExecutionAlgorithm {actor_id} not found for position event handling");
        }
    });

    msgbus::subscribe_position_events(
        position_topic.clone().into(),
        position_handler.clone(),
        None,
    );

    let handlers = StrategyEventHandlers {
        order_topic,
        order_handler,
        position_topic,
        position_handler,
    };

    core.store_strategy_event_handlers(strategy_id, handlers);

    core.add_subscribed_strategy(strategy_id);
    log::info!("Subscribed to events for strategy {strategy_id}");
}

/// Dispatches an order event to the specific [`ExecutionAlgorithm`] hook and then
/// [`ExecutionAlgorithm::on_order_event`].
///
/// Runtime hosts and adapters call this after framework maintenance admits the event.
pub fn dispatch_order_event<T>(algo: &mut T, event: OrderEventAny)
where
    T: ExecutionAlgorithm + ?Sized,
{
    match &event {
        OrderEventAny::Initialized(e) => algo.on_order_initialized(e.clone()),
        OrderEventAny::Denied(e) => algo.on_order_denied(*e),
        OrderEventAny::Emulated(e) => algo.on_order_emulated(*e),
        OrderEventAny::Released(e) => algo.on_order_released(*e),
        OrderEventAny::Submitted(e) => algo.on_order_submitted(*e),
        OrderEventAny::Rejected(e) => algo.on_order_rejected(*e),
        OrderEventAny::Accepted(e) => algo.on_order_accepted(*e),
        OrderEventAny::Canceled(e) => algo.on_algo_order_canceled(*e),
        OrderEventAny::Expired(e) => algo.on_order_expired(*e),
        OrderEventAny::Triggered(e) => algo.on_order_triggered(*e),
        OrderEventAny::PendingUpdate(e) => algo.on_order_pending_update(*e),
        OrderEventAny::PendingCancel(e) => algo.on_order_pending_cancel(*e),
        OrderEventAny::ModifyDenied(e) => algo.on_order_modify_denied(*e),
        OrderEventAny::ModifyRejected(e) => algo.on_order_modify_rejected(*e),
        OrderEventAny::CancelDenied(e) => algo.on_order_cancel_denied(*e),
        OrderEventAny::CancelRejected(e) => algo.on_order_cancel_rejected(*e),
        OrderEventAny::Updated(e) => algo.on_order_updated(*e),
        OrderEventAny::Filled(e) => algo.on_algo_order_filled(e.clone()),
        OrderEventAny::FillVoided(e) => algo.on_order_fill_voided(e),
    }

    algo.on_order_event(event);
}

/// Dispatches a position event to its specific [`ExecutionAlgorithm`] hook when one exists, then
/// [`ExecutionAlgorithm::on_position_event`]; [`PositionEvent::PositionAdjusted`] calls
/// [`ExecutionAlgorithm::on_position_event`] only.
///
/// Runtime hosts and adapters call this after framework maintenance admits the event.
pub fn dispatch_position_event<T>(algo: &mut T, event: PositionEvent)
where
    T: ExecutionAlgorithm + ?Sized,
{
    match &event {
        PositionEvent::PositionOpened(e) => algo.on_position_opened(e.clone()),
        PositionEvent::PositionChanged(e) => algo.on_position_changed(e.clone()),
        PositionEvent::PositionClosed(e) => algo.on_position_closed(e.clone()),
        PositionEvent::PositionAdjusted(_) => {}
    }

    algo.on_position_event(event);
}

fn generate_order_canceled_native(
    core: &mut ExecutionAlgorithmCore,
    order: &OrderAny,
    causation_id: Option<UUID4>,
) -> OrderCanceled {
    let ts_now = core.clock_mut().timestamp_ns();

    OrderCanceled::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        UUID4::new(),
        ts_now,
        ts_now,
        false, // reconciliation
        order.venue_order_id(),
        order.account_id(),
        None,
        causation_id,
    )
}

fn generate_order_pending_update_native(
    core: &mut ExecutionAlgorithmCore,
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
        false, // reconciliation
        order.venue_order_id(),
        quantity,
        Some(command_id),
    )
}

fn generate_order_pending_cancel_native(
    core: &mut ExecutionAlgorithmCore,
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
        false, // reconciliation
        order.venue_order_id(),
        Some(command_id),
    )
}

fn reduce_primary_order_native(
    core: &mut ExecutionAlgorithmCore,
    primary: &mut OrderAny,
    spawn_qty: Quantity,
) {
    let leaves_qty = primary.leaves_qty();
    assert!(
        leaves_qty >= spawn_qty,
        "Spawn quantity {spawn_qty} exceeds primary leaves_qty {leaves_qty}"
    );

    let primary_qty = primary.quantity();
    let mut new_qty = primary_qty - spawn_qty;
    new_qty.precision = primary_qty.precision;

    let causation_id = core.submit_command_id(&primary.client_order_id());
    update_primary_quantity(core, primary, new_qty, causation_id)
        .expect("Failed to update order in cache");
}

fn restore_primary_order_quantity_native(
    core: &mut ExecutionAlgorithmCore,
    order: &OrderAny,
    refused_before_submission: bool,
) {
    let Some(exec_spawn_id) = order.exec_spawn_id() else {
        return;
    };

    let spawn_id = order.client_order_id();

    let Some(mut reduction) = core.spawn_reduction(spawn_id) else {
        return;
    };

    let primary = core.cache_ref().order_owned(&exec_spawn_id);

    let Some(mut primary) = primary else {
        core.take_pending_spawn_reduction(spawn_id);
        log::warn!(
            "Cannot restore primary order quantity: primary order {exec_spawn_id} not found",
        );
        return;
    };

    if !primary.is_active_local() || core.primary_was_handed_off(exec_spawn_id) {
        core.take_pending_spawn_reduction(spawn_id);
        core.discard_spawn_fill_debt(exec_spawn_id);
        log::info!(
            "Skipped restoring primary order {exec_spawn_id} after spawned order {spawn_id}: primary is no longer locally mutable",
        );
        return;
    }

    let Some(unfilled_qty) =
        spawn_unfilled_quantity(order, reduction, primary.quantity().precision)
    else {
        core.take_pending_spawn_reduction(spawn_id);
        return;
    };

    let restored_qty = reduction
        .restored_qty
        .unwrap_or_else(|| Quantity::zero(unfilled_qty.precision));
    let restore_qty = unfilled_qty.saturating_sub(restored_qty);
    reduction.restored_qty = Some(unfilled_qty);

    if restore_qty.is_zero() {
        core.set_spawn_reduction(spawn_id, reduction);
        return;
    }

    // Discharge uncompensated late-fill debt on this primary before
    // returning quantity to it
    let debt_qty = core
        .spawn_fill_debt(exec_spawn_id)
        .unwrap_or_else(|| Quantity::zero(restore_qty.precision));
    let discharge_qty = restore_qty.min(debt_qty);
    let net_restore_qty = restore_qty - discharge_qty;
    if net_restore_qty.is_zero() {
        // The whole restoration discharged debt: keep the record with the
        // gross released amount so this child's own late fills stay tracked
        core.set_spawn_reduction(spawn_id, reduction);
        core.set_spawn_fill_debt(exec_spawn_id, debt_qty - discharge_qty);
        log::info!(
            "Restoration from spawned order {spawn_id} fully discharged late-fill debt on primary order {exec_spawn_id}",
        );
        return;
    }

    let mut restored_qty = primary.quantity() + net_restore_qty;
    restored_qty.precision = primary.quantity().precision;
    let causation_id = Some(order.last_event().event_id());
    let event = match apply_primary_quantity(core, &mut primary, restored_qty, causation_id) {
        Ok(event) => event,
        Err(e) => {
            log::warn!("Failed to update primary order in cache: {e}");
            return;
        }
    };

    // Commit the lifecycle record and debt before publishing: subscribers
    // run synchronously and may re-enter order handling. The record keeps
    // the gross released amount (including the debt-discharged portion) as
    // this child's late-fill accounting budget; only the net reaches the
    // primary.
    core.set_spawn_reduction(spawn_id, reduction);

    if !discharge_qty.is_zero() {
        core.set_spawn_fill_debt(exec_spawn_id, debt_qty - discharge_qty);
    }

    publish_order_event(&event);

    let outcome = if refused_before_submission {
        "refused before submission"
    } else {
        "updated with unfilled quantity"
    };

    log::info!(
        "Restored primary order {} quantity to {} after spawned order {spawn_id} was {outcome}",
        primary.client_order_id(),
        restored_qty
    );
}

fn rededuct_late_spawn_fill_native(core: &mut ExecutionAlgorithmCore, order: &OrderAny) {
    let spawn_id = order.client_order_id();

    let Some(exec_spawn_id) = order.exec_spawn_id() else {
        return;
    };

    let Some(reduction) = core.spawn_reduction(spawn_id) else {
        return;
    };

    let Some(restored_qty) = reduction.restored_qty else {
        return;
    };

    let primary = core.cache_ref().order_owned(&exec_spawn_id);

    let Some(mut primary) = primary else {
        core.take_pending_spawn_reduction(spawn_id);
        log::warn!(
            "Cannot re-deduct late fill from primary order {exec_spawn_id}: order not found",
        );
        return;
    };

    if !primary.is_active_local() || core.primary_was_handed_off(exec_spawn_id) {
        core.take_pending_spawn_reduction(spawn_id);
        core.discard_spawn_fill_debt(exec_spawn_id);
        log::info!(
            "Skipped re-deducting late fill from primary order {exec_spawn_id}: primary is no longer locally mutable",
        );
        return;
    }

    let Some(unfilled_qty) =
        spawn_unfilled_quantity(order, reduction, primary.quantity().precision)
    else {
        core.take_pending_spawn_reduction(spawn_id);
        return;
    };

    let uncapped_qty = restored_qty.saturating_sub(unfilled_qty);
    if uncapped_qty.is_zero() {
        return;
    }

    let primary_qty = primary.quantity();
    // Restored quantity may already have been reused by a later spawn, so
    // cap at the primary's remaining quantity; the shortfall becomes debt
    // discharged against later spawn restorations for this primary.
    let rededuct_qty = uncapped_qty.min(primary_qty);
    let shortfall_qty = uncapped_qty - rededuct_qty;

    if rededuct_qty.is_zero() {
        charge_spawn_reduction(
            core,
            spawn_id,
            exec_spawn_id,
            reduction,
            unfilled_qty,
            shortfall_qty,
        );
        log::warn!(
            "Cannot re-deduct late fill on spawned order {spawn_id} from primary order {exec_spawn_id}: primary quantity exhausted, shortfall recorded as debt",
        );
        return;
    }

    let mut new_qty = primary_qty - rededuct_qty;
    new_qty.precision = primary_qty.precision;
    let causation_id = Some(order.last_event().event_id());
    let event = match apply_primary_quantity(core, &mut primary, new_qty, causation_id) {
        Ok(event) => event,
        Err(e) => {
            log::warn!("Failed to update primary order in cache: {e}");
            return;
        }
    };

    // Commit the lifecycle record before publishing: subscribers run
    // synchronously and may re-enter order handling.
    charge_spawn_reduction(
        core,
        spawn_id,
        exec_spawn_id,
        reduction,
        unfilled_qty,
        shortfall_qty,
    );

    if !shortfall_qty.is_zero() {
        log::warn!(
            "Late fill on spawned order {spawn_id} partially re-deducted from primary order {exec_spawn_id}: shortfall recorded as debt",
        );
    }

    publish_order_event(&event);
}

fn unsubscribe_all_strategy_events_native(core: &mut ExecutionAlgorithmCore) {
    let handlers = core.take_strategy_event_handlers();
    for (strategy_id, h) in handlers {
        msgbus::unsubscribe_order_events(h.order_topic.into(), &h.order_handler);
        msgbus::unsubscribe_position_events(h.position_topic.into(), &h.position_handler);
        log::info!("Unsubscribed from events for strategy {strategy_id}");
    }

    core.clear_subscribed_strategies();
}

fn submit_order_with_params<T>(
    algo: &mut T,
    order: &OrderAny,
    position_id: Option<PositionId>,
    client_id: Option<ClientId>,
    params: Option<Params>,
) -> anyhow::Result<()>
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    let command = prepare_submit_order(algo, order, position_id, client_id, params)?;
    send_submit_order(command);
    Ok(())
}

fn prepare_submit_order<T>(
    algo: &mut T,
    order: &OrderAny,
    position_id: Option<PositionId>,
    client_id: Option<ClientId>,
    params: Option<Params>,
) -> anyhow::Result<SubmitOrder>
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    let trader_id = registered_trader_id(algo.exec_algorithm_core_mut())?;

    let order_init = OrderInitialized::from(order);

    let (order_exists, reuse_primary) = {
        let cache = algo.exec_algorithm_core_mut().cache_ref();
        let client_order_id = order.client_order_id();
        let cached_order = cache.order(&client_order_id);
        if cached_order
            .as_ref()
            .is_some_and(|cached_order| !cached_order.is_active_local())
            || cache.is_order_algorithm_handed_off(&client_order_id)
            || cache.is_order_dispatched(&client_order_id)
        {
            anyhow::bail!("Order denied: duplicate {client_order_id}");
        }

        // Re-adding a reduced primary replaces its persisted event stream with initialization
        let reuse_primary = order.is_primary()
            && cached_order.as_ref().is_some_and(|cached| {
                let cached_init = OrderInitialized::from(&**cached);

                let precisions = |init: &OrderInitialized| {
                    [
                        Some(init.quantity.precision),
                        init.display_qty.map(|quantity| quantity.precision),
                        init.price.map(|price| price.precision),
                        init.trigger_price.map(|price| price.precision),
                        init.activation_price.map(|price| price.precision),
                    ]
                };

                cached.last_event() == order.last_event()
                    && cached_init == order_init
                    && precisions(&cached_init) == precisions(&order_init)
            })
            && cache.position_id(&client_order_id).copied() == position_id
            && cache.client_id(&client_order_id).copied() == client_id;

        (cached_order.is_some(), reuse_primary)
    };

    if order.emulation_trigger().is_some() {
        let client_order_id = order.client_order_id();
        restore_primary_order_quantity_native(algo.exec_algorithm_core_mut(), order, true);
        return Err(EmulatedOrderSubmissionError { client_order_id }.into());
    }

    let core = algo.exec_algorithm_core_mut();
    let ts_init = core.clock_mut().timestamp_ns();
    let causation_id = order
        .exec_spawn_id()
        .and_then(|id| core.submit_command_id(&id))
        .or_else(|| core.submit_command_id(&order.client_order_id()));

    // For spawned orders, use the parent's strategy ID
    let strategy_id = order.strategy_id();

    {
        let cache_rc = core.cache_rc();
        let mut cache = cache_rc.borrow_mut();
        if !reuse_primary {
            cache.add_order(order.clone(), position_id, client_id, true)?;
        }

        cache.mark_order_algorithm_handoff(order.client_order_id());
        if order.is_primary() {
            core.clear_primary_spawn_state(order.client_order_id());
        }
    }

    if !order_exists {
        publish_order_initialized(order);
    }

    let command = SubmitOrder::new(
        trader_id,
        client_id,
        strategy_id,
        order.instrument_id(),
        order.client_order_id(),
        order_init,
        order.exec_algorithm_id(),
        position_id,
        params,
        UUID4::new(),
        ts_init,
        None, // correlation_id
        causation_id,
    );

    if core.config.log_commands {
        let id = &core.actor.actor_id;
        log::info!("{id} {SEND}{CMD} {command}");
    }

    Ok(command)
}

fn handle_cancel_order<T>(algo: &mut T, command: CancelOrder) -> anyhow::Result<()>
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    let id = command.client_order_id;

    let (order, is_pending_cancel, dispatched, client_id, is_cancel_all_derived) = {
        let cache_rc = ExecutionAlgorithmNative::exec_algorithm_core_mut(algo).cache_rc();
        let mut cache = cache_rc.borrow_mut();

        (
            cache.order_owned(&id),
            cache.is_order_pending_cancel_local(&id),
            cache.is_order_dispatched(&id),
            cache.client_id(&id).copied(),
            cache.take_cancel_all_derived_command(&command.command_id),
        )
    };

    let Some(order) = order else {
        return with_denials(|events| {
            deny_cancel_command(
                ExecutionAlgorithmNative::exec_algorithm_core_mut(algo),
                &command,
                "Order not found in cache",
                events,
            )
        });
    };

    if is_pending_cancel {
        return Ok(());
    }

    if order.is_closed() {
        return with_denials(|events| {
            deny_cancel_command(
                ExecutionAlgorithmNative::exec_algorithm_core_mut(algo),
                &command,
                "Order already closed",
                events,
            )
        });
    }

    if dispatched {
        // The engine sends derived cancels after calling the client's cancel-all
        if !is_cancel_all_derived {
            let mut command = command;
            command.client_id = command.client_id.or(client_id);
            msgbus::send_trading_command(
                MessagingSwitchboard::exec_engine_queue_execute(),
                TradingCommand::CancelOrder(command),
            );
        }

        return Ok(());
    }

    let canceled = generate_order_canceled_native(
        ExecutionAlgorithmNative::exec_algorithm_core_mut(algo),
        &order,
        Some(command.command_id),
    );
    let event = OrderEventAny::Canceled(canceled);

    let order = {
        let cache_rc = ExecutionAlgorithmNative::exec_algorithm_core_mut(algo).cache_rc();
        let mut cache = cache_rc.borrow_mut();
        match cache.update_order(&event) {
            Ok(order) => order,
            Err(e)
                if matches!(
                    e.downcast_ref::<OrderError>(),
                    Some(OrderError::InvalidStateTransition)
                ) =>
            {
                log::warn!("InvalidStateTrigger: {e}, did not apply cancel event");
                return Ok(());
            }
            Err(e) => return Err(e),
        }
    };

    let topic = format!("events.order.{}", order.strategy_id());
    msgbus::publish_order_event(topic.into(), &event);
    msgbus::publish_order_event(
        msgbus::switchboard::get_order_canceled_topic(order.instrument_id()),
        &event,
    );

    Ok(())
}

fn send_submit_order(command: SubmitOrder) {
    msgbus::send_trading_command(
        MessagingSwitchboard::risk_engine_queue_execute(),
        TradingCommand::SubmitOrder(command),
    );
}

fn reduce_primary_for_spawn<T>(
    algo: &mut T,
    primary: &mut OrderAny,
    client_order_id: ClientOrderId,
    quantity: Quantity,
) where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    let core = algo.exec_algorithm_core_mut();
    reduce_primary_order_native(core, primary, quantity);
    core.track_pending_spawn_reduction(
        client_order_id,
        primary.client_order_id(),
        quantity,
        primary.is_quote_quantity(),
    );
}

fn update_primary_quantity(
    core: &mut ExecutionAlgorithmCore,
    primary: &mut OrderAny,
    new_qty: Quantity,
    causation_id: Option<UUID4>,
) -> anyhow::Result<()> {
    let event = apply_primary_quantity(core, primary, new_qty, causation_id)?;
    publish_order_event(&event);
    Ok(())
}

fn apply_primary_quantity(
    core: &mut ExecutionAlgorithmCore,
    primary: &mut OrderAny,
    new_qty: Quantity,
    causation_id: Option<UUID4>,
) -> anyhow::Result<OrderEventAny> {
    let ts_now = core.clock_mut().timestamp_ns();

    let updated = OrderUpdated::new(
        primary.trader_id(),
        primary.strategy_id(),
        primary.instrument_id(),
        primary.client_order_id(),
        new_qty,
        UUID4::new(),
        ts_now,
        ts_now,
        false, // reconciliation
        primary.venue_order_id(),
        primary.account_id(),
        None, // price
        None, // trigger_price
        None, // protection_price
        primary.is_quote_quantity(),
        causation_id,
    );

    let event = OrderEventAny::Updated(updated);

    *primary = core.cache_rc().borrow_mut().update_order(&event)?;
    Ok(event)
}

#[derive(Debug)]
pub(crate) struct EmulatedOrderSubmissionError {
    client_order_id: ClientOrderId,
}

impl Display for EmulatedOrderSubmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "Execution algorithm cannot submit order {} with a live emulation trigger",
            self.client_order_id
        )
    }
}

impl std::error::Error for EmulatedOrderSubmissionError {}

/// Resets a wired algorithm, reusing early preparation from the same lifecycle generation.
///
/// Pass the generation at which backtest reset cleared the algorithm's state, if available.
/// The reset hook can forward to the default without clearing that state again.
///
/// # Errors
///
/// Returns an error if the algorithm cannot be accessed or its component reset fails.
#[doc(hidden)]
pub fn reset_registered<T>(id: Ustr, prepared_generation: Option<u64>) -> anyhow::Result<()>
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + Debug + 'static,
{
    component_state(&id)?.transition(&ComponentTrigger::Reset)?;

    let Some(entry) = ActorEntry::<T>::find(&id) else {
        anyhow::bail!("Execution algorithm {id} not found while resetting");
    };

    let state_prepared = prepared_generation
        .is_some_and(|generation| actor_lifecycle_generation(&id) == Some(generation));

    let core = if state_prepared {
        entry.read(|algo| ptr::from_ref(algo.exec_algorithm_core()))?
    } else {
        entry.step(|algo| {
            reset_state(algo);
            ptr::from_ref(algo.exec_algorithm_core())
        })?
    };

    let Some(generation) = actor_lifecycle_generation(&id) else {
        anyhow::bail!("Execution algorithm {id} not found while resetting");
    };

    let prepared = PreparedReset {
        id,
        core,
        // Starting the reset advances the actor's lifecycle generation once
        generation: generation + 1,
    };

    let previous = PREPARED_RESET.replace(Some(prepared));
    let _restore = DropGuard::new(previous, |previous| PREPARED_RESET.set(previous));
    reset_component(&id)
}

/// Unsubscribes the algorithm from strategy events and resets its core.
#[doc(hidden)]
pub fn reset_state<T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized>(algo: &mut T) {
    let core = algo.exec_algorithm_core_mut();
    unsubscribe_all_strategy_events_native(core);
    core.reset();
}

fn reset_state_if_needed<T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized>(algo: &mut T) {
    if PREPARED_RESET.get().is_some_and(|prepared| {
        prepared.core == ptr::from_ref(algo.exec_algorithm_core())
            && actor_lifecycle_generation(&prepared.id) == Some(prepared.generation)
    }) {
        return;
    }

    reset_state(algo);
}

// The primary orders of a submit command, which the algorithm receives through a hook
#[derive(Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "the value moves once, from the command step to the hook"
)]
pub(crate) enum Primary {
    Order(OrderAny),
    List(OrderList, Vec<OrderAny>),
}

// Handles `command` up to the hook of a submit command, and returns the orders for that hook
pub(crate) fn begin_execute<T>(
    algo: &mut T,
    command: TradingCommand,
    events: &mut Vec<OrderEventAny>,
) -> anyhow::Result<Option<Primary>>
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + Debug + 'static,
{
    let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(algo);
    if core.config.log_commands {
        let id = &core.actor.actor_id;
        log::info!("{id} {RECV}{CMD} {command}");
    }

    if DataActorNative::core(core).state() != ComponentState::Running {
        if DataActorNative::core(core).is_registered() {
            deny_inactive_command(core, command, events)?;
        }

        return Ok(None);
    }

    match command {
        TradingCommand::SubmitOrder(cmd) => {
            let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(algo);
            subscribe_to_strategy_events_native::<T>(core, cmd.strategy_id);
            let order = core.get_order(&cmd.client_order_id)?;
            core.remember_submit_params(cmd.client_order_id, cmd.params.clone());
            core.remember_submit_command_id(cmd.client_order_id, cmd.command_id);
            Ok(Some(Primary::Order(order)))
        }
        TradingCommand::SubmitOrderList(cmd) => {
            let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(algo);
            subscribe_to_strategy_events_native::<T>(core, cmd.strategy_id);
            let orders = core.get_orders_for_list(&cmd.order_list)?;

            for client_order_id in &cmd.order_list.client_order_ids {
                core.remember_submit_params(*client_order_id, cmd.params.clone());
                core.remember_submit_command_id(*client_order_id, cmd.command_id);
            }

            Ok(Some(Primary::List(cmd.order_list, orders)))
        }
        TradingCommand::ModifyOrder(cmd) => algo.handle_modify_order(cmd).map(|()| None),
        TradingCommand::CancelOrder(cmd) => algo.handle_cancel_order(cmd).map(|()| None),
        _ => {
            log::warn!("Unhandled command type: {command}");
            Ok(None)
        }
    }
}

// Returns whether author hooks can run; `current` is false after a lifecycle change since admission
pub(crate) fn maintain_order_event<T>(algo: &mut T, event: &OrderEventAny, current: bool) -> bool
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    maintain_order_event_with_reductions(algo, event, current, false)
}

fn maintain_order_event_with_reductions<T>(
    algo: &mut T,
    event: &OrderEventAny,
    current: bool,
    retain_filled: bool,
) -> bool
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    if !DataActorNative::core(ExecutionAlgorithmNative::exec_algorithm_core(algo)).is_registered() {
        return false;
    }

    let was_running = current
        && DataActorNative::core(ExecutionAlgorithmNative::exec_algorithm_core(algo)).is_running();

    let client_order_id = event.client_order_id();
    let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(algo);
    let algo_id = core.exec_algorithm_id;

    let clear_primary = {
        let cache = core.cache_ref();

        let Some(order) = cache.order(&client_order_id) else {
            return false;
        };

        if order.exec_algorithm_id() != Some(algo_id) {
            return false;
        }

        order.is_primary() && !order.is_active_local()
    };

    if core.config.log_events && was_running {
        let id = &core.actor.actor_id;
        log::info!("{id} {RECV}{EVT} {event}");
    }

    if clear_primary {
        core.clear_primary_spawn_state(client_order_id);
    }

    // Only accounting callbacks need an owned order across cache mutations
    let snapshot = || {
        core.get_order(&client_order_id)
            .expect("checked cached order")
    };

    match event {
        OrderEventAny::Denied(_)
        | OrderEventAny::Rejected(_)
        | OrderEventAny::Canceled(_)
        | OrderEventAny::Expired(_) => {
            let order = snapshot();
            restore_primary_order_quantity_native(core, &order, false);
        }
        OrderEventAny::Filled(_) => {
            let order = snapshot();
            rededuct_late_spawn_fill_native(core, &order);

            if !retain_filled
                && order.leaves_qty().is_zero()
                && core
                    .spawn_reduction(client_order_id)
                    .is_some_and(|reduction| reduction.restored_qty.is_none())
            {
                core.take_pending_spawn_reduction(client_order_id);
            }
        }
        OrderEventAny::FillVoided(voided) => restore_spawn_fill_void(core, voided),
        _ => {}
    }

    was_running
        && DataActorNative::core(ExecutionAlgorithmNative::exec_algorithm_core(algo)).is_running()
}

// Returns whether author hooks can run; `current` is false after a lifecycle change since admission
pub(crate) fn maintain_position_event<T>(algo: &T, event: &PositionEvent, current: bool) -> bool
where
    T: ExecutionAlgorithm + ExecutionAlgorithmNative + ?Sized,
{
    let core = ExecutionAlgorithmNative::exec_algorithm_core(algo);
    if !current || !DataActorNative::core(core).is_running() {
        return false;
    }

    if core.config.log_events {
        let id = &core.actor.actor_id;
        log::info!("{id} {RECV}{EVT} {event:?}");
    }

    true
}

// Either adjustment can publish synchronously and invalidate the snapshot.
fn restore_spawn_fill_void(core: &mut ExecutionAlgorithmCore, voided: &OrderFillVoided) {
    let Some(reduction) = core.spawn_reduction(voided.client_order_id) else {
        return;
    };

    let Some(restored) = reduction.restored_qty else {
        return;
    };

    let order = core
        .get_order(&voided.client_order_id)
        .expect("checked cached order");

    if (order.is_open() || has_later_fill(&order, voided))
        && spawn_unfilled_quantity(&order, reduction, restored.precision)
            .is_some_and(|qty| qty < restored)
    {
        rededuct_late_spawn_fill_native(core, &order);
    } else {
        restore_primary_order_quantity_native(core, &order, false);
    }
}

fn has_later_fill(order: &OrderAny, voided: &OrderFillVoided) -> bool {
    let events = order.events();

    let Some(position) = events.iter().position(|event| {
        matches!(event, OrderEventAny::FillVoided(event) if event.event_id == voided.event_id)
    }) else {
        return false;
    };

    events[position + 1..]
        .iter()
        .any(|event| matches!(event, OrderEventAny::Filled(_)))
}

fn spawn_unfilled_quantity(
    order: &OrderAny,
    reduction: SpawnReduction,
    primary_precision: u8,
) -> Option<Quantity> {
    if reduction.spawn_was_quote_quantity == order.is_quote_quantity() {
        if order.is_open() {
            let voided = order.non_reopened_voided_qty();
            let committed = order
                .pending_fill_quantity_limit()
                .saturating_sub(voided)
                .max(order.filled_qty());
            return Some(voided.min(reduction.deducted_qty.saturating_sub(committed)));
        }

        return Some(
            order
                .quantity()
                .min(reduction.deducted_qty)
                .saturating_sub(order.filled_qty()),
        );
    }

    if !reduction.spawn_was_quote_quantity {
        log::warn!(
            "Cannot account for spawned order {} quantity: denomination changed from base to quote",
            order.client_order_id(),
        );
        return None;
    }

    let converted_total = order.quantity();
    if converted_total.is_zero() {
        log::warn!(
            "Cannot account for converted spawned order {} quantity: converted total is zero",
            order.client_order_id(),
        );
        return None;
    }

    // Voided fills release budget even when the venue does not reopen their leaves
    let child_qty = converted_total.saturating_sub(order.filled_qty());

    // Fills and leaves never exceed the order total; the clamp makes that a
    // structural bound so the quotient below always fits the raw width.
    let child_qty = child_qty.min(converted_total);
    // QuantityRaw is u64 or u128 depending on the high-precision feature, so
    // the widening is real in one build shape and an identity in the other.
    #[allow(clippy::useless_conversion)]
    let proportional_raw = QuantityRaw::try_from(muldiv_floor_u128(
        u128::from(reduction.deducted_qty.raw()),
        u128::from(child_qty.raw()),
        u128::from(converted_total.raw()),
    ))
    .expect("Quotient bounded by the deducted quantity");

    let precision_increment = Quantity::from_decimal_dp(
        rust_decimal::Decimal::new(1, u32::from(primary_precision)),
        primary_precision,
    )
    .expect("Primary quantity precision must be valid")
    .raw();
    let floored_raw = proportional_raw - proportional_raw % precision_increment;
    Some(Quantity::from_raw(floored_raw, primary_precision))
}

/// Returns `floor(a * b / c)` without intermediate overflow.
///
/// # Panics
///
/// Panics if `c` is zero, or if `b > c` and the quotient exceeds `u128`
/// (callers bound `b` by `c`, which bounds the quotient by `a`).
fn muldiv_floor_u128(a: u128, b: u128, c: u128) -> u128 {
    if let Some(product) = a.checked_mul(b) {
        return product / c;
    }

    let (hi, lo) = mul_wide_u128(a, b);
    assert!(hi < c, "muldiv_floor_u128 quotient exceeds u128");
    div_wide_u128(hi, lo, c)
}

/// Returns the 256-bit product of two `u128` values as `(high, low)` halves.
fn mul_wide_u128(a: u128, b: u128) -> (u128, u128) {
    const MASK: u128 = (1_u128 << 64) - 1;
    let (a_hi, a_lo) = (a >> 64, a & MASK);
    let (b_hi, b_lo) = (b >> 64, b & MASK);

    let ll = a_lo * b_lo;
    let lh = a_lo * b_hi;
    let hl = a_hi * b_lo;
    let hh = a_hi * b_hi;

    let mid = (ll >> 64) + (lh & MASK) + (hl & MASK);
    let lo = (mid << 64) | (ll & MASK);
    let hi = hh + (lh >> 64) + (hl >> 64) + (mid >> 64);
    (hi, lo)
}

/// Divides the 256-bit value `(hi, lo)` by `c` via restoring long division,
/// truncating toward zero. Requires `hi < c` so the quotient fits `u128`.
fn div_wide_u128(hi: u128, lo: u128, c: u128) -> u128 {
    let mut rem = hi;
    let mut quotient = 0_u128;

    for i in (0..u128::BITS).rev() {
        // A carry out of the shift means the true remainder is rem + 2^128,
        // which always exceeds c; wrapping_sub then yields the exact value.
        let carry = rem >> 127;
        rem = (rem << 1) | ((lo >> i) & 1);

        if carry == 1 || rem >= c {
            rem = rem.wrapping_sub(c);
            quotient |= 1 << i;
        }
    }
    quotient
}

/// Charges a late fill against a spawn reduction record, booking any shortfall
/// as debt against the primary order.
fn charge_spawn_reduction(
    core: &mut ExecutionAlgorithmCore,
    spawn_id: ClientOrderId,
    primary_id: ClientOrderId,
    mut reduction: SpawnReduction,
    unfilled_qty: Quantity,
    shortfall_qty: Quantity,
) {
    reduction.restored_qty = Some(unfilled_qty);
    core.set_spawn_reduction(spawn_id, reduction);

    if !shortfall_qty.is_zero() {
        core.add_spawn_fill_debt(primary_id, shortfall_qty);
    }
}

trait DenialContext: DataActorNative {
    fn discard_submit_params(&mut self, id: ClientOrderId);
}

impl DenialContext for ExecutionAlgorithmCore {
    fn discard_submit_params(&mut self, id: ClientOrderId) {
        self.remove_submit_params(&id);
        self.remove_submit_command_id(&id);
    }
}

#[cfg(feature = "python")]
impl DenialContext for DataActorCore {
    fn discard_submit_params(&mut self, _id: ClientOrderId) {}
}

// Synchronous subscribers can route another command to the same algorithm
pub(crate) fn with_denials<T>(
    apply: impl FnOnce(&mut Vec<OrderEventAny>) -> anyhow::Result<T>,
) -> anyhow::Result<T> {
    let mut events = Vec::new();
    let result = apply(&mut events);

    for event in events {
        publish_order_event(&event);
    }

    result
}

/// Denies a command routed to an inactive Python data actor registered as an execution algorithm.
///
/// # Errors
///
/// Returns an error if the denial cannot be applied to the cached order.
#[cfg(feature = "python")]
pub fn deny_inactive_actor_command(
    entry: &ActorEntry<PyDataActorInner>,
    command: TradingCommand,
) -> anyhow::Result<()> {
    with_denials(|events| {
        entry.step(|actor| deny_inactive_command(actor.core_mut(), command, events))?
    })
}

fn deny_inactive_command(
    core: &mut impl DenialContext,
    command: TradingCommand,
    events: &mut Vec<OrderEventAny>,
) -> anyhow::Result<()> {
    let reason = "Execution algorithm is not running";

    match command {
        TradingCommand::SubmitOrder(cmd) => {
            deny_submit_command(core, cmd.order_init, cmd.command_id, reason.into(), events)?;
        }
        TradingCommand::SubmitOrderList(cmd) => {
            let mut result = Ok(());
            for init in cmd.order_inits {
                result = result.and(deny_submit_command(
                    core,
                    init,
                    cmd.command_id,
                    reason.into(),
                    events,
                ));
            }

            result?;
        }
        TradingCommand::ModifyOrder(cmd) => deny_modify_command(core, &cmd, reason, events)?,
        TradingCommand::CancelOrder(cmd) => {
            core.cache_rc()
                .borrow_mut()
                .take_cancel_all_derived_command(&cmd.command_id);
            deny_cancel_command(core, &cmd, reason, events)?;
        }
        _ => log::warn!("Unhandled command type: {command}"),
    }

    Ok(())
}

fn deny_submit_command(
    core: &mut impl DenialContext,
    init: OrderInitialized,
    command_id: UUID4,
    reason: Ustr,
    events: &mut Vec<OrderEventAny>,
) -> anyhow::Result<()> {
    let cached = core
        .cache_ref()
        .order(&init.client_order_id)
        .map(|order| order.clone());

    let order = match cached {
        Some(order)
            if matches!(
                order.status(),
                OrderStatus::Initialized | OrderStatus::Released
            ) =>
        {
            order
        }
        Some(_) => return Ok(()),
        None => OrderAny::try_from(init)?,
    };

    deny_primary(core, &order, reason, Some(command_id), events)
}

fn deny_primary(
    core: &mut impl DenialContext,
    order: &OrderAny,
    reason: Ustr,
    cause: Option<UUID4>,
    events: &mut Vec<OrderEventAny>,
) -> anyhow::Result<()> {
    registered_trader_id(core)?;
    let ts_now = core.clock_mut().timestamp_ns();

    let event = OrderDenied::new(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        reason,
        UUID4::new(),
        ts_now,
        ts_now,
        cause,
    );

    let event = OrderEventAny::Denied(event);

    let publish_initialized = {
        let cache_rc = core.cache_rc();
        let mut cache = cache_rc.borrow_mut();
        if cache
            .order(&order.client_order_id())
            .is_some_and(|cached_order| cached_order.is_closed())
        {
            return Ok(());
        }

        let publish_initialized = if cache.order_exists(&order.client_order_id()) {
            false
        } else {
            cache.add_order(order.clone(), None, None, false)?;
            true
        };

        cache.update_order(&event)?;
        publish_initialized
    };

    if publish_initialized {
        events.push(OrderEventAny::Initialized(order.init_event().clone()));
    }

    events.push(event);

    // A denied order never executes, so its stored submit params are dropped here
    // rather than waiting for an execution completion that will never arrive.
    core.discard_submit_params(order.client_order_id());

    Ok(())
}

fn deny_modify_command(
    core: &mut impl DenialContext,
    command: &ModifyOrder,
    reason: &str,
    events: &mut Vec<OrderEventAny>,
) -> anyhow::Result<()> {
    registered_trader_id(core)?;
    let ts_now = core.clock_mut().timestamp_ns();
    let order = core
        .cache_ref()
        .order(&command.client_order_id)
        .map(|order| order.clone());

    let event = OrderModifyDenied::new(
        order.as_ref().map_or(command.trader_id, Order::trader_id),
        order
            .as_ref()
            .map_or(command.strategy_id, Order::strategy_id),
        order
            .as_ref()
            .map_or(command.instrument_id, Order::instrument_id),
        order
            .as_ref()
            .map_or(command.client_order_id, Order::client_order_id),
        reason.into(),
        UUID4::new(),
        ts_now,
        ts_now,
        order
            .as_ref()
            .and_then(Order::venue_order_id)
            .or(command.venue_order_id),
        order.as_ref().and_then(Order::account_id),
        Some(command.command_id),
    );

    let event = OrderEventAny::ModifyDenied(event);
    apply_command_denied(core, event, events)
}

fn deny_cancel_command(
    core: &mut impl DenialContext,
    command: &CancelOrder,
    reason: &str,
    events: &mut Vec<OrderEventAny>,
) -> anyhow::Result<()> {
    registered_trader_id(core)?;
    let ts_now = core.clock_mut().timestamp_ns();
    let order = core
        .cache_ref()
        .order(&command.client_order_id)
        .map(|order| order.clone());

    let event = OrderCancelDenied::new(
        order.as_ref().map_or(command.trader_id, Order::trader_id),
        order
            .as_ref()
            .map_or(command.strategy_id, Order::strategy_id),
        order
            .as_ref()
            .map_or(command.instrument_id, Order::instrument_id),
        command.client_order_id,
        reason.into(),
        UUID4::new(),
        ts_now,
        ts_now,
        order
            .as_ref()
            .and_then(Order::venue_order_id)
            .or(command.venue_order_id),
        order.as_ref().and_then(Order::account_id),
        Some(command.command_id),
    );

    apply_command_denied(core, OrderEventAny::CancelDenied(event), events)
}

fn apply_command_denied(
    core: &impl DataActorNative,
    event: OrderEventAny,
    events: &mut Vec<OrderEventAny>,
) -> anyhow::Result<()> {
    if core.cache_ref().order_exists(&event.client_order_id()) {
        core.cache_rc().borrow_mut().update_order(&event)?;
    }

    events.push(event);
    Ok(())
}

fn publish_order_initialized(order: &OrderAny) {
    let event = OrderEventAny::Initialized(order.init_event().clone());
    publish_order_event(&event);
}

fn publish_order_event(event: &OrderEventAny) {
    let topic = format!("events.order.{}", event.strategy_id());
    msgbus::publish_order_event(topic.into(), event);

    let topic = match event {
        OrderEventAny::ModifyDenied(_) => {
            msgbus::switchboard::get_order_modify_denied_topic(event.instrument_id())
        }
        OrderEventAny::CancelDenied(_) => {
            msgbus::switchboard::get_order_cancel_denied_topic(event.instrument_id())
        }
        _ => return,
    };

    msgbus::publish_order_event(topic, event);
}

fn registered_trader_id(core: &impl DataActorNative) -> anyhow::Result<TraderId> {
    DataActorNative::core(core)
        .trader_id()
        .ok_or_else(|| anyhow::anyhow!("ExecutionAlgorithm not registered: trader_id is not set"))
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
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::{
        actor::{
            DataActor, QueuedCallbackScope, drain_callbacks,
            registry::{get_actor_unchecked, register_actor},
        },
        cache::Cache,
        clock::VirtualClock,
        component::Component,
        enums::ComponentTrigger,
        msgbus::{
            self, TypedHandler,
            stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
        },
    };
    use nautilus_core::DurationNanos;
    use nautilus_model::{
        enums::{
            LiquiditySide, OrderSide, OrderStatus, OrderType, PositionAdjustmentType, PositionSide,
        },
        events::{
            OrderAccepted, OrderCanceled, OrderDenied, OrderDeniedReason, OrderRejected,
            PositionAdjusted,
            order::spec::{
                OrderAcceptedSpec, OrderCanceledSpec, OrderDeniedSpec, OrderEmulatedSpec,
                OrderExpiredSpec, OrderFillVoidedSpec, OrderFilledSpec, OrderRejectedSpec,
                OrderReleasedSpec, OrderSubmittedSpec, OrderUpdatedSpec,
            },
        },
        identifiers::{
            AccountId, ActorId, ClientOrderId, ExecAlgorithmId, InstrumentId, StrategyId, TradeId,
            TraderId, VenueOrderId,
        },
        orders::{LimitOrder, MarketOrder, OrderAny, OrderTestBuilder, stubs::TestOrderStubs},
        types::{Currency, Money, Price, Quantity},
    };
    use rstest::rstest;

    use super::*;
    use crate::nautilus_execution_algorithm;

    #[derive(Debug)]
    struct TestAlgorithm {
        core: ExecutionAlgorithmCore,
        order_client_ids: Vec<ClientOrderId>,
        order_callbacks: Vec<&'static str>,
    }

    #[derive(Debug)]
    struct LifecycleAlgorithm {
        core: ExecutionAlgorithmCore,
        order_callbacks: Vec<&'static str>,
        restore_override_calls: usize,
    }

    #[derive(Debug)]
    struct ModifyDispatchAlgorithm {
        core: ExecutionAlgorithmCore,
        modify_client_order_ids: Vec<ClientOrderId>,
    }

    #[derive(Debug)]
    struct CoreFreeExecutionAlgorithm {
        orders_seen: usize,
    }

    #[derive(Debug)]
    struct MacroTestCustomField {
        inner: ExecutionAlgorithmCore,
    }

    impl DataActor for CoreFreeExecutionAlgorithm {}

    impl ExecutionAlgorithm for CoreFreeExecutionAlgorithm {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            self.orders_seen += 1;
            Ok(())
        }
    }

    impl DataActor for MacroTestCustomField {}

    nautilus_execution_algorithm!(MacroTestCustomField, inner, {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            Ok(())
        }
    });

    impl TestAlgorithm {
        fn new(config: ExecutionAlgorithmConfig) -> Self {
            Self {
                core: ExecutionAlgorithmCore::new(config),
                order_client_ids: Vec::new(),
                order_callbacks: Vec::new(),
            }
        }
    }

    impl DataActor for TestAlgorithm {}

    nautilus_execution_algorithm!(TestAlgorithm, {
        fn on_order(&mut self, order: OrderAny) -> anyhow::Result<()> {
            self.order_client_ids.push(order.client_order_id());
            Ok(())
        }

        fn on_algo_order_canceled(&mut self, _event: OrderCanceled) {
            self.order_callbacks.push("canceled");
        }

        fn on_algo_order_filled(&mut self, _event: OrderFilled) {
            self.order_callbacks.push("filled");
        }

        fn on_order_event(&mut self, _event: OrderEventAny) {
            self.order_callbacks.push("event");
        }
    });

    impl DataActor for LifecycleAlgorithm {}

    nautilus_execution_algorithm!(LifecycleAlgorithm, {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            Ok(())
        }

        fn restore_primary_order_quantity(&mut self, _order: &OrderAny, _refused: bool) {
            self.restore_override_calls += 1;
            if Component::state(self) == ComponentState::Running {
                Component::stop(self).unwrap();
            } else {
                Component::resume(self).unwrap();
            }
        }

        fn on_algo_order_canceled(&mut self, _event: OrderCanceled) {
            self.order_callbacks.push("canceled");
        }

        fn on_order_event(&mut self, _event: OrderEventAny) {
            self.order_callbacks.push("event");
        }
    });

    impl ModifyDispatchAlgorithm {
        fn new(config: ExecutionAlgorithmConfig) -> Self {
            Self {
                core: ExecutionAlgorithmCore::new(config),
                modify_client_order_ids: Vec::new(),
            }
        }
    }

    impl DataActor for ModifyDispatchAlgorithm {}

    nautilus_execution_algorithm!(ModifyDispatchAlgorithm, {
        fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
            Ok(())
        }

        fn handle_modify_order(&mut self, command: ModifyOrder) -> anyhow::Result<()> {
            self.modify_client_order_ids.push(command.client_order_id);
            Ok(())
        }
    });

    fn create_test_algorithm() -> TestAlgorithm {
        // Use unique ID to avoid thread-local registry/msgbus conflicts in parallel tests
        let unique_id = format!("TEST-{}", UUID4::new());
        let config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(ExecAlgorithmId::new(&unique_id)),
            ..Default::default()
        };
        TestAlgorithm::new(config)
    }

    fn register_algorithm(algo: &mut TestAlgorithm) {
        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        algo.core.register(trader_id, clock, cache).unwrap();

        // Transition to Running state for tests
        algo.transition_state(ComponentTrigger::Initialize).unwrap();
        algo.transition_state(ComponentTrigger::Start).unwrap();
        algo.transition_state(ComponentTrigger::StartCompleted)
            .unwrap();
    }

    fn subscribe_order_topic(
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

    fn setup_pending_spawn() -> (TestAlgorithm, ClientOrderId, OrderAny) {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);
        let client_order_id = ClientOrderId::from("O-001");
        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            client_order_id,
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            false,
            None,
            None,
            None,
            None,
            Some(algo.id()),
            None,
            Some(client_order_id),
            None,
        ));
        algo.core
            .cache_rc()
            .borrow_mut()
            .add_order(primary.clone(), None, None, false)
            .unwrap();
        let spawned = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.5"),
                TimeInForce::Fok,
                false,
                None,
                true,
            )
            .unwrap();
        let spawned_order = OrderAny::Market(spawned);
        algo.core
            .cache_rc()
            .borrow_mut()
            .add_order(spawned_order.clone(), None, None, false)
            .unwrap();
        (algo, client_order_id, spawned_order)
    }

    fn setup_accepted_spawn() -> (TestAlgorithm, ClientOrderId, OrderAny) {
        let (mut algo, client_order_id, mut spawned_order) = setup_pending_spawn();
        let accepted = OrderAcceptedSpec::builder()
            .trader_id(spawned_order.trader_id())
            .strategy_id(spawned_order.strategy_id())
            .instrument_id(spawned_order.instrument_id())
            .client_order_id(spawned_order.client_order_id())
            .venue_order_id(VenueOrderId::from("V-123"))
            .account_id(AccountId::from("BINANCE-001"))
            .build();
        spawned_order = algo
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Accepted(accepted));
        (algo, client_order_id, spawned_order)
    }

    fn setup_accepted_quote_spawn(
        primary_qty: Quantity,
        spawn_qty: Quantity,
    ) -> (TestAlgorithm, ClientOrderId, OrderAny) {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);
        let client_order_id = ClientOrderId::from("O-QUOTE");
        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            client_order_id,
            OrderSide::Buy,
            primary_qty,
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            true,
            None,
            None,
            None,
            None,
            Some(algo.id()),
            None,
            Some(client_order_id),
            None,
        ));
        algo.core
            .cache_rc()
            .borrow_mut()
            .add_order(primary.clone(), None, None, false)
            .unwrap();
        let mut spawned_order = OrderAny::Market(
            algo.spawn_market(&mut primary, spawn_qty, TimeInForce::Fok, false, None, true)
                .unwrap(),
        );
        algo.core
            .cache_rc()
            .borrow_mut()
            .add_order(spawned_order.clone(), None, None, false)
            .unwrap();
        accept_spawned_order(&mut algo, &mut spawned_order);
        (algo, client_order_id, spawned_order)
    }

    fn fill_spawned_order(algo: &mut TestAlgorithm, order: &mut OrderAny, quantity: Quantity) {
        let filled = spawn_fill(order, quantity);
        *order = algo
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(filled.clone()))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Filled(filled));
    }

    fn spawn_fill(order: &OrderAny, quantity: Quantity) -> OrderFilled {
        let venue_order_id = order
            .venue_order_id()
            .unwrap_or_else(|| VenueOrderId::from("V-PRIMARY"));
        OrderFilledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(venue_order_id)
            .account_id(AccountId::from("BINANCE-001"))
            .trade_id(TradeId::new(UUID4::new().to_string()))
            .order_side(order.order_side())
            .order_type(order.order_type())
            .last_qty(quantity)
            .last_px(Price::from("50000.0"))
            .currency(Currency::USD())
            .liquidity_side(LiquiditySide::Taker)
            .build()
    }

    fn submit_order_in_cache(algo: &mut TestAlgorithm, order: &mut OrderAny) {
        let submitted = OrderSubmittedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .account_id(AccountId::from("BINANCE-001"))
            .build();
        *order = algo
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Submitted(submitted))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Submitted(submitted));
    }

    fn cancel_spawned_order(algo: &mut TestAlgorithm, order: &mut OrderAny) {
        let venue_order_id = order
            .venue_order_id()
            .unwrap_or_else(|| VenueOrderId::from("V-123"));
        let canceled = OrderCanceledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(venue_order_id)
            .account_id(AccountId::from("BINANCE-001"))
            .build();
        *order = algo
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(canceled))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Canceled(canceled));
    }

    fn convert_spawn_to_base(algo: &mut TestAlgorithm, order: &mut OrderAny, quantity: Quantity) {
        let updated = OrderUpdatedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .quantity(quantity)
            .maybe_venue_order_id(order.venue_order_id())
            .maybe_account_id(order.account_id())
            .is_quote_quantity(false)
            .build();
        *order = algo
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Updated(updated))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Updated(updated));
    }

    fn expire_spawned_order(algo: &mut TestAlgorithm, order: &mut OrderAny) {
        let expired = OrderExpiredSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(VenueOrderId::from("V-123"))
            .account_id(AccountId::from("BINANCE-001"))
            .build();
        *order = algo
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Expired(expired))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Expired(expired));
    }

    fn accept_spawned_order(algo: &mut TestAlgorithm, order: &mut OrderAny) {
        let venue_order_id = VenueOrderId::from(format!("V-{}", order.client_order_id()).as_str());
        let accepted = OrderAcceptedSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(venue_order_id)
            .account_id(AccountId::from("BINANCE-001"))
            .build();
        *order = algo
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Accepted(accepted));
    }

    fn spawn_reduced_child(
        algo: &mut TestAlgorithm,
        primary_id: ClientOrderId,
        quantity: Quantity,
    ) -> OrderAny {
        let mut primary = algo.cache().order(&primary_id).unwrap();
        let child = OrderAny::Market(
            algo.spawn_market(&mut primary, quantity, TimeInForce::Fok, false, None, true)
                .unwrap(),
        );
        algo.core
            .cache_rc()
            .borrow_mut()
            .add_order(child.clone(), None, None, false)
            .unwrap();
        child
    }

    #[rstest]
    fn test_algorithm_creation() {
        let algo = create_test_algorithm();
        assert!(algo.id().inner().starts_with("TEST-"));
        assert!(algo.order_client_ids.is_empty());
    }

    #[rstest]
    fn test_algorithm_registration() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        assert_eq!(algo.trader_id(), Some(TraderId::from("TRADER-001")));
    }

    #[rstest]
    fn test_algorithm_deny_order_updates_cache_and_publishes_once() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-DENY");
        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            strategy_id,
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-ALGO-DENY"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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
        {
            let cache_rc = algo.core.cache_rc();
            cache_rc
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }
        let reason = OrderDeniedReason::ValidationFailed {
            detail: "invalid execution schedule".to_string(),
        }
        .to_string();
        let reason = Ustr::from(&reason);
        let (handler, events) = subscribe_order_topic(strategy_id);

        algo.deny_order(&order, reason).unwrap();
        algo.deny_order(&order, reason).unwrap();

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        let cached_order = algo.cache().order(&order.client_order_id()).unwrap();
        let events = events.borrow();

        assert_eq!(cached_order.status(), OrderStatus::Denied);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            OrderEventAny::Denied(event)
                if event.reason == reason
                    && event.strategy_id == strategy_id
                    && event.client_order_id == order.client_order_id()
        ));
    }

    #[rstest]
    fn test_algorithm_deny_order_initializes_missing_order_once() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-DENY-MISSING");
        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-ALGO-DENY-MISSING"))
            .quantity(Quantity::from("1.0"))
            .build();
        let reason = Ustr::from("VALIDATION_FAILED: invalid execution schedule");
        let (handler, events) = subscribe_order_topic(strategy_id);

        algo.deny_order(&order, reason).unwrap();
        algo.deny_order(&order, reason).unwrap();

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        let cached_order = algo.cache().order(&order.client_order_id()).unwrap();
        let events = events.borrow();

        assert_eq!(cached_order.status(), OrderStatus::Denied);
        assert_eq!(cached_order.event_count(), 2);
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            OrderEventAny::Initialized(event)
                if event.strategy_id == strategy_id
                    && event.client_order_id == order.client_order_id()
        ));
        assert!(matches!(
            &events[1],
            OrderEventAny::Denied(event)
                if event.reason == reason
                    && event.strategy_id == strategy_id
                    && event.client_order_id == order.client_order_id()
        ));
    }

    #[rstest]
    fn test_algorithm_deny_order_does_not_publish_when_apply_fails() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-DENY-APPLY");
        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-ALGO-DENY-APPLY"))
            .quantity(Quantity::from("1.0"))
            .build();
        let order = TestOrderStubs::make_accepted_order(&order);
        {
            let cache_rc = algo.core.cache_rc();
            cache_rc
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }
        let (handler, events) = subscribe_order_topic(strategy_id);

        let params = nautilus_core::Params::new(
            [(
                "route".to_string(),
                serde_json::Value::String("A".to_string()),
            )]
            .into(),
        );
        algo.core
            .remember_submit_params(order.client_order_id(), Some(params));

        let error = algo
            .deny_order(
                &order,
                Ustr::from("VALIDATION_FAILED: invalid execution schedule"),
            )
            .unwrap_err();

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        let cached_order = algo.cache().order(&order.client_order_id()).unwrap();

        assert!(matches!(
            error.downcast_ref::<OrderError>(),
            Some(OrderError::InvalidStateTransition)
        ));
        assert_eq!(cached_order.status(), OrderStatus::Accepted);
        assert!(events.borrow().is_empty());
        // A failed denial is not terminal, so the submit params must be retained
        assert!(algo.core.submit_params(&order.client_order_id()).is_some());
    }

    #[rstest]
    fn test_algorithm_deny_order_removes_submit_params() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-DENY-PARAMS");
        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-ALGO-DENY-PARAMS"))
            .quantity(Quantity::from("1.0"))
            .build();
        {
            let cache_rc = algo.core.cache_rc();
            cache_rc
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }

        let params = nautilus_core::Params::new(
            [(
                "route".to_string(),
                serde_json::Value::String("A".to_string()),
            )]
            .into(),
        );
        algo.core
            .remember_submit_params(order.client_order_id(), Some(params));
        assert!(algo.core.submit_params(&order.client_order_id()).is_some());

        algo.deny_order(&order, Ustr::from("VALIDATION_FAILED: test"))
            .unwrap();

        assert!(algo.core.submit_params(&order.client_order_id()).is_none());
    }

    #[rstest]
    fn test_submit_order_errors_when_algorithm_not_registered() {
        let mut algo = create_test_algorithm();
        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-UNREGISTERED-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        let err = algo
            .submit_order(order, None, None)
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            "ExecutionAlgorithm not registered: trader_id is not set"
        );
    }

    #[rstest]
    fn test_required_account_id_errors_when_missing_for_algorithm_event() {
        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-NO-ACCOUNT-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        let err = required_account_id(&order, "pending update")
            .unwrap_err()
            .to_string();

        assert_eq!(
            err,
            "Cannot generate pending update event for O-NO-ACCOUNT-001: account_id is not set"
        );
    }

    #[rstest]
    fn test_algorithm_id() {
        let algo = create_test_algorithm();
        assert!(algo.id().inner().starts_with("TEST-"));
    }

    #[rstest]
    fn test_execution_algorithm_behavior_does_not_require_native_core_access() {
        fn assert_execution_algorithm<T: ExecutionAlgorithm + DataActor>() {}

        assert_execution_algorithm::<CoreFreeExecutionAlgorithm>();

        let mut algorithm = CoreFreeExecutionAlgorithm { orders_seen: 0 };
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
            .quantity(Quantity::from("1.0"))
            .build();

        algorithm.on_order(order).unwrap();

        assert_eq!(algorithm.orders_seen, 1);
    }

    #[rstest]
    fn test_nautilus_execution_algorithm_macro_custom_field() {
        let exec_algorithm_id = ExecAlgorithmId::from("MACRO-001");
        let algorithm = MacroTestCustomField {
            inner: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(exec_algorithm_id),
                ..Default::default()
            }),
        };

        assert_eq!(algorithm.id(), exec_algorithm_id);
        assert_eq!(algorithm.actor_id(), ActorId::from("MACRO-001"));
    }

    #[rstest]
    fn test_algorithm_spawn_market_creates_valid_order() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            ClientOrderId::from("O-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false, // reduce_only
            false, // quote_quantity
            None,  // contingency_type
            None,  // order_list_id
            None,  // linked_order_ids
            None,  // parent_order_id
            None,  // exec_algorithm_id
            None,  // exec_algorithm_params
            None,  // exec_spawn_id
            None,  // tags
        ));

        let spawned = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.5"),
                TimeInForce::Ioc,
                false,
                None,  // tags
                false, // reduce_primary
            )
            .unwrap();

        assert_eq!(spawned.client_order_id.as_str(), "O-001-E1");
        assert_eq!(spawned.instrument_id, instrument_id);
        assert_eq!(spawned.order_side(), OrderSide::Buy);
        assert_eq!(spawned.quantity, Quantity::from("0.5"));
        assert_eq!(spawned.time_in_force, TimeInForce::Ioc);
        assert_eq!(spawned.exec_algorithm_id, Some(algo.id()));
        assert_eq!(spawned.exec_spawn_id, Some(ClientOrderId::from("O-001")));
    }

    #[rstest]
    #[case::market_gtd(
        OrderType::Market,
        "0.2",
        TimeInForce::Gtd,
        None,
        None,
        "GTD not supported for Market orders"
    )]
    #[case::market_zero(
        OrderType::Market,
        "0.0",
        TimeInForce::Gtc,
        None,
        None,
        "invalid `Quantity` for 'quantity' not positive, was 0.0"
    )]
    #[case::limit_zero(
        OrderType::Limit,
        "0.0",
        TimeInForce::Gtc,
        None,
        None,
        "invalid `Quantity` for 'quantity' not positive, was 0.0"
    )]
    #[case::limit_gtd_missing(
        OrderType::Limit,
        "0.2",
        TimeInForce::Gtd,
        None,
        None,
        "`expire_time` is required for `GTD` order"
    )]
    #[case::limit_gtd_zero(
        OrderType::Limit,
        "0.2",
        TimeInForce::Gtd,
        Some(UnixNanos::default()),
        None,
        "`expire_time` is required for `GTD` order"
    )]
    #[case::limit_display(
        OrderType::Limit,
        "0.2",
        TimeInForce::Gtc,
        None,
        Some(Quantity::from("0.3")),
        "`display_qty` may not exceed `quantity`"
    )]
    #[case::mtl_zero(
        OrderType::MarketToLimit,
        "0.0",
        TimeInForce::Gtc,
        None,
        None,
        "invalid `Quantity` for 'quantity' not positive, was 0.0"
    )]
    #[case::mtl_gtd_missing(
        OrderType::MarketToLimit,
        "0.2",
        TimeInForce::Gtd,
        None,
        None,
        "`expire_time` is required for `GTD` order"
    )]
    #[case::mtl_gtd_zero(
        OrderType::MarketToLimit,
        "0.2",
        TimeInForce::Gtd,
        Some(UnixNanos::default()),
        None,
        "`expire_time` is required for `GTD` order"
    )]
    #[case::mtl_display(
        OrderType::MarketToLimit,
        "0.2",
        TimeInForce::Gtc,
        None,
        Some(Quantity::from("0.3")),
        "`display_qty` may not exceed `quantity`"
    )]
    fn test_spawn_constructor_failure_preserves_primary(
        #[case] order_type: OrderType,
        #[case] quantity: Quantity,
        #[case] time_in_force: TimeInForce,
        #[case] expire_time: Option<UnixNanos>,
        #[case] display_qty: Option<Quantity>,
        #[case] expected_error: &str,
        #[values(true, false)] reduce_primary: bool,
    ) {
        let (mut algo, primary_id, existing_spawn) = setup_pending_spawn();
        let mut primary = algo.cache().order(&primary_id).unwrap();
        let snapshot = serde_json::to_value(&primary).unwrap();
        let strategy_id = primary.strategy_id();
        let (handler, events) = subscribe_order_topic(strategy_id);

        let result = match order_type {
            OrderType::Market => algo
                .spawn_market(
                    &mut primary,
                    quantity,
                    time_in_force,
                    false,
                    None,
                    reduce_primary,
                )
                .map(OrderAny::from),
            OrderType::Limit => algo
                .spawn_limit(
                    &mut primary,
                    quantity,
                    Price::from("50001.0"),
                    time_in_force,
                    expire_time,
                    false,
                    false,
                    display_qty,
                    None,
                    None,
                    reduce_primary,
                )
                .map(OrderAny::from),
            OrderType::MarketToLimit => algo
                .spawn_market_to_limit(
                    &mut primary,
                    quantity,
                    time_in_force,
                    expire_time,
                    false,
                    display_qty,
                    None,
                    None,
                    reduce_primary,
                )
                .map(OrderAny::from),
            _ => unreachable!("Only the three spawn order types are tested"),
        };

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        let cached = algo.cache().order(&primary_id).unwrap();
        let existing_reduction = algo
            .core
            .spawn_reduction(existing_spawn.client_order_id())
            .unwrap();

        assert_eq!(result.unwrap_err().to_string(), expected_error);
        assert_eq!(serde_json::to_value(&primary).unwrap(), snapshot);
        assert_eq!(serde_json::to_value(&cached).unwrap(), snapshot);
        assert!(events.borrow().is_empty());
        assert!(
            algo.core
                .spawn_reduction(ClientOrderId::from("O-001-E2"))
                .is_none()
        );
        assert_eq!(existing_reduction.primary_id, primary_id);
        assert_eq!(existing_reduction.deducted_qty, Quantity::from("0.5"));
        assert!(!existing_reduction.spawn_was_quote_quantity);
        assert_eq!(existing_reduction.restored_qty, None);
        assert_eq!(algo.core.spawn_fill_debt(primary_id), None);
        assert_eq!(algo.core.spawn_sequence(&primary_id), Some(2));
    }

    #[rstest]
    fn test_spawn_success_updates_primary_after_validation(
        #[values(OrderType::Market, OrderType::Limit, OrderType::MarketToLimit)]
        order_type: OrderType,
        #[values(true, false)] reduce_primary: bool,
    ) {
        let (mut algo, primary_id, _) = setup_pending_spawn();
        let mut primary = algo.cache().order(&primary_id).unwrap();
        let strategy_id = primary.strategy_id();
        let quantity = Quantity::from("0.2");
        let (handler, events) = subscribe_order_topic(strategy_id);

        let spawned = match order_type {
            OrderType::Market => algo
                .spawn_market(
                    &mut primary,
                    quantity,
                    TimeInForce::Ioc,
                    false,
                    None,
                    reduce_primary,
                )
                .map(OrderAny::from),
            OrderType::Limit => algo
                .spawn_limit(
                    &mut primary,
                    quantity,
                    Price::from("50001.0"),
                    TimeInForce::Gtd,
                    Some(UnixNanos::from(1_000_000_000)),
                    false,
                    false,
                    Some(quantity),
                    None,
                    None,
                    reduce_primary,
                )
                .map(OrderAny::from),
            OrderType::MarketToLimit => algo
                .spawn_market_to_limit(
                    &mut primary,
                    quantity,
                    TimeInForce::Gtd,
                    Some(UnixNanos::from(1_000_000_000)),
                    false,
                    Some(quantity),
                    None,
                    None,
                    reduce_primary,
                )
                .map(OrderAny::from),
            _ => unreachable!("Only the three spawn order types are tested"),
        }
        .unwrap();

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);

        let expected_qty = if reduce_primary {
            Quantity::from("0.3")
        } else {
            Quantity::from("0.5")
        };

        let cached = algo.cache().order(&primary_id).unwrap();
        let reduction = algo.core.spawn_reduction(spawned.client_order_id());
        let events = events.borrow();

        assert_eq!(spawned.order_type(), order_type);
        assert_eq!(spawned.client_order_id(), ClientOrderId::from("O-001-E2"));
        assert_eq!(spawned.quantity(), quantity);
        assert_eq!(spawned.exec_algorithm_id(), Some(algo.id()));
        assert_eq!(spawned.exec_spawn_id(), Some(primary_id));
        assert_eq!(primary.quantity(), expected_qty);
        assert_eq!(cached.quantity(), expected_qty);
        assert_eq!(events.len(), usize::from(reduce_primary));

        if reduce_primary {
            let OrderEventAny::Updated(event) = &events[0] else {
                panic!("Expected OrderUpdated");
            };

            assert_eq!(event.client_order_id, primary_id);
            assert_eq!(event.quantity, expected_qty);
            let reduction = reduction.unwrap();
            assert_eq!(reduction.primary_id, primary_id);
            assert_eq!(reduction.deducted_qty, quantity);
            assert!(!reduction.spawn_was_quote_quantity);
            assert_eq!(reduction.restored_qty, None);
        } else {
            assert!(reduction.is_none());
        }
    }

    #[rstest]
    fn test_algorithm_spawn_increments_sequence() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        let spawned1 = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.25"),
                TimeInForce::Ioc,
                false,
                None,
                false,
            )
            .unwrap();
        let spawned2 = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.25"),
                TimeInForce::Ioc,
                false,
                None,
                false,
            )
            .unwrap();
        let spawned3 = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.25"),
                TimeInForce::Ioc,
                false,
                None,
                false,
            )
            .unwrap();

        assert_eq!(spawned1.client_order_id.as_str(), "O-001-E1");
        assert_eq!(spawned2.client_order_id.as_str(), "O-001-E2");
        assert_eq!(spawned3.client_order_id.as_str(), "O-001-E3");
    }

    #[rstest]
    fn test_algorithm_default_handlers_do_not_panic() {
        let mut algo = create_test_algorithm();

        algo.on_order_initialized(OrderInitialized::default());
        algo.on_order_denied(OrderDenied::default());
        algo.on_order_emulated(OrderEmulated::default());
        algo.on_order_released(OrderReleased::default());
        algo.on_order_submitted(OrderSubmitted::default());
        algo.on_order_rejected(OrderRejected::default());
        algo.on_order_accepted(OrderAccepted::default());
        algo.on_algo_order_canceled(OrderCanceled::default());
        algo.on_order_expired(OrderExpired::default());
        algo.on_order_triggered(OrderTriggered::default());
        algo.on_order_pending_update(OrderPendingUpdate::default());
        algo.on_order_pending_cancel(OrderPendingCancel::default());
        algo.on_order_modify_rejected(OrderModifyRejected::default());
        algo.on_order_cancel_rejected(OrderCancelRejected::default());
        algo.on_order_updated(OrderUpdated::default());
        algo.on_algo_order_filled(OrderFilledSpec::builder().build());
        algo.on_order_fill_voided(&OrderFillVoidedSpec::builder().build());
    }

    #[rstest]
    fn test_strategy_subscription_tracking() {
        let mut algo = create_test_algorithm();
        let strategy_id = StrategyId::from("STRAT-001");

        assert!(!algo.core.is_strategy_subscribed(&strategy_id));

        algo.subscribe_to_strategy_events(strategy_id);
        assert!(algo.core.is_strategy_subscribed(&strategy_id));

        // Second call should be idempotent
        algo.subscribe_to_strategy_events(strategy_id);
        assert!(algo.core.is_strategy_subscribed(&strategy_id));
    }

    #[rstest]
    fn test_algorithm_reset() {
        let mut algo = create_test_algorithm();
        let strategy_id = StrategyId::from("STRAT-001");
        let primary_id = ClientOrderId::new("O-001");
        let _ = algo.core.spawn_client_order_id(&primary_id);
        algo.subscribe_to_strategy_events(strategy_id);

        assert_eq!(algo.core.spawn_sequence(&primary_id), Some(1));
        assert!(algo.core.is_strategy_subscribed(&strategy_id));

        ExecutionAlgorithm::on_reset(&mut algo).unwrap();

        assert_eq!(algo.core.spawn_sequence(&primary_id), None);
        assert!(!algo.core.is_strategy_subscribed(&strategy_id));
    }

    #[rstest]
    fn test_algorithm_spawn_limit_creates_valid_order() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            ClientOrderId::from("O-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        let price = Price::from("50000.0");
        let spawned = algo
            .spawn_limit(
                &mut primary,
                Quantity::from("0.5"),
                price,
                TimeInForce::Gtc,
                None,  // expire_time
                false, // post_only
                false, // reduce_only
                None,  // display_qty
                None,  // emulation_trigger
                None,  // tags
                false, // reduce_primary
            )
            .unwrap();

        assert_eq!(spawned.client_order_id.as_str(), "O-001-E1");
        assert_eq!(spawned.instrument_id, instrument_id);
        assert_eq!(spawned.order_side(), OrderSide::Buy);
        assert_eq!(spawned.quantity, Quantity::from("0.5"));
        assert_eq!(spawned.price, price);
        assert_eq!(spawned.time_in_force, TimeInForce::Gtc);
        assert_eq!(spawned.exec_algorithm_id, Some(algo.id()));
        assert_eq!(spawned.exec_spawn_id, Some(ClientOrderId::from("O-001")));
    }

    #[rstest]
    #[case("O202611200910100010002")]
    #[case("c023d8c0bdfd4399b101689255a6217b")]
    #[case("Desk_1")]
    fn test_algorithm_spawn_limit_preserves_primary_id_with_compact_child(
        #[case] primary_id: &str,
    ) {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let instrument_id = InstrumentId::from("BTC-USDT-SWAP.OKX");
        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            ClientOrderId::from(primary_id),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        let price = Price::from("50000.0");
        let spawned = algo
            .spawn_limit(
                &mut primary,
                Quantity::from("0.5"),
                price,
                TimeInForce::Gtc,
                None,  // expire_time
                false, // post_only
                false, // reduce_only
                None,  // display_qty
                None,  // emulation_trigger
                None,  // tags
                false, // reduce_primary
            )
            .unwrap();

        let id = spawned.client_order_id.as_str();
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(spawned.exec_spawn_id, Some(ClientOrderId::from(primary_id)));
        assert_eq!(spawned.instrument_id, instrument_id);
        assert_eq!(spawned.order_side(), OrderSide::Buy);
    }

    #[rstest]
    fn test_algorithm_spawn_market_to_limit_creates_valid_order() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            ClientOrderId::from("O-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        let spawned = algo
            .spawn_market_to_limit(
                &mut primary,
                Quantity::from("0.5"),
                TimeInForce::Gtc,
                None,  // expire_time
                false, // reduce_only
                None,  // display_qty
                None,  // emulation_trigger
                None,  // tags
                false, // reduce_primary
            )
            .unwrap();

        assert_eq!(spawned.client_order_id.as_str(), "O-001-E1");
        assert_eq!(spawned.instrument_id, instrument_id);
        assert_eq!(spawned.order_side(), OrderSide::Buy);
        assert_eq!(spawned.quantity, Quantity::from("0.5"));
        assert_eq!(spawned.time_in_force, TimeInForce::Gtc);
        assert_eq!(spawned.exec_algorithm_id, Some(algo.id()));
        assert_eq!(spawned.exec_spawn_id, Some(ClientOrderId::from("O-001")));
    }

    #[rstest]
    fn test_algorithm_spawn_market_with_tags() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        let tags = vec![ustr::Ustr::from("TAG1"), ustr::Ustr::from("TAG2")];
        let spawned = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.5"),
                TimeInForce::Ioc,
                false,
                Some(tags.clone()),
                false,
            )
            .unwrap();

        assert_eq!(spawned.tags, Some(tags));
    }

    #[rstest]
    fn test_algorithm_spawn_propagates_primary_fields() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let mut params = indexmap::IndexMap::new();
        params.insert(ustr::Ustr::from("horizon_secs"), ustr::Ustr::from("30"));
        params.insert(ustr::Ustr::from("interval_secs"), ustr::Ustr::from("10"));
        let primary_tags = vec![ustr::Ustr::from("PRIMARY_TAG")];
        let linked_order_ids = vec![ClientOrderId::from("LINK-1")];
        let client_order_id = ClientOrderId::from("O-001");

        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            client_order_id,
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false, // reduce_only
            true,  // quote_quantity
            None,  // contingency_type
            None,  // order_list_id
            Some(linked_order_ids.clone()),
            None, // parent_order_id
            Some(algo.id()),
            Some(params.clone()),
            Some(client_order_id),
            Some(primary_tags.clone()),
        ));

        let spawned_market = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.25"),
                TimeInForce::Ioc,
                false,
                None, // falls back to primary.tags
                false,
            )
            .unwrap();
        assert!(spawned_market.is_quote_quantity);
        assert_eq!(spawned_market.exec_algorithm_params, Some(params.clone()));
        assert_eq!(spawned_market.tags, Some(primary_tags.clone()));
        assert_eq!(
            spawned_market.linked_order_ids,
            Some(linked_order_ids.clone())
        );

        let spawned_limit = algo
            .spawn_limit(
                &mut primary,
                Quantity::from("0.25"),
                Price::from("50000.0"),
                TimeInForce::Gtc,
                None,  // expire_time
                false, // post_only
                false, // reduce_only
                None,  // display_qty
                None,  // emulation_trigger
                None,  // falls back to primary.tags
                false,
            )
            .unwrap();
        assert!(spawned_limit.is_quote_quantity);
        assert_eq!(spawned_limit.exec_algorithm_params, Some(params.clone()));
        assert_eq!(spawned_limit.tags, Some(primary_tags.clone()));
        assert_eq!(
            spawned_limit.linked_order_ids,
            Some(linked_order_ids.clone())
        );

        let spawned_mtl = algo
            .spawn_market_to_limit(
                &mut primary,
                Quantity::from("0.25"),
                TimeInForce::Gtc,
                None,  // expire_time
                false, // reduce_only
                None,  // display_qty
                None,  // emulation_trigger
                None,  // falls back to primary.tags
                false,
            )
            .unwrap();
        assert!(spawned_mtl.is_quote_quantity);
        assert_eq!(spawned_mtl.exec_algorithm_params, Some(params));
        assert_eq!(spawned_mtl.tags, Some(primary_tags));
        assert_eq!(spawned_mtl.linked_order_ids, Some(linked_order_ids));
    }

    #[rstest]
    fn test_muldiv_floor_u128_narrow_path_truncates() {
        assert_eq!(muldiv_floor_u128(50, 3, 5), 30);
        assert_eq!(muldiv_floor_u128(10, 2, 3), 6);
        assert_eq!(muldiv_floor_u128(u128::MAX, 7, 7), u128::MAX);
    }

    #[rstest]
    fn test_muldiv_floor_u128_wide_path_floors_exactly() {
        // a * b overflows u128; the exact quotient is a - a/c, fractionally
        // under a, so an implementation that rounds instead of flooring
        // returns a. This is the shape of the Decimal-fallback defect.
        let a = 10_u128.pow(30);
        let b = 7 * 10_u128.pow(30);
        let c = b + 1;
        assert!(a.checked_mul(b).is_none());
        assert_eq!(muldiv_floor_u128(a, b, c), a - 1);
    }

    #[rstest]
    fn test_algorithm_reduce_primary_order() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        // Make accepted so OrderUpdated can be applied
        let mut primary = TestOrderStubs::make_accepted_order(&order);

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, false).unwrap();
        }

        let spawn_qty = Quantity::from("0.3");
        algo.reduce_primary_order(&mut primary, spawn_qty);

        assert_eq!(primary.quantity(), Quantity::from("0.7"));
    }

    #[rstest]
    fn test_algorithm_reduce_primary_order_publishes_updated_event() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-REDUCE-PUBLISH");
        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            strategy_id,
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-ALGO-REDUCE"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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
        let mut primary = TestOrderStubs::make_accepted_order(&order);

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, false).unwrap();
        }

        let (handler, events) = subscribe_order_topic(strategy_id);

        algo.reduce_primary_order(&mut primary, Quantity::from("0.3"));

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        let events = events.borrow();

        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            OrderEventAny::Updated(event) if event.quantity == Quantity::from("0.7")
        ));
    }

    #[rstest]
    #[case::submitted(OrderStatus::Submitted)]
    #[case::accepted(OrderStatus::Accepted)]
    #[case::canceled(OrderStatus::Canceled)]
    fn test_algorithm_submit_order_rejects_retained_initialized_order_with_non_local_cached_order(
        #[case] status: OrderStatus,
    ) {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);
        let order = OrderTestBuilder::new(OrderType::Market)
            .client_order_id(ClientOrderId::from("O-ALGO-RETAINED-ACCEPTED"))
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .strategy_id(StrategyId::from("TEST-001"))
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.25"))
            .build();
        let client_order_id = order.client_order_id();
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let (handler, events) = subscribe_order_topic(order.strategy_id());

        algo.submit_order(order.clone(), None, None).unwrap();
        let mut before = order.clone();
        submit_order_in_cache(&mut algo, &mut before);
        if status != OrderStatus::Submitted {
            accept_spawned_order(&mut algo, &mut before);
        }

        if status == OrderStatus::Canceled {
            cancel_spawned_order(&mut algo, &mut before);
        }

        let snapshot = serde_json::to_value(&before).unwrap();

        let result = algo.submit_order(order.clone(), None, None);

        msgbus::unsubscribe_order_events(
            format!("events.order.{}", order.strategy_id()).into(),
            &handler,
        );
        let cache = algo.cache();
        let cached = cache.order(&client_order_id).unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Order denied: duplicate {client_order_id}")
        );
        assert_eq!(risk_messages.get_messages().len(), 1);
        assert_eq!(
            *events.borrow(),
            vec![OrderEventAny::Initialized(order.init_event().clone())]
        );
        assert_eq!(cached.status(), status);
        assert_eq!(cached.events(), before.events());
        assert_eq!(serde_json::to_value(&cached).unwrap(), snapshot);
    }

    #[rstest]
    #[case::initialized(OrderStatus::Initialized)]
    #[case::emulated(OrderStatus::Emulated)]
    #[case::released(OrderStatus::Released)]
    fn test_algorithm_submit_order_replaces_active_local_cached_order(#[case] status: OrderStatus) {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);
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

        let cache_rc = algo.core.cache_rc();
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

        algo.submit_order(order.clone(), None, None).unwrap();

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
    #[case::quantity("1.00", "1.0", "51000.0", "51000.0")]
    #[case::price("1.0", "1.0", "51000.00", "51000.0")]
    fn test_algorithm_submit_order_preserves_primary_precision(
        #[case] cached_qty: &str,
        #[case] submitted_qty: &str,
        #[case] cached_price: &str,
        #[case] submitted_price: &str,
    ) {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);
        let client_order_id = ClientOrderId::from("O-ALGO-PRECISION");
        let cached = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(InstrumentId::from("BTCUSDT.BINANCE"))
            .strategy_id(StrategyId::from("TEST-001"))
            .client_order_id(client_order_id)
            .quantity(Quantity::from(cached_qty))
            .price(Price::from(cached_price))
            .exec_algorithm_id(algo.id())
            .exec_spawn_id(client_order_id)
            .build();
        let cache = algo.core.cache_rc();
        cache
            .borrow_mut()
            .add_order(cached.clone(), None, None, false)
            .unwrap();
        let mut init = cached.init_event().clone();
        init.quantity = Quantity::from(submitted_qty);
        init.price = Some(Price::from(submitted_price));
        let submitted = OrderAny::try_from(init).unwrap();
        let (handler, messages) = get_typed_into_message_saving_handler(None);
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );

        algo.submit_order(submitted, None, None).unwrap();

        let cache = cache.borrow();
        let order = cache.order(&client_order_id).unwrap();
        let messages = messages.get_messages();

        let [TradingCommand::SubmitOrder(command)] = messages.as_slice() else {
            panic!("expected one submit command");
        };

        assert_eq!(order.quantity().to_string(), submitted_qty);
        assert_eq!(order.price().unwrap().to_string(), submitted_price);
        assert_eq!(command.order_init.quantity.to_string(), submitted_qty);
        assert_eq!(
            command.order_init.price.unwrap().to_string(),
            submitted_price
        );
    }

    #[rstest]
    fn test_algorithm_submit_order_publishes_initialized_for_new_order() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-INIT-PUBLISH");
        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            strategy_id,
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-ALGO-INIT"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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
        let (handler, events) = subscribe_order_topic(strategy_id);

        algo.submit_order(order.clone(), None, None).unwrap();

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        let events = events.borrow();

        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            OrderEventAny::Initialized(event) if event.client_order_id == order.client_order_id()
        ));
    }

    #[rstest]
    fn test_algorithm_submit_order_does_not_republish_initialized_for_existing_order() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-INIT-EXISTING");
        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            strategy_id,
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-ALGO-INIT-EXISTING"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(order.clone(), None, None, true).unwrap();
        }
        let (handler, events) = subscribe_order_topic(strategy_id);

        algo.submit_order(order, None, None).unwrap();

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        assert!(events.borrow().is_empty());
    }

    #[rstest]
    fn test_algorithm_submit_order_rejects_accepted_emulated_spawn_before_restoring_primary() {
        let (mut algo, primary_id, _) = setup_pending_spawn();
        let mut primary = algo.cache().order(&primary_id).unwrap();
        let spawned = algo
            .spawn_limit(
                &mut primary,
                Quantity::from("0.2"),
                Price::from("50000.0"),
                TimeInForce::Gtc,
                None,
                false,
                false,
                None,
                Some(TriggerType::BidAsk),
                None,
                true,
            )
            .unwrap();
        let retained = OrderAny::Limit(spawned);
        let mut accepted = retained.clone();
        accepted.set_emulation_trigger(None);
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        algo.submit_order(accepted.clone(), None, None).unwrap();
        submit_order_in_cache(&mut algo, &mut accepted);
        accept_spawned_order(&mut algo, &mut accepted);
        let primary_before = algo.cache().order(&primary_id).unwrap();
        let (handler, events) = subscribe_order_topic(retained.strategy_id());

        let result = algo.submit_order(retained.clone(), None, None);

        msgbus::unsubscribe_order_events(
            format!("events.order.{}", retained.strategy_id()).into(),
            &handler,
        );
        let cache = algo.cache();
        let primary_after = cache.order(&primary_id).unwrap();
        let cached = cache.order(&retained.client_order_id()).unwrap();
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Order denied: duplicate {}", retained.client_order_id())
        );
        assert_eq!(risk_messages.get_messages().len(), 1);
        assert!(events.borrow().is_empty());
        assert_eq!(primary_after.quantity(), Quantity::from("0.3"));
        assert_eq!(primary_after.events(), primary_before.events());
        assert_eq!(
            serde_json::to_value(&primary_after).unwrap(),
            serde_json::to_value(&primary_before).unwrap()
        );
        assert_eq!(cached.status(), OrderStatus::Accepted);
        assert_eq!(cached.events(), accepted.events());
        assert_eq!(
            serde_json::to_value(&cached).unwrap(),
            serde_json::to_value(&accepted).unwrap()
        );
    }

    #[rstest]
    fn test_algorithm_submit_order_refuses_emulated_limit_spawn() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-EMULATED-LIMIT");
        let order = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-ALGO-EMULATED-LIMIT"))
            .quantity(Quantity::from("1.0"))
            .build();
        let mut primary = TestOrderStubs::make_accepted_order(&order);
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, false).unwrap();
        }
        let (event_handler, events) = subscribe_order_topic(strategy_id);
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let (emulator_handler, emulator_messages): (
            _,
            TypedIntoMessageSavingHandler<TradingCommand>,
        ) = get_typed_into_message_saving_handler(Some(Ustr::from("OrderEmulator.execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::order_emulator_execute(),
            emulator_handler,
        );

        let spawned = algo
            .spawn_limit(
                &mut primary,
                Quantity::from("0.4"),
                Price::from("50000.0"),
                TimeInForce::Gtc,
                None,
                false,
                false,
                None,
                Some(TriggerType::BidAsk),
                None,
                true,
            )
            .unwrap();
        let spawned = OrderAny::Limit(spawned);
        let client_order_id = spawned.client_order_id();
        let result = algo.submit_order(spawned, None, None);

        msgbus::unsubscribe_order_events(
            format!("events.order.{strategy_id}").into(),
            &event_handler,
        );
        let cache = algo.core.cache_ref();
        let error = result.unwrap_err();
        assert!(
            error
                .downcast_ref::<EmulatedOrderSubmissionError>()
                .is_some()
        );
        let error = error.to_string();
        assert!(error.contains("live emulation trigger"), "{error}");
        assert!(error.contains(client_order_id.as_str()), "{error}");
        assert!(risk_messages.get_messages().is_empty());
        assert!(emulator_messages.get_messages().is_empty());
        assert!(!cache.order_exists(&client_order_id));
        assert!(!events.borrow().iter().any(|event| matches!(
            event,
            OrderEventAny::Initialized(initialized)
                if initialized.client_order_id == client_order_id
        )));
        // The spawn already reduced the accepted primary locally (the venue
        // still works 1.0); restoration declines to mutate a non-local
        // primary, so the local deduction stands.
        assert_eq!(
            cache.order(&primary.client_order_id()).unwrap().quantity(),
            Quantity::from("0.6"),
        );
        drop(cache);
        assert!(
            algo.core
                .take_pending_spawn_reduction(client_order_id)
                .is_none()
        );
    }

    #[rstest]
    fn test_algorithm_submit_order_routes_unemulated_spawn_to_risk() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let mut primary = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-ALGO-UNEMULATED"))
            .quantity(Quantity::from("1.0"))
            .build();
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );

        let spawned = algo
            .spawn_limit(
                &mut primary,
                Quantity::from("0.4"),
                Price::from("50000.0"),
                TimeInForce::Gtc,
                None,
                false,
                false,
                None,
                None,
                None,
                false,
            )
            .unwrap();
        let order = OrderAny::Limit(spawned);
        let client_order_id = order.client_order_id();
        let order_init = OrderInitialized::from(&order);
        let position_id = Some(PositionId::from("POS-17"));
        let client_id = Some(ClientId::from("ROUTE-4"));

        algo.submit_order(order, position_id, client_id).unwrap();

        let risk_messages = risk_messages.get_messages();

        let [TradingCommand::SubmitOrder(command)] = risk_messages.as_slice() else {
            panic!("expected one SubmitOrder command, was {risk_messages:?}");
        };

        let cache = algo.cache();

        assert_eq!(command.client_order_id, client_order_id);
        assert_eq!(command.order_init, order_init);
        assert_eq!(command.position_id, position_id);
        assert_eq!(command.client_id, client_id);
        assert_eq!(cache.position_id(&client_order_id), position_id);
        assert_eq!(cache.client_id(&client_order_id), client_id);
    }

    #[rstest]
    fn test_algorithm_spawn_market_with_reduce_primary() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        // Make accepted so OrderUpdated can be applied
        let mut primary = TestOrderStubs::make_accepted_order(&order);

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, false).unwrap();
        }

        let spawned = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.4"),
                TimeInForce::Ioc,
                false,
                None,
                true, // reduce_primary = true
            )
            .unwrap();

        assert_eq!(spawned.quantity, Quantity::from("0.4"));
        assert_eq!(primary.quantity(), Quantity::from("0.6"));
    }
    #[rstest]
    fn test_algorithm_forwards_captured_params_to_spawned_order() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-FWD-001");
        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            strategy_id,
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-FWD-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, true).unwrap();
        }

        let params = nautilus_core::Params::new(
            [("is_leverage".to_string(), serde_json::Value::Bool(true))].into(),
        );

        let command = SubmitOrder::new(
            TraderId::from("TRADER-001"),
            None,
            strategy_id,
            primary.instrument_id(),
            primary.client_order_id(),
            primary.init_event().clone(),
            primary.exec_algorithm_id(),
            None,
            Some(params),
            UUID4::new(),
            0.into(),
            None,
            None,
        );
        algo.execute(TradingCommand::SubmitOrder(command)).unwrap();

        let received = Rc::new(RefCell::new(None::<SubmitOrder>));
        let handler = msgbus::TypedIntoHandler::from({
            let captured = received.clone();
            move |cmd: TradingCommand| {
                if let TradingCommand::SubmitOrder(cmd) = cmd {
                    *captured.borrow_mut() = Some(cmd);
                }
            }
        });
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );

        let spawned = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.4"),
                TimeInForce::Ioc,
                false,
                None,
                false, // reduce_primary
            )
            .unwrap();
        algo.submit_order(OrderAny::Market(spawned), None, None)
            .unwrap();

        let captured = received.borrow();
        let cmd = captured.as_ref().expect("expected a forwarded SubmitOrder");
        assert_eq!(cmd.client_order_id, ClientOrderId::from("O-FWD-001-E1"));
        assert_eq!(
            cmd.params.as_ref().and_then(|p| p.get_bool("is_leverage")),
            Some(true),
        );
    }

    #[rstest]
    fn test_algorithm_routes_modify_and_cancel_commands_through_engine_queues() {
        let mut modify_algo = create_test_algorithm();
        let mut cancel_algo = create_test_algorithm();
        register_algorithm(&mut modify_algo);
        register_algorithm(&mut cancel_algo);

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

        let mut modify_order = TestOrderStubs::make_accepted_order(
            &OrderTestBuilder::new(OrderType::Limit)
                .strategy_id(StrategyId::from("STRAT-ALGO-ROUTING"))
                .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
                .client_order_id(ClientOrderId::from("O-ALGO-MODIFY"))
                .quantity(Quantity::from("1.0"))
                .price(Price::from("50000.0"))
                .build(),
        );
        let mut cancel_order = TestOrderStubs::make_accepted_order(
            &OrderTestBuilder::new(OrderType::Market)
                .strategy_id(StrategyId::from("STRAT-ALGO-ROUTING"))
                .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
                .client_order_id(ClientOrderId::from("O-ALGO-CANCEL"))
                .quantity(Quantity::from("1.0"))
                .build(),
        );
        {
            let cache_rc = modify_algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache
                .add_order(modify_order.clone(), None, None, false)
                .unwrap();
        }
        {
            let cache_rc = cancel_algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache
                .add_order(cancel_order.clone(), None, None, false)
                .unwrap();
        }

        modify_algo
            .modify_order(
                &mut modify_order,
                None,
                Some(Price::from("51000.0")),
                None,
                None,
            )
            .unwrap();
        cancel_algo.cancel_order(&mut cancel_order, None).unwrap();

        let risk_messages = risk_messages.get_messages();
        let exec_messages = exec_messages.get_messages();
        assert_eq!(risk_messages.len(), 1);
        assert!(matches!(
            risk_messages.first(),
            Some(TradingCommand::ModifyOrder(command))
                if command.client_order_id == modify_order.client_order_id()
        ));
        assert_eq!(exec_messages.len(), 1);
        assert!(matches!(
            exec_messages.first(),
            Some(TradingCommand::CancelOrder(command))
                if command.client_order_id == cancel_order.client_order_id()
        ));
    }

    #[rstest]
    fn test_algorithm_submit_order_list_captures_params_per_order() {
        use nautilus_common::messages::execution::SubmitOrderList;
        use nautilus_model::identifiers::OrderListId;

        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-LIST-001");
        let order1 = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            strategy_id,
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-LIST-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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
        let order2 = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            strategy_id,
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-LIST-002"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(order1.clone(), None, None, true).unwrap();
            cache.add_order(order2.clone(), None, None, true).unwrap();
        }

        let order_list = OrderList::new(
            OrderListId::from("OL-001"),
            order1.instrument_id(),
            strategy_id,
            vec![order1.client_order_id(), order2.client_order_id()],
            0.into(),
        );

        let params = nautilus_core::Params::new(
            [("is_leverage".to_string(), serde_json::Value::Bool(true))].into(),
        );

        let command = SubmitOrderList::new(
            TraderId::from("TRADER-001"),
            None,
            strategy_id,
            order_list,
            vec![order1.init_event().clone(), order2.init_event().clone()],
            order1.exec_algorithm_id(),
            None,
            Some(params),
            UUID4::new(),
            0.into(),
            None,
            None,
        );
        algo.execute(TradingCommand::SubmitOrderList(command))
            .unwrap();

        assert_eq!(
            algo.order_client_ids,
            [
                ClientOrderId::from("O-LIST-001"),
                ClientOrderId::from("O-LIST-002"),
            ],
        );

        for id in ["O-LIST-001", "O-LIST-002"] {
            assert_eq!(
                algo.core
                    .submit_params(&ClientOrderId::from(id))
                    .and_then(|p| p.get_bool("is_leverage")),
                Some(true),
                "expected forwarded params for {id}",
            );
        }
    }

    #[rstest]
    fn test_algorithm_generate_order_canceled() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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

        let event = algo.generate_order_canceled(&order, None);

        assert_eq!(event.trader_id, TraderId::from("TRADER-001"));
        assert_eq!(event.strategy_id, StrategyId::from("STRAT-001"));
        assert_eq!(event.instrument_id, InstrumentId::from("BTC/USDT.BINANCE"));
        assert_eq!(event.client_order_id, ClientOrderId::from("O-001"));
    }

    #[rstest]
    fn test_algorithm_handle_cancel_order_publishes_instrument_canceled_topic() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-CANCEL-PUBLISH");
        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            strategy_id,
            instrument_id,
            ClientOrderId::from("O-ALGO-CANCEL"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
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
        let order = TestOrderStubs::make_accepted_order(&order);

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(order.clone(), None, None, false).unwrap();
        }

        let received = Rc::new(RefCell::new(Vec::<OrderEventAny>::new()));
        let handler = TypedHandler::from({
            let received = received.clone();
            move |event: &OrderEventAny| {
                received.borrow_mut().push(event.clone());
            }
        });
        let topic = msgbus::switchboard::get_order_canceled_topic(instrument_id);
        msgbus::subscribe_order_events(topic.into(), handler.clone(), None);

        let command = CancelOrder::new(
            order.trader_id(),
            None,
            strategy_id,
            instrument_id,
            order.client_order_id(),
            order.venue_order_id(),
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        );
        algo.handle_cancel_order(command).unwrap();

        msgbus::unsubscribe_order_events(topic.into(), &handler);
        let received = received.borrow();
        assert_eq!(received.len(), 1);
        assert!(matches!(received[0], OrderEventAny::Canceled(_)));
        assert_eq!(received[0].client_order_id(), order.client_order_id());
        assert_eq!(received[0].instrument_id(), instrument_id);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_algorithm_cancel_refusal_publishes_without_changing_lifecycle(#[case] cached: bool) {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);
        let strategy_id = StrategyId::from("STRAT-ALGO-CANCEL-DENY");
        let mut order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
            .strategy_id(strategy_id)
            .client_order_id(ClientOrderId::from("O-ALGO-CANCEL-DENY"))
            .quantity(Quantity::from("2.5"))
            .build();

        if cached {
            let canceled = OrderCanceledSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(strategy_id)
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .build();
            order.apply(OrderEventAny::Canceled(canceled)).unwrap();
            algo.core
                .cache_rc()
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }

        let (handler, events) = subscribe_order_topic(strategy_id);
        let cause = UUID4::new();

        let command = CancelOrder::new(
            order.trader_id(),
            None,
            if cached {
                StrategyId::from("OTHER-REQUESTER")
            } else {
                strategy_id
            },
            order.instrument_id(),
            order.client_order_id(),
            order.venue_order_id(),
            cause,
            UnixNanos::from(17),
            None,
            None,
            None,
        );

        algo.handle_cancel_order(command).unwrap();
        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        let events = events.borrow();

        let [OrderEventAny::CancelDenied(event)] = events.as_slice() else {
            panic!("expected one cancel denial: {events:?}")
        };

        assert_eq!(event.trader_id, order.trader_id());
        assert_eq!(event.strategy_id, strategy_id);
        assert_eq!(event.instrument_id, order.instrument_id());
        assert_eq!(event.client_order_id, order.client_order_id());
        assert_eq!(event.venue_order_id, order.venue_order_id());
        assert_eq!(event.account_id, order.account_id());
        assert_eq!(event.causation_id, Some(cause));
        assert_eq!(
            event.reason,
            if cached {
                "Order already closed"
            } else {
                "Order not found in cache"
            }
        );
        let cache = algo.cache();
        if cached {
            let actual = cache.order(&order.client_order_id()).unwrap();
            assert_eq!(actual.status(), order.status());
            assert_eq!(actual.quantity(), order.quantity());
            assert_eq!(actual.filled_qty(), order.filled_qty());
            assert_eq!(actual.ts_closed(), order.ts_closed());
        } else {
            assert!(!cache.order_exists(&order.client_order_id()));
        }
    }

    #[rstest]
    fn test_algorithm_execute_dispatches_modify_order_to_handler() {
        let unique_id = format!("TEST-{}", UUID4::new());
        let config = ExecutionAlgorithmConfig {
            exec_algorithm_id: Some(ExecAlgorithmId::new(&unique_id)),
            ..Default::default()
        };
        let mut algo = ModifyDispatchAlgorithm::new(config);
        algo.core
            .register(
                TraderId::from("TRADER-001"),
                Rc::new(RefCell::new(VirtualClock::new())),
                Rc::new(RefCell::new(Cache::default())),
            )
            .unwrap();
        algo.transition_state(ComponentTrigger::Initialize).unwrap();
        algo.transition_state(ComponentTrigger::Start).unwrap();
        algo.transition_state(ComponentTrigger::StartCompleted)
            .unwrap();

        let client_order_id = ClientOrderId::from("O-ALGO-DISPATCH");
        let command = ModifyOrder::new(
            TraderId::from("TRADER-001"),
            None,
            StrategyId::from("STRAT-ALGO-DISPATCH"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            client_order_id,
            None,
            Some(Quantity::from("0.5")),
            None,
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        );

        algo.execute(TradingCommand::ModifyOrder(command)).unwrap();

        assert_eq!(algo.modify_client_order_ids, vec![client_order_id]);
    }

    #[rstest]
    fn test_stopped_algorithm_denies_commands() {
        use nautilus_common::messages::execution::SubmitOrderList;
        use nautilus_model::identifiers::OrderListId;

        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);
        algo.transition_state(ComponentTrigger::Stop).unwrap();
        algo.transition_state(ComponentTrigger::StopCompleted)
            .unwrap();
        let strategy = StrategyId::from("Inactive-001");

        let [held, single, first, last] = ["O-HELD", "O-SINGLE", "O-FIRST", "O-LAST"].map(|id| {
            let id = ClientOrderId::from(id);
            let order = OrderTestBuilder::new(OrderType::Market)
                .strategy_id(strategy)
                .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
                .client_order_id(id)
                .quantity(Quantity::from(3))
                .exec_algorithm_id(algo.id())
                .exec_spawn_id(id)
                .build();
            algo.core
                .cache_rc()
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
            order
        });

        let (handler, events) = subscribe_order_topic(strategy);
        let trader = held.trader_id();
        let instrument = held.instrument_id();
        let id = held.client_order_id();
        let [modify, cancel, submit, list] = std::array::from_fn(|_| UUID4::new());
        algo.execute(TradingCommand::ModifyOrder(ModifyOrder::new(
            trader,
            None,
            strategy,
            instrument,
            id,
            None,
            Some(Quantity::from(2)),
            None,
            None,
            modify,
            0.into(),
            None,
            None,
            None,
        )))
        .unwrap();
        algo.core
            .cache_rc()
            .borrow_mut()
            .mark_cancel_all_derived_command(cancel);
        algo.execute(TradingCommand::CancelOrder(CancelOrder::new(
            trader,
            None,
            strategy,
            instrument,
            id,
            None,
            cancel,
            0.into(),
            None,
            None,
            None,
        )))
        .unwrap();
        assert!(
            !algo
                .core
                .cache_rc()
                .borrow_mut()
                .take_cancel_all_derived_command(&cancel),
        );
        algo.execute(TradingCommand::SubmitOrder(SubmitOrder::from_order(
            &single,
            trader,
            None,
            None,
            submit,
            0.into(),
        )))
        .unwrap();
        let members = [&first, &single, &last];

        let order_list = OrderList::new(
            OrderListId::from("OL-001"),
            instrument,
            strategy,
            members.map(|o| o.client_order_id()).to_vec(),
            0.into(),
        );

        algo.execute(TradingCommand::SubmitOrderList(SubmitOrderList::new(
            trader,
            None,
            strategy,
            order_list,
            members.map(|o| o.init_event().clone()).to_vec(),
            Some(algo.id()),
            None,
            None,
            list,
            0.into(),
            None,
            None,
        )))
        .unwrap();
        msgbus::unsubscribe_order_events(format!("events.order.{strategy}").into(), &handler);
        assert!(algo.order_client_ids.is_empty());
        let events = events.borrow();

        let [
            OrderEventAny::ModifyDenied(m),
            OrderEventAny::CancelDenied(c),
            OrderEventAny::Denied(s),
            OrderEventAny::Denied(f),
            OrderEventAny::Denied(l),
        ] = events.as_slice()
        else {
            panic!("Unexpected events: {events:?}");
        };

        assert_eq!((m.client_order_id, m.causation_id), (id, Some(modify)));
        assert_eq!((c.client_order_id, c.causation_id), (id, Some(cancel)));
        assert_eq!(m.reason, "Execution algorithm is not running");
        assert_eq!(c.reason, m.reason);
        let cache = algo.core.cache_ref();
        let held = cache.order(&id).unwrap();
        assert_eq!(held.status(), OrderStatus::Initialized);
        assert_eq!(held.quantity(), Quantity::from(3));

        for (event, order, cause) in [(s, single, submit), (f, first, list), (l, last, list)] {
            assert_eq!(event.client_order_id, order.client_order_id());
            assert_eq!(event.causation_id, Some(cause));
            assert_eq!(event.reason, m.reason);
            let cached = cache.order(&event.client_order_id).unwrap();
            assert_eq!(cached.status(), OrderStatus::Denied);
            assert_eq!(cached.event_count(), 2);
        }
    }

    #[rstest]
    fn test_algorithm_handle_modify_order_denies_active_local_order() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-MODIFY");
        let order = OrderTestBuilder::new(OrderType::Market)
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
            .client_order_id(ClientOrderId::from("O-ALGO-MODIFY"))
            .quantity(Quantity::from("1.0"))
            .exec_algorithm_id(algo.id())
            .exec_spawn_id(ClientOrderId::from("O-ALGO-MODIFY"))
            .build();
        {
            let cache_rc = algo.core.cache_rc();
            cache_rc
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }
        let (handler, events) = subscribe_order_topic(strategy_id);
        let command = ModifyOrder::new(
            order.trader_id(),
            None,
            strategy_id,
            order.instrument_id(),
            order.client_order_id(),
            None,
            Some(Quantity::from("0.5")),
            None,
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        );

        let command_id = command.command_id;
        algo.execute(TradingCommand::ModifyOrder(command)).unwrap();

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        let cached_order = algo.cache().order(&order.client_order_id()).unwrap();
        assert_eq!(cached_order.status(), OrderStatus::Initialized);
        assert_eq!(cached_order.quantity(), Quantity::from("1.0"));
        let events = events.borrow();
        assert_eq!(events.len(), 1);

        let OrderEventAny::ModifyDenied(denied) = &events[0] else {
            panic!("Expected modify denial");
        };

        assert_eq!(denied.causation_id, Some(command_id));
        assert_eq!(denied.client_order_id, order.client_order_id());
        assert_eq!(denied.strategy_id, strategy_id);
        assert_eq!(denied.instrument_id, order.instrument_id());
        assert_eq!(denied.reason, "Order is being executed by this algorithm");
        assert_eq!(cached_order.price(), order.price());
        assert_eq!(cached_order.trigger_price(), order.trigger_price());
        assert_eq!(cached_order.exec_algorithm_id(), order.exec_algorithm_id());
        assert_eq!(cached_order.exec_spawn_id(), order.exec_spawn_id());
        assert_eq!(cached_order.ts_closed(), None);
    }

    #[rstest]
    fn test_algorithm_modify_order_in_place_updates_quantity() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let strategy_id = StrategyId::from("STRAT-ALGO-MODIFY-IN-PLACE");
        let mut order = OrderAny::Limit(LimitOrder::new(
            TraderId::from("TRADER-001"),
            strategy_id,
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-001"),
            OrderSide::Buy,
            Quantity::from("1.0"),
            Price::from("50000.0"),
            TimeInForce::Gtc,
            None,  // expire_time
            false, // post_only
            false, // reduce_only
            false, // quote_quantity
            None,  // display_qty
            None,  // emulation_trigger
            None,  // trigger_instrument_id
            None,  // contingency_type
            None,  // order_list_id
            None,  // linked_order_ids
            None,  // parent_order_id
            None,  // exec_algorithm_id
            None,  // exec_algorithm_params
            None,  // exec_spawn_id
            None,  // tags
            UUID4::new(),
            0.into(),
        ));

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(order.clone(), None, None, false).unwrap();
        }

        let new_qty = Quantity::from("0.5");
        let (handler, events) = subscribe_order_topic(strategy_id);

        algo.modify_order_in_place(&mut order, Some(new_qty), None, None)
            .unwrap();

        msgbus::unsubscribe_order_events(format!("events.order.{strategy_id}").into(), &handler);
        let events = events.borrow();

        assert_eq!(order.quantity(), new_qty);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            OrderEventAny::Updated(event) if event.quantity == new_qty
        ));
    }

    #[rstest]
    fn test_algorithm_modify_order_in_place_rejects_no_changes() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let mut order = OrderAny::Limit(LimitOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("BTC/USDT.BINANCE"),
            ClientOrderId::from("O-001"),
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
            0.into(),
        ));

        // Try to modify with same quantity - should fail
        let result =
            algo.modify_order_in_place(&mut order, Some(Quantity::from("1.0")), None, None);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("no parameters differ")
        );
    }

    #[rstest]
    fn test_spawned_order_denied_restores_primary_quantity() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let exec_algorithm_id = algo.id();
        let client_order_id = ClientOrderId::from("O-001");

        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            false,
            None,
            None,
            None,
            None,
            Some(exec_algorithm_id),
            None,
            Some(client_order_id),
            None,
        ));

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, false).unwrap();
        }

        let spawned = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.5"),
                TimeInForce::Fok,
                false,
                None,
                true,
            )
            .unwrap();

        assert_eq!(primary.quantity(), Quantity::from("0.5"));

        let spawned_order = OrderAny::Market(spawned);
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache
                .add_order(spawned_order.clone(), None, None, false)
                .unwrap();
        }

        let denied = OrderDeniedSpec::builder()
            .trader_id(spawned_order.trader_id())
            .strategy_id(spawned_order.strategy_id())
            .instrument_id(spawned_order.instrument_id())
            .client_order_id(spawned_order.client_order_id())
            .reason("TEST_DENIAL".into())
            .build();

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.update_order(&OrderEventAny::Denied(denied)).unwrap();
        }

        algo.handle_order_event(OrderEventAny::Denied(denied));

        let restored_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(restored_primary.quantity(), Quantity::from("1.0"));
    }

    #[rstest]
    fn test_spawned_order_rejected_restores_primary_quantity() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let exec_algorithm_id = algo.id();
        let client_order_id = ClientOrderId::from("O-001");

        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            false,
            None,
            None,
            None,
            None,
            Some(exec_algorithm_id),
            None,
            Some(client_order_id),
            None,
        ));

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, false).unwrap();
        }

        let spawned = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.5"),
                TimeInForce::Fok,
                false,
                None,
                true,
            )
            .unwrap();

        assert_eq!(primary.quantity(), Quantity::from("0.5"));

        let spawned_order = OrderAny::Market(spawned);
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache
                .add_order(spawned_order.clone(), None, None, false)
                .unwrap();
        }

        let rejected = OrderRejectedSpec::builder()
            .trader_id(spawned_order.trader_id())
            .strategy_id(spawned_order.strategy_id())
            .instrument_id(spawned_order.instrument_id())
            .client_order_id(spawned_order.client_order_id())
            .account_id(AccountId::from("BINANCE-001"))
            .reason("TEST_REJECTION".into())
            .build();

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache
                .update_order(&OrderEventAny::Rejected(rejected))
                .unwrap();
        }

        algo.handle_order_event(OrderEventAny::Rejected(rejected));

        let restored_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(restored_primary.quantity(), Quantity::from("1.0"));
    }

    #[rstest]
    fn test_spawned_order_with_reduce_primary_false_does_not_restore() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let exec_algorithm_id = algo.id();
        let client_order_id = ClientOrderId::from("O-001");

        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            false,
            None,
            None,
            None,
            None,
            Some(exec_algorithm_id),
            None,
            Some(client_order_id),
            None,
        ));

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, false).unwrap();
        }

        let spawned = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.5"),
                TimeInForce::Fok,
                false,
                None,
                false,
            )
            .unwrap();

        assert_eq!(primary.quantity(), Quantity::from("1.0"));

        let spawned_order = OrderAny::Market(spawned);
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache
                .add_order(spawned_order.clone(), None, None, false)
                .unwrap();
        }

        let denied = OrderDeniedSpec::builder()
            .trader_id(spawned_order.trader_id())
            .strategy_id(spawned_order.strategy_id())
            .instrument_id(spawned_order.instrument_id())
            .client_order_id(spawned_order.client_order_id())
            .reason("TEST_DENIAL".into())
            .build();

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.update_order(&OrderEventAny::Denied(denied)).unwrap();
        }

        algo.handle_order_event(OrderEventAny::Denied(denied));

        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("1.0"));
    }

    #[rstest]
    fn test_multiple_spawns_with_one_denied_restores_correctly() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let exec_algorithm_id = algo.id();
        let client_order_id = ClientOrderId::from("O-001");

        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            false,
            None,
            None,
            None,
            None,
            Some(exec_algorithm_id),
            None,
            Some(client_order_id),
            None,
        ));

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, false).unwrap();
        }

        let spawned1 = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.3"),
                TimeInForce::Fok,
                false,
                None,
                true,
            )
            .unwrap();
        let spawned2 = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.4"),
                TimeInForce::Fok,
                false,
                None,
                true,
            )
            .unwrap();
        assert_eq!(primary.quantity(), Quantity::from("0.3"));

        let spawned_order1 = OrderAny::Market(spawned1);
        let spawned_order2 = OrderAny::Market(spawned2);
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(spawned_order1, None, None, false).unwrap();
            cache
                .add_order(spawned_order2.clone(), None, None, false)
                .unwrap();
        }

        let denied = OrderDeniedSpec::builder()
            .trader_id(spawned_order2.trader_id())
            .strategy_id(spawned_order2.strategy_id())
            .instrument_id(spawned_order2.instrument_id())
            .client_order_id(spawned_order2.client_order_id())
            .reason("TEST_DENIAL".into())
            .build();

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.update_order(&OrderEventAny::Denied(denied)).unwrap();
        }

        let (handler, events) = subscribe_order_topic(spawned_order2.strategy_id());

        algo.handle_order_event(OrderEventAny::Denied(denied));

        msgbus::unsubscribe_order_events(
            format!("events.order.{}", spawned_order2.strategy_id()).into(),
            &handler,
        );
        let events = events.borrow();

        let restored_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(restored_primary.quantity(), Quantity::from("0.7"));
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            OrderEventAny::Updated(event) if event.quantity == Quantity::from("0.7")
        ));
    }

    #[rstest]
    fn test_spawned_order_accepted_then_canceled_restores_reduction() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();

        let primary_after_accept = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(primary_after_accept.quantity(), Quantity::from("0.5"));

        // Per the maintainer's ruling, acceptance preserves the reduction until terminal outcome
        cancel_spawned_order(&mut algo, &mut spawned_order);

        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("1.0"));
    }

    #[rstest]
    fn test_spawned_order_canceled_after_primary_submission_does_not_restore_reduction() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        let mut primary = algo.cache().order(&client_order_id).unwrap();
        submit_order_in_cache(&mut algo, &mut primary);

        cancel_spawned_order(&mut algo, &mut spawned_order);

        let mut submitted_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(submitted_primary.quantity(), Quantity::from("0.5"));
        assert!(
            algo.core
                .take_pending_spawn_reduction(spawned_order.client_order_id())
                .is_none()
        );
        fill_spawned_order(&mut algo, &mut submitted_primary, Quantity::from("0.5"));
        assert!(submitted_primary.is_closed());
        assert_eq!(submitted_primary.status(), OrderStatus::Filled);
    }

    #[rstest]
    fn test_spawned_order_canceled_during_primary_submission_handoff_does_not_restore() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        let primary = algo.cache().order(&client_order_id).unwrap();
        algo.core
            .add_spawn_fill_debt(client_order_id, Quantity::from("0.1"));
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let strategy_id = primary.strategy_id();
        let (event_handler, events) = subscribe_order_topic(strategy_id);

        algo.submit_order(primary, None, None).unwrap();
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().status(),
            OrderStatus::Initialized,
        );
        cancel_spawned_order(&mut algo, &mut spawned_order);

        msgbus::unsubscribe_order_events(
            format!("events.order.{strategy_id}").into(),
            &event_handler,
        );
        let risk_messages = risk_messages.get_messages();
        let [TradingCommand::SubmitOrder(command)] = risk_messages.as_slice() else {
            panic!("Expected exactly one SubmitOrder command");
        };
        assert_eq!(command.client_order_id, client_order_id);
        // The command carries the primary's reduced quantity at submission,
        // matching the cached order asserted below.
        assert_eq!(command.order_init.quantity, Quantity::from("0.5"));
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.5"),
        );
        assert!(!events.borrow().iter().any(|event| matches!(
            event,
            OrderEventAny::Updated(updated) if updated.client_order_id == client_order_id
        )));
        assert!(
            algo.core
                .take_pending_spawn_reduction(spawned_order.client_order_id())
                .is_none()
        );
        assert!(algo.core.spawn_fill_debt(client_order_id).is_none());
    }

    #[rstest]
    fn test_late_spawn_fill_rededucts_restored_primary_before_final_submission() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut spawned_order);
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("1.0"),
        );

        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.5"));

        let mut primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(primary.quantity(), Quantity::from("0.5"));
        submit_order_in_cache(&mut algo, &mut primary);
        assert_eq!(
            spawned_order.filled_qty() + primary.quantity(),
            Quantity::from("1.0"),
        );
    }

    #[rstest]
    fn test_late_spawn_fill_during_primary_submission_handoff_does_not_rededuct() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut spawned_order);
        let primary = algo.cache().order(&client_order_id).unwrap();
        algo.core
            .add_spawn_fill_debt(client_order_id, Quantity::from("0.1"));
        let (risk_handler, risk_messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let strategy_id = primary.strategy_id();
        let (event_handler, events) = subscribe_order_topic(strategy_id);

        algo.submit_order(primary, None, None).unwrap();
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().status(),
            OrderStatus::Initialized,
        );
        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.5"));

        msgbus::unsubscribe_order_events(
            format!("events.order.{strategy_id}").into(),
            &event_handler,
        );
        let risk_messages = risk_messages.get_messages();
        let [TradingCommand::SubmitOrder(command)] = risk_messages.as_slice() else {
            panic!("Expected exactly one SubmitOrder command");
        };
        assert_eq!(command.client_order_id, client_order_id);
        // The cancellation restored the primary to 1.0 before submission, so
        // the command carries the full quantity.
        assert_eq!(command.order_init.quantity, Quantity::from("1.0"));
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("1.0"),
        );
        assert!(!events.borrow().iter().any(|event| matches!(
            event,
            OrderEventAny::Updated(updated) if updated.client_order_id == client_order_id
        )));
        assert!(
            algo.core
                .take_pending_spawn_reduction(spawned_order.client_order_id())
                .is_none()
        );
        assert!(algo.core.spawn_fill_debt(client_order_id).is_none());
    }

    #[rstest]
    fn test_converted_quote_spawn_canceled_unfilled_restores_full_quote_quantity() {
        let (mut algo, client_order_id, mut spawned_order) =
            setup_accepted_quote_spawn(Quantity::from("100"), Quantity::from("50"));
        convert_spawn_to_base(&mut algo, &mut spawned_order, Quantity::from("5"));

        cancel_spawned_order(&mut algo, &mut spawned_order);

        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("100"),
        );
        assert!(
            algo.cache()
                .order(&client_order_id)
                .unwrap()
                .is_quote_quantity()
        );
        assert_eq!(
            algo.core
                .spawn_reduction(spawned_order.client_order_id())
                .unwrap()
                .restored_qty
                .unwrap(),
            Quantity::from("50"),
        );
    }

    #[rstest]
    fn test_converted_quote_spawn_partial_fill_restores_proportional_quote_quantity() {
        let (mut algo, client_order_id, mut spawned_order) =
            setup_accepted_quote_spawn(Quantity::from("100"), Quantity::from("50"));
        convert_spawn_to_base(&mut algo, &mut spawned_order, Quantity::from("5"));
        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("2"));

        cancel_spawned_order(&mut algo, &mut spawned_order);

        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("80"),
        );
        assert!(
            algo.cache()
                .order(&client_order_id)
                .unwrap()
                .is_quote_quantity()
        );
        assert_eq!(
            algo.core
                .spawn_reduction(spawned_order.client_order_id())
                .unwrap()
                .restored_qty
                .unwrap(),
            Quantity::from("30"),
        );
    }

    #[rstest]
    fn test_converted_quote_spawn_late_fill_charges_proportional_quote_quantity() {
        let (mut algo, client_order_id, mut spawned_order) =
            setup_accepted_quote_spawn(Quantity::from("100"), Quantity::from("50"));
        convert_spawn_to_base(&mut algo, &mut spawned_order, Quantity::from("5"));
        cancel_spawned_order(&mut algo, &mut spawned_order);

        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("1"));

        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("90"),
        );
        assert!(
            algo.cache()
                .order(&client_order_id)
                .unwrap()
                .is_quote_quantity()
        );
        assert_eq!(
            algo.core
                .spawn_reduction(spawned_order.client_order_id())
                .unwrap()
                .restored_qty
                .unwrap(),
            Quantity::from("40"),
        );
    }

    #[rstest]
    fn test_converted_quote_spawn_restoration_rounds_down_to_primary_precision() {
        let (mut algo, client_order_id, mut spawned_order) =
            setup_accepted_quote_spawn(Quantity::from("20.00"), Quantity::from("10.00"));
        convert_spawn_to_base(&mut algo, &mut spawned_order, Quantity::from("3.000"));
        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("1.000"));

        cancel_spawned_order(&mut algo, &mut spawned_order);

        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("16.66"),
        );
        assert!(
            algo.cache()
                .order(&client_order_id)
                .unwrap()
                .is_quote_quantity()
        );
        assert_eq!(
            algo.core
                .spawn_reduction(spawned_order.client_order_id())
                .unwrap()
                .restored_qty
                .unwrap(),
            Quantity::from("6.66"),
        );
    }

    #[rstest]
    fn test_converted_quote_spawn_repeated_fractional_late_fills_conserve_budget() {
        let (mut algo, client_order_id, mut spawned_order) =
            setup_accepted_quote_spawn(Quantity::from("20.00"), Quantity::from("10.00"));
        convert_spawn_to_base(&mut algo, &mut spawned_order, Quantity::from("3.000"));
        cancel_spawned_order(&mut algo, &mut spawned_order);

        for (primary_qty, restored_qty) in [
            (Quantity::from("16.66"), Quantity::from("6.66")),
            (Quantity::from("13.33"), Quantity::from("3.33")),
            (Quantity::from("10.00"), Quantity::from("0.00")),
        ] {
            fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("1.000"));
            assert_eq!(
                algo.cache().order(&client_order_id).unwrap().quantity(),
                primary_qty,
            );
            assert_eq!(
                algo.core
                    .spawn_reduction(spawned_order.client_order_id())
                    .unwrap()
                    .restored_qty
                    .unwrap(),
                restored_qty,
            );
        }
    }

    #[rstest]
    #[case::single_fill(Quantity::from("3.0"), 1)]
    #[case::split_fills(Quantity::from("0.1"), 30)]
    fn test_converted_quote_spawn_fill_partition_preserves_total(
        #[case] fill_qty: Quantity,
        #[case] fills: usize,
    ) {
        let (mut algo, primary_id, mut child) =
            setup_accepted_quote_spawn(Quantity::from("20"), Quantity::from("10"));
        convert_spawn_to_base(&mut algo, &mut child, Quantity::from("3.0"));
        cancel_spawned_order(&mut algo, &mut child);

        for _ in 0..fills {
            fill_spawned_order(&mut algo, &mut child, fill_qty);
        }

        assert_eq!(child.filled_qty(), Quantity::from("3.0"));
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("10")
        );
        assert_eq!(
            algo.core
                .spawn_reduction(child.client_order_id())
                .unwrap()
                .restored_qty,
            Some(Quantity::from("0"))
        );
        assert!(algo.core.spawn_fill_debt(primary_id).is_none());
    }

    #[rstest]
    fn test_increased_spawn_late_fill_debits_original_restoration() {
        let (mut algo, primary_id, mut child) = setup_pending_spawn();
        algo.modify_order_in_place(&mut child, Some(Quantity::from("0.8")), None, None)
            .unwrap();
        accept_spawned_order(&mut algo, &mut child);
        cancel_spawned_order(&mut algo, &mut child);

        fill_spawned_order(&mut algo, &mut child, Quantity::from("0.1"));

        assert_eq!(child.quantity(), Quantity::from("0.8"));
        assert_eq!(child.filled_qty(), Quantity::from("0.1"));
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("0.9")
        );
        assert_eq!(
            algo.core
                .spawn_reduction(child.client_order_id())
                .unwrap()
                .restored_qty,
            Some(Quantity::from("0.4"))
        );
        assert!(algo.core.spawn_fill_debt(primary_id).is_none());

        void_last_spawn_fill(&mut algo, &mut child, Quantity::from("0.1"));

        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("1.0")
        );
    }

    #[rstest]
    #[case::partial_fill(Quantity::from("0.1"))]
    #[case::full_fill(Quantity::from("0.5"))]
    fn test_voided_late_spawn_fill_restores_primary_quantity(
        #[case] fill_qty: Quantity,
        #[values(false, true)] stopped: bool,
    ) {
        let (mut algo, primary_id, mut child) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut child);
        fill_spawned_order(&mut algo, &mut child, fill_qty);
        if stopped {
            Component::stop(&mut algo).unwrap();
        }

        void_last_spawn_fill(&mut algo, &mut child, fill_qty);

        assert_eq!(child.filled_qty(), Quantity::from("0.0"));
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("1.0")
        );
        assert!(algo.core.spawn_fill_debt(primary_id).is_none());
        assert_eq!(
            algo.core
                .spawn_reduction(child.client_order_id())
                .unwrap()
                .restored_qty,
            Some(Quantity::from("0.5"))
        );
    }

    #[rstest]
    #[case::debt_only(
        Quantity::from("0.1"),
        Quantity::from("0.0"),
        Some(Quantity::from("0.1"))
    )]
    #[case::debt_and_quantity(Quantity::from("0.3"), Quantity::from("0.1"), None)]
    fn test_voided_late_spawn_fill_discharges_debt_before_restoring_quantity(
        #[case] voided_qty: Quantity,
        #[case] primary_qty: Quantity,
        #[case] debt_qty: Option<Quantity>,
    ) {
        let (mut algo, primary_id, mut child) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut child);
        let _second = spawn_reduced_child(&mut algo, primary_id, Quantity::from("0.8"));
        fill_spawned_order(&mut algo, &mut child, Quantity::from("0.4"));
        assert_eq!(
            algo.core.spawn_fill_debt(primary_id),
            Some(Quantity::from("0.2"))
        );

        void_last_spawn_fill(&mut algo, &mut child, voided_qty);

        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            primary_qty
        );
        assert_eq!(algo.core.spawn_fill_debt(primary_id), debt_qty);
        assert_eq!(child.filled_qty(), Quantity::from("0.4") - voided_qty);
        assert_eq!(
            algo.core
                .spawn_reduction(child.client_order_id())
                .unwrap()
                .restored_qty,
            Some(Quantity::from("0.1") + voided_qty)
        );
    }

    #[rstest]
    fn test_spawn_fill_void_before_restoration_preserves_reserved_quantity() {
        let (mut algo, primary_id, mut child) = setup_accepted_spawn();
        fill_spawned_order(&mut algo, &mut child, Quantity::from("0.1"));

        void_last_spawn_fill(&mut algo, &mut child, Quantity::from("0.1"));

        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("0.5")
        );
        assert_eq!(
            algo.core
                .spawn_reduction(child.client_order_id())
                .unwrap()
                .restored_qty,
            None
        );
        cancel_spawned_order(&mut algo, &mut child);
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("1.0")
        );
    }

    #[rstest]
    fn test_spawn_fill_void_after_primary_handoff_preserves_submitted_quantity() {
        let (mut algo, primary_id, mut child) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut child);
        fill_spawned_order(&mut algo, &mut child, Quantity::from("0.1"));
        let primary = algo.cache().order(&primary_id).unwrap();
        let (handler, _messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        algo.submit_order(primary, None, None).unwrap();

        void_last_spawn_fill(&mut algo, &mut child, Quantity::from("0.1"));

        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("0.9")
        );
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().status(),
            OrderStatus::Initialized
        );
        assert!(algo.core.primary_was_handed_off(primary_id));
        assert!(algo.core.spawn_reduction(child.client_order_id()).is_none());
        assert!(algo.core.spawn_fill_debt(primary_id).is_none());
    }

    #[rstest]
    fn test_converted_quote_spawn_fill_void_restores_cumulative_budget_once() {
        let (mut algo, primary_id, mut child) =
            setup_accepted_quote_spawn(Quantity::from("20.00"), Quantity::from("10.00"));
        convert_spawn_to_base(&mut algo, &mut child, Quantity::from("3.000"));
        cancel_spawned_order(&mut algo, &mut child);
        fill_spawned_order(&mut algo, &mut child, Quantity::from("1.000"));
        fill_spawned_order(&mut algo, &mut child, Quantity::from("1.000"));

        void_last_spawn_fill(&mut algo, &mut child, Quantity::from("0.500"));
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("15.00")
        );
        void_last_spawn_fill(&mut algo, &mut child, Quantity::from("1.000"));
        let duplicate = child.events().into_iter().last().unwrap().clone();
        algo.handle_order_event(duplicate);

        assert_eq!(child.filled_qty(), Quantity::from("1.000"));
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("16.66")
        );
        assert_eq!(
            algo.core
                .spawn_reduction(child.client_order_id())
                .unwrap()
                .restored_qty,
            Some(Quantity::from("6.66"))
        );
        assert!(algo.core.spawn_fill_debt(primary_id).is_none());
    }

    fn void_last_spawn_fill(algo: &mut TestAlgorithm, order: &mut OrderAny, quantity: Quantity) {
        let voided = last_spawn_fill_void(order, quantity);
        *order = algo
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::FillVoided(voided.clone()))
            .unwrap();
        algo.handle_order_event(OrderEventAny::FillVoided(voided));
    }

    fn last_spawn_fill_void(order: &OrderAny, quantity: Quantity) -> OrderFillVoided {
        let fill = order
            .events()
            .into_iter()
            .rev()
            .find_map(|event| match event {
                OrderEventAny::Filled(fill) => Some(fill.clone()),
                _ => None,
            })
            .unwrap();

        OrderFillVoidedSpec::builder()
            .trader_id(fill.trader_id)
            .strategy_id(fill.strategy_id)
            .instrument_id(fill.instrument_id)
            .client_order_id(fill.client_order_id)
            .venue_order_id(fill.venue_order_id)
            .account_id(fill.account_id)
            .trade_id(fill.trade_id)
            .voided_qty(quantity)
            .order_side(fill.order_side)
            .order_type(fill.order_type)
            .last_px(fill.last_px)
            .currency(fill.currency)
            .liquidity_side(fill.liquidity_side)
            .build()
    }

    #[rstest]
    fn test_amended_canceled_spawn_fill_void_then_late_fill_charges_fill_only() {
        let (mut algo, primary_id, mut child) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut child);
        fill_spawned_order(&mut algo, &mut child, Quantity::from("0.2"));
        let updated = OrderUpdatedSpec::builder()
            .trader_id(child.trader_id())
            .strategy_id(child.strategy_id())
            .instrument_id(child.instrument_id())
            .client_order_id(child.client_order_id())
            .quantity(Quantity::from("0.3"))
            .maybe_venue_order_id(child.venue_order_id())
            .maybe_account_id(child.account_id())
            .build();
        child = algo
            .core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Updated(updated))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Updated(updated));

        void_last_spawn_fill(&mut algo, &mut child, Quantity::from("0.1"));
        fill_spawned_order(&mut algo, &mut child, Quantity::from("0.1"));

        assert_eq!(child.filled_qty(), Quantity::from("0.2"));
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("0.7")
        );
        assert_eq!(
            algo.core
                .spawn_reduction(child.client_order_id())
                .unwrap()
                .restored_qty,
            Some(Quantity::from("0.1"))
        );
    }

    #[rstest]
    fn test_queued_spawn_fill_void_then_late_fill_before_drain_rededucts_primary() {
        let (mut algo, primary_id, mut child) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut child);
        fill_spawned_order(&mut algo, &mut child, Quantity::from("0.2"));
        algo.subscribe_to_strategy_events(child.strategy_id());
        let algo_id = algo.id();
        let cache = algo.core.cache_rc();
        register_actor(algo);
        let _queued_delivery = QueuedCallbackScope::enter();

        // The cache holds the void and the later fill before either reaches the algorithm
        let voided = OrderEventAny::FillVoided(last_spawn_fill_void(&child, Quantity::from("0.1")));
        let child = cache.borrow_mut().update_order(&voided).unwrap();
        publish_order_event(&voided);
        let filled = OrderEventAny::Filled(spawn_fill(&child, Quantity::from("0.2")));
        let child = cache.borrow_mut().update_order(&filled).unwrap();
        publish_order_event(&filled);
        let primary_qty_before = cache.borrow().order(&primary_id).unwrap().quantity();
        let pending = drain_callbacks(8);

        let algo = get_actor_unchecked::<TestAlgorithm>(&algo_id.inner());
        assert_eq!(child.filled_qty(), Quantity::from("0.3"));
        assert_eq!(primary_qty_before, Quantity::from("0.8"));
        assert_eq!(pending, Ok(false));
        assert_eq!(
            cache.borrow().order(&primary_id).unwrap().quantity(),
            Quantity::from("0.7")
        );
        assert_eq!(
            algo.core
                .spawn_reduction(child.client_order_id())
                .unwrap()
                .restored_qty,
            Some(Quantity::from("0.2"))
        );
        assert!(algo.core.spawn_fill_debt(primary_id).is_none());
    }

    #[rstest]
    fn test_primary_handoff_clears_spawn_accounting_without_child_events() {
        let (mut algo, primary_id, mut child) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut child);
        let primary = algo.cache().order(&primary_id).unwrap();
        let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );

        algo.submit_order(primary.clone(), None, None).unwrap();

        assert!(algo.core.spawn_reduction(child.client_order_id()).is_none());
        assert!(algo.core.spawn_fill_debt(primary_id).is_none());
        assert!(algo.core.primary_was_handed_off(primary_id));

        reset_state(&mut algo);
        assert!(algo.core.primary_was_handed_off(primary_id));
        let error = algo.submit_order(primary, None, None).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!("Order denied: duplicate {primary_id}")
        );
        assert_eq!(messages.get_messages().len(), 1);

        let mut primary = algo.cache().order(&primary_id).unwrap();
        submit_order_in_cache(&mut algo, &mut primary);
        assert!(!algo.core.primary_was_handed_off(primary_id));
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_primary_cancellation_clears_spawn_accounting(#[case] stopped: bool) {
        let (mut algo, primary_id, mut child) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut child);
        let second = spawn_reduced_child(&mut algo, primary_id, Quantity::from("0.8"));
        fill_spawned_order(&mut algo, &mut child, Quantity::from("0.4"));
        let mut primary = algo.cache().order(&primary_id).unwrap();
        if stopped {
            Component::stop(&mut algo).unwrap();
        }

        cancel_spawned_order(&mut algo, &mut primary);

        assert_eq!(primary.status(), OrderStatus::Canceled);
        assert!(algo.core.spawn_reduction(child.client_order_id()).is_none());
        assert!(
            algo.core
                .spawn_reduction(second.client_order_id())
                .is_none()
        );
        assert!(algo.core.spawn_fill_debt(primary_id).is_none());
        assert!(!algo.core.primary_was_handed_off(primary_id));
    }

    #[rstest]
    fn test_converted_quote_spawn_partial_cancel_then_late_fill_charges_restored_budget() {
        let (mut algo, client_order_id, mut spawned_order) =
            setup_accepted_quote_spawn(Quantity::from("100"), Quantity::from("50"));
        convert_spawn_to_base(&mut algo, &mut spawned_order, Quantity::from("5"));
        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("2"));
        cancel_spawned_order(&mut algo, &mut spawned_order);

        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("80"),
        );
        assert_eq!(
            algo.core
                .spawn_reduction(spawned_order.client_order_id())
                .unwrap()
                .restored_qty
                .unwrap(),
            Quantity::from("30"),
        );

        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("1"));

        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("70"),
        );
        assert_eq!(
            algo.core
                .spawn_reduction(spawned_order.client_order_id())
                .unwrap()
                .restored_qty
                .unwrap(),
            Quantity::from("20"),
        );
    }

    #[rstest]
    fn test_unmarked_submitted_primary_cancellation_discards_reduction_and_debt() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        let mut primary = algo.cache().order(&client_order_id).unwrap();
        algo.core
            .add_spawn_fill_debt(client_order_id, Quantity::from("0.1"));

        submit_order_in_cache(&mut algo, &mut primary);
        assert!(algo.core.spawn_fill_debt(client_order_id).is_none());
        cancel_spawned_order(&mut algo, &mut spawned_order);

        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.5"),
        );
        assert!(
            algo.core
                .spawn_reduction(spawned_order.client_order_id())
                .is_none()
        );
        assert!(algo.core.spawn_fill_debt(client_order_id).is_none());
    }

    #[rstest]
    #[case::denied(true)]
    #[case::rejected(false)]
    fn test_spawn_refusal_does_not_restore_submitted_primary(#[case] denied: bool) {
        let (mut algo, client_order_id, spawned_order) = setup_pending_spawn();
        let spawned_id = spawned_order.client_order_id();
        let mut primary = algo.cache().order(&client_order_id).unwrap();
        submit_order_in_cache(&mut algo, &mut primary);

        if denied {
            let event = OrderDeniedSpec::builder()
                .trader_id(spawned_order.trader_id())
                .strategy_id(spawned_order.strategy_id())
                .instrument_id(spawned_order.instrument_id())
                .client_order_id(spawned_id)
                .reason("TEST_DENIAL".into())
                .build();
            algo.handle_order_event(OrderEventAny::Denied(event));
        } else {
            let event = OrderRejectedSpec::builder()
                .trader_id(spawned_order.trader_id())
                .strategy_id(spawned_order.strategy_id())
                .instrument_id(spawned_order.instrument_id())
                .client_order_id(spawned_id)
                .account_id(AccountId::from("BINANCE-001"))
                .reason("TEST_REJECTION".into())
                .build();
            algo.handle_order_event(OrderEventAny::Rejected(event));
        }

        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.5"),
        );
        assert!(algo.core.take_pending_spawn_reduction(spawned_id).is_none());
    }

    #[rstest]
    #[case::stopped(ComponentState::Stopped, &[])]
    #[case::running(ComponentState::Running, &["canceled", "event"])]
    fn test_order_event_bypasses_restore_override_and_preserves_state(
        #[case] state: ComponentState,
        #[case] expected_callbacks: &[&str],
    ) {
        let (algo, primary_id, child) = setup_accepted_spawn();

        let mut algo = LifecycleAlgorithm {
            core: algo.core,
            order_callbacks: Vec::new(),
            restore_override_calls: 0,
        };

        if state == ComponentState::Stopped {
            Component::stop(&mut algo).unwrap();
        }

        let canceled = OrderCanceledSpec::builder()
            .trader_id(child.trader_id())
            .strategy_id(child.strategy_id())
            .instrument_id(child.instrument_id())
            .client_order_id(child.client_order_id())
            .maybe_venue_order_id(child.venue_order_id())
            .maybe_account_id(child.account_id())
            .build();
        algo.core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(canceled))
            .unwrap();

        algo.handle_order_event(OrderEventAny::Canceled(canceled));

        assert_eq!(algo.restore_override_calls, 0);
        assert_eq!(Component::state(&algo), state);
        assert_eq!(algo.order_callbacks, expected_callbacks);
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("1.0"),
        );

        // Direct facade call still invokes the override
        algo.restore_primary_order_quantity(&child, false);
        assert_eq!(algo.restore_override_calls, 1);
    }

    #[rstest]
    fn test_unregistered_algorithm_ignores_order_event() {
        let mut algo = create_test_algorithm();
        let event = OrderCanceledSpec::builder().build();

        algo.handle_order_event(OrderEventAny::Canceled(event));

        assert!(algo.order_callbacks.is_empty());
    }

    #[rstest]
    #[case(false, false, vec!["canceled", "event"])]
    #[case(false, true, vec!["filled", "event"])]
    #[case(true, false, vec![])]
    #[case(true, true, vec![])]
    fn test_spawn_accounting_preserves_callback_state_gate(
        #[case] stopped: bool,
        #[case] late_fill: bool,
        #[case] expected_callbacks: Vec<&str>,
    ) {
        let (mut algo, primary_id, mut child) = setup_accepted_spawn();
        if late_fill {
            cancel_spawned_order(&mut algo, &mut child);
        }

        if stopped {
            Component::stop(&mut algo).unwrap();
        }

        algo.order_callbacks.clear();
        if late_fill {
            fill_spawned_order(&mut algo, &mut child, Quantity::from("0.2"));
        } else {
            cancel_spawned_order(&mut algo, &mut child);
        }

        let primary = algo.cache().order(&primary_id).unwrap();
        assert_eq!(algo.order_callbacks, expected_callbacks);
        assert_eq!(
            primary.quantity(),
            if late_fill {
                Quantity::from("0.8")
            } else {
                Quantity::from("1.0")
            },
        );
        assert_eq!(
            child.filled_qty() + primary.quantity(),
            Quantity::from("1.0")
        );
    }

    #[rstest]
    fn test_multiple_late_partial_fills_net_only_the_restored_quantity() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.2"));
        cancel_spawned_order(&mut algo, &mut spawned_order);

        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.1"));
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.7"),
        );

        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.2"));
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.5"),
        );
        assert_eq!(
            algo.core
                .spawn_reduction(spawned_order.client_order_id())
                .unwrap()
                .restored_qty,
            Some(Quantity::from("0.0")),
        );
    }

    #[rstest]
    fn test_late_spawn_fill_after_restored_quantity_reused_caps_at_primary_quantity() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut spawned_order);
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("1.0"),
        );

        // Reuse most of the restored quantity through a second spawn
        let mut primary = algo.cache().order(&client_order_id).unwrap();
        let second_order = OrderAny::Market(
            algo.spawn_market(
                &mut primary,
                Quantity::from("0.8"),
                TimeInForce::Fok,
                false,
                None,
                true,
            )
            .unwrap(),
        );
        algo.core
            .cache_rc()
            .borrow_mut()
            .add_order(second_order.clone(), None, None, false)
            .unwrap();
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.2"),
        );

        // The late fill exceeds the primary's remaining quantity: the
        // re-deduction caps at zero and the shortfall becomes debt
        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.5"));
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.0"),
        );
        assert_eq!(
            algo.core
                .spawn_reduction(spawned_order.client_order_id())
                .unwrap()
                .restored_qty,
            Some(Quantity::from("0.0")),
        );
        assert_eq!(
            algo.core.spawn_fill_debt(client_order_id),
            Some(Quantity::from("0.3")),
        );

        // The second spawn terminating unfilled discharges the debt before
        // returning quantity: 0.8 restores only 0.5
        let rejected = OrderRejectedSpec::builder()
            .trader_id(second_order.trader_id())
            .strategy_id(second_order.strategy_id())
            .instrument_id(second_order.instrument_id())
            .client_order_id(second_order.client_order_id())
            .account_id(AccountId::from("BINANCE-001"))
            .reason("TEST_REJECTION".into())
            .build();
        algo.handle_order_event(OrderEventAny::Rejected(rejected));

        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("0.5"));
        assert!(algo.core.spawn_fill_debt(client_order_id).is_none());
        assert_eq!(
            spawned_order.filled_qty() + final_primary.quantity(),
            Quantity::from("1.0"),
        );
    }

    #[rstest]
    fn test_late_fill_on_child_that_fully_discharged_debt_recreates_debt() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut spawned_order);

        let mut child_b = spawn_reduced_child(&mut algo, client_order_id, Quantity::from("0.3"));
        let mut child_c = spawn_reduced_child(&mut algo, client_order_id, Quantity::from("0.5"));
        accept_spawned_order(&mut algo, &mut child_b);
        accept_spawned_order(&mut algo, &mut child_c);
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.2"),
        );

        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.5"));
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.0"),
        );
        assert_eq!(
            algo.core.spawn_fill_debt(client_order_id),
            Some(Quantity::from("0.3")),
        );

        // B's cancellation fully discharges the debt; its record keeps the
        // gross released amount for late-fill tracking
        cancel_spawned_order(&mut algo, &mut child_b);
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.0"),
        );
        assert!(algo.core.spawn_fill_debt(client_order_id).is_none());
        assert_eq!(
            algo.core
                .spawn_reduction(child_b.client_order_id())
                .unwrap()
                .restored_qty
                .unwrap(),
            Quantity::from("0.3"),
        );

        // B's late fill reverses the settlement for the filled amount
        fill_spawned_order(&mut algo, &mut child_b, Quantity::from("0.2"));
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.0"),
        );
        assert_eq!(
            algo.core.spawn_fill_debt(client_order_id),
            Some(Quantity::from("0.2")),
        );

        cancel_spawned_order(&mut algo, &mut child_c);
        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("0.3"));
        assert!(algo.core.spawn_fill_debt(client_order_id).is_none());
        assert_eq!(
            spawned_order.filled_qty() + child_b.filled_qty() + final_primary.quantity(),
            Quantity::from("1.0"),
        );
    }

    #[rstest]
    fn test_late_fill_on_child_after_partial_debt_discharge_nets_from_primary() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        cancel_spawned_order(&mut algo, &mut spawned_order);

        let mut child_b = spawn_reduced_child(&mut algo, client_order_id, Quantity::from("0.8"));
        accept_spawned_order(&mut algo, &mut child_b);
        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.5"));
        assert_eq!(
            algo.core.spawn_fill_debt(client_order_id),
            Some(Quantity::from("0.3")),
        );

        // B's cancellation discharges 0.3 of debt and restores the net 0.5;
        // its record keeps the gross 0.8
        cancel_spawned_order(&mut algo, &mut child_b);
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.5"),
        );
        assert!(algo.core.spawn_fill_debt(client_order_id).is_none());
        assert_eq!(
            algo.core
                .spawn_reduction(child_b.client_order_id())
                .unwrap()
                .restored_qty
                .unwrap(),
            Quantity::from("0.8"),
        );

        fill_spawned_order(&mut algo, &mut child_b, Quantity::from("0.3"));
        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("0.2"));
        assert_eq!(
            spawned_order.filled_qty() + child_b.filled_qty() + final_primary.quantity(),
            Quantity::from("1.0"),
        );
    }

    #[rstest]
    fn test_emulated_spawn_refusal_restores_initialized_primary() {
        let (mut algo, client_order_id, _spawned_order) = setup_pending_spawn();
        let mut primary = algo.cache().order(&client_order_id).unwrap();
        let spawned = algo
            .spawn_limit(
                &mut primary,
                Quantity::from("0.3"),
                Price::from("50000.0"),
                TimeInForce::Gtc,
                None,
                false,
                false,
                None,
                Some(TriggerType::BidAsk),
                None,
                true,
            )
            .unwrap();
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.2"),
        );

        let child_id = spawned.client_order_id();
        let error = algo
            .submit_order(OrderAny::Limit(spawned), None, None)
            .unwrap_err();

        assert_eq!(
            error
                .downcast_ref::<EmulatedOrderSubmissionError>()
                .unwrap()
                .client_order_id,
            child_id,
        );
        assert_eq!(primary.quantity(), Quantity::from("0.2"));
        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("0.5"),
        );
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_spawned_order_accepted_then_expired_restores_reduction(#[case] stopped: bool) {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        if stopped {
            Component::stop(&mut algo).unwrap();
        }

        expire_spawned_order(&mut algo, &mut spawned_order);

        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("1.0"));
    }

    #[rstest]
    fn test_partially_filled_spawned_order_canceled_restores_leaves_quantity() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.2"));

        cancel_spawned_order(&mut algo, &mut spawned_order);

        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("0.8"));
    }

    #[rstest]
    fn test_partially_filled_spawned_order_expired_restores_leaves_quantity() {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.2"));

        expire_spawned_order(&mut algo, &mut spawned_order);

        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("0.8"));
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_fully_filled_spawned_order_consumes_reduction_without_restoration(
        #[case] stopped: bool,
    ) {
        let (mut algo, client_order_id, mut spawned_order) = setup_accepted_spawn();
        let spawned_id = spawned_order.client_order_id();

        if stopped {
            Component::stop(&mut algo).unwrap();
        }

        fill_spawned_order(&mut algo, &mut spawned_order, Quantity::from("0.5"));

        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("0.5"));
        assert!(algo.core.take_pending_spawn_reduction(spawned_id).is_none());
    }

    #[rstest]
    #[case::denied(true)]
    #[case::rejected(false)]
    fn test_spawned_order_refusal_then_terminal_event_restores_only_once(
        #[case] denied: bool,
        #[values(false, true)] stopped: bool,
    ) {
        // A canceled event after a denial/rejection is not an applicable state
        // transition and the engine drops such races before publication; the
        // second event is dispatched directly to exercise the handler's own
        // idempotence (the accounted unfilled quantity is unchanged).
        let (mut algo, client_order_id, spawned_order) = setup_pending_spawn();
        if stopped {
            Component::stop(&mut algo).unwrap();
        }

        if denied {
            let event = OrderDeniedSpec::builder()
                .trader_id(spawned_order.trader_id())
                .strategy_id(spawned_order.strategy_id())
                .instrument_id(spawned_order.instrument_id())
                .client_order_id(spawned_order.client_order_id())
                .reason("TEST_DENIAL".into())
                .build();
            algo.core
                .cache_rc()
                .borrow_mut()
                .update_order(&OrderEventAny::Denied(event))
                .unwrap();
            algo.handle_order_event(OrderEventAny::Denied(event));
        } else {
            let event = OrderRejectedSpec::builder()
                .trader_id(spawned_order.trader_id())
                .strategy_id(spawned_order.strategy_id())
                .instrument_id(spawned_order.instrument_id())
                .client_order_id(spawned_order.client_order_id())
                .account_id(AccountId::from("BINANCE-001"))
                .reason("TEST_REJECTION".into())
                .build();
            algo.core
                .cache_rc()
                .borrow_mut()
                .update_order(&OrderEventAny::Rejected(event))
                .unwrap();
            algo.handle_order_event(OrderEventAny::Rejected(event));
        }

        assert_eq!(
            algo.cache().order(&client_order_id).unwrap().quantity(),
            Quantity::from("1.0"),
        );

        let canceled = OrderCanceledSpec::builder()
            .trader_id(spawned_order.trader_id())
            .strategy_id(spawned_order.strategy_id())
            .instrument_id(spawned_order.instrument_id())
            .client_order_id(spawned_order.client_order_id())
            .build();
        algo.handle_order_event(OrderEventAny::Canceled(canceled));

        let final_primary = algo.cache().order(&client_order_id).unwrap();
        assert_eq!(final_primary.quantity(), Quantity::from("1.0"));
    }

    #[rstest]
    #[should_panic(expected = "exceeds primary leaves_qty")]
    fn test_spawn_quantity_exceeds_leaves_qty_panics() {
        let mut algo = create_test_algorithm();
        register_algorithm(&mut algo);

        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let exec_algorithm_id = algo.id();
        let client_order_id = ClientOrderId::from("O-001");

        let mut primary = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Quantity::from("1.0"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            false,
            None,
            None,
            None,
            None,
            Some(exec_algorithm_id),
            None,
            Some(client_order_id),
            None,
        ));

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(primary.clone(), None, None, false).unwrap();
        }

        let _ = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.8"),
                TimeInForce::Fok,
                false,
                None,
                true,
            )
            .unwrap();

        assert_eq!(primary.quantity(), Quantity::from("0.2"));
        assert_eq!(primary.leaves_qty(), Quantity::from("0.2"));

        // Should panic - spawning 0.5 when only 0.2 leaves_qty remains
        let _ = algo
            .spawn_market(
                &mut primary,
                Quantity::from("0.5"),
                TimeInForce::Fok,
                false,
                None,
                true,
            )
            .unwrap();
    }

    #[rstest]
    fn test_dispatch_order_event_calls_specific_then_aggregate_for_every_variant() {
        #[derive(Default)]
        struct CoreFreeAlgoOrderRecorder {
            calls: Vec<(&'static str, OrderEventAny)>,
        }

        impl DataActor for CoreFreeAlgoOrderRecorder {}

        impl ExecutionAlgorithm for CoreFreeAlgoOrderRecorder {
            fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
                Ok(())
            }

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

            fn on_algo_order_canceled(&mut self, event: OrderCanceled) {
                self.calls
                    .push(("on_algo_order_canceled", OrderEventAny::Canceled(event)));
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

            fn on_algo_order_filled(&mut self, event: OrderFilled) {
                self.calls
                    .push(("on_algo_order_filled", OrderEventAny::Filled(event)));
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
        let strategy_id = StrategyId::from("STRAT-001");
        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let account_id = AccountId::from("ACC-001");
        let client_order_id = ClientOrderId::from("O-ALGO-DISPATCH-001");
        let base_order = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(client_order_id)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("100.00"))
            .build();

        let cases: Vec<(&'static str, OrderEventAny)> = vec![
            (
                "on_order_initialized",
                OrderEventAny::Initialized(base_order.init_event().clone()),
            ),
            (
                "on_order_denied",
                OrderEventAny::Denied(
                    OrderDeniedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .reason("DENIED".into())
                        .build(),
                ),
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
                OrderEventAny::Submitted(
                    OrderSubmittedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                ),
            ),
            (
                "on_order_rejected",
                OrderEventAny::Rejected(
                    OrderRejectedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .reason("REJECTED".into())
                        .build(),
                ),
            ),
            (
                "on_order_accepted",
                OrderEventAny::Accepted(
                    OrderAcceptedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .venue_order_id(VenueOrderId::from("V-1"))
                        .build(),
                ),
            ),
            (
                "on_algo_order_canceled",
                OrderEventAny::Canceled(
                    OrderCanceledSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                ),
            ),
            (
                "on_order_expired",
                OrderEventAny::Expired(
                    OrderExpiredSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .account_id(account_id)
                        .build(),
                ),
            ),
            (
                "on_order_triggered",
                OrderEventAny::Triggered(OrderTriggered::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    UUID4::new(),
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                    false,
                    None,
                    Some(account_id),
                    None,
                )),
            ),
            (
                "on_order_pending_update",
                OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Some(account_id),
                    UUID4::new(),
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                    false,
                    None,
                    None,
                    None,
                )),
            ),
            (
                "on_order_pending_cancel",
                OrderEventAny::PendingCancel(OrderPendingCancel::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Some(account_id),
                    UUID4::new(),
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                    false,
                    None,
                    None,
                )),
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
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                    None,
                    Some(account_id),
                    None,
                )),
            ),
            (
                "on_order_modify_rejected",
                OrderEventAny::ModifyRejected(OrderModifyRejected::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Ustr::from("MOD_REJECTED"),
                    UUID4::new(),
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                    false,
                    None,
                    Some(account_id),
                    None,
                )),
            ),
            (
                "on_order_cancel_denied",
                OrderEventAny::CancelDenied(OrderCancelDenied::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Ustr::from("CXL_DENIED"),
                    UUID4::new(),
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                    None,
                    Some(account_id),
                    None,
                )),
            ),
            (
                "on_order_cancel_rejected",
                OrderEventAny::CancelRejected(OrderCancelRejected::new(
                    trader_id,
                    strategy_id,
                    instrument_id,
                    client_order_id,
                    Ustr::from("CXL_REJECTED"),
                    UUID4::new(),
                    UnixNanos::from(1),
                    UnixNanos::from(2),
                    false,
                    None,
                    Some(account_id),
                    None,
                )),
            ),
            (
                "on_order_updated",
                OrderEventAny::Updated(
                    OrderUpdatedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .quantity(Quantity::from("2.0"))
                        .build(),
                ),
            ),
            (
                "on_algo_order_filled",
                OrderEventAny::Filled(
                    OrderFilledSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .venue_order_id(VenueOrderId::from("V-1"))
                        .account_id(account_id)
                        .trade_id(TradeId::from("T-1"))
                        .last_qty(Quantity::from("1.0"))
                        .last_px(Price::from("100.00"))
                        .currency(Currency::from("USDT"))
                        .liquidity_side(LiquiditySide::Taker)
                        .build(),
                ),
            ),
            (
                "on_order_fill_voided",
                OrderEventAny::FillVoided(
                    OrderFillVoidedSpec::builder()
                        .trader_id(trader_id)
                        .strategy_id(strategy_id)
                        .instrument_id(instrument_id)
                        .client_order_id(client_order_id)
                        .venue_order_id(VenueOrderId::from("V-1"))
                        .account_id(account_id)
                        .is_reopened(false)
                        .build(),
                ),
            ),
        ];

        assert_eq!(cases.len(), 19);

        let mut algo = CoreFreeAlgoOrderRecorder::default();
        for (expected_hook, event) in cases {
            algo.calls.clear();
            dispatch_order_event(&mut algo, event.clone());
            assert_eq!(algo.calls.len(), 2);
            assert_eq!(algo.calls[0], (expected_hook, event.clone()));
            assert_eq!(algo.calls[1], ("on_order_event", event));
        }
    }

    #[rstest]
    fn test_dispatch_position_event_calls_specific_then_aggregate_and_delivers_adjusted() {
        #[derive(Default)]
        struct CoreFreeAlgoPositionRecorder {
            calls: Vec<(&'static str, PositionEvent)>,
        }

        impl DataActor for CoreFreeAlgoPositionRecorder {}

        impl ExecutionAlgorithm for CoreFreeAlgoPositionRecorder {
            fn on_order(&mut self, _order: OrderAny) -> anyhow::Result<()> {
                Ok(())
            }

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

        let trader_id = TraderId::from("TRADER-001");
        let strategy_id = StrategyId::from("STRAT-001");
        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let position_id = PositionId::from("P-ALGO-001");
        let account_id = AccountId::from("ACC-001");
        let currency = Currency::from("USD");

        let opened = PositionEvent::PositionOpened(PositionOpened {
            trader_id,
            strategy_id,
            instrument_id,
            position_id,
            account_id,
            opening_order_id: ClientOrderId::from("O-1"),
            entry: OrderSide::Buy,
            side: PositionSide::Long,
            signed_qty: 1.into(),
            quantity: Quantity::from("1.0"),
            last_qty: Quantity::from("1.0"),
            last_px: Price::from("100.00"),
            currency,
            avg_px_open: 100.into(),
            realized_pnl: None,
            event_id: UUID4::new(),
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
        });

        let changed = PositionEvent::PositionChanged(PositionChanged {
            trader_id,
            strategy_id,
            instrument_id,
            position_id,
            account_id,
            opening_order_id: ClientOrderId::from("O-1"),
            entry: OrderSide::Buy,
            side: PositionSide::Long,
            signed_qty: 2.into(),
            quantity: Quantity::from("2.0"),
            peak_quantity: Quantity::from("2.0"),
            last_qty: Quantity::from("1.0"),
            last_px: Price::from("101.00"),
            currency,
            avg_px_open: 100.into(),
            avg_px_close: None,
            realized_return: 0.0,
            realized_pnl: None,
            unrealized_pnl: Money::zero(currency),
            event_id: UUID4::new(),
            ts_opened: UnixNanos::from(1),
            ts_event: UnixNanos::from(2),
            ts_init: UnixNanos::from(2),
        });

        let closed = PositionEvent::PositionClosed(PositionClosed {
            trader_id,
            strategy_id,
            instrument_id,
            position_id,
            account_id,
            opening_order_id: ClientOrderId::from("O-1"),
            closing_order_id: Some(ClientOrderId::from("O-2")),
            entry: OrderSide::Buy,
            side: PositionSide::Flat,
            signed_qty: 0.into(),
            quantity: Quantity::zero(1),
            peak_quantity: Quantity::from("2.0"),
            last_qty: Quantity::from("2.0"),
            last_px: Price::from("102.00"),
            currency,
            avg_px_open: 100.into(),
            avg_px_close: None,
            realized_return: 0.0,
            realized_pnl: None,
            unrealized_pnl: Money::zero(currency),
            duration: DurationNanos::default(),
            event_id: UUID4::new(),
            ts_opened: UnixNanos::from(1),
            ts_closed: Some(UnixNanos::from(3)),
            ts_event: UnixNanos::from(3),
            ts_init: UnixNanos::from(3),
        });

        let adjusted = PositionEvent::PositionAdjusted(PositionAdjusted {
            trader_id,
            strategy_id,
            instrument_id,
            position_id,
            account_id,
            adjustment_type: PositionAdjustmentType::Funding,
            quantity_change: None,
            pnl_change: None,
            reason: None,
            event_id: UUID4::new(),
            ts_event: UnixNanos::from(4),
            ts_init: UnixNanos::from(4),
        });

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

        let mut algo = CoreFreeAlgoPositionRecorder::default();
        for (expected_hook, event) in [
            ("on_position_opened", opened),
            ("on_position_changed", changed),
            ("on_position_closed", closed),
        ] {
            algo.calls.clear();
            dispatch_position_event(&mut algo, event.clone());
            assert_eq!(algo.calls.len(), 2);
            assert_position_call(&algo.calls[0], expected_hook, &event);
            assert_position_call(&algo.calls[1], "on_position_event", &event);
        }

        algo.calls.clear();
        dispatch_position_event(&mut algo, adjusted.clone());
        assert_eq!(algo.calls.len(), 1);
        assert_position_call(&algo.calls[0], "on_position_event", &adjusted);
    }

    #[rstest]
    fn test_internal_algorithm_operations_bypass_facade_overrides_while_direct_calls_use_them() {
        #[derive(Debug)]
        struct OverridingAlgorithm {
            core: ExecutionAlgorithmCore,
            received_orders: Vec<ClientOrderId>,
            override_calls: Vec<&'static str>,
        }

        impl DataActor for OverridingAlgorithm {}

        nautilus_execution_algorithm!(OverridingAlgorithm, {
            fn on_order(&mut self, order: OrderAny) -> anyhow::Result<()> {
                self.received_orders.push(order.client_order_id());
                Ok(())
            }

            fn id(&self) -> ExecAlgorithmId {
                ExecAlgorithmId::from("WRONG-OVERRIDE-ID")
            }

            fn submit_params(&self, _primary_id: &ClientOrderId) -> Option<Params> {
                Some(Params::new(
                    [("override".to_string(), serde_json::json!(true))].into(),
                ))
            }

            fn reduce_primary_order(&mut self, _primary: &mut OrderAny, _spawn_qty: Quantity) {
                self.override_calls.push("reduce_primary_order");
            }

            fn restore_primary_order_quantity(
                &mut self,
                _order: &OrderAny,
                _refused_before_submission: bool,
            ) {
                self.override_calls.push("restore_primary_order_quantity");
            }

            fn rededuct_late_spawn_fill(&mut self, _order: &OrderAny) {
                self.override_calls.push("rededuct_late_spawn_fill");
            }

            fn subscribe_to_strategy_events(&mut self, _strategy_id: StrategyId) {
                self.override_calls.push("subscribe_to_strategy_events");
            }

            fn unsubscribe_all_strategy_events(&mut self) {
                self.override_calls.push("unsubscribe_all_strategy_events");
            }

            fn generate_order_canceled(
                &mut self,
                order: &OrderAny,
                causation_id: Option<UUID4>,
            ) -> OrderCanceled {
                self.override_calls.push("generate_order_canceled");
                generate_order_canceled_native(&mut self.core, order, causation_id)
            }

            fn generate_order_pending_update(
                &mut self,
                order: &OrderAny,
                command_id: UUID4,
                quantity: Option<Quantity>,
            ) -> OrderPendingUpdate {
                self.override_calls.push("generate_order_pending_update");
                generate_order_pending_update_native(&mut self.core, order, command_id, quantity)
            }

            fn generate_order_pending_cancel(
                &mut self,
                order: &OrderAny,
                command_id: UUID4,
            ) -> OrderPendingCancel {
                self.override_calls.push("generate_order_pending_cancel");
                generate_order_pending_cancel_native(&mut self.core, order, command_id)
            }
        });

        let unique_id = format!("OVR-ALGO-{}", UUID4::new());
        let canonical_id = ExecAlgorithmId::new(&unique_id);

        let mut algo = OverridingAlgorithm {
            core: ExecutionAlgorithmCore::new(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(canonical_id),
                ..Default::default()
            }),
            received_orders: Vec::new(),
            override_calls: Vec::new(),
        };

        let trader_id = TraderId::from("TRADER-001");
        let strategy_id = StrategyId::from("S-OVR-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        algo.core.register(trader_id, clock, cache.clone()).unwrap();
        algo.transition_state(ComponentTrigger::Initialize).unwrap();
        algo.transition_state(ComponentTrigger::Start).unwrap();
        algo.transition_state(ComponentTrigger::StartCompleted)
            .unwrap();

        let (risk_handler, risk_msgs): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("RiskEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            risk_handler,
        );
        let (exec_handler, exec_msgs): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
            get_typed_into_message_saving_handler(Some(Ustr::from("ExecEngine.queue_execute")));
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_queue_execute(),
            exec_handler,
        );

        let primary_id = ClientOrderId::from("O-PRIMARY-OVR");
        let mut primary = OrderTestBuilder::new(OrderType::Limit)
            .trader_id(trader_id)
            .strategy_id(strategy_id)
            .instrument_id(InstrumentId::from("ETHUSDT.BINANCE"))
            .client_order_id(primary_id)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("2000.00"))
            .exec_algorithm_id(canonical_id)
            .exec_spawn_id(primary_id)
            .build();
        cache
            .borrow_mut()
            .add_order(primary.clone(), None, None, false)
            .unwrap();

        let params = Params::new([("slice".to_string(), serde_json::json!(2))].into());

        let submit = SubmitOrder::new(
            trader_id,
            None,
            strategy_id,
            primary.instrument_id(),
            primary_id,
            OrderInitialized::from(&primary),
            Some(canonical_id),
            None,
            Some(params.clone()),
            UUID4::new(),
            UnixNanos::from(1),
            None,
            None,
        );

        algo.execute(TradingCommand::SubmitOrder(submit)).unwrap();
        assert_eq!(algo.received_orders, vec![primary_id]);
        assert!(algo.core.is_strategy_subscribed(&strategy_id));
        assert_eq!(algo.core.submit_params(&primary_id), Some(params.clone()));

        // Spawning with reduce_primary bypasses reduce_primary_order override
        let emulated = algo
            .spawn_limit(
                &mut primary,
                Quantity::from("2.0"),
                Price::from("1999.00"),
                TimeInForce::Gtc,
                None,
                false,
                false,
                None,
                Some(TriggerType::Default),
                None,
                true,
            )
            .unwrap();
        assert_eq!(primary.quantity(), Quantity::from("8.0"));

        // Emulation refusal restores primary via canonical path
        assert!(
            algo.submit_order(OrderAny::Limit(emulated), None, None)
                .is_err()
        );
        primary = cache.borrow().order_owned(&primary_id).unwrap();
        assert_eq!(primary.quantity(), Quantity::from("10.0"));

        // Spawn a real market order, accept, cancel, then late-fill to exercise event maintenance
        let child = algo
            .spawn_market(
                &mut primary,
                Quantity::from("4.0"),
                TimeInForce::Ioc,
                false,
                None,
                true,
            )
            .unwrap();
        let mut child = OrderAny::Market(child);
        algo.submit_order(child.clone(), None, None).unwrap();

        match risk_msgs.get_messages().last() {
            Some(TradingCommand::SubmitOrder(cmd)) => {
                assert_eq!(cmd.params, Some(params));
            }
            other => panic!("expected SubmitOrder command, found {other:?}"),
        }

        let submitted = OrderSubmitted::new(
            child.trader_id(),
            child.strategy_id(),
            child.instrument_id(),
            child.client_order_id(),
            AccountId::from("BINANCE-001"),
            UUID4::new(),
            UnixNanos::from(2),
            UnixNanos::from(2),
            None,
        );

        child = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Submitted(submitted))
            .unwrap();

        let accepted = OrderAccepted::new(
            child.trader_id(),
            child.strategy_id(),
            child.instrument_id(),
            child.client_order_id(),
            VenueOrderId::from("V-OVR-1"),
            AccountId::from("BINANCE-001"),
            UUID4::new(),
            UnixNanos::from(3),
            UnixNanos::from(3),
            false,
            None,
        );

        child = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();

        // modify_order and cancel_order bypass generate_order_pending_* overrides
        algo.modify_order(&mut child, Some(Quantity::from("3.0")), None, None, None)
            .unwrap();
        assert_eq!(child.status(), OrderStatus::PendingUpdate);

        let modify_cmd_id = match risk_msgs.get_messages().last() {
            Some(TradingCommand::ModifyOrder(cmd)) => cmd.command_id,
            other => panic!("expected ModifyOrder command, found {other:?}"),
        };

        let OrderEventAny::PendingUpdate(pending_update) = child.last_event() else {
            panic!(
                "expected PendingUpdate event, found {:?}",
                child.last_event()
            );
        };

        assert_eq!(pending_update.causation_id, Some(modify_cmd_id));

        let updated = OrderUpdatedSpec::builder()
            .trader_id(child.trader_id())
            .strategy_id(child.strategy_id())
            .instrument_id(child.instrument_id())
            .client_order_id(child.client_order_id())
            .maybe_venue_order_id(child.venue_order_id())
            .maybe_account_id(child.account_id())
            .quantity(Quantity::from("3.0"))
            .build();
        child = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Updated(updated))
            .unwrap();
        algo.cancel_order(&mut child, None).unwrap();
        assert_eq!(child.status(), OrderStatus::PendingCancel);

        let cancel_cmd_id = match exec_msgs.get_messages().last() {
            Some(TradingCommand::CancelOrder(cmd)) => cmd.command_id,
            other => panic!("expected CancelOrder command, found {other:?}"),
        };

        let OrderEventAny::PendingCancel(pending_cancel) = child.last_event() else {
            panic!(
                "expected PendingCancel event, found {:?}",
                child.last_event()
            );
        };

        assert_eq!(pending_cancel.causation_id, Some(cancel_cmd_id));

        let canceled = OrderCanceledSpec::builder()
            .trader_id(child.trader_id())
            .strategy_id(child.strategy_id())
            .instrument_id(child.instrument_id())
            .client_order_id(child.client_order_id())
            .maybe_venue_order_id(child.venue_order_id())
            .maybe_account_id(child.account_id())
            .build();
        child = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(canceled))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Canceled(canceled));
        assert_eq!(
            cache.borrow().order(&primary_id).unwrap().quantity(),
            Quantity::from("9.0"),
        );

        let late_fill = spawn_fill(&child, Quantity::from("1.0"));
        child = cache
            .borrow_mut()
            .update_order(&OrderEventAny::Filled(late_fill.clone()))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Filled(late_fill));
        assert_eq!(
            cache.borrow().order(&primary_id).unwrap().quantity(),
            Quantity::from("8.0"),
        );

        // FillVoided restores via canonical restore_spawn_fill_void path
        let voided = last_spawn_fill_void(&child, Quantity::from("1.0"));
        child = cache
            .borrow_mut()
            .update_order(&OrderEventAny::FillVoided(voided.clone()))
            .unwrap();
        algo.handle_order_event(OrderEventAny::FillVoided(voided));
        assert_eq!(
            cache.borrow().order(&primary_id).unwrap().quantity(),
            Quantity::from("9.0"),
        );

        // spawn_market_to_limit with reduce_primary also bypasses reduce_primary_order override
        primary = cache.borrow().order_owned(&primary_id).unwrap();
        let _mtl = algo
            .spawn_market_to_limit(
                &mut primary,
                Quantity::from("1.0"),
                TimeInForce::Gtc,
                None,
                false,
                None,
                None,
                None,
                true,
            )
            .unwrap();
        assert_eq!(primary.quantity(), Quantity::from("8.0"));

        // handle_cancel_order on active-local primary bypasses generate_order_canceled override
        let cancel_cmd = CancelOrder::new(
            trader_id,
            None,
            strategy_id,
            primary.instrument_id(),
            primary_id,
            None,
            UUID4::new(),
            UnixNanos::from(5),
            None,
            None,
            None,
        );

        algo.handle_cancel_order(cancel_cmd).unwrap();
        assert_eq!(
            cache.borrow().order(&primary_id).unwrap().status(),
            OrderStatus::Canceled
        );

        // reset_state bypasses unsubscribe_all_strategy_events override
        reset_state(&mut algo);
        assert!(!algo.core.is_strategy_subscribed(&strategy_id));
        assert!(
            algo.override_calls.is_empty(),
            "internal paths unexpectedly called facade overrides: {:?}",
            algo.override_calls,
        );

        // Direct calls invoke every override
        assert_eq!(algo.id(), ExecAlgorithmId::from("WRONG-OVERRIDE-ID"));
        assert_eq!(
            algo.submit_params(&primary_id),
            Some(Params::new(
                [("override".to_string(), serde_json::json!(true))].into(),
            )),
        );
        algo.reduce_primary_order(&mut primary, Quantity::from("1.0"));
        algo.restore_primary_order_quantity(&child, false);
        algo.rededuct_late_spawn_fill(&child);
        algo.subscribe_to_strategy_events(strategy_id);
        algo.unsubscribe_all_strategy_events();
        let _ = algo.generate_order_canceled(&child, None);
        let _ = algo.generate_order_pending_update(&child, UUID4::new(), None);
        let _ = algo.generate_order_pending_cancel(&child, UUID4::new());
        assert_eq!(
            algo.override_calls,
            vec![
                "reduce_primary_order",
                "restore_primary_order_quantity",
                "rededuct_late_spawn_fill",
                "subscribe_to_strategy_events",
                "unsubscribe_all_strategy_events",
                "generate_order_canceled",
                "generate_order_pending_update",
                "generate_order_pending_cancel",
            ]
        );
    }
}
