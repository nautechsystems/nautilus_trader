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

//! SPLIT divides a standalone market or limit order into quantity-capped slices.
//!
//! By default, SPLIT submits all slices immediately. It uses the original order for the
//! final slice. It reduces earlier slices as needed to meet the minimum quantity
//! on the last slice. Plans above 4,096 total slices fail before submission.
//!
//! The cap defaults to the instrument's `max_quantity`. Set
//! `exec_algorithm_params["max_child_qty"]` to a positive quantity string in
//! instrument units to lower the cap or supply one when the instrument has no maximum.
//!
//! Set `min_interval_secs` to pace submissions. To retry a spawned child after a local
//! submit rate denial, set `max_retries`, `retry_delay_secs`, and `retry_max_elapsed_secs`.
//! The retry count applies per child. The elapsed limit starts at the first such denial
//! for the primary. SPLIT denies the remaining primary with `RATE_LIMIT_RETRY_EXHAUSTED`
//! when either limit prevents another retry. The final primary never retries.

use std::{collections::BTreeMap, time::Duration};

use nautilus_common::{
    actor::{DataActor, DataActorNative},
    cache::Cache,
    messages::execution::CancelOrder,
    timer::TimeEvent,
};
use nautilus_core::{Params, UUID4, serialization::decimal};
use nautilus_model::{
    enums::{OrderStatus, OrderType, TimeInForce},
    events::{OrderDeniedCode, OrderDeniedReason, OrderEventAny},
    identifiers::{ClientId, ClientOrderId, ExecAlgorithmId, PositionId},
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny, OrderList},
    types::{Money, Price, Quantity, quantity::QuantityRaw},
};
use serde_json::Value;
use ustr::Ustr;

use super::{
    ExecutionAlgorithm, ExecutionAlgorithmConfig, ExecutionAlgorithmCore, handle_cancel_order,
    maintain_order_event_with_reductions, prepare_submit_order, reduce_primary_for_spawn,
    send_submit_order, spawn_unfilled_quantity, submit_order_with_params, update_primary_quantity,
};
use crate::nautilus_execution_algorithm;

const MAX_SLICES: QuantityRaw = 4_096;

/// Configuration for [`SplitAlgorithm`].
pub type SplitAlgorithmConfig = ExecutionAlgorithmConfig;

/// Submits standalone market and limit orders in slices within a per-order quantity cap.
///
/// Uses the instrument's maximum quantity, optionally lowered by the order's
/// `max_child_qty` execution algorithm parameter. Uses the original order as the
/// last slice and preserves a fitting quantity's precision if it represents the exact value.
/// Denies orders that require more than 4,096 slices before submitting any slice.
#[derive(Debug)]
pub struct SplitAlgorithm {
    core: ExecutionAlgorithmCore,
    active_primaries: Vec<ClientOrderId>,
    scheduled_orders: BTreeMap<ClientOrderId, SplitSchedule>,
}

impl SplitAlgorithm {
    /// Creates a [`SplitAlgorithm`] with the configured ID, or `SPLIT` by default.
    #[must_use]
    pub fn new(mut config: SplitAlgorithmConfig) -> Self {
        config
            .exec_algorithm_id
            .get_or_insert_with(|| ExecAlgorithmId::new("SPLIT"));

        Self {
            core: ExecutionAlgorithmCore::new(config),
            active_primaries: Vec::new(),
            scheduled_orders: BTreeMap::new(),
        }
    }
}

impl DataActor for SplitAlgorithm {
    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        let id = ClientOrderId::new(event.name);

        let Some(schedule) = self.scheduled_orders.get(&id) else {
            return Ok(());
        };

        if schedule.pending.is_some() {
            return Ok(());
        }

        let due = schedule.next_submit;
        let now = self.core.clock_mut().timestamp_ns().as_u64();

        if event.ts_event.as_u64() < due {
            return Ok(());
        }

        let schedule = self.scheduled_orders.remove(&id).expect("checked schedule");

        let Some(primary) = self.local_primary(id, schedule.init_id) else {
            if !self.core.cache_ref().order_exists(&id) {
                self.core.clear_primary_spawn_state(id);
            }

            self.core.remove_submit_params(&id);
            self.core.remove_submit_command_id(&id);
            return Ok(());
        };

        // A monotonic timer can fire before the wall clock reaches its deadline
        if now < due {
            if let Err(e) = self.arm(id, schedule) {
                return self.deny_split(&primary, e.to_string());
            }

            return Ok(());
        }

        if schedule.retry_expired(now) {
            return self.exhaust(&primary);
        }

        self.dispatch(primary, schedule)
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        self.stop_schedules()
    }

    fn on_degrade(&mut self) -> anyhow::Result<()> {
        self.stop_schedules()
    }

    fn on_fault(&mut self) -> anyhow::Result<()> {
        self.stop_schedules()
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        self.scheduled_orders.clear();
        ExecutionAlgorithm::on_reset(self)
    }
}

nautilus_execution_algorithm!(SplitAlgorithm, {
    fn check_shutdown(&self) -> anyhow::Result<()> {
        if self.scheduled_orders.is_empty() {
            return Ok(());
        }
        let cache = self.core.try_cache_ref()?;
        let count = self
            .scheduled_orders
            .keys()
            .filter(|id| !cache.order(id).is_some_and(|order| order.is_closed()))
            .count();
        if count > 0 {
            anyhow::bail!("Unfinished SPLIT schedules: {count}");
        }
        Ok(())
    }

    fn handle_cancel_order(&mut self, command: CancelOrder) -> anyhow::Result<()> {
        let id = command.client_order_id;
        let primary = match self.scheduled_orders.get(&id) {
            Some(schedule) => self.local_primary(id, schedule.init_id),
            // Dispatch holds the schedule while reducing the primary for the next slice.
            None if self.has_scheduled_children(id) => self.core.cache_ref().order_owned(&id),
            None => None,
        };

        if let Some(primary) = primary {
            // Reconciliation publishes updates that can synchronously cancel the same primary.
            self.finish(id);
            self.reconcile_remainder(&primary)?;
            self.core.remove_submit_command_id(&id);
        }

        handle_cancel_order(self, command)
    }

    fn handle_order_event(&mut self, event: OrderEventAny) {
        // A terminal fill void can release a slice until the primary is handed off.
        let maintained = maintain_order_event_with_reductions(self, &event, true, true);
        if self.scheduled_orders.is_empty() || !self.core.actor.is_running() {
            return;
        }

        let id = event.client_order_id();
        let purged = !self.core.cache_ref().order_exists(&id);
        if !maintained && !purged {
            return;
        }

        if self.scheduled_orders.contains_key(&id) {
            if matches!(
                event,
                OrderEventAny::Canceled(_) | OrderEventAny::Denied(_) | OrderEventAny::Expired(_)
            ) {
                if purged {
                    self.core.clear_primary_spawn_state(id);
                }

                self.finish(id);
                self.core.remove_submit_command_id(&id);
            }

            return;
        }

        if let Err(e) = self.handle_slice_event(&event, purged) {
            log::error!("Failed to advance SPLIT: {e}");
        }
    }

    fn on_order(&mut self, order: OrderAny) -> anyhow::Result<()> {
        let primary_id = order.client_order_id();
        if self.active_primaries.contains(&primary_id)
            || self.scheduled_orders.contains_key(&primary_id)
        {
            return Ok(());
        }

        if !order.is_active_local() || self.core.primary_was_handed_off(primary_id) {
            self.core.remove_submit_params(&primary_id);
            self.core.remove_submit_command_id(&primary_id);
            return Ok(());
        }

        if self.core.spawn_sequence(&primary_id).is_some() {
            return Ok(());
        }

        let plan = {
            let cache = self.core.cache_ref();
            match cache.instrument(&order.instrument_id()) {
                Some(instrument) => SplitPlan::new(&cache, instrument, &order),
                None => Err(OrderDeniedReason::InstrumentNotFound {
                    instrument_id: order.instrument_id(),
                }),
            }
        };
        let plan = match plan {
            Ok(plan) => plan,
            Err(reason) => return self.deny_order(&order, reason.to_string().into()),
        };

        let timing = match SplitTiming::parse(&order) {
            Ok(timing) => timing,
            Err(reason) => return self.deny_order(&order, reason.to_string().into()),
        };
        if plan.children > 0 && (timing.interval > 0 || timing.max_retries > 0) {
            let schedule = SplitSchedule {
                init_id: order.init_id(),
                params: self.core.submit_params(&primary_id),
                expected: plan.total,
                plan,
                timing,
                retries: 0,
                deadline: None,
                next_submit: 0,
                pending: None,
            };
            return self.dispatch(order, schedule);
        }

        self.active_primaries.push(primary_id);
        let result = self.submit_plan(order, &plan);
        self.active_primaries.pop();
        result
    }

    fn on_order_list(
        &mut self,
        _order_list: OrderList,
        orders: Vec<OrderAny>,
    ) -> anyhow::Result<()> {
        for order in orders {
            self.deny_split(&order, "order lists are unsupported")?;
        }
        Ok(())
    }
});

impl SplitAlgorithm {
    fn submit_plan(&mut self, mut primary: OrderAny, plan: &SplitPlan) -> anyhow::Result<()> {
        let primary_id = primary.client_order_id();
        let params = self.core.submit_params(&primary_id);

        let (position_id, client_id) = self.order_route(primary_id);

        let quantity = primary.quantity();

        if plan.children > 0 {
            // Each reduction publishes its new quantity at the primary's precision
            primary.set_quantity(plan.total);
        } else if quantity.checked_rescale(quantity.precision).is_none() {
            let causation_id = self.core.submit_command_id(&primary.client_order_id());
            update_primary_quantity(&mut self.core, &mut primary, plan.total, causation_id)?;

            if !self.primary_matches_cache(&primary) {
                return self.deny_changed_primary(&primary);
            }
        }

        for remaining_slices in (1..=plan.children).rev() {
            let quantity = plan.next_qty(primary.quantity(), remaining_slices);

            let Some(child) = self.prepare_slice(&mut primary, quantity)? else {
                return Ok(());
            };

            if let Err(e) =
                submit_order_with_params(self, &child, position_id, client_id, params.clone())
            {
                return self.deny_split(&primary, format!("child submission failed: {e}"));
            }

            if !self.primary_matches_cache(&primary) {
                return self.deny_changed_primary(&primary);
            }
        }

        submit_order_with_params(self, &primary, position_id, client_id, params)?;
        self.core.remove_submit_params(&primary_id);
        self.core.remove_submit_command_id(&primary_id);
        Ok(())
    }

    fn order_route(&self, id: ClientOrderId) -> (Option<PositionId>, Option<ClientId>) {
        let cache = self.core.cache_ref();

        (
            cache.position_id(&id).copied(),
            cache.client_id(&id).copied(),
        )
    }

    fn has_scheduled_children(&self, id: ClientOrderId) -> bool {
        self.core.spawn_sequence(&id).is_some() && !self.active_primaries.contains(&id)
    }

    fn local_primary(&self, id: ClientOrderId, init_id: UUID4) -> Option<OrderAny> {
        let cache = self.core.cache_ref();
        cache.order_owned(&id).filter(|order| {
            order.init_id() == init_id
                && order.is_active_local()
                && !cache.is_order_algorithm_handed_off(&id)
                && !cache.is_order_dispatched(&id)
        })
    }

    fn stop_schedules(&mut self) -> anyhow::Result<()> {
        if self.scheduled_orders.is_empty() {
            return Ok(());
        }

        self.core.clock_mut().cancel_timers();
        self.unsubscribe_all_strategy_events();

        let mut errors = Vec::new();

        for (id, schedule) in std::mem::take(&mut self.scheduled_orders) {
            self.core.remove_submit_params(&id);

            if let Some(primary) = self.local_primary(id, schedule.init_id)
                && let Err(e) = self.deny_remainder(
                    &primary,
                    &validation_failed("algorithm stopped before dispatch completed"),
                )
            {
                errors.push(format!("{id}: {e:#}"));
            }

            self.core.clear_primary_spawn_state(id);
        }

        if errors.is_empty() {
            Ok(())
        } else {
            anyhow::bail!("{}", errors.join("; "))
        }
    }

    fn dispatch(&mut self, mut primary: OrderAny, schedule: SplitSchedule) -> anyhow::Result<()> {
        let id = primary.client_order_id();

        if primary.quantity() != schedule.expected {
            return self.deny_changed_primary(&primary);
        }

        let child = if schedule.plan.children > 0 {
            primary.set_quantity(schedule.expected);
            let quantity = schedule
                .plan
                .next_qty(schedule.expected, schedule.plan.children);

            let Some(child) = self.prepare_slice(&mut primary, quantity)? else {
                return Ok(());
            };

            Some(child)
        } else {
            None
        };

        // An amendment can reach the cache before its queued callback
        if !self.child_allocations_match(id, &schedule) {
            if let Some(child) = child {
                self.restore_primary_order_quantity(&child, true);
            }

            return self.deny_remainder(
                &primary,
                &validation_failed("cannot verify child allocations"),
            );
        }

        if let Some(child) = child {
            return self.dispatch_child(&primary, &child, schedule);
        }

        let (position_id, client_id) = self.order_route(id);
        self.core.remove_submit_params(&id);
        submit_order_with_params(self, &primary, position_id, client_id, schedule.params)
    }

    fn dispatch_child(
        &mut self,
        primary: &OrderAny,
        child: &OrderAny,
        schedule: SplitSchedule,
    ) -> anyhow::Result<()> {
        let id = primary.client_order_id();
        let (position_id, client_id) = self.order_route(id);
        let now = self.core.clock_mut().timestamp_ns().as_u64();
        if !self.core.actor.is_running() || schedule.retry_expired(now) {
            self.restore_primary_order_quantity(child, true);

            return if self.core.actor.is_running() {
                self.exhaust(primary)
            } else {
                self.deny_split(primary, "algorithm stopped before dispatch completed")
            };
        }

        let params = schedule.params.clone();
        let wait_for_outcome = schedule.timing.max_retries > 0;
        self.scheduled_orders.insert(id, schedule);

        let command =
            prepare_submit_order(self, child, position_id, client_id, params).and_then(|command| {
                anyhow::ensure!(
                    self.core.cache_ref().order_exists(&child.client_order_id()),
                    "child purged during initialization"
                );
                Ok(command)
            });

        let command = match command {
            Ok(command) => command,
            Err(e) => {
                self.finish(id);
                self.restore_primary_order_quantity(child, true);
                return self.deny_split(primary, format!("child submission failed: {e}"));
            }
        };

        // OrderInitialized subscribers can advance the clock or cancel the primary
        if let Some(schedule) = self.scheduled_orders.get_mut(&id) {
            let now = self.core.clock_mut().timestamp_ns().as_u64();
            schedule.next_submit = now.saturating_add(schedule.timing.interval.max(1));

            if wait_for_outcome {
                schedule.pending = Some((child.client_order_id(), command.command_id));
            }
        }

        send_submit_order(command);

        if !wait_for_outcome && let Some(mut schedule) = self.scheduled_orders.remove(&id) {
            schedule.advance(child.quantity());

            if let Err(e) = self.arm(id, schedule) {
                return self.deny_split(primary, e.to_string());
            }
        }

        Ok(())
    }

    fn child_allocations_match(&self, id: ClientOrderId, schedule: &SplitSchedule) -> bool {
        let cache = self.core.cache_ref();
        let mut remaining = schedule.plan.total;

        for child in cache.orders_for_exec_spawn(&id) {
            if !child.is_spawned() || child.status() == OrderStatus::Denied {
                continue;
            }

            let allocated = child.init_event().quantity;

            // Cancellation and expiry clear pending increases before late amendments arrive
            if matches!(
                child.status(),
                OrderStatus::Rejected
                    | OrderStatus::Canceled
                    | OrderStatus::Expired
                    | OrderStatus::Voided
            ) || !child.non_reopened_voided_qty().is_zero()
                || child.pending_fill_quantity_limit().max(child.filled_qty()) > allocated
            {
                return false;
            }

            let Some(next) = remaining.checked_sub(allocated) else {
                return false;
            };

            remaining = next;
        }

        remaining == schedule.expected
    }

    fn handle_slice_event(&mut self, event: &OrderEventAny, purged: bool) -> anyhow::Result<()> {
        if !matches!(
            event,
            OrderEventAny::Denied(_)
                | OrderEventAny::Submitted(_)
                | OrderEventAny::Accepted(_)
                | OrderEventAny::Filled(_)
                | OrderEventAny::Rejected(_)
                | OrderEventAny::Expired(_)
                | OrderEventAny::Canceled(_)
        ) {
            return Ok(());
        }

        if purged {
            return self.handle_purged_slice(event);
        }

        let Some((id, qty, command_id)) = self.pending_slice(event) else {
            return Ok(());
        };

        let mut schedule = self
            .scheduled_orders
            .remove(&id)
            .expect("pending child has a schedule");
        schedule.pending = None;

        if matches!(
            event,
            OrderEventAny::Submitted(_) | OrderEventAny::Accepted(_) | OrderEventAny::Filled(_)
        ) {
            schedule.advance(qty);
            let init_id = schedule.init_id;

            if let Err(e) = self.arm(id, schedule)
                && let Some(primary) = self.local_primary(id, init_id)
            {
                return self.deny_split(&primary, e.to_string());
            }

            return Ok(());
        }

        let Some(primary) = self.local_primary(id, schedule.init_id) else {
            self.core.remove_submit_params(&id);
            self.core.remove_submit_command_id(&id);
            return Ok(());
        };

        if !matches!(event, OrderEventAny::Denied(denied)
            if denied.causation_id == Some(command_id)
            && denied.reason.as_str() == OrderDeniedCode::RateLimitExceeded.as_ref())
        {
            return self.deny_remainder(
                &primary,
                &validation_failed(format!(
                    "child {} failed before submission",
                    event.client_order_id()
                )),
            );
        }

        if primary.quantity() != schedule.expected {
            return self.deny_changed_primary(&primary);
        }

        let now = self.core.clock_mut().timestamp_ns().as_u64();
        if !schedule.retry(event.ts_event().as_u64(), now) {
            return self.exhaust(&primary);
        }

        if let Err(e) = self.arm(id, schedule) {
            return self.deny_split(&primary, e.to_string());
        }

        Ok(())
    }

    fn handle_purged_slice(&mut self, event: &OrderEventAny) -> anyhow::Result<()> {
        let child_id = event.client_order_id();

        let Some(reduction) = self.core.spawn_reduction(child_id) else {
            return Ok(());
        };

        let id = reduction.primary_id;

        let Some(SplitSchedule {
            pending: Some((pending, command_id)),
            init_id,
            ..
        }) = self.scheduled_orders.get(&id)
        else {
            return Ok(());
        };

        if *pending != child_id {
            return Ok(());
        }

        let command_id = *command_id;
        let primary = self.local_primary(id, *init_id);
        self.finish(id);

        let Some(mut primary) = primary else {
            self.core.remove_submit_command_id(&id);
            return Ok(());
        };

        // A subscriber can purge the child during the restoration's OrderUpdated
        if reduction.restored_qty.is_none()
            && matches!(event, OrderEventAny::Denied(denied) if denied.causation_id == Some(command_id))
        {
            let Some(remaining) = primary.quantity().checked_add(reduction.deducted_qty) else {
                return self.deny_changed_primary(&primary);
            };

            update_primary_quantity(
                &mut self.core,
                &mut primary,
                remaining,
                Some(event.event_id()),
            )?;
        }

        self.deny_remainder(
            &primary,
            &validation_failed(format!("child {child_id} purged before callback")),
        )
    }

    fn pending_slice(&self, event: &OrderEventAny) -> Option<(ClientOrderId, Quantity, UUID4)> {
        let cache = self.core.cache_ref();
        let child_id = event.client_order_id();
        let child = cache.order(&child_id)?;
        let id = child.exec_spawn_id()?;
        let (pending, command_id) = self.scheduled_orders.get(&id)?.pending?;
        if pending != child_id || !child.events_ref().contains(event) {
            return None;
        }

        if matches!(event, OrderEventAny::Denied(_)) && child.status() != OrderStatus::Denied {
            return None;
        }

        Some((id, child.init_event().quantity, command_id))
    }

    fn arm(&mut self, id: ClientOrderId, schedule: SplitSchedule) -> anyhow::Result<()> {
        self.core.clock_mut().set_time_alert_ns(
            id.as_str(),
            schedule.next_submit.into(),
            None,
            None,
        )?;
        self.scheduled_orders.insert(id, schedule);
        Ok(())
    }

    fn finish(&mut self, id: ClientOrderId) {
        self.scheduled_orders.remove(&id);
        self.core.remove_submit_params(&id);
        let mut clock = self.core.clock_mut();
        if clock.timer_exists(&id.inner()) {
            clock.cancel_timer(id.as_str());
        }
    }

    fn exhaust(&mut self, primary: &OrderAny) -> anyhow::Result<()> {
        self.deny_remainder(primary, &OrderDeniedReason::RateLimitRetryExhausted)
    }

    fn deny_remainder(
        &mut self,
        primary: &OrderAny,
        reason: &OrderDeniedReason,
    ) -> anyhow::Result<()> {
        if let Some(primary) = self.reconcile_remainder(primary)? {
            self.deny_order(&primary, reason.to_string().into())?;
        }

        Ok(())
    }

    fn reconcile_remainder(&mut self, primary: &OrderAny) -> anyhow::Result<Option<OrderAny>> {
        let id = primary.client_order_id();

        // A synchronous subscriber can change a child in the cache even when
        // the algorithm receives its callback later.
        while let Some(mut current) = self.local_primary(id, primary.init_id()) {
            let Some(remaining) = self.reconcile_child_quantities(&current) else {
                return Ok(Some(current));
            };

            let causation_id = self.core.submit_command_id(&current.client_order_id());
            update_primary_quantity(&mut self.core, &mut current, remaining, causation_id)?;
        }

        Ok(None)
    }

    fn reconcile_child_quantities(&mut self, primary: &OrderAny) -> Option<Quantity> {
        let id = primary.client_order_id();
        let precision = primary.quantity().precision;
        let zero = Quantity::zero(precision);
        let mut released = zero;
        let mut charged = self.core.spawn_fill_debt(id).unwrap_or(zero);

        // A subscriber can cancel the primary on the first update. Publish the net
        // change once, including outcomes whose callbacks have not run yet.
        let cache = self.core.cache_rc();
        for child in cache.borrow().orders_for_exec_spawn(&id) {
            let Some(mut reduction) = self.core.spawn_reduction(child.client_order_id()) else {
                continue;
            };

            if !child.is_closed() && !child.is_open() {
                continue;
            }

            let restored = reduction.restored_qty.unwrap_or(zero);
            let unfilled =
                spawn_unfilled_quantity(&child, reduction, precision).unwrap_or(restored);

            if unfilled != restored {
                released = released + unfilled.saturating_sub(restored);
                charged = charged + restored.saturating_sub(unfilled);
                reduction.restored_qty = Some(unfilled);
                self.core
                    .set_spawn_reduction(child.client_order_id(), reduction);
            }
        }

        self.core.discard_spawn_fill_debt(id);

        if released == charged {
            return None;
        }

        let mut remaining = if released > charged {
            primary.quantity() + (released - charged)
        } else {
            primary.quantity().saturating_sub(charged - released)
        };

        remaining.precision = precision;
        Some(remaining)
    }

    fn prepare_slice(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
    ) -> anyhow::Result<Option<OrderAny>> {
        let primary_id = primary.client_order_id();

        let child = match self.spawn_slice(primary, quantity) {
            Ok(child) => child,
            Err(e) => return self.deny_split(primary, e.to_string()).map(|()| None),
        };

        if !self.primary_matches_cache(primary) {
            // A sibling can restore quantity during reduction, but a replacement
            // primary has no deduction for this unsent child
            let cached = self.core.cache_ref().order_owned(&primary_id);
            if let Some(mut cached) = cached
                && cached.events_ref().starts_with(primary.events_ref())
            {
                if cached.status() == OrderStatus::Canceled {
                    // Cancellation clears spawn accounting before this deduction returns
                    self.core
                        .take_pending_spawn_reduction(child.client_order_id());
                    let remainder = cached.quantity() + quantity;
                    let causation_id = self.core.submit_command_id(&cached.client_order_id());
                    update_primary_quantity(&mut self.core, &mut cached, remainder, causation_id)?;
                } else {
                    self.restore_primary_order_quantity(&child, true);
                }
            }

            return self.deny_changed_primary(primary).map(|()| None);
        }

        // A synchronous OrderUpdated subscriber can claim the ID during reduction
        if let Err(e) = self.check_child_id(child.client_order_id()) {
            self.restore_primary_order_quantity(&child, true);
            return self.deny_split(primary, e.to_string()).map(|()| None);
        }

        Ok(Some(child))
    }

    fn spawn_slice(
        &mut self,
        primary: &mut OrderAny,
        quantity: Quantity,
    ) -> anyhow::Result<OrderAny> {
        let time_in_force = primary.time_in_force();
        let reduce_only = primary.is_reduce_only();

        let child: OrderAny = match primary {
            OrderAny::Limit(limit) => {
                let price = limit.price;
                let expire_time = limit.expire_time();
                let post_only = limit.is_post_only();
                let display_qty = limit.display_qty();
                self.spawn_limit(
                    primary,
                    quantity,
                    price,
                    time_in_force,
                    expire_time,
                    post_only,
                    reduce_only,
                    display_qty,
                    None,
                    None,
                    false,
                )
                .map(Into::into)
            }
            _ => self
                .spawn_market(primary, quantity, time_in_force, reduce_only, None, false)
                .map(Into::into),
        }?;

        let child_id = child.client_order_id();
        self.check_child_id(child_id)?;
        reduce_primary_for_spawn(self, primary, child_id, quantity);
        Ok(child)
    }

    fn check_child_id(&self, child_id: ClientOrderId) -> anyhow::Result<()> {
        let cache = self.core.cache_ref();
        if cache.order_exists(&child_id) || cache.is_order_dispatched(&child_id) {
            anyhow::bail!("child order ID {child_id} already exists");
        }

        Ok(())
    }

    fn primary_matches_cache(&self, primary: &OrderAny) -> bool {
        self.core
            .cache_ref()
            .order(&primary.client_order_id())
            .is_some_and(|cached| cached.last_event() == primary.last_event())
    }

    fn deny_changed_primary(&mut self, primary: &OrderAny) -> anyhow::Result<()> {
        let local = self
            .core
            .cache_ref()
            .order(&primary.client_order_id())
            .is_some_and(|cached| cached.is_active_local());

        if local {
            self.deny_remainder(
                primary,
                &validation_failed("primary changed during child dispatch"),
            )
        } else {
            self.core.remove_submit_params(&primary.client_order_id());
            self.core
                .remove_submit_command_id(&primary.client_order_id());
            Ok(())
        }
    }

    fn deny_split(&mut self, order: &OrderAny, detail: impl Into<String>) -> anyhow::Result<()> {
        let reason = validation_failed(detail);
        let id = order.client_order_id();
        if self.has_scheduled_children(id) {
            return self.deny_remainder(order, &reason);
        }

        self.deny_order(order, reason.to_string().into())
    }
}

#[derive(Debug, Default)]
struct SplitTiming {
    interval: u64,
    max_retries: u32,
    delay: u64,
    max_elapsed: u64,
}

impl SplitTiming {
    fn parse(order: &OrderAny) -> Result<Self, OrderDeniedReason> {
        let Some(params) = order.exec_algorithm_params() else {
            return Ok(Self::default());
        };

        let get = |key: &str| params.get(&Ustr::from(key));

        let seconds = |key: &str| {
            get(key)
                .and_then(|value| value.parse::<f64>().ok())
                .and_then(|v| Duration::try_from_secs_f64(v).ok())
                .and_then(|duration| u64::try_from(duration.as_nanos()).ok())
                .filter(|ns| *ns > 0)
                .ok_or_else(|| {
                    validation_failed(format!("{key} must be a positive duration in seconds"))
                })
        };

        let interval = get("min_interval_secs")
            .map(|_| seconds("min_interval_secs"))
            .transpose()?
            .unwrap_or_default();
        let max_retries = get("max_retries")
            .map(|value| value.parse::<u32>())
            .transpose()
            .map_err(|_| validation_failed("max_retries must be a nonnegative integer"))?
            .unwrap_or_default();

        let (delay, max_elapsed) = if max_retries > 0 {
            (
                seconds("retry_delay_secs")?,
                seconds("retry_max_elapsed_secs")?,
            )
        } else {
            if get("retry_delay_secs").is_some() || get("retry_max_elapsed_secs").is_some() {
                return Err(validation_failed(
                    "retry timing requires positive max_retries",
                ));
            }

            (0, 0)
        };

        Ok(Self {
            interval,
            max_retries,
            delay,
            max_elapsed,
        })
    }
}

#[derive(Debug)]
struct SplitSchedule {
    init_id: UUID4,
    params: Option<Params>,
    expected: Quantity,
    plan: SplitPlan,
    timing: SplitTiming,
    retries: u32,
    deadline: Option<u64>,
    next_submit: u64,
    pending: Option<(ClientOrderId, UUID4)>,
}

impl SplitSchedule {
    fn retry_expired(&self, now: u64) -> bool {
        self.retries > 0 && self.deadline.is_some_and(|deadline| now >= deadline)
    }

    fn retry(&mut self, denied_at: u64, now: u64) -> bool {
        let deadline = *self
            .deadline
            .get_or_insert_with(|| denied_at.saturating_add(self.timing.max_elapsed));

        if self.retries == self.timing.max_retries || now >= deadline {
            return false;
        }

        self.retries += 1;
        self.next_submit = self
            .next_submit
            .max(denied_at.saturating_add(self.timing.delay))
            .min(deadline);
        true
    }

    fn advance(&mut self, quantity: Quantity) {
        self.plan.children -= 1;
        self.expected = self.expected - quantity;
        self.retries = 0;
    }
}

#[derive(Debug)]
struct SplitPlan {
    total: Quantity,
    min_raw: QuantityRaw,
    max_raw: QuantityRaw,
    children: QuantityRaw,
}

impl SplitPlan {
    fn next_qty(&self, remaining: Quantity, slices: QuantityRaw) -> Quantity {
        let reserved = self.min_raw * slices;
        let raw = self.max_raw.min(remaining.raw() - reserved);
        Quantity::from_raw(raw, self.total.precision)
    }

    fn new(
        cache: &Cache,
        instrument: &InstrumentAny,
        order: &OrderAny,
    ) -> Result<Self, OrderDeniedReason> {
        validate_order(order)?;
        let quantity = order.quantity();
        let precision = instrument.size_precision();
        if quantity.precision > precision {
            return Err(OrderDeniedReason::QuantityPrecisionExceedsMaximum {
                quantity,
                quantity_precision: quantity.precision,
                max_precision: precision,
            });
        }

        let total = instrument
            .try_normalize_qty(quantity)
            .map_err(|e| validation_failed(format!("invalid order quantity: {e}")))?;
        let increment = instrument
            .try_normalize_qty(instrument.size_increment())
            .ok()
            .filter(Quantity::is_positive)
            .ok_or_else(|| validation_failed("instrument has no usable size increment"))?;
        let cap = effective_cap(instrument, order)?;
        let max_units = floor_to_increment(cap, increment)?.raw() / increment.raw();
        if max_units == 0 {
            return Err(validation_failed(format!(
                "quantity cap {cap} is below size increment {increment}"
            )));
        }

        let units = total.raw() / increment.raw();
        let notional_price = if units > max_units {
            order
                .price()
                .or_else(|| cache.market_order_price(&order.instrument_id(), order.order_side()))
                .filter(|price| !price.is_undefined() && !price.is_error())
        } else {
            None
        };

        let max_units = if let Some(price) = notional_price {
            max_units_for_notional(instrument, price, increment, max_units)?
        } else {
            max_units
        };

        let count = units.div_ceil(max_units);
        let resting_minimum = if count > 1 {
            derive_resting_minimum(instrument, order)?
        } else {
            None
        };

        let lower_bound = instrument
            .min_quantity()
            .into_iter()
            .chain(order.display_qty())
            .chain(resting_minimum)
            .max()
            .unwrap_or(increment);
        let lower_floor = floor_to_increment(lower_bound, increment)?;
        let min_units = (lower_floor.raw() / increment.raw()
            + QuantityRaw::from(lower_floor < lower_bound))
        .max(1);

        let max_min_units = units.checked_div(count).unwrap_or(0);
        if min_units > max_min_units {
            let effective_cap = Quantity::from_raw(max_units * increment.raw(), total.precision);
            return Err(validation_failed(format!(
                "quantity {total} cannot be split on size increment {increment} \
                 with minimum {lower_bound} and cap {effective_cap}"
            )));
        }

        if count > 1 && order.time_in_force() == TimeInForce::Fok {
            return Err(validation_failed("SPLIT cannot split a fill-or-kill order"));
        }

        if count > MAX_SLICES {
            return Err(validation_failed(format!(
                "SPLIT allows at most {MAX_SLICES} slices per order"
            )));
        }

        let min_units = if let Some(price) = notional_price {
            min_units_for_notional(
                instrument,
                order,
                price,
                increment,
                min_units,
                max_min_units,
            )?
        } else {
            min_units
        };

        Ok(Self {
            total,
            min_raw: min_units * increment.raw(),
            max_raw: max_units * increment.raw(),
            children: count - 1,
        })
    }
}

fn validate_order(order: &OrderAny) -> Result<(), OrderDeniedReason> {
    let order_type = order.order_type();
    if !matches!(order_type, OrderType::Market | OrderType::Limit) {
        return Err(OrderDeniedReason::UnsupportedOrderType { order_type });
    }

    if order.is_contingency()
        || order.order_list_id().is_some()
        || order.parent_order_id().is_some()
        || order.linked_order_ids().is_some_and(|ids| !ids.is_empty())
        || !order.is_primary()
    {
        return Err(validation_failed(
            "SPLIT requires a standalone primary order",
        ));
    }

    if order.is_quote_quantity() {
        return Err(validation_failed(
            "SPLIT requires quantity in instrument units",
        ));
    }

    if order.emulation_trigger().is_some() {
        return Err(validation_failed(
            "SPLIT requires a released emulated order",
        ));
    }

    Ok(())
}

fn effective_cap(
    instrument: &InstrumentAny,
    order: &OrderAny,
) -> Result<Quantity, OrderDeniedReason> {
    let instrument_max = instrument.max_quantity();
    if instrument_max.is_some_and(|max| !max.is_positive()) {
        return Err(validation_failed(
            "instrument maximum quantity must be positive",
        ));
    }

    let Some(value) = order
        .exec_algorithm_params()
        .and_then(|params| params.get(&Ustr::from("max_child_qty")))
    else {
        return instrument_max.ok_or_else(|| {
            validation_failed("instrument has no maximum quantity, set max_child_qty")
        });
    };

    let override_qty = if value.contains(['e', 'E']) {
        decimal::parse(value)
            .ok()
            .and_then(|cap| Quantity::from_decimal_dp(cap, cap.scale() as u8).ok())
    } else {
        value.parse::<Quantity>().ok()
    }
    .filter(Quantity::is_positive)
    .ok_or_else(|| {
        validation_failed(format!("max_child_qty={value} must be a positive quantity"))
    })?;

    Ok(instrument_max.map_or(override_qty, |max| max.min(override_qty)))
}

fn floor_to_increment(
    quantity: Quantity,
    increment: Quantity,
) -> Result<Quantity, OrderDeniedReason> {
    quantity
        .checked_floor_to_increment(increment)
        .ok_or_else(|| {
            validation_failed(format!(
                "quantity {quantity} cannot be aligned with size increment {increment}"
            ))
        })
}

fn derive_resting_minimum(
    instrument: &InstrumentAny,
    order: &OrderAny,
) -> Result<Option<Quantity>, OrderDeniedReason> {
    if instrument.id().venue.as_str() != "DERIVE"
        || order.order_type() != OrderType::Limit
        || matches!(order.time_in_force(), TimeInForce::Ioc | TimeInForce::Fok)
    {
        return Ok(None);
    }

    let Some(value) = instrument
        .info()
        .and_then(|info| info.get("minimum_amount"))
    else {
        return Ok(None);
    };

    let minimum = match value {
        Value::String(value) => decimal::parse(value).ok(),
        Value::Number(value) => decimal::parse(&value.to_string()).ok(),
        _ => None,
    };

    minimum
        .and_then(|value| Quantity::from_decimal_dp(value, value.scale() as u8).ok())
        .map(Some)
        .ok_or_else(|| validation_failed("invalid Derive minimum_amount"))
}

fn min_units_for_notional(
    instrument: &InstrumentAny,
    order: &OrderAny,
    price: Price,
    increment: Quantity,
    mut lower: QuantityRaw,
    mut upper: QuantityRaw,
) -> Result<QuantityRaw, OrderDeniedReason> {
    let Some(minimum) = instrument
        .min_notional()
        .filter(|_| !order.is_reduce_only())
    else {
        return Ok(lower);
    };

    let below_minimum = |units| {
        notional_for_units(instrument, price, increment, units)
            .map(|notional| notional.currency == minimum.currency && notional < minimum)
    };

    if !below_minimum(lower)? {
        return Ok(lower);
    }

    // An overflowing midpoint is above any representable minimum
    while lower < upper {
        let mid = lower + (upper - lower) / 2;
        if below_minimum(mid).unwrap_or(false) {
            lower = mid + 1;
        } else {
            upper = mid;
        }
    }

    if below_minimum(lower)? {
        return Err(validation_failed(format!(
            "quantity {} cannot be split within the quantity cap and minimum notional {minimum}",
            order.quantity()
        )));
    }

    Ok(lower)
}

fn max_units_for_notional(
    instrument: &InstrumentAny,
    price: Price,
    increment: Quantity,
    mut upper: QuantityRaw,
) -> Result<QuantityRaw, OrderDeniedReason> {
    let Some(maximum) = instrument.max_notional() else {
        return Ok(upper);
    };

    let above_maximum = |units| {
        notional_for_units(instrument, price, increment, units).map_or(true, |notional| {
            notional.currency == maximum.currency && notional > maximum
        })
    };

    if !above_maximum(upper) {
        return Ok(upper);
    }

    let mut lower = 0;
    while lower < upper {
        let mid = lower + (upper - lower).div_ceil(2);
        if above_maximum(mid) {
            upper = mid - 1;
        } else {
            lower = mid;
        }
    }

    if lower == 0 {
        return Err(validation_failed(format!(
            "quantity cannot be split on size increment {increment} within maximum notional {maximum}"
        )));
    }

    Ok(lower)
}

fn notional_for_units(
    instrument: &InstrumentAny,
    price: Price,
    increment: Quantity,
    units: QuantityRaw,
) -> Result<Money, OrderDeniedReason> {
    let quantity = Quantity::from_raw(units * increment.raw(), increment.precision);
    instrument
        .try_calculate_notional_value(quantity, price, Some(true))
        .map(|notional| notional.abs())
        .map_err(|e| OrderDeniedReason::NotionalCalculationFailed {
            detail: e.to_string(),
        })
}

fn validation_failed(detail: impl Into<String>) -> OrderDeniedReason {
    OrderDeniedReason::ValidationFailed {
        detail: detail.into(),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::{instruments::stubs::crypto_perpetual_ethusdt, orders::OrderTestBuilder};
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case("4096", Some(4095))]
    #[case("4097", None)]
    #[case("4294967296", None)]
    #[case("4294967297", None)]
    fn test_split_plan_limits_total_slices(
        #[case] total: &str,
        #[case] children: Option<QuantityRaw>,
    ) {
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.size_precision = 0;
        instrument.size_increment = Quantity::from("1");
        instrument.min_quantity = Some(Quantity::from("1"));
        instrument.max_quantity = Some(Quantity::from("1"));
        let instrument = InstrumentAny::CryptoPerpetual(instrument);
        let primary_id = ClientOrderId::from("O-PRIMARY");
        let order = OrderTestBuilder::new(OrderType::Market)
            .instrument_id(instrument.id())
            .client_order_id(primary_id)
            .exec_algorithm_id(ExecAlgorithmId::from("SPLIT"))
            .exec_spawn_id(primary_id)
            .quantity(Quantity::from(total))
            .build();

        let result = SplitPlan::new(&Cache::default(), &instrument, &order);

        if let Some(children) = children {
            assert_eq!(result.unwrap().children, children);
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                "VALIDATION_FAILED: SPLIT allows at most 4096 slices per order",
            );
        }
    }
}
