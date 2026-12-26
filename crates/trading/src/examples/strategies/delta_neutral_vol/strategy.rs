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

//! Delta-neutral short volatility hedger implementation.

use std::fmt::Debug;

use ahash::AHashMap;
use anyhow::Context;
use nautilus_common::{
    actor::{DataActor, DataActorNative},
    timer::TimeEvent,
};
use nautilus_core::{
    DurationNanos, UnixNanos,
    correctness::{check_non_negative_f64, check_positive_u64},
    params::Params,
};
use nautilus_model::{
    data::{
        QuoteTick,
        greeks::{OPTION_PRICING_YEAR, black_scholes_greeks_exact},
        option_chain::OptionGreeks,
    },
    enums::{GreeksConvention, OptionKind, OrderSide, PriceType, TimeInForce},
    events::{
        OrderCanceled, OrderDenied, OrderEventAny, OrderExpired, OrderFillVoided, OrderFilled,
        OrderRejected,
    },
    identifiers::{ClientId, ClientOrderId, InstrumentId},
    instruments::Instrument,
    orders::{Order, OrderAny},
    types::{Price, Quantity},
};
use rust_decimal::{Decimal, RoundingStrategy};
use serde_json::json;
use ustr::Ustr;

use super::config::DeltaNeutralVolConfig;
use crate::{
    nautilus_strategy,
    strategy::{Strategy, StrategyCore},
};

const SELECTION_TIMER: &str = "delta_select";
const SELECTION_INTERVAL: DurationNanos = DurationNanos::from_secs(10);
const REHEDGE_TIMER: &str = "delta_rehedge";

/// Delta-neutral short volatility hedger.
///
/// Tracks a short OTM call and put (strangle) on a configurable option
/// family and delta-hedges the net Greek exposure with the underlying
/// perpetual swap. Checks the delta threshold on each Greeks
/// update and on a periodic timer.
pub struct DeltaNeutralVol {
    pub(super) core: StrategyCore,
    pub(super) config: DeltaNeutralVolConfig,
    pub(super) call_instrument_id: Option<InstrumentId>,
    pub(super) put_instrument_id: Option<InstrumentId>,
    pub(super) subscribed_greeks: Vec<InstrumentId>,
    series_expiry: Option<UnixNanos>,
    pub(super) call_delta: f64,
    pub(super) put_delta: f64,
    pub(super) call_mark_iv: Option<f64>,
    pub(super) put_mark_iv: Option<f64>,
    pub(super) call_quote: Option<QuoteTick>,
    pub(super) put_quote: Option<QuoteTick>,
    pub(super) call_greeks: Option<OptionGreeks>,
    pub(super) put_greeks: Option<OptionGreeks>,
    pub(super) call_delta_ready: bool,
    pub(super) put_delta_ready: bool,
    call_multiplier: f64,
    put_multiplier: f64,
    hedge_delta: f64,
    pub(super) call_position: Decimal,
    pub(super) put_position: Decimal,
    pub(super) hedge_position: Decimal,
    pub(super) order_filled_qty: AHashMap<ClientOrderId, Decimal>,
    pub(super) hedge_pending: bool,
    pub(super) entry_attempted: bool,
}

impl DeltaNeutralVol {
    /// Creates a new [`DeltaNeutralVol`] instance from config.
    #[must_use]
    pub fn new(config: DeltaNeutralVolConfig) -> Self {
        Self {
            core: StrategyCore::new(config.base.clone()),
            call_instrument_id: None,
            put_instrument_id: None,
            subscribed_greeks: Vec::new(),
            series_expiry: None,
            call_delta: 0.0,
            put_delta: 0.0,
            call_mark_iv: None,
            put_mark_iv: None,
            call_quote: None,
            put_quote: None,
            call_greeks: None,
            put_greeks: None,
            call_delta_ready: false,
            put_delta_ready: false,
            call_multiplier: 1.0,
            put_multiplier: 1.0,
            hedge_delta: 1.0,
            call_position: Decimal::ZERO,
            put_position: Decimal::ZERO,
            hedge_position: Decimal::ZERO,
            order_filled_qty: AHashMap::new(),
            hedge_pending: false,
            entry_attempted: false,
            config,
        }
    }

    /// Returns net option and hedge delta in units of the underlying.
    #[must_use]
    pub fn portfolio_delta(&self) -> f64 {
        let call = self.call_position.as_f64();
        let put = self.put_position.as_f64();
        let hedge = self.hedge_position.as_f64();
        self.call_delta * call * self.call_multiplier
            + self.put_delta * put * self.put_multiplier
            + hedge * self.hedge_delta
    }

    /// Returns `true` after both legs receive Black-Scholes Greeks.
    #[must_use]
    pub fn greeks_initialized(&self) -> bool {
        self.call_instrument_id.is_some()
            && self.put_instrument_id.is_some()
            && self.call_delta_ready
            && self.put_delta_ready
    }

    /// Returns `true` when portfolio delta exceeds the rehedge threshold before option expiry.
    #[must_use]
    pub fn should_rehedge(&self) -> bool {
        self.greeks_initialized()
            && self.hedge_delta > 0.0
            && self.portfolio_delta().abs() > self.config.rehedge_delta_threshold
            && self
                .series_expiry
                .is_none_or(|expiry| self.clock().timestamp_ns() < expiry)
    }

    /// Returns `true` when the strategy can attempt to price both entry orders.
    #[must_use]
    pub fn should_enter_strangle(&self) -> bool {
        self.config.enter_strangle
            && self.greeks_initialized()
            && !self.entry_attempted
            && self.call_position.is_zero()
            && self.put_position.is_zero()
            && self.entry_price_data_ready()
            && !self.has_working_entry_orders()
    }

    /// Returns `true` when both legs have quotes or IV inputs for the configured pricing mode.
    #[must_use]
    pub fn entry_price_data_ready(&self) -> bool {
        if self.config.entry_premium_offset_ticks.is_none() {
            return self.call_mark_iv.is_some() && self.put_mark_iv.is_some();
        }

        let ready = |quote: Option<QuoteTick>, greeks: Option<OptionGreeks>| {
            quote.is_some_and(|q| q.ask_price.is_positive())
                || greeks.is_some_and(|g| {
                    g.underlying_price.is_some_and(|p| p > 0.0) && premium_iv(&g).is_some()
                })
        };

        ready(self.call_quote, self.call_greeks) && ready(self.put_quote, self.put_greeks)
    }

    /// Returns `true` when any open or in-flight orders exist on the option legs.
    #[must_use]
    pub fn has_working_entry_orders(&self) -> bool {
        let cache = self.cache();

        for id in [self.call_instrument_id, self.put_instrument_id]
            .into_iter()
            .flatten()
        {
            let open = cache.orders_open(None, Some(&id), None, None, None);
            let inflight = cache.orders_inflight(None, Some(&id), None, None, None);

            if !open.is_empty() || !inflight.is_empty() {
                return true;
            }
        }
        false
    }

    fn enter_strangle(&mut self) -> anyhow::Result<()> {
        if !self.should_enter_strangle() {
            return Ok(());
        }

        let call_id = self.call_instrument_id.unwrap();
        let put_id = self.put_instrument_id.unwrap();
        let contracts = self.config.contracts;
        let tif = self.config.entry_time_in_force;
        let client_id = self.config.client_id;

        let Some((call_price, call_iv)) = self.entry_terms(
            call_id,
            self.call_quote,
            self.call_greeks,
            self.call_mark_iv,
        )?
        else {
            return Ok(());
        };

        let Some((put_price, put_iv)) =
            self.entry_terms(put_id, self.put_quote, self.put_greeks, self.put_mark_iv)?
        else {
            return Ok(());
        };

        log::info!(
            "Entering strangle: SELL {contracts} x {call_id} @ {call_price} + SELL {contracts} x {put_id} @ {put_price}"
        );

        if let Some(ticks) = self.config.entry_premium_offset_ticks {
            log::info!("Entry premium offset (ticks): {ticks}");
        }

        self.submit_entry_order(call_id, contracts, call_price, tif, client_id, call_iv)?;
        self.submit_entry_order(put_id, contracts, put_price, tif, client_id, put_iv)?;
        self.entry_attempted = true;
        Ok(())
    }

    fn entry_terms(
        &self,
        instrument_id: InstrumentId,
        quote: Option<QuoteTick>,
        greeks: Option<OptionGreeks>,
        mark_iv: Option<f64>,
    ) -> anyhow::Result<Option<(Price, Option<f64>)>> {
        let cache = self.cache();
        let instrument = cache.try_instrument(&instrument_id)?;
        let now = self.clock().timestamp_ns();
        let Some(expiry) = instrument.expiration_ns().filter(|t| *t > now) else {
            return Ok(None);
        };

        let offset = self.config.entry_premium_offset_ticks;
        let iv = if offset.is_none() {
            let Some(iv) = mark_iv
                .map(|v| v - self.config.entry_iv_offset)
                .filter(|v| v.is_finite() && *v > 0.0)
            else {
                return Ok(None);
            };

            Some(iv)
        } else {
            None
        };

        let Some(premium) = quote
            .filter(|q| q.ask_price.is_positive())
            .map(|q| q.ask_price.as_decimal())
            .or_else(|| model_premium(&instrument, &greeks?, iv, expiry - now))
        else {
            return Ok(None);
        };

        let Some(price) = instrument
            .next_price_from_decimal(OrderSide::Sell, premium, offset.unwrap_or_default())
            .filter(|p| p.is_positive())
        else {
            return Ok(None);
        };

        Ok(Some((price, iv)))
    }

    fn submit_entry_order(
        &mut self,
        instrument_id: InstrumentId,
        contracts: u64,
        price: Price,
        tif: TimeInForce,
        client_id: ClientId,
        iv: Option<f64>,
    ) -> anyhow::Result<()> {
        let params = iv.map(|iv| {
            let key = &self.config.iv_param_key;
            log::info!(
                "{instrument_id}: {key}={iv}, iv_offset={}",
                self.config.entry_iv_offset
            );
            Params::new([(key.clone(), json!(iv.to_string()))].into())
        });

        let order = self.order().limit(
            instrument_id,
            OrderSide::Sell,
            Quantity::from_decimal_dp(Decimal::from(contracts), 0)?,
            price,
            Some(tif),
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
        );

        self.submit_order(order, None, Some(client_id), params)
    }

    fn check_rehedge(&mut self) -> anyhow::Result<()> {
        if !self.should_rehedge() {
            return Ok(());
        }

        let hedge_id = self.config.hedge_instrument_id;

        // Reconciliation can reopen a hedge after its final fill cleared the pending flag
        if self.hedge_pending
            || self.cache().orders_open_count(
                None,
                Some(&hedge_id),
                self.strategy_id().as_ref(),
                None,
                None,
            ) > 0
        {
            log::info!("Hedge order already pending, skipping rehedge");
            return Ok(());
        }

        let delta = self.portfolio_delta();
        let side = if delta > 0.0 {
            OrderSide::Sell
        } else {
            OrderSide::Buy
        };

        let instrument = self.cache().try_instrument(&hedge_id)?;
        let increment = instrument.size_increment().as_decimal();
        let quantity = Decimal::from_f64_retain(delta.abs() / self.hedge_delta)
            .context("Hedge delta exceeds the decimal range")?;
        let steps = quantity
            .checked_div(increment)
            .context("Hedge size exceeds the decimal range")?
            .round_dp_with_strategy(0, RoundingStrategy::MidpointAwayFromZero);
        let hedge_quantity =
            Quantity::from_decimal_dp(steps * increment, instrument.size_precision())?;

        if hedge_quantity.is_zero()
            || instrument
                .min_quantity()
                .is_some_and(|min| hedge_quantity < min)
        {
            return Ok(());
        }

        log::info!(
            "Rehedging: portfolio_delta={delta:.4}, submitting {side:?} {hedge_quantity} on {hedge_id}",
        );

        let order = self.order().market(
            hedge_id,
            side,
            hedge_quantity,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        self.hedge_pending = true;

        if let Err(e) = self.submit_order(order, None, Some(self.config.client_id), None) {
            self.hedge_pending = false;
            return Err(e);
        }

        Ok(())
    }

    fn cached_position(&self, instrument_id: InstrumentId) -> Decimal {
        self.cache()
            .positions_open(None, Some(&instrument_id), None, None, None)
            .iter()
            .map(|p| p.signed_qty)
            .sum()
    }

    fn position_mut(&mut self, instrument_id: InstrumentId) -> Option<&mut Decimal> {
        if instrument_id == self.config.hedge_instrument_id {
            Some(&mut self.hedge_position)
        } else if Some(instrument_id) == self.call_instrument_id {
            Some(&mut self.call_position)
        } else if Some(instrument_id) == self.put_instrument_id {
            Some(&mut self.put_position)
        } else {
            None
        }
    }
}

nautilus_strategy!(DeltaNeutralVol, {
    fn on_order_filled(&mut self, event: &OrderFilled) {
        if let Some(position) = self.position_mut(event.instrument_id) {
            let qty = event.last_qty.as_decimal();
            let signed_qty = match event.order_side {
                OrderSide::Buy => qty,
                OrderSide::Sell => -qty,
            };
            *position += signed_qty;
            *self
                .order_filled_qty
                .entry(event.client_order_id)
                .or_default() += qty;
        }

        if event.instrument_id == self.config.hedge_instrument_id {
            let is_closed = self
                .cache()
                .order(&event.client_order_id)
                .is_some_and(|o| o.is_closed());

            if is_closed {
                self.hedge_pending = false;
            }
        }

        log::info!(
            "Fill: {} {:.4} {} | positions: call={}, put={}, hedge={}",
            event.order_side,
            event.last_qty,
            event.instrument_id,
            self.call_position,
            self.put_position,
            self.hedge_position,
        );
    }

    fn on_order_fill_voided(&mut self, event: &OrderFillVoided) {
        let Some(applied_qty) = self.order_filled_qty.get(&event.client_order_id).copied() else {
            return;
        };
        let corrected_qty = {
            let cache = self.cache();
            let Some(order) = cache.order(&event.client_order_id) else {
                log::warn!(
                    "Cannot refresh voided fill, order {} missing from cache",
                    event.client_order_id
                );
                return;
            };
            // A fill recorded after this void adds its own quantity when its callback runs
            order.filled_qty().as_decimal() - later_fill_qty(&order, event)
        };
        let delta = corrected_qty - applied_qty;
        let signed_delta = match event.order_side {
            OrderSide::Buy => delta,
            OrderSide::Sell => -delta,
        };

        if let Some(position) = self.position_mut(event.instrument_id) {
            *position += signed_delta;
            self.order_filled_qty
                .insert(event.client_order_id, corrected_qty);
        }
    }

    fn on_order_canceled(&mut self, event: &OrderCanceled) {
        let instrument_id = self
            .cache()
            .order(&event.client_order_id)
            .map(|o| o.instrument_id());

        if instrument_id == Some(self.config.hedge_instrument_id) {
            self.hedge_pending = false;
        }
    }

    fn on_order_rejected(&mut self, event: OrderRejected) {
        if event.instrument_id == self.config.hedge_instrument_id {
            self.hedge_pending = false;
        }
    }

    fn on_order_denied(&mut self, event: OrderDenied) {
        if event.instrument_id == self.config.hedge_instrument_id {
            self.hedge_pending = false;
        }
    }

    fn on_order_expired(&mut self, event: OrderExpired) {
        if event.instrument_id == self.config.hedge_instrument_id {
            self.hedge_pending = false;
        }
    }
});

impl Debug for DeltaNeutralVol {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(DeltaNeutralVol))
            .field("config", &self.config)
            .field("call_instrument_id", &self.call_instrument_id)
            .field("put_instrument_id", &self.put_instrument_id)
            .field("call_delta", &self.call_delta)
            .field("put_delta", &self.put_delta)
            .field("portfolio_delta", &self.portfolio_delta())
            .finish()
    }
}

impl DataActor for DeltaNeutralVol {
    fn on_start(&mut self) -> anyhow::Result<()> {
        check_positive_u64(self.config.rehedge_interval_secs, "rehedge_interval_secs")?;
        check_non_negative_f64(
            self.config.rehedge_delta_threshold,
            "rehedge_delta_threshold",
        )?;

        if self.config.enter_strangle {
            check_positive_u64(self.config.contracts, "contracts")?;
        }

        let hedge_id = self.config.hedge_instrument_id;
        DataActor::on_reset(self)?;
        let hedge = self.cache().try_instrument(&hedge_id)?;
        self.hedge_delta = if hedge.is_inverse() {
            0.0
        } else {
            hedge.multiplier().as_f64()
        };

        log::info!(
            "Strangle: enter_strangle={}, quantity={} per leg, hedge on {hedge_id}, threshold={}, interval={}s",
            self.config.enter_strangle,
            self.config.contracts,
            self.config.rehedge_delta_threshold,
            self.config.rehedge_interval_secs,
        );
        self.subscribe_candidates(&hedge);
        anyhow::ensure!(
            !self.subscribed_greeks.is_empty(),
            "No live options for {} matching {hedge_id}",
            self.config.option_family
        );
        let client_id = self.config.client_id;
        self.subscribe_quotes(hedge_id, Some(client_id), None);
        self.clock().set_timer_ns(
            SELECTION_TIMER,
            SELECTION_INTERVAL,
            None,
            None,
            None,
            None,
            None,
        )?;
        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        for timer in [SELECTION_TIMER, REHEDGE_TIMER] {
            if self.clock().timer_exists(timer) {
                self.clock().cancel_timer(timer);
            }
        }

        let ids: Vec<InstrumentId> = std::mem::take(&mut self.subscribed_greeks);
        let client_id = self.config.client_id;
        if !ids.is_empty() {
            self.unsubscribe_option_greeks(ids, Some(client_id), Some(greeks_params()));
        }

        if let Some(call_id) = self.call_instrument_id {
            if self.config.enter_strangle {
                self.unsubscribe_quotes(call_id, Some(client_id), None);
            }
            self.cancel_all_orders(call_id, None, None, true, None)?;
        }

        if let Some(put_id) = self.put_instrument_id {
            if self.config.enter_strangle {
                self.unsubscribe_quotes(put_id, Some(client_id), None);
            }
            self.cancel_all_orders(put_id, None, None, true, None)?;
        }

        let hedge_id = self.config.hedge_instrument_id;
        self.unsubscribe_quotes(hedge_id, Some(client_id), None);
        self.cancel_all_orders(hedge_id, None, None, true, None)?;
        self.hedge_pending = false;

        log::info!("Delta-neutral vol strategy stopped, positions left unchanged");

        Ok(())
    }

    fn on_option_greeks(&mut self, greeks: &OptionGreeks) -> anyhow::Result<()> {
        if greeks.convention != GreeksConvention::BlackScholes || !greeks.greeks.delta.is_finite() {
            return Ok(());
        }

        if Some(greeks.instrument_id) == self.call_instrument_id {
            self.call_greeks = Some(*greeks);
            self.call_delta = greeks.greeks.delta;
            self.call_delta_ready = true;

            if let Some(iv) = greeks.mark_iv {
                self.call_mark_iv = Some(iv);
            }
        } else if Some(greeks.instrument_id) == self.put_instrument_id {
            self.put_greeks = Some(*greeks);
            self.put_delta = greeks.greeks.delta;
            self.put_delta_ready = true;

            if let Some(iv) = greeks.mark_iv {
                self.put_mark_iv = Some(iv);
            }
        } else {
            return Ok(());
        }

        let portfolio_delta = self.portfolio_delta();

        log::info!(
            "Greeks update: {} delta={:.4} | portfolio_delta={portfolio_delta:.4} \
             (call={}, put={}, hedge={})",
            greeks.instrument_id,
            greeks.greeks.delta,
            self.call_position,
            self.put_position,
            self.hedge_position,
        );

        self.enter_strangle()?;
        self.check_rehedge()
    }

    fn on_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        if quote.instrument_id == self.config.hedge_instrument_id {
            let cache = DataActorNative::try_cache_ref(&self.core)?;
            let hedge = cache.try_instrument(&quote.instrument_id)?;
            if !hedge.is_inverse() {
                return Ok(());
            }

            self.hedge_delta = 0.0;

            if quote.bid_price.is_positive() && quote.ask_price.is_positive() {
                let mid = quote.extract_price_f64(PriceType::Mid)?;
                self.hedge_delta = hedge.multiplier().as_f64() / mid;
            }

            return Ok(());
        }

        let (entry_quote, leg) = if Some(quote.instrument_id) == self.call_instrument_id {
            (&mut self.call_quote, "Call")
        } else if Some(quote.instrument_id) == self.put_instrument_id {
            (&mut self.put_quote, "Put")
        } else {
            return Ok(());
        };

        *entry_quote = Some(*quote);
        log::debug!(
            "{leg} quote: bid={} ask={} on {}",
            quote.bid_price,
            quote.ask_price,
            quote.instrument_id,
        );
        self.enter_strangle()
    }

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        if event.name == SELECTION_TIMER && self.call_instrument_id.is_none() {
            return self.select_legs();
        }

        if event.name == REHEDGE_TIMER {
            let order_ids_purged: Vec<_> = {
                let cache = self.cache();
                self.order_filled_qty
                    .keys()
                    .filter(|id| !cache.order_exists(id))
                    .copied()
                    .collect()
            };

            for id in order_ids_purged {
                self.order_filled_qty.remove(&id);
            }

            self.check_rehedge()?;
        }

        Ok(())
    }

    fn on_reset(&mut self) -> anyhow::Result<()> {
        self.call_instrument_id = None;
        self.put_instrument_id = None;
        self.subscribed_greeks.clear();
        self.series_expiry = None;
        self.call_delta = 0.0;
        self.put_delta = 0.0;
        self.call_mark_iv = None;
        self.put_mark_iv = None;
        self.call_quote = None;
        self.put_quote = None;
        self.call_greeks = None;
        self.put_greeks = None;
        self.call_delta_ready = false;
        self.put_delta_ready = false;
        self.call_multiplier = 1.0;
        self.put_multiplier = 1.0;
        self.hedge_delta = 1.0;
        self.call_position = Decimal::ZERO;
        self.put_position = Decimal::ZERO;
        self.hedge_position = Decimal::ZERO;
        self.order_filled_qty.clear();
        self.hedge_pending = false;
        self.entry_attempted = false;
        Ok(())
    }
}

fn later_fill_qty(order: &OrderAny, voided: &OrderFillVoided) -> Decimal {
    let events = order.events();

    let Some(position) = events.iter().position(|event| {
        matches!(event, OrderEventAny::FillVoided(event) if event.event_id == voided.event_id)
    }) else {
        return Decimal::ZERO;
    };

    events[position + 1..]
        .iter()
        .filter_map(|event| match event {
            OrderEventAny::Filled(fill) => Some(fill.last_qty.as_decimal()),
            _ => None,
        })
        .sum()
}

fn model_premium(
    instrument: &impl Instrument,
    greeks: &OptionGreeks,
    entry_iv: Option<f64>,
    time_to_expiry: DurationNanos,
) -> Option<Decimal> {
    let underlying = greeks.underlying_price.filter(|p| *p > 0.0)?;
    let (source, vol) = entry_iv
        .map(|v| ("entry_iv", v))
        .or_else(|| premium_iv(greeks))?;
    let strike = instrument.strike_price()?.as_f64();
    let is_call = instrument.option_kind()? == OptionKind::Call;
    let years = time_to_expiry.as_secs_f64() / OPTION_PRICING_YEAR.as_secs_f64();
    let price = black_scholes_greeks_exact(underlying, 0.0, 0.0, vol, is_call, strike, years).price;
    let premium = if instrument.is_inverse() {
        price / underlying
    } else {
        price
    };

    let premium = Decimal::try_from(premium)
        .ok()
        .filter(|p| *p > Decimal::ZERO)?;
    log::info!(
        "Model premium for {}: {premium} ({source}={vol}, underlying={underlying}, strike={strike}, years={years})",
        instrument.id()
    );
    Some(premium)
}

fn premium_iv(greeks: &OptionGreeks) -> Option<(&'static str, f64)> {
    [("ask_iv", greeks.ask_iv), ("mark_iv", greeks.mark_iv)]
        .into_iter()
        .find_map(|(source, iv)| {
            iv.filter(|v| v.is_finite() && *v > 0.0)
                .map(|v| (source, v))
        })
}

fn greeks_params() -> Params {
    Params::new(
        [(
            "greeks_convention".to_string(),
            json!(GreeksConvention::BlackScholes.to_string()),
        )]
        .into(),
    )
}

impl DeltaNeutralVol {
    fn subscribe_candidates(&mut self, hedge: &impl Instrument) {
        let (expiry, ids) = self.option_candidates(hedge);
        self.series_expiry = expiry;
        let expired = std::mem::replace(&mut self.subscribed_greeks, ids);
        let client_id = self.config.client_id;

        // Keep shared option-family channels active across expiries
        if !self.subscribed_greeks.is_empty() {
            log::info!(
                "Collecting Black-Scholes Greeks for {} options",
                self.subscribed_greeks.len()
            );
            self.subscribe_option_greeks(
                self.subscribed_greeks.clone(),
                Some(client_id),
                Some(greeks_params()),
            );
        }

        if !expired.is_empty() {
            self.unsubscribe_option_greeks(expired, Some(client_id), Some(greeks_params()));
        }
    }

    fn option_candidates(&self, hedge: &impl Instrument) -> (Option<UnixNanos>, Vec<InstrumentId>) {
        let underlying = Ustr::from(&self.config.option_family);
        let now = self.clock().timestamp_ns();
        let cache = self.core.cache_ref();
        let instruments = cache.instruments(&hedge.id().venue, Some(&underlying));
        let mut options = Vec::new();

        for inst in instruments {
            let Some(expiry) = inst.expiration_ns() else {
                continue;
            };

            if expiry <= now
                || inst.option_kind().is_none()
                || inst.settlement_currency() != hedge.settlement_currency()
                || self
                    .config
                    .expiry_filter
                    .as_ref()
                    .is_some_and(|filter| !inst.symbol().as_str().contains(filter))
            {
                continue;
            }

            options.push((expiry, inst.id()));
        }

        let nearest = options.iter().map(|(expiry, _)| *expiry).min();
        let mut ids: Vec<_> = options
            .into_iter()
            .filter_map(|(expiry, id)| (Some(expiry) == nearest).then_some(id))
            .collect();
        ids.sort_unstable();
        (nearest, ids)
    }

    fn closest_leg(&self, kind: OptionKind, target: f64) -> Option<(OptionGreeks, Price, f64)> {
        let cache = self.core.cache_ref();
        let now = self.clock().timestamp_ns();
        let cutoff = now.saturating_sub(SELECTION_INTERVAL);
        self.subscribed_greeks
            .iter()
            .filter_map(|id| {
                let greeks = cache.option_greeks(id)?;
                let instrument = cache.instrument(id)?;
                let strike = instrument.strike_price()?;
                let underlying = greeks.underlying_price?;
                let delta = greeks.greeks.delta;
                let otm = match kind {
                    OptionKind::Call => strike.as_f64() > underlying && delta > 0.0 && delta < 1.0,
                    OptionKind::Put => strike.as_f64() < underlying && delta < 0.0 && delta > -1.0,
                };

                if !otm
                    || underlying <= 0.0
                    || greeks.convention != GreeksConvention::BlackScholes
                    || instrument.option_kind() != Some(kind)
                    || instrument.expiration_ns()? <= now
                    || greeks.ts_event.min(greeks.ts_init) < cutoff
                {
                    return None;
                }

                Some((greeks, strike, instrument.multiplier().as_f64()))
            })
            .min_by(|(a, ..), (b, ..)| {
                (a.greeks.delta - target)
                    .abs()
                    .total_cmp(&(b.greeks.delta - target).abs())
            })
            .map(|(greeks, strike, multiplier)| (*greeks, strike, multiplier))
    }

    fn select_legs(&mut self) -> anyhow::Result<()> {
        let (Some((call, call_strike, call_multiplier)), Some((put, put_strike, put_multiplier))) = (
            self.closest_leg(OptionKind::Call, self.config.target_call_delta),
            self.closest_leg(OptionKind::Put, self.config.target_put_delta),
        ) else {
            if self
                .series_expiry
                .is_none_or(|t| t <= self.clock().timestamp_ns())
            {
                let hedge = self
                    .cache()
                    .try_instrument(&self.config.hedge_instrument_id)?;
                self.subscribe_candidates(&hedge);
            }

            log::info!("Waiting for OTM call and put Greeks");
            return Ok(());
        };

        if call_strike <= put_strike {
            log::info!("Waiting for a call strike above the put strike");
            return Ok(());
        }

        let call_id = call.instrument_id;
        let put_id = put.instrument_id;
        let hedge_id = self.config.hedge_instrument_id;
        let client_id = self.config.client_id;
        self.clock().cancel_timer(SELECTION_TIMER);
        let mut unused = std::mem::replace(&mut self.subscribed_greeks, vec![call_id, put_id]);
        unused.retain(|id| *id != call_id && *id != put_id);
        if !unused.is_empty() {
            self.unsubscribe_option_greeks(unused, Some(client_id), Some(greeks_params()));
        }

        self.call_instrument_id = Some(call_id);
        self.put_instrument_id = Some(put_id);
        self.call_multiplier = call_multiplier;
        self.put_multiplier = put_multiplier;
        log::info!(
            "Selected call: {call_id} (strike={call_strike}) delta={:.4} underlying={}",
            call.greeks.delta,
            call.underlying_price.unwrap()
        );
        log::info!(
            "Selected put: {put_id} (strike={put_strike}) delta={:.4} underlying={}",
            put.greeks.delta,
            put.underlying_price.unwrap()
        );
        self.hydrate_positions(call_id, put_id, hedge_id);
        if self.config.enter_strangle {
            self.subscribe_quotes(call_id, Some(client_id), None);
            self.subscribe_quotes(put_id, Some(client_id), None);
        }

        let interval = DurationNanos::try_from_secs(self.config.rehedge_interval_secs)?;
        self.clock()
            .set_timer_ns(REHEDGE_TIMER, interval, None, None, None, None, None)?;
        Ok(())
    }

    fn hydrate_positions(
        &mut self,
        call_id: InstrumentId,
        put_id: InstrumentId,
        hedge_id: InstrumentId,
    ) {
        let strategy_id = self.strategy_id().expect("Registered strategy has an ID");
        self.call_position = self.cached_position(call_id);
        self.put_position = self.cached_position(put_id);
        self.hedge_position = self.cached_position(hedge_id);
        self.order_filled_qty = {
            let cache = self.cache();
            [call_id, put_id, hedge_id]
                .iter()
                .flat_map(|id| cache.orders(None, Some(id), Some(&strategy_id), None, None))
                .map(|order| (order.client_order_id(), order.filled_qty().as_decimal()))
                .collect()
        };

        if !self.call_position.is_zero()
            || !self.put_position.is_zero()
            || !self.hedge_position.is_zero()
        {
            log::info!(
                "Hydrated positions: call={}, put={}, hedge={}",
                self.call_position,
                self.put_position,
                self.hedge_position,
            );
        }
    }
}
