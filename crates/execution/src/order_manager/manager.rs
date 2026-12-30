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
    cell::RefCell,
    fmt::{Debug, Display},
    rc::Rc,
};

use ahash::AHashMap;
use nautilus_common::{cache::Cache, clock::Clock, messages::execution::SubmitOrder};
use nautilus_core::UUID4;
use nautilus_model::{
    enums::{ContingencyType, OmsType, OrderStatus},
    events::{
        OrderCanceled, OrderEvent, OrderEventAny, OrderExpired, OrderFilled, OrderRejected,
        OrderUpdated,
    },
    identifiers::{ClientId, ClientOrderId, PositionId},
    instruments::Instrument,
    orders::{Order, OrderAny},
    position::Position,
    types::Quantity,
};
use ustr::Ustr;

use super::OrderManagerAction;
use crate::reconciliation::SNAPSHOT_COVERING_FILL_ID;

/// Manages the lifecycle and state of orders with contingency handling.
///
/// The order manager is responsible for managing local order state, handling
/// contingent orders (OTO, OCO, OUO), and coordinating with emulation and
/// execution systems. It tracks order commands and manages complex order
/// relationships for advanced order types.
pub struct OrderManager {
    clock: Rc<RefCell<dyn Clock>>,
    cache: Rc<RefCell<Cache>>,
    active_local: bool,
    submit_order_commands: AHashMap<ClientOrderId, SubmitOrder>,
    oto_target_quantities: AHashMap<ClientOrderId, Quantity>,
    ouo_resizes: AHashMap<ClientOrderId, OuoResize>,
}

impl Debug for OrderManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(OrderManager))
            .field("pending_commands", &self.submit_order_commands.len())
            .finish()
    }
}

impl OrderManager {
    /// Creates a new [`OrderManager`] instance.
    pub fn new(
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
        active_local: bool,
    ) -> Self {
        Self {
            clock,
            cache,
            active_local,
            submit_order_commands: AHashMap::new(),
            oto_target_quantities: AHashMap::new(),
            ouo_resizes: AHashMap::new(),
        }
    }

    #[must_use]
    /// Returns a copy of all cached submit order commands.
    pub fn get_submit_order_commands(&self) -> AHashMap<ClientOrderId, SubmitOrder> {
        self.submit_order_commands.clone()
    }

    /// Caches a submit order command for later processing.
    pub fn cache_submit_order_command(&mut self, command: SubmitOrder) {
        self.submit_order_commands
            .insert(command.client_order_id, command);
    }

    /// Removes and returns a cached submit order command.
    pub fn pop_submit_order_command(
        &mut self,
        client_order_id: ClientOrderId,
    ) -> Option<SubmitOrder> {
        self.submit_order_commands.remove(&client_order_id)
    }

    /// Resets the order manager by clearing all stateful values.
    pub fn reset(&mut self) {
        self.submit_order_commands.clear();
        self.oto_target_quantities.clear();
        self.ouo_resizes.clear();
    }

    /// Cancels an order if it's not already pending cancellation or closed.
    pub fn cancel_order(&mut self, order: &OrderAny) -> Vec<OrderManagerAction> {
        let client_order_id = order.client_order_id();
        let cache = self.cache.borrow();

        if cache.is_order_pending_cancel_local(&client_order_id) {
            return Vec::new();
        }

        if order.is_closed() || cache.is_order_closed(&client_order_id) {
            log::warn!("Cannot cancel order: already closed");
            return Vec::new();
        }

        drop(cache);
        self.submit_order_commands.remove(&client_order_id);

        vec![OrderManagerAction::CancelLocal(order.clone())]
    }

    /// Modifies the quantity of an existing order.
    pub fn modify_order_quantity(
        &mut self,
        order: &OrderAny,
        new_quantity: Quantity,
    ) -> Vec<OrderManagerAction> {
        vec![OrderManagerAction::ModifyLocalQuantity {
            order: order.clone(),
            quantity: new_quantity,
        }]
    }

    /// Caches a submit command and returns initialization and routing actions.
    ///
    /// # Errors
    ///
    /// Returns an error if creating a new submit order fails.
    pub fn create_new_submit_order(
        &mut self,
        order: &OrderAny,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
        correlation_id: Option<UUID4>,
        causation_id: Option<UUID4>,
    ) -> anyhow::Result<Vec<OrderManagerAction>> {
        let mut actions = Vec::new();
        let order_exists = self.cache.borrow().order_exists(&order.client_order_id());

        self.cache
            .borrow_mut()
            .add_order(order.clone(), position_id, client_id, true)?;
        if !order_exists {
            let event = OrderEventAny::Initialized(order.init_event().clone());
            actions.push(OrderManagerAction::PublishInitialized(event));
        }

        let submit = SubmitOrder::new(
            order.trader_id(),
            client_id,
            order.strategy_id(),
            order.instrument_id(),
            order.client_order_id(),
            order.init_event().clone(),
            order.exec_algorithm_id(),
            position_id,
            None, // params
            UUID4::new(),
            self.clock.borrow().timestamp_ns(),
            correlation_id,
            causation_id,
        );

        self.cache_submit_order_command(submit.clone());

        if order.emulation_trigger().is_some() {
            actions.push(OrderManagerAction::SubmitToEmulator(submit));
        } else {
            match order.exec_algorithm_id() {
                Some(exec_algorithm_id) => {
                    actions.push(OrderManagerAction::SubmitToAlgorithm {
                        command: submit,
                        exec_algorithm_id,
                    });
                }
                None => actions.push(OrderManagerAction::SubmitToRisk(submit)),
            }
        }

        Ok(actions)
    }

    #[must_use]
    /// Returns true if the order manager should manage the given order.
    pub fn should_manage_order(&self, order: &OrderAny) -> bool {
        self.active_local == order.is_active_local()
    }

    /// Handles an order event by routing it to the appropriate handler method.
    ///
    /// Note: Only handles specific terminal/actionable events. Other events
    /// like `OrderSubmitted`, `OrderAccepted`, etc. are no-ops for the order manager.
    pub fn handle_event(&mut self, event: &OrderEventAny) -> Vec<OrderManagerAction> {
        match event {
            OrderEventAny::Denied(event) => {
                self.submit_order_commands.remove(&event.client_order_id);
                self.oto_target_quantities.remove(&event.client_order_id);
                self.ouo_resizes.remove(&event.client_order_id);
                let order = self.cache.borrow().order_owned(&event.client_order_id);

                match order {
                    Some(order)
                        if order.previous_status() == Some(OrderStatus::Released)
                            && order.contingency_type().is_some() =>
                    {
                        self.handle_contingencies(&order)
                    }
                    _ => Vec::new(),
                }
            }
            OrderEventAny::Rejected(event) => self.handle_order_rejected(*event),
            OrderEventAny::Canceled(event) => self.handle_order_canceled(*event),
            OrderEventAny::Expired(event) => self.handle_order_expired(*event),
            OrderEventAny::Updated(event) => self.handle_order_updated(*event),
            OrderEventAny::ModifyDenied(_) | OrderEventAny::ModifyRejected(_) => {
                self.handle_modify_refused(event)
            }
            OrderEventAny::CancelDenied(_) | OrderEventAny::CancelRejected(_) => {
                self.handle_cancel_refused(event.client_order_id())
            }
            OrderEventAny::Filled(event) => self.handle_order_filled(event),
            _ => Vec::new(),
        }
    }

    fn handle_modify_refused(&mut self, event: &OrderEventAny) -> Vec<OrderManagerAction> {
        let id = event.client_order_id();
        let order = self.cache.borrow().order_owned(&id);
        if order
            .as_ref()
            .is_some_and(Order::has_pending_update_command)
        {
            return Vec::new();
        }

        self.oto_target_quantities.remove(&id);

        let Some(order) = order else {
            self.ouo_resizes.remove(&id);
            return Vec::new();
        };

        if order.is_closed() {
            self.ouo_resizes.remove(&id);

            return if order.contingency_type().is_some()
                && Self::is_closed_by_refusal(&order, event)
            {
                self.handle_contingencies(&order)
            } else {
                Vec::new()
            };
        }

        let filled_during_increase = self.ouo_resizes.get(&id).is_some_and(|resize| {
            resize.requested > order.quantity() && order.filled_qty() > resize.filled_at_request
        });

        if let Some(actions) = self.handle_ouo_resize_response(&order, None) {
            actions
        } else if filled_during_increase && order.contingency_type() == Some(ContingencyType::Ouo) {
            self.handle_contingencies_resize(&order, true)
        } else {
            Vec::new()
        }
    }

    fn is_closed_by_refusal(order: &OrderAny, refusal: &OrderEventAny) -> bool {
        if !matches!(order.status(), OrderStatus::Filled | OrderStatus::Voided) {
            return false;
        }

        let refusal_id = match refusal {
            OrderEventAny::ModifyDenied(event) => event.event_id,
            OrderEventAny::ModifyRejected(event) => event.event_id,
            _ => return false,
        };

        let events = order.events_ref();

        let Some(position) = events.iter().position(|event| match event {
            OrderEventAny::ModifyDenied(event) => event.event_id == refusal_id,
            OrderEventAny::ModifyRejected(event) => event.event_id == refusal_id,
            _ => false,
        }) else {
            return false;
        };

        let start = events[..position]
            .iter()
            .rposition(|event| matches!(event, OrderEventAny::Initialized(_)))
            .unwrap_or(0);
        let prior_events = events[start..position].to_vec();

        let Ok(mut prior) = OrderAny::from_events(prior_events) else {
            return false;
        };

        !prior.is_closed() && prior.apply(refusal.clone()).is_ok() && prior.is_closed()
    }

    fn handle_cancel_refused(&mut self, id: ClientOrderId) -> Vec<OrderManagerAction> {
        if !self.ouo_resizes.contains_key(&id) {
            return Vec::new();
        }

        let order = self.cache.borrow().order_owned(&id);
        order
            .and_then(|order| self.handle_ouo_resize_response(&order, None))
            .unwrap_or_default()
    }

    /// Handles an order rejected event and manages any contingent orders.
    pub fn handle_order_rejected(&mut self, rejected: OrderRejected) -> Vec<OrderManagerAction> {
        self.handle_terminal_event(&rejected)
    }

    /// Handles an order canceled event and manages any contingent orders.
    pub fn handle_order_canceled(&mut self, canceled: OrderCanceled) -> Vec<OrderManagerAction> {
        self.handle_terminal_event(&canceled)
    }

    /// Handles an order expired event and manages any contingent orders.
    pub fn handle_order_expired(&mut self, expired: OrderExpired) -> Vec<OrderManagerAction> {
        self.handle_terminal_event(&expired)
    }

    pub fn handle_order_updated(&mut self, updated: OrderUpdated) -> Vec<OrderManagerAction> {
        let Some(order) = self.cache.borrow().order_owned(&updated.client_order_id) else {
            log::error!(
                "Cannot handle `OrderUpdated`: order for client_order_id: {} not found, {}",
                updated.client_order_id,
                updated
            );
            return Vec::new();
        };

        let mut actions = Vec::new();

        if self.should_manage_order(&order) && !order.is_closed() {
            if let Some(quantity) = self
                .oto_target_quantities
                .get(&updated.client_order_id)
                .copied()
                .filter(|quantity| *quantity != order.quantity())
                .filter(|quantity| order.filled_qty() < *quantity)
            {
                actions.extend(self.modify_order_quantity(&order, quantity));
            }
        } else {
            self.oto_target_quantities.remove(&updated.client_order_id);
        }

        if let Some(ouo_actions) = self.handle_ouo_resize_response(&order, Some(updated.quantity)) {
            actions.extend(ouo_actions);
            return actions;
        }

        // A later event that closed the source handles its contingencies instead
        if order.contingency_type().is_some() && !self.is_closed_by_later_event(&order, &updated) {
            if order.is_closed() {
                actions.extend(self.handle_contingencies(&order));
            } else {
                actions.extend(self.handle_contingencies_update(&order));
            }
        }

        actions
    }

    /// Returns contingency actions for a fill using the cached order state.
    pub fn handle_order_filled(&mut self, filled: &OrderFilled) -> Vec<OrderManagerAction> {
        let Some(order) = self.cache.borrow().order_owned(&filled.client_order_id) else {
            log::error!(
                "Cannot handle `OrderFilled`: order for client_order_id: {} not found, {}",
                filled.client_order_id,
                filled
            );
            return Vec::new();
        };

        if !self.should_manage_order(&order) || order.is_closed() {
            self.oto_target_quantities.remove(&filled.client_order_id);
            self.ouo_resizes.remove(&filled.client_order_id);
        }

        match order.contingency_type() {
            Some(ContingencyType::Oto) => self.handle_oto_filled(&order, filled),
            Some(ContingencyType::Oco) => self.handle_oco_filled(&order),
            Some(ContingencyType::Ouo) => self.handle_contingencies(&order),
            _ => Vec::new(),
        }
    }

    /// Returns cancellation and quantity-update actions for linked orders.
    pub fn handle_contingencies(&mut self, order: &OrderAny) -> Vec<OrderManagerAction> {
        self.handle_contingencies_resize(order, false)
    }

    /// Returns quantity-sync actions for linked OTO and OUO orders.
    pub fn handle_contingencies_update(&mut self, order: &OrderAny) -> Vec<OrderManagerAction> {
        let Some(quantity) = self.spawn_total_qty(order) else {
            return Vec::new();
        };

        if quantity.is_zero() {
            return Vec::new();
        }

        let contingency_type = order.contingency_type();
        let oto_filled_qty = if contingency_type == Some(ContingencyType::Oto) {
            let Some(qty) = self.spawn_filled_qty(order) else {
                return Vec::new();
            };

            Some(qty)
        } else {
            None
        };

        let Some(linked_orders) = order.linked_order_ids() else {
            log::error!("No linked orders found for contingent order");
            return Vec::new();
        };

        let ouo_leaves_qty =
            (contingency_type == Some(ContingencyType::Ouo)).then(|| self.ouo_leaves_qty(order));
        let mut actions = Vec::new();

        for &client_order_id in linked_orders {
            let Some(contingent_order) = self.lookup_managed_linked_order(order, client_order_id)
            else {
                continue;
            };

            if client_order_id == order.client_order_id() || contingent_order.is_closed() {
                self.oto_target_quantities.remove(&client_order_id);
                continue;
            }

            match (contingency_type, ouo_leaves_qty) {
                (Some(ContingencyType::Oto), _) => {
                    let oto_actions =
                        self.sync_oto_update(order, &contingent_order, quantity, oto_filled_qty);
                    actions.extend(oto_actions);
                }
                (Some(ContingencyType::Ouo), Some(leaves_qty)) => {
                    let ouo_actions =
                        self.sync_ouo_update(order, &contingent_order, quantity, leaves_qty);
                    actions.extend(ouo_actions);
                }
                _ => {}
            }
        }

        actions
    }

    fn handle_contingencies_resize(
        &mut self,
        order: &OrderAny,
        reduce_ouo_only: bool,
    ) -> Vec<OrderManagerAction> {
        let Some(source) = self.spawn_fill_totals(order) else {
            return Vec::new();
        };

        let source_closed = source.is_source_closed(order);

        let Some(linked_orders) = order.linked_order_ids() else {
            log::error!("No linked orders found");
            return Vec::new();
        };

        let contingency_type = order.contingency_type();
        let mut actions = Vec::new();

        for &client_order_id in linked_orders {
            let Some(contingent_order) = self.lookup_managed_linked_order(order, client_order_id)
            else {
                continue;
            };

            if client_order_id == order.client_order_id() {
                continue;
            }

            if contingent_order.is_closed() {
                self.submit_order_commands.remove(&client_order_id);
                self.oto_target_quantities.remove(&client_order_id);
                continue;
            }

            match contingency_type {
                Some(ContingencyType::Oto) => {
                    let oto_actions = self.sync_oto_contingency(
                        order,
                        &contingent_order,
                        source.filled_qty,
                        source_closed,
                    );
                    actions.extend(oto_actions);
                }
                Some(ContingencyType::Oco) if source_closed => {
                    let cancel_actions = self.cancel_order(&contingent_order);
                    actions.extend(cancel_actions);
                }
                Some(ContingencyType::Ouo) => {
                    let ouo_actions = self.sync_ouo_after_fill(
                        order,
                        &contingent_order,
                        &source,
                        reduce_ouo_only,
                    );
                    actions.extend(ouo_actions);
                }
                _ => {}
            }
        }

        actions
    }

    fn handle_oto_filled(
        &mut self,
        order: &OrderAny,
        filled: &OrderFilled,
    ) -> Vec<OrderManagerAction> {
        let cached_position_id = self
            .cache
            .borrow()
            .position_id(&order.client_order_id())
            .copied();

        if let (Some(fill_position_id), Some(cached_position_id)) =
            (filled.position_id, cached_position_id)
            && fill_position_id != cached_position_id
        {
            log::error!(
                "Cannot handle OTO fill: event position {fill_position_id} does not match cached position {cached_position_id}"
            );
            return Vec::new();
        }

        let position_id = filled.position_id.or(cached_position_id);
        let sizing_position_id = position_id.or_else(|| self.snapshot_position_id(order));
        let client_id = self
            .cache
            .borrow()
            .client_id(&order.client_order_id())
            .copied();

        let Some(source) = self.spawn_fill_totals(order) else {
            return Vec::new();
        };

        let Some(linked_orders) = order.linked_order_ids() else {
            log::error!("No linked orders found for OTO order");
            return Vec::new();
        };

        let parent_closed = source.is_source_closed(order);

        let ctx = OtoFillContext {
            position_id,
            sizing_position_id,
            client_id,
            filled_qty: source.filled_qty,
            parent_closed,
            causation_id: Some(filled.event_id),
        };

        let mut actions = Vec::new();

        for client_order_id in linked_orders {
            if order.parent_order_id().as_ref() == Some(client_order_id) {
                continue;
            }

            let Some(child_order) = self.cache.borrow().order_owned(client_order_id) else {
                log::error!("Cannot find OTO child order for client_order_id: {client_order_id}");
                continue;
            };

            if !self.should_manage_order(&child_order) || child_order.is_closed() {
                self.oto_target_quantities.remove(client_order_id);
                continue;
            }

            let child_actions = self.handle_oto_child_filled(order, child_order, &ctx);
            actions.extend(child_actions);
        }

        actions
    }

    fn handle_oto_child_filled(
        &mut self,
        parent: &OrderAny,
        mut child: OrderAny,
        ctx: &OtoFillContext,
    ) -> Vec<OrderManagerAction> {
        let client_order_id = child.client_order_id();

        // An EXTERNAL correction can size a strategy's child without owning it
        let position_id = ctx.position_id.or_else(|| {
            ctx.sizing_position_id.filter(|id| {
                self.cache
                    .borrow()
                    .position_ref(id)
                    .is_some_and(|position| {
                        position.strategy_id == child.strategy_id()
                            && position.instrument_id == child.instrument_id()
                    })
            })
        });

        if self.active_local && child.position_id().is_none() {
            child.set_position_id(position_id);
        }

        let Some(child_qty) = self.position_adjusted_oto_quantity(
            parent,
            &child,
            ctx.filled_qty,
            ctx.sizing_position_id,
        ) else {
            return Vec::new();
        };

        if child_qty.is_zero() {
            self.oto_target_quantities.remove(&client_order_id);

            return if ctx.parent_closed {
                self.cancel_order(&child)
            } else {
                Vec::new()
            };
        }

        let mut actions = self.sync_oto_quantity(&child, child_qty);

        if child_qty.is_positive()
            && self.active_local
            && !self.submit_order_commands.contains_key(&client_order_id)
        {
            match self.create_new_submit_order(
                &child,
                position_id,
                ctx.client_id,
                None,
                ctx.causation_id,
            ) {
                Ok(new_actions) => actions.extend(new_actions),
                Err(e) => log::error!("Failed to create new submit order: {e}"),
            }
        }

        actions
    }

    fn handle_oco_filled(&mut self, order: &OrderAny) -> Vec<OrderManagerAction> {
        let Some(linked_orders) = order.linked_order_ids() else {
            log::error!("No linked orders found for OCO order");
            return Vec::new();
        };

        let mut actions = Vec::new();

        for client_order_id in linked_orders {
            let Some(contingent_order) = self.cache.borrow().order_owned(client_order_id) else {
                log::error!(
                    "Cannot find OCO contingent order for client_order_id: {client_order_id}"
                );
                continue;
            };

            // Not being managed || Already completed
            if !self.should_manage_order(&contingent_order) || contingent_order.is_closed() {
                continue;
            }

            if contingent_order.client_order_id() != order.client_order_id() {
                let cancel_actions = self.cancel_order(&contingent_order);
                actions.extend(cancel_actions);
            }
        }

        actions
    }

    fn lookup_managed_linked_order(
        &mut self,
        order: &OrderAny,
        client_order_id: ClientOrderId,
    ) -> Option<OrderAny> {
        if order.contingency_type() == Some(ContingencyType::Oto)
            && order.parent_order_id() == Some(client_order_id)
        {
            return None;
        }

        let Some(contingent_order) = self.cache.borrow().order_owned(&client_order_id) else {
            log::error!("Cannot find contingent order for client_order_id: {client_order_id}");
            return None;
        };

        if !self.should_manage_order(&contingent_order) {
            self.oto_target_quantities.remove(&client_order_id);
            return None;
        }

        Some(contingent_order)
    }

    fn sync_oto_contingency(
        &mut self,
        order: &OrderAny,
        child: &OrderAny,
        filled_qty: Quantity,
        source_closed: bool,
    ) -> Vec<OrderManagerAction> {
        let client_order_id = child.client_order_id();
        if filled_qty.is_zero() && source_closed {
            self.oto_target_quantities.remove(&client_order_id);
            return self.cancel_order(child);
        }

        let position_id = self.oto_parent_position_id(order);

        let Some(child_qty) =
            self.position_adjusted_oto_quantity(order, child, filled_qty, position_id)
        else {
            return Vec::new();
        };

        if child_qty.is_zero() {
            self.oto_target_quantities.remove(&client_order_id);

            return if source_closed {
                self.cancel_order(child)
            } else {
                Vec::new()
            };
        }

        self.sync_oto_quantity(child, child_qty)
    }

    fn sync_oto_update(
        &mut self,
        order: &OrderAny,
        child: &OrderAny,
        quantity: Quantity,
        filled_qty: Option<Quantity>,
    ) -> Vec<OrderManagerAction> {
        let child_qty = if let Some(filled_qty) = filled_qty.filter(Quantity::is_positive) {
            let position_id = self.oto_parent_position_id(order);

            let Some(adjusted) =
                self.position_adjusted_oto_quantity(order, child, filled_qty, position_id)
            else {
                return Vec::new();
            };

            adjusted
        } else {
            quantity
        };

        self.sync_oto_quantity(child, child_qty)
    }

    fn handle_terminal_event(
        &mut self,
        event: &(impl OrderEvent + Display),
    ) -> Vec<OrderManagerAction> {
        let client_order_id = event.client_order_id();
        self.oto_target_quantities.remove(&client_order_id);
        self.ouo_resizes.remove(&client_order_id);

        let Some(order) = self.cache.borrow().order_owned(&client_order_id) else {
            log::error!(
                "Cannot handle `{}`: order for client_order_id: {client_order_id} not found, {event}",
                event.type_name(),
            );
            return Vec::new();
        };

        if order.contingency_type().is_some() {
            self.handle_contingencies(&order)
        } else {
            Vec::new()
        }
    }

    fn spawn_fill_totals(&self, order: &OrderAny) -> Option<SpawnFillTotals> {
        let Some(exec_spawn_id) = order.exec_spawn_id() else {
            let filled_qty = order.filled_qty();
            let leaves_qty = order.leaves_qty();
            return Some(SpawnFillTotals {
                filled_qty,
                leaves_qty,
                is_spawn_active: false,
            });
        };

        let cache = self.cache.borrow();

        let Some(filled_qty) = cache.exec_spawn_total_filled_qty(&exec_spawn_id, false) else {
            log::error!("Failed to get spawn filled quantity for {exec_spawn_id}");
            return None;
        };

        let leaves_qty = cache
            .exec_spawn_total_leaves_qty(&exec_spawn_id, true)
            .unwrap_or_else(|| Quantity::zero(filled_qty.precision));
        let is_spawn_active = leaves_qty.is_positive();

        Some(SpawnFillTotals {
            filled_qty,
            leaves_qty,
            is_spawn_active,
        })
    }

    fn spawn_total_qty(&self, order: &OrderAny) -> Option<Quantity> {
        let Some(exec_spawn_id) = order.exec_spawn_id() else {
            return Some(order.quantity());
        };

        let total_qty = self
            .cache
            .borrow()
            .exec_spawn_total_quantity(&exec_spawn_id, true);

        if total_qty.is_none() {
            log::error!("Failed to get spawn total quantity for {exec_spawn_id}");
        }

        total_qty
    }

    fn spawn_filled_qty(&self, order: &OrderAny) -> Option<Quantity> {
        let Some(exec_spawn_id) = order.exec_spawn_id() else {
            return Some(order.filled_qty());
        };

        let filled_qty = self
            .cache
            .borrow()
            .exec_spawn_total_filled_qty(&exec_spawn_id, false);

        if filled_qty.is_none() {
            log::error!("Failed to get spawn filled quantity for {exec_spawn_id}");
        }

        filled_qty
    }

    fn is_spawn_active(&self, order: &OrderAny) -> bool {
        order.exec_spawn_id().is_some_and(|exec_spawn_id| {
            self.cache
                .borrow()
                .exec_spawn_total_leaves_qty(&exec_spawn_id, true)
                .is_some_and(|leaves_qty| leaves_qty.is_positive())
        })
    }

    // OUO siblings track the remaining quantity, as when a leg fills
    fn ouo_leaves_qty(&self, order: &OrderAny) -> Quantity {
        match order.exec_spawn_id() {
            Some(exec_spawn_id) => self
                .cache
                .borrow()
                .exec_spawn_total_leaves_qty(&exec_spawn_id, true)
                .unwrap_or_else(|| Quantity::zero(order.quantity().precision)),
            None => order.leaves_qty(),
        }
    }

    // Uses the closed-source condition `handle_contingencies` applies before canceling linked
    // orders; a reconciliation update can itself close the order, so only a later event counts
    fn is_closed_by_later_event(&self, order: &OrderAny, updated: &OrderUpdated) -> bool {
        if !order.is_closed() || self.is_spawn_active(order) {
            return false;
        }

        let events = order.events_ref();

        let Some(position) = events.iter().position(|event| {
            matches!(event, OrderEventAny::Updated(event) if event.event_id == updated.event_id)
        }) else {
            return false;
        };

        events[position + 1..].iter().any(|event| match event {
            // A replay of the handled update is the same event, not a later one
            OrderEventAny::Updated(event) => event.event_id != updated.event_id,
            OrderEventAny::Filled(_)
            | OrderEventAny::Canceled(_)
            | OrderEventAny::Expired(_)
            | OrderEventAny::Rejected(_) => true,
            OrderEventAny::ModifyDenied(_) | OrderEventAny::ModifyRejected(_) => {
                Self::is_closed_by_refusal(order, event)
            }
            _ => false,
        })
    }

    fn oto_parent_position_id(&self, order: &OrderAny) -> Option<PositionId> {
        if let Some(position_id) = order.position_id() {
            return Some(position_id);
        }

        let cache = self.cache.borrow();

        cache
            .position_id(&order.client_order_id())
            .copied()
            .or_else(|| {
                order.exec_spawn_id().and_then(|spawn_id| {
                    cache
                        .orders_for_exec_spawn(&spawn_id)
                        .into_iter()
                        .find_map(|spawn_order| spawn_order.position_id())
                })
            })
            .or_else(|| self.snapshot_position_id(order))
    }

    fn has_snapshot_fill(parent: &OrderAny) -> bool {
        let key = Ustr::from(SNAPSHOT_COVERING_FILL_ID);
        parent.events_ref().iter().any(|event| {
            matches!(event, OrderEventAny::Filled(fill)
                if fill.position_id.is_none() && fill.info.as_ref().is_some_and(|info| info.contains_key(&key)))
        })
    }

    pub(crate) fn snapshot_position_id(&self, parent: &OrderAny) -> Option<PositionId> {
        if !Self::has_snapshot_fill(parent) {
            return None;
        }

        let cache = self.cache.borrow();
        cache
            .positions_open_refs(
                None,
                Some(&parent.instrument_id()),
                None,
                parent.account_id().as_ref(),
                None,
            )
            .iter()
            .find(|position| {
                cache.oms_type(&position.id) == Some(OmsType::Netting)
                    && Self::parent_matches_position(position, parent)
            })
            .map(|position| position.id)
    }

    pub(crate) fn parent_matches_position(position: &Position, parent: &OrderAny) -> bool {
        let parent_id = parent.client_order_id();

        if parent.position_id().is_some()
            && position
                .events
                .iter()
                .any(|fill| fill.client_order_id == parent_id)
        {
            return true;
        }

        let key = Ustr::from(SNAPSHOT_COVERING_FILL_ID);
        let active_trades = parent.trade_ids();
        let mut has_coverage_record = false;
        let mut has_legacy_fill = false;

        for event in parent.events_ref() {
            let OrderEventAny::Filled(fill) = event else {
                continue;
            };

            let is_matching_fill = fill.reconciliation
                && fill.position_id.is_none_or(|id| id == position.id)
                && fill.account_id == position.account_id
                && fill.instrument_id == position.instrument_id
                && active_trades.contains(&&fill.trade_id);

            if !is_matching_fill {
                continue;
            }

            if let Some(covering_id) = fill.info.as_ref().and_then(|info| info.get(&key)) {
                has_coverage_record = true;

                if position
                    .events
                    .iter()
                    .any(|position_fill| position_fill.event_id.as_str() == covering_id.as_str())
                {
                    return true;
                }
            } else if fill.position_id.is_some() {
                has_legacy_fill = true;
            }
        }

        // Older projected fills carry no cover ID, so preserve recovery for an open position
        !has_coverage_record && has_legacy_fill
    }

    fn position_adjusted_oto_quantity(
        &self,
        parent_order: &OrderAny,
        child_order: &OrderAny,
        filled_qty: Quantity,
        position_id: Option<PositionId>,
    ) -> Option<Quantity> {
        let Some(position_id) = position_id else {
            if child_order.is_reduce_only() && Self::has_snapshot_fill(parent_order) {
                return Some(Quantity::zero(filled_qty.precision));
            }

            return Some(filled_qty);
        };

        let cache = self.cache.borrow();
        let Some(parent_instrument) = cache.instrument(&parent_order.instrument_id()) else {
            log::error!(
                "Cannot size OTO orders: instrument {} not found in cache",
                parent_order.instrument_id()
            );
            return None;
        };

        let Some(child_instrument) = cache.instrument(&child_order.instrument_id()) else {
            log::error!(
                "Cannot size OTO order {}: instrument {} not found in cache",
                child_order.client_order_id(),
                child_order.instrument_id()
            );
            return None;
        };

        let increment = child_instrument.size_increment();
        if increment.is_zero() {
            log::error!(
                "Cannot size OTO orders: size increment is zero for {}",
                child_order.instrument_id()
            );
            return None;
        }

        let capped = if parent_instrument.is_spread() || !child_order.is_reduce_only() {
            filled_qty
        } else {
            let Some(position) = cache.position(&position_id) else {
                log::error!("Cannot size OTO orders: position {position_id} not found in cache");
                return None;
            };

            let child_filled_qty = child_order.filled_qty();
            let precision = child_filled_qty.precision.max(position.quantity.precision);

            let (Some(child_filled_qty), Some(position_qty)) = (
                child_filled_qty.checked_rescale(precision),
                position.quantity.checked_rescale(precision),
            ) else {
                log::error!("Cannot size OTO orders: position quantity scale alignment overflow");
                return None;
            };

            let position_cap = child_filled_qty.saturating_add(position_qty);
            filled_qty.min(position_cap)
        };

        let Some(target) = capped.checked_floor_to_increment(increment) else {
            log::error!("Cannot size OTO orders: quantity scale alignment overflow");
            return None;
        };

        if child_instrument
            .min_quantity()
            .is_some_and(|min_quantity| target < min_quantity)
        {
            return Some(Quantity::zero(child_instrument.size_precision()));
        }

        Some(target)
    }

    fn sync_oto_quantity(
        &mut self,
        order: &OrderAny,
        quantity: Quantity,
    ) -> Vec<OrderManagerAction> {
        let client_order_id = order.client_order_id();

        if quantity.is_zero() {
            self.oto_target_quantities.remove(&client_order_id);
            return Vec::new();
        }

        if order.filled_qty() >= quantity {
            self.oto_target_quantities.remove(&client_order_id);
            return self.cancel_order(order);
        }

        match self.oto_target_quantities.get(&client_order_id).copied() {
            Some(target) if target == quantity => return Vec::new(),
            Some(_) if order.quantity() == quantity && !order.is_pending_update() => {
                self.oto_target_quantities.insert(client_order_id, quantity);
                return Vec::new();
            }
            Some(_) => {}
            None if order.quantity() == quantity => return Vec::new(),
            None => {}
        }

        self.oto_target_quantities.insert(client_order_id, quantity);
        self.modify_order_quantity(order, quantity)
    }

    fn sync_ouo_after_fill(
        &mut self,
        order: &OrderAny,
        sibling: &OrderAny,
        source: &SpawnFillTotals,
        only_reduce: bool,
    ) -> Vec<OrderManagerAction> {
        let target_leaves = self.ouo_resize_leaves(order, source.leaves_qty);
        if Self::has_open_zero_leaves_upsize(order, target_leaves) {
            return Vec::new();
        }

        if only_reduce && target_leaves >= self.ouo_resize_leaves(sibling, sibling.leaves_qty()) {
            return Vec::new();
        }

        if source.is_source_closed(order) || sibling.filled_qty() >= target_leaves {
            self.cancel_order(sibling)
        } else {
            self.sync_ouo_quantity(sibling, target_leaves)
        }
    }

    fn sync_ouo_update(
        &mut self,
        order: &OrderAny,
        sibling: &OrderAny,
        quantity: Quantity,
        leaves_qty: Quantity,
    ) -> Vec<OrderManagerAction> {
        if Self::has_open_zero_leaves_upsize(order, leaves_qty) {
            return Vec::new();
        }

        if leaves_qty == self.ouo_resize_leaves(sibling, sibling.leaves_qty()) {
            return Vec::new();
        }

        if sibling.filled_qty() >= quantity {
            self.cancel_order(sibling)
        } else {
            self.sync_ouo_quantity(sibling, leaves_qty)
        }
    }

    fn has_open_zero_leaves_upsize(order: &OrderAny, leaves_qty: Quantity) -> bool {
        let fill_limit = order.pending_fill_quantity_limit();
        !order.is_closed()
            && leaves_qty.is_zero()
            && fill_limit > order.quantity()
            && fill_limit > order.filled_qty()
    }

    fn non_working_qty(order: &OrderAny) -> Quantity {
        order
            .filled_qty()
            .saturating_add(order.non_reopened_voided_qty())
    }

    fn ouo_resize_leaves(&self, order: &OrderAny, leaves_qty: Quantity) -> Quantity {
        let Some(resize) = self.ouo_resizes.get(&order.client_order_id()) else {
            return leaves_qty;
        };

        let order_leaves = order.leaves_qty();
        let non_working_qty = Self::non_working_qty(order);
        let projected = resize
            .target
            .checked_sub(non_working_qty)
            .unwrap_or_else(|| Quantity::zero(resize.target.precision));

        // For a spawned order, retain the leaves of the other slices
        leaves_qty
            .checked_sub(order_leaves)
            .and_then(|other| other.checked_add(projected))
            .unwrap_or(leaves_qty)
    }

    fn sync_ouo_quantity(
        &mut self,
        order: &OrderAny,
        leaves_qty: Quantity,
    ) -> Vec<OrderManagerAction> {
        let non_working_qty = Self::non_working_qty(order);

        let Some(quantity) = non_working_qty.checked_add(leaves_qty) else {
            log::error!(
                "OUO quantity overflow for order {}",
                order.client_order_id()
            );
            return Vec::new();
        };

        self.request_ouo_resize(order, quantity)
    }

    fn request_ouo_resize(
        &mut self,
        order: &OrderAny,
        quantity: Quantity,
    ) -> Vec<OrderManagerAction> {
        let id = order.client_order_id();
        if let Some(resize) = self.ouo_resizes.get_mut(&id) {
            resize.target = quantity;
            return Vec::new();
        }

        if order.quantity() == quantity || order.has_pending_cancel_command() {
            return Vec::new();
        }

        let quantity = self.ouo_resize_precision(order, quantity);

        // The emulator applies local updates directly to the cache without an acknowledgement
        if self.active_local {
            return self.modify_order_quantity(order, quantity);
        }

        self.ouo_resizes.insert(
            id,
            OuoResize {
                requested: quantity,
                target: quantity,
                filled_at_request: order.filled_qty(),
            },
        );

        self.modify_order_quantity(order, quantity)
    }

    fn ouo_resize_precision(&self, order: &OrderAny, quantity: Quantity) -> Quantity {
        let cache = self.cache.borrow();

        let Some(instrument) = cache.instrument(&order.instrument_id()) else {
            return quantity;
        };

        let precision = instrument.size_precision();
        if quantity.precision <= precision {
            return quantity;
        }

        Quantity::from_decimal_dp(quantity.as_decimal(), precision)
            .ok()
            .filter(|normalized| *normalized == quantity)
            .unwrap_or(quantity)
    }

    fn handle_ouo_resize_response(
        &mut self,
        order: &OrderAny,
        updated_quantity: Option<Quantity>,
    ) -> Option<Vec<OrderManagerAction>> {
        let id = order.client_order_id();
        let resize = self.ouo_resizes.get(&id)?;
        if updated_quantity.is_some_and(|quantity| quantity != resize.requested) {
            self.ouo_resizes.remove(&id);
            return None;
        }

        if order.has_pending_update_command() {
            return Some(Vec::new());
        }

        let target = resize.target;
        let queued = target != resize.requested;
        if queued && order.has_pending_cancel_command() {
            return Some(Vec::new());
        }

        self.ouo_resizes.remove(&id);

        if !self.should_manage_order(order) || order.is_closed() {
            return None;
        }

        if order.quantity() == target {
            Some(Vec::new())
        } else if !queued {
            None
        } else if order.filled_qty() >= target {
            Some(self.cancel_order(order))
        } else {
            Some(self.request_ouo_resize(order, target))
        }
    }
}

struct OuoResize {
    requested: Quantity,
    target: Quantity,
    filled_at_request: Quantity,
}

struct SpawnFillTotals {
    filled_qty: Quantity,
    leaves_qty: Quantity,
    is_spawn_active: bool,
}

impl SpawnFillTotals {
    fn is_source_closed(&self, order: &OrderAny) -> bool {
        order.is_closed() && !self.is_spawn_active
    }
}

struct OtoFillContext {
    position_id: Option<PositionId>,
    sizing_position_id: Option<PositionId>,
    client_id: Option<ClientId>,
    filled_qty: Quantity,
    parent_closed: bool,
    causation_id: Option<UUID4>,
}
