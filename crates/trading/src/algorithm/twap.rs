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

//! Time-weighted average price (TWAP) execution spreads a market order across
//! regular intervals to reduce market impact.
//!
//! TWAP submits the first slice immediately and uses the original order for the
//! final slice. A rounding remainder forms an extra final slice unless it falls
//! below the instrument minimum, in which case it joins the last regular slice.
//!
//! TWAP requires two strings in `exec_algorithm_params`. Both must represent
//! positive, finite numbers of seconds. The execution horizon (`horizon_secs`)
//! must be at least the time between submissions (`interval_secs`).
//!
//! For example, `horizon_secs="60"` and `interval_secs="10"` give six regular
//! slices, ten seconds apart. If a regular slice would be too small, TWAP submits
//! the whole order immediately.

use std::time::Duration;

use ahash::AHashMap;
use anyhow::Context;
use nautilus_common::{
    actor::{DataActor, DataActorNative},
    timer::TimeEvent,
};
use nautilus_model::{
    enums::OrderType,
    events::OrderDeniedReason,
    identifiers::ClientOrderId,
    instruments::{Instrument, InstrumentAny},
    orders::{Order, OrderAny},
    types::Quantity,
};
use rust_decimal::{Decimal, RoundingStrategy};
use ustr::Ustr;

use super::{
    ExecutionAlgorithm, ExecutionAlgorithmConfig, ExecutionAlgorithmCore, ExecutionAlgorithmNative,
    reset_state_if_needed,
};
use crate::nautilus_execution_algorithm;

/// Configuration for [`TwapAlgorithm`].
pub type TwapAlgorithmConfig = ExecutionAlgorithmConfig;

/// Time-Weighted Average Price (TWAP) execution algorithm.
///
/// Executes orders by evenly spreading them over a specified time horizon,
/// at regular intervals. The algorithm receives a primary order and spawns
/// smaller child orders that are executed at regular intervals.
#[derive(Debug)]
pub struct TwapAlgorithm {
    /// The algorithm core.
    pub core: ExecutionAlgorithmCore,
    /// Schedules for each primary order.
    scheduled_orders: AHashMap<ClientOrderId, TwapSchedule>,
}

impl TwapAlgorithm {
    /// Creates a new [`TwapAlgorithm`] instance.
    #[must_use]
    pub fn new(config: TwapAlgorithmConfig) -> Self {
        Self {
            core: ExecutionAlgorithmCore::new(config),
            scheduled_orders: AHashMap::new(),
        }
    }

    /// Completes the execution sequence for a primary order.
    fn complete_sequence(&mut self, primary_id: ClientOrderId) {
        let timer_name = primary_id.as_str();
        let core = ExecutionAlgorithmNative::exec_algorithm_core_mut(self);
        if core.clock_mut().timer_names().contains(&timer_name) {
            core.clock_mut().cancel_timer(timer_name);
        }
        core.remove_submit_params(&primary_id);
        core.remove_submit_command_id(&primary_id);
        self.scheduled_orders.remove(&primary_id);
        log::info!("Completed TWAP execution for {primary_id}");
    }
}

// The clock and component lifecycle dispatch through the `DataActor` hooks,
// so forward them to the `ExecutionAlgorithm` implementations.
impl DataActor for TwapAlgorithm {
    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        ExecutionAlgorithm::on_time_event(self, event)
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        ExecutionAlgorithm::on_stop(self)
    }

    fn on_resume(&mut self) -> anyhow::Result<()> {
        ExecutionAlgorithm::on_resume(self)
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        ExecutionAlgorithm::on_reset(self)
    }
}

nautilus_execution_algorithm!(TwapAlgorithm, {
    fn check_shutdown(&self) -> anyhow::Result<()> {
        if self.scheduled_orders.is_empty() {
            return Ok(());
        }

        let cache = self.core.try_cache_ref()?;
        let mut pending = Vec::new();
        for (id, schedule) in &self.scheduled_orders {
            if !schedule.remaining_sizes.is_empty()
                && !cache.order(id).is_some_and(|order| order.is_closed())
            {
                let remaining: Quantity = schedule.remaining_sizes.iter().sum();
                pending.push(format!("{id} remaining quantity={remaining}"));
            }
        }
        if !pending.is_empty() {
            pending.sort_unstable();
            anyhow::bail!("Unfinished TWAP schedules: {}", pending.join(", "));
        }
        Ok(())
    }

    fn on_order(&mut self, order: OrderAny) -> anyhow::Result<()> {
        let primary_id = order.client_order_id();

        if self.scheduled_orders.contains_key(&primary_id) {
            anyhow::bail!("Order {primary_id} already being executed");
        }

        log::info!("Received order for TWAP execution: {order:?}");

        // Only market orders supported
        if order.order_type() != OrderType::Market {
            let reason = OrderDeniedReason::UnsupportedOrderType {
                order_type: order.order_type(),
            }
            .to_string();
            return self.deny_order(&order, Ustr::from(&reason));
        }

        let instrument = {
            let cache = ExecutionAlgorithmNative::exec_algorithm_core(self).cache_ref();
            cache.instrument(&order.instrument_id()).cloned()
        };

        let Some(instrument) = instrument else {
            let reason = OrderDeniedReason::InstrumentNotFound {
                instrument_id: order.instrument_id(),
            }
            .to_string();
            return self.deny_order(&order, Ustr::from(&reason));
        };

        let (horizon_secs, interval_secs) = match parse_schedule_secs(&order) {
            Ok(secs) => secs,
            Err(reason) => return self.deny_order(&order, reason),
        };

        let num_intervals = interval_count(horizon_secs, interval_secs);
        if num_intervals == 0 {
            return self.deny_order(&order, validation_failed("num_intervals is 0"));
        }

        let total_qty = order.quantity();
        let quotient = total_qty.as_decimal() / Decimal::from(num_intervals);
        let floored = quotient.round_dp_with_strategy(
            u32::from(instrument.size_precision()),
            RoundingStrategy::ToZero,
        );
        // Base-unit size rules do not apply to quote-denominated quantities, matching the
        // risk engine.
        let qty_per_interval = if order.is_quote_quantity() {
            instrument.try_make_qty_from_decimal(floored, None)
        } else {
            Quantity::from_decimal_dp(floored, instrument.size_precision())
                .ok()
                .and_then(|quantity| {
                    quantity.checked_floor_to_increment(instrument.size_increment())
                })
                .context("cannot round down to the size increment")
        };
        let qty_per_interval = match qty_per_interval {
            Ok(quantity) => quantity,
            Err(e) => {
                return self.deny_order(
                    &order,
                    validation_failed(format!("invalid qty_per_interval={floored}: {e}")),
                );
            }
        };

        if qty_per_interval == total_qty || qty_per_interval < instrument.size_increment() {
            log::warn!(
                "Submitting for entire size: qty_per_interval={qty_per_interval}, order_quantity={total_qty}"
            );
            self.submit_order(order, None, None)?;
            self.complete_sequence(primary_id);
            return Ok(());
        }

        if let Some(min_qty) = instrument.min_quantity()
            && qty_per_interval < min_qty
        {
            log::warn!(
                "Submitting for entire size: qty_per_interval={qty_per_interval} < min_quantity={min_qty}"
            );
            self.submit_order(order, None, None)?;
            self.complete_sequence(primary_id);
            return Ok(());
        }

        let timestamp_ns = ExecutionAlgorithmNative::exec_algorithm_core_mut(self)
            .clock_mut()
            .timestamp_ns()
            .as_u64();
        let interval = match interval_duration(interval_secs, timestamp_ns) {
            Ok(interval) => interval,
            Err(reason) => return self.deny_order(&order, reason),
        };

        let scheduled_sizes = match size_schedule(
            &instrument,
            &order,
            num_intervals,
            floored,
            qty_per_interval,
        ) {
            Ok(sizes) => sizes,
            Err(reason) => return self.deny_order(&order, reason),
        };

        log::info!("Order execution size schedule: {scheduled_sizes:?}");

        // Add primary order to cache so on_time_event can retrieve it,
        // it is already present when routed through the engine's submit path.
        {
            let cache_rc = ExecutionAlgorithmNative::exec_algorithm_core(self).cache_rc();
            let mut cache = cache_rc.borrow_mut();
            if !cache.order_exists(&primary_id) {
                cache.add_order(order.clone(), None, None, false)?;
            }
        }

        ExecutionAlgorithmNative::exec_algorithm_core_mut(self)
            .clock_mut()
            .set_timer(primary_id.as_str(), interval, None, None, None, None, None)?;

        self.scheduled_orders.insert(
            primary_id,
            TwapSchedule {
                remaining_sizes: scheduled_sizes,
                interval,
                pending_order: None,
            },
        );
        self.submit_slice(order)?;

        log::info!(
            "Started TWAP execution for {primary_id}: horizon_secs={horizon_secs}, interval_secs={interval_secs}"
        );

        Ok(())
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        log::info!("Received time event: {event}");

        let primary_id = ClientOrderId::new(event.name);

        let primary = {
            let cache = ExecutionAlgorithmNative::exec_algorithm_core(self).cache_ref();
            cache.order(&primary_id).map(|o| o.clone())
        };

        let Some(primary) = primary else {
            log::error!("Cannot find primary order for exec_spawn_id={primary_id}");
            self.complete_sequence(primary_id);
            return Ok(());
        };

        if primary.is_closed() {
            self.complete_sequence(primary_id);
            return Ok(());
        }

        self.submit_slice(primary)
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        ExecutionAlgorithmNative::exec_algorithm_core_mut(self)
            .clock_mut()
            .cancel_timers();
        Ok(())
    }

    fn on_resume(&mut self) -> anyhow::Result<()> {
        let primary_ids: Vec<ClientOrderId> = self.scheduled_orders.keys().copied().collect();

        for primary_id in primary_ids {
            let primary_is_open = {
                let cache = ExecutionAlgorithmNative::exec_algorithm_core(self).cache_ref();
                cache.order(&primary_id).map(|primary| !primary.is_closed())
            };

            if primary_is_open.is_none() {
                log::error!("Cannot find primary order for exec_spawn_id={primary_id}");
            }
            let interval = self.scheduled_orders.get(&primary_id).and_then(|schedule| {
                (!schedule.remaining_sizes.is_empty()).then_some(schedule.interval)
            });

            let Some(interval) = interval.filter(|_| primary_is_open == Some(true)) else {
                self.complete_sequence(primary_id);
                continue;
            };

            ExecutionAlgorithmNative::exec_algorithm_core_mut(self)
                .clock_mut()
                .set_timer(primary_id.as_str(), interval, None, None, None, None, None)?;
        }

        Ok(())
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        reset_state_if_needed(self);
        self.scheduled_orders.clear();
        Ok(())
    }
});

impl TwapAlgorithm {
    fn submit_slice(&mut self, mut primary: OrderAny) -> anyhow::Result<()> {
        let primary_id = primary.client_order_id();

        let Some(schedule) = self.scheduled_orders.get_mut(&primary_id) else {
            log::error!("Cannot find scheduled sizes for exec_spawn_id={primary_id}");
            return Ok(());
        };

        let Some(quantity) = schedule.remaining_sizes.first().copied() else {
            log::warn!("No more size to execute for exec_spawn_id={primary_id}");
            return Ok(());
        };

        if schedule.remaining_sizes.len() == 1 {
            self.submit_order(primary, None, None)?;
            self.complete_sequence(primary_id);
            return Ok(());
        }

        let spawned = if let Some(order) = schedule.pending_order.take() {
            order
        } else {
            let tags = primary.tags().map(<[Ustr]>::to_vec);
            let time_in_force = primary.time_in_force();
            let reduce_only = primary.is_reduce_only();
            self.spawn_market(
                &mut primary,
                quantity,
                time_in_force,
                reduce_only,
                tags,
                true,
            )?
            .into()
        };

        let client_order_id = spawned.client_order_id();
        let order_exists = ExecutionAlgorithmNative::exec_algorithm_core(self)
            .cache_ref()
            .order_exists(&client_order_id);

        if let Err(e) = self.submit_order(spawned.clone(), None, None) {
            self.scheduled_orders
                .get_mut(&primary_id)
                .expect("TWAP schedule exists during submission")
                .pending_order = Some(spawned);

            if !order_exists {
                // Remove the unannounced cached child so retry publishes initialization
                ExecutionAlgorithmNative::exec_algorithm_core(self)
                    .cache_rc()
                    .borrow_mut()
                    .purge_order(client_order_id, false)?;
            }

            return Err(e);
        }

        self.scheduled_orders
            .get_mut(&primary_id)
            .expect("TWAP schedule exists during submission")
            .remaining_sizes
            .remove(0);
        Ok(())
    }
}

#[derive(Debug)]
struct TwapSchedule {
    remaining_sizes: Vec<Quantity>,
    interval: Duration,
    pending_order: Option<OrderAny>,
}

fn parse_schedule_secs(order: &OrderAny) -> Result<(f64, f64), Ustr> {
    let Some(exec_params) = order.exec_algorithm_params() else {
        return Err(validation_failed("exec_algorithm_params not found"));
    };

    let Some(horizon_secs_str) = exec_params.get(&Ustr::from("horizon_secs")) else {
        return Err(validation_failed(
            "horizon_secs not found in exec_algorithm_params",
        ));
    };

    let Ok(horizon_secs) = horizon_secs_str.parse::<f64>() else {
        return Err(validation_failed(format!(
            "horizon_secs={horizon_secs_str} is not a valid number"
        )));
    };

    let Some(interval_secs_str) = exec_params.get(&Ustr::from("interval_secs")) else {
        return Err(validation_failed(
            "interval_secs not found in exec_algorithm_params",
        ));
    };

    let Ok(interval_secs) = interval_secs_str.parse::<f64>() else {
        return Err(validation_failed(format!(
            "interval_secs={interval_secs_str} is not a valid number"
        )));
    };

    if !horizon_secs.is_finite() || horizon_secs <= 0.0 {
        return Err(validation_failed(format!(
            "horizon_secs={horizon_secs} must be finite and positive"
        )));
    }

    if !interval_secs.is_finite() || interval_secs <= 0.0 {
        return Err(validation_failed(format!(
            "interval_secs={interval_secs} must be finite and positive"
        )));
    }

    if horizon_secs < interval_secs {
        return Err(validation_failed(format!(
            "horizon_secs={horizon_secs} must be greater than or equal to interval_secs={interval_secs}"
        )));
    }

    Ok((horizon_secs, interval_secs))
}

// Whole nanoseconds keep float error from dropping a slice for inputs such as 0.3 / 0.1
fn interval_count(horizon_secs: f64, interval_secs: f64) -> u64 {
    let horizon = Duration::try_from_secs_f64(horizon_secs);
    let interval = Duration::try_from_secs_f64(interval_secs);

    match (horizon, interval) {
        (Ok(horizon), Ok(interval)) if !interval.is_zero() => {
            u64::try_from(horizon.as_nanos() / interval.as_nanos()).unwrap_or(u64::MAX)
        }
        _ => (horizon_secs / interval_secs).floor() as u64,
    }
}

fn interval_duration(interval_secs: f64, timestamp_ns: u64) -> Result<Duration, Ustr> {
    let interval = Duration::try_from_secs_f64(interval_secs).map_err(|e| {
        validation_failed(format!(
            "interval_secs={interval_secs} is not a valid duration: {e}"
        ))
    })?;

    if interval == Duration::ZERO {
        return Err(validation_failed(format!(
            "interval_secs={interval_secs} rounds to a zero duration"
        )));
    }

    let Ok(interval_ns) = u64::try_from(interval.as_nanos()) else {
        return Err(validation_failed(format!(
            "interval_secs={interval_secs} exceeds the clock nanosecond range"
        )));
    };

    if timestamp_ns.checked_add(interval_ns).is_none() {
        return Err(validation_failed(format!(
            "interval_secs={interval_secs} exceeds the clock timestamp headroom"
        )));
    }

    Ok(interval)
}

fn size_schedule(
    instrument: &InstrumentAny,
    order: &OrderAny,
    num_intervals: u64,
    floored: Decimal,
    qty_per_interval: Quantity,
) -> Result<Vec<Quantity>, Ustr> {
    let total_qty = order.quantity();
    let is_quote_quantity = order.is_quote_quantity();

    // The risk engine would deny an over-precise final primary only after earlier slices execute
    let max_precision = instrument.size_precision();
    if total_qty.precision > max_precision {
        let reason = OrderDeniedReason::QuantityPrecisionExceedsMaximum {
            quantity: total_qty,
            quantity_precision: total_qty.precision,
            max_precision,
        }
        .to_string();

        return Err(Ustr::from(&reason));
    }

    if !is_quote_quantity && let Err(e) = instrument.try_normalize_qty(total_qty) {
        return Err(validation_failed(format!(
            "invalid order quantity={total_qty}: {e}"
        )));
    }

    // Quote remainders come from the slice before decimal rounding, so the total check denies
    // a quote schedule that the rounding changed.
    let (slice, min_qty, max_qty) = if is_quote_quantity {
        (floored, None, None)
    } else {
        (
            qty_per_interval.as_decimal(),
            instrument.min_quantity(),
            instrument.max_quantity(),
        )
    };

    let remainder = total_qty.as_decimal() - slice * Decimal::from(num_intervals);

    let remainder_qty = if remainder > Decimal::ZERO {
        let quantity = instrument
            .try_make_qty_from_decimal(remainder, None)
            .map_err(|e| validation_failed(format!("invalid qty_remainder={remainder}: {e}")))?;
        Some(quantity)
    } else {
        None
    };

    // A remainder below the minimum would be denied as the final primary after earlier
    // slices execute, so it joins the final regular slice.
    let (final_qty, remainder_qty) = match remainder_qty {
        Some(quantity) if min_qty.is_some_and(|min_qty| quantity < min_qty) => {
            (qty_per_interval + quantity, None)
        }
        remainder_qty => (qty_per_interval, remainder_qty),
    };

    if let Some(max_qty) = max_qty
        && let Some(quantity) = [qty_per_interval, final_qty]
            .into_iter()
            .chain(remainder_qty)
            .find(|quantity| *quantity > max_qty)
    {
        return Err(validation_failed(format!(
            "scheduled quantity={quantity} exceeds max_quantity={max_qty}"
        )));
    }

    let scheduled_sizes =
        try_build_schedule(num_intervals, qty_per_interval, final_qty, remainder_qty).ok_or_else(
            || {
                validation_failed(format!(
                    "num_intervals={num_intervals} exceeds the schedule capacity"
                ))
            },
        )?;

    let scheduled_total = scheduled_sizes
        .iter()
        .fold(Decimal::ZERO, |total, quantity| {
            total + quantity.as_decimal()
        });

    if scheduled_total != total_qty.as_decimal() {
        return Err(validation_failed(format!(
            "scheduled quantity {scheduled_total} does not equal order quantity {total_qty}"
        )));
    }

    Ok(scheduled_sizes)
}

// Fallible reservation lets an oversized slice count deny the order instead of panicking
fn try_build_schedule(
    num_intervals: u64,
    qty_per_interval: Quantity,
    final_qty: Quantity,
    remainder_qty: Option<Quantity>,
) -> Option<Vec<Quantity>> {
    let regular_count = usize::try_from(num_intervals).ok()?;
    let slice_count = regular_count.checked_add(usize::from(remainder_qty.is_some()))?;
    let mut sizes = Vec::new();
    sizes.try_reserve_exact(slice_count).ok()?;
    sizes.resize(regular_count, qty_per_interval);

    if let Some(last) = sizes.last_mut() {
        *last = final_qty;
    }

    sizes.extend(remainder_qty);
    Some(sizes)
}

fn validation_failed(detail: impl Into<String>) -> Ustr {
    let reason = OrderDeniedReason::ValidationFailed {
        detail: detail.into(),
    }
    .to_string();
    Ustr::from(&reason)
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use indexmap::IndexMap;
    use nautilus_common::{
        cache::Cache,
        clock::{Clock, VirtualClock},
        component::{Component, ComponentAccessError},
        enums::ComponentTrigger,
        messages::execution::{ModifyOrder, SubmitOrder, TradingCommand},
        msgbus::{self, MessagingSwitchboard, TypedHandler},
        timer::TimeEventCallback,
    };
    use nautilus_core::{DurationNanos, Params, UUID4, UnixNanos};
    use nautilus_model::{
        enums::{LiquiditySide, OrderSide, OrderStatus, TimeInForce},
        events::{
            OrderDeniedReason, OrderEventAny,
            order::spec::{OrderAcceptedSpec, OrderCanceledSpec, OrderFilledSpec},
        },
        identifiers::{
            AccountId, ExecAlgorithmId, InstrumentId, StrategyId, TradeId, TraderId, VenueOrderId,
        },
        instruments::{CryptoPerpetual, InstrumentAny, stubs::crypto_perpetual_ethusdt},
        orders::{LimitOrder, MarketOrder},
        types::{Currency, Price},
    };
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::cache_database::FailNthAddOrderDatabase;

    fn create_twap_algorithm() -> TwapAlgorithm {
        // Use unique ID to avoid thread-local registry/msgbus conflicts in parallel tests
        let unique_id = format!("TWAP-{}", UUID4::new());
        let config = TwapAlgorithmConfig {
            exec_algorithm_id: Some(ExecAlgorithmId::new(&unique_id)),
            ..Default::default()
        };
        TwapAlgorithm::new(config)
    }

    fn register_algorithm_with_clock(algo: &mut TwapAlgorithm) -> Rc<RefCell<VirtualClock>> {
        let trader_id = TraderId::from("TRADER-001");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        // Register a no-op default handler for timer callbacks
        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::Rust(std::sync::Arc::new(|_| {})));

        algo.core.register(trader_id, clock.clone(), cache).unwrap();

        // Transition to Running state for tests
        algo.transition_state(ComponentTrigger::Initialize).unwrap();
        algo.transition_state(ComponentTrigger::Start).unwrap();
        algo.transition_state(ComponentTrigger::StartCompleted)
            .unwrap();

        clock
    }

    fn register_algorithm(algo: &mut TwapAlgorithm) {
        let _ = register_algorithm_with_clock(algo);
    }

    fn add_instrument_to_cache(algo: &TwapAlgorithm) {
        add_perpetual_to_cache(algo, crypto_perpetual_ethusdt());
    }

    fn add_perpetual_to_cache(algo: &TwapAlgorithm, instrument: CryptoPerpetual) {
        let cache_rc = algo.core.cache_rc();
        let mut cache = cache_rc.borrow_mut();
        cache
            .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
            .unwrap();
    }

    fn capture_risk_submissions() -> Rc<RefCell<Vec<SubmitOrder>>> {
        let received = Rc::new(RefCell::new(Vec::new()));

        let handler = msgbus::TypedIntoHandler::from({
            let captured = received.clone();
            move |cmd: TradingCommand| {
                if let TradingCommand::SubmitOrder(cmd) = cmd {
                    captured.borrow_mut().push(cmd);
                }
            }
        });

        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        received
    }

    fn create_market_order_with_params(params: IndexMap<Ustr, Ustr>) -> OrderAny {
        create_market_order_with_params_and_qty(params, Quantity::from("1.0"))
    }

    fn create_market_order_with_params_and_qty(
        params: IndexMap<Ustr, Ustr>,
        quantity: Quantity,
    ) -> OrderAny {
        let client_order_id = ClientOrderId::from("O-001");
        OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            client_order_id,
            OrderSide::Buy,
            quantity,
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            false,
            None,
            None,
            None,
            None,
            Some(ExecAlgorithmId::new("TWAP")),
            Some(params),
            Some(client_order_id),
            None,
        ))
    }

    fn create_quote_market_order_with_params_and_qty(
        params: IndexMap<Ustr, Ustr>,
        quantity: Quantity,
    ) -> OrderAny {
        let client_order_id = ClientOrderId::from("O-001");
        OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            client_order_id,
            OrderSide::Buy,
            quantity,
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            true,
            None,
            None,
            None,
            None,
            Some(ExecAlgorithmId::new("TWAP")),
            Some(params),
            Some(client_order_id),
            None,
        ))
    }

    fn assert_twap_denied(algo: &mut TwapAlgorithm, order: &OrderAny, expected_reason: &str) {
        let strategy_id = order.strategy_id();
        {
            let cache_rc = algo.core.cache_rc();
            cache_rc
                .borrow_mut()
                .add_order(order.clone(), None, None, false)
                .unwrap();
        }
        let events = Rc::new(RefCell::new(Vec::new()));
        let handler = TypedHandler::from({
            let events = events.clone();
            move |event: &OrderEventAny| events.borrow_mut().push(event.clone())
        });
        let topic = format!("events.order.{strategy_id}");
        msgbus::subscribe_order_events(topic.clone().into(), handler.clone(), None);

        algo.on_order(order.clone()).unwrap();
        algo.on_order(order.clone()).unwrap();

        msgbus::unsubscribe_order_events(topic.into(), &handler);
        let cached_order = algo.cache().order(&order.client_order_id()).unwrap();
        let events = events.borrow();

        assert_eq!(cached_order.status(), OrderStatus::Denied);
        assert_eq!(events.len(), 1);
        assert!(matches!(
            &events[0],
            OrderEventAny::Denied(event)
                if event.reason == expected_reason
                    && event.strategy_id == strategy_id
                    && event.client_order_id == order.client_order_id()
        ));
        assert!(algo.scheduled_orders.is_empty());
        assert!(algo.clock().timer_names().is_empty());
    }

    fn scheduled_sizes(algo: &TwapAlgorithm, primary_id: ClientOrderId) -> Vec<Quantity> {
        let first = algo
            .cache()
            .order(&ClientOrderId::from("O-001-E1"))
            .unwrap()
            .quantity();
        let mut scheduled = vec![first];
        scheduled.extend(&algo.scheduled_orders[&primary_id].remaining_sizes);
        scheduled
    }

    #[rstest]
    #[case::initial(2, false)]
    #[case::intermediate(3, false)]
    #[case::final_slice(4, false)]
    #[case::every_slice(2, true)]
    fn test_twap_slice_persistence_failure_keeps_dispatch(
        #[case] fail_on: usize,
        #[case] repeated_failure: bool,
        #[values(false, true)] stopped: bool,
    ) {
        let mut algo = create_twap_algorithm();
        let clock = register_algorithm_with_clock(&mut algo);
        let (database, control) = FailNthAddOrderDatabase::create();
        control.set_fail_add_order_on(Some(fail_on));
        *algo.core.cache_rc().borrow_mut() = Cache::new(None, Some(Box::new(database)));
        add_instrument_to_cache(&algo);

        let commands = Rc::new(RefCell::new(Vec::new()));

        let handler = msgbus::TypedIntoHandler::from({
            let commands = commands.clone();
            let cache = algo.core.cache_rc();
            move |command: TradingCommand| {
                if let TradingCommand::SubmitOrder(command) = command {
                    let quantity = cache
                        .borrow()
                        .order(&command.client_order_id)
                        .unwrap()
                        .quantity();
                    commands
                        .borrow_mut()
                        .push((command.client_order_id, quantity, command.params));
                }
            }
        });

        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        let initialized = Rc::new(RefCell::new(Vec::new()));

        let handler = TypedHandler::from({
            let initialized = initialized.clone();
            move |event: &OrderEventAny| {
                if let OrderEventAny::Initialized(event) = event {
                    initialized.borrow_mut().push(event.client_order_id);
                }
            }
        });

        let topic = Ustr::from("events.order.STRAT-001");
        msgbus::subscribe_order_events(topic.as_str().into(), handler.clone(), None);

        let params = IndexMap::from([
            (Ustr::from("horizon_secs"), Ustr::from("60")),
            (Ustr::from("interval_secs"), Ustr::from("20")),
        ]);
        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();

        let submit_params = Params::new(
            [(
                "routing_profile".to_string(),
                serde_json::Value::String("persistence-route".to_string()),
            )]
            .into(),
        );

        algo.core
            .remember_submit_params(primary_id, Some(submit_params.clone()));
        algo.on_order(order).unwrap();
        if stopped {
            Component::stop(&mut algo).unwrap();
            assert!(algo.clock().timer_names().is_empty());
            Component::resume(&mut algo).unwrap();
            assert_eq!(algo.clock().timer_names(), vec![primary_id.as_str()]);
        }

        for step in 1..3 {
            if repeated_failure {
                control.set_fail_add_order_on(Some(1));
            }

            let events = clock
                .borrow_mut()
                .advance_time((step * 20_000_000_000_u64).into(), true);
            assert_eq!(events.len(), 1);
            ExecutionAlgorithm::on_time_event(&mut algo, &events[0]).unwrap();
        }

        msgbus::unsubscribe_order_events(topic.as_str().into(), &handler);
        let commands = commands.borrow();
        let ids: Vec<_> = commands.iter().map(|command| command.0).collect();
        let quantities: Vec<_> = commands.iter().map(|command| command.1).collect();
        assert_eq!(
            ids,
            vec![
                ClientOrderId::from("O-001-E1"),
                ClientOrderId::from("O-001-E2"),
                primary_id
            ]
        );
        assert_eq!(quantities, vec![Quantity::from("0.4"); 3]);
        assert_eq!(
            commands
                .iter()
                .map(|command| command.2.clone())
                .collect::<Vec<_>>(),
            vec![Some(submit_params); 3]
        );
        assert_eq!(algo.core.submit_params(&primary_id), None);
        assert_eq!(
            quantities.iter().map(Quantity::as_decimal).sum::<Decimal>(),
            Decimal::from_str_exact("1.2").unwrap()
        );
        assert_eq!(
            *initialized.borrow(),
            vec![
                ClientOrderId::from("O-001-E1"),
                ClientOrderId::from("O-001-E2")
            ]
        );
        assert!(algo.scheduled_orders.is_empty());
        assert!(algo.clock().timer_names().is_empty());
        assert!(algo.core.cache_rc().borrow_mut().check_integrity());
    }

    #[rstest]
    #[case::pre_cache("60", "1.2", 3)]
    #[case::single_interval("20", "1.2", 1)]
    #[case::whole_size("60", "0.001", 1)]
    fn test_twap_pre_schedule_persistence_failure_keeps_dispatch(
        #[case] horizon: &str,
        #[case] quantity: &str,
        #[case] expected_submissions: usize,
    ) {
        let mut algo = create_twap_algorithm();
        let clock = register_algorithm_with_clock(&mut algo);
        let (database, control) = FailNthAddOrderDatabase::create();
        control.set_fail_add_order_on(Some(1));
        *algo.core.cache_rc().borrow_mut() = Cache::new(None, Some(Box::new(database)));
        add_instrument_to_cache(&algo);
        let commands = Rc::new(RefCell::new(Vec::new()));

        let handler = msgbus::TypedIntoHandler::from({
            let commands = commands.clone();
            let cache = algo.core.cache_rc();
            move |command: TradingCommand| {
                if let TradingCommand::SubmitOrder(command) = command {
                    let quantity = cache
                        .borrow()
                        .order(&command.client_order_id)
                        .unwrap()
                        .quantity();
                    commands
                        .borrow_mut()
                        .push((command.client_order_id, quantity));
                }
            }
        });

        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        let params = IndexMap::from([
            (Ustr::from("horizon_secs"), Ustr::from(horizon)),
            (Ustr::from("interval_secs"), Ustr::from("20")),
        ]);
        let quantity = Quantity::from(quantity);
        let order = create_market_order_with_params_and_qty(params, quantity);
        algo.on_order(order).unwrap();

        for i in 1..expected_submissions {
            let events = clock
                .borrow_mut()
                .advance_time((i as u64 * 20_000_000_000).into(), true);
            assert_eq!(events.len(), 1);
            ExecutionAlgorithm::on_time_event(&mut algo, &events[0]).unwrap();
        }

        let commands = commands.borrow();
        assert_eq!(commands.len(), expected_submissions);
        assert_eq!(
            commands
                .iter()
                .map(|command| command.1.as_decimal())
                .sum::<Decimal>(),
            quantity.as_decimal()
        );
        assert!(algo.scheduled_orders.is_empty());
        assert!(algo.clock().timer_names().is_empty());
        assert!(algo.core.cache_rc().borrow_mut().check_integrity());
    }

    #[rstest]
    fn test_twap_timer_failure_preserves_primary_for_retry() {
        let mut algo = create_twap_algorithm();
        let clock = register_algorithm_with_clock(&mut algo);
        add_instrument_to_cache(&algo);
        clock.borrow_mut().cancel_default_handler();
        let params = IndexMap::from([
            (Ustr::from("horizon_secs"), Ustr::from("60")),
            (Ustr::from("interval_secs"), Ustr::from("20")),
        ]);
        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();
        let result = algo.on_order(order.clone());

        assert_eq!(result.unwrap_err().to_string(), "No callbacks provided");
        assert!(algo.scheduled_orders.is_empty());
        assert!(algo.clock().timer_names().is_empty());
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("1.2")
        );
        assert_eq!(
            algo.cache()
                .orders_total_count(None, None, None, None, None),
            1
        );

        clock
            .borrow_mut()
            .register_default_handler(TimeEventCallback::Rust(std::sync::Arc::new(|_| {})));
        algo.on_order(order).unwrap();

        assert_eq!(
            algo.scheduled_orders[&primary_id].remaining_sizes,
            vec![Quantity::from("0.4"); 2]
        );
        assert_eq!(algo.clock().timer_names(), vec![primary_id.as_str()]);
        assert_eq!(
            algo.cache().order(&primary_id).unwrap().quantity(),
            Quantity::from("0.8")
        );
        assert_eq!(
            algo.cache()
                .orders_total_count(None, None, None, None, None),
            2
        );
    }

    #[rstest]
    fn test_twap_retry_preserves_closed_child_after_reset() {
        let mut algo = create_twap_algorithm();
        let clock = register_algorithm_with_clock(&mut algo);
        add_instrument_to_cache(&algo);
        let submitted = Rc::new(RefCell::new(Vec::new()));

        let handler = msgbus::TypedIntoHandler::from({
            let submitted = submitted.clone();
            move |command: TradingCommand| {
                if let TradingCommand::SubmitOrder(command) = command {
                    submitted.borrow_mut().push(command.client_order_id);
                }
            }
        });

        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        let params = IndexMap::from([
            (Ustr::from("horizon_secs"), Ustr::from("60")),
            (Ustr::from("interval_secs"), Ustr::from("20")),
        ]);
        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();
        let child_id = ClientOrderId::from("O-001-E1");
        algo.on_order(order).unwrap();
        let canceled = OrderCanceledSpec::builder()
            .trader_id(TraderId::from("TRADER-001"))
            .strategy_id(StrategyId::from("STRAT-001"))
            .instrument_id(InstrumentId::from("ETHUSDT-PERP.BINANCE"))
            .client_order_id(child_id)
            .build();
        algo.core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(canceled))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Canceled(canceled));
        let closed_child = algo.cache().order(&child_id).unwrap();
        DataActor::on_reset(&mut algo).unwrap();
        let primary = algo.cache().order(&primary_id).unwrap();

        let result = algo.on_order(primary);
        assert_eq!(
            result.unwrap_err().to_string(),
            "Order denied: duplicate O-001-E1"
        );
        let child = algo.cache().order(&child_id).unwrap();
        assert_eq!(child.status(), OrderStatus::Canceled);
        assert_eq!(child.quantity(), Quantity::from("0.4"));
        assert_eq!(child.events(), closed_child.events());
        drop(child);

        let events = clock.borrow_mut().advance_time(20_000_000_000.into(), true);
        assert_eq!(events.len(), 1);
        let result = ExecutionAlgorithm::on_time_event(&mut algo, &events[0]);
        assert_eq!(
            result.unwrap_err().to_string(),
            "Order denied: duplicate O-001-E1"
        );
        assert_eq!(*submitted.borrow(), vec![child_id]);
        let child = algo.cache().order(&child_id).unwrap();
        assert_eq!(child.status(), OrderStatus::Canceled);
        assert_eq!(child.quantity(), Quantity::from("0.4"));
        assert_eq!(child.events(), closed_child.events());
        assert!(algo.core.cache_rc().borrow_mut().check_integrity());
    }

    #[rstest]
    fn test_twap_creation() {
        let algo = create_twap_algorithm();
        assert!(algo.id().inner().starts_with("TWAP"));
        assert!(algo.scheduled_orders.is_empty());
    }

    #[rstest]
    fn test_twap_registration() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        assert_eq!(algo.trader_id(), Some(TraderId::from("TRADER-001")));
    }

    #[rstest]
    fn test_twap_reset_clears_scheduled_sizes() {
        let mut algo = create_twap_algorithm();
        let primary_id = ClientOrderId::new("O-001");
        let strategy_id = StrategyId::from("STRAT-001");
        let _ = algo.core.spawn_client_order_id(&primary_id);
        algo.subscribe_to_strategy_events(strategy_id);
        algo.scheduled_orders.insert(
            primary_id,
            TwapSchedule {
                remaining_sizes: vec![Quantity::from("1.0")],
                interval: Duration::from_secs(1),
                pending_order: None,
            },
        );
        algo.scheduled_orders.insert(
            ClientOrderId::new("O-002"),
            TwapSchedule {
                remaining_sizes: vec![Quantity::from("2.0")],
                interval: Duration::from_secs(2),
                pending_order: None,
            },
        );

        assert!(!algo.scheduled_orders.is_empty());

        // Dispatch through the DataActor entry point the component lifecycle uses
        DataActor::on_reset(&mut algo).unwrap();

        assert!(algo.scheduled_orders.is_empty());
        assert_eq!(algo.core.spawn_sequence(&primary_id), None);
        assert!(!algo.core.is_strategy_subscribed(&strategy_id));
    }

    #[rstest]
    fn test_twap_rejects_non_market_orders() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        let order = OrderAny::Limit(LimitOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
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

        let reason = OrderDeniedReason::UnsupportedOrderType {
            order_type: OrderType::Limit,
        }
        .to_string();
        assert_twap_denied(&mut algo, &order, &reason);
    }

    #[rstest]
    fn test_twap_denies_missing_instrument() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("10"));
        let order = create_market_order_with_params(params);
        let reason = OrderDeniedReason::InstrumentNotFound {
            instrument_id: order.instrument_id(),
        }
        .to_string();

        assert_twap_denied(&mut algo, &order, &reason);
    }

    #[rstest]
    fn test_twap_rejects_missing_params() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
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
            None, // No exec_algorithm_params
            None,
            None,
        ));

        assert_twap_denied(
            &mut algo,
            &order,
            "VALIDATION_FAILED: exec_algorithm_params not found",
        );
    }

    #[rstest]
    #[case(
        None,
        Some("10"),
        "VALIDATION_FAILED: horizon_secs not found in exec_algorithm_params"
    )]
    #[case(
        Some("60"),
        None,
        "VALIDATION_FAILED: interval_secs not found in exec_algorithm_params"
    )]
    #[case(
        Some("not-a-number"),
        Some("10"),
        "VALIDATION_FAILED: horizon_secs=not-a-number is not a valid number"
    )]
    #[case(
        Some("60"),
        Some("not-a-number"),
        "VALIDATION_FAILED: interval_secs=not-a-number is not a valid number"
    )]
    fn test_twap_denies_missing_or_malformed_schedule_parameter(
        #[case] horizon_secs: Option<&str>,
        #[case] interval_secs: Option<&str>,
        #[case] expected_reason: &str,
    ) {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);
        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();

        if let Some(horizon_secs) = horizon_secs {
            params.insert(Ustr::from("horizon_secs"), Ustr::from(horizon_secs));
        }

        if let Some(interval_secs) = interval_secs {
            params.insert(Ustr::from("interval_secs"), Ustr::from(interval_secs));
        }

        assert_twap_denied(
            &mut algo,
            &create_market_order_with_params(params),
            expected_reason,
        );
    }

    #[rstest]
    fn test_twap_rejects_horizon_less_than_interval() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("30"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("60"));

        let order = create_market_order_with_params(params);
        assert_twap_denied(
            &mut algo,
            &order,
            "VALIDATION_FAILED: horizon_secs=30 must be greater than or equal to interval_secs=60",
        );
    }

    #[rstest]
    fn test_twap_rejects_duplicate_order() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("10"));

        let order1 = create_market_order_with_params(params.clone());
        let order2 = create_market_order_with_params(params);

        algo.on_order(order1).unwrap();
        let result = algo.on_order(order2);

        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("already being executed")
        );
    }

    #[rstest]
    fn test_twap_calculates_size_schedule_evenly() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        // 1.2 qty over 60s with 20s intervals = 3 intervals of 0.4 each (divides evenly)
        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();

        // First slice spawned immediately, remaining 2 slices scheduled (no remainder)
        let remaining = &algo
            .scheduled_orders
            .get(&primary_id)
            .unwrap()
            .remaining_sizes;
        assert_eq!(remaining.len(), 2);

        for qty in remaining {
            assert_eq!(*qty, Quantity::from("0.4"));
        }
    }

    #[rstest]
    fn test_twap_reduces_cached_primary_after_first_child_spawn() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("30"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();

        let cache = algo.cache();
        let primary = cache.order(&primary_id).unwrap();
        let spawned = cache.order(&ClientOrderId::from("O-001-E1")).unwrap();

        assert_eq!(primary.quantity(), Quantity::from("0.6"));
        assert_eq!(spawned.quantity(), Quantity::from("0.6"));
        assert_eq!(spawned.exec_spawn_id(), Some(primary_id));
    }

    #[rstest]
    fn test_twap_refused_modify_preserves_remaining_quantity_schedule() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);
        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));
        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();
        algo.on_order(order).unwrap();

        let command = ModifyOrder::new(
            TraderId::from("TRADER-001"),
            None,
            StrategyId::from("STRAT-001"),
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            primary_id,
            None,
            Some(Quantity::from("0.4")),
            None,
            None,
            UUID4::new(),
            0.into(),
            None,
            None,
            None,
        );

        let cause = command.command_id;
        let timers_before = algo.clock().timer_names();
        let remaining_before = algo.scheduled_orders[&primary_id].remaining_sizes.clone();
        let primary_before = algo.cache().order(&primary_id).unwrap();
        algo.handle_modify_order(command).unwrap();

        let primary_quantity = algo.cache().order(&primary_id).unwrap().quantity();
        let scheduled_quantity = algo.scheduled_orders[&primary_id]
            .remaining_sizes
            .iter()
            .fold(Decimal::ZERO, |total, quantity| {
                total + quantity.as_decimal()
            });

        let cached = algo.cache().order(&primary_id).unwrap();

        let OrderEventAny::ModifyDenied(event) = cached.last_event() else {
            panic!("expected local modify denial");
        };

        assert_eq!(event.causation_id, Some(cause));
        assert_eq!(event.client_order_id, primary_id);
        assert_eq!(event.strategy_id, primary_before.strategy_id());
        assert_eq!(event.instrument_id, primary_before.instrument_id());
        assert_eq!(cached.status(), primary_before.status());
        assert_eq!(cached.filled_qty(), primary_before.filled_qty());
        assert_eq!(algo.clock().timer_names(), timers_before);
        assert_eq!(
            algo.scheduled_orders[&primary_id].remaining_sizes,
            remaining_before
        );
        assert_eq!(primary_quantity.as_decimal(), scheduled_quantity);
        assert_eq!(primary_quantity, Quantity::from("0.8"));
    }

    #[rstest]
    fn test_twap_on_order_accepts_already_cached_primary() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();

        // The engine submit path caches the primary before routing to the algorithm
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache.add_order(order.clone(), None, None, false).unwrap();
        }

        algo.on_order(order).unwrap();

        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 2);
    }

    #[rstest]
    fn test_twap_calculates_size_schedule_with_remainder() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);
        let instrument = crypto_perpetual_ethusdt();

        // 1.0 qty over 60s with 20s intervals = 3 intervals
        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params(params);
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();

        // First slice spawned, 3 remaining (2 regular + 1 remainder)
        let remaining = &algo
            .scheduled_orders
            .get(&primary_id)
            .unwrap()
            .remaining_sizes;
        assert_eq!(remaining.len(), 3);
        assert_eq!(
            remaining,
            &[
                Quantity::from("0.333"),
                Quantity::from("0.333"),
                Quantity::from("0.001"),
            ]
        );

        for quantity in remaining {
            assert_eq!(quantity.precision, instrument.size_precision());
            assert_eq!(quantity.raw() % instrument.size_increment().raw(), 0);
        }

        let first = algo
            .cache()
            .order(&ClientOrderId::from("O-001-E1"))
            .unwrap()
            .quantity();
        let total = remaining
            .iter()
            .fold(first.as_decimal(), |sum, qty| sum + qty.as_decimal());
        assert_eq!(total, Quantity::from("1.0").as_decimal());
    }

    #[rstest]
    #[case::non_decimal_increment(
        "0.005",
        Some("0.001"),
        "1.000",
        &["0.330", "0.330", "0.330", "0.010"]
    )]
    #[case::trailing_zero_increment(
        "0.010",
        Some("0.001"),
        "1.100",
        &["0.360", "0.360", "0.360", "0.020"]
    )]
    #[case::remainder_below_min_quantity(
        "0.001",
        Some("0.5"),
        "1.501",
        &["0.500", "0.500", "0.501"]
    )]
    #[case::remainder_without_min_quantity(
        "0.001",
        None,
        "1.000",
        &["0.333", "0.333", "0.333", "0.001"]
    )]
    fn test_twap_schedule_respects_instrument_size_constraints(
        #[case] size_increment: &str,
        #[case] min_quantity: Option<&str>,
        #[case] quantity: &str,
        #[case] expected: &[&str],
    ) {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        let size_increment = Quantity::from(size_increment);
        let min_quantity = min_quantity.map(Quantity::from);
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.size_increment = size_increment;
        instrument.min_quantity = min_quantity;
        add_perpetual_to_cache(&algo, instrument);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let total = Quantity::from(quantity);
        let order = create_market_order_with_params_and_qty(params, total);
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();

        let scheduled = scheduled_sizes(&algo, primary_id);
        let expected: Vec<Quantity> = expected.iter().copied().map(Quantity::from).collect();
        let scheduled_total = scheduled
            .iter()
            .fold(Decimal::ZERO, |sum, qty| sum + qty.as_decimal());

        assert_eq!(scheduled, expected);
        assert!(scheduled.iter().all(|qty| qty.precision == 3));
        assert!(
            scheduled
                .iter()
                .all(|qty| qty.raw() % size_increment.raw() == 0)
        );
        assert!(
            scheduled
                .iter()
                .all(|qty| min_quantity.is_none_or(|min_qty| *qty >= min_qty))
        );
        assert_eq!(scheduled_total, total.as_decimal());
    }

    #[rstest]
    #[case::above_base_max_quantity(
        "0.001",
        "0.001",
        "60000.000",
        &["20000.000", "20000.000", "20000.000"]
    )]
    #[case::off_base_size_grid("0.005", "0.001", "1.001", &["0.333", "0.333", "0.333", "0.002"])]
    #[case::remainder_below_base_min_quantity(
        "0.001",
        "0.5",
        "1.501",
        &["0.500", "0.500", "0.500", "0.001"]
    )]
    fn test_twap_quote_quantity_schedule_skips_base_size_rules(
        #[case] size_increment: &str,
        #[case] min_quantity: &str,
        #[case] quantity: &str,
        #[case] expected: &[&str],
    ) {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        let mut instrument = crypto_perpetual_ethusdt();
        instrument.size_increment = Quantity::from(size_increment);
        instrument.min_quantity = Some(Quantity::from(min_quantity));
        add_perpetual_to_cache(&algo, instrument);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_quote_market_order_with_params_and_qty(params, Quantity::from(quantity));
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();

        let scheduled = scheduled_sizes(&algo, primary_id);
        let expected: Vec<Quantity> = expected.iter().copied().map(Quantity::from).collect();

        assert_eq!(scheduled, expected);
    }

    #[rstest]
    #[case::slice_rounds_away_from_total(
        "30.012",
        "VALIDATION_FAILED: scheduled quantity 30.000 does not equal order quantity 30.012"
    )]
    #[case::slice_rounds_to_zero(
        "0.012",
        "VALIDATION_FAILED: invalid qty_per_interval=0.004: value rounded to zero for quantity"
    )]
    #[case::remainder_rounds_to_zero(
        "30.010",
        "VALIDATION_FAILED: invalid qty_remainder=0.001: value rounded to zero for quantity"
    )]
    fn test_twap_rejects_quote_schedule_changed_by_decimal_rounding(
        #[case] quantity: &str,
        #[case] expected_reason: &str,
    ) {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        // Quote slices round to the two decimals of this increment, below the size precision
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.size_increment = Quantity::from("0.010");
        add_perpetual_to_cache(&algo, instrument);
        let submissions = capture_risk_submissions();

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_quote_market_order_with_params_and_qty(params, Quantity::from(quantity));
        assert_twap_denied(&mut algo, &order, expected_reason);

        assert!(submissions.borrow().is_empty());
    }

    #[rstest]
    fn test_twap_rejects_quantity_above_size_precision(
        #[values(false, true)] is_quote_quantity: bool,
    ) {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);
        let submissions = capture_risk_submissions();

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let quantity = Quantity::from("1.5010");
        let order = if is_quote_quantity {
            create_quote_market_order_with_params_and_qty(params, quantity)
        } else {
            create_market_order_with_params_and_qty(params, quantity)
        };

        assert_twap_denied(
            &mut algo,
            &order,
            "QUANTITY_PRECISION_EXCEEDS_MAXIMUM: quantity=1.5010, precision=4, max_precision=3",
        );

        assert!(submissions.borrow().is_empty());
    }

    #[rstest]
    fn test_twap_children_use_instrument_size_precision() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);
        let instrument = crypto_perpetual_ethusdt();

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("3"));
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();

        let spawned = algo
            .cache()
            .order(&ClientOrderId::from("O-001-E1"))
            .unwrap()
            .quantity();
        assert_eq!(spawned.precision, instrument.size_precision());
        assert!(
            algo.scheduled_orders[&primary_id]
                .remaining_sizes
                .iter()
                .all(|quantity| quantity.precision == instrument.size_precision())
        );
    }

    #[rstest]
    fn test_twap_on_time_event_spawns_next_slice() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        // Use qty that divides evenly: 1.2 / 3 = 0.4 each
        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();

        let submit_params = Params::new(
            [(
                "routing_profile".to_string(),
                serde_json::Value::String("intermediate-slice".to_string()),
            )]
            .into(),
        );
        algo.core
            .remember_submit_params(primary_id, Some(submit_params.clone()));

        algo.on_order(order).unwrap();

        // Verify 2 slices remain after first spawn (no remainder)
        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 2);

        // Simulate timer firing
        let event = TimeEvent::new(primary_id.inner(), UUID4::new(), 0.into(), 0.into());
        ExecutionAlgorithm::on_time_event(&mut algo, &event).unwrap();

        // One slice consumed
        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 1);
        assert_eq!(algo.core.submit_params(&primary_id), Some(submit_params));
    }

    #[rstest]
    fn test_twap_data_actor_dispatch_spawns_next_slice() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();
        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 2);

        // Dispatch through the DataActor entry point the clock callback uses
        let event = TimeEvent::new(primary_id.inner(), UUID4::new(), 0.into(), 0.into());
        algo.handle_time_event(&event);

        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 1);
    }

    #[rstest]
    fn test_twap_on_time_event_completes_on_final_slice() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        // 2 intervals: first spawned immediately, one in scheduled_sizes
        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("30"));

        let order = create_market_order_with_params(params);
        let primary_id = order.client_order_id();

        let submit_params = Params::new(
            [(
                "routing_profile".to_string(),
                serde_json::Value::String("final-slice".to_string()),
            )]
            .into(),
        );
        algo.core
            .remember_submit_params(primary_id, Some(submit_params.clone()));

        algo.on_order(order).unwrap();
        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 1);
        assert_eq!(
            algo.core.submit_params(&primary_id),
            Some(submit_params.clone())
        );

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

        // Simulate timer firing for final slice
        let event = TimeEvent::new(primary_id.inner(), UUID4::new(), 0.into(), 0.into());
        ExecutionAlgorithm::on_time_event(&mut algo, &event).unwrap();

        // Sequence completed, scheduled_sizes removed
        assert!(algo.scheduled_orders.get(&primary_id).is_none());
        assert_eq!(
            received
                .borrow()
                .as_ref()
                .and_then(|cmd| cmd.params.clone()),
            Some(submit_params),
        );
        assert_eq!(algo.core.submit_params(&primary_id), None);
    }

    #[rstest]
    fn test_twap_on_time_event_completes_when_primary_closed() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();

        let submit_params = Params::new(
            [(
                "routing_profile".to_string(),
                serde_json::Value::String("closed-primary".to_string()),
            )]
            .into(),
        );
        algo.core
            .remember_submit_params(primary_id, Some(submit_params));

        algo.on_order(order).unwrap();
        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 2);

        // Mark primary order as closed (canceled)
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            let primary = cache.order(&primary_id).map(|o| o.clone()).unwrap();

            let canceled = OrderCanceledSpec::builder()
                .trader_id(primary.trader_id())
                .strategy_id(primary.strategy_id())
                .instrument_id(primary.instrument_id())
                .client_order_id(primary.client_order_id())
                .build();
            cache
                .update_order(&OrderEventAny::Canceled(canceled))
                .unwrap();
        }

        // Timer fires but primary is closed
        let event = TimeEvent::new(primary_id.inner(), UUID4::new(), 0.into(), 0.into());
        ExecutionAlgorithm::on_time_event(&mut algo, &event).unwrap();

        // Sequence should complete early since primary is closed
        assert!(algo.scheduled_orders.get(&primary_id).is_none());
        assert_eq!(algo.core.submit_params(&primary_id), None);
    }

    #[rstest]
    fn test_twap_on_time_event_completes_when_primary_missing() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);
        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();
        algo.on_order(order).unwrap();

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            let primary = cache.order(&primary_id).map(|order| order.clone()).unwrap();
            let canceled = OrderCanceledSpec::builder()
                .trader_id(primary.trader_id())
                .strategy_id(primary.strategy_id())
                .instrument_id(primary.instrument_id())
                .client_order_id(primary.client_order_id())
                .build();
            cache
                .update_order(&OrderEventAny::Canceled(canceled))
                .unwrap();
            cache.purge_order(primary_id, false).unwrap();
        }
        assert!(algo.cache().order(&primary_id).is_none());

        let event = TimeEvent::new(primary_id.inner(), UUID4::new(), 0.into(), 0.into());
        ExecutionAlgorithm::on_time_event(&mut algo, &event).unwrap();

        // A vanished primary is terminal: the schedule must not outlive it and block the ID
        assert!(algo.scheduled_orders.get(&primary_id).is_none());
        assert!(algo.clock().timer_names().is_empty());
    }

    #[rstest]
    fn test_twap_on_stop_cancels_timers() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params(params);
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();

        let cache = algo.core.cache_rc();
        let borrow = cache.borrow_mut();
        assert_eq!(
            algo.check_shutdown()
                .unwrap_err()
                .downcast::<ComponentAccessError>()
                .unwrap(),
            ComponentAccessError::ReadConflict {
                resource: "cache",
                operation: "cache_ref"
            }
        );
        drop(borrow);

        assert_eq!(
            algo.check_shutdown().unwrap_err().to_string(),
            format!("Unfinished TWAP schedules: {primary_id} remaining quantity=0.667")
        );

        // Verify timer is set
        assert!(
            algo.clock()
                .timer_names()
                .iter()
                .any(|name| name.as_str() == primary_id.as_str())
        );

        // Stop through the DataActor entry point the component lifecycle uses
        DataActor::on_stop(&mut algo).unwrap();

        // Timer should be canceled
        assert!(algo.clock().timer_names().is_empty());
        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 3);
    }

    #[rstest]
    fn test_twap_on_resume_rearms_timer_without_submitting() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);
        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params(params);
        let primary_id = order.client_order_id();
        algo.on_order(order).unwrap();
        let order_count = algo
            .cache()
            .orders_total_count(None, None, None, None, None);

        Component::stop(&mut algo).unwrap();

        // Observe the command bus directly: resubmitting the already-cached primary would
        // leave the order count unchanged, so the count alone cannot prove nothing was sent.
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

        let resume_time = algo.clock().timestamp_ns();
        Component::resume(&mut algo).unwrap();

        assert!(received.borrow().is_none());
        assert_eq!(algo.clock().timer_count(), 1);
        assert_eq!(
            algo.clock().next_time_ns(primary_id.as_str()),
            Some(resume_time + DurationNanos::from_secs(20))
        );
        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 3);
        assert_eq!(
            algo.cache()
                .orders_total_count(None, None, None, None, None),
            order_count
        );
    }

    #[rstest]
    fn test_twap_on_resume_executes_remaining_slices() {
        let mut algo = create_twap_algorithm();
        let clock = register_algorithm_with_clock(&mut algo);
        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();
        algo.on_order(order).unwrap();

        Component::stop(&mut algo).unwrap();
        Component::resume(&mut algo).unwrap();
        assert_eq!(algo.clock().timer_count(), 1);

        let first_events = clock.borrow_mut().advance_time(20_000_000_000.into(), true);
        assert_eq!(first_events.len(), 1);
        algo.handle_time_event(&first_events[0]);
        assert_eq!(algo.scheduled_orders[&primary_id].remaining_sizes.len(), 1);

        let final_events = clock.borrow_mut().advance_time(40_000_000_000.into(), true);
        assert_eq!(final_events.len(), 1);
        algo.handle_time_event(&final_events[0]);
        assert!(algo.scheduled_orders.get(&primary_id).is_none());
    }

    #[rstest]
    #[case::cancel(false, Quantity::from("1.2"), false, 2)]
    #[case::late_fill(true, Quantity::from("1.0"), false, 2)]
    #[case::cancel_final_persistence_failure(false, Quantity::from("1.2"), true, 2)]
    #[case::late_fill_final_persistence_failure(true, Quantity::from("1.0"), true, 2)]
    #[case::cancel_intermediate_persistence_failure(false, Quantity::from("0.8"), true, 3)]
    #[case::late_fill_intermediate_persistence_failure(true, Quantity::from("0.6"), true, 3)]
    fn test_twap_resume_preserves_spawn_accounting(
        #[case] late_fill: bool,
        #[case] expected_primary_qty: Quantity,
        #[case] persistence_failure: bool,
        #[case] slices: usize,
    ) {
        let mut algo = create_twap_algorithm();
        let clock = register_algorithm_with_clock(&mut algo);
        let (database, control) = FailNthAddOrderDatabase::create();
        *algo.core.cache_rc().borrow_mut() = Cache::new(None, Some(Box::new(database)));
        add_instrument_to_cache(&algo);
        let received = Rc::new(RefCell::new(Vec::new()));

        let handler = msgbus::TypedIntoHandler::from({
            let received = received.clone();
            move |command: TradingCommand| {
                if let TradingCommand::SubmitOrder(command) = command {
                    received.borrow_mut().push(command);
                }
            }
        });

        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_queue_execute(),
            handler,
        );
        let mut params = IndexMap::new();

        let horizon = if slices == 3 { "60" } else { "40" };
        let interval_ns = 20_000_000_000_u64;
        params.insert(Ustr::from("horizon_secs"), Ustr::from(horizon));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));
        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();
        algo.on_order(order).unwrap();
        let child = algo
            .cache()
            .order(&received.borrow()[0].client_order_id)
            .unwrap();
        let accepted = OrderAcceptedSpec::builder()
            .trader_id(child.trader_id())
            .strategy_id(child.strategy_id())
            .instrument_id(child.instrument_id())
            .client_order_id(child.client_order_id())
            .venue_order_id(VenueOrderId::from("V-CHILD"))
            .account_id(AccountId::from("BINANCE-001"))
            .build();
        algo.core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Accepted(accepted))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Accepted(accepted));
        let canceled = OrderCanceledSpec::builder()
            .trader_id(child.trader_id())
            .strategy_id(child.strategy_id())
            .instrument_id(child.instrument_id())
            .client_order_id(child.client_order_id())
            .venue_order_id(accepted.venue_order_id)
            .account_id(accepted.account_id)
            .build();

        if persistence_failure {
            control.set_fail_add_order_on(Some(1));
        }

        if !late_fill {
            Component::stop(&mut algo).unwrap();
        }

        algo.core
            .cache_rc()
            .borrow_mut()
            .update_order(&OrderEventAny::Canceled(canceled))
            .unwrap();
        algo.handle_order_event(OrderEventAny::Canceled(canceled));
        if late_fill {
            Component::stop(&mut algo).unwrap();
            let filled = OrderFilledSpec::builder()
                .trader_id(child.trader_id())
                .strategy_id(child.strategy_id())
                .instrument_id(child.instrument_id())
                .client_order_id(child.client_order_id())
                .venue_order_id(accepted.venue_order_id)
                .account_id(accepted.account_id)
                .trade_id(TradeId::from("TRADE-LATE"))
                .order_side(child.order_side())
                .order_type(child.order_type())
                .last_qty(Quantity::from("0.2"))
                .last_px(Price::from("3000.01"))
                .currency(Currency::USDT())
                .liquidity_side(LiquiditySide::Taker)
                .build();
            algo.core
                .cache_rc()
                .borrow_mut()
                .update_order(&OrderEventAny::Filled(filled.clone()))
                .unwrap();
            algo.handle_order_event(OrderEventAny::Filled(filled));
        }

        Component::resume(&mut algo).unwrap();

        let timestamp = interval_ns;
        for step in 0..slices - 1 {
            let timestamp = timestamp + step as u64 * interval_ns;
            let events = clock.borrow_mut().advance_time(timestamp.into(), true);
            assert_eq!(events.len(), 1);
            algo.handle_time_event(&events[0]);
        }

        let received = received.borrow();
        assert_eq!(received.len(), slices);
        let primary = algo
            .cache()
            .order(&received.last().unwrap().client_order_id)
            .unwrap();
        let child = algo.cache().order(&child.client_order_id()).unwrap();
        assert_eq!(primary.client_order_id(), primary_id);
        assert_eq!(primary.quantity(), expected_primary_qty);

        let retried_child_qty = received[1..received.len() - 1]
            .iter()
            .map(|command| {
                algo.cache()
                    .order(&command.client_order_id)
                    .unwrap()
                    .quantity()
                    .as_decimal()
            })
            .sum::<Decimal>();

        assert_eq!(
            child.filled_qty().as_decimal() + retried_child_qty + primary.quantity().as_decimal(),
            Quantity::from("1.2").as_decimal()
        );
        assert!(algo.scheduled_orders.is_empty());
        assert!(algo.clock().timer_names().is_empty());
    }

    #[rstest]
    fn test_twap_on_resume_completes_closed_primary() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);
        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();
        algo.on_order(order).unwrap();
        Component::stop(&mut algo).unwrap();

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            let primary = cache.order(&primary_id).map(|order| order.clone()).unwrap();
            let canceled = OrderCanceledSpec::builder()
                .trader_id(primary.trader_id())
                .strategy_id(primary.strategy_id())
                .instrument_id(primary.instrument_id())
                .client_order_id(primary.client_order_id())
                .build();
            cache
                .update_order(&OrderEventAny::Canceled(canceled))
                .unwrap();
        }

        Component::resume(&mut algo).unwrap();

        assert!(algo.scheduled_orders.get(&primary_id).is_none());
        assert_eq!(algo.clock().timer_count(), 0);
    }

    #[rstest]
    fn test_twap_on_resume_completes_missing_primary() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);
        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();
        algo.on_order(order).unwrap();
        Component::stop(&mut algo).unwrap();

        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            let primary = cache.order(&primary_id).map(|order| order.clone()).unwrap();
            let canceled = OrderCanceledSpec::builder()
                .trader_id(primary.trader_id())
                .strategy_id(primary.strategy_id())
                .instrument_id(primary.instrument_id())
                .client_order_id(primary.client_order_id())
                .build();
            cache
                .update_order(&OrderEventAny::Canceled(canceled))
                .unwrap();
            cache.purge_order(primary_id, false).unwrap();
        }

        assert!(algo.cache().order(&primary_id).is_none());
        Component::resume(&mut algo).unwrap();

        assert!(algo.scheduled_orders.get(&primary_id).is_none());
        assert_eq!(algo.clock().timer_count(), 0);
    }

    #[rstest]
    fn test_twap_fractional_interval_secs() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        // Use fractional interval like Python tests: 3 second horizon, 0.5 second interval
        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("3"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("0.5"));

        let order = create_market_order_with_params(params);
        let primary_id = order.client_order_id();

        // Should not error - fractional seconds should parse correctly
        algo.on_order(order).unwrap();

        // 3 / 0.5 = 6 intervals, first spawned immediately, 5 remaining (plus possible remainder)
        let remaining = &algo
            .scheduled_orders
            .get(&primary_id)
            .unwrap()
            .remaining_sizes;
        assert!(remaining.len() >= 5);
    }

    #[rstest]
    fn test_twap_counts_decimal_intervals_exactly() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        // Float division gives 0.3 / 0.1 = 2.9999999999999996, which would floor to two slices
        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("0.3"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("0.1"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("2.100"));
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();

        assert_eq!(
            scheduled_sizes(&algo, primary_id),
            vec![Quantity::from("0.700"); 3]
        );
    }

    #[rstest]
    fn test_twap_submits_entire_size_when_interval_count_saturates() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);
        let submissions = capture_risk_submissions();

        // 10^11 seconds at one-nanosecond intervals exceeds u64::MAX intervals
        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("100000000000"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("0.000000001"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.0"));
        let primary_id = order.client_order_id();

        algo.on_order(order).unwrap();

        let submitted: Vec<(ClientOrderId, Quantity)> = submissions
            .borrow()
            .iter()
            .map(|command| (command.client_order_id, command.order_init.quantity))
            .collect();

        assert_eq!(submitted, vec![(primary_id, Quantity::from("1.0"))]);
        assert!(algo.scheduled_orders.is_empty());
    }

    #[rstest]
    fn test_twap_submits_entire_size_when_qty_per_interval_below_size_increment() {
        use nautilus_model::instruments::stubs::equity_aapl;

        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        // Use equity with size_increment of 1 (whole shares only)
        let instrument = equity_aapl();
        let instrument_id = instrument.id();
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache
                .add_instrument(InstrumentAny::Equity(instrument))
                .unwrap();
        }

        // 2 shares over 60s with 10s intervals = 6 intervals
        // 2 / 6 = 0.333... which is less than size_increment of 1
        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("10"));

        let client_order_id = ClientOrderId::from("O-002");
        let order = OrderAny::Market(MarketOrder::new(
            TraderId::from("TRADER-001"),
            StrategyId::from("STRAT-001"),
            instrument_id,
            client_order_id,
            OrderSide::Buy,
            Quantity::from("2"),
            TimeInForce::Gtc,
            UUID4::new(),
            0.into(),
            false,
            false,
            None,
            None,
            None,
            None,
            Some(ExecAlgorithmId::new("TWAP")),
            Some(params),
            Some(client_order_id),
            None,
        ));

        let primary_id = order.client_order_id();

        let submit_params = Params::new(
            [(
                "routing_profile".to_string(),
                serde_json::Value::String("whole-size".to_string()),
            )]
            .into(),
        );
        algo.core
            .remember_submit_params(primary_id, Some(submit_params));
        algo.on_order(order).unwrap();

        // Should submit entire size directly (no scheduling)
        assert!(algo.scheduled_orders.get(&primary_id).is_none());
        assert_eq!(algo.core.submit_params(&primary_id), None);
    }

    #[rstest]
    fn test_twap_submits_entire_size_when_qty_per_interval_below_min_quantity() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        let mut instrument = crypto_perpetual_ethusdt();
        instrument.min_quantity = Some(Quantity::from("0.5"));
        {
            let cache_rc = algo.core.cache_rc();
            let mut cache = cache_rc.borrow_mut();
            cache
                .add_instrument(InstrumentAny::CryptoPerpetual(instrument))
                .unwrap();
        }

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("1.2"));
        let primary_id = order.client_order_id();

        let submit_params = Params::new(
            [(
                "routing_profile".to_string(),
                serde_json::Value::String("minimum-quantity".to_string()),
            )]
            .into(),
        );
        algo.core
            .remember_submit_params(primary_id, Some(submit_params));

        algo.on_order(order).unwrap();

        assert!(algo.scheduled_orders.get(&primary_id).is_none());
        assert_eq!(algo.core.submit_params(&primary_id), None);
    }

    #[rstest]
    fn test_twap_rejects_negative_interval_secs() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("-0.5"));

        let order = create_market_order_with_params(params);
        assert_twap_denied(
            &mut algo,
            &order,
            "VALIDATION_FAILED: interval_secs=-0.5 must be finite and positive",
        );
    }

    #[rstest]
    fn test_twap_rejects_negative_horizon_secs() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("-10"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("1"));

        let order = create_market_order_with_params(params);
        assert_twap_denied(
            &mut algo,
            &order,
            "VALIDATION_FAILED: horizon_secs=-10 must be finite and positive",
        );
    }

    #[rstest]
    fn test_twap_rejects_zero_interval_secs() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("0"));

        let order = create_market_order_with_params(params);
        assert_twap_denied(
            &mut algo,
            &order,
            "VALIDATION_FAILED: interval_secs=0 must be finite and positive",
        );
    }

    #[rstest]
    fn test_twap_rejects_huge_finite_interval_before_submission() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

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

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("2e20"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("1e20"));

        let duration_error = Duration::try_from_secs_f64(1e20).unwrap_err();
        let reason = OrderDeniedReason::ValidationFailed {
            detail: format!(
                "interval_secs=100000000000000000000 is not a valid duration: {duration_error}"
            ),
        }
        .to_string();
        assert_twap_denied(&mut algo, &create_market_order_with_params(params), &reason);

        assert!(received.borrow().is_none());
    }

    #[rstest]
    fn test_twap_rejects_subnanosecond_interval_before_submission() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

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

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("2e-10"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("1e-10"));

        assert_twap_denied(
            &mut algo,
            &create_market_order_with_params(params),
            "VALIDATION_FAILED: interval_secs=0.0000000001 rounds to a zero duration",
        );

        assert!(received.borrow().is_none());
    }

    #[rstest]
    fn test_twap_rejects_interval_exceeding_timestamp_headroom_before_submission() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);
        DataActorNative::clock_mut(&mut algo)
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .unwrap()
            .set_time(UnixNanos::new(u64::MAX - 500_000_000));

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

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("2"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("1"));

        assert_twap_denied(
            &mut algo,
            &create_market_order_with_params(params),
            "VALIDATION_FAILED: interval_secs=1 exceeds the clock timestamp headroom",
        );

        assert!(received.borrow().is_none());
    }

    #[rstest]
    #[case::off_grid_quantity(
        "0.005",
        "0.001",
        "10000.0",
        "1.001",
        "VALIDATION_FAILED: invalid order quantity=1.001: `quantity` is not aligned to size increment 0.005, was 1.001"
    )]
    #[case::regular_slice_exceeds_max_quantity(
        "0.001",
        "0.001",
        "0.300",
        "1.200",
        "VALIDATION_FAILED: scheduled quantity=0.400 exceeds max_quantity=0.300"
    )]
    #[case::merged_slice_exceeds_max_quantity(
        "0.001",
        "0.5",
        "0.500",
        "1.501",
        "VALIDATION_FAILED: scheduled quantity=0.501 exceeds max_quantity=0.500"
    )]
    #[case::remainder_exceeds_max_quantity(
        "0.001",
        "0.001",
        "0.001",
        "0.005",
        "VALIDATION_FAILED: scheduled quantity=0.002 exceeds max_quantity=0.001"
    )]
    fn test_twap_rejects_unschedulable_quantity_before_submission(
        #[case] size_increment: &str,
        #[case] min_quantity: &str,
        #[case] max_quantity: &str,
        #[case] quantity: &str,
        #[case] expected_reason: &str,
    ) {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        let mut instrument = crypto_perpetual_ethusdt();
        instrument.size_increment = Quantity::from(size_increment);
        instrument.min_quantity = Some(Quantity::from(min_quantity));
        instrument.max_quantity = Some(Quantity::from(max_quantity));
        add_perpetual_to_cache(&algo, instrument);
        let submissions = capture_risk_submissions();

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("20"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from(quantity));
        assert_twap_denied(&mut algo, &order, expected_reason);

        assert!(submissions.borrow().is_empty());
    }

    #[rstest]
    fn test_twap_rejects_excessive_interval_count_before_submission() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        // One-nanounit slices keep 10^19 intervals above the whole-size fallback
        let mut instrument = crypto_perpetual_ethusdt();
        instrument.size_precision = 9;
        instrument.size_increment = Quantity::from("0.000000001");
        instrument.min_quantity = None;
        add_perpetual_to_cache(&algo, instrument);
        let submissions = capture_risk_submissions();

        let mut params = IndexMap::new();
        params.insert(
            Ustr::from("horizon_secs"),
            Ustr::from("10000000000000000000"),
        );
        params.insert(Ustr::from("interval_secs"), Ustr::from("1"));

        let order = create_market_order_with_params_and_qty(params, Quantity::from("10000000000"));
        assert_twap_denied(
            &mut algo,
            &order,
            "VALIDATION_FAILED: num_intervals=10000000000000000000 exceeds the schedule capacity",
        );

        assert!(submissions.borrow().is_empty());
    }

    #[rstest]
    fn test_twap_rejects_interval_exceeding_nanosecond_range_before_submission() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);
        let submissions = capture_risk_submissions();

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("200000000000"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("100000000000"));

        assert_twap_denied(
            &mut algo,
            &create_market_order_with_params(params),
            "VALIDATION_FAILED: interval_secs=100000000000 exceeds the clock nanosecond range",
        );

        assert!(submissions.borrow().is_empty());
    }

    #[rstest]
    fn test_twap_rejects_nan_interval_secs() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("60"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("NaN"));

        let order = create_market_order_with_params(params);
        assert_twap_denied(
            &mut algo,
            &order,
            "VALIDATION_FAILED: interval_secs=NaN must be finite and positive",
        );
    }

    #[rstest]
    fn test_twap_rejects_infinity_horizon_secs() {
        let mut algo = create_twap_algorithm();
        register_algorithm(&mut algo);

        add_instrument_to_cache(&algo);

        let mut params = IndexMap::new();
        params.insert(Ustr::from("horizon_secs"), Ustr::from("inf"));
        params.insert(Ustr::from("interval_secs"), Ustr::from("10"));

        let order = create_market_order_with_params(params);
        assert_twap_denied(
            &mut algo,
            &order,
            "VALIDATION_FAILED: horizon_secs=inf must be finite and positive",
        );
    }
}
