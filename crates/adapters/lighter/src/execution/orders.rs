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

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use nautilus_common::messages::execution::{CancelAllOrders, CancelOrder, ModifyOrder};
use nautilus_core::params::Params;
use nautilus_model::{
    enums::{ContingencyType, OrderSide, OrderType, TimeInForce},
    events::OrderDeniedReason,
    identifiers::{ClientOrderId, StrategyId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orders::{LIMIT_ORDER_TYPES, Order, OrderAny, STOP_ORDER_TYPES},
    types::{Price, Quantity},
};
use rust_decimal::Decimal;

use super::{
    LOG_TARGET, LighterExecutionClient,
    binary_options::{
        BinaryOptionMarketState, binary_option_submit_denial_reason,
        is_lighter_binary_option_order, validate_binary_option_increments_and_price,
        validate_binary_option_modify_order,
    },
    probes::release_modify_events,
    transactions::{
        BatchOrderPlan, CancelOrderPlan, CreateGroupPlan, CreateOrderPlan, ModifyOrderPlan,
    },
};
use crate::{
    common::{
        credential::Credential,
        enums::{
            LighterGroupingType, LighterProductType, LighterSelfTradeBehaviorMode,
            LighterSelfTradeEqualityMode,
        },
        parse::{parse_price_from_ticks, parse_quantity_from_ticks, quantity_from_decimal},
        symbol::product_type_from_instrument_id,
    },
    config::validate_market_order_slippage_bps,
    signing::tx::{L2TxAttributes, MAX_ORDER_VERSION},
    websocket::dispatch::{
        OrderShapeSnapshot, PendingTerminal, VenueOrderBinding, WsDispatchState,
        derive_binary_option_market_order_price_ticks, derive_market_order_price_ticks,
        nautilus_to_lighter_order_type, nautilus_to_lighter_tif, order_expiry_for, price_to_ticks,
        quantity_to_ticks,
    },
};

const LIGHTER_SUPPORTED_ORDER_TYPES: &[OrderType] = &[
    OrderType::Market,
    OrderType::Limit,
    OrderType::StopMarket,
    OrderType::StopLimit,
    OrderType::MarketIfTouched,
    OrderType::LimitIfTouched,
];

const LIGHTER_SUPPORTED_ORDER_TYPES_DETAIL: &str = "Lighter supports MARKET, LIMIT, STOP_MARKET, STOP_LIMIT, MARKET_IF_TOUCHED, and LIMIT_IF_TOUCHED";

impl LighterExecutionClient {
    // Per-order `params["market_order_slippage_bps"]` overrides the config default.
    fn resolve_slippage_bps(&self, params: Option<&Params>) -> anyhow::Result<u32> {
        let Some(value) = params.and_then(|p| p.get("market_order_slippage_bps")) else {
            return Ok(self.config.market_order_slippage_bps);
        };

        let value = value
            .as_u64()
            .context("Lighter market_order_slippage_bps must be an unsigned integer")?;
        let value =
            u32::try_from(value).context("Lighter market_order_slippage_bps exceeds u32 range")?;
        validate_market_order_slippage_bps(value)?;
        Ok(value)
    }

    pub(super) fn dispatch_create_order_plan(
        &self,
        plan: &CreateOrderPlan,
        credential: &Credential,
    ) -> anyhow::Result<()> {
        let context = self.fanout_dispatch_context(credential)?;
        let prepared = context.sign_create_order(plan)?;
        self.spawn_task("submit_order", async move {
            context.send_create_order(prepared).await;
            Ok(())
        });

        Ok(())
    }

    pub(super) fn prepare_create_order_plan(
        &self,
        order: &OrderAny,
        params: Option<&Params>,
    ) -> anyhow::Result<CreateOrderPlan> {
        let slippage_bps = self.resolve_slippage_bps(params)?;
        let attributes = self.resolve_create_attributes(params)?;
        let instrument_id = order.instrument_id();

        let market_index = self.registry.market_index(&instrument_id).ok_or_else(|| {
            anyhow::anyhow!("no Lighter market_index registered for instrument {instrument_id}")
        })?;

        let instrument = self.core.cache().try_instrument(&instrument_id)?.clone();
        let binary_option_market = is_lighter_binary_option_order(order, Some(&instrument))
            .then(|| self.validate_binary_option_market(&instrument))
            .transpose()?;

        let order_kind = nautilus_to_lighter_order_type(order.order_type())?;

        let tif = nautilus_to_lighter_tif(
            order.order_type(),
            order.time_in_force(),
            order.is_post_only(),
        )?;
        let order_expiry = order_expiry_for(
            order.order_type(),
            &order.time_in_force(),
            order.expire_time(),
            self.clock.get_time_ns(),
            self.config.use_gtd,
        )?;

        let base_amount = quantity_to_ticks(&order.quantity(), instrument.size_precision())?;

        // `quantity_to_ticks` floors sub-precision quantities to 0.
        anyhow::ensure!(
            base_amount > 0,
            "quantity `{}` rounds to 0 ticks at size_precision {}",
            order.quantity(),
            instrument.size_precision(),
        );
        let price_precision = instrument.price_precision();
        let is_buy = matches!(order.order_side(), OrderSide::Buy);

        // Lighter requires `price` on market-style orders as the worst
        // acceptable cap; derive it from far-side quote or trigger.
        let price_ticks = match order.order_type() {
            OrderType::Market => {
                let quote = self
                    .core
                    .cache()
                    .quote(&instrument_id)
                    .copied()
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "no cached quote for {instrument_id}: subscribe to quotes before submitting MARKET orders",
                        )
                    })?;

                let base = if is_buy {
                    quote.ask_price.as_decimal()
                } else {
                    quote.bid_price.as_decimal()
                };

                if let Some(state) = &binary_option_market {
                    derive_binary_option_market_order_price_ticks(
                        base,
                        is_buy,
                        price_precision,
                        slippage_bps,
                        state.settlement_cap,
                    )?
                } else {
                    derive_market_order_price_ticks(base, is_buy, price_precision, slippage_bps)?
                }
            }
            OrderType::StopMarket | OrderType::MarketIfTouched => {
                let trigger = order.trigger_price().ok_or_else(|| {
                    anyhow::anyhow!("{:?} orders require a trigger_price", order.order_type(),)
                })?;

                derive_market_order_price_ticks(
                    trigger.as_decimal(),
                    is_buy,
                    price_precision,
                    slippage_bps,
                )?
            }
            _ => order
                .price()
                .map(|p| price_to_ticks(&p, price_precision))
                .transpose()?
                .unwrap_or(0),
        };

        let trigger_price_ticks = order
            .trigger_price()
            .map(|p| price_to_ticks(&p, price_precision))
            .transpose()?
            .unwrap_or(0);

        // Conditional types: `price_to_ticks` floors sub-tick triggers to 0,
        // which Lighter would then reject.
        if is_lighter_conditional_order(order.order_type()) {
            anyhow::ensure!(
                trigger_price_ticks > 0,
                "trigger_price `{:?}` rounds to 0 ticks at precision {price_precision}",
                order.trigger_price(),
            );
        }

        let own_delay_ms = if let Some(state) = &binary_option_market {
            let limit_price = (order.order_type() == OrderType::Limit)
                .then(|| order.price())
                .flatten();
            validate_binary_option_increments_and_price(
                &instrument,
                order.quantity(),
                limit_price,
                price_ticks,
                state.settlement_cap,
            )?;

            if order.is_post_only() {
                0
            } else {
                state.effective_taker_delay_ms()
            }
        } else {
            0
        };

        validate_order_amount(
            &instrument,
            order.quantity(),
            price_ticks,
            price_precision,
            order.is_reduce_only(),
        )?;

        Ok(CreateOrderPlan {
            command_id: None,
            order: order.clone(),
            market_index,
            base_amount,
            price: price_ticks,
            price_precision,
            size_precision: instrument.size_precision(),
            order_type: order_kind as u8,
            time_in_force: tif as u8,
            trigger_price: trigger_price_ticks,
            order_expiry,
            attributes,
            is_binary_option: binary_option_market.is_some(),
            own_delay_ms,
        })
    }

    fn resolve_create_attributes(&self, params: Option<&Params>) -> anyhow::Result<L2TxAttributes> {
        let mut attributes = integrator_attributes(self.integrator_account_index());

        let behavior = match params.and_then(|p| p.get("self_trade_behavior_mode")) {
            Some(value) => value
                .as_str()
                .context("Lighter self_trade_behavior_mode must be a string")?
                .parse::<LighterSelfTradeBehaviorMode>()
                .context("invalid Lighter self_trade_behavior_mode")?,
            None => LighterSelfTradeBehaviorMode::default(),
        };

        let equality = match params.and_then(|p| p.get("self_trade_equality_mode")) {
            Some(value) => value
                .as_str()
                .context("Lighter self_trade_equality_mode must be a string")?
                .parse::<LighterSelfTradeEqualityMode>()
                .context("invalid Lighter self_trade_equality_mode")?,
            None => LighterSelfTradeEqualityMode::default(),
        };

        attributes.self_trade_behavior_mode = Some(behavior);
        attributes.self_trade_equality_mode = Some(equality);
        attributes.validate()?;
        Ok(attributes)
    }

    pub(super) fn prepare_create_group_plan(
        &self,
        orders: &[OrderAny],
        params: Option<&Params>,
    ) -> anyhow::Result<CreateGroupPlan> {
        {
            let cache = self.core.cache();
            anyhow::ensure!(
                !orders.iter().any(|order| {
                    is_lighter_binary_option_order(order, cache.instrument(&order.instrument_id()))
                }),
                "Lighter binary option markets do not support conditional or linked order groups"
            );
        }

        let (grouping_type, indices) = grouped_order_indices(orders)?;
        let mut plans = Vec::with_capacity(indices.len());

        for index in indices {
            let order = &orders[index];
            let instrument = self
                .core
                .cache()
                .instrument(&order.instrument_id())
                .cloned();

            if let Some(reason) = local_submit_denial_reason(order, instrument.as_ref()) {
                return Err(reason);
            }

            anyhow::ensure!(
                !is_lighter_spot_order(order, instrument.as_ref()),
                "Lighter grouped orders require perpetual markets"
            );
            plans.push(self.prepare_create_order_plan(order, params)?);
        }

        prepare_group_bodies(grouping_type, &mut plans, self.config.use_gtd)?;
        Ok(CreateGroupPlan {
            command_id: None,
            grouping_type,
            orders: plans,
        })
    }

    pub(super) fn dispatch_signed_cancel_order(
        &self,
        cmd: &CancelOrder,
        plan: anyhow::Result<CancelOrderPlan>,
        credential: &Credential,
    ) {
        let context = match self.fanout_dispatch_context(credential) {
            Ok(context) => context,
            Err(e) => {
                log::warn!(target: LOG_TARGET, "Skipping Lighter cancel_order after shutdown began: {e}");
                self.deny_cancel_commands(std::slice::from_ref(cmd), &e);
                return;
            }
        };

        let emit_cancel_rejected = self.can_emit_order_cancel_rejected(&cmd.client_order_id);

        let prepared = match plan.and_then(|plan| context.sign_cancel_order(&plan)) {
            Ok(prepared) => prepared,
            Err(e) => {
                let reason = format!("Lighter cancel_order failed: {e:#}");

                log::warn!(target: LOG_TARGET, "{reason} for {}", cmd.client_order_id);
                self.emitter.emit_order_cancel_denied_event(
                    cmd.strategy_id,
                    cmd.instrument_id,
                    cmd.client_order_id,
                    cmd.venue_order_id,
                    &reason,
                    self.clock.get_time_ns(),
                    Some(cmd.command_id),
                );

                return;
            }
        };

        self.dispatch.register_cancel_command(
            cmd.client_order_id,
            cmd.command_id,
            emit_cancel_rejected,
        );

        self.spawn_task("cancel_order", async move {
            context
                .send_cancel_order(prepared, emit_cancel_rejected)
                .await;
            Ok(())
        });
    }

    pub(super) fn dispatch_cancel_orders(&self, cancels: &[CancelOrder]) -> anyhow::Result<()> {
        let credential = self
            .credential
            .as_ref()
            .ok_or_else(|| {
                anyhow::anyhow!("Lighter execution client cannot cancel without credentials")
            })
            .inspect_err(|e| self.deny_cancel_commands(cancels, e))?;

        if cancels.is_empty() {
            log::debug!(target: LOG_TARGET, "batch_cancel_orders called with empty cancel list");
            return Ok(());
        }

        let context = self
            .fanout_dispatch_context(credential)
            .inspect_err(|e| self.deny_cancel_commands(cancels, e))?;

        let mut plans = Vec::with_capacity(cancels.len());
        let mut failures = Vec::new();

        let command_ids: AHashMap<_, _> = cancels
            .iter()
            .map(|cancel| (cancel.client_order_id, cancel.command_id))
            .collect();

        for cancel in cancels {
            if command_ids
                .get(&cancel.client_order_id)
                .is_some_and(|command_id| *command_id != cancel.command_id)
            {
                let (strategy_id, instrument_id, venue_order_id) =
                    self.core.get_order(&cancel.client_order_id).map_or(
                        (
                            cancel.strategy_id,
                            cancel.instrument_id,
                            cancel.venue_order_id,
                        ),
                        |order| {
                            (
                                order.strategy_id(),
                                order.instrument_id(),
                                order.venue_order_id(),
                            )
                        },
                    );

                self.emitter.emit_order_cancel_denied_event(
                    strategy_id,
                    instrument_id,
                    cancel.client_order_id,
                    venue_order_id,
                    "Duplicate cancel target in batch",
                    self.clock.get_time_ns(),
                    Some(cancel.command_id),
                );
                continue;
            }

            match self.prepare_cancel_order_plan(cancel) {
                Ok(plan) => {
                    let group = self
                        .prepare_oco_cancel_plans(cancel)
                        .unwrap_or_else(|| vec![plan]);
                    plans.extend(group.into_iter().map(|plan| {
                        let emit = self.can_emit_order_cancel_rejected(&plan.client_order_id);
                        (plan, emit)
                    }));
                }
                Err(e) => failures.push((cancel, format!("Lighter cancel_order failed: {e}"))),
            }
        }

        for (plan, _) in &mut plans {
            plan.command_id = command_ids.get(&plan.client_order_id).copied();
        }

        let mut seen = AHashSet::new();
        plans.retain(|(plan, _)| seen.insert(plan.client_order_id));
        for (cancel, reason) in failures {
            if !seen.contains(&cancel.client_order_id) {
                self.emitter.emit_order_cancel_denied_event(
                    cancel.strategy_id,
                    cancel.instrument_id,
                    cancel.client_order_id,
                    cancel.venue_order_id,
                    &reason,
                    self.clock.get_time_ns(),
                    Some(cancel.command_id),
                );
            }
        }

        for (plan, emit) in &plans {
            if let Some(command_id) = plan.command_id {
                self.dispatch
                    .register_cancel_command(plan.client_order_id, command_id, *emit);
            } else {
                self.dispatch.mark_cancel_ambiguous(&plan.client_order_id);
            }
        }

        if plans.is_empty() {
            return Ok(());
        }

        self.spawn_task("batch_cancel_orders", async move {
            context
                .dispatch_batch_plans(
                    plans
                        .into_iter()
                        .map(|(plan, emit)| BatchOrderPlan::Cancel(plan, emit))
                        .collect(),
                )
                .await;
            Ok(())
        });

        Ok(())
    }

    pub(super) fn can_emit_order_cancel_rejected(&self, client_order_id: &ClientOrderId) -> bool {
        self.core
            .cache()
            .order(client_order_id)
            .is_none_or(|order| order.is_pending_cancel())
    }

    pub(super) fn prepare_cancel_order_plan(
        &self,
        cmd: &CancelOrder,
    ) -> anyhow::Result<CancelOrderPlan> {
        anyhow::ensure!(
            !self.cancel_terminal_pending(&cmd.client_order_id),
            "Lighter cannot cancel an order with a confirmed terminal state"
        );

        let market_index = self
            .registry
            .market_index(&cmd.instrument_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no Lighter market_index registered for instrument {}",
                    cmd.instrument_id,
                )
            })?;

        let cache = self.core.cache();
        let order = cache.try_order(&cmd.client_order_id)?;
        let venue_order_id = cmd
            .venue_order_id
            .or_else(|| self.order_venue_id_for_command(&order));

        let venue_index = self.resolve_cancel_index(&order, venue_order_id)?;

        Ok(CancelOrderPlan {
            command_id: Some(cmd.command_id),
            client_order_id: cmd.client_order_id,
            strategy_id: cmd.strategy_id,
            instrument_id: cmd.instrument_id,
            venue_order_id,
            market_index,
            venue_index,
        })
    }

    fn cancel_terminal_pending(&self, cloid: &ClientOrderId) -> bool {
        // An amend outcome can reach the strategy before its terminal hold is installed
        let events = self.dispatch.order_events.lock();
        self.dispatch
            .terminals_pending
            .lock()
            .get(cloid)
            .is_some_and(PendingTerminal::requires_complete_fills)
            || (events
                .get(cloid)
                .and_then(|deferred| deferred.order.as_ref())
                .is_some_and(|order| order.status.is_terminal())
                && !self.dispatch.has_pending_modify(cloid)
                && self
                    .dispatch
                    .order_identity(cloid)
                    .is_some_and(|identity| identity.child_fill_baseline().is_some()))
    }

    pub(super) fn deny_modify_commands(&self, commands: &[ModifyOrder], error: &anyhow::Error) {
        let reason = error.to_string();

        for command in commands {
            self.emitter.emit_order_modify_denied_event(
                command.strategy_id,
                command.instrument_id,
                command.client_order_id,
                command.venue_order_id,
                &reason,
                self.clock.get_time_ns(),
                Some(command.command_id),
            );
        }
    }

    pub(super) fn deny_cancel_commands(&self, commands: &[CancelOrder], error: &anyhow::Error) {
        let reason = error.to_string();

        for command in commands {
            self.emitter.emit_order_cancel_denied_event(
                command.strategy_id,
                command.instrument_id,
                command.client_order_id,
                command.venue_order_id,
                &reason,
                self.clock.get_time_ns(),
                Some(command.command_id),
            );
        }
    }

    pub(super) fn deny_admitted_modify_order(&self, cmd: &ModifyOrder, reason: &str) {
        let mut events = self.dispatch.order_events.lock();
        self.dispatch
            .clear_pending_modify_if_command(&cmd.client_order_id, cmd.command_id);
        self.emitter.emit_order_modify_denied_event(
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.client_order_id,
            cmd.venue_order_id,
            reason,
            self.clock.get_time_ns(),
            Some(cmd.command_id),
        );

        release_modify_events(
            cmd.client_order_id,
            &self.dispatch,
            &self.emitter,
            &mut events,
        );
    }

    pub(super) fn dispatch_signed_modify_order(&self, cmd: &ModifyOrder, credential: &Credential) {
        let context = match self.fanout_dispatch_context(credential) {
            Ok(context) => context,
            Err(e) => {
                log::warn!(target: LOG_TARGET, "Lighter modify probe unavailable: {e}");
                self.deny_modify_commands(std::slice::from_ref(cmd), &e);
                return;
            }
        };

        if !self.admit_modify_order(cmd) {
            return;
        }

        let prepared = match self
            .prepare_modify_order_plan(cmd)
            .and_then(|mut plan| context.sign_prepared_modify_plan(&mut plan))
        {
            Ok(prepared) => prepared,
            Err(e) => {
                let reason = format!("Lighter modify_order failed: {e:#}");
                log::warn!(target: LOG_TARGET, "{reason} for {}", cmd.client_order_id);
                self.deny_admitted_modify_order(cmd, &reason);
                return;
            }
        };

        self.spawn_task("modify_order", async move {
            context.send_modify_order(prepared).await;
            Ok(())
        });
    }

    pub(super) fn admit_modify_order(&self, cmd: &ModifyOrder) -> bool {
        let _events = self.dispatch.order_events.lock();

        let terminal_pending = self
            .dispatch
            .terminals_pending
            .lock()
            .contains_key(&cmd.client_order_id);

        let identity = self.dispatch.order_identity(&cmd.client_order_id);

        let publication_pending = identity.as_ref().is_some_and(|identity| {
            identity.publication_pending(self.core.cache().order(&cmd.client_order_id).as_deref())
        });

        if !terminal_pending && !publication_pending && self.dispatch.set_pending_modify_action(cmd)
        {
            if identity.is_none() {
                let cache = self.core.cache();
                if let Some(order) = cache.order_ref(&cmd.client_order_id)
                    && let Some(venue_order_id) = cmd
                        .venue_order_id
                        .or_else(|| self.order_venue_id_for_command(&order))
                {
                    self.bind_cached_order_venue_id(&order, venue_order_id);
                }
            }

            return true;
        }

        let reason = if terminal_pending {
            "Lighter cannot modify an order with a confirmed terminal state"
        } else {
            "Lighter permits one unresolved modification per order; wait for its update or rejection"
        };

        self.emitter.emit_order_modify_denied_event(
            cmd.strategy_id,
            cmd.instrument_id,
            cmd.client_order_id,
            cmd.venue_order_id,
            reason,
            self.clock.get_time_ns(),
            Some(cmd.command_id),
        );
        false
    }

    pub(super) fn prepare_modify_order_plan(
        &self,
        cmd: &ModifyOrder,
    ) -> anyhow::Result<ModifyOrderPlan> {
        let order_version = resolve_order_version(cmd.params.as_ref())?;

        let market_index = self
            .registry
            .market_index(&cmd.instrument_id)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "no Lighter market_index registered for instrument {}",
                    cmd.instrument_id,
                )
            })?;

        let order = self.core.cache().try_order_owned(&cmd.client_order_id)?;
        let voi = cmd
            .venue_order_id
            .or_else(|| self.order_venue_id_for_command(&order))
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "cannot modify Lighter order {}: venue order_id not yet known \
                     (await OrderAccepted before issuing modify)",
                    cmd.client_order_id,
                )
            })?;

        let venue_index: i64 = voi
            .as_str()
            .parse()
            .with_context(|| format!("Lighter venue_order_id `{voi}` is not an integer index"))?;

        let instrument = self
            .core
            .cache()
            .try_instrument(&cmd.instrument_id)?
            .clone();

        let binary_option_market = if is_lighter_binary_option_order(&order, Some(&instrument)) {
            validate_binary_option_modify_order(&order, cmd)?;
            Some(self.validate_binary_option_market(&instrument)?)
        } else {
            None
        };

        let new_qty = cmd.quantity.unwrap_or(order.quantity());
        anyhow::ensure!(
            !(order.parent_order_id().is_some()
                && self
                    .dispatch
                    .snapshot_for(&cmd.client_order_id)
                    .is_some_and(|shape| shape.quantity.is_zero())),
            "Lighter cannot modify an OTO child while it waits for parent execution"
        );

        if order.parent_order_id().is_some() || order_version.is_some() {
            let bound = self
                .dispatch
                .order_identity(&cmd.client_order_id)
                .and_then(|identity| identity.venue_order_id());

            let expected = bound.or_else(|| {
                order.venue_order_id().filter(|_| {
                    order.account_id() == Some(self.core.account_id)
                        && (order_version.is_none()
                            || (!order.strategy_id().is_external() && !order.is_closed()))
                })
            });

            anyhow::ensure!(
                expected == Some(voi) && order.instrument_id() == cmd.instrument_id,
                "Lighter modify does not match the known {}order",
                if order.parent_order_id().is_some() {
                    "child "
                } else {
                    ""
                },
            );
        }

        let price_precision = instrument.price_precision();
        let new_trigger = cmd.trigger_price.or(order.trigger_price());
        let triggered = order.is_triggered() == Some(true)
            || self.dispatch.triggered_was_emitted(&cmd.client_order_id);
        anyhow::ensure!(
            !triggered || cmd.trigger_price.is_none(),
            "Lighter cannot modify a trigger price after the order has triggered"
        );

        // Market-style stops carry no limit price; Lighter still needs a worst-
        // acceptable `price` cap, derived from the trigger and slippage like submit.
        let (new_limit_price, price_ticks) = match order.order_type() {
            OrderType::StopMarket | OrderType::MarketIfTouched => {
                let trigger = new_trigger.ok_or_else(|| {
                    anyhow::anyhow!("{:?} orders require a trigger_price", order.order_type())
                })?;

                let is_buy = matches!(order.order_side(), OrderSide::Buy);
                let slippage_bps = self.resolve_slippage_bps(cmd.params.as_ref())?;

                (
                    None,
                    derive_market_order_price_ticks(
                        trigger.as_decimal(),
                        is_buy,
                        price_precision,
                        slippage_bps,
                    )?,
                )
            }
            _ => {
                let new_price = cmd.price.or(order.price()).ok_or_else(|| {
                    anyhow::anyhow!("modify_order requires a price (none on order or command)")
                })?;

                (
                    Some(new_price),
                    price_to_ticks(&new_price, price_precision)?,
                )
            }
        };

        let base_amount = quantity_to_ticks(&new_qty, instrument.size_precision())?;
        anyhow::ensure!(
            base_amount > 0,
            "quantity `{new_qty}` rounds to 0 ticks at size_precision {}",
            instrument.size_precision(),
        );

        // Lighter amendments retain previously netted amounts in their initial size
        let reduced_qty = self
            .dispatch
            .order_identity(&cmd.client_order_id)
            .map_or(Decimal::ZERO, |identity| identity.reduced_qty());
        let reduced_qty = quantity_from_decimal(reduced_qty, instrument.size_precision())?;
        let reduced_amount = quantity_to_ticks(&reduced_qty, instrument.size_precision())?;
        let base_amount = base_amount
            .checked_add(reduced_amount)
            .context("Lighter modified quantity overflow")?;

        let trigger_price_ticks = match new_trigger.filter(|_| !triggered) {
            Some(trigger) if !trigger.is_zero() => price_to_ticks(&trigger, price_precision)?,
            _ => 0,
        };

        if !triggered && is_lighter_conditional_order(order.order_type()) {
            anyhow::ensure!(
                trigger_price_ticks > 0,
                "trigger_price `{new_trigger:?}` rounds to 0 ticks at precision {price_precision}",
            );
        }

        validate_modify_order_amount(
            &instrument,
            binary_option_market.as_ref(),
            new_qty,
            new_limit_price,
            price_ticks,
            price_precision,
            base_amount,
            reduced_amount,
            order.is_reduce_only(),
        )?;
        let own_delay_ms = binary_option_market
            .as_ref()
            .map_or(0, BinaryOptionMarketState::effective_taker_delay_ms);
        self.dispatch.set_pending_modify_shape(
            cmd,
            OrderShapeSnapshot {
                quantity: parse_quantity_from_ticks(base_amount, instrument.size_precision())?,
                price: LIMIT_ORDER_TYPES
                    .contains(&order.order_type())
                    .then(|| parse_price_from_ticks(price_ticks, price_precision))
                    .transpose()?,
                trigger_price: STOP_ORDER_TYPES
                    .contains(&order.order_type())
                    .then(|| {
                        if triggered {
                            Ok(None)
                        } else {
                            parse_price_from_ticks(trigger_price_ticks, price_precision).map(Some)
                        }
                    })
                    .transpose()?
                    .flatten(),
            },
            order_version,
        );

        let new_leaves_qty =
            (new_qty.as_decimal() - order.filled_qty().as_decimal()).max(Decimal::ZERO);
        let current_leaves_qty = order.leaves_qty().as_decimal();
        let current_price = order.price().map(|p| p.as_decimal());
        let order_side = order.order_side();
        let reduce_only = order.is_reduce_only();
        if order_version.is_some() {
            self.dispatch.seed_order_restoration(order);
        }

        Ok(ModifyOrderPlan {
            command_id: cmd.command_id,
            client_order_id: cmd.client_order_id,
            strategy_id: cmd.strategy_id,
            instrument_id: cmd.instrument_id,
            venue_order_id: Some(voi),
            order_side,
            reduce_only,
            market_index,
            venue_index,
            base_amount,
            reduced_amount,
            current_leaves_qty,
            current_price,
            new_qty,
            new_leaves_qty,
            new_limit_price,
            price: price_ticks,
            price_precision,
            size_precision: instrument.size_precision(),
            trigger_price: trigger_price_ticks,
            order_version,
            is_binary_option: binary_option_market.is_some(),
            own_delay_ms,
        })
    }

    fn order_venue_id_for_command(&self, order: &OrderAny) -> Option<VenueOrderId> {
        let cloid = order.client_order_id();
        let mapped = self.dispatch.lookup_venue_order_id(&cloid)?;
        let confirmed = self
            .dispatch
            .order_identity(&cloid)
            .and_then(|identity| identity.venue_order_id())
            .or_else(|| order.venue_order_id());

        Some(confirmed.unwrap_or(mapped))
    }

    fn resolve_cancel_index(
        &self,
        order: &OrderAny,
        venue_order_id: Option<VenueOrderId>,
    ) -> anyhow::Result<i64> {
        if let Some(venue_order_id) = venue_order_id {
            let index = venue_order_id.as_str().parse().with_context(|| {
                format!("Lighter venue_order_id `{venue_order_id}` is not an integer index")
            })?;

            let _events = self.dispatch.order_events.lock();
            self.bind_cached_order_venue_id(order, venue_order_id);
            return Ok(index);
        }

        let client_order_id = order.client_order_id();
        let oco_peer_ids = order
            .linked_order_ids()
            .filter(|_| order.contingency_type() == Some(ContingencyType::Oco))
            .unwrap_or_default();

        // Lighter accepts the registered client index before the venue ID arrives,
        // but an unsent group cannot cancel its OCO peer with this leg.
        let identity = self
            .dispatch
            .order_identities
            .get(&client_order_id)
            .map(|entry| entry.value().clone());

        identity
            .filter(|identity| {
                oco_peer_ids.iter().all(|peer_id| {
                    self.dispatch
                        .order_identity(peer_id)
                        .is_some_and(|peer| peer.shares_submission(identity))
                })
            })
            .map(|identity| identity.client_order_index)
            .with_context(|| {
                format!(
                    "cannot cancel Lighter order {client_order_id}: no venue order ID or usable client order index",
                )
            })
    }

    fn bind_cached_order_venue_id(&self, order: &OrderAny, venue_order_id: VenueOrderId) {
        let cloid = order.client_order_id();

        if order.venue_order_id() == Some(venue_order_id)
            && order.account_id() == Some(self.core.account_id)
            && !order.is_closed()
            && self.dispatch.order_identity(&cloid).is_none()
        {
            self.dispatch
                .venue_id_map
                .insert(cloid, VenueOrderBinding::Local(venue_order_id));
        }
    }
}

pub(super) fn integrator_attributes(integrator_account_index: Option<u64>) -> L2TxAttributes {
    integrator_account_index.map_or_else(L2TxAttributes::default, |integrator_account_index| {
        L2TxAttributes {
            integrator_account_index,
            ..Default::default()
        }
    })
}

fn resolve_order_version(params: Option<&Params>) -> anyhow::Result<Option<u64>> {
    let Some(value) = params.and_then(|params| params.get("order_version")) else {
        return Ok(None);
    };

    let version = value
        .as_u64()
        .filter(|version| (1..=MAX_ORDER_VERSION).contains(version))
        .with_context(|| {
            format!("Lighter order_version must be an integer in [1, {MAX_ORDER_VERSION}]")
        })?;

    Ok(Some(version))
}

impl LighterExecutionClient {
    pub(super) fn prepare_oco_cancel_plans(
        &self,
        cmd: &CancelOrder,
    ) -> Option<Vec<CancelOrderPlan>> {
        let cache = self.core.cache();
        let order = cache.order(&cmd.client_order_id)?;
        if order.contingency_type() != Some(ContingencyType::Oco) || order.is_closed() {
            return None;
        }

        let [peer_id] = order.linked_order_ids()? else {
            return None;
        };

        if *peer_id == order.client_order_id() {
            return None;
        }

        let peer = cache.order(peer_id)?;

        // An unapplied `OrderSubmitted` leaves the peer without an account
        let peer_account_differs = peer
            .account_id()
            .is_some_and(|account_id| account_id != self.core.account_id);

        if peer.is_closed()
            || self.cancel_terminal_pending(peer_id)
            || peer.instrument_id() != order.instrument_id()
            || peer.strategy_id() != order.strategy_id()
            || peer_account_differs
            || validate_oco_links(&order, &peer, order.parent_order_id()).is_err()
        {
            return None;
        }

        let original = self.prepare_cancel_order_plan(cmd).ok()?;

        let expected_venue = order.venue_order_id().or_else(|| {
            self.dispatch
                .lookup_venue_order_id(&order.client_order_id())
        });

        // Acceptance can bind the venue ID after the plan targets the client index
        if original.venue_order_id.is_some() && original.venue_order_id != expected_venue {
            return None;
        }

        let venue_order_id = peer.venue_order_id().or_else(|| {
            self.dispatch
                .order_identity(peer_id)
                .and_then(|identity| identity.venue_order_id())
        });

        let market_index = self.registry.market_index(&peer.instrument_id())?;

        let venue_index = self.resolve_cancel_index(&peer, venue_order_id).ok()?;

        Some(vec![
            original,
            CancelOrderPlan {
                command_id: None,
                client_order_id: *peer_id,
                strategy_id: peer.strategy_id(),
                instrument_id: peer.instrument_id(),
                venue_order_id,
                market_index,
                venue_index,
            },
        ])
    }
}

pub(super) fn bind_modify_target(
    dispatch: &WsDispatchState,
    plan: &ModifyOrderPlan,
) -> anyhow::Result<()> {
    if let Some(identity) = dispatch.order_identity(&plan.client_order_id)
        && identity.child_fill_baseline().is_some()
    {
        anyhow::ensure!(
            plan.venue_order_id
                .is_some_and(|venue| identity.bind_confirmed_venue_order_id(venue)),
            "Lighter modify does not match the known child order",
        );
    }

    Ok(())
}

pub(super) fn grouped_submit_denial_reason(error: &anyhow::Error) -> String {
    match error.downcast_ref::<OrderDeniedReason>() {
        Some(OrderDeniedReason::UnsupportedOrderType { .. }) | None => {
            OrderDeniedReason::UnsupportedOrderList {
                detail: format!("Lighter grouped submit failed: {error}"),
            }
            .to_string()
        }
        Some(reason) => reason.to_string(),
    }
}

pub(super) fn local_submit_denial_reason(
    order: &OrderAny,
    instrument: Option<&InstrumentAny>,
) -> Option<anyhow::Error> {
    if instrument.is_none() {
        return Some(anyhow::anyhow!(
            OrderDeniedReason::InstrumentNotFound {
                instrument_id: order.instrument_id(),
            }
            .to_string(),
        ));
    }

    if !is_lighter_supported_order_type(order.order_type()) {
        return Some(unsupported_order_type_denial(
            order.order_type(),
            LIGHTER_SUPPORTED_ORDER_TYPES_DETAIL,
        ));
    }

    if is_lighter_limit_style_order(order.order_type()) && order.price().is_none() {
        return Some(anyhow::anyhow!(
            OrderDeniedReason::ValidationFailed {
                detail: "Lighter limit-style orders require a limit price".to_string(),
            }
            .to_string(),
        ));
    }

    if order.is_quote_quantity() {
        return Some(anyhow::anyhow!(
            OrderDeniedReason::unsupported_quote_quantity()
        ));
    }

    if order.display_qty().is_some() {
        return Some(anyhow::anyhow!(
            OrderDeniedReason::ValidationFailed {
                detail: "Lighter orders do not support display_qty iceberg instructions"
                    .to_string(),
            }
            .to_string(),
        ));
    }

    if is_lighter_spot_order(order, instrument) && is_lighter_conditional_order(order.order_type())
    {
        return Some(unsupported_order_type_denial(
            order.order_type(),
            "Lighter spot markets do not support conditional orders",
        ));
    }

    if is_lighter_binary_option_order(order, instrument)
        && let Some(reason) = binary_option_submit_denial_reason(order)
    {
        return Some(reason);
    }

    nautilus_to_lighter_tif(
        order.order_type(),
        order.time_in_force(),
        order.is_post_only(),
    )
    .err()
    .map(|e| {
        let denied = OrderDeniedReason::UnsupportedTimeInForce(order.time_in_force());
        anyhow::anyhow!("{denied}; {e}")
    })
}

pub(super) fn unsupported_order_type_denial(order_type: OrderType, detail: &str) -> anyhow::Error {
    let reason = OrderDeniedReason::UnsupportedOrderType { order_type };
    let message = format!("{reason}; {detail}");
    anyhow::Error::new(reason).context(message)
}

pub(super) fn is_grouped_order(order: &OrderAny) -> bool {
    order.contingency_type().is_some() || order.parent_order_id().is_some()
}

fn grouped_order_indices(orders: &[OrderAny]) -> anyhow::Result<(LighterGroupingType, Vec<usize>)> {
    anyhow::ensure!(
        (2..=3).contains(&orders.len()),
        "Lighter groups require two or three orders"
    );
    let first = &orders[0];
    anyhow::ensure!(
        orders
            .iter()
            .enumerate()
            .all(|(index, order)| orders[..index]
                .iter()
                .all(|other| other.client_order_id() != order.client_order_id())),
        "Lighter groups require unique client order IDs"
    );
    anyhow::ensure!(
        orders.iter().all(|order| !order.is_closed()
            && order.instrument_id() == first.instrument_id()
            && order.strategy_id() == first.strategy_id()
            && order.order_list_id() == first.order_list_id()),
        "Lighter groups require open orders from one instrument, strategy, and order list"
    );
    anyhow::ensure!(
        !orders
            .iter()
            .any(|order| order.contingency_type() == Some(ContingencyType::Ouo)),
        "Lighter native groups do not support Nautilus OUO quantity updates"
    );

    let parents: Vec<_> = orders
        .iter()
        .enumerate()
        .filter(|(_, order)| {
            order.contingency_type() == Some(ContingencyType::Oto)
                && order.parent_order_id().is_none()
        })
        .map(|(index, _)| index)
        .collect();

    if parents.is_empty() {
        anyhow::ensure!(
            orders.len() == 2,
            "Lighter OCO requires exactly two siblings"
        );
        validate_oco_links(&orders[0], &orders[1], None)?;
        return Ok((LighterGroupingType::OneCancelsTheOther, vec![0, 1]));
    }

    anyhow::ensure!(
        parents.len() == 1,
        "Lighter OTO groups require exactly one parent"
    );
    let parent_index = parents[0];
    let parent = &orders[parent_index];
    anyhow::ensure!(
        matches!(parent.order_type(), OrderType::Market | OrderType::Limit),
        "Lighter OTO parents must be MARKET or LIMIT orders"
    );
    let children: Vec<_> = orders
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != parent_index)
        .collect();
    let child_ids: Vec<_> = children
        .iter()
        .map(|(_, order)| order.client_order_id())
        .collect();
    let links = parent
        .linked_order_ids()
        .context("Lighter OTO parent requires linked children")?;
    anyhow::ensure!(
        links.len() == child_ids.len() && child_ids.iter().all(|id| links.contains(id)),
        "Lighter OTO parent links must identify every child exactly once"
    );
    anyhow::ensure!(
        children
            .iter()
            .all(|(_, order)| order.parent_order_id() == Some(parent.client_order_id())),
        "Lighter OTO children must reference their parent"
    );

    let grouping_type = if children.len() == 1 {
        anyhow::ensure!(
            children[0].1.contingency_type().is_none()
                && children[0].1.linked_order_ids().is_none(),
            "Lighter OTO child must not have a sibling contingency"
        );
        LighterGroupingType::OneTriggersTheOther
    } else {
        validate_oco_links(children[0].1, children[1].1, Some(parent.client_order_id()))?;
        LighterGroupingType::OneTriggersOneCancelsTheOther
    };

    Ok((
        grouping_type,
        std::iter::once(parent_index)
            .chain(children.iter().map(|(index, _)| *index))
            .collect(),
    ))
}

fn validate_oco_links(
    first: &OrderAny,
    second: &OrderAny,
    parent: Option<ClientOrderId>,
) -> anyhow::Result<()> {
    let orders = [first, second];
    for (index, order) in orders.iter().enumerate() {
        anyhow::ensure!(
            order.contingency_type() == Some(ContingencyType::Oco)
                && order.parent_order_id() == parent,
            "Lighter OCO siblings must have matching OCO relationships"
        );
        anyhow::ensure!(
            order
                .linked_order_ids()
                .is_some_and(|links| links == [orders[1 - index].client_order_id()]),
            "Lighter OCO siblings must link only to each other"
        );
    }

    Ok(())
}

fn prepare_group_bodies(
    grouping_type: LighterGroupingType,
    plans: &mut [CreateOrderPlan],
    use_gtd: bool,
) -> anyhow::Result<()> {
    let has_parent = grouping_type != LighterGroupingType::OneCancelsTheOther;
    let parent_quantity = plans[0].order.quantity();
    let child_start = usize::from(has_parent);

    let mut fallback_legs = plans.iter_mut().filter(|plan| {
        plan.order_expiry != 0
            && match plan.order.time_in_force() {
                TimeInForce::Day => false,
                TimeInForce::Gtd => !use_gtd,
                _ => true,
            }
    });

    if let Some(first) = fallback_legs.next() {
        for leg in fallback_legs {
            leg.order_expiry = first.order_expiry;
        }
    }

    let expiry = plans[child_start].order_expiry;
    let parent_side = plans[0].order.order_side();

    for child in &mut plans[child_start..] {
        anyhow::ensure!(
            is_lighter_conditional_order(child.order.order_type()) && child.order.is_reduce_only(),
            "Lighter group children require reduce-only SL/TP orders"
        );
        anyhow::ensure!(
            child.order.quantity() == parent_quantity,
            "Lighter group quantities must match before parent-fill sizing"
        );
        anyhow::ensure!(
            (child.order.order_side() != parent_side) == has_parent,
            "Lighter OTO children must oppose their parent; OCO siblings must have the same side"
        );
        anyhow::ensure!(
            child.order_expiry == expiry && expiry != 0,
            "Lighter group children require matching nonzero expiries"
        );

        if has_parent {
            child.base_amount = 0;
        }
    }

    anyhow::ensure!(
        plans[0].order_expiry == 0 || plans[0].order_expiry == expiry,
        "Lighter parent and child expiries must match"
    );

    if plans.len() - child_start == 2 {
        let stop_count = plans[child_start..]
            .iter()
            .filter(|plan| {
                matches!(
                    plan.order.order_type(),
                    OrderType::StopMarket | OrderType::StopLimit
                )
            })
            .count();

        anyhow::ensure!(
            stop_count == 1,
            "Lighter OCO requires one stop-loss and one take-profit"
        );
    }

    Ok(())
}

fn is_lighter_spot_order(order: &OrderAny, instrument: Option<&InstrumentAny>) -> bool {
    instrument.is_some_and(|instrument| matches!(instrument, InstrumentAny::CurrencyPair(_)))
        || product_type_from_instrument_id(&order.instrument_id()) == Some(LighterProductType::Spot)
}

fn is_lighter_supported_order_type(order_type: OrderType) -> bool {
    LIGHTER_SUPPORTED_ORDER_TYPES.contains(&order_type)
}

fn is_lighter_limit_style_order(order_type: OrderType) -> bool {
    matches!(
        order_type,
        OrderType::Limit | OrderType::StopLimit | OrderType::LimitIfTouched
    )
}

fn is_lighter_conditional_order(order_type: OrderType) -> bool {
    matches!(
        order_type,
        OrderType::StopMarket
            | OrderType::StopLimit
            | OrderType::MarketIfTouched
            | OrderType::LimitIfTouched
    )
}

pub(super) fn cancel_order_from_cancel_all(
    cmd: &CancelAllOrders,
    client_order_id: ClientOrderId,
    strategy_id: StrategyId,
) -> CancelOrder {
    CancelOrder {
        trader_id: cmd.trader_id,
        client_id: cmd.client_id,
        strategy_id,
        instrument_id: cmd.instrument_id,
        client_order_id,
        venue_order_id: None,
        command_id: cmd.causation_id.unwrap_or(cmd.command_id),
        ts_init: cmd.ts_init,
        params: cmd.params.clone(),
        correlation_id: cmd.correlation_id,
        causation_id: cmd.causation_id,
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "modify amount validation aggregates binary option bounds and STP-adjusted totals"
)]
pub(super) fn validate_modify_order_amount(
    instrument: &InstrumentAny,
    binary_option_market: Option<&BinaryOptionMarketState>,
    new_qty: Quantity,
    new_limit_price: Option<Price>,
    price_ticks: u32,
    price_precision: u8,
    base_amount: i64,
    reduced_amount: i64,
    reduce_only: bool,
) -> anyhow::Result<()> {
    if let Some(state) = binary_option_market {
        validate_binary_option_increments_and_price(
            instrument,
            new_qty,
            new_limit_price,
            price_ticks,
            state.settlement_cap,
        )?;
    }

    validate_order_amount(
        instrument,
        new_qty,
        price_ticks,
        price_precision,
        reduce_only,
    )?;
    if binary_option_market.is_some() && reduced_amount > 0 {
        let effective_qty = parse_quantity_from_ticks(base_amount, instrument.size_precision())?;
        validate_order_max_notional(instrument, effective_qty, price_ticks, price_precision)?;
    }

    Ok(())
}

pub(super) fn validate_order_amount(
    instrument: &InstrumentAny,
    quantity: Quantity,
    price_ticks: u32,
    price_precision: u8,
    reduce_only: bool,
) -> anyhow::Result<()> {
    if !reduce_only {
        if let Some(min_quantity) = instrument.min_quantity() {
            anyhow::ensure!(
                quantity >= min_quantity,
                "quantity `{quantity}` below Lighter min_base_amount `{min_quantity}` for {}",
                instrument.id(),
            );
        }

        if let Some(min_notional) = instrument.min_notional() {
            let price = decimal_from_ticks(price_ticks, price_precision);
            let notional = quantity.as_decimal() * price;
            anyhow::ensure!(
                notional >= min_notional.as_decimal(),
                "order notional `{notional}` below Lighter min_quote_amount `{}` for {}",
                min_notional.as_decimal(),
                instrument.id(),
            );
        }
    }

    if matches!(instrument, InstrumentAny::BinaryOption(_)) {
        if let Some(max_quantity) = instrument.max_quantity() {
            anyhow::ensure!(
                quantity <= max_quantity,
                "quantity `{quantity}` exceeds Lighter max_quantity `{max_quantity}` for {}",
                instrument.id(),
            );
        }

        validate_order_max_notional(instrument, quantity, price_ticks, price_precision)?;
    }

    Ok(())
}

fn validate_order_max_notional(
    instrument: &InstrumentAny,
    quantity: Quantity,
    price_ticks: u32,
    price_precision: u8,
) -> anyhow::Result<()> {
    if let Some(max_notional) = instrument.max_notional()
        && max_notional.as_decimal() > Decimal::ZERO
    {
        let price = decimal_from_ticks(price_ticks, price_precision);
        let notional = quantity.as_decimal() * price;
        anyhow::ensure!(
            notional <= max_notional.as_decimal(),
            "order notional `{notional}` exceeds Lighter order_quote_limit `{}` for {}",
            max_notional.as_decimal(),
            instrument.id(),
        );
    }

    Ok(())
}

pub(super) fn decimal_from_ticks(ticks: u32, decimals: u8) -> Decimal {
    Decimal::from(ticks) / Decimal::from(10_i64.pow(u32::from(decimals)))
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc, sync::atomic::Ordering, time::Duration};

    use ahash::AHashSet;
    use nautilus_common::{
        cache::Cache,
        clients::ExecutionClient,
        factories::OrderFactory,
        messages::{
            ExecutionEvent,
            execution::{
                BatchCancelOrders, BatchModifyOrders, CancelAllOrders, CancelOrder, ModifyOrder,
                SubmitOrder,
            },
        },
        testing::wait_until_async,
    };
    use nautilus_core::{UUID4, UnixNanos, params::Params, time::AtomicTime};
    use nautilus_model::{
        data::QuoteTick,
        enums::{ContingencyType, OrderSide, OrderStatus, OrderType, TimeInForce},
        events::{OrderEventAny, OrderPendingCancel},
        identifiers::{
            AccountId, ClientOrderId, InstrumentId, OrderListId, StrategyId, Symbol, VenueOrderId,
        },
        instruments::{CryptoPerpetual, CurrencyPair, InstrumentAny},
        orders::{LimitOrder, Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
        types::{Currency, Money, Price, Quantity},
    };
    use rstest::rstest;
    use tokio_util::sync::CancellationToken;

    use super::{
        super::{
            LighterExecutionClient,
            fixtures::{
                TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, TEST_DAY_EXPIRY_MS,
                TEST_DAY_SUBMISSION_MS, TEST_MARKET_INDEX, TEST_NEXT_NONCE, account_id,
                apply_pending_cancel, assert_nonce_reusable, cache_accepted_order, cache_order,
                cache_pending_cancel_order, child_modify_command, child_report_replay, client_id,
                create_execution_client, create_execution_client_with_config, dispatcher_rig,
                dispatcher_test_order, recv_order_event, register_test_instrument,
                spawn_next_nonce_server, strategy_id, submit_order_list_command, test_config,
                test_config_with_use_gtd, test_limit_order, test_limit_order_with,
                test_native_group, test_order_factory, trader_id, wait_for_spawned_tasks,
                wait_for_unacknowledged_sends,
            },
            transactions::{BATCH_ACK_TIMEOUT, BatchOrderPlan, NONCE_CONNECTION_EPOCH_UNAVAILABLE},
        },
        LIGHTER_SUPPORTED_ORDER_TYPES_DETAIL, cancel_order_from_cancel_all, integrator_attributes,
        unsupported_order_type_denial, validate_modify_order_amount, validate_order_amount,
    };
    use crate::{
        common::{
            consts::{
                LIGHTER_MAX_BATCH_TX, LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX,
                LIGHTER_ROBINHOOD_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX, LIGHTER_VENUE,
            },
            enums::{
                LighterDeployment, LighterEnvironment, LighterGroupingType, LighterOrderStatus,
                LighterProductType, LighterSelfTradeBehaviorMode, LighterSelfTradeEqualityMode,
                LighterTimeInForce, LighterTxType,
            },
        },
        config::LighterExecutionClientConfig,
        signing::tx::L2TxAttributes,
        websocket::{
            dispatch::{
                OrderShapeSnapshot, PendingOrderAction, PendingSendTxKind, VenueOrderBinding,
                WsDispatchState,
            },
            messages::TX_BATCH_ID_PREFIX,
        },
    };

    #[rstest]
    fn unsupported_order_type_reason_keeps_lighter_capabilities() {
        assert_eq!(
            unsupported_order_type_denial(
                OrderType::MarketToLimit,
                LIGHTER_SUPPORTED_ORDER_TYPES_DETAIL,
            )
            .to_string(),
            "UNSUPPORTED_ORDER_TYPE: MARKET_TO_LIMIT; Lighter supports MARKET, LIMIT, STOP_MARKET, STOP_LIMIT, MARKET_IF_TOUCHED, and LIMIT_IF_TOUCHED",
        );
    }

    fn test_contingent_limit_order(
        instrument_id: InstrumentId,
        client_order_id: &str,
        order_list_id: &str,
        linked_order_id: &str,
    ) -> OrderAny {
        OrderAny::Limit(LimitOrder::new(
            trader_id(),
            strategy_id(),
            instrument_id,
            ClientOrderId::from(client_order_id),
            OrderSide::Buy,
            Quantity::from("0.1000"),
            Price::from("2361.31"),
            TimeInForce::Gtc,
            None,
            false,
            false,
            false,
            None,
            None,
            None,
            Some(ContingencyType::Oco),
            Some(OrderListId::from(order_list_id)),
            Some(vec![ClientOrderId::from(linked_order_id)]),
            None,
            None,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::default(),
        ))
    }

    async fn assert_modify_denied_reason(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<ExecutionEvent>,
        reason_part: &str,
    ) {
        match recv_order_event(rx).await {
            OrderEventAny::ModifyDenied(event) => {
                assert!(
                    event.reason.contains(reason_part),
                    "expected modify denial containing `{reason_part}`, was `{}`",
                    event.reason,
                );
            }
            event => panic!("expected modify denied event, was {event:?}"),
        }
    }

    #[rstest]
    #[case::gtc_buy("gtc_buy", true)]
    #[case::gtc_sell("gtc_sell", true)]
    #[case::native_gtd("native_gtd", true)]
    #[case::managed_gtd_short_expiry("managed_gtd_short_expiry", false)]
    #[case::reduce_only_sell("reduce_only_sell", true)]
    #[case::quoted_market_buy("quoted_market_buy", true)]
    #[case::quoted_market_sell("quoted_market_sell", true)]
    #[case::quoted_market_buy_zero_slippage("quoted_market_buy_zero_slippage", true)]
    #[case::stop_market_sell("stop_market_sell", true)]
    #[tokio::test]
    async fn submit_order_send_failure_emits_submitted_then_rejected_and_rolls_back(
        #[case] variant: &str,
        #[case] use_gtd: bool,
    ) {
        let (client, cache, mut rx) =
            create_execution_client_with_config(test_config_with_use_gtd(use_gtd));
        let instrument_id = register_test_instrument(&client, &cache);
        let now_ns = client.clock.get_time_ns().as_u64();

        if variant.starts_with("quoted_market_") || variant == "stop_market_sell" {
            cache
                .borrow_mut()
                .add_quote(QuoteTick::new(
                    instrument_id,
                    Price::from("2360.00"),
                    Price::from("2362.00"),
                    Quantity::from("1.0000"),
                    Quantity::from("1.0000"),
                    UnixNanos::from(now_ns),
                    UnixNanos::from(now_ns),
                ))
                .unwrap();
        }

        let cloid = ClientOrderId::from(format!("O-SUBMIT-FAIL-{variant}").as_str());

        let order = match variant {
            "gtc_buy" => OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_id)
                .client_order_id(cloid)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("0.1000"))
                .price(Price::from("2360.00"))
                .time_in_force(TimeInForce::Gtc)
                .build(),
            "gtc_sell" => OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_id)
                .client_order_id(cloid)
                .side(OrderSide::Sell)
                .quantity(Quantity::from("0.1000"))
                .price(Price::from("2362.00"))
                .time_in_force(TimeInForce::Gtc)
                .build(),
            "native_gtd" => OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_id)
                .client_order_id(cloid)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("0.1000"))
                .price(Price::from("2360.00"))
                .time_in_force(TimeInForce::Gtd)
                .expire_time(UnixNanos::from(now_ns + 600_000_000_000))
                .build(),
            "managed_gtd_short_expiry" => OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_id)
                .client_order_id(cloid)
                .side(OrderSide::Buy)
                .quantity(Quantity::from("0.1000"))
                .price(Price::from("2360.00"))
                .time_in_force(TimeInForce::Gtd)
                .expire_time(UnixNanos::from(now_ns + 60_000_000_000))
                .build(),
            "reduce_only_sell" => OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(instrument_id)
                .client_order_id(cloid)
                .side(OrderSide::Sell)
                .quantity(Quantity::from("0.1000"))
                .price(Price::from("2362.00"))
                .time_in_force(TimeInForce::Gtc)
                .reduce_only(true)
                .build(),
            "quoted_market_buy" | "quoted_market_buy_zero_slippage" => {
                OrderTestBuilder::new(OrderType::Market)
                    .instrument_id(instrument_id)
                    .client_order_id(cloid)
                    .side(OrderSide::Buy)
                    .quantity(Quantity::from("0.1000"))
                    .time_in_force(TimeInForce::Ioc)
                    .build()
            }
            "quoted_market_sell" => OrderTestBuilder::new(OrderType::Market)
                .instrument_id(instrument_id)
                .client_order_id(cloid)
                .side(OrderSide::Sell)
                .quantity(Quantity::from("0.1000"))
                .time_in_force(TimeInForce::Ioc)
                .build(),
            "stop_market_sell" => OrderTestBuilder::new(OrderType::StopMarket)
                .instrument_id(instrument_id)
                .client_order_id(cloid)
                .side(OrderSide::Sell)
                .quantity(Quantity::from("0.1000"))
                .trigger_price(Price::from("2350.00"))
                .time_in_force(TimeInForce::Gtc)
                .build(),
            other => panic!("unexpected variant {other}"),
        };

        let client_order_index = client
            .dispatch
            .derive_client_order_index(&order.client_order_id());
        cache_order(&cache, order.clone());

        let mut command = SubmitOrder::from_order(
            &order,
            trader_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );

        if variant == "quoted_market_buy_zero_slippage" {
            command.params = Some(
                serde_json::from_value(serde_json::json!({"market_order_slippage_bps": 0}))
                    .unwrap(),
            );
        }

        client.submit_order(command).unwrap();

        let submitted = recv_order_event(&mut rx).await;
        let rejected = recv_order_event(&mut rx).await;

        match submitted {
            OrderEventAny::Submitted(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert_eq!(event.instrument_id, instrument_id);
            }
            event => panic!("expected submitted event, was {event:?}"),
        }

        match rejected {
            OrderEventAny::Rejected(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert_eq!(event.instrument_id, instrument_id);
                assert!(
                    event
                        .reason
                        .contains("Lighter submit_order dispatch failed"),
                );
                assert!(event.reason.contains("handler unavailable"));
            }
            event => panic!("expected rejected event, was {event:?}"),
        }

        assert!(client.dispatch.cloid_map.get(&client_order_index).is_none());
        assert_nonce_reusable(&client.dispatch);
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            0,
            "local-send-failure must remove the pending entry by nonce",
        );
    }

    #[tokio::test]
    async fn submit_order_unknown_send_outcome_retains_pending_state() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-SUBMIT-UNKNOWN");
        let client_order_index = client
            .dispatch
            .derive_client_order_index(&order.client_order_id());
        cache_order(&cache, order.clone());
        client.ws_client.drop_next_send_tx_result_for_test().await;

        client
            .submit_order(SubmitOrder::from_order(
                &order,
                trader_id(),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
            ))
            .unwrap();

        assert!(matches!(
            recv_order_event(&mut rx).await,
            OrderEventAny::Submitted(_)
        ));
        wait_for_unacknowledged_sends(&client, 1).await;
        assert!(
            rx.try_recv().is_err(),
            "unknown outcome must not emit OrderRejected"
        );
        assert!(client.dispatch.cloid_map.contains_key(&client_order_index));
        assert_eq!(client.dispatch.pending_sendtx_len(), 1);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE),
        );

        let stale = client.dispatch.drain_pending_sendtx(0);
        assert_eq!(stale.len(), 1);
        assert!(matches!(stale[0].kind, PendingSendTxKind::Create { .. }));
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert!(client.dispatch.cloid_map.contains_key(&client_order_index));
        assert!(
            client
                .dispatch
                .order_identity(&order.client_order_id())
                .is_some(),
            "reconnect draining must retain identity for reconciliation",
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE),
        );
    }

    #[tokio::test]
    async fn submit_order_cloid_probe_exhaustion_denies_without_overwrite() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-PROBE-EXHAUSTED");
        let cloid = order.client_order_id();
        let mut index = client.dispatch.derive_client_order_index(&cloid);
        let mut existing = Vec::new();

        for attempt in 0..=crate::websocket::dispatch::CLOID_INDEX_PROBE_LIMIT {
            let existing_cloid = ClientOrderId::from(format!("EXISTING-{attempt}"));
            client.dispatch.cloid_map.insert(index, existing_cloid);
            existing.push((index, existing_cloid));

            index = if index == i64::from(i32::MAX) {
                0
            } else {
                index + 1
            };
        }

        cache_order(&cache, order.clone());

        client
            .submit_order(SubmitOrder::from_order(
                &order,
                trader_id(),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
            ))
            .unwrap();

        let event = recv_order_event(&mut rx).await;
        assert!(matches!(event, OrderEventAny::Denied(_)));
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert!(client.dispatch.order_identity(&cloid).is_none());

        for (existing_index, existing_cloid) in existing {
            assert_eq!(
                client
                    .dispatch
                    .cloid_map
                    .get(&existing_index)
                    .map(|entry| *entry.value()),
                Some(existing_cloid),
            );
        }
    }

    #[tokio::test]
    async fn submit_gtd_order_with_short_expiry_is_denied_before_nonce_allocation() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let expiry = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_add(60 * 1_000_000_000),
        );
        let order = test_limit_order_with(
            &mut factory,
            instrument_id,
            "O-SHORT-GTD",
            OrderSide::Buy,
            TimeInForce::Gtd,
            Some(expiry),
            false,
        );
        cache_order(&cache, order.clone());

        let command = SubmitOrder::from_order(
            &order,
            trader_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        client.submit_order(command).unwrap();

        let denied = recv_order_event(&mut rx).await;
        match denied {
            OrderEventAny::Denied(event) => {
                assert!(event.reason.contains("at least 5 minutes"));
            }
            event => panic!("expected denied event, was {event:?}"),
        }

        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    fn prepare_managed_gtd_plan_uses_safe_venue_expiry() {
        let (client, cache, _rx) =
            create_execution_client_with_config(test_config_with_use_gtd(false));
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let expiry = UnixNanos::from(
            client
                .clock
                .get_time_ns()
                .as_u64()
                .saturating_add(60 * 1_000_000_000),
        );
        let order = test_limit_order_with(
            &mut factory,
            instrument_id,
            "O-SHORT-GTD-PLAN",
            OrderSide::Buy,
            TimeInForce::Gtd,
            Some(expiry),
            false,
        );

        let before_ms = (client.clock.get_time_ns().as_u64() / 1_000_000) as i64;
        let plan = client
            .prepare_create_order_plan(&order, None)
            .expect("managed GTD plan must validate");
        let after_ms = (client.clock.get_time_ns().as_u64() / 1_000_000) as i64;

        assert!(
            (before_ms + crate::websocket::dispatch::ORDER_EXPIRY_DEFAULT_GTC_MS
                ..=after_ms + crate::websocket::dispatch::ORDER_EXPIRY_DEFAULT_GTC_MS)
                .contains(&plan.order_expiry)
        );
        assert_eq!(
            plan.time_in_force,
            crate::common::enums::LighterTimeInForce::GoodTillTime as u8,
        );
    }

    #[rstest]
    #[case::submit(false)]
    #[case::modify(true)]
    #[tokio::test]
    async fn batch_orders_wait_for_nonce_readiness(#[case] modify: bool) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let orders: Vec<_> = ["O-READY-A", "O-READY-B"]
            .into_iter()
            .map(|id| test_limit_order(&mut factory, instrument_id, id))
            .collect();

        for order in &orders {
            cache_order(&cache, order.clone());
        }

        client.ws_client.drop_next_send_tx_result_for_test().await;
        client
            .nonce_ready_connection_epoch
            .store(NONCE_CONNECTION_EPOCH_UNAVAILABLE, Ordering::Release);

        if modify {
            let modifies = orders
                .iter()
                .enumerate()
                .map(|(i, order)| {
                    ModifyOrder::new(
                        trader_id(),
                        Some(client_id()),
                        strategy_id(),
                        instrument_id,
                        order.client_order_id(),
                        Some(VenueOrderId::from(format!("{}", 123 + i))),
                        Some(Quantity::from("0.2000")),
                        Some(Price::from("2362.00")),
                        None,
                        UUID4::new(),
                        UnixNanos::default(),
                        None,
                        None,
                        None,
                    )
                })
                .collect();

            client
                .batch_modify_orders(BatchModifyOrders::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    instrument_id,
                    modifies,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
        } else {
            client
                .submit_order_list(submit_order_list_command(&orders, "OL-READY"))
                .unwrap();
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(100), rx.recv())
                .await
                .is_err()
        );
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE - 1)
        );
        client
            .nonce_ready_connection_epoch
            .store(0, Ordering::Release);
        wait_until_async(
            || async { client.dispatch.pending_sendtx_len() == 2 },
            Duration::from_secs(15),
        )
        .await;

        let pending = client.dispatch.pending_sendtx.lock().clone();
        assert_eq!(pending.len(), 2);
        assert_eq!(pending[0].batch_id, pending[1].batch_id);
        assert!(
            pending[0]
                .batch_id
                .as_ref()
                .unwrap()
                .starts_with(TX_BATCH_ID_PREFIX)
        );

        for (i, (pending, order)) in pending.iter().zip(&orders).enumerate() {
            assert_eq!(pending.nonce, TEST_NEXT_NONCE + i as i64);
            assert_eq!(pending.api_key_index, TEST_API_KEY_INDEX);
            assert_eq!(pending.connection_epoch, 0);

            if modify {
                assert!(
                    matches!(&pending.kind, PendingSendTxKind::Modify { client_order_id, .. } if *client_order_id == order.client_order_id())
                );
                assert_eq!(
                    client
                        .dispatch
                        .pending_order_action(&order.client_order_id()),
                    Some(PendingOrderAction::Modify)
                );
            } else {
                assert!(
                    matches!(&pending.kind, PendingSendTxKind::Create { order: pending_order, .. } if pending_order.client_order_id() == order.client_order_id())
                );
                let event = recv_order_event(&mut rx).await;

                let OrderEventAny::Submitted(event) = event else {
                    panic!("expected Submitted after nonce readiness")
                };

                assert_eq!(event.client_order_id, order.client_order_id());
            }
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err()
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE + 1)
        );
    }

    #[tokio::test]
    async fn submit_order_list_send_failure_emits_submitted_then_rejected_and_rolls_back() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order_a = test_limit_order(&mut factory, instrument_id, "O-LIST-FAIL-A");
        let order_b = test_limit_order(&mut factory, instrument_id, "O-LIST-FAIL-B");
        let index_a = client
            .dispatch
            .derive_client_order_index(&order_a.client_order_id());
        let index_b = client
            .dispatch
            .derive_client_order_index(&order_b.client_order_id());
        cache_order(&cache, order_a.clone());
        cache_order(&cache, order_b.clone());

        let command = submit_order_list_command(&[order_a.clone(), order_b.clone()], "OL-FAIL");
        client.submit_order_list(command).unwrap();

        for expected in [order_a.client_order_id(), order_b.client_order_id()] {
            match recv_order_event(&mut rx).await {
                OrderEventAny::Submitted(e) => assert_eq!(e.client_order_id, expected),
                other => panic!("expected Submitted, was {other:?}"),
            }
        }

        for expected in [order_b.client_order_id(), order_a.client_order_id()] {
            match recv_order_event(&mut rx).await {
                OrderEventAny::Rejected(e) => {
                    assert_eq!(e.client_order_id, expected);
                    assert!(e.reason.contains("Lighter submit_order dispatch failed"));
                }
                other => panic!("expected Rejected, was {other:?}"),
            }
        }

        assert!(client.dispatch.cloid_map.get(&index_a).is_none());
        assert!(client.dispatch.cloid_map.get(&index_b).is_none());
        assert_nonce_reusable(&client.dispatch);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[rstest]
    #[case::spill(16)]
    #[case::three(31)]
    #[tokio::test]
    async fn submit_order_list_chunks_large_lists_on_send_failure(#[case] count: usize) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let mut orders = Vec::new();

        for i in 0..count {
            let order = test_limit_order(&mut factory, instrument_id, &format!("O-LIST-MAX-{i}"));
            cache_order(&cache, order.clone());
            orders.push(order);
        }

        let command = submit_order_list_command(&orders, "OL-MAX");
        client.submit_order_list(command).unwrap();

        for chunk in orders.chunks(LIGHTER_MAX_BATCH_TX) {
            for order in chunk {
                match recv_order_event(&mut rx).await {
                    OrderEventAny::Submitted(e) => {
                        assert_eq!(e.client_order_id, order.client_order_id());
                    }
                    other => panic!("expected Submitted, was {other:?}"),
                }
            }

            for order in chunk.iter().rev() {
                match recv_order_event(&mut rx).await {
                    OrderEventAny::Rejected(e) => {
                        assert_eq!(e.client_order_id, order.client_order_id());
                        assert!(e.reason.contains("Lighter submit_order dispatch failed"));
                    }
                    other => panic!("expected Rejected, was {other:?}"),
                }
            }
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "chunked send failure must not emit extra events",
        );

        for order in &orders {
            let index = client
                .dispatch
                .derive_client_order_index(&order.client_order_id());
            assert!(client.dispatch.cloid_map.get(&index).is_none());
        }

        assert_nonce_reusable(&client.dispatch);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[tokio::test]
    async fn submit_order_list_denies_unsupported_order_and_dispatches_supported() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let valid = test_limit_order(&mut factory, instrument_id, "O-LIST-VALID");
        let unsupported = factory
            .limit()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("0.1000"))
            .price(Price::from("2361.31"))
            .display_qty(Quantity::from("0.0500"))
            .client_order_id(ClientOrderId::from("O-LIST-ICEBERG"))
            .call();
        let unsupported_index = client
            .dispatch
            .derive_client_order_index(&unsupported.client_order_id());
        cache_order(&cache, valid.clone());
        cache_order(&cache, unsupported.clone());

        let command =
            submit_order_list_command(&[unsupported.clone(), valid.clone()], "OL-PARTIAL");
        client.submit_order_list(command).unwrap();

        match recv_order_event(&mut rx).await {
            OrderEventAny::Denied(e) => {
                assert_eq!(e.client_order_id, unsupported.client_order_id());
                assert!(e.reason.contains("display_qty"));
            }
            other => panic!("expected Denied, was {other:?}"),
        }

        match recv_order_event(&mut rx).await {
            OrderEventAny::Submitted(e) => assert_eq!(e.client_order_id, valid.client_order_id()),
            other => panic!("expected Submitted, was {other:?}"),
        }

        match recv_order_event(&mut rx).await {
            OrderEventAny::Rejected(e) => {
                assert_eq!(e.client_order_id, valid.client_order_id());
                assert!(e.reason.contains("Lighter submit_order dispatch failed"),);
            }
            other => panic!("expected Rejected, was {other:?}"),
        }

        assert!(client.dispatch.cloid_map.get(&unsupported_index).is_none());
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::single(false)]
    #[case::list(true)]
    #[tokio::test]
    async fn submit_already_closed_cached_order_is_ignored_without_events_or_nonce(
        #[case] via_list: bool,
    ) {
        use nautilus_model::events::{OrderAccepted, OrderCanceled, OrderSubmitted};

        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let mut order = test_limit_order(&mut factory, instrument_id, "O-CLOSED-SKIP");
        order
            .apply(OrderEventAny::Submitted(OrderSubmitted::new(
                trader_id(),
                strategy_id(),
                instrument_id,
                order.client_order_id(),
                account_id(),
                UUID4::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::Accepted(OrderAccepted::new(
                trader_id(),
                strategy_id(),
                instrument_id,
                order.client_order_id(),
                VenueOrderId::from("888"),
                account_id(),
                UUID4::new(),
                UnixNanos::from(2),
                UnixNanos::from(2),
                false,
                None,
            )))
            .unwrap();
        order
            .apply(OrderEventAny::Canceled(OrderCanceled::new(
                trader_id(),
                strategy_id(),
                instrument_id,
                order.client_order_id(),
                UUID4::new(),
                UnixNanos::from(3),
                UnixNanos::from(3),
                false,
                Some(VenueOrderId::from("888")),
                Some(account_id()),
                None,
                None,
            )))
            .unwrap();
        assert!(order.is_closed());
        cache_order(&cache, order.clone());

        if via_list {
            let command = submit_order_list_command(&[order], "OL-CLOSED-SKIP");
            client.submit_order_list(command).unwrap();
        } else {
            let command = SubmitOrder::from_order(
                &order,
                trader_id(),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
            );

            client.submit_order(command).unwrap();
        }

        assert!(rx.try_recv().is_err());
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case(LighterGroupingType::OneTriggersTheOther)]
    #[case(LighterGroupingType::OneCancelsTheOther)]
    #[case(LighterGroupingType::OneTriggersOneCancelsTheOther)]
    fn prepare_native_group_preserves_relationships_and_sizes_children(
        #[case] grouping: LighterGroupingType,
    ) {
        let (client, cache, _rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let mut orders = test_native_group(instrument, grouping);
        orders.reverse();
        let plan = client.prepare_create_group_plan(&orders, None).unwrap();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        let signed = context.sign_create_group(&plan).unwrap();
        let json: serde_json::Value = serde_json::from_str(signed.tx_info.get()).unwrap();
        let bodies = json["Orders"].as_array().unwrap();
        let has_parent = grouping != LighterGroupingType::OneCancelsTheOther;
        assert_eq!(plan.grouping_type, grouping);
        assert_eq!(signed.tx_type, LighterTxType::CreateGroupedOrders as u8);
        assert_eq!(bodies.len(), orders.len());
        assert_eq!(bodies[0]["BaseAmount"], 1_000);

        for (index, (body, leg)) in bodies.iter().zip(&plan.orders).enumerate() {
            assert_eq!(body["MarketIndex"], TEST_MARKET_INDEX);
            assert_eq!(
                body["ClientOrderIndex"],
                client
                    .dispatch
                    .client_order_index(&leg.order.client_order_id())
                    .unwrap()
            );
            assert_eq!(body["Price"], leg.price);
            assert_eq!(body["Type"], leg.order_type);
            assert_eq!(body["IsAsk"], u8::from(index > 0 || !has_parent));
            assert_eq!(body["ReduceOnly"], u8::from(index > 0 || !has_parent));
            assert_eq!(body["TimeInForce"], leg.time_in_force);
            assert_eq!(body["TriggerPrice"], leg.trigger_price);
            assert_eq!(body["OrderExpiry"], leg.order_expiry);
            assert_eq!(
                body["BaseAmount"],
                if has_parent && index > 0 { 0 } else { 1_000 }
            );
            assert_eq!(leg.order.quantity(), Quantity::from("0.1000"));
        }

        assert_eq!(signed.pending.kind.creates().count(), orders.len());
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE)
        );
    }

    #[tokio::test]
    async fn submit_native_group_send_failure_rejects_every_leg_and_releases_one_nonce() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );

        for order in &orders {
            cache_order(&cache, order.clone());
        }

        client
            .submit_order_list(submit_order_list_command(&orders, "OL-GROUP"))
            .unwrap();

        for order in &orders {
            match recv_order_event(&mut rx).await {
                OrderEventAny::Submitted(event) => {
                    assert_eq!(event.client_order_id, order.client_order_id());
                }
                event => panic!("expected submitted event, was {event:?}"),
            }
        }

        for order in &orders {
            match recv_order_event(&mut rx).await {
                OrderEventAny::Rejected(event) => {
                    assert_eq!(event.client_order_id, order.client_order_id());
                    assert!(
                        event
                            .reason
                            .contains("Lighter submit_order dispatch failed")
                    );
                }
                event => panic!("expected rejected event, was {event:?}"),
            }

            assert!(
                client
                    .dispatch
                    .order_identity(&order.client_order_id())
                    .is_none()
            );
        }

        assert_eq!(client.dispatch.cloid_map.len(), 0);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[tokio::test]
    async fn native_group_denies_default_bracket_without_dispatch() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_order_factory()
            .bracket()
            .instrument_id(instrument)
            .order_side(OrderSide::Buy)
            .quantity(Quantity::from("0.1000"))
            .entry_order_type(OrderType::Limit)
            .entry_price(Price::from("2300.00"))
            .tp_price(Price::from("2400.00"))
            .sl_trigger_price(Price::from("2200.00"))
            .call();

        for order in &orders {
            cache_order(&cache, order.clone());
        }

        client
            .submit_order_list(submit_order_list_command(
                &orders,
                orders[0].order_list_id().unwrap().as_str(),
            ))
            .unwrap();

        for order in &orders {
            match recv_order_event(&mut rx).await {
                OrderEventAny::Denied(event) => {
                    assert_eq!(event.client_order_id, order.client_order_id());
                    assert_eq!(
                        event.reason.as_str(),
                        "UNSUPPORTED_ORDER_LIST: Lighter grouped submit failed: Lighter native groups do not support Nautilus OUO quantity updates"
                    );
                }
                event => panic!("expected denied event, was {event:?}"),
            }
        }

        assert_eq!(client.dispatch.cloid_map.len(), 0);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case(LighterGroupingType::OneTriggersTheOther)]
    #[case(LighterGroupingType::OneCancelsTheOther)]
    #[case(LighterGroupingType::OneTriggersOneCancelsTheOther)]
    #[tokio::test]
    async fn native_group_denies_quote_quantity_without_dispatch(
        #[case] grouping: LighterGroupingType,
        #[values(false, true)] first_leg: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let mut orders = test_native_group(instrument, grouping);

        let index = if first_leg { 0 } else { orders.len() - 1 };
        let order = &orders[index];
        let mut builder = OrderTestBuilder::new(order.order_type());
        builder
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(instrument)
            .client_order_id(order.client_order_id())
            .side(order.order_side())
            .quantity(order.quantity())
            .price(order.price().unwrap())
            .reduce_only(order.is_reduce_only())
            .quote_quantity(true)
            .order_list_id(order.order_list_id().unwrap());

        if let Some(price) = order.trigger_price() {
            builder.trigger_price(price);
        }

        if let Some(parent) = order.parent_order_id() {
            builder.parent_order_id(parent);
        }

        if let Some(contingency) = order.contingency_type() {
            builder.contingency_type(contingency);
        }

        if let Some(linked) = order.linked_order_ids() {
            builder.linked_order_ids(linked.to_vec());
        }

        orders[index] = builder.build();

        for order in &orders {
            cache_order(&cache, order.clone());
        }

        client
            .submit_order_list(submit_order_list_command(&orders, "OL-GROUP"))
            .unwrap();

        for order in &orders {
            match recv_order_event(&mut rx).await {
                OrderEventAny::Denied(event) => {
                    assert_eq!(event.client_order_id, order.client_order_id());
                    assert_eq!(event.reason.as_str(), "UNSUPPORTED_QUOTE_QUANTITY");
                }
                event => panic!("expected denied event, was {event:?}"),
            }
        }

        assert!(matches!(
            rx.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(client.dispatch.cloid_map.len(), 0);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::gtd_match([TimeInForce::Gtd, TimeInForce::Gtd], 0, Some(1_700_000_600_000))]
    #[case::gtd_mismatch([TimeInForce::Gtd, TimeInForce::Gtd], 1_000, None)]
    #[case::day_match([TimeInForce::Day, TimeInForce::Day], 0, Some(TEST_DAY_EXPIRY_MS))]
    #[case::day_first([TimeInForce::Day, TimeInForce::Gtc], 0, None)]
    #[case::day_second([TimeInForce::Gtc, TimeInForce::Day], 0, None)]
    fn native_group_preserves_fixed_expiries(
        #[case] tifs: [TimeInForce; 2],
        #[case] gtd_offset_ms: u64,
        #[case] expected_expiry_ms: Option<u64>,
    ) {
        let (mut client, cache, _rx) = create_execution_client();
        client.clock = Box::leak(Box::new(AtomicTime::new(
            false,
            UnixNanos::from_millis(TEST_DAY_SUBMISSION_MS),
        )));
        let instrument = register_test_instrument(&client, &cache);
        let mut orders = test_native_group(instrument, LighterGroupingType::OneCancelsTheOther);
        for (index, order) in orders.iter_mut().enumerate() {
            let mut builder = OrderTestBuilder::new(order.order_type());
            builder
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(instrument)
                .client_order_id(order.client_order_id())
                .side(order.order_side())
                .quantity(order.quantity())
                .price(order.price().unwrap())
                .trigger_price(order.trigger_price().unwrap())
                .reduce_only(true)
                .order_list_id(order.order_list_id().unwrap())
                .contingency_type(ContingencyType::Oco)
                .linked_order_ids(order.linked_order_ids().unwrap().to_vec())
                .time_in_force(tifs[index]);

            if tifs[index] == TimeInForce::Gtd {
                builder.expire_time(UnixNanos::from_millis(
                    1_700_000_600_000 + gtd_offset_ms * index as u64,
                ));
            }

            *order = builder.build();
        }

        let result = client.prepare_create_group_plan(&orders, None);
        if let Some(expiry_ms) = expected_expiry_ms {
            let plan = result.unwrap();
            assert_eq!(
                plan.orders
                    .iter()
                    .map(|leg| leg.order_expiry)
                    .collect::<Vec<_>>(),
                vec![expiry_ms as i64; 2]
            );

            if tifs == [TimeInForce::Day; 2] {
                client.clock.set_time(UnixNanos::from_millis(expiry_ms));
                let context = client
                    .fanout_dispatch_context(client.credential.as_ref().unwrap())
                    .unwrap();
                let error = context.sign_create_group(&plan).err().unwrap();
                assert!(error.to_string().contains("DAY order expiry"));
                assert_nonce_reusable(&client.dispatch);
            }
        } else {
            assert_eq!(
                result.err().unwrap().to_string(),
                "Lighter group children require matching nonzero expiries"
            );
        }

        assert_eq!(client.dispatch.cloid_map.len(), 0);
    }

    #[rstest]
    fn native_group_denies_quantity_mismatch_without_registering_orders() {
        let (client, cache, _rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let mut orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );
        orders[1].set_quantity(Quantity::from("0.2000"));
        let error = client
            .prepare_create_group_plan(&orders, None)
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "Lighter group quantities must match before parent-fill sizing"
        );
        assert_eq!(client.dispatch.cloid_map.len(), 0);
    }

    #[rstest]
    fn native_group_denies_duplicate_client_ids_without_registering_orders() {
        let (client, cache, _rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let mut orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );
        orders[1] = orders[2].clone();
        let error = client
            .prepare_create_group_plan(&orders, None)
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "Lighter groups require unique client order IDs"
        );
        assert_eq!(client.dispatch.cloid_map.len(), 0);
    }

    #[rstest]
    #[case::sent(true, 3)]
    #[case::sent_peer_submission_unapplied(true, 2)]
    #[case::unsent(false, 3)]
    #[tokio::test]
    async fn native_oco_cancel_before_acceptance_requires_sent_group(
        #[case] sent: bool,
        #[case] submissions_applied: usize,
    ) {
        let (client, cache, _rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );
        let group = client.prepare_create_group_plan(&orders, None).unwrap();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        let signed = context.sign_create_group(&group).unwrap();
        if sent {
            client.dispatch.enqueue_pending_sendtx(signed.pending);
        }

        for order in &orders {
            cache_order(&cache, order.clone());
        }

        for order in &orders[..submissions_applied] {
            cache
                .borrow_mut()
                .update_order(&TestOrderEventStubs::submitted(order, account_id()))
                .unwrap();
        }

        let [entry_command, command] = [&orders[0], &orders[1]].map(|order| {
            CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument,
                order.client_order_id(),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            )
        });

        let entry_plan = client.prepare_cancel_order_plan(&entry_command).unwrap();
        let entry_index = client
            .dispatch
            .client_order_index(&orders[0].client_order_id());
        assert_eq!(Some(entry_plan.venue_index), entry_index);

        if !sent {
            let error = client.prepare_cancel_order_plan(&command).err().unwrap();
            assert_eq!(
                error.to_string(),
                format!(
                    "cannot cancel Lighter order {}: no venue order ID or usable client order index",
                    command.client_order_id,
                ),
            );
            assert!(client.prepare_oco_cancel_plans(&command).is_none());
            return;
        }

        let plans = client.prepare_oco_cancel_plans(&command).unwrap();
        let targets: Vec<_> = plans
            .iter()
            .map(|plan| (plan.client_order_id, plan.venue_order_id, plan.venue_index))
            .collect();

        let expected: Vec<_> = orders[1..]
            .iter()
            .map(|order| {
                let client_order_id = order.client_order_id();
                let index = client.dispatch.client_order_index(&client_order_id);
                (client_order_id, None, index.unwrap())
            })
            .collect();

        assert_eq!(targets, expected);
    }

    #[tokio::test]
    async fn cancel_before_acceptance_ignores_retired_client_order_index() {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-CANCEL-RETIRED");
        let client_order_id = order.client_order_id();
        let index = client.dispatch.register_create_identity(&order).unwrap();
        cache_order(&cache, order);

        let command = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        let active = client.prepare_cancel_order_plan(&command).unwrap();
        client.dispatch.retire_order_identity(&client_order_id);
        let error = client.prepare_cancel_order_plan(&command).err().unwrap();

        assert_eq!(active.venue_index, index);
        assert_eq!(
            error.to_string(),
            format!(
                "cannot cancel Lighter order {client_order_id}: no venue order ID or usable client order index",
            ),
        );
    }

    #[rstest]
    #[case::known_peer(true, false)]
    #[case::shared_submission_index(false, false)]
    #[case::held_peer(true, true)]
    #[tokio::test]
    async fn native_oco_cancel_targets_peer_with_venue_or_shared_submission_index(
        #[case] acknowledged: bool,
        #[case] held_peer: bool,
        #[values(false, true)] reverse: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );
        let group = client.prepare_create_group_plan(&orders, None).unwrap();
        let context = client
            .fanout_dispatch_context(client.credential.as_ref().unwrap())
            .unwrap();
        let mut signed = context.sign_create_group(&group).unwrap();
        client
            .dispatch
            .enqueue_pending_sendtx(signed.pending.clone());
        let first = VenueOrderId::from("281477101");
        let second = VenueOrderId::from("281477102");
        cache_accepted_order(&cache, orders[1].clone(), first, Some(client_id()));
        let first_index = client
            .dispatch
            .client_order_index(&orders[1].client_order_id())
            .unwrap();
        let second_index = client
            .dispatch
            .client_order_index(&orders[2].client_order_id())
            .unwrap();
        assert!(client.dispatch.observe_create_submission(
            &orders[1].client_order_id(),
            first_index,
            signed.pending.nonce,
            first
        ));

        if acknowledged {
            cache_accepted_order(&cache, orders[2].clone(), second, Some(client_id()));
            assert!(client.dispatch.observe_create_submission(
                &orders[2].client_order_id(),
                second_index,
                signed.pending.nonce,
                second
            ));
        } else {
            cache_order(&cache, orders[2].clone());
            cache
                .borrow_mut()
                .update_order(&TestOrderEventStubs::submitted(&orders[2], account_id()))
                .unwrap();
        }

        let command = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument,
            orders[1].client_order_id(),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        let plans = client.prepare_oco_cancel_plans(&command).unwrap();
        assert_eq!(plans.len(), 2);

        for (index, plan) in plans.iter().enumerate() {
            assert_eq!(plan.client_order_id, orders[index + 1].client_order_id());
            assert_eq!(plan.strategy_id, strategy_id());
            assert_eq!(plan.instrument_id, instrument);
            assert_eq!(plan.market_index, TEST_MARKET_INDEX);
        }

        assert_eq!(plans[0].command_id, Some(command.command_id));
        assert_eq!(plans[1].command_id, None);
        assert_eq!(plans[0].venue_order_id, Some(first));
        assert_eq!(plans[0].venue_index, 281_477_101);
        assert_eq!(plans[1].venue_order_id, acknowledged.then_some(second));
        assert_eq!(
            plans[1].venue_index,
            if acknowledged {
                281_477_102
            } else {
                second_index
            }
        );

        for plan in plans {
            context.reject_batch_plan(&BatchOrderPlan::Cancel(plan, false), "signing failed");
        }

        let OrderEventAny::CancelDenied(denied) = recv_order_event(&mut rx).await else {
            panic!("expected cancel denial")
        };

        assert_eq!(denied.client_order_id, command.client_order_id);
        assert_eq!(denied.causation_id, Some(command.command_id));
        assert!(rx.try_recv().is_err());

        let mut peer_command = command.clone();
        peer_command.client_order_id = orders[2].client_order_id();
        peer_command.command_id = UUID4::new();

        if held_peer {
            let rig = dispatcher_rig("OCO-HELD-PEER");
            let mut terminal = dispatcher_test_order(&rig, LighterOrderStatus::Canceled);
            terminal.order_index = second.as_str().parse().unwrap();
            terminal.order_id = second.to_string();
            terminal.client_order_index = second_index;
            assert!(
                client
                    .dispatch
                    .order_identity(&peer_command.client_order_id)
                    .unwrap()
                    .child_fill_baseline()
                    .is_some()
            );
            client
                .dispatch
                .order_events
                .lock()
                .entry(peer_command.client_order_id)
                .or_default()
                .store_order(&terminal);
            assert!(client.prepare_oco_cancel_plans(&command).is_none());
        }

        let mut cancels = vec![command.clone(), peer_command.clone()];
        if reverse {
            cancels.reverse();
        }

        let batch = BatchCancelOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument,
            cancels,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.dispatch.remove_pending_sendtx_by_hash(
            signed.pending.connection_epoch,
            &signed.pending.tx_hash,
        );
        signed.send_reservation.release();
        client.batch_cancel_orders(batch).unwrap();
        let mut denied_ids = AHashSet::new();

        for _ in 0..2 {
            let OrderEventAny::CancelDenied(denied) = recv_order_event(&mut rx).await else {
                panic!("expected cancel denial")
            };

            let expected = if denied.client_order_id == command.client_order_id {
                command.command_id
            } else {
                assert_eq!(denied.client_order_id, peer_command.client_order_id);
                assert_eq!(
                    denied.reason.as_str().contains("confirmed terminal state"),
                    held_peer,
                );
                peer_command.command_id
            };

            assert!(denied_ids.insert(denied.client_order_id));
            assert_eq!(denied.causation_id, Some(expected));
        }

        assert_eq!(
            denied_ids,
            AHashSet::from_iter([command.client_order_id, peer_command.client_order_id])
        );
        assert!(rx.try_recv().is_err());
        let mut override_venue = command.clone();
        override_venue.venue_order_id = Some(VenueOrderId::from("281477103"));
        assert!(client.prepare_oco_cancel_plans(&override_venue).is_none());

        if !acknowledged {
            client
                .dispatch
                .mark_order_submission(&orders[2].client_order_id(), signed.pending.nonce + 1);
            assert!(client.prepare_oco_cancel_plans(&command).is_none());
        }
    }

    #[rstest]
    fn native_group_denies_held_child_modification() {
        let (client, cache, _rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_native_group(instrument, LighterGroupingType::OneTriggersTheOther);
        let child = orders[1].clone();
        let venue = VenueOrderId::from("281477004");
        cache_accepted_order(&cache, child.clone(), venue, Some(client_id()));
        client.dispatch.store_snapshot(
            child.client_order_id(),
            OrderShapeSnapshot {
                quantity: Quantity::from("0.0000"),
                price: child.price(),
                trigger_price: child.trigger_price(),
            },
        );

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument,
            child.client_order_id(),
            Some(venue),
            None,
            Some(Price::from("2180.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        let error = client.prepare_modify_order_plan(&command).err().unwrap();
        assert_eq!(
            error.to_string(),
            "Lighter cannot modify an OTO child while it waits for parent execution"
        );
    }

    #[rstest]
    fn native_group_modifies_triggered_child_without_rearming_trigger() {
        let (client, cache, _rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let orders = test_native_group(
            instrument,
            LighterGroupingType::OneTriggersOneCancelsTheOther,
        );
        let child = orders[2].clone();
        let venue = VenueOrderId::from("281477004");
        cache_accepted_order(&cache, child.clone(), venue, Some(client_id()));
        client
            .dispatch
            .mark_triggered_emitted(child.client_order_id());

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument,
            child.client_order_id(),
            Some(venue),
            None,
            Some(Price::from("2380.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        let plan = client.prepare_modify_order_plan(&command).unwrap();
        let mut rearm = command;
        rearm.trigger_price = Some(Price::from("2450.00"));
        let error = client.prepare_modify_order_plan(&rearm).err().unwrap();
        assert_eq!(plan.trigger_price, 0);
        assert_eq!(plan.price, 238_000);
        assert_eq!(plan.base_amount, 1_000);
        assert_eq!(
            error.to_string(),
            "Lighter cannot modify a trigger price after the order has triggered"
        );
    }

    #[tokio::test]
    async fn submit_group_with_unsupported_order_type_emits_list_denials() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut orders = test_native_group(instrument_id, LighterGroupingType::OneTriggersTheOther);
        orders[1] = OrderTestBuilder::new(OrderType::MarketToLimit)
            .trader_id(trader_id())
            .strategy_id(strategy_id())
            .instrument_id(instrument_id)
            .client_order_id(orders[1].client_order_id())
            .quantity(Quantity::from("0.1000"))
            .order_list_id(OrderListId::from("OL-GROUP"))
            .parent_order_id(orders[0].client_order_id())
            .build();

        for order in &orders {
            cache_order(&cache, order.clone());
        }

        let command = submit_order_list_command(&orders, "OL-GROUP");
        client.submit_order_list(command).unwrap();

        for order in &orders {
            let event = recv_order_event(&mut rx).await;

            let OrderEventAny::Denied(denied) = event else {
                panic!("Expected OrderDenied, was {event:?}");
            };

            assert_eq!(denied.client_order_id, order.client_order_id());
            assert_eq!(
                denied.reason,
                "UNSUPPORTED_ORDER_LIST: Lighter grouped submit failed: UNSUPPORTED_ORDER_TYPE: MARKET_TO_LIMIT; Lighter supports MARKET, LIMIT, STOP_MARKET, STOP_LIMIT, MARKET_IF_TOUCHED, and LIMIT_IF_TOUCHED"
            );
        }

        assert_eq!(
            rx.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
        assert_nonce_reusable(&client.dispatch);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[tokio::test]
    async fn submit_order_list_plain_limit_oco_denies_all_without_dispatch() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let order_a_id = "O-LIST-OCO-A";
        let order_b_id = "O-LIST-OCO-B";
        let order_a = test_contingent_limit_order(instrument_id, order_a_id, "OL-OCO", order_b_id);
        let order_b = test_contingent_limit_order(instrument_id, order_b_id, "OL-OCO", order_a_id);
        cache_order(&cache, order_a.clone());
        cache_order(&cache, order_b.clone());

        let command = submit_order_list_command(&[order_a.clone(), order_b.clone()], "OL-OCO");
        client.submit_order_list(command).unwrap();

        for order in [&order_a, &order_b] {
            match recv_order_event(&mut rx).await {
                OrderEventAny::Denied(e) => {
                    assert_eq!(e.client_order_id, order.client_order_id());
                    assert!(e.reason.contains("reduce-only SL/TP orders"));
                }
                other => panic!("expected Denied, was {other:?}"),
            }
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "grouped list denial must not emit extra events",
        );
        assert_nonce_reusable(&client.dispatch);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[tokio::test]
    async fn cancel_order_send_failure_emits_cancel_denied_and_rolls_back() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-CANCEL-FAIL");
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("123");
        cache_pending_cancel_order(&cache, order, venue_order_id, None);

        let command = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.cancel_order(command).unwrap();

        let rejected = recv_order_event(&mut rx).await;
        match rejected {
            OrderEventAny::CancelDenied(event) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.instrument_id, instrument_id);
                assert_eq!(event.venue_order_id, Some(venue_order_id));
                assert!(
                    event
                        .reason
                        .contains("Lighter cancel_order dispatch failed"),
                );
                assert!(event.reason.contains("handler unavailable"));
            }
            event => panic!("expected cancel rejected event, was {event:?}"),
        }

        assert_nonce_reusable(&client.dispatch);
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            0,
            "local-send-failure must remove the pending cancel entry",
        );
        assert_eq!(client.dispatch.pending_order_action(&client_order_id), None);
    }

    #[tokio::test]
    async fn cancel_order_unknown_send_outcome_retains_pending_state() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-CANCEL-UNKNOWN");
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("123");
        cache_pending_cancel_order(&cache, order, venue_order_id, None);
        client.ws_client.drop_next_send_tx_result_for_test().await;

        client
            .cancel_order(CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                client_order_id,
                Some(venue_order_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();

        wait_for_unacknowledged_sends(&client, 1).await;
        assert!(
            rx.try_recv().is_err(),
            "unknown outcome must not emit OrderCancelRejected"
        );
        assert_eq!(client.dispatch.pending_sendtx_len(), 1);
        assert_eq!(
            client.dispatch.pending_order_action(&client_order_id),
            Some(PendingOrderAction::Cancel),
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE),
        );
    }

    #[rstest]
    #[case::missing_order_indexes(
        true,
        None,
        "cannot cancel Lighter order O-CANCEL-NO-VOI: no venue order ID or usable client order index"
    )]
    #[case::uncached_order(false, Some("123"), "order not found in cache")]
    #[tokio::test]
    async fn cancel_order_prepare_failure_emits_cancel_denied(
        #[case] cache_order_first: bool,
        #[case] cmd_venue_id: Option<&str>,
        #[case] expected_reason: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let venue_order_id = cmd_venue_id.map(VenueOrderId::from);

        let client_order_id = if cache_order_first {
            let mut factory = test_order_factory();
            let order = test_limit_order(&mut factory, instrument_id, "O-CANCEL-NO-VOI");
            let id = order.client_order_id();
            cache_pending_cancel_order(&cache, order, VenueOrderId::from("123"), None);
            id
        } else {
            ClientOrderId::from("O-CANCEL-NO-CACHE")
        };

        let command = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            venue_order_id,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.cancel_order(command).unwrap();

        match recv_order_event(&mut rx).await {
            OrderEventAny::CancelDenied(event) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.instrument_id, instrument_id);
                assert_eq!(event.venue_order_id, venue_order_id);
                assert!(event.reason.contains("Lighter cancel_order failed"));
                assert!(event.reason.contains(expected_reason));
            }
            event => panic!("expected cancel denied event, was {event:?}"),
        }

        assert_nonce_reusable(&client.dispatch);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(client.dispatch.pending_order_action(&client_order_id), None);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "prepare failure must emit exactly one cancel denial",
        );
    }

    #[rstest]
    #[case::buy(Some(OrderSide::Buy), false, vec![0, 2])]
    #[case::sell(Some(OrderSide::Sell), false, vec![1, 3])]
    #[case::unsided(None, false, vec![0, 1, 2, 3])]
    #[case::empty_buy(Some(OrderSide::Buy), true, vec![])]
    #[case::empty_sell(Some(OrderSide::Sell), true, vec![])]
    #[case::empty_unsided(None, true, vec![])]
    #[tokio::test]
    async fn cancel_all_orders_filters_orders_and_preserves_owners(
        #[case] order_side: Option<OrderSide>,
        #[case] empty: bool,
        #[case] expected_indices: Vec<usize>,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let other_instrument_id = InstrumentId::from("BTC-PERP.LIGHTER");
        let selected_account = account_id();
        let other_account = AccountId::from("LIGHTER-002");
        let mut orders = Vec::new();

        for (index, (instrument, owner, side, open, account)) in [
            (
                instrument_id,
                "S-001",
                OrderSide::Buy,
                true,
                selected_account,
            ),
            (
                instrument_id,
                "S-001",
                OrderSide::Sell,
                true,
                selected_account,
            ),
            (
                instrument_id,
                "S-002",
                OrderSide::Buy,
                true,
                selected_account,
            ),
            (
                instrument_id,
                "S-002",
                OrderSide::Sell,
                true,
                selected_account,
            ),
            (
                other_instrument_id,
                "S-001",
                OrderSide::Buy,
                true,
                selected_account,
            ),
            (
                other_instrument_id,
                "S-002",
                OrderSide::Sell,
                true,
                selected_account,
            ),
            (
                instrument_id,
                "S-001",
                OrderSide::Buy,
                false,
                selected_account,
            ),
            (
                instrument_id,
                "S-002",
                OrderSide::Sell,
                false,
                selected_account,
            ),
            (instrument_id, "S-001", OrderSide::Buy, true, other_account),
            (instrument_id, "S-002", OrderSide::Sell, true, other_account),
        ]
        .into_iter()
        .enumerate()
        {
            if empty
                && account == selected_account
                && instrument == instrument_id
                && open
                && order_side.is_none_or(|filter| filter == side)
            {
                continue;
            }

            let order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(trader_id())
                .strategy_id(StrategyId::from(owner))
                .instrument_id(instrument)
                .client_order_id(ClientOrderId::from(format!("O-CANCEL-ALL-{index}")))
                .side(side)
                .quantity(Quantity::from("0.1000"))
                .price(Price::from("2361.31"))
                .build();
            let venue_order_id = VenueOrderId::from(format!("{}", 123 + index));
            let accepted = TestOrderEventStubs::accepted(&order, account, venue_order_id);
            cache_order(&cache, order.clone());
            cache.borrow_mut().update_order(&accepted).unwrap();
            client.dispatch.venue_id_map.insert(
                order.client_order_id(),
                VenueOrderBinding::Local(venue_order_id),
            );

            let event = if open {
                OrderEventAny::PendingCancel(OrderPendingCancel::new(
                    order.trader_id(),
                    order.strategy_id(),
                    instrument,
                    order.client_order_id(),
                    Some(account),
                    UUID4::new(),
                    UnixNanos::default(),
                    UnixNanos::default(),
                    false,
                    Some(venue_order_id),
                    None,
                ))
            } else {
                TestOrderEventStubs::canceled(&order, account, Some(venue_order_id))
            };

            cache.borrow_mut().update_order(&event).unwrap();
            orders.push((order, venue_order_id));
        }

        client
            .cancel_all_orders(CancelAllOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                order_side,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();

        // The disconnected transport rejects signed cancels, exposing selection
        // and event ownership through the existing dispatch failure path.
        let mut actual = Vec::new();

        for _ in &expected_indices {
            match recv_order_event(&mut rx).await {
                OrderEventAny::CancelDenied(event) => {
                    assert!(
                        event
                            .reason
                            .contains("Lighter cancel_order dispatch failed")
                    );
                    assert!(event.reason.contains("handler unavailable"));
                    assert_eq!(event.trader_id, trader_id());
                    assert_eq!(event.account_id, Some(account_id()));
                    actual.push((
                        event.client_order_id,
                        event.strategy_id,
                        event.instrument_id,
                        event.venue_order_id,
                    ));
                }
                event => panic!("expected cancel rejected event, was {event:?}"),
            }
        }

        let mut expected: Vec<_> = expected_indices
            .iter()
            .map(|&index| {
                let (order, venue_order_id) = &orders[index];

                (
                    order.client_order_id(),
                    order.strategy_id(),
                    order.instrument_id(),
                    Some(*venue_order_id),
                )
            })
            .collect();

        actual.sort();
        expected.sort();

        assert_eq!(actual, expected);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err()
        );
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);

        for (order, _) in orders {
            assert_eq!(
                client
                    .dispatch
                    .pending_order_action(&order.client_order_id()),
                None
            );
        }

        if empty {
            assert_nonce_reusable(&client.dispatch);
        }
    }

    #[rstest]
    #[case::accepted(false)]
    #[case::pending_cancel(true)]
    #[tokio::test]
    async fn cancel_all_orders_prepare_failure_denies_open_order(#[case] pending_cancel: bool) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-CANCEL-ALL-NO-VOI");
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("123");
        if pending_cancel {
            cache_pending_cancel_order(&cache, order, venue_order_id, None);
        } else {
            cache_accepted_order(&cache, order, venue_order_id, Some(client_id()));
        }

        let status = cache.borrow().order(&client_order_id).unwrap().status();

        let command = CancelAllOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            Some(OrderSide::Buy),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.cancel_all_orders(command).unwrap();

        let OrderEventAny::CancelDenied(denied) = recv_order_event(&mut rx).await else {
            panic!("Expected cancel denial");
        };

        assert_eq!(denied.client_order_id, client_order_id);
        assert_eq!(denied.instrument_id, instrument_id);
        assert_eq!(
            cache.borrow().order(&client_order_id).unwrap().status(),
            status
        );

        assert_nonce_reusable(&client.dispatch);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "cancel-all prepare failure must not emit an invalid cancel rejection",
        );
    }

    #[tokio::test]
    async fn cancel_order_nonce_prepare_failure_emits_cancel_denied() {
        let mut config = test_config();
        config.base_url_http = Some(spawn_next_nonce_server(100).await);
        let (client, cache, mut rx) = create_execution_client_with_config(config);
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-CANCEL-NONCE-FAIL");
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("123");
        cache_pending_cancel_order(&cache, order, venue_order_id, None);

        let window = i64::from(client.dispatch.nonce_manager.skip_window());
        for _ in 0..window {
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
        }

        let command = CancelOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.cancel_order(command).unwrap();

        let rejected = recv_order_event(&mut rx).await;
        match rejected {
            OrderEventAny::CancelDenied(event) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.venue_order_id, Some(venue_order_id));
                assert!(event.reason.contains("failed to allocate Lighter nonce"),);
                assert!(event.reason.contains("skip-window exhausted"));
            }
            event => panic!("expected cancel rejected event, was {event:?}"),
        }

        wait_for_spawned_tasks(&client).await;
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            100,
        );
    }

    struct CancelProbe {
        command: CancelOrder,
        identity: (u64, i64),
        token: CancellationToken,
        status: OrderStatus,
    }

    impl CancelProbe {
        fn cache(
            client: &LighterExecutionClient,
            cache: &Rc<RefCell<Cache>>,
            instrument_id: InstrumentId,
            marked: bool,
        ) -> Self {
            let mut factory = test_order_factory();
            let order = test_limit_order(&mut factory, instrument_id, "O-CANCEL-PROBE");
            let client_order_id = order.client_order_id();
            let venue_order_id = VenueOrderId::from("123");

            let command = CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                client_order_id,
                Some(venue_order_id),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );

            if marked {
                cache_pending_cancel_order(cache, order, venue_order_id, Some(command.command_id));
            } else {
                cache_accepted_order(cache, order, venue_order_id, Some(client_id()));
            }

            let epoch = client.ws_client.connection_epoch();
            let nonce = client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
            client
                .dispatch
                .nonce_manager
                .ack_success(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX, nonce)
                .unwrap();
            client
                .dispatch
                .register_cancel_command(client_order_id, command.command_id, marked);
            client.dispatch.promote_pending_cancel(
                &client_order_id,
                command.command_id,
                epoch,
                nonce,
                marked,
            );
            let token = client
                .dispatch
                .pending_cancel_token(&client_order_id, epoch, nonce)
                .unwrap();

            Self {
                command,
                identity: (epoch, nonce),
                token,
                status: if marked {
                    OrderStatus::PendingCancel
                } else {
                    OrderStatus::Accepted
                },
            }
        }

        fn pending_command(&self, cache: &Rc<RefCell<Cache>>) -> CancelOrder {
            let mut command = self.command.clone();
            command.command_id = UUID4::new();
            apply_pending_cancel(
                cache,
                command.instrument_id,
                command.client_order_id,
                command.venue_order_id.unwrap(),
                Some(command.command_id),
            );
            command
        }

        fn assert_preserved(
            &self,
            client: &LighterExecutionClient,
            cache: &Rc<RefCell<Cache>>,
            command: &CancelOrder,
            event: &OrderEventAny,
        ) {
            let OrderEventAny::CancelDenied(denied) = event else {
                panic!("Expected local cancel denial, was {event:?}");
            };

            cache.borrow_mut().update_order(event).unwrap();
            let id = self.command.client_order_id;
            let cached = cache.borrow().try_order_owned(&id).unwrap();
            assert_eq!(denied.causation_id, Some(command.command_id));
            assert_eq!(denied.trader_id, command.trader_id);
            assert_eq!(denied.strategy_id, command.strategy_id);
            assert_eq!(denied.instrument_id, command.instrument_id);
            assert_eq!(denied.client_order_id, command.client_order_id);
            assert_eq!(denied.venue_order_id, command.venue_order_id);
            assert_eq!(cached.status(), self.status);
            assert_eq!(cached.quantity(), Quantity::from("0.1000"));
            assert_eq!(cached.price(), Some(Price::from("2361.31")));
            assert_eq!(cached.venue_order_id(), self.command.venue_order_id);
            assert_eq!(
                cached.has_pending_cancel_command(),
                self.status == OrderStatus::PendingCancel
            );
            assert_eq!(
                client.dispatch.pending_order_action(&id),
                Some(PendingOrderAction::cancel(
                    self.status == OrderStatus::PendingCancel
                ))
            );
            assert_eq!(
                client.dispatch.pending_cancel_identity(&id),
                Some((self.command.command_id, self.identity))
            );
            assert!(!self.token.is_cancelled());
            assert!(
                !client
                    .dispatch
                    .pending_cancel_token(&id, self.identity.0, self.identity.1)
                    .unwrap()
                    .is_cancelled()
            );
            assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        }
    }

    #[rstest]
    #[case::marked(true)]
    #[case::unmarked(false)]
    #[tokio::test]
    async fn cancel_order_nonce_failure_preserves_existing_probe(#[case] marked: bool) {
        let mut config = test_config();
        config.base_url_http = Some(spawn_next_nonce_server(100).await);
        let (client, cache, mut rx) = create_execution_client_with_config(config);
        let instrument_id = register_test_instrument(&client, &cache);
        let probe = CancelProbe::cache(&client, &cache, instrument_id, marked);
        let command = probe.pending_command(&cache);
        let window = i64::from(client.dispatch.nonce_manager.skip_window());
        for _ in 0..window {
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
        }

        client.cancel_order(command.clone()).unwrap();
        let event = recv_order_event(&mut rx).await;
        wait_for_spawned_tasks(&client).await;
        probe.assert_preserved(&client, &cache, &command, &event);

        let OrderEventAny::CancelDenied(denied) = event else {
            unreachable!()
        };

        assert!(denied.reason.contains("skip-window exhausted"));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::marked(true)]
    #[case::unmarked(false)]
    #[tokio::test]
    async fn batch_cancel_validation_failure_preserves_existing_probe(#[case] marked: bool) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let probe = CancelProbe::cache(&client, &cache, instrument_id, marked);
        let mut command = probe.pending_command(&cache);
        command.venue_order_id = Some(VenueOrderId::from("invalid"));
        client
            .batch_cancel_orders(BatchCancelOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                vec![command.clone()],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        let event = recv_order_event(&mut rx).await;
        probe.assert_preserved(&client, &cache, &command, &event);

        let OrderEventAny::CancelDenied(denied) = event else {
            unreachable!()
        };

        assert!(denied.reason.contains("not an integer index"));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::single_marked(false, true)]
    #[case::single_unmarked(false, false)]
    #[case::batch_marked(true, true)]
    #[case::batch_unmarked(true, false)]
    #[tokio::test]
    async fn cancel_order_send_failure_preserves_existing_probe(
        #[case] batch: bool,
        #[case] marked: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let probe = CancelProbe::cache(&client, &cache, instrument_id, marked);
        let command = probe.pending_command(&cache);

        if batch {
            client
                .batch_cancel_orders(BatchCancelOrders::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    instrument_id,
                    vec![command.clone()],
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                ))
                .unwrap();
        } else {
            client.cancel_order(command.clone()).unwrap();
        }

        let event = recv_order_event(&mut rx).await;
        probe.assert_preserved(&client, &cache, &command, &event);

        let OrderEventAny::CancelDenied(denied) = event else {
            unreachable!()
        };

        assert!(denied.reason.contains("handler unavailable"));
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::not_sent(false)]
    #[case::ambiguous(true)]
    #[tokio::test]
    async fn batch_cancel_orders_send_failure_preserves_delivery_semantics(
        #[case] ambiguous: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let cancels = ["O-BATCH-CANCEL-A", "O-BATCH-CANCEL-B"]
            .iter()
            .enumerate()
            .map(|(i, id)| {
                let order = test_limit_order(&mut factory, instrument_id, id);
                let client_order_id = order.client_order_id();
                let venue_order_id = VenueOrderId::from(format!("{}", 123 + i).as_str());
                cache_pending_cancel_order(&cache, order, venue_order_id, None);

                CancelOrder::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    instrument_id,
                    client_order_id,
                    Some(venue_order_id),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                )
            })
            .collect::<Vec<_>>();

        let command = BatchCancelOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            cancels.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        if ambiguous {
            client.ws_client.drop_next_send_tx_result_for_test().await;
        }

        client.batch_cancel_orders(command).unwrap();

        if ambiguous {
            wait_for_unacknowledged_sends(&client, 2).await;
            assert!(rx.try_recv().is_err());
            let pending = client.dispatch.pending_sendtx.lock().clone();
            assert_eq!(pending.len(), 2);
            assert_eq!(pending[0].batch_id, pending[1].batch_id);
            assert!(
                pending[0]
                    .batch_id
                    .as_ref()
                    .unwrap()
                    .starts_with("tx-batch:")
            );
            assert_eq!(pending[0].nonce, TEST_NEXT_NONCE);
            assert_eq!(pending[1].nonce, TEST_NEXT_NONCE + 1);

            for cancel in cancels {
                assert_eq!(
                    client
                        .dispatch
                        .pending_order_action(&cancel.client_order_id),
                    Some(PendingOrderAction::Cancel)
                );
            }

            assert_eq!(
                client
                    .dispatch
                    .nonce_manager
                    .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
                Some(TEST_NEXT_NONCE + 1)
            );
            return;
        }

        let first = recv_order_event(&mut rx).await;
        let second = recv_order_event(&mut rx).await;

        let rejected_ids = [first, second].map(|event| match event {
            OrderEventAny::CancelDenied(e) => {
                assert!(e.reason.contains("Lighter cancel_order dispatch failed"),);
                e.client_order_id
            }
            other => panic!("expected CancelDenied, was {other:?}"),
        });

        for cancel in cancels {
            assert!(rejected_ids.contains(&cancel.client_order_id));
            assert_eq!(
                client
                    .dispatch
                    .pending_order_action(&cancel.client_order_id),
                None,
            );
        }

        assert_nonce_reusable(&client.dispatch);
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            0,
            "local-send-failure must remove batch cancel pending entries",
        );
    }

    #[rstest]
    #[case::not_sent(false)]
    #[case::ambiguous(true)]
    #[tokio::test]
    async fn batch_cancel_duplicate_target_resolves_each_command(#[case] ambiguous: bool) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-DUPLICATE-CANCEL");
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("123");
        let first_id = UUID4::new();
        let second_id = UUID4::new();
        cache_pending_cancel_order(&cache, order, venue_order_id, Some(first_id));

        let pending = OrderPendingCancel::new(
            trader_id(),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(account_id()),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            Some(venue_order_id),
            Some(second_id),
        );

        cache
            .borrow_mut()
            .update_order(&OrderEventAny::PendingCancel(pending))
            .unwrap();

        let mut cancels = [first_id, second_id].map(|command_id| {
            CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                client_order_id,
                Some(venue_order_id),
                command_id,
                UnixNanos::default(),
                None,
                None,
                None,
            )
        });

        cancels[0].strategy_id = StrategyId::from("REQUESTER-031");

        if ambiguous {
            client.ws_client.drop_next_send_tx_result_for_test().await;
        }

        client
            .batch_cancel_orders(BatchCancelOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                cancels.to_vec(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        wait_until_async(
            || async { client.pending_tasks.is_empty() },
            BATCH_ACK_TIMEOUT + Duration::from_secs(2),
        )
        .await;
        let first = recv_order_event(&mut rx).await;

        let OrderEventAny::CancelDenied(denied) = &first else {
            panic!("expected duplicate command denial, was {first:?}");
        };

        assert_eq!(denied.causation_id, Some(first_id));
        assert_eq!(denied.client_order_id, client_order_id);
        assert_eq!(denied.strategy_id, strategy_id());
        assert_eq!(denied.instrument_id, instrument_id);
        assert_eq!(denied.venue_order_id, Some(venue_order_id));
        assert_eq!(denied.reason.as_str(), "Duplicate cancel target in batch");
        cache.borrow_mut().update_order(&first).unwrap();
        assert_eq!(
            cache.borrow().order_ref(&client_order_id).unwrap().status(),
            OrderStatus::PendingCancel
        );

        if ambiguous {
            let pending = client.dispatch.pending_sendtx.lock().clone();
            assert_eq!(pending.len(), 1);

            let PendingSendTxKind::Cancel { command_id, .. } = pending[0].kind else {
                panic!("expected one cancel transaction");
            };

            assert_eq!(command_id, Some(second_id));
            assert_eq!(pending[0].nonce, TEST_NEXT_NONCE);
            assert_eq!(
                client.dispatch.pending_order_action(&client_order_id),
                Some(PendingOrderAction::Cancel)
            );
        } else {
            let second = recv_order_event(&mut rx).await;

            let OrderEventAny::CancelDenied(denied) = &second else {
                panic!("expected unsent command denial, was {second:?}");
            };

            assert_eq!(denied.causation_id, Some(second_id));
            cache.borrow_mut().update_order(&second).unwrap();
            let cached = cache.borrow().try_order_owned(&client_order_id).unwrap();
            assert_eq!(cached.status(), OrderStatus::Accepted);
            assert_eq!(cached.quantity(), Quantity::from("0.1000"));
            assert!(!cached.has_pending_cancel_command());
            assert_eq!(client.dispatch.pending_sendtx_len(), 0);
            assert_eq!(client.dispatch.pending_order_action(&client_order_id), None);
            assert_nonce_reusable(&client.dispatch);
        }

        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::spill(16)]
    #[case::three(31)]
    #[tokio::test]
    async fn batch_cancel_orders_chunks_large_commands_on_send_failure(#[case] count: usize) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();

        let cancels = (0..count)
            .map(|i| {
                let order = test_limit_order(
                    &mut factory,
                    instrument_id,
                    &format!("O-BATCH-CANCEL-MAX-{i}"),
                );
                let id = order.client_order_id();
                let venue = VenueOrderId::from(format!("{}", 1_000 + i));
                cache_pending_cancel_order(&cache, order, venue, None);

                CancelOrder::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    instrument_id,
                    id,
                    Some(venue),
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                )
            })
            .collect::<Vec<_>>();

        let command = BatchCancelOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            cancels.clone(),
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.batch_cancel_orders(command).unwrap();

        let mut rejected = Vec::new();

        for _ in &cancels {
            match recv_order_event(&mut rx).await {
                OrderEventAny::CancelDenied(e) => {
                    assert!(e.reason.contains("Lighter cancel_order dispatch failed"));
                    rejected.push((e.client_order_id, e.venue_order_id));
                }
                other => panic!("expected CancelDenied, was {other:?}"),
            }
        }

        let mut expected: Vec<_> = cancels
            .iter()
            .map(|cancel| (cancel.client_order_id, cancel.venue_order_id))
            .collect();
        expected.sort();
        rejected.sort();
        assert_eq!(rejected, expected);

        for cancel in &cancels {
            assert_eq!(
                client
                    .dispatch
                    .pending_order_action(&cancel.client_order_id),
                None
            );
            assert_eq!(
                client
                    .dispatch
                    .pending_cancel_nonce(&cancel.client_order_id),
                None
            );
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
        );
        assert_nonce_reusable(&client.dispatch);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
    }

    #[rstest]
    fn cancel_order_from_cancel_all_preserves_tracing_ids() {
        let instrument_id = InstrumentId::from("ETH-PERP.LIGHTER");
        let client_order_id = ClientOrderId::from("O-CANCEL-ALL-CHILD");
        let command_id = UUID4::new();
        let correlation_id = UUID4::new();
        let causation_id = UUID4::new();
        let ts_init = UnixNanos::default();

        let cmd = CancelAllOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            Some(OrderSide::Buy),
            command_id,
            ts_init,
            None,
            Some(correlation_id),
            Some(causation_id),
        );

        let owner = StrategyId::from("S-002");
        let order_cmd = cancel_order_from_cancel_all(&cmd, client_order_id, owner);

        assert_eq!(order_cmd.trader_id, trader_id());
        assert_eq!(order_cmd.client_id, Some(client_id()));
        assert_eq!(order_cmd.strategy_id, owner);
        assert_eq!(order_cmd.instrument_id, instrument_id);
        assert_eq!(order_cmd.client_order_id, client_order_id);
        assert_eq!(order_cmd.venue_order_id, None);
        assert_eq!(order_cmd.command_id, causation_id);
        assert_eq!(order_cmd.ts_init, ts_init);
        assert_eq!(order_cmd.params, None);
        assert_eq!(order_cmd.correlation_id, Some(correlation_id));
        assert_eq!(order_cmd.causation_id, Some(causation_id));

        let direct_cmd = CancelAllOrders::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            Some(OrderSide::Buy),
            command_id,
            ts_init,
            None,
            Some(correlation_id),
            None,
        );

        let direct_order_cmd = cancel_order_from_cancel_all(&direct_cmd, client_order_id, owner);

        assert_eq!(direct_order_cmd.command_id, command_id);
        assert_eq!(direct_order_cmd.correlation_id, Some(correlation_id));
        assert_eq!(direct_order_cmd.causation_id, None);
    }

    #[rstest]
    #[case::not_sent(false)]
    #[case::ambiguous(true)]
    #[tokio::test]
    async fn batch_modify_orders_send_failure_preserves_delivery_semantics(
        #[case] ambiguous: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();

        let modifies: Vec<_> = (0..2)
            .map(|i| {
                let order =
                    test_limit_order(&mut factory, instrument_id, &format!("O-BATCH-MODIFY-{i}"));
                let id = order.client_order_id();
                cache_order(&cache, order);

                ModifyOrder::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    instrument_id,
                    id,
                    Some(VenueOrderId::from(format!("{}", 123 + i))),
                    Some(Quantity::from("0.2000")),
                    Some(Price::from("2362.00")),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                )
            })
            .collect();

        if ambiguous {
            client.ws_client.drop_next_send_tx_result_for_test().await;
        }

        client
            .batch_modify_orders(BatchModifyOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                modifies.clone(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();

        if ambiguous {
            wait_for_unacknowledged_sends(&client, 2).await;
            assert!(rx.try_recv().is_err());
            let pending = client.dispatch.pending_sendtx.lock().clone();
            assert_eq!(pending.len(), 2);
            assert_eq!(pending[0].batch_id, pending[1].batch_id);
            assert!(
                pending[0]
                    .batch_id
                    .as_ref()
                    .unwrap()
                    .starts_with(TX_BATCH_ID_PREFIX)
            );
            assert_eq!(pending[0].nonce, TEST_NEXT_NONCE);
            assert_eq!(pending[1].nonce, TEST_NEXT_NONCE + 1);

            for modify in &modifies {
                assert_eq!(
                    client
                        .dispatch
                        .pending_order_action(&modify.client_order_id),
                    Some(PendingOrderAction::Modify)
                );
            }
        } else {
            let mut ids = Vec::new();

            for _ in 0..2 {
                match recv_order_event(&mut rx).await {
                    OrderEventAny::ModifyDenied(e) => {
                        assert!(e.reason.contains("Lighter modify_order dispatch failed"));
                        assert_eq!(e.instrument_id, instrument_id);
                        assert_eq!(e.strategy_id, strategy_id());
                        ids.push((e.client_order_id, e.venue_order_id));
                    }
                    other => panic!("expected ModifyDenied, was {other:?}"),
                }
            }

            ids.sort();
            let mut expected: Vec<_> = modifies
                .iter()
                .map(|modify| (modify.client_order_id, modify.venue_order_id))
                .collect();
            expected.sort();
            assert_eq!(ids, expected);
            assert_eq!(client.dispatch.pending_sendtx_len(), 0);

            for modify in &modifies {
                assert_eq!(
                    client
                        .dispatch
                        .pending_order_action(&modify.client_order_id),
                    None
                );
            }

            assert_nonce_reusable(&client.dispatch);
        }
    }

    #[tokio::test]
    async fn batch_modify_orders_rejects_invalid_child_and_dispatches_supported() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let mut modifies = Vec::new();

        for (id, venue_id) in [("O-MODIFY-INVALID", "invalid"), ("O-MODIFY-VALID", "456")] {
            let order = test_limit_order(&mut factory, instrument_id, id);
            let client_order_id = order.client_order_id();
            cache_order(&cache, order);
            modifies.push(ModifyOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                client_order_id,
                Some(VenueOrderId::from(venue_id)),
                Some(Quantity::from("0.2000")),
                Some(Price::from("2362.00")),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ));
        }

        client.ws_client.drop_next_send_tx_result_for_test().await;
        client
            .batch_modify_orders(BatchModifyOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                modifies.clone(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();
        let event = recv_order_event(&mut rx).await;

        let OrderEventAny::ModifyDenied(event) = event else {
            panic!("expected invalid-child rejection")
        };

        assert_eq!(event.client_order_id, modifies[0].client_order_id);
        assert_eq!(event.venue_order_id, modifies[0].venue_order_id);
        assert!(event.reason.contains("invalid"));
        wait_until_async(
            || async { client.dispatch.pending_sendtx_len() == 1 },
            Duration::from_secs(15),
        )
        .await;
        let pending = client.dispatch.pending_sendtx.lock().clone();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].nonce, TEST_NEXT_NONCE);
        assert!(
            matches!(&pending[0].kind, PendingSendTxKind::Modify { client_order_id, .. } if *client_order_id == modifies[1].client_order_id)
        );
        assert_eq!(
            client
                .dispatch
                .pending_order_action(&modifies[0].client_order_id),
            None
        );
        assert_eq!(
            client
                .dispatch
                .pending_order_action(&modifies[1].client_order_id),
            Some(PendingOrderAction::Modify)
        );
        assert!(rx.try_recv().is_err());
    }

    #[rstest]
    #[case::empty(0)]
    #[case::full(15)]
    #[case::spill(16)]
    #[case::three(31)]
    #[tokio::test]
    async fn batch_modify_orders_chunks_large_commands_on_send_failure(#[case] count: usize) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();

        let modifies: Vec<_> = (0..count)
            .map(|i| {
                let order =
                    test_limit_order(&mut factory, instrument_id, &format!("O-BATCH-SIZE-{i}"));
                let id = order.client_order_id();
                cache_order(&cache, order);

                ModifyOrder::new(
                    trader_id(),
                    Some(client_id()),
                    strategy_id(),
                    instrument_id,
                    id,
                    Some(VenueOrderId::from(format!("{}", 123 + i))),
                    Some(Quantity::from("0.2000")),
                    Some(Price::from("2362.00")),
                    None,
                    UUID4::new(),
                    UnixNanos::default(),
                    None,
                    None,
                    None,
                )
            })
            .collect();

        client
            .batch_modify_orders(BatchModifyOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                modifies.clone(),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();

        let mut rejected = Vec::new();

        for _ in &modifies {
            match recv_order_event(&mut rx).await {
                OrderEventAny::ModifyDenied(e) => {
                    assert!(e.reason.contains("Lighter modify_order dispatch failed"));
                    rejected.push((e.client_order_id, e.venue_order_id));
                }
                other => panic!("expected ModifyDenied, was {other:?}"),
            }
        }

        let mut expected: Vec<_> = modifies
            .iter()
            .map(|modify| (modify.client_order_id, modify.venue_order_id))
            .collect();
        expected.sort();
        rejected.sort();
        assert_eq!(rejected, expected);

        for modify in &modifies {
            assert_eq!(
                client
                    .dispatch
                    .pending_order_action(&modify.client_order_id),
                None
            );
            assert_eq!(
                client
                    .dispatch
                    .pending_cancel_nonce(&modify.client_order_id),
                None
            );
        }

        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
        );
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::modify(false, false)]
    #[case::batch_modify(false, true)]
    #[case::cancel(true, false)]
    #[case::batch_cancel(true, true)]
    #[tokio::test]
    async fn command_admission_failure_denies_each_unsent_child(
        #[case] cancel: bool,
        #[case] batch: bool,
        #[values(false, true)] shutdown: bool,
    ) {
        let (mut client, cache, mut receiver) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();

        let count = if batch { 2 } else { 1 };
        let mut modifies = Vec::new();
        let mut cancels = Vec::new();
        let mut expected = Vec::new();

        for index in 0..count {
            let order = test_limit_order(&mut factory, instrument, &format!("O-ADMISSION-{index}"));
            let id = order.client_order_id();
            let venue = VenueOrderId::from(format!("{}", 123 + index));
            cache_accepted_order(&cache, order, venue, Some(client_id()));
            let cause = UUID4::new();
            expected.push((id, venue, cause));
            modifies.push(ModifyOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument,
                id,
                Some(venue),
                Some(Quantity::from("0.2000")),
                Some(Price::from("2362.00")),
                None,
                cause,
                17.into(),
                None,
                None,
                None,
            ));
            cancels.push(CancelOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument,
                id,
                Some(venue),
                cause,
                19.into(),
                None,
                None,
                None,
            ));
        }

        let before = expected
            .iter()
            .map(|(id, _, _)| cache.borrow().order(id).unwrap().clone())
            .collect::<Vec<_>>();

        if shutdown {
            client.begin_session_shutdown();
        } else {
            client.credential = None;
        }

        let result = match (cancel, batch) {
            (false, false) => client.modify_order(modifies.remove(0)),
            (false, true) => client.batch_modify_orders(BatchModifyOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument,
                modifies,
                UUID4::new(),
                23.into(),
                None,
                None,
                None,
            )),
            (true, false) => client.cancel_order(cancels.remove(0)),
            (true, true) => client.batch_cancel_orders(BatchCancelOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument,
                cancels,
                UUID4::new(),
                29.into(),
                None,
                None,
                None,
            )),
        };

        assert_eq!(result.is_err(), !shutdown || batch);

        for ((id, venue, cause), original) in expected.into_iter().zip(before) {
            let event = match receiver.try_recv().unwrap() {
                ExecutionEvent::Order(event) => event,
                other => panic!("expected command denial, was {other:?}"),
            };

            let (actual_id, actual_instrument, actual_strategy, actual_venue, actual_cause, reason) =
                match event {
                    OrderEventAny::ModifyDenied(event) if !cancel => (
                        event.client_order_id,
                        event.instrument_id,
                        event.strategy_id,
                        event.venue_order_id,
                        event.causation_id,
                        event.reason,
                    ),
                    OrderEventAny::CancelDenied(event) if cancel => (
                        event.client_order_id,
                        event.instrument_id,
                        event.strategy_id,
                        event.venue_order_id,
                        event.causation_id,
                        event.reason,
                    ),
                    other => panic!("unexpected command outcome {other:?}"),
                };

            assert_eq!(
                (
                    actual_id,
                    actual_instrument,
                    actual_strategy,
                    actual_venue,
                    actual_cause
                ),
                (id, instrument, strategy_id(), Some(venue), Some(cause))
            );
            assert_eq!(
                reason.as_str(),
                if shutdown {
                    "Lighter task admission is closed"
                } else if cancel {
                    "Lighter execution client cannot cancel without credentials"
                } else {
                    "Lighter execution client cannot modify without credentials"
                }
            );
            assert_eq!(
                serde_json::to_value(cache.borrow().order(&id).unwrap().clone()).unwrap(),
                serde_json::to_value(&original).unwrap()
            );
            assert_eq!(client.dispatch.pending_order_action(&id), None);
        }

        assert!(matches!(
            receiver.try_recv(),
            Err(tokio::sync::mpsc::error::TryRecvError::Empty)
        ));
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[tokio::test]
    async fn modify_order_send_failure_emits_modify_denied_and_rolls_back() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-MODIFY-FAIL");
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("123");
        cache_order(&cache, order);

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.modify_order(command).unwrap();

        let rejected = recv_order_event(&mut rx).await;
        match rejected {
            OrderEventAny::ModifyDenied(event) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.instrument_id, instrument_id);
                assert_eq!(event.venue_order_id, Some(venue_order_id));
                assert!(
                    event
                        .reason
                        .contains("Lighter modify_order dispatch failed"),
                );
                assert!(event.reason.contains("handler unavailable"));
            }
            event => panic!("expected modify rejected event, was {event:?}"),
        }

        assert_nonce_reusable(&client.dispatch);
        assert_eq!(
            client.dispatch.pending_sendtx_len(),
            0,
            "local-send-failure must remove the pending modify entry",
        );
        assert_eq!(client.dispatch.pending_order_action(&client_order_id), None);
    }

    #[tokio::test]
    async fn modify_order_unknown_send_outcome_retains_pending_state() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-MODIFY-UNKNOWN");
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("123");
        cache_order(&cache, order);
        client.ws_client.drop_next_send_tx_result_for_test().await;

        client
            .modify_order(ModifyOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                client_order_id,
                Some(venue_order_id),
                Some(Quantity::from("0.2000")),
                Some(Price::from("2362.00")),
                None,
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();

        wait_for_unacknowledged_sends(&client, 1).await;
        assert!(
            rx.try_recv().is_err(),
            "unknown outcome must not emit OrderModifyRejected"
        );
        assert_eq!(client.dispatch.pending_sendtx_len(), 1);
        assert_eq!(
            client.dispatch.pending_order_action(&client_order_id),
            Some(PendingOrderAction::Modify),
        );
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .last_issued(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX),
            Some(TEST_NEXT_NONCE),
        );
    }

    #[rstest]
    #[case::uncached_order(false, "order not found in cache")]
    #[case::uncached_instrument(true, "instrument not found in cache")]
    #[tokio::test]
    async fn modify_order_prepare_failure_emits_modify_denied(
        #[case] cache_order_without_instrument: bool,
        #[case] expected_reason: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let venue_order_id = VenueOrderId::from("123");

        let (instrument_id, client_order_id) = if cache_order_without_instrument {
            let instrument_id =
                client
                    .registry
                    .insert(TEST_MARKET_INDEX, "ETH", LighterProductType::Perp);
            let mut factory = test_order_factory();
            let order = test_limit_order(&mut factory, instrument_id, "O-MODIFY-NO-INSTRUMENT");
            let id = order.client_order_id();
            cache_order(&cache, order);
            (instrument_id, id)
        } else {
            let instrument_id = register_test_instrument(&client, &cache);
            (instrument_id, ClientOrderId::from("O-MODIFY-NO-CACHE"))
        };

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.modify_order(command).unwrap();

        match recv_order_event(&mut rx).await {
            OrderEventAny::ModifyDenied(event) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.instrument_id, instrument_id);
                assert_eq!(event.venue_order_id, Some(venue_order_id));
                assert!(event.reason.contains("Lighter modify_order failed"));
                assert!(event.reason.contains(expected_reason));
            }
            event => panic!("expected modify denied event, was {event:?}"),
        }

        assert_nonce_reusable(&client.dispatch);
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(client.dispatch.pending_order_action(&client_order_id), None);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), rx.recv())
                .await
                .is_err(),
            "prepare failure must emit exactly one modify denial",
        );
    }

    #[rstest]
    #[case::single(false)]
    #[case::batch(true)]
    #[tokio::test]
    async fn deny_admitted_modify_order_releases_deferred_ws_events(#[case] via_batch: bool) {
        use rust_decimal::Decimal;

        use crate::{
            common::enums::{
                LighterOrderKind, LighterOrderSide, LighterOrderStatus, LighterOrderTimeInForce,
                LighterTriggerStatus,
            },
            http::models::LighterOrder,
            websocket::dispatch::LIGHTER_INSTRUMENT_CACHE,
        };

        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let instrument = cache.borrow().instrument(&instrument_id).unwrap().clone();
        LIGHTER_INSTRUMENT_CACHE.insert(instrument_id, instrument);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-MODIFY-RELEASE-DEFERRED");
        let client_order_id = order.client_order_id();
        let client_order_index = client.dispatch.register_create_identity(&order).unwrap();
        let venue_order_id = VenueOrderId::from("777");
        client
            .dispatch
            .order_identity(&client_order_id)
            .unwrap()
            .bind_confirmed_venue_order_id(venue_order_id);
        client.dispatch.mark_accepted_emitted(client_order_id);
        cache_order(&cache, order);

        let deferred_cancel = LighterOrder {
            order_index: 777,
            client_order_index,
            order_id: "777".to_string(),
            order_version: None,
            client_order_id: client_order_index.to_string(),
            market_index: TEST_MARKET_INDEX,
            market_kind: None,
            market_symbol: None,
            owner_account_index: TEST_ACCOUNT_INDEX_I64,
            initial_base_amount: Decimal::new(1, 1),
            price: Decimal::from(2360),
            nonce: 1,
            remaining_base_amount: Decimal::new(1, 1),
            is_ask: false,
            base_size: 1000,
            base_price: 236_000,
            filled_base_amount: Decimal::ZERO,
            filled_quote_amount: Decimal::ZERO,
            side: Some(LighterOrderSide::Buy),
            order_type: LighterOrderKind::Limit,
            time_in_force: LighterOrderTimeInForce::GoodTillTime,
            reduce_only: false,
            trigger_price: Decimal::ZERO,
            order_expiry: 0,
            status: LighterOrderStatus::Canceled,
            trigger_status: LighterTriggerStatus::Na,
            trigger_time: 0,
            parent_order_index: 0,
            parent_order_id: "0".to_string(),
            to_trigger_order_id_0: "0".to_string(),
            to_trigger_order_id_1: "0".to_string(),
            to_cancel_order_id_0: "0".to_string(),
            integrator_fee_collector_index: "0".to_string(),
            integrator_taker_fee: Decimal::ZERO,
            integrator_maker_fee: Decimal::ZERO,
            order_flags: None,
            block_height: 1,
            timestamp: 1_700_000_000_000,
            created_at: 1_700_000_000_000,
            updated_at: 1_700_000_001_000,
            transaction_time: 1_700_000_000_000_000,
        };

        client
            .dispatch
            .order_events
            .lock()
            .entry(client_order_id)
            .or_default()
            .order = Some(deferred_cancel);

        // Non-numeric venue_order_id fails prepare_modify_order_plan after admission.
        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from("not-numeric")),
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        if via_batch {
            let batch = BatchModifyOrders::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                vec![command],
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            );

            client.batch_modify_orders(batch).unwrap();
        } else {
            client.modify_order(command).unwrap();
        }

        match recv_order_event(&mut rx).await {
            OrderEventAny::ModifyDenied(event) => {
                assert_eq!(event.client_order_id, client_order_id);
            }
            other => panic!("expected ModifyDenied, was {other:?}"),
        }

        match recv_order_event(&mut rx).await {
            OrderEventAny::Canceled(event) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.venue_order_id, Some(venue_order_id));
            }
            other => panic!("expected released deferred Canceled event, was {other:?}"),
        }

        assert!(client.dispatch.order_events.lock().is_empty());
        assert_eq!(client.dispatch.pending_order_action(&client_order_id), None);
    }

    #[rstest]
    #[case::default(None, "dispatch failed")]
    #[case::invalid(Some(serde_json::json!("0")), "market_order_slippage_bps must be an unsigned integer")]
    #[case::out_of_range(Some(serde_json::json!(10_000)), "market_order_slippage_bps must be in [0, 10000)")]
    #[tokio::test]
    async fn modify_stop_market_validates_slippage_and_derives_price_from_trigger(
        #[case] slippage: Option<serde_json::Value>,
        #[case] expected_reason: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = factory
            .stop_market()
            .instrument_id(instrument_id)
            .order_side(OrderSide::Sell)
            .quantity(Quantity::from("0.1000"))
            .trigger_price(Price::from("2300.00"))
            .client_order_id(ClientOrderId::from("O-MODIFY-STOP-MARKET"))
            .call();
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("123");
        cache_order(&cache, order);

        let params = slippage.map(|value| {
            serde_json::from_value(serde_json::json!({"market_order_slippage_bps": value})).unwrap()
        });

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            None,
            None,
            Some(Price::from("2310.00")),
            UUID4::new(),
            UnixNanos::default(),
            params,
            None,
            None,
        );

        client.modify_order(command).unwrap();

        let rejected = recv_order_event(&mut rx).await;
        match rejected {
            OrderEventAny::ModifyDenied(event) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.instrument_id, instrument_id);
                assert_eq!(event.venue_order_id, Some(venue_order_id));
                assert!(
                    event.reason.contains(expected_reason),
                    "expected {expected_reason}, was: {}",
                    event.reason,
                );
            }
            event => panic!("expected modify rejected event, was {event:?}"),
        }

        assert!(rx.try_recv().is_err());
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::sub_tick_quantity(false, Some("0.00001"), Some("2362.00"), None, "rounds to 0 ticks")]
    #[case::below_min_notional(
        false,
        Some("0.0001"),
        Some("2362.00"),
        None,
        "below Lighter min_quote_amount"
    )]
    #[case::sub_tick_trigger(true, None, None, Some("0.001"), "rounds to 0 ticks")]
    #[tokio::test]
    async fn modify_order_validation_denies_before_nonce_allocation(
        #[case] stop_market: bool,
        #[case] quantity: Option<&str>,
        #[case] price: Option<&str>,
        #[case] trigger_price: Option<&str>,
        #[case] expected_reason: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = if stop_market {
            factory
                .stop_market()
                .instrument_id(instrument_id)
                .order_side(OrderSide::Sell)
                .quantity(Quantity::from("0.1000"))
                .trigger_price(Price::from("2300.00"))
                .client_order_id(ClientOrderId::from("O-MODIFY-INVALID"))
                .call()
        } else {
            test_limit_order(&mut factory, instrument_id, "O-MODIFY-INVALID")
        };

        let client_order_id = order.client_order_id();
        cache_order(&cache, order);

        client
            .modify_order(ModifyOrder::new(
                trader_id(),
                Some(client_id()),
                strategy_id(),
                instrument_id,
                client_order_id,
                Some(VenueOrderId::from("123")),
                quantity.map(Quantity::from),
                price.map(Price::from),
                trigger_price.map(Price::from),
                UUID4::new(),
                UnixNanos::default(),
                None,
                None,
                None,
            ))
            .unwrap();

        assert_modify_denied_reason(&mut rx, expected_reason).await;
        assert_nonce_reusable(&client.dispatch);
    }

    #[tokio::test]
    async fn modify_order_nonce_prepare_failure_emits_modify_denied() {
        let mut config = test_config();
        config.base_url_http = Some(spawn_next_nonce_server(101).await);
        let (client, cache, mut rx) = create_execution_client_with_config(config);
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-MODIFY-NONCE-FAIL");
        let client_order_id = order.client_order_id();
        let venue_order_id = VenueOrderId::from("123");
        cache_order(&cache, order);

        let window = i64::from(client.dispatch.nonce_manager.skip_window());
        for _ in 0..window {
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap();
        }

        let command = ModifyOrder::new(
            trader_id(),
            Some(client_id()),
            strategy_id(),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            Some(Quantity::from("0.2000")),
            Some(Price::from("2362.00")),
            None,
            UUID4::new(),
            UnixNanos::default(),
            None,
            None,
            None,
        );

        client.modify_order(command).unwrap();

        let rejected = recv_order_event(&mut rx).await;
        match rejected {
            OrderEventAny::ModifyDenied(event) => {
                assert_eq!(event.client_order_id, client_order_id);
                assert_eq!(event.venue_order_id, Some(venue_order_id));
                assert!(event.reason.contains("failed to allocate Lighter nonce"),);
                assert!(event.reason.contains("skip-window exhausted"));
            }
            event => panic!("expected modify rejected event, was {event:?}"),
        }

        wait_for_spawned_tasks(&client).await;
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_eq!(
            client
                .dispatch
                .nonce_manager
                .next_nonce(TEST_ACCOUNT_INDEX_I64, TEST_API_KEY_INDEX)
                .unwrap(),
            101,
        );
    }

    fn test_market_order(
        factory: &mut OrderFactory,
        instrument_id: InstrumentId,
        client_order_id: &str,
        side: OrderSide,
    ) -> OrderAny {
        factory
            .market()
            .instrument_id(instrument_id)
            .order_side(side)
            .quantity(Quantity::from("0.1000"))
            .time_in_force(TimeInForce::Ioc)
            .client_order_id(ClientOrderId::from(client_order_id))
            .call()
    }

    fn add_test_quote(
        cache: &Rc<RefCell<Cache>>,
        instrument_id: InstrumentId,
        bid: &str,
        ask: &str,
    ) {
        let quote = QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from("1.0000"),
            Quantity::from("1.0000"),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        cache.borrow_mut().add_quote(quote).unwrap();
    }

    #[rstest]
    #[case::buy_default_slippage(OrderSide::Buy, None, 237_281)]
    #[case::sell_default_slippage(OrderSide::Sell, None, 234_820)]
    #[case::buy_zero_slippage_override(OrderSide::Buy, Some(0), 236_100)]
    fn prepare_market_order_plan_widens_quote_by_slippage(
        #[case] side: OrderSide,
        #[case] slippage_override: Option<u32>,
        #[case] expected_price_ticks: u32,
    ) {
        let (client, cache, _rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        add_test_quote(&cache, instrument_id, "2360.00", "2361.00");

        let mut factory = test_order_factory();
        let order = test_market_order(&mut factory, instrument_id, "O-MARKET-QUOTED", side);

        let params: Option<Params> = slippage_override.map(|bps| {
            serde_json::from_value(serde_json::json!({"market_order_slippage_bps": bps})).unwrap()
        });

        let plan = client
            .prepare_create_order_plan(&order, params.as_ref())
            .unwrap();

        assert_eq!(plan.price, expected_price_ticks);
        assert_eq!(
            plan.time_in_force,
            LighterTimeInForce::ImmediateOrCancel as u8
        );
    }

    #[rstest]
    #[case::sub_tick_quantity(false, "0.00001", "2361.31", "rounds to 0 ticks")]
    #[case::below_min_notional(false, "0.0010", "2361.31", "min_quote_amount")]
    #[case::sub_tick_trigger(true, "0.1000", "0.001", "rounds to 0 ticks")]
    #[tokio::test]
    async fn submit_order_validation_denies_before_nonce_allocation(
        #[case] stop_market: bool,
        #[case] quantity: &str,
        #[case] price: &str,
        #[case] expected_reason: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = if stop_market {
            factory
                .stop_market()
                .instrument_id(instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from(quantity))
                .trigger_price(Price::from(price))
                .client_order_id(ClientOrderId::from("O-SUBMIT-INVALID"))
                .call()
        } else {
            factory
                .limit()
                .instrument_id(instrument_id)
                .order_side(OrderSide::Buy)
                .quantity(Quantity::from(quantity))
                .price(Price::from(price))
                .client_order_id(ClientOrderId::from("O-SUBMIT-INVALID"))
                .call()
        };

        cache_order(&cache, order.clone());

        let command = SubmitOrder::from_order(
            &order,
            trader_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        let _ = client.submit_order(command);

        match recv_order_event(&mut rx).await {
            OrderEventAny::Denied(event) => {
                assert!(
                    event.reason.contains(expected_reason),
                    "expected {expected_reason} in reason, was {:?}",
                    event.reason,
                );
            }
            event => panic!("expected denied event, was {event:?}"),
        }

        assert_nonce_reusable(&client.dispatch);
    }

    #[tokio::test]
    async fn resolve_slippage_bps_prefers_params_over_config_default() {
        let config = LighterExecutionClientConfig {
            market_order_slippage_bps: 73,
            ..test_config()
        };

        let (client, _cache, _rx) = create_execution_client_with_config(config);
        assert_eq!(client.resolve_slippage_bps(None).unwrap(), 73);

        let override_params: Params =
            serde_json::from_value(serde_json::json!({"market_order_slippage_bps": 100})).unwrap();
        assert_eq!(
            client.resolve_slippage_bps(Some(&override_params)).unwrap(),
            100
        );

        let unrelated_params: Params =
            serde_json::from_value(serde_json::json!({"other_key": 999})).unwrap();
        assert_eq!(
            client
                .resolve_slippage_bps(Some(&unrelated_params))
                .unwrap(),
            73
        );
    }

    #[rstest]
    #[case::zero(serde_json::json!(0), Ok(0))]
    #[case::integer(serde_json::json!(37), Ok(37))]
    #[case::maximum(serde_json::json!(9_999), Ok(9_999))]
    #[case::out_of_range(serde_json::json!(10_000), Err("must be in [0, 10000)"))]
    #[case::maximum_u32(serde_json::json!(u32::MAX), Err("must be in [0, 10000)"))]
    #[case::float(serde_json::json!(0.0), Err("must be an unsigned integer"))]
    #[case::negative(serde_json::json!(-1), Err("must be an unsigned integer"))]
    #[case::string(serde_json::json!("0"), Err("must be an unsigned integer"))]
    #[case::null(serde_json::Value::Null, Err("must be an unsigned integer"))]
    #[case::boolean(serde_json::json!(false), Err("must be an unsigned integer"))]
    #[case::overflow(serde_json::json!(u64::from(u32::MAX) + 1), Err("exceeds u32 range"))]
    #[case::maximum_u64(serde_json::json!(u64::MAX), Err("exceeds u32 range"))]
    fn resolve_slippage_bps_validates_present_override(
        #[case] value: serde_json::Value,
        #[case] expected: Result<u32, &str>,
    ) {
        let (client, _cache, _rx) = create_execution_client();
        let params = serde_json::from_value(serde_json::json!({
            "market_order_slippage_bps": value,
        }))
        .unwrap();

        let result = client.resolve_slippage_bps(Some(&params));

        assert_eq!(
            result.map_err(|e| e.to_string()),
            expected.map_err(|reason| format!("Lighter market_order_slippage_bps {reason}")),
        );
    }

    #[tokio::test]
    async fn submit_order_denies_invalid_slippage_before_dispatch() {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();
        let order = test_limit_order(&mut factory, instrument_id, "O-SLIPPAGE-INVALID");
        cache_order(&cache, order.clone());
        let mut command = SubmitOrder::from_order(
            &order,
            trader_id(),
            Some(client_id()),
            None,
            UUID4::new(),
            UnixNanos::default(),
        );
        command.params = Some(
            serde_json::from_value(serde_json::json!({"market_order_slippage_bps": 0.0})).unwrap(),
        );

        client.submit_order(command).unwrap();

        match recv_order_event(&mut rx).await {
            OrderEventAny::Denied(event) => {
                assert_eq!(event.client_order_id, order.client_order_id());
                assert_eq!(
                    event.reason,
                    "VALIDATION_FAILED: Lighter submit_order failed: Lighter market_order_slippage_bps must be an unsigned integer",
                );
            }
            event => panic!("expected denied event, was {event:?}"),
        }

        assert!(rx.try_recv().is_err());
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::out_of_range(10_000, "market_order_slippage_bps must be in [0, 10000)")]
    #[case::overflow(u64::from(u32::MAX) + 1, "market_order_slippage_bps exceeds u32 range")]
    #[tokio::test]
    async fn submit_order_list_denies_invalid_slippage_before_dispatch(
        #[values(false, true)] grouped: bool,
        #[case] value: u64,
        #[case] expected_reason: &str,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument_id = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();

        let orders = if grouped {
            test_native_group(instrument_id, LighterGroupingType::OneCancelsTheOther)
        } else {
            vec![
                test_limit_order(&mut factory, instrument_id, "O-SLIPPAGE-LIST-A"),
                test_limit_order(&mut factory, instrument_id, "O-SLIPPAGE-LIST-B"),
            ]
        };

        for order in &orders {
            cache_order(&cache, order.clone());
        }

        let mut command = submit_order_list_command(&orders, "OL-SLIPPAGE-INVALID");
        command.params = Some(
            serde_json::from_value(serde_json::json!({
                "market_order_slippage_bps": value,
            }))
            .unwrap(),
        );

        client.submit_order_list(command).unwrap();

        for order in &orders {
            match recv_order_event(&mut rx).await {
                OrderEventAny::Denied(event) => {
                    assert_eq!(event.client_order_id, order.client_order_id());
                    assert!(event.reason.contains(expected_reason));
                }
                event => panic!("expected denied event, was {event:?}"),
            }
        }

        assert!(rx.try_recv().is_err());
        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case("expire_maker", "account_index", 0, 0)]
    #[case("expire_maker", "master_account_index", 0, 1)]
    #[case("expire_taker", "account_index", 1, 0)]
    #[case("EXPIRE_TAKER", "MASTER_ACCOUNT_INDEX", 1, 1)]
    #[case("cancel_both", "account_index", 2, 0)]
    #[case("cancel_both", "master_account_index", 2, 1)]
    #[case("reduce", "account_index", 3, 0)]
    fn resolve_self_trade_params(
        #[case] behavior: &str,
        #[case] equality: &str,
        #[case] expected_behavior: u8,
        #[case] expected_equality: u8,
    ) {
        let (client, _cache, _rx) = create_execution_client();
        let params: Params = serde_json::from_value(serde_json::json!({
            "self_trade_behavior_mode": behavior,
            "self_trade_equality_mode": equality,
        }))
        .unwrap();

        let attrs = client.resolve_create_attributes(Some(&params)).unwrap();

        assert_eq!(
            attrs,
            L2TxAttributes {
                self_trade_behavior_mode: Some(
                    serde_json::from_value(serde_json::json!(expected_behavior)).unwrap()
                ),
                self_trade_equality_mode: Some(
                    serde_json::from_value(serde_json::json!(expected_equality)).unwrap()
                ),
                ..Default::default()
            }
        );
    }

    #[rstest]
    fn resolve_self_trade_defaults_are_explicit() {
        let (client, _cache, _rx) = create_execution_client();
        let attrs = client.resolve_create_attributes(None).unwrap();

        assert_eq!(
            attrs,
            L2TxAttributes {
                self_trade_behavior_mode: Some(LighterSelfTradeBehaviorMode::ExpireMaker),
                self_trade_equality_mode: Some(LighterSelfTradeEqualityMode::AccountIndex),
                ..Default::default()
            }
        );
    }

    #[rstest]
    #[case(serde_json::json!({"self_trade_behavior_mode": "unknown"}), "invalid Lighter self_trade_behavior_mode")]
    #[case(serde_json::json!({"self_trade_equality_mode": "unknown"}), "invalid Lighter self_trade_equality_mode")]
    #[case(serde_json::json!({"self_trade_behavior_mode": 1}), "Lighter self_trade_behavior_mode must be a string")]
    #[case(serde_json::json!({"self_trade_equality_mode": null}), "Lighter self_trade_equality_mode must be a string")]
    #[case(serde_json::json!({"self_trade_behavior_mode": "reduce", "self_trade_equality_mode": "master_account_index"}), "Lighter reduce self-trade behavior cannot combine with master-account equality")]
    fn resolve_self_trade_rejects_invalid_params(
        #[case] value: serde_json::Value,
        #[case] expected: &str,
    ) {
        let (client, _cache, _rx) = create_execution_client();
        let params: Params = serde_json::from_value(value).unwrap();

        let error = client.resolve_create_attributes(Some(&params)).unwrap_err();

        assert_eq!(error.to_string(), expected);
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::single(false, false)]
    #[case::list(true, false)]
    #[case::group(true, true)]
    #[tokio::test]
    async fn submit_self_trade_invalid_combination_denies_before_dispatch(
        #[case] list: bool,
        #[case] grouped: bool,
    ) {
        let (client, cache, mut rx) = create_execution_client();
        let instrument = register_test_instrument(&client, &cache);
        let mut factory = test_order_factory();

        let orders = if grouped {
            test_native_group(
                instrument,
                LighterGroupingType::OneTriggersOneCancelsTheOther,
            )
        } else {
            vec![test_limit_order(
                &mut factory,
                instrument,
                "O-SELF-TRADE-INVALID",
            )]
        };

        for order in &orders {
            cache_order(&cache, order.clone());
        }

        let params: Params = serde_json::from_value(serde_json::json!({
            "self_trade_behavior_mode": "reduce",
            "self_trade_equality_mode": "master_account_index",
        }))
        .unwrap();

        if list {
            let mut command = submit_order_list_command(&orders, "OL-SELF-TRADE-INVALID");
            command.params = Some(params);
            client.submit_order_list(command).unwrap();
        } else {
            let mut command = SubmitOrder::from_order(
                &orders[0],
                trader_id(),
                Some(client_id()),
                None,
                UUID4::new(),
                UnixNanos::default(),
            );
            command.params = Some(params);
            client.submit_order(command).unwrap();
        }

        for order in &orders {
            match recv_order_event(&mut rx).await {
                OrderEventAny::Denied(event) => {
                    assert_eq!(event.client_order_id, order.client_order_id());
                    assert!(event.reason.contains("Lighter reduce self-trade behavior cannot combine with master-account equality"));
                }
                event => panic!("expected OrderDenied, was {event:?}"),
            }
        }

        assert_eq!(client.dispatch.pending_sendtx_len(), 0);
        assert_nonce_reusable(&client.dispatch);
    }

    #[rstest]
    #[case::lighter_mainnet(
        LighterDeployment::Lighter,
        LighterEnvironment::Mainnet,
        Some(LIGHTER_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX)
    )]
    #[case::lighter_testnet(LighterDeployment::Lighter, LighterEnvironment::Testnet, None)]
    #[case::robinhood_mainnet(
        LighterDeployment::Robinhood,
        LighterEnvironment::Mainnet,
        Some(LIGHTER_ROBINHOOD_NAUTILUS_INTEGRATOR_ACCOUNT_INDEX)
    )]
    #[case::robinhood_testnet(LighterDeployment::Robinhood, LighterEnvironment::Testnet, None)]
    fn integrator_attributes_follow_deployment(
        #[case] deployment: LighterDeployment,
        #[case] environment: LighterEnvironment,
        #[case] expected: Option<u64>,
    ) {
        let mut config = test_config();
        config.deployment = deployment;
        config.environment = environment;
        config.venue = Some(*LIGHTER_VENUE);
        let (client, _cache, _rx) = create_execution_client_with_config(config);

        assert_eq!(client.integrator_account_index(), expected);
        assert_eq!(
            integrator_attributes(expected),
            L2TxAttributes {
                integrator_account_index: expected.unwrap_or_default(),
                ..Default::default()
            },
        );
    }

    #[rstest]
    fn register_cloid_in_submit_path_uses_probed_index_on_collision() {
        // Forcing a collision at the derived index for a fresh cloid must
        // result in `register_cloid` returning a different (probed) index;
        // the submit path uses this returned value as the venue-side
        // client_order_index, so it must be the probed one.
        let dispatch = WsDispatchState::new();
        let cloid = ClientOrderId::new("PROBE-CLOID");
        let derived = dispatch.derive_client_order_index(&cloid);

        let intruder = ClientOrderId::new("INTRUDER");
        dispatch.cloid_map.insert(derived, intruder);

        let chosen = dispatch.register_cloid(derived, cloid).unwrap();

        assert_ne!(chosen, derived);
        assert_eq!(
            dispatch.cloid_map.get(&derived).map(|e| *e.value()),
            Some(intruder),
        );
        assert_eq!(
            dispatch.cloid_map.get(&chosen).map(|e| *e.value()),
            Some(cloid),
        );
    }

    #[rstest]
    #[case(serde_json::json!({"self_trade_behavior_mode": "reduce"}), LighterSelfTradeBehaviorMode::Reduce, LighterSelfTradeEqualityMode::AccountIndex)]
    #[case(serde_json::json!({"self_trade_equality_mode": "master_account_index"}), LighterSelfTradeBehaviorMode::ExpireMaker, LighterSelfTradeEqualityMode::MasterAccountIndex)]
    #[case(serde_json::json!({"market_order_slippage_bps": 37}), LighterSelfTradeBehaviorMode::ExpireMaker, LighterSelfTradeEqualityMode::AccountIndex)]
    fn resolve_self_trade_partial_params(
        #[case] value: serde_json::Value,
        #[case] behavior: LighterSelfTradeBehaviorMode,
        #[case] equality: LighterSelfTradeEqualityMode,
    ) {
        let (client, _cache, _rx) = create_execution_client();
        let params: Params = serde_json::from_value(value).unwrap();

        let attrs = client.resolve_create_attributes(Some(&params)).unwrap();

        assert_eq!(
            attrs,
            L2TxAttributes {
                self_trade_behavior_mode: Some(behavior),
                self_trade_equality_mode: Some(equality),
                ..Default::default()
            }
        );
    }

    #[rstest]
    fn child_modify_uses_binding_before_acceptance_is_applied() {
        let (client, rig, frame, cache) = child_report_replay(true);
        let order = client.core.cache().order_owned(&rig.cloid).unwrap();
        let history = order
            .events()
            .into_iter()
            .filter(|event| !matches!(event, OrderEventAny::Accepted(_)))
            .cloned()
            .collect();
        let cached = OrderAny::from_events(history).unwrap();
        assert_eq!(cached.venue_order_id(), None);
        assert_eq!(cached.status(), OrderStatus::Submitted);
        cache
            .borrow_mut()
            .add_order(cached, None, Some(client_id()), true)
            .unwrap();

        let plan = client
            .prepare_modify_order_plan(&child_modify_command(&rig, None))
            .unwrap();
        assert_eq!(
            plan.venue_order_id,
            Some(VenueOrderId::new(&frame.order_id))
        );
        assert_eq!(plan.venue_index, frame.order_index);
        let foreign = VenueOrderId::new((frame.order_index + 1).to_string());
        let error = client
            .prepare_modify_order_plan(&child_modify_command(&rig, Some(foreign)))
            .err()
            .unwrap();
        assert_eq!(
            error.to_string(),
            "Lighter modify does not match the known child order"
        );
    }

    #[rstest]
    fn test_non_binary_perp_and_spot_orders_do_not_apply_binary_option_upper_bounds() {
        let perp = InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(InstrumentId::from("ETH-PERP.LIGHTER"))
                .raw_symbol(Symbol::new("ETH-PERP"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(Currency::from("USDC"))
                .settlement_currency(Currency::from("USDC"))
                .is_inverse(false)
                .price_precision(2)
                .size_precision(4)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.0001"))
                .min_quantity(Quantity::from("0.0010"))
                .max_quantity(Quantity::from("1.0000"))
                .min_notional(Money::from("10.000000 USDC"))
                .max_notional(Money::from("50.000000 USDC"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );
        let spot = InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(InstrumentId::from("ETH-USDC.LIGHTER"))
                .raw_symbol(Symbol::new("ETH-USDC"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(Currency::from("USDC"))
                .price_precision(2)
                .size_precision(4)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.0001"))
                .min_quantity(Quantity::from("0.0010"))
                .max_quantity(Quantity::from("1.0000"))
                .min_notional(Money::from("10.000000 USDC"))
                .max_notional(Money::from("50.000000 USDC"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );

        // Qty 2.0 @ 2500.00 exceeds both max_quantity (1.0) and max_notional (50.0)
        for inst in [&perp, &spot] {
            validate_order_amount(inst, Quantity::from("2.0000"), 250_000, 2, false)
                .expect("non-binary create must preserve pre-existing upper-bound behavior");
            validate_modify_order_amount(
                inst,
                None,
                Quantity::from("2.0000"),
                Some(Price::from("2500.00")),
                250_000,
                2,
                30_000,
                10_000,
                false,
            )
            .expect("non-binary modify must preserve pre-existing upper-bound behavior");
        }
    }

    #[rstest]
    fn test_reduce_only_skips_min_quantity_and_min_notional() {
        let perp = InstrumentAny::CryptoPerpetual(
            CryptoPerpetual::builder()
                .instrument_id(InstrumentId::from("ETH-USD.LIGHTER"))
                .raw_symbol(Symbol::new("ETH-USD"))
                .base_currency(Currency::from("ETH"))
                .quote_currency(Currency::from("USDC"))
                .settlement_currency(Currency::from("USDC"))
                .is_inverse(false)
                .price_precision(2)
                .size_precision(4)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.0001"))
                .min_quantity(Quantity::from("0.0100"))
                .min_notional(Money::from("10.000000 USDC"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );

        // Qty 0.0010 @ 2500.00 ($2.50) violates both min_quantity (0.01) and min_notional ($10)
        assert!(validate_order_amount(&perp, Quantity::from("0.0010"), 250_000, 2, false).is_err());
        validate_order_amount(&perp, Quantity::from("0.0010"), 250_000, 2, true)
            .expect("reduce-only create must bypass min_quantity and min_notional");
        assert!(
            validate_modify_order_amount(
                &perp,
                None,
                Quantity::from("0.0010"),
                Some(Price::from("2500.00")),
                250_000,
                2,
                10,
                0,
                false,
            )
            .is_err()
        );
        validate_modify_order_amount(
            &perp,
            None,
            Quantity::from("0.0010"),
            Some(Price::from("2500.00")),
            250_000,
            2,
            10,
            0,
            true,
        )
        .expect("reduce-only modify must bypass min_quantity and min_notional");
    }
}
