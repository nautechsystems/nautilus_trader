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
//! SPLIT submits all slices immediately and uses the original order for the
//! final slice. It reduces earlier slices as needed to meet the minimum quantity
//! on the last slice. Plans above 4,096 total slices fail before submission.
//!
//! The cap defaults to the instrument's `max_quantity`. Set
//! `exec_algorithm_params["max_child_qty"]` to a positive quantity string in
//! instrument units to lower the cap or supply one when the instrument has no maximum.

use nautilus_common::{
    actor::{DataActor, DataActorNative},
    cache::Cache,
};
use nautilus_core::serialization::decimal;
use nautilus_model::{
    enums::{OrderStatus, OrderType, TimeInForce},
    events::OrderDeniedReason,
    identifiers::{ClientOrderId, ExecAlgorithmId},
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny, OrderList},
    types::{Money, Price, Quantity, quantity::QuantityRaw},
};
use serde_json::Value;
use ustr::Ustr;

use super::{
    ExecutionAlgorithm, ExecutionAlgorithmConfig, ExecutionAlgorithmCore, reduce_primary_for_spawn,
    submit_order_with_params, update_primary_quantity,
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
        }
    }
}

impl DataActor for SplitAlgorithm {
    fn on_reset(&mut self) -> anyhow::Result<()> {
        ExecutionAlgorithm::on_reset(self)
    }
}

nautilus_execution_algorithm!(SplitAlgorithm, {
    fn on_order(&mut self, order: OrderAny) -> anyhow::Result<()> {
        let primary_id = order.client_order_id();
        if self.active_primaries.contains(&primary_id) {
            return Ok(());
        }

        if !order.is_active_local() || self.core.primary_was_handed_off(primary_id) {
            self.core.remove_submit_params(&primary_id);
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

        let (position_id, client_id) = {
            let cache = self.core.cache_ref();

            (
                cache.position_id(&primary_id).copied(),
                cache.client_id(&primary_id).copied(),
            )
        };

        let quantity = primary.quantity();

        if plan.children > 0 {
            // Each reduction publishes its new quantity at the primary's precision
            primary.set_quantity(plan.total);
        } else if quantity.checked_rescale(quantity.precision).is_none() {
            update_primary_quantity(&mut self.core, &mut primary, plan.total)?;
            if !self.primary_matches_cache(&primary) {
                return self.deny_changed_primary(&primary);
            }
        }

        for remaining_slices in (1..=plan.children).rev() {
            let reserved = plan.min_raw * remaining_slices;
            let raw = plan.max_raw.min(primary.quantity().raw() - reserved);
            let quantity = Quantity::from_raw(raw, plan.total.precision);
            let child = match self.spawn_slice(&mut primary, quantity) {
                Ok(child) => child,
                Err(e) => return self.deny_split(&primary, e.to_string()),
            };

            if !self.primary_matches_cache(&primary) {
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
                        update_primary_quantity(&mut self.core, &mut cached, remainder)?;
                    } else {
                        self.restore_primary_order_quantity(&child, true);
                    }
                }

                return self.deny_changed_primary(&primary);
            }

            // A synchronous OrderUpdated subscriber can claim the ID during reduction
            if let Err(e) = self.check_child_id(child.client_order_id()) {
                self.restore_primary_order_quantity(&child, true);
                return self.deny_split(&primary, e.to_string());
            }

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
        Ok(())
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
            self.deny_split(primary, "primary changed during child dispatch")
        } else {
            self.core.remove_submit_params(&primary.client_order_id());
            Ok(())
        }
    }

    fn deny_split(&mut self, order: &OrderAny, detail: impl Into<String>) -> anyhow::Result<()> {
        self.deny_order(order, validation_failed(detail).to_string().into())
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
