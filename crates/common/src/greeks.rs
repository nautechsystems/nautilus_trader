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

//! Greeks calculator for options and futures.

use std::{cell::RefCell, collections::HashMap, fmt::Debug, rc::Rc};

use ahash::AHashMap;
use jiff::tz::Offset;
use nautilus_core::{
    UnixNanos,
    datetime::{NANOSECONDS_IN_DAY, NANOSECONDS_IN_SECOND, SECONDS_IN_DAY},
};
use nautilus_model::{
    data::greeks::{
        GreeksData, OPTION_PRICING_YEAR, OptionGreekValues, OptionValuationError, PortfolioGreeks,
        black_scholes_greeks_checked, check_option_inputs, imply_vol_and_greeks_checked,
    },
    enums::{AssetClass, InstrumentClass, OptionKind, PositionSide, PriceType},
    identifiers::{InstrumentId, StrategyId, Venue},
    instruments::{Instrument, any::InstrumentAny},
    position::Position,
    types::{Currency, Price, fixed::check_float_precision},
};
use ustr::Ustr;

use crate::{
    actor::DataActorNative,
    cache::{Cache, refs::PositionRef},
    clock::Clock,
    msgbus,
    msgbus::TypedHandler,
};

const DEFAULT_INTEREST_RATE: f64 = 0.0425;
const SECONDS_PER_YEAR: f64 = OPTION_PRICING_YEAR.as_secs_f64();
const NANOSECONDS_PER_YEAR: f64 = OPTION_PRICING_YEAR.as_u64() as f64;
const DAYS_PER_YEAR: f64 = SECONDS_PER_YEAR / SECONDS_IN_DAY as f64;
const LEGACY_DAYS_PER_YEAR: f64 = 365.25;

/// Type alias for a greeks filter function.
pub type GreeksFilter = Box<dyn Fn(&GreeksData) -> bool>;

/// Cloneable wrapper for greeks filter functions.
#[derive(Clone)]
pub enum GreeksFilterCallback {
    /// Function pointer (non-capturing closure)
    Function(fn(&GreeksData) -> bool),
    /// Boxed closure (may capture variables)
    Closure(std::rc::Rc<dyn Fn(&GreeksData) -> bool>),
}

impl GreeksFilterCallback {
    /// Create a new filter from a function pointer.
    pub fn from_fn(f: fn(&GreeksData) -> bool) -> Self {
        Self::Function(f)
    }

    /// Create a new filter from a closure.
    pub fn from_closure<F>(f: F) -> Self
    where
        F: Fn(&GreeksData) -> bool + 'static,
    {
        Self::Closure(std::rc::Rc::new(f))
    }

    /// Call the filter function.
    pub fn call(&self, data: &GreeksData) -> bool {
        match self {
            Self::Function(f) => f(data),
            Self::Closure(f) => f(data),
        }
    }

    /// Convert to the original `GreeksFilter` type.
    pub fn to_greeks_filter(self) -> GreeksFilter {
        match self {
            Self::Function(f) => Box::new(f),
            Self::Closure(f) => {
                let f_clone = f.clone();
                Box::new(move |data| f_clone(data))
            }
        }
    }
}

impl Debug for GreeksFilterCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Function(_) => f.write_str("GreeksFilterCallback::Function"),
            Self::Closure(_) => f.write_str("GreeksFilterCallback::Closure"),
        }
    }
}

/// Builder for instrument greeks calculation parameters.
#[derive(Debug, bon::Builder)]
pub struct InstrumentGreeksParams {
    /// The instrument ID to calculate greeks for
    pub instrument_id: InstrumentId,
    /// Flat interest rate (default: 0.0425)
    #[builder(default = DEFAULT_INTEREST_RATE)]
    pub flat_interest_rate: f64,
    /// Flat dividend yield
    pub flat_dividend_yield: Option<f64>,
    /// Spot price shock (default: 0.0)
    #[builder(default = 0.0)]
    pub spot_shock: f64,
    /// Volatility shock (default: 0.0)
    #[builder(default = 0.0)]
    pub vol_shock: f64,
    /// Time to expiry shock (default: 0.0)
    #[builder(default = 0.0)]
    pub time_to_expiry_shock: f64,
    /// Whether to use cached greeks (default: false)
    #[builder(default = false)]
    pub use_cached_greeks: bool,
    /// Whether to update vol from cached greeks (default: false)
    #[builder(default = false)]
    pub update_vol: bool,
    /// Whether to cache greeks (default: false)
    #[builder(default = false)]
    pub cache_greeks: bool,
    /// Whether to publish greeks (default: false)
    #[builder(default = false)]
    pub publish_greeks: bool,
    /// Event timestamp
    pub ts_event: Option<UnixNanos>,
    /// Position for PnL calculation
    pub position: Option<Position>,
    /// Whether to compute percent greeks (default: false)
    #[builder(default = false)]
    pub percent_greeks: bool,
    /// Index instrument ID for beta weighting
    pub index_instrument_id: Option<InstrumentId>,
    /// Beta weights for portfolio calculations
    pub beta_weights: Option<HashMap<InstrumentId, f64>>,
    /// Base value in days for time-weighting vega
    pub vega_time_weight_base: Option<i32>,
    /// Volatility index instrument ID for vega beta weighting, for example VIX.
    pub vol_index_instrument_id: Option<InstrumentId>,
    /// Volatility beta weights for portfolio vega calculations
    pub vol_beta_weights: Option<HashMap<InstrumentId, f64>>,
}

impl InstrumentGreeksParams {
    /// Calculate instrument greeks using the builder parameters.
    ///
    /// # Errors
    ///
    /// Returns an error if the greeks calculation fails.
    pub fn calculate(&self, calculator: &GreeksCalculator) -> anyhow::Result<GreeksData> {
        calculator.instrument_greeks(
            self.instrument_id,
            Some(self.flat_interest_rate),
            self.flat_dividend_yield,
            Some(self.spot_shock),
            Some(self.vol_shock),
            Some(self.time_to_expiry_shock),
            Some(self.use_cached_greeks),
            Some(self.update_vol),
            Some(self.cache_greeks),
            Some(self.publish_greeks),
            self.ts_event,
            self.position.clone(),
            Some(self.percent_greeks),
            self.index_instrument_id,
            self.beta_weights.as_ref(),
            self.vega_time_weight_base,
            self.vol_index_instrument_id,
            self.vol_beta_weights.as_ref(),
        )
    }
}

/// Builder for portfolio greeks calculation parameters.
#[derive(bon::Builder)]
pub struct PortfolioGreeksParams {
    /// List of underlying symbols to filter by
    pub underlyings: Option<Vec<String>>,
    /// Venue to filter positions by
    pub venue: Option<Venue>,
    /// Instrument ID to filter positions by
    pub instrument_id: Option<InstrumentId>,
    /// Strategy ID to filter positions by
    pub strategy_id: Option<StrategyId>,
    /// Position side to filter by (default: `None`)
    pub side: Option<PositionSide>,
    /// Flat interest rate (default: 0.0425)
    #[builder(default = DEFAULT_INTEREST_RATE)]
    pub flat_interest_rate: f64,
    /// Flat dividend yield
    pub flat_dividend_yield: Option<f64>,
    /// Spot price shock (default: 0.0)
    #[builder(default = 0.0)]
    pub spot_shock: f64,
    /// Volatility shock (default: 0.0)
    #[builder(default = 0.0)]
    pub vol_shock: f64,
    /// Time to expiry shock (default: 0.0)
    #[builder(default = 0.0)]
    pub time_to_expiry_shock: f64,
    /// Whether to use cached greeks (default: false)
    #[builder(default = false)]
    pub use_cached_greeks: bool,
    /// Whether to update vol from cached greeks (default: false)
    #[builder(default = false)]
    pub update_vol: bool,
    /// Whether to cache greeks (default: false)
    #[builder(default = false)]
    pub cache_greeks: bool,
    /// Whether to publish greeks (default: false)
    #[builder(default = false)]
    pub publish_greeks: bool,
    /// Whether to compute percent greeks (default: false)
    #[builder(default = false)]
    pub percent_greeks: bool,
    /// Index instrument ID for beta weighting
    pub index_instrument_id: Option<InstrumentId>,
    /// Beta weights for portfolio calculations
    pub beta_weights: Option<HashMap<InstrumentId, f64>>,
    /// Filter function for greeks
    pub greeks_filter: Option<GreeksFilterCallback>,
    /// Base value in days for time-weighting vega
    pub vega_time_weight_base: Option<i32>,
    /// Volatility index instrument ID for vega beta weighting, for example VIX.
    pub vol_index_instrument_id: Option<InstrumentId>,
    /// Volatility beta weights for portfolio vega calculations
    pub vol_beta_weights: Option<HashMap<InstrumentId, f64>>,
}

impl Debug for PortfolioGreeksParams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(PortfolioGreeksParams))
            .field("underlyings", &self.underlyings)
            .field("venue", &self.venue)
            .field("instrument_id", &self.instrument_id)
            .field("strategy_id", &self.strategy_id)
            .field("side", &self.side)
            .field("flat_interest_rate", &self.flat_interest_rate)
            .field("flat_dividend_yield", &self.flat_dividend_yield)
            .field("spot_shock", &self.spot_shock)
            .field("vol_shock", &self.vol_shock)
            .field("time_to_expiry_shock", &self.time_to_expiry_shock)
            .field("use_cached_greeks", &self.use_cached_greeks)
            .field("update_vol", &self.update_vol)
            .field("cache_greeks", &self.cache_greeks)
            .field("publish_greeks", &self.publish_greeks)
            .field("percent_greeks", &self.percent_greeks)
            .field("index_instrument_id", &self.index_instrument_id)
            .field("beta_weights", &self.beta_weights)
            .field("greeks_filter", &self.greeks_filter)
            .field("vega_time_weight_base", &self.vega_time_weight_base)
            .field("vol_index_instrument_id", &self.vol_index_instrument_id)
            .field("vol_beta_weights", &self.vol_beta_weights)
            .finish()
    }
}

impl PortfolioGreeksParams {
    /// Calculate portfolio greeks using the builder parameters.
    ///
    /// # Errors
    ///
    /// Returns an error if the portfolio greeks calculation fails.
    pub fn calculate(&self, calculator: &GreeksCalculator) -> anyhow::Result<PortfolioGreeks> {
        let greeks_filter = self
            .greeks_filter
            .as_ref()
            .map(|f| f.clone().to_greeks_filter());

        calculator.portfolio_greeks(
            self.underlyings.as_deref(),
            self.venue,
            self.instrument_id,
            self.strategy_id,
            self.side,
            Some(self.flat_interest_rate),
            self.flat_dividend_yield,
            Some(self.spot_shock),
            Some(self.vol_shock),
            Some(self.time_to_expiry_shock),
            Some(self.use_cached_greeks),
            Some(self.update_vol),
            Some(self.cache_greeks),
            Some(self.publish_greeks),
            Some(self.percent_greeks),
            self.index_instrument_id,
            self.beta_weights.as_ref(),
            greeks_filter.as_ref(),
            self.vega_time_weight_base,
            self.vol_index_instrument_id,
            self.vol_beta_weights.as_ref(),
        )
    }
}

/// Calculates instrument and portfolio greeks (sensitivities of price moves with respect to market data moves).
///
/// Useful for risk management of options and futures portfolios.
///
/// Currently implemented greeks are:
/// - Delta (first derivative of price with respect to spot move).
/// - Gamma (second derivative of price with respect to spot move).
/// - Vega (first derivative of price with respect to implied volatility of an option).
/// - Theta (first derivative of price with respect to time to expiry).
/// - Rho (first derivative of price with respect to the interest rate).
///
/// Vega is expressed in terms of absolute percent changes ((dV / dVol) / 100).
/// Rho is expressed per percentage point of interest rate ((dV / dRate) / 100).
/// Theta is expressed in terms of daily changes ((dV / d(T-t)) / 365, where T is the expiry of an option and t is the current time).
///
/// Uses generalized European Black-Scholes for all exercise styles. For American options,
/// the model approximates the value without accounting for early exercise.
#[allow(dead_code)]
#[derive(Debug)]
pub struct GreeksCalculator {
    cache: Rc<RefCell<Cache>>,
    clock: Rc<RefCell<dyn Clock>>,
    cached_futures_spreads: RefCell<AHashMap<InstrumentId, FuturesSpreadPrice>>,
    cross_venue_underlyings: RefCell<AHashMap<Ustr, InstrumentId>>,
}

impl GreeksCalculator {
    /// Creates a new [`GreeksCalculator`] instance.
    pub fn new(cache: Rc<RefCell<Cache>>, clock: Rc<RefCell<dyn Clock>>) -> Self {
        Self {
            cache,
            clock,
            cached_futures_spreads: RefCell::new(AHashMap::new()),
            cross_venue_underlyings: RefCell::new(AHashMap::new()),
        }
    }

    /// Creates a new [`GreeksCalculator`] from a registered native actor.
    ///
    /// # Panics
    ///
    /// Panics if the actor has not been registered with a trader.
    pub fn from_actor(actor: &impl DataActorNative) -> Self {
        Self::new(actor.cache_rc(), actor.clock_rc())
    }

    /// Calculates option or underlying greeks for a given instrument and a quantity of 1.
    ///
    /// Additional features:
    /// - Apply shocks to the spot value of the instrument's underlying, implied volatility, or time to expiry.
    /// - Compute percent greeks.
    /// - Compute beta-weighted delta, gamma, and vega with respect to an index.
    ///
    /// Checks expiration and the option's pricing convention before using cached Greeks.
    /// The option's `underlying_instrument_id`, when set, overrides symbol-based resolution.
    ///
    /// Fresh valuations use the exact time from `ts_event`, or the clock if unset, to expiry
    /// on a 365-day basis. Vega time weighting uses `expiry_in_days`.
    ///
    /// Discounting uses the strike-currency curve.
    /// Rho holds carry fixed unless a dividend yield or dividend curve defines carry as
    /// `r - q`. Equal interest and dividend rates still use that rate sensitivity.
    /// Shocked cached valuations retain their cached inputs and select carry rate sensitivity
    /// from the current call's dividend yield or available dividend curve.
    ///
    /// Requested caching and publication use the unshocked option valuation after validation succeeds.
    /// Cached valuations bypass caching and publication, including when shocks are applied.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Instrument or underlying definitions are missing or ambiguous.
    /// - Required market prices are unavailable.
    /// - A price, strike, or multiplier exceeds the supported float precision.
    /// - An option has expired or an option spread is requested.
    /// - An option uses an unsupported currency or inverse pricing convention.
    /// - Valuation inputs or results are invalid, or implied volatility cannot be solved.
    #[expect(clippy::too_many_arguments)]
    pub fn instrument_greeks(
        &self,
        instrument_id: InstrumentId,
        flat_interest_rate: Option<f64>,
        flat_dividend_yield: Option<f64>,
        spot_shock: Option<f64>,
        vol_shock: Option<f64>,
        time_to_expiry_shock: Option<f64>,
        use_cached_greeks: Option<bool>,
        update_vol: Option<bool>,
        cache_greeks: Option<bool>,
        publish_greeks: Option<bool>,
        ts_event: Option<UnixNanos>,
        position: Option<Position>,
        percent_greeks: Option<bool>,
        index_instrument_id: Option<InstrumentId>,
        beta_weights: Option<&HashMap<InstrumentId, f64>>,
        vega_time_weight_base: Option<i32>,
        vol_index_instrument_id: Option<InstrumentId>,
        vol_beta_weights: Option<&HashMap<InstrumentId, f64>>,
    ) -> anyhow::Result<GreeksData> {
        // Set default values
        let flat_interest_rate = flat_interest_rate.unwrap_or(DEFAULT_INTEREST_RATE);
        let spot_shock = spot_shock.unwrap_or(0.0);
        let vol_shock = vol_shock.unwrap_or(0.0);
        let time_to_expiry_shock = time_to_expiry_shock.unwrap_or(0.0);
        let use_cached_greeks = use_cached_greeks.unwrap_or(false);
        let update_vol = update_vol.unwrap_or(false);
        let cache_greeks = cache_greeks.unwrap_or(false);
        let publish_greeks = publish_greeks.unwrap_or(false);
        let ts_event = ts_event.unwrap_or_default();
        let percent_greeks = percent_greeks.unwrap_or(false);

        let instrument = {
            let cache = self.cache.borrow();
            cache.try_instrument(&instrument_id)?.clone()
        };

        if instrument.instrument_class() == InstrumentClass::OptionSpread {
            return Err(OptionValuationError::UnsupportedSpread(instrument_id).into());
        }

        if instrument.instrument_class() != InstrumentClass::Option {
            return self.calculate_non_option_greeks(
                &instrument,
                instrument_id,
                spot_shock,
                ts_event,
                position,
                percent_greeks,
                index_instrument_id,
                beta_weights,
            );
        }

        let (valuation_time, expiration) = self.check_option_valuation(
            &instrument,
            ts_event,
            spot_shock,
            vol_shock,
            time_to_expiry_shock,
        )?;
        let currency = option_valuation_currency(&instrument)?;

        let has_shocks = spot_shock != 0.0 || vol_shock != 0.0 || time_to_expiry_shock != 0.0;

        // Unshocked cached greeks don't use the underlying, so skip resolving it
        if use_cached_greeks
            && !has_shocks
            && let Some(mut cached_greeks) = self.cache.borrow().greeks(&instrument_id)
        {
            check_option_greeks_data(&cached_greeks)?;
            if let Some(pos) = position {
                cached_greeks.pnl = cached_greeks.price - pos.avg_px_open.as_f64();
                if !cached_greeks.pnl.is_finite() {
                    return Err(OptionValuationError::InvalidResult.into());
                }
            }

            return Ok(cached_greeks);
        }

        let underlying_instrument_id =
            self.resolve_underlying_instrument_id(&instrument, instrument_id)?;
        let (greeks_data, db_dr, is_fresh) = self.calculate_option_greeks(
            &instrument,
            underlying_instrument_id,
            currency,
            flat_interest_rate,
            flat_dividend_yield,
            use_cached_greeks,
            update_vol,
            valuation_time,
            expiration,
            percent_greeks,
            index_instrument_id,
            beta_weights,
            vega_time_weight_base,
            vol_index_instrument_id,
            vol_beta_weights,
        )?;

        let shocked_greeks = if has_shocks {
            let shocked = self.apply_option_greeks_shocks(
                &greeks_data,
                expiration,
                underlying_instrument_id,
                db_dr,
                spot_shock,
                vol_shock,
                time_to_expiry_shock,
                percent_greeks,
                index_instrument_id,
                beta_weights,
                vega_time_weight_base,
                vol_index_instrument_id,
                vol_beta_weights,
            )?;
            check_option_greeks_data(&shocked)?;
            Some(shocked)
        } else {
            None
        };

        let final_greeks = shocked_greeks.as_ref().unwrap_or(&greeks_data);
        let pnl = position.map_or(final_greeks.pnl, |pos| {
            final_greeks.price - pos.avg_px_open.as_f64()
        });

        if !pnl.is_finite() {
            return Err(OptionValuationError::InvalidResult.into());
        }

        if is_fresh {
            self.store_option_greeks(
                &greeks_data,
                underlying_instrument_id.symbol.as_str(),
                cache_greeks,
                publish_greeks,
            );
        }

        let mut greeks_data = shocked_greeks.unwrap_or(greeks_data);
        greeks_data.pnl = pnl;

        Ok(greeks_data)
    }

    fn check_option_valuation(
        &self,
        instrument: &InstrumentAny,
        ts_event: UnixNanos,
        spot_shock: f64,
        vol_shock: f64,
        time_to_expiry_shock: f64,
    ) -> Result<(UnixNanos, UnixNanos), OptionValuationError> {
        let valuation_time = if ts_event == UnixNanos::default() {
            self.clock.borrow().timestamp_ns()
        } else {
            ts_event
        };

        let expiration = option_expiration(instrument, valuation_time)?;

        for (name, value) in [
            ("spot shock", spot_shock),
            ("volatility shock", vol_shock),
            ("time to expiry shock", time_to_expiry_shock),
        ] {
            if !value.is_finite() {
                return Err(OptionValuationError::InvalidInput(name));
            }
        }

        Ok((valuation_time, expiration))
    }

    fn store_option_greeks(&self, data: &GreeksData, underlying: &str, cache: bool, publish: bool) {
        if cache && let Err(e) = self.cache.borrow_mut().add_greeks(data.clone()) {
            log::error!("Failed to add GreeksData to cache: {e}");
        }

        if publish {
            let topic = greeks_topic(underlying, &data.instrument_id.to_string()).into();
            msgbus::publish_greeks(topic, data);
        }
    }

    fn resolve_underlying_instrument_id(
        &self,
        instrument: &InstrumentAny,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentId> {
        if let Some(underlying_id) = explicit_underlying_id(instrument) {
            return Ok(underlying_id);
        }

        let Some(underlying) = instrument.underlying() else {
            anyhow::bail!("Instrument {instrument_id} has no underlying identifier");
        };

        let same_venue_id = InstrumentId::from(format!("{underlying}.{}", instrument_id.venue));
        let cache = self.cache.borrow();
        let mut cross_venue_underlyings = self.cross_venue_underlyings.borrow_mut();

        // Drop a purged match before any early return so a re-added instrument is rechecked
        let remembered_id = cross_venue_underlyings
            .get(&underlying)
            .copied()
            .filter(|id| cache.instrument(id).is_some());

        if remembered_id.is_none() {
            cross_venue_underlyings.remove(&underlying);
        }

        // A futures spread cached for the option's venue stands in for an uncached underlying
        if cache.instrument(&same_venue_id).is_some()
            || self
                .cached_futures_spreads
                .borrow()
                .contains_key(&same_venue_id)
        {
            return Ok(same_venue_id);
        }

        if let Some(underlying_id) = remembered_id {
            return Ok(underlying_id);
        }

        // Remember a unique cross-venue match to avoid rescanning the cache on later calls
        let mut matches: Vec<InstrumentId> = cache
            .instrument_ids(None)
            .into_iter()
            .filter(|id| id.symbol.inner() == underlying)
            .copied()
            .collect();

        match matches.len() {
            0 => Ok(same_venue_id),
            1 => {
                cross_venue_underlyings.insert(underlying, matches[0]);
                Ok(matches[0])
            }
            _ => {
                matches.sort();
                let names = matches
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ");
                anyhow::bail!("Ambiguous underlying for option {instrument_id}: {names}")
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn calculate_non_option_greeks(
        &self,
        instrument: &InstrumentAny,
        instrument_id: InstrumentId,
        spot_shock: f64,
        ts_event: UnixNanos,
        position: Option<Position>,
        percent_greeks: bool,
        index_instrument_id: Option<InstrumentId>,
        beta_weights: Option<&HashMap<InstrumentId, f64>>,
    ) -> anyhow::Result<GreeksData> {
        let multiplier = instrument.multiplier();
        check_float_precision(multiplier.precision)
            .map_err(|e| anyhow::anyhow!("Cannot convert multiplier for {instrument_id}: {e}"))?;
        let underlying_instrument_id = instrument.id();
        let underlying_price = self
            .get_price(&underlying_instrument_id)?
            .ok_or_else(|| anyhow::anyhow!("No price available for {underlying_instrument_id}"))?;
        let (delta, _, _) = self.modify_greeks(
            1.0,
            0.0,
            underlying_instrument_id,
            underlying_price + spot_shock,
            underlying_price,
            percent_greeks,
            index_instrument_id,
            beta_weights,
            0.0,
            0.0,
            0,
            None,
            0.0,
            None,
            None,
            None,
            None,
        )?;
        let multiplier = multiplier.as_f64();
        let mut greeks_data = GreeksData::from_delta(instrument_id, delta, multiplier, ts_event);
        if let Some(pos) = position {
            greeks_data.pnl = (underlying_price + spot_shock) - pos.avg_px_open.as_f64();
            greeks_data.price = greeks_data.pnl;
        }

        Ok(greeks_data)
    }

    #[expect(clippy::too_many_arguments)]
    fn calculate_option_greeks(
        &self,
        instrument: &InstrumentAny,
        underlying_instrument_id: InstrumentId,
        currency: Currency,
        flat_interest_rate: f64,
        flat_dividend_yield: Option<f64>,
        use_cached_greeks: bool,
        update_vol: bool,
        valuation_time: UnixNanos,
        expiration: UnixNanos,
        percent_greeks: bool,
        index_instrument_id: Option<InstrumentId>,
        beta_weights: Option<&HashMap<InstrumentId, f64>>,
        vega_time_weight_base: Option<i32>,
        vol_index_instrument_id: Option<InstrumentId>,
        vol_beta_weights: Option<&HashMap<InstrumentId, f64>>,
    ) -> anyhow::Result<(GreeksData, f64, bool)> {
        let instrument_id = instrument.id();

        if use_cached_greeks {
            let cache = self.cache.borrow();
            if let Some(cached_greeks) = cache.greeks(&instrument_id) {
                check_option_greeks_data(&cached_greeks)?;
                let db_dr = f64::from(u8::from(
                    flat_dividend_yield.is_some()
                        || cache
                            .yield_curve_for_instrument(&underlying_instrument_id)
                            .is_some(),
                ));
                return Ok((cached_greeks, db_dr, false));
            }
        }

        let expiry_date = Offset::UTC.to_datetime(expiration.to_datetime_utc()).date();
        let expiry_int = i32::from(expiry_date.year()) * 10_000
            + i32::from(expiry_date.month()) * 100
            + i32::from(expiry_date.day());
        let remaining = expiration - valuation_time;
        let expiry_in_days = remaining.as_days().max(1) as i32;
        let expiry_in_years = remaining.as_secs_f64() / SECONDS_PER_YEAR;
        let cache = self.cache.borrow();
        let interest_rate = cache
            .yield_curve_ref(currency.code.as_str())
            .map_or(flat_interest_rate, |curve| curve.get_rate(expiry_in_years));
        let dividend_yield = cache
            .yield_curve_for_instrument(&underlying_instrument_id)
            .map(|curve| curve.get_rate(expiry_in_years))
            .or(flat_dividend_yield);
        drop(cache);

        let (cost_of_carry, db_dr) =
            dividend_yield.map_or((0.0, 0.0), |yield_rate| (interest_rate - yield_rate, 1.0));

        let multiplier = instrument.multiplier();
        check_float_precision(multiplier.precision)
            .map_err(|e| anyhow::anyhow!("Cannot convert multiplier for {instrument_id}: {e}"))?;
        let is_call = instrument.option_kind().unwrap_or(OptionKind::Call) == OptionKind::Call;
        let strike = price_as_f64(
            instrument.strike_price().unwrap_or_default(),
            instrument_id,
            "strike price",
        )?;
        let option_price = self
            .get_price(&instrument_id)?
            .ok_or_else(|| anyhow::anyhow!("No price available for {instrument_id}"))?;
        let underlying_price = self.get_underlying_price(underlying_instrument_id, currency)?;

        if let Some(vol_index_id) = vol_index_instrument_id {
            self.get_price(&vol_index_id)?
                .ok_or_else(|| anyhow::anyhow!("No price available for {vol_index_id}"))?;
        }

        let seed_vol = if update_vol {
            self.cache
                .borrow()
                .greeks(&instrument_id)
                .map(|greeks| greeks.vol)
        } else {
            None
        };

        let greeks = imply_vol_and_greeks_checked(
            underlying_price,
            interest_rate,
            cost_of_carry,
            is_call,
            strike,
            expiry_in_years,
            option_price,
            db_dr,
            seed_vol,
        )?;

        let (delta, gamma, vega) = self.modify_greeks(
            greeks.delta,
            greeks.gamma,
            underlying_instrument_id,
            underlying_price,
            underlying_price,
            percent_greeks,
            index_instrument_id,
            beta_weights,
            greeks.vega,
            greeks.vol,
            expiry_in_days,
            vega_time_weight_base,
            greeks.vol,
            vol_index_instrument_id,
            vol_beta_weights,
            None,
            None,
        )?;

        let multiplier = multiplier.as_f64();

        let greeks_data = GreeksData::new(
            instrument_id,
            is_call,
            strike,
            expiry_int,
            expiry_in_days,
            expiry_in_years,
            multiplier,
            1.0,
            underlying_price,
            interest_rate,
            cost_of_carry,
            greeks.vol,
            0.0,
            greeks.price,
            OptionGreekValues {
                delta,
                gamma,
                vega,
                theta: greeks.theta,
                rho: greeks.rho,
            },
            greeks.itm_prob,
            valuation_time,
            valuation_time,
        );

        check_option_greeks_data(&greeks_data)?;

        Ok((greeks_data, db_dr, true))
    }

    #[expect(clippy::too_many_arguments)]
    fn apply_option_greeks_shocks(
        &self,
        greeks_data: &GreeksData,
        expiration: UnixNanos,
        underlying_instrument_id: InstrumentId,
        db_dr: f64,
        spot_shock: f64,
        vol_shock: f64,
        time_to_expiry_shock: f64,
        percent_greeks: bool,
        index_instrument_id: Option<InstrumentId>,
        beta_weights: Option<&HashMap<InstrumentId, f64>>,
        vega_time_weight_base: Option<i32>,
        vol_index_instrument_id: Option<InstrumentId>,
        vol_beta_weights: Option<&HashMap<InstrumentId, f64>>,
    ) -> anyhow::Result<GreeksData> {
        let underlying_price = greeks_data.underlying_price;
        let shocked_underlying_price = underlying_price + spot_shock;
        let shocked_vol = greeks_data.vol + vol_shock;
        let (shocked_time_to_expiry, shocked_expiry_in_days) =
            expiry_after_shock(greeks_data, expiration, time_to_expiry_shock);
        let greeks = black_scholes_greeks_checked(
            shocked_underlying_price,
            greeks_data.interest_rate,
            greeks_data.cost_of_carry,
            shocked_vol,
            greeks_data.is_call,
            greeks_data.strike,
            shocked_time_to_expiry,
            db_dr,
        )?;

        let (delta, gamma, vega) = self.modify_greeks(
            greeks.delta,
            greeks.gamma,
            underlying_instrument_id,
            shocked_underlying_price,
            underlying_price,
            percent_greeks,
            index_instrument_id,
            beta_weights,
            greeks.vega,
            shocked_vol,
            shocked_expiry_in_days,
            vega_time_weight_base,
            greeks_data.vol,
            vol_index_instrument_id,
            vol_beta_weights,
            None,
            None,
        )?;
        Ok(GreeksData::new(
            greeks_data.instrument_id,
            greeks_data.is_call,
            greeks_data.strike,
            greeks_data.expiry,
            shocked_expiry_in_days,
            shocked_time_to_expiry,
            greeks_data.multiplier,
            greeks_data.quantity,
            shocked_underlying_price,
            greeks_data.interest_rate,
            greeks_data.cost_of_carry,
            shocked_vol,
            0.0,
            greeks.price,
            OptionGreekValues {
                delta,
                gamma,
                vega,
                theta: greeks.theta,
                rho: greeks.rho,
            },
            greeks.itm_prob,
            greeks_data.ts_event,
            greeks_data.ts_event,
        ))
    }

    fn get_underlying_price(
        &self,
        underlying_instrument_id: InstrumentId,
        currency: Currency,
    ) -> anyhow::Result<f64> {
        let cache = self.cache.borrow();
        let underlying = cache.instrument(&underlying_instrument_id);
        let price = self.get_price_object(&underlying_instrument_id);

        if let Some(underlying) = underlying {
            check_price_currency(underlying.id(), underlying.quote_currency(), currency)?;

            if let Some(price) = price {
                return price_as_f64(price, underlying_instrument_id, "cached price");
            }
        }

        if let Some((underlying_price, spread_currency)) =
            self.cached_futures_spread_price(underlying_instrument_id)?
        {
            check_price_currency(underlying_instrument_id, spread_currency, currency)?;
            return price_as_f64(
                underlying_price,
                underlying_instrument_id,
                "implied futures price",
            );
        }

        if price.is_some() {
            return Err(OptionValuationError::UnsupportedConvention(
                underlying_instrument_id,
                "underlying price currency is unknown without an instrument definition",
            )
            .into());
        }

        anyhow::bail!("No price available for {underlying_instrument_id}")
    }

    /// Modifies delta, gamma, and vega based on beta weighting and percentage calculations.
    ///
    /// The beta weighting of delta and gamma follows this equation linking the returns of a stock x to the ones of an index I:
    /// (x - x0) / x0 = alpha + beta (I - I0) / I0 + epsilon
    ///
    /// beta can be obtained by linear regression of `stock_return` = alpha + beta `index_return`, it's equal to:
    /// beta = Covariance(`stock_returns`, `index_returns`) / Variance(`index_returns`)
    ///
    /// Considering alpha == 0:
    /// x = x0 + beta x0 / I0 (I-I0)
    /// I = I0 + 1 / beta I0 / x0 (x - x0)
    ///
    /// These two last equations explain the beta weighting below, considering the price of an option is V(x) and delta and gamma
    /// are the first and second derivatives respectively of V.
    ///
    /// Vega beta weighting follows the same change of variable with implied volatility and a volatility index.
    ///
    /// Also percent greeks assume a change of variable to percent returns by writing:
    /// V(x = x0 * (1 + `stock_percent_return` / 100))
    /// or V(I = I0 * (1 + `index_percent_return` / 100))
    ///
    /// # Errors
    ///
    /// Returns an error if a cached index or volatility index price exceeds the supported float
    /// precision, or if `vol_index_instrument_id` is supplied without an explicit or cached price.
    #[expect(clippy::too_many_arguments)]
    pub fn modify_greeks(
        &self,
        delta_input: f64,
        gamma_input: f64,
        underlying_instrument_id: InstrumentId,
        underlying_price: f64,
        unshocked_underlying_price: f64,
        percent_greeks: bool,
        index_instrument_id: Option<InstrumentId>,
        beta_weights: Option<&HashMap<InstrumentId, f64>>,
        vega_input: f64,
        vol: f64,
        expiry_in_days: i32,
        vega_time_weight_base: Option<i32>,
        unshocked_vol: f64,
        vol_index_instrument_id: Option<InstrumentId>,
        vol_beta_weights: Option<&HashMap<InstrumentId, f64>>,
        index_price: Option<f64>,
        vol_index_price: Option<f64>,
    ) -> anyhow::Result<(f64, f64, f64)> {
        let mut delta = delta_input;
        let mut gamma = gamma_input;
        let mut vega = vega_input;

        let mut used_index_price = match (index_price, index_instrument_id) {
            (Some(price), _) => Some(price),
            (None, Some(index_id)) => self.get_price(&index_id)?,
            (None, None) => None,
        };

        let mut used_index_vol = vol_index_price;
        if used_index_vol.is_none()
            && let Some(vol_index_id) = vol_index_instrument_id
        {
            used_index_vol = Some(
                self.get_price(&vol_index_id)?
                    .ok_or_else(|| anyhow::anyhow!("No price available for {vol_index_id}"))?,
            );
        }

        if let Some(ref mut idx_price) = used_index_price {
            let beta = beta_weights
                .and_then(|weights| weights.get(&underlying_instrument_id))
                .copied()
                .unwrap_or(1.0);
            *idx_price = adjust_index_price(
                *idx_price,
                beta,
                underlying_price,
                unshocked_underlying_price,
            );
            let delta_multiplier = beta * underlying_price / *idx_price;
            delta *= delta_multiplier;
            gamma *= delta_multiplier.powi(2);
        }

        if let Some(ref mut idx_vol) = used_index_vol {
            let vega_beta = vol_beta_weights
                .and_then(|weights| weights.get(&underlying_instrument_id))
                .copied()
                .unwrap_or(1.0);
            *idx_vol = adjust_index_vol(*idx_vol, vega_beta, vol, unshocked_vol);
            if *idx_vol != 0.0 {
                vega *= vega_beta * vol / *idx_vol;
            }
        }

        if percent_greeks {
            let price_pct = used_index_price.unwrap_or(underlying_price) / 100.0;
            delta *= price_pct;
            gamma *= price_pct.powi(2);
            vega *= used_index_vol.unwrap_or(vol) / 100.0;
        }

        // Apply time weighting to vega if vega_time_weight_base is provided
        if let Some(time_base) = vega_time_weight_base
            && expiry_in_days > 0
        {
            let time_weight = (time_base as f64 / expiry_in_days as f64).sqrt();
            vega *= time_weight;
        }

        Ok((delta, gamma, vega))
    }

    /// Calculates the portfolio Greeks for a given set of positions.
    ///
    /// Aggregates the Greeks data for all open positions that match the specified criteria.
    ///
    /// Additional features:
    /// - Apply shocks to the spot value of an instrument's underlying, implied volatility, or time to expiry.
    /// - Compute percent greeks.
    /// - Compute beta-weighted delta, gamma, and vega with respect to an index.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Any instrument valuation fails.
    /// - The aggregate is nonfinite.
    #[expect(clippy::too_many_arguments)]
    pub fn portfolio_greeks(
        &self,
        underlyings: Option<&[String]>,
        venue: Option<Venue>,
        instrument_id: Option<InstrumentId>,
        strategy_id: Option<StrategyId>,
        side: Option<PositionSide>,
        flat_interest_rate: Option<f64>,
        flat_dividend_yield: Option<f64>,
        spot_shock: Option<f64>,
        vol_shock: Option<f64>,
        time_to_expiry_shock: Option<f64>,
        use_cached_greeks: Option<bool>,
        update_vol: Option<bool>,
        cache_greeks: Option<bool>,
        publish_greeks: Option<bool>,
        percent_greeks: Option<bool>,
        index_instrument_id: Option<InstrumentId>,
        beta_weights: Option<&HashMap<InstrumentId, f64>>,
        greeks_filter: Option<&GreeksFilter>,
        vega_time_weight_base: Option<i32>,
        vol_index_instrument_id: Option<InstrumentId>,
        vol_beta_weights: Option<&HashMap<InstrumentId, f64>>,
    ) -> anyhow::Result<PortfolioGreeks> {
        let ts_event = self.clock.borrow().timestamp_ns();
        let mut portfolio_greeks =
            PortfolioGreeks::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0, ts_event, ts_event);

        // Set default values
        let flat_interest_rate = flat_interest_rate.unwrap_or(DEFAULT_INTEREST_RATE);
        let spot_shock = spot_shock.unwrap_or(0.0);
        let vol_shock = vol_shock.unwrap_or(0.0);
        let time_to_expiry_shock = time_to_expiry_shock.unwrap_or(0.0);
        let use_cached_greeks = use_cached_greeks.unwrap_or(false);
        let update_vol = update_vol.unwrap_or(false);
        let cache_greeks = cache_greeks.unwrap_or(false);
        let publish_greeks = publish_greeks.unwrap_or(false);
        let percent_greeks = percent_greeks.unwrap_or(false);

        // Release the cache borrow before calculations and callbacks can write to it
        let open_positions: Vec<Position> = {
            let cache = self.cache.borrow();
            cache
                .positions_open(
                    venue.as_ref(),
                    instrument_id.as_ref(),
                    strategy_id.as_ref(),
                    None, // account_id
                    side,
                )
                .iter()
                .map(PositionRef::cloned)
                .collect()
        };

        for position in open_positions {
            let position_instrument_id = position.instrument_id;

            if let Some(underlyings_list) = underlyings {
                let mut skip_position = true;

                for underlying in underlyings_list {
                    if position_instrument_id
                        .symbol
                        .as_str()
                        .starts_with(underlying)
                    {
                        skip_position = false;
                        break;
                    }
                }

                if skip_position {
                    continue;
                }
            }

            let quantity = position.signed_qty.as_f64();
            let instrument_greeks = self.instrument_greeks(
                position_instrument_id,
                Some(flat_interest_rate),
                flat_dividend_yield,
                Some(spot_shock),
                Some(vol_shock),
                Some(time_to_expiry_shock),
                Some(use_cached_greeks),
                Some(update_vol),
                Some(cache_greeks),
                Some(publish_greeks),
                Some(ts_event),
                Some(position),
                Some(percent_greeks),
                index_instrument_id,
                beta_weights,
                vega_time_weight_base,
                vol_index_instrument_id,
                vol_beta_weights,
            )?;
            let position_portfolio_greeks = quantity * &instrument_greeks.to_portfolio_greeks();

            let position_greeks = GreeksData {
                pnl: position_portfolio_greeks.pnl,
                price: position_portfolio_greeks.price,
                greeks: position_portfolio_greeks.greeks,
                ..instrument_greeks
            };

            // Apply greeks filter if provided
            if greeks_filter.is_none_or(|filter| filter(&position_greeks)) {
                portfolio_greeks = portfolio_greeks + position_portfolio_greeks;
                check_greeks_values(
                    portfolio_greeks.pnl,
                    portfolio_greeks.price,
                    portfolio_greeks.greeks,
                )?;
            }
        }

        Ok(portfolio_greeks)
    }

    /// Cache a futures spread derived from a call/put pair against a reference future.
    ///
    /// Both legs must resolve to the same underlying ID. Put-call parity measures the time from
    /// the clock to expiry on a 365-day basis. It uses the shared strike-currency yield curve
    /// rate, with a flat rate of 0.0425 when the curve is absent.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The pair is at or past expiry.
    /// - Instruments or prices are missing or inconsistent.
    /// - The currency convention is unsupported.
    /// - A price exceeds the supported float precision.
    /// - The calculated spread cannot be applied to the reference price.
    pub fn cache_futures_spread(
        &self,
        call_instrument_id: InstrumentId,
        put_instrument_id: InstrumentId,
        futures_instrument_id: InstrumentId,
    ) -> anyhow::Result<Price> {
        let cache = self.cache.borrow();

        let Some(call_instrument) = cache.instrument(&call_instrument_id) else {
            anyhow::bail!(
                "Cannot cache futures spread: missing option instrument {call_instrument_id}"
            );
        };

        let Some(put_instrument) = cache.instrument(&put_instrument_id) else {
            anyhow::bail!(
                "Cannot cache futures spread: missing option instrument {put_instrument_id}"
            );
        };

        let Some(reference_future_instrument) = cache.instrument(&futures_instrument_id) else {
            anyhow::bail!(
                "Cannot cache futures spread: no reference futures instrument for {futures_instrument_id}"
            );
        };

        if call_instrument.instrument_class() != InstrumentClass::Option
            || put_instrument.instrument_class() != InstrumentClass::Option
        {
            anyhow::bail!(
                "Cannot cache futures spread: non-option instruments provided call_instrument_id={call_instrument_id} put_instrument_id={put_instrument_id}"
            );
        }

        if call_instrument.option_kind() != Some(OptionKind::Call)
            || put_instrument.option_kind() != Some(OptionKind::Put)
        {
            anyhow::bail!(
                "Cannot cache futures spread: expected call/put pair call_instrument_id={call_instrument_id} put_instrument_id={put_instrument_id}"
            );
        }

        let underlying_instrument_id =
            self.resolve_futures_spread_underlying_id(call_instrument, put_instrument)?;
        if call_instrument.strike_price() != put_instrument.strike_price() {
            anyhow::bail!(
                "Cannot cache futures spread: strike prices differ call_instrument_id={call_instrument_id} put_instrument_id={put_instrument_id}"
            );
        }

        if call_instrument.expiration_ns() != put_instrument.expiration_ns() {
            anyhow::bail!(
                "Cannot cache futures spread: expiration dates differ call_instrument_id={call_instrument_id} put_instrument_id={put_instrument_id}"
            );
        }

        let currency = option_valuation_currency(call_instrument)?;
        check_price_currency(
            put_instrument_id,
            option_valuation_currency(put_instrument)?,
            currency,
        )?;
        check_futures_spread_reference(reference_future_instrument, currency)?;

        if let Some(underlying) = cache.instrument(&underlying_instrument_id) {
            if underlying.instrument_class() != InstrumentClass::Future {
                anyhow::bail!(
                    "Cannot cache futures spread: underlying {underlying_instrument_id} is not a futures contract"
                );
            }

            check_price_currency(
                underlying_instrument_id,
                underlying.quote_currency(),
                currency,
            )?;
        }

        let reference_future_price = self.get_price_object(&futures_instrument_id).ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot cache futures spread: no reference futures price for {futures_instrument_id}"
            )
        })?;

        let call_price = self.get_price(&call_instrument_id)?.ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot cache futures spread: missing option price for {call_instrument_id}"
            )
        })?;

        let put_price = self.get_price(&put_instrument_id)?.ok_or_else(|| {
            anyhow::anyhow!(
                "Cannot cache futures spread: missing option price for {put_instrument_id}"
            )
        })?;

        let implied_future_price =
            self.calculate_implied_future_price(call_instrument, currency, call_price, put_price)?;
        let spread = implied_future_price
            - price_as_f64(
                reference_future_price,
                futures_instrument_id,
                "reference futures price",
            )?;
        check_float_precision(reference_future_instrument.price_precision()).map_err(|e| {
            anyhow::anyhow!(
                "Cannot construct futures spread price for {futures_instrument_id}: {e}"
            )
        })?;

        let spread_price = reference_future_instrument.try_make_price(spread)?;

        let implied_price = reference_future_price
            .checked_add(spread_price)
            .ok_or_else(|| {
                anyhow::anyhow!(
                    "Cannot apply futures spread to reference price for {futures_instrument_id}"
                )
            })?;

        self.cached_futures_spreads.borrow_mut().insert(
            underlying_instrument_id,
            FuturesSpreadPrice {
                reference_id: futures_instrument_id,
                spread: spread_price,
                currency,
            },
        );

        Ok(implied_price)
    }

    fn resolve_futures_spread_underlying_id(
        &self,
        call_instrument: &InstrumentAny,
        put_instrument: &InstrumentAny,
    ) -> anyhow::Result<InstrumentId> {
        let call_instrument_id = call_instrument.id();
        let put_instrument_id = put_instrument.id();
        let same_venue_legacy_pair = call_instrument_id.venue == put_instrument_id.venue
            && explicit_underlying_id(call_instrument).is_none()
            && explicit_underlying_id(put_instrument).is_none();

        let (call_underlying_id, put_underlying_id) = if same_venue_legacy_pair {
            let call_underlying_id = spread_underlying_id_on_option_venue(call_instrument)?;
            if call_instrument.underlying() == put_instrument.underlying() {
                return Ok(call_underlying_id);
            }

            (
                call_underlying_id,
                spread_underlying_id_on_option_venue(put_instrument)?,
            )
        } else {
            (
                self.resolve_underlying_instrument_id(call_instrument, call_instrument_id)?,
                self.resolve_underlying_instrument_id(put_instrument, put_instrument_id)?,
            )
        };

        if call_underlying_id != put_underlying_id {
            anyhow::bail!(
                "Cannot cache futures spread: option underlyings differ call_instrument_id={call_instrument_id} put_instrument_id={put_instrument_id}"
            );
        }

        Ok(call_underlying_id)
    }

    fn calculate_implied_future_price(
        &self,
        call_instrument: &InstrumentAny,
        currency: Currency,
        call_price: f64,
        put_price: f64,
    ) -> anyhow::Result<f64> {
        let now = self.clock.borrow().timestamp_ns();
        let expiration = option_expiration(call_instrument, now)?;
        let expiry_in_years = (expiration - now).as_secs_f64() / SECONDS_PER_YEAR;
        let interest_rate = self
            .cache
            .borrow()
            .yield_curve_ref(currency.code.as_str())
            .map_or(DEFAULT_INTEREST_RATE, |curve| {
                curve.get_rate(expiry_in_years)
            });

        let strike = price_as_f64(
            call_instrument.strike_price().unwrap_or_default(),
            call_instrument.id(),
            "strike price",
        )?;

        Ok(strike + (interest_rate * expiry_in_years).exp() * (call_price - put_price))
    }

    /// Resolve a cached futures spread price for an underlying future.
    ///
    /// Returns `None` when the reference definition or price is unavailable, a loaded instrument
    /// is not a futures contract, the reference or underlying currency differs from the cached
    /// spread currency, or the spread cannot be applied.
    #[must_use]
    pub fn get_cached_futures_spread_price(
        &self,
        underlying_instrument_id: InstrumentId,
    ) -> Option<Price> {
        match self.cached_futures_spread_price(underlying_instrument_id) {
            Ok(price) => price.map(|(price, _)| price),
            Err(e) => {
                log::warn!(
                    "Cannot resolve cached futures spread for {underlying_instrument_id}: {e}"
                );
                None
            }
        }
    }

    fn cached_futures_spread_price(
        &self,
        underlying_instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<(Price, Currency)>> {
        let Some(FuturesSpreadPrice {
            reference_id,
            spread,
            currency,
        }) = self
            .cached_futures_spreads
            .borrow()
            .get(&underlying_instrument_id)
            .copied()
        else {
            return Ok(None);
        };

        let cache = self.cache.borrow();
        let underlying = cache.instrument(&underlying_instrument_id);
        if underlying.is_some_and(|inst| inst.instrument_class() != InstrumentClass::Future) {
            return Ok(None);
        }

        let Some(reference_price) = self.get_price_object(&reference_id) else {
            return Ok(None);
        };

        let reference = cache.try_instrument(&reference_id)?;
        check_futures_spread_reference(reference, currency)?;

        if let Some(underlying) = underlying {
            check_price_currency(
                underlying_instrument_id,
                underlying.quote_currency(),
                currency,
            )?;
        }

        reference_price
            .checked_add(spread)
            .map(|price| Some((price, currency)))
            .ok_or_else(|| {
                anyhow::anyhow!("Cannot apply futures spread to reference price for {reference_id}")
            })
    }

    fn get_price_object(&self, instrument_id: &InstrumentId) -> Option<Price> {
        let cache = self.cache.borrow();
        let price = cache
            .price(instrument_id, PriceType::Mid)
            .or_else(|| cache.price(instrument_id, PriceType::Last));

        // For index-class futures, prefer tradable quotes over the published index
        // price since index price is the spot level and may diverge from futures basis.
        // For true index instruments (non-futures), prefer the published index price.
        if let Some(instrument) = cache.instrument(instrument_id)
            && instrument.asset_class() == AssetClass::Index
        {
            if instrument.instrument_class() == InstrumentClass::Future && price.is_some() {
                return price;
            }

            if let Some(index_price) = cache.index_price(instrument_id) {
                return Some(index_price.value);
            }
        }

        price
    }

    fn get_price(&self, instrument_id: &InstrumentId) -> anyhow::Result<Option<f64>> {
        self.get_price_object(instrument_id)
            .map(|price| price_as_f64(price, *instrument_id, "cached price"))
            .transpose()
    }

    /// Subscribes to Greeks data for options whose underlying symbol equals `underlying`.
    ///
    /// Pass `"*"` to receive Greeks for every underlying. Without a `handler`, the subscription
    /// adds received Greeks to the cache.
    pub fn subscribe_greeks<F>(&self, underlying: &str, handler: Option<F>)
    where
        F: Fn(&GreeksData) + 'static,
    {
        let pattern = greeks_topic(underlying, "*").into();

        if let Some(custom_handler) = handler {
            let typed_handler = TypedHandler::from(custom_handler);
            msgbus::subscribe_greeks(pattern, typed_handler, None);
        } else {
            let cache_ref = self.cache.clone();
            let typed_handler = TypedHandler::from(move |greeks: &GreeksData| {
                if let Err(e) = cache_ref.borrow_mut().add_greeks(greeks.clone()) {
                    log::error!("Failed to add GreeksData to cache: {e}");
                }
            });

            msgbus::subscribe_greeks(pattern, typed_handler, None);
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct FuturesSpreadPrice {
    reference_id: InstrumentId,
    spread: Price,
    currency: Currency,
}

fn explicit_underlying_id(instrument: &InstrumentAny) -> Option<InstrumentId> {
    match instrument {
        InstrumentAny::OptionContract(option) => option.underlying_instrument_id,
        InstrumentAny::CryptoOption(option) => option.underlying_instrument_id,
        _ => None,
    }
}

fn spread_underlying_id_on_option_venue(
    instrument: &InstrumentAny,
) -> anyhow::Result<InstrumentId> {
    let Some(underlying) = instrument.underlying() else {
        anyhow::bail!(
            "Cannot cache futures spread: missing underlying for {}",
            instrument.id()
        );
    };

    Ok(InstrumentId::from(format!(
        "{underlying}.{}",
        instrument.venue()
    )))
}

fn option_expiration(
    instrument: &InstrumentAny,
    valuation_time: UnixNanos,
) -> Result<UnixNanos, OptionValuationError> {
    let expiration = instrument
        .expiration_ns()
        .ok_or(OptionValuationError::InvalidInput("expiration"))?;

    if valuation_time >= expiration {
        return Err(OptionValuationError::Expired(instrument.id()));
    }

    Ok(expiration)
}

#[expect(
    clippy::float_cmp,
    reason = "the inferred year basis must reproduce the saved horizon exactly"
)]
fn expiry_after_shock(greeks: &GreeksData, expiration: UnixNanos, shock_years: f64) -> (f64, i32) {
    if shock_years == 0.0 {
        return (greeks.expiry_in_years, greeks.expiry_in_days);
    }

    let shocked_years = greeks.expiry_in_years - shock_years;

    let Some(remaining) = expiration
        .duration_since(&greeks.ts_event)
        .filter(|remaining| remaining.as_secs_f64() / SECONDS_PER_YEAR == greeks.expiry_in_years)
    else {
        let days_per_year =
            if greeks.expiry_in_years == f64::from(greeks.expiry_in_days) / LEGACY_DAYS_PER_YEAR {
                LEGACY_DAYS_PER_YEAR
            } else {
                DAYS_PER_YEAR
            };

        return (shocked_years, (shocked_years * days_per_year) as i32);
    };

    if let Some(shock_nanos) = exact_shock_nanos(shock_years) {
        let remaining_nanos = i128::from(remaining.as_u64()) - shock_nanos;
        let days = (remaining_nanos / i128::from(NANOSECONDS_IN_DAY)).clamp(0, i128::from(i32::MAX))
            as i32;
        return (remaining_nanos as f64 / NANOSECONDS_PER_YEAR, days);
    }

    // Use the timestamp boundary to correct rounding in the shocked year fraction
    let nearest_day = (shocked_years * DAYS_PER_YEAR).round().max(0.0) as i32;
    let boundary_nanos =
        i128::from(remaining.as_u64()) - i128::from(nearest_day) * i128::from(NANOSECONDS_IN_DAY);
    let offset_nanos = shock_remaining_nanos(shock_years, boundary_nanos);
    if nearest_day == 0 {
        return (offset_nanos / NANOSECONDS_PER_YEAR, 0);
    }

    let shocked_days = nearest_day - i32::from(offset_nanos < 0.0);
    (shocked_years, shocked_days)
}

#[expect(
    clippy::float_cmp,
    reason = "shocks expressed in exact time units must round-trip through years exactly"
)]
fn exact_shock_nanos(shock_years: f64) -> Option<i128> {
    // Multiples of 1/512 second are both exact binary fractions and whole nanoseconds
    const FRACTIONS_PER_SECOND: u64 = 1 << NANOSECONDS_IN_SECOND.trailing_zeros();
    const FRACTIONS_PER_YEAR: f64 = SECONDS_PER_YEAR * FRACTIONS_PER_SECOND as f64;
    const NANOSECONDS_PER_FRACTION: i128 = (NANOSECONDS_IN_SECOND / FRACTIONS_PER_SECOND) as i128;

    let fractions = (shock_years * FRACTIONS_PER_YEAR).round() as i64;
    (shock_years == fractions as f64 / FRACTIONS_PER_YEAR)
        .then(|| i128::from(fractions) * NANOSECONDS_PER_FRACTION)
}

fn shock_remaining_nanos(shock_years: f64, boundary_nanos: i128) -> f64 {
    let nanos_per_second = i128::from(NANOSECONDS_IN_SECOND);
    let boundary_seconds = boundary_nanos.div_euclid(nanos_per_second) as f64;
    let boundary_offset_nanos = boundary_nanos.rem_euclid(nanos_per_second) as f64;
    let shock_offset_nanos =
        shock_years.mul_add(SECONDS_PER_YEAR, -boundary_seconds) * NANOSECONDS_IN_SECOND as f64;

    // Resolve the boundary at the clock's nanosecond resolution
    (boundary_offset_nanos - shock_offset_nanos).round()
}

fn option_valuation_currency(instrument: &InstrumentAny) -> Result<Currency, OptionValuationError> {
    let currency = instrument
        .strike_currency()
        .ok_or(OptionValuationError::InvalidInput("strike currency"))?;

    let reason = if instrument.quote_currency() != currency {
        "premium and strike currencies differ"
    } else if instrument.settlement_currency() != currency {
        "settlement and strike currencies differ"
    } else if instrument.is_inverse() {
        "inverse option pricing"
    } else {
        return Ok(currency);
    };

    Err(OptionValuationError::UnsupportedConvention(
        instrument.id(),
        reason,
    ))
}

fn check_futures_spread_reference(
    reference: &InstrumentAny,
    currency: Currency,
) -> Result<(), OptionValuationError> {
    let reference_id = reference.id();
    if reference.instrument_class() != InstrumentClass::Future {
        return Err(OptionValuationError::UnsupportedConvention(
            reference_id,
            "reference instrument is not a futures contract",
        ));
    }

    check_price_currency(reference_id, reference.quote_currency(), currency)
}

fn check_price_currency(
    instrument_id: InstrumentId,
    price_currency: Currency,
    strike_currency: Currency,
) -> Result<(), OptionValuationError> {
    if price_currency != strike_currency {
        return Err(OptionValuationError::UnsupportedConvention(
            instrument_id,
            "price currency differs from option strike currency",
        ));
    }

    Ok(())
}

fn price_as_f64(price: Price, instrument_id: InstrumentId, field: &str) -> anyhow::Result<f64> {
    check_float_precision(price.precision)
        .map_err(|e| anyhow::anyhow!("Cannot convert {field} for {instrument_id}: {e}"))?;
    Ok(price.as_f64())
}

fn adjust_index_price(
    mut index_price: f64,
    beta: f64,
    underlying_price: f64,
    unshocked_price: f64,
) -> f64 {
    #[expect(clippy::float_cmp, reason = "exact-equality baseline check")]
    if underlying_price != unshocked_price {
        index_price +=
            1.0 / beta * (index_price / unshocked_price) * (underlying_price - unshocked_price);
    }

    index_price
}

fn adjust_index_vol(mut index_vol: f64, beta: f64, vol: f64, unshocked_vol: f64) -> f64 {
    let baseline = if unshocked_vol == 0.0 {
        vol
    } else {
        unshocked_vol
    };

    index_vol *= 0.01;

    #[expect(clippy::float_cmp, reason = "exact-equality baseline check")]
    if vol != baseline && baseline != 0.0 {
        index_vol += 1.0 / beta * (index_vol / baseline) * (vol - baseline);
    }

    index_vol
}

// Keyed by underlying symbol and full instrument ID so venues and symbol prefixes never collide
fn greeks_topic(underlying: &str, instrument_id: &str) -> String {
    format!("data.GreeksData.underlying={underlying}.instrument_id={instrument_id}")
}

fn check_option_greeks_data(data: &GreeksData) -> Result<(), OptionValuationError> {
    check_option_inputs(
        data.underlying_price,
        data.interest_rate,
        data.cost_of_carry,
        data.vol,
        data.strike,
        data.expiry_in_years,
    )?;
    check_greeks_values(data.pnl, data.price, data.greeks)?;
    if !(0.0..=1.0).contains(&data.itm_prob)
        || data.price < 0.0
        || !data.multiplier.is_finite()
        || !data.quantity.is_finite()
    {
        return Err(OptionValuationError::InvalidResult);
    }

    Ok(())
}

fn check_greeks_values(
    pnl: f64,
    price: f64,
    greeks: OptionGreekValues,
) -> Result<(), OptionValuationError> {
    if [
        pnl,
        price,
        greeks.delta,
        greeks.gamma,
        greeks.vega,
        greeks.theta,
        greeks.rho,
    ]
    .iter()
    .any(|value| !value.is_finite())
    {
        return Err(OptionValuationError::InvalidResult);
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, collections::HashMap, rc::Rc};

    use jiff::{Timestamp, civil::Date, tz::Offset};
    use nautilus_core::DurationNanos;
    #[cfg(feature = "defi")]
    use nautilus_model::{data::TradeTick, enums::AggressorSide};
    use nautilus_model::{
        data::{IndexPriceUpdate, QuoteTick, YieldCurve},
        enums::{AssetClass, OmsType, OptionKind, OrderSide, PositionSide},
        events::order::spec::OrderFilledSpec,
        identifiers::{
            ClientOrderId, InstrumentId, PositionId, StrategyId, Symbol, TradeId, Venue,
        },
        instruments::{
            Equity, FuturesContract, OptionContract,
            any::InstrumentAny,
            stubs::{crypto_option_btc_deribit, crypto_option_spread_btc_deribit, option_spread},
        },
        types::{Currency, Price, Quantity},
    };
    use rstest::rstest;
    use rust_decimal::Decimal;
    use ustr::Ustr;

    use super::*;
    use crate::{cache::Cache, clock::VirtualClock};

    fn utc_timestamp(year: i16, month: i8, day: i8, hour: i8, minute: i8, second: i8) -> Timestamp {
        Offset::UTC
            .to_timestamp(
                Date::new(year, month, day)
                    .unwrap()
                    .at(hour, minute, second, 0),
            )
            .unwrap()
    }

    fn create_test_calculator() -> GreeksCalculator {
        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        GreeksCalculator::new(cache, clock)
    }

    #[rstest]
    fn test_greeks_calculator_debug() {
        let calculator = create_test_calculator();

        let debug_str = format!("{calculator:?}");

        assert!(debug_str.starts_with("GreeksCalculator {"), "{debug_str}");
        assert!(debug_str.contains("cache:"), "{debug_str}");
        assert!(debug_str.contains("clock:"), "{debug_str}");
        assert!(
            debug_str.contains("cached_futures_spreads: RefCell { value: {} }"),
            "{debug_str}"
        );
        assert!(
            debug_str.contains("cross_venue_underlyings: RefCell { value: {} }"),
            "{debug_str}"
        );
    }

    #[rstest]
    fn test_instrument_greeks_params_builder_default() {
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");

        let params = InstrumentGreeksParams::builder()
            .instrument_id(instrument_id)
            .build();

        assert_eq!(params.instrument_id, instrument_id);
        assert_eq!(params.flat_interest_rate, 0.0425);
        assert_eq!(params.flat_dividend_yield, None);
        assert_eq!(params.spot_shock, 0.0);
        assert_eq!(params.vol_shock, 0.0);
        assert_eq!(params.time_to_expiry_shock, 0.0);
        assert!(!params.use_cached_greeks);
        assert!(!params.cache_greeks);
        assert!(!params.publish_greeks);
        assert_eq!(params.ts_event, None);
        assert_eq!(params.position, None);
        assert!(!params.percent_greeks);
        assert_eq!(params.index_instrument_id, None);
        assert_eq!(params.beta_weights, None);
        assert_eq!(params.vol_index_instrument_id, None);
        assert_eq!(params.vol_beta_weights, None);
    }

    #[rstest]
    fn test_instrument_greeks_params_builder_custom_values() {
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");
        let index_id = InstrumentId::from("SPY.NASDAQ");
        let vol_index_id = InstrumentId::from("VIX.XCBF");
        let mut beta_weights = HashMap::new();
        beta_weights.insert(instrument_id, 1.2);
        let mut vol_beta_weights = HashMap::new();
        vol_beta_weights.insert(instrument_id, 0.8);

        let params = InstrumentGreeksParams::builder()
            .instrument_id(instrument_id)
            .flat_interest_rate(0.05)
            .flat_dividend_yield(0.02)
            .spot_shock(0.01)
            .vol_shock(0.05)
            .time_to_expiry_shock(0.1)
            .use_cached_greeks(true)
            .cache_greeks(true)
            .publish_greeks(true)
            .percent_greeks(true)
            .index_instrument_id(index_id)
            .beta_weights(beta_weights.clone())
            .vol_index_instrument_id(vol_index_id)
            .vol_beta_weights(vol_beta_weights.clone())
            .build();

        assert_eq!(params.instrument_id, instrument_id);
        assert_eq!(params.flat_interest_rate, 0.05);
        assert_eq!(params.flat_dividend_yield, Some(0.02));
        assert_eq!(params.spot_shock, 0.01);
        assert_eq!(params.vol_shock, 0.05);
        assert_eq!(params.time_to_expiry_shock, 0.1);
        assert!(params.use_cached_greeks);
        assert!(params.cache_greeks);
        assert!(params.publish_greeks);
        assert!(params.percent_greeks);
        assert_eq!(params.index_instrument_id, Some(index_id));
        assert_eq!(params.beta_weights, Some(beta_weights));
        assert_eq!(params.vol_index_instrument_id, Some(vol_index_id));
        assert_eq!(params.vol_beta_weights, Some(vol_beta_weights));
    }

    #[rstest]
    fn test_instrument_greeks_params_debug() {
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");

        let params = InstrumentGreeksParams::builder()
            .instrument_id(instrument_id)
            .build();

        let debug_str = format!("{params:?}");
        assert!(debug_str.contains("InstrumentGreeksParams"));
        assert!(debug_str.contains("AAPL.NASDAQ"));
    }

    #[rstest]
    fn test_portfolio_greeks_params_builder_default() {
        let params = PortfolioGreeksParams::builder().build();

        assert_eq!(params.underlyings, None);
        assert_eq!(params.venue, None);
        assert_eq!(params.instrument_id, None);
        assert_eq!(params.strategy_id, None);
        assert_eq!(params.side, None);
        assert_eq!(params.flat_interest_rate, 0.0425);
        assert_eq!(params.flat_dividend_yield, None);
        assert_eq!(params.spot_shock, 0.0);
        assert_eq!(params.vol_shock, 0.0);
        assert_eq!(params.time_to_expiry_shock, 0.0);
        assert!(!params.use_cached_greeks);
        assert!(!params.cache_greeks);
        assert!(!params.publish_greeks);
        assert!(!params.percent_greeks);
        assert_eq!(params.index_instrument_id, None);
        assert_eq!(params.beta_weights, None);
        assert_eq!(params.vol_index_instrument_id, None);
        assert_eq!(params.vol_beta_weights, None);
    }

    #[rstest]
    fn test_portfolio_greeks_params_builder_custom_values() {
        let venue = Venue::from("NASDAQ");
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");
        let strategy_id = StrategyId::from("test-strategy");
        let index_id = InstrumentId::from("SPY.NASDAQ");
        let vol_index_id = InstrumentId::from("VIX.XCBF");
        let underlyings = vec!["AAPL".to_string(), "MSFT".to_string()];
        let mut beta_weights = HashMap::new();
        beta_weights.insert(instrument_id, 1.2);
        let mut vol_beta_weights = HashMap::new();
        vol_beta_weights.insert(instrument_id, 0.8);

        let params = PortfolioGreeksParams::builder()
            .underlyings(underlyings.clone())
            .venue(venue)
            .instrument_id(instrument_id)
            .strategy_id(strategy_id)
            .side(PositionSide::Long)
            .flat_interest_rate(0.05)
            .flat_dividend_yield(0.02)
            .spot_shock(0.01)
            .vol_shock(0.05)
            .time_to_expiry_shock(0.1)
            .use_cached_greeks(true)
            .cache_greeks(true)
            .publish_greeks(true)
            .percent_greeks(true)
            .index_instrument_id(index_id)
            .beta_weights(beta_weights.clone())
            .vol_index_instrument_id(vol_index_id)
            .vol_beta_weights(vol_beta_weights.clone())
            .build();

        assert_eq!(params.underlyings, Some(underlyings));
        assert_eq!(params.venue, Some(venue));
        assert_eq!(params.instrument_id, Some(instrument_id));
        assert_eq!(params.strategy_id, Some(strategy_id));
        assert_eq!(params.side, Some(PositionSide::Long));
        assert_eq!(params.flat_interest_rate, 0.05);
        assert_eq!(params.flat_dividend_yield, Some(0.02));
        assert_eq!(params.spot_shock, 0.01);
        assert_eq!(params.vol_shock, 0.05);
        assert_eq!(params.time_to_expiry_shock, 0.1);
        assert!(params.use_cached_greeks);
        assert!(params.cache_greeks);
        assert!(params.publish_greeks);
        assert!(params.percent_greeks);
        assert_eq!(params.index_instrument_id, Some(index_id));
        assert_eq!(params.beta_weights, Some(beta_weights));
        assert_eq!(params.vol_index_instrument_id, Some(vol_index_id));
        assert_eq!(params.vol_beta_weights, Some(vol_beta_weights));
    }

    #[rstest]
    fn test_portfolio_greeks_params_debug() {
        let venue = Venue::from("NASDAQ");

        let params = PortfolioGreeksParams::builder().venue(venue).build();

        let debug_str = format!("{params:?}");
        assert!(debug_str.contains("PortfolioGreeksParams"));
        assert!(debug_str.contains("NASDAQ"));
    }

    #[rstest]
    fn test_portfolio_greeks_params_builder_fluent_api() {
        let instrument_id = InstrumentId::from("AAPL.NASDAQ");

        let params = PortfolioGreeksParams::builder()
            .instrument_id(instrument_id)
            .flat_interest_rate(0.05)
            .spot_shock(0.01)
            .percent_greeks(true)
            .build();

        assert_eq!(params.instrument_id, Some(instrument_id));
        assert_eq!(params.flat_interest_rate, 0.05);
        assert_eq!(params.spot_shock, 0.01);
        assert!(params.percent_greeks);
    }

    #[rstest]
    fn test_instrument_greeks_params_builder_fluent_chaining() {
        let instrument_id = InstrumentId::from("TSLA.NASDAQ");

        // Test fluent API chaining
        let params = InstrumentGreeksParams::builder()
            .instrument_id(instrument_id)
            .flat_interest_rate(0.03)
            .spot_shock(0.02)
            .vol_shock(0.1)
            .use_cached_greeks(true)
            .percent_greeks(true)
            .build();

        assert_eq!(params.instrument_id, instrument_id);
        assert_eq!(params.flat_interest_rate, 0.03);
        assert_eq!(params.spot_shock, 0.02);
        assert_eq!(params.vol_shock, 0.1);
        assert!(params.use_cached_greeks);
        assert!(params.percent_greeks);
    }

    #[rstest]
    fn test_portfolio_greeks_params_builder_with_underlyings() {
        let underlyings = vec!["AAPL".to_string(), "MSFT".to_string(), "GOOGL".to_string()];

        let params = PortfolioGreeksParams::builder()
            .underlyings(underlyings.clone())
            .flat_interest_rate(0.04)
            .build();

        assert_eq!(params.underlyings, Some(underlyings));
        assert_eq!(params.flat_interest_rate, 0.04);
    }

    #[rstest]
    fn test_builders_with_empty_beta_weights() {
        let instrument_id = InstrumentId::from("NVDA.NASDAQ");
        let empty_beta_weights = HashMap::new();

        let instrument_params = InstrumentGreeksParams::builder()
            .instrument_id(instrument_id)
            .beta_weights(empty_beta_weights.clone())
            .vol_beta_weights(empty_beta_weights.clone())
            .build();

        let portfolio_params = PortfolioGreeksParams::builder()
            .beta_weights(empty_beta_weights.clone())
            .vol_beta_weights(empty_beta_weights.clone())
            .build();

        assert_eq!(
            instrument_params.beta_weights,
            Some(empty_beta_weights.clone())
        );
        assert_eq!(portfolio_params.beta_weights, Some(empty_beta_weights));
        assert_eq!(instrument_params.vol_beta_weights, Some(HashMap::new()));
        assert_eq!(portfolio_params.vol_beta_weights, Some(HashMap::new()));
    }

    #[rstest]
    fn test_builders_with_all_shocks() {
        let instrument_id = InstrumentId::from("AMD.NASDAQ");

        let instrument_params = InstrumentGreeksParams::builder()
            .instrument_id(instrument_id)
            .spot_shock(0.05)
            .vol_shock(0.1)
            .time_to_expiry_shock(0.01)
            .build();

        let portfolio_params = PortfolioGreeksParams::builder()
            .spot_shock(0.05)
            .vol_shock(0.1)
            .time_to_expiry_shock(0.01)
            .build();

        assert_eq!(instrument_params.spot_shock, 0.05);
        assert_eq!(instrument_params.vol_shock, 0.1);
        assert_eq!(instrument_params.time_to_expiry_shock, 0.01);

        assert_eq!(portfolio_params.spot_shock, 0.05);
        assert_eq!(portfolio_params.vol_shock, 0.1);
        assert_eq!(portfolio_params.time_to_expiry_shock, 0.01);
    }

    #[rstest]
    fn test_builders_with_all_boolean_flags() {
        let instrument_id = InstrumentId::from("META.NASDAQ");

        let instrument_params = InstrumentGreeksParams::builder()
            .instrument_id(instrument_id)
            .use_cached_greeks(true)
            .cache_greeks(true)
            .publish_greeks(true)
            .percent_greeks(true)
            .build();

        let portfolio_params = PortfolioGreeksParams::builder()
            .use_cached_greeks(true)
            .cache_greeks(true)
            .publish_greeks(true)
            .percent_greeks(true)
            .build();

        assert!(instrument_params.use_cached_greeks);
        assert!(instrument_params.cache_greeks);
        assert!(instrument_params.publish_greeks);
        assert!(instrument_params.percent_greeks);

        assert!(portfolio_params.use_cached_greeks);
        assert!(portfolio_params.cache_greeks);
        assert!(portfolio_params.publish_greeks);
        assert!(portfolio_params.percent_greeks);
    }

    #[rstest]
    fn test_greeks_filter_callback_function() {
        // Test function pointer filter
        fn filter_positive_delta(data: &GreeksData) -> bool {
            data.delta > 0.0
        }

        let filter = GreeksFilterCallback::from_fn(filter_positive_delta);

        // Create test data
        let greeks_data = GreeksData::from_delta(
            InstrumentId::from("TEST.NASDAQ"),
            0.5,
            1.0,
            UnixNanos::default(),
        );

        assert!(filter.call(&greeks_data));

        // Test debug formatting
        let debug_str = format!("{filter:?}");
        assert!(debug_str.contains("GreeksFilterCallback::Function"));
    }

    #[rstest]
    fn test_greeks_filter_callback_closure() {
        // Test closure filter that captures a variable
        let min_delta = 0.3;
        let filter =
            GreeksFilterCallback::from_closure(move |data: &GreeksData| data.delta > min_delta);

        // Create test data
        let greeks_data = GreeksData::from_delta(
            InstrumentId::from("TEST.NASDAQ"),
            0.5,
            1.0,
            UnixNanos::default(),
        );

        assert!(filter.call(&greeks_data));

        // Test debug formatting
        let debug_str = format!("{filter:?}");
        assert!(debug_str.contains("GreeksFilterCallback::Closure"));
    }

    #[rstest]
    fn test_greeks_filter_callback_clone() {
        fn filter_fn(data: &GreeksData) -> bool {
            data.delta > 0.0
        }

        let filter1 = GreeksFilterCallback::from_fn(filter_fn);
        let filter2 = filter1.clone();

        let greeks_data = GreeksData::from_delta(
            InstrumentId::from("TEST.NASDAQ"),
            0.5,
            1.0,
            UnixNanos::default(),
        );

        assert!(filter1.call(&greeks_data));
        assert!(filter2.call(&greeks_data));
    }

    #[rstest]
    fn test_portfolio_greeks_params_with_filter() {
        fn filter_high_delta(data: &GreeksData) -> bool {
            data.delta.abs() > 0.1
        }

        let filter = GreeksFilterCallback::from_fn(filter_high_delta);

        let params = PortfolioGreeksParams::builder()
            .greeks_filter(filter)
            .flat_interest_rate(0.05)
            .build();

        assert!(params.greeks_filter.is_some());
        assert_eq!(params.flat_interest_rate, 0.05);

        // Test that the filter can be called
        let greeks_data = GreeksData::from_delta(
            InstrumentId::from("TEST.NASDAQ"),
            0.5,
            1.0,
            UnixNanos::default(),
        );

        let filter_ref = params.greeks_filter.as_ref().unwrap();
        assert!(filter_ref.call(&greeks_data));
    }

    #[rstest]
    fn test_portfolio_greeks_params_with_closure_filter() {
        let min_gamma = 0.01;
        let filter =
            GreeksFilterCallback::from_closure(move |data: &GreeksData| data.gamma > min_gamma);

        let params = PortfolioGreeksParams::builder()
            .greeks_filter(filter)
            .build();

        assert!(params.greeks_filter.is_some());

        // Test debug formatting includes the filter
        let debug_str = format!("{params:?}");
        assert!(debug_str.contains("greeks_filter"));
    }

    #[rstest]
    fn test_greeks_filter_to_greeks_filter_conversion() {
        fn filter_fn(data: &GreeksData) -> bool {
            data.delta > 0.0
        }

        let callback = GreeksFilterCallback::from_fn(filter_fn);
        let greeks_filter = callback.to_greeks_filter();

        let greeks_data = GreeksData::from_delta(
            InstrumentId::from("TEST.NASDAQ"),
            0.5,
            1.0,
            UnixNanos::default(),
        );

        assert!(greeks_filter(&greeks_data));
    }

    fn option_with_expiration(instrument_id: &str, expiration_ns: UnixNanos) -> OptionContract {
        let activation_ns = UnixNanos::from(utc_timestamp(2021, 9, 17, 0, 0, 0));
        OptionContract::builder()
            .instrument_id(InstrumentId::from(instrument_id))
            .raw_symbol(Symbol::from("AAPL211217C00150000"))
            .asset_class(AssetClass::Equity)
            .exchange(Ustr::from("GMNI"))
            .underlying(Ustr::from("AAPL"))
            .option_kind(OptionKind::Call)
            .strike_price(Price::from("149.0"))
            .quote_currency(Currency::from("USD"))
            .settlement_currency(Currency::from("USD"))
            .strike_currency(Currency::from("USD"))
            .activation_ns(activation_ns)
            .expiration_ns(expiration_ns)
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .multiplier(Quantity::from(100))
            .lot_size(Quantity::from(1))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap()
    }

    fn equity_aapl_opra() -> Equity {
        Equity::builder()
            .instrument_id(InstrumentId::from("AAPL.OPRA"))
            .raw_symbol(Symbol::from("AAPL"))
            .isin(Ustr::from("US0378331005"))
            .currency(Currency::from("USD"))
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap()
    }

    #[rstest]
    fn test_resolve_underlying_instrument_id_errors_without_underlying() {
        let instrument = InstrumentAny::Equity(equity_aapl_opra());
        let error = create_test_calculator()
            .resolve_underlying_instrument_id(&instrument, InstrumentId::from("AAPL.OPRA"))
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Instrument AAPL.OPRA has no underlying identifier"
        );
    }

    fn equity_with_id(instrument_id: &str) -> Equity {
        let instrument_id = InstrumentId::from(instrument_id);
        Equity::builder()
            .instrument_id(instrument_id)
            .raw_symbol(instrument_id.symbol)
            .currency(Currency::from("USD"))
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap()
    }

    fn calculator_with_option_and_equities(
        option: OptionContract,
        equity_ids: &[&str],
    ) -> GreeksCalculator {
        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(option))
            .unwrap();

        for equity_id in equity_ids {
            cache
                .borrow_mut()
                .add_instrument(InstrumentAny::Equity(equity_with_id(equity_id)))
                .unwrap();
        }

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        GreeksCalculator::new(cache, clock)
    }

    #[rstest]
    #[case::same_venue_preferred(&["AAPL.XNAS", "AAPL.OPRA", "AAPL.ARCX"], "AAPL.OPRA")]
    #[case::unique_cross_venue_match(&["AAPL.XNAS", "MSFT.XNAS"], "AAPL.XNAS")]
    #[case::no_match_keeps_option_venue(&["MSFT.XNAS"], "AAPL.OPRA")]
    fn test_resolve_underlying_instrument_id(#[case] equity_ids: &[&str], #[case] expected: &str) {
        let option = option_with_expiration("AAPL250417C00150000.OPRA", UnixNanos::default());
        let option_id = option.id();
        let instrument = InstrumentAny::OptionContract(option.clone());
        let calculator = calculator_with_option_and_equities(option, equity_ids);

        let underlying_id = calculator
            .resolve_underlying_instrument_id(&instrument, option_id)
            .unwrap();

        assert_eq!(underlying_id, InstrumentId::from(expected));
    }

    #[rstest]
    fn test_resolve_underlying_instrument_id_errors_when_cross_venue_match_is_ambiguous() {
        let option = option_with_expiration("AAPL250417C00150000.OPRA", UnixNanos::default());
        let option_id = option.id();
        let instrument = InstrumentAny::OptionContract(option.clone());
        let calculator = calculator_with_option_and_equities(option, &["AAPL.XNAS", "AAPL.ARCX"]);

        let error = calculator
            .resolve_underlying_instrument_id(&instrument, option_id)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Ambiguous underlying for option AAPL250417C00150000.OPRA: AAPL.ARCX, AAPL.XNAS"
        );
    }

    #[rstest]
    fn test_resolve_underlying_instrument_id_reuses_cross_venue_match() {
        let option = option_with_expiration("AAPL250417C00150000.OPRA", UnixNanos::default());
        let option_id = option.id();
        let instrument = InstrumentAny::OptionContract(option.clone());
        let calculator = calculator_with_option_and_equities(option, &["AAPL.XNAS"]);
        let first = calculator
            .resolve_underlying_instrument_id(&instrument, option_id)
            .unwrap();

        calculator
            .cache
            .borrow_mut()
            .add_instrument(InstrumentAny::Equity(equity_with_id("AAPL.ARCX")))
            .unwrap();
        let second = calculator
            .resolve_underlying_instrument_id(&instrument, option_id)
            .unwrap();

        assert_eq!(first, InstrumentId::from("AAPL.XNAS"));
        assert_eq!(second, InstrumentId::from("AAPL.XNAS"));
    }

    #[rstest]
    fn test_resolve_underlying_instrument_id_rescans_after_match_is_purged() {
        let option = option_with_expiration("AAPL250417C00150000.OPRA", UnixNanos::default());
        let option_id = option.id();
        let instrument = InstrumentAny::OptionContract(option.clone());
        let calculator = calculator_with_option_and_equities(option, &["AAPL.XNAS"]);
        calculator
            .resolve_underlying_instrument_id(&instrument, option_id)
            .unwrap();

        {
            let mut cache = calculator.cache.borrow_mut();
            cache
                .add_instrument(InstrumentAny::Equity(equity_with_id("AAPL.ARCX")))
                .unwrap();
            cache.purge_instrument(InstrumentId::from("AAPL.XNAS"));
        }

        let underlying_id = calculator
            .resolve_underlying_instrument_id(&instrument, option_id)
            .unwrap();

        assert_eq!(underlying_id, InstrumentId::from("AAPL.ARCX"));
    }

    #[rstest]
    #[case::no_underlying_cached(&[])]
    #[case::same_venue_cached(&["AAPL.OPRA"])]
    fn test_resolve_underlying_instrument_id_forgets_match_once_purged(
        #[case] cached_while_purged: &[&str],
    ) {
        let option = option_with_expiration("AAPL250417C00150000.OPRA", UnixNanos::default());
        let option_id = option.id();
        let instrument = InstrumentAny::OptionContract(option.clone());
        let calculator = calculator_with_option_and_equities(option, &["AAPL.XNAS"]);
        calculator
            .resolve_underlying_instrument_id(&instrument, option_id)
            .unwrap();

        {
            let mut cache = calculator.cache.borrow_mut();
            cache.purge_instrument(InstrumentId::from("AAPL.XNAS"));
            for equity_id in cached_while_purged {
                cache
                    .add_instrument(InstrumentAny::Equity(equity_with_id(equity_id)))
                    .unwrap();
            }
        }

        calculator
            .resolve_underlying_instrument_id(&instrument, option_id)
            .unwrap();

        {
            let mut cache = calculator.cache.borrow_mut();
            for equity_id in cached_while_purged {
                cache.purge_instrument(InstrumentId::from(*equity_id));
            }

            for equity_id in ["AAPL.XNAS", "AAPL.ARCX"] {
                cache
                    .add_instrument(InstrumentAny::Equity(equity_with_id(equity_id)))
                    .unwrap();
            }
        }

        let error = calculator
            .resolve_underlying_instrument_id(&instrument, option_id)
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Ambiguous underlying for option AAPL250417C00150000.OPRA: AAPL.ARCX, AAPL.XNAS"
        );
    }

    #[rstest]
    fn test_instrument_greeks_reads_cached_greeks_when_underlying_is_ambiguous() {
        let option =
            option_with_expiration("AAPL250417C00150000.OPRA", UnixNanos::from(1_000_000_000));
        let option_id = option.id();
        let position = position_from_fill(
            &InstrumentAny::OptionContract(option.clone()),
            "P-GREEKS-1",
            "O-GREEKS-1",
            "T-GREEKS-1",
            OrderSide::Buy,
            1,
            "9.00",
        );
        let calculator = calculator_with_option_and_equities(option, &["AAPL.XNAS", "AAPL.ARCX"]);
        let mut cached_greeks = GreeksData::from_delta(option_id, 0.5, 100.0, UnixNanos::default());
        cached_greeks.price = 10.5;
        cached_greeks.underlying_price = 150.0;
        cached_greeks.strike = 150.0;
        cached_greeks.vol = 0.2;
        cached_greeks.expiry_in_years = 1.0;
        calculator
            .cache
            .borrow_mut()
            .add_greeks(cached_greeks.clone())
            .unwrap();

        let greeks = calculator
            .instrument_greeks(
                option_id,
                None,
                None,
                None,
                None,
                None,
                Some(true),
                None,
                None,
                None,
                None,
                Some(position),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(greeks.instrument_id, option_id);
        assert_eq!(greeks.greeks, cached_greeks.greeks);
        assert_eq!(greeks.pnl, 1.5);
    }

    #[rstest]
    #[case::legacy_unique_match(false, &[])]
    #[case::explicit_ambiguous_symbol(true, &["AAPL.ARCX"])]
    #[case::explicit_over_same_venue(true, &["AAPL.OPRA"])]
    fn test_instrument_greeks_prices_underlying_on_another_venue(
        #[case] explicit: bool,
        #[case] competing_equities: &[&str],
    ) {
        let now = utc_timestamp(2025, 3, 8, 12, 0, 0);
        let expiry = now + jiff::SignedDuration::from_hours(24 * 30);
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);
        let mut option = option_with_expiration("AAPL250417C00150000.OPRA", expiry_ns);
        let option_id = option.id();
        let same_venue_cache = setup_cache_with_option_and_quotes(
            option.clone(),
            InstrumentId::from("AAPL.OPRA"),
            now_ns,
        );
        option.underlying_instrument_id = explicit.then(|| InstrumentId::from("AAPL.XNAS"));
        let cross_venue_cache = Rc::new(RefCell::new(Cache::new(None, None)));
        cross_venue_cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(option))
            .unwrap();
        cross_venue_cache
            .borrow_mut()
            .add_instrument(InstrumentAny::Equity(equity_with_id("AAPL.XNAS")))
            .unwrap();

        for &id in competing_equities {
            cross_venue_cache
                .borrow_mut()
                .add_instrument(InstrumentAny::Equity(equity_with_id(id)))
                .unwrap();
        }

        for (instrument_id, bid, ask) in [
            (option_id, "10.50", "10.60"),
            (InstrumentId::from("AAPL.XNAS"), "150.00", "150.10"),
        ] {
            cross_venue_cache
                .borrow_mut()
                .add_quote(QuoteTick::new(
                    instrument_id,
                    Price::from(bid),
                    Price::from(ask),
                    Quantity::from(100),
                    Quantity::from(100),
                    now_ns,
                    now_ns,
                ))
                .unwrap();
        }

        let greeks_for = |cache: Rc<RefCell<Cache>>| {
            let clock = Rc::new(RefCell::new(VirtualClock::new()));
            GreeksCalculator::new(cache, clock)
                .instrument_greeks(
                    option_id,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    Some(now_ns),
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
        };

        let expected = greeks_for(same_venue_cache);
        let greeks = greeks_for(cross_venue_cache);

        assert_eq!(greeks.underlying_price, expected.underlying_price);
        assert_eq!(greeks.vol, expected.vol);
        assert_eq!(greeks.price, expected.price);
        assert_eq!(greeks.greeks, expected.greeks);
    }

    #[rstest]
    #[case::unknown_currency(
        None,
        "underlying price currency is unknown without an instrument definition"
    )]
    #[case::foreign_currency(
        Some(Currency::EUR()),
        "price currency differs from option strike currency"
    )]
    fn test_instrument_greeks_rejects_unverified_underlying_currency(
        #[case] quote_currency: Option<Currency>,
        #[case] reason: &'static str,
    ) {
        let now = spread_now_ns();
        let underlying_id = InstrumentId::from("AAPL.XNAS");
        let mut option = option_with_expiration("AAPL240315C00149000.OPRA", spread_expiry_ns());
        option.underlying_instrument_id = Some(underlying_id);
        let id = option.id();
        let mut instruments = vec![InstrumentAny::OptionContract(option)];

        if let Some(currency) = quote_currency {
            let mut equity = equity_with_id("AAPL.XNAS");
            equity.currency = currency;
            instruments.push(InstrumentAny::Equity(equity));
        }

        let quotes = vec![
            spread_quote(id, "10.50"),
            spread_quote(underlying_id, "150.00"),
        ];
        let calculator = spread_calculator(instruments, quotes);

        let error = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .build()
            .calculate(&calculator)
            .unwrap_err();

        assert_eq!(
            error.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::UnsupportedConvention(
                underlying_id,
                reason
            ))
        );
    }

    #[rstest]
    fn test_instrument_greeks_uses_crypto_options_explicit_underlying() {
        msgbus::set_message_bus(Rc::new(RefCell::new(msgbus::MessageBus::default())));
        let now = spread_now_ns();
        let expiry = spread_expiry_ns();
        let mut option =
            crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1"));
        let underlying = future_with_expiration("BTCUSD.XCME", "BTC", expiry);
        let first_decoy = future_with_expiration("BTC.XCME", "BTC", expiry);
        let second_decoy = future_with_expiration("BTC.XNAS", "BTC", expiry);
        option.underlying_instrument_id = Some(underlying.id());
        option.settlement_currency = Currency::USD();
        option.expiration_ns = expiry;
        let id = option.id();
        let quotes = vec![
            spread_quote(id, "500.00"),
            spread_quote(underlying.id(), "16000.00"),
        ];
        let calculator = spread_calculator(
            vec![
                option.into_any(),
                underlying.into_any(),
                first_decoy.into_any(),
                second_decoy.into_any(),
            ],
            quotes,
        );
        let received = Rc::new(RefCell::new(Vec::new()));
        let captured = Rc::clone(&received);
        calculator.subscribe_greeks(
            "BTCUSD",
            Some(move |data: &GreeksData| captured.borrow_mut().push(data.instrument_id)),
        );

        let greeks = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .publish_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap();
        msgbus::set_message_bus(Rc::new(RefCell::new(msgbus::MessageBus::default())));

        assert_eq!(greeks.underlying_price, 16000.0);
        assert_eq!(*received.borrow(), vec![id]);
    }

    fn future_with_expiration(
        instrument_id: &str,
        underlying: &str,
        expiration_ns: UnixNanos,
    ) -> FuturesContract {
        FuturesContract::builder()
            .instrument_id(InstrumentId::from(instrument_id))
            .raw_symbol(Symbol::from(underlying))
            .asset_class(AssetClass::Index)
            .exchange(Ustr::from("XCME"))
            .underlying(Ustr::from(underlying))
            .activation_ns(UnixNanos::default())
            .expiration_ns(expiration_ns)
            .currency(Currency::from("USD"))
            .price_precision(2)
            .price_increment(Price::from("0.25"))
            .multiplier(Quantity::from(1))
            .lot_size(Quantity::from(1))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap()
    }

    fn future_option_with_expiration(
        instrument_id: &str,
        raw_symbol: &str,
        underlying: &str,
        option_kind: OptionKind,
        strike: &str,
        expiration_ns: UnixNanos,
    ) -> OptionContract {
        OptionContract::builder()
            .instrument_id(InstrumentId::from(instrument_id))
            .raw_symbol(Symbol::from(raw_symbol))
            .asset_class(AssetClass::Index)
            .exchange(Ustr::from("XCME"))
            .underlying(Ustr::from(underlying))
            .option_kind(option_kind)
            .strike_price(Price::from(strike))
            .quote_currency(Currency::from("USD"))
            .settlement_currency(Currency::from("USD"))
            .strike_currency(Currency::from("USD"))
            .activation_ns(UnixNanos::default())
            .expiration_ns(expiration_ns)
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .multiplier(Quantity::from(1))
            .lot_size(Quantity::from(1))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap()
    }

    fn setup_cache_with_option_and_quotes(
        option: OptionContract,
        underlying_id: InstrumentId,
        now_ns: UnixNanos,
    ) -> Rc<RefCell<Cache>> {
        let option_id = option.id();
        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(option))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::Equity(equity_aapl_opra()))
            .unwrap();

        let option_quote = QuoteTick::new(
            option_id,
            Price::from("10.50"),
            Price::from("10.60"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        let underlying_quote = QuoteTick::new(
            underlying_id,
            Price::from("150.00"),
            Price::from("150.10"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        cache.borrow_mut().add_quote(option_quote).unwrap();
        cache.borrow_mut().add_quote(underlying_quote).unwrap();
        cache
    }

    fn position_from_fill(
        instrument: &InstrumentAny,
        position_id: &str,
        client_order_id: &str,
        trade_id: &str,
        side: OrderSide,
        quantity: u64,
        price: &str,
    ) -> Position {
        let fill = OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .client_order_id(ClientOrderId::from(client_order_id))
            .trade_id(TradeId::from(trade_id))
            .order_side(side)
            .last_qty(Quantity::from(quantity))
            .last_px(Price::from(price))
            .currency(Currency::USD())
            .position_id(PositionId::from(position_id))
            .build();
        Position::new(instrument, fill)
    }

    fn calculate_portfolio_greeks(
        calculator: &GreeksCalculator,
        side: Option<PositionSide>,
    ) -> anyhow::Result<PortfolioGreeks> {
        calculator.portfolio_greeks(
            None, None, None, None, side, None, None, None, None, None, None, None, None, None,
            None, None, None, None, None, None, None,
        )
    }

    fn assert_portfolio_greeks_eq(actual: &PortfolioGreeks, expected: &PortfolioGreeks) {
        assert_eq!(actual.ts_init, expected.ts_init);
        assert_eq!(actual.ts_event, expected.ts_event);
        assert_eq!(actual.pnl, expected.pnl);
        assert_eq!(actual.price, expected.price);
        assert_eq!(actual.delta, expected.delta);
        assert_eq!(actual.gamma, expected.gamma);
        assert_eq!(actual.vega, expected.vega);
        assert_eq!(actual.theta, expected.theta);
        assert_eq!(actual.rho, expected.rho);
    }

    #[rstest]
    #[case::neither(false, false)]
    #[case::cache(true, false)]
    #[case::publish(false, true)]
    #[case::cache_and_publish(true, true)]
    fn test_portfolio_greeks_cache_and_publish(
        #[case] cache_greeks: bool,
        #[case] publish_greeks: bool,
    ) {
        msgbus::set_message_bus(Rc::new(RefCell::new(msgbus::MessageBus::default())));
        let (calculator, position, now_ns) = portfolio_option_calculator();
        let option_id = position.instrument_id;
        let expected = InstrumentGreeksParams::builder()
            .instrument_id(option_id)
            .ts_event(now_ns)
            .build()
            .calculate(&calculator)
            .unwrap();
        let published = Rc::new(RefCell::new(Vec::new()));
        let captured = published.clone();
        calculator.subscribe_greeks("AAPL", None::<fn(&GreeksData)>);
        calculator.subscribe_greeks(
            "AAPL",
            Some(move |data: &GreeksData| {
                captured.borrow_mut().push(data.clone());
            }),
        );

        let result = PortfolioGreeksParams::builder()
            .cache_greeks(cache_greeks)
            .publish_greeks(publish_greeks)
            .build()
            .calculate(&calculator)
            .unwrap();
        let cached = calculator.cache.borrow().greeks(&option_id);
        msgbus::set_message_bus(Rc::new(RefCell::new(msgbus::MessageBus::default())));

        let mut expected_position = expected.clone();
        expected_position.pnl = expected_position.price - position.avg_px_open.as_f64();
        assert_portfolio_greeks_eq(
            &result,
            &(position.signed_qty.as_f64() * &expected_position.to_portfolio_greeks()),
        );
        assert_eq!(cached.is_some(), cache_greeks || publish_greeks);
        assert_eq!(published.borrow().len(), usize::from(publish_greeks));

        for actual in cached.iter().chain(published.borrow().iter()) {
            assert_greeks_eq(actual, &expected);
        }
    }

    #[rstest]
    #[case::underlying("AAPL", 1)]
    #[case::underlying_prefix("AAP", 0)]
    #[case::all_underlyings("*", 1)]
    fn test_subscribe_greeks_matches_underlying_symbol_exactly(
        #[case] underlying: &str,
        #[case] expected_count: usize,
    ) {
        msgbus::set_message_bus(Rc::new(RefCell::new(msgbus::MessageBus::default())));
        let (calculator, option_id, now_ns) = option_calculator();
        let received = Rc::new(RefCell::new(Vec::new()));
        let captured = received.clone();
        calculator.subscribe_greeks(
            underlying,
            Some(move |data: &GreeksData| captured.borrow_mut().push(data.instrument_id)),
        );

        InstrumentGreeksParams::builder()
            .instrument_id(option_id)
            .publish_greeks(true)
            .ts_event(now_ns)
            .build()
            .calculate(&calculator)
            .unwrap();
        msgbus::set_message_bus(Rc::new(RefCell::new(msgbus::MessageBus::default())));

        assert_eq!(*received.borrow(), vec![option_id; expected_count]);
    }

    #[rstest]
    fn test_publish_greeks_topic_includes_underlying_and_instrument_id() {
        msgbus::set_message_bus(Rc::new(RefCell::new(msgbus::MessageBus::default())));
        let (calculator, option_id, now_ns) = option_calculator();
        let received = Rc::new(RefCell::new(Vec::new()));
        let captured = received.clone();
        let topic = "data.GreeksData.underlying=AAPL.instrument_id=AAPL250417C00150000.OPRA";

        let handler = TypedHandler::from(move |data: &GreeksData| {
            captured.borrow_mut().push(data.instrument_id);
        });

        msgbus::subscribe_greeks(topic.into(), handler, None);

        InstrumentGreeksParams::builder()
            .instrument_id(option_id)
            .publish_greeks(true)
            .ts_event(now_ns)
            .build()
            .calculate(&calculator)
            .unwrap();
        msgbus::set_message_bus(Rc::new(RefCell::new(msgbus::MessageBus::default())));

        assert_eq!(*received.borrow(), vec![option_id]);
    }

    #[rstest]
    fn test_portfolio_greeks_filter_reenters_calculator_and_caches() {
        let (calculator, position, now_ns) = portfolio_option_calculator();
        let option_id = position.instrument_id;
        let expected = InstrumentGreeksParams::builder()
            .instrument_id(option_id)
            .ts_event(now_ns)
            .build()
            .calculate(&calculator)
            .unwrap();
        let calculator = Rc::new(calculator);
        let captured = calculator.clone();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let captured_observed = observed.clone();

        let filter = GreeksFilterCallback::from_closure(move |data| {
            InstrumentGreeksParams::builder()
                .instrument_id(data.instrument_id)
                .ts_event(now_ns)
                .cache_greeks(true)
                .build()
                .calculate(&captured)
                .unwrap();
            captured_observed.borrow_mut().push(data.clone());
            true
        });

        let result = PortfolioGreeksParams::builder()
            .greeks_filter(filter)
            .build()
            .calculate(&calculator)
            .unwrap();

        let mut expected_position = expected.clone();
        expected_position.pnl = expected_position.price - position.avg_px_open.as_f64();
        let expected_portfolio =
            position.signed_qty.as_f64() * &expected_position.to_portfolio_greeks();
        assert_portfolio_greeks_eq(&result, &expected_portfolio);
        assert_greeks_eq(
            &calculator.cache.borrow().greeks(&option_id).unwrap(),
            &expected,
        );
        expected_position.pnl = expected_portfolio.pnl;
        expected_position.price = expected_portfolio.price;
        expected_position.greeks = expected_portfolio.greeks;
        let observed = observed.borrow();
        assert_eq!(observed.len(), 1);
        assert_greeks_eq(&observed[0], &expected_position);
    }

    fn portfolio_option_calculator() -> (GreeksCalculator, Position, UnixNanos) {
        let (calculator, option_id, now_ns) = option_calculator();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(calculator.cache, clock);
        let instrument = calculator
            .cache
            .borrow()
            .instrument(&option_id)
            .cloned()
            .unwrap();
        let position = position_from_fill(
            &instrument,
            "P-OPTION",
            "O-OPTION",
            "T-OPTION",
            OrderSide::Buy,
            3,
            "9.00",
        );
        calculator
            .cache
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();

        (calculator, position, now_ns)
    }

    fn assert_greeks_eq(actual: &GreeksData, expected: &GreeksData) {
        assert_eq!(actual.ts_init, expected.ts_init);
        assert_eq!(actual.ts_event, expected.ts_event);
        assert_eq!(actual.instrument_id, expected.instrument_id);
        assert_eq!(actual.is_call, expected.is_call);
        assert_eq!(actual.strike, expected.strike);
        assert_eq!(actual.expiry, expected.expiry);
        assert_eq!(actual.expiry_in_days, expected.expiry_in_days);
        assert_eq!(actual.expiry_in_years, expected.expiry_in_years);
        assert_eq!(actual.multiplier, expected.multiplier);
        assert_eq!(actual.quantity, expected.quantity);
        assert_eq!(actual.underlying_price, expected.underlying_price);
        assert_eq!(actual.interest_rate, expected.interest_rate);
        assert_eq!(actual.cost_of_carry, expected.cost_of_carry);
        assert_eq!(actual.vol, expected.vol);
        assert_eq!(actual.pnl, expected.pnl);
        assert_eq!(actual.price, expected.price);
        assert_eq!(actual.greeks, expected.greeks);
        assert_eq!(actual.itm_prob, expected.itm_prob);
    }

    #[rstest]
    #[case(OrderSide::Buy, 3, 0, Some([300.0, 300.0, 150.0]))]
    #[case(OrderSide::Sell, 2, 0, Some([-200.0, -200.0, -100.0]))]
    #[cfg_attr(feature = "defi", case(OrderSide::Buy, 3, 16, Some([300.0, 300.0, 150.0])))]
    #[cfg_attr(feature = "defi", case(OrderSide::Buy, 3, 17, None))]
    #[cfg_attr(feature = "defi", case(OrderSide::Buy, 3, 18, None))]
    fn test_portfolio_greeks_scales_futures_multiplier(
        #[case] side: OrderSide,
        #[case] quantity: u64,
        #[case] precision: u8,
        #[case] expected: Option<[f64; 3]>,
    ) {
        let now_ns = UnixNanos::from(1_700_000_000_000_000_000);
        let mut future =
            future_with_expiration("ES.GLBX", "ES", UnixNanos::from(1_800_000_000_000_000_000));
        future.multiplier = Quantity::from_decimal_dp(50.into(), precision).unwrap();
        let instrument = InstrumentAny::FuturesContract(future);
        let instrument_id = instrument.id();
        let position = position_from_fill(
            &instrument,
            "P-FUTURE",
            "O-FUTURE",
            "T-FUTURE",
            side,
            quantity,
            "100.00",
        );
        let cache = Rc::new(RefCell::new(Cache::default()));
        cache.borrow_mut().add_instrument(instrument).unwrap();
        cache
            .borrow_mut()
            .add_position(&position, OmsType::Hedging)
            .unwrap();
        cache
            .borrow_mut()
            .add_quote(QuoteTick::new(
                instrument_id,
                Price::from("101.75"),
                Price::from("102.25"),
                Quantity::from(100),
                Quantity::from(100),
                now_ns,
                now_ns,
            ))
            .unwrap();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache, clock);

        let result = calculate_portfolio_greeks(&calculator, None);

        let Some(expected) = expected else {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "Cannot convert multiplier for {instrument_id}: Fixed-point precision {precision} exceeds maximum float precision 16"
                ),
            );
            return;
        };

        assert_portfolio_greeks_eq(
            &result.unwrap(),
            &PortfolioGreeks::new(
                expected[0],
                expected[1],
                expected[2],
                0.0,
                0.0,
                0.0,
                now_ns,
                now_ns,
            ),
        );
    }

    #[rstest]
    fn test_portfolio_greeks_ignores_closed_position_with_missing_price() {
        let now = utc_timestamp(2025, 3, 8, 12, 0, 0);
        let expiry = now + jiff::SignedDuration::from_hours(24 * 30);
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);
        let open_option = option_with_expiration("AAPL250417C00150000.OPRA", expiry_ns);
        let open_option_id = open_option.id();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let cache = setup_cache_with_option_and_quotes(open_option.clone(), underlying_id, now_ns);
        let closed_future = future_with_expiration("CLOSED.GLBX", "CLOSED", expiry_ns);
        let closed_future_id = closed_future.id();
        let open_instrument = InstrumentAny::OptionContract(open_option);
        let closed_instrument = InstrumentAny::FuturesContract(closed_future);

        let open_position = position_from_fill(
            &open_instrument,
            "P-OPEN",
            "O-OPEN",
            "T-OPEN",
            OrderSide::Buy,
            2,
            "10.50",
        );
        let mut closed_position = position_from_fill(
            &closed_instrument,
            "P-CLOSED",
            "O-CLOSED-OPEN",
            "T-CLOSED-OPEN",
            OrderSide::Buy,
            1,
            "100.00",
        );
        cache
            .borrow_mut()
            .add_instrument(closed_instrument)
            .unwrap();
        cache
            .borrow_mut()
            .add_position(&open_position, OmsType::Hedging)
            .unwrap();
        cache
            .borrow_mut()
            .add_position(&closed_position, OmsType::Hedging)
            .unwrap();
        let closing_fill = OrderFilledSpec::builder()
            .instrument_id(closed_future_id)
            .client_order_id(ClientOrderId::from("O-CLOSED-CLOSE"))
            .trade_id(TradeId::from("T-CLOSED-CLOSE"))
            .order_side(OrderSide::Sell)
            .last_qty(Quantity::from(1))
            .last_px(Price::from("101.00"))
            .currency(Currency::USD())
            .position_id(PositionId::from("P-CLOSED"))
            .build();
        closed_position.apply(&closing_fill);
        cache
            .borrow_mut()
            .update_position(&closed_position)
            .unwrap();

        // Pin the fixture itself: the closed position must have left the open index,
        // or this would exercise `add_position`'s open-index insertion rather than
        // the query scope under test.
        assert!(closed_position.is_closed());
        assert_eq!(
            cache
                .borrow()
                .positions_open(None, None, None, None, None)
                .len(),
            1
        );

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache, clock);
        let expected = calculator
            .instrument_greeks(
                open_option_id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                Some(open_position.clone()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let expected = open_position.signed_qty.as_f64() * &expected.to_portfolio_greeks();

        assert_ne!(expected.delta, 0.0);
        assert_portfolio_greeks_eq(
            &calculate_portfolio_greeks(&calculator, None).unwrap(),
            &expected,
        );
        assert_portfolio_greeks_eq(
            &calculate_portfolio_greeks(&calculator, Some(PositionSide::Flat)).unwrap(),
            &PortfolioGreeks::new(0.0, 0.0, 0.0, 0.0, 0.0, 0.0, now_ns, now_ns),
        );
    }

    #[rstest]
    fn test_portfolio_greeks_preserves_open_position_aggregate_and_side_filters() {
        let now = utc_timestamp(2025, 3, 8, 12, 0, 0);
        let expiry = now + jiff::SignedDuration::from_hours(24 * 30);
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);
        let long_option = option_with_expiration("AAPL250417C00145000.OPRA", expiry_ns);
        let short_option = option_with_expiration("AAPL250417C00155000.OPRA", expiry_ns);
        let long_instrument = InstrumentAny::OptionContract(long_option.clone());
        let short_instrument = InstrumentAny::OptionContract(short_option.clone());
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let cache = setup_cache_with_option_and_quotes(long_option, underlying_id, now_ns);
        cache
            .borrow_mut()
            .add_instrument(short_instrument.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_quote(QuoteTick::new(
                short_option.id(),
                Price::from("3.50"),
                Price::from("3.60"),
                Quantity::from(100),
                Quantity::from(100),
                now_ns,
                now_ns,
            ))
            .unwrap();
        let long_position = position_from_fill(
            &long_instrument,
            "P-LONG",
            "O-LONG",
            "T-LONG",
            OrderSide::Buy,
            3,
            "10.50",
        );
        let short_position = position_from_fill(
            &short_instrument,
            "P-SHORT",
            "O-SHORT",
            "T-SHORT",
            OrderSide::Sell,
            2,
            "3.50",
        );
        cache
            .borrow_mut()
            .add_position(&long_position, OmsType::Hedging)
            .unwrap();
        cache
            .borrow_mut()
            .add_position(&short_position, OmsType::Hedging)
            .unwrap();

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache, clock);
        let long_greeks = calculator
            .instrument_greeks(
                long_instrument.id(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                Some(long_position.clone()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let short_greeks = calculator
            .instrument_greeks(
                short_instrument.id(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                Some(short_position.clone()),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();
        let expected_long = long_position.signed_qty.as_f64() * &long_greeks.to_portfolio_greeks();
        let expected_short =
            short_position.signed_qty.as_f64() * &short_greeks.to_portfolio_greeks();
        let expected = expected_long + expected_short;

        assert_ne!(expected.pnl, 0.0);
        assert_ne!(expected.price, 0.0);
        assert_ne!(expected.delta, 0.0);
        assert_ne!(expected.gamma, 0.0);
        assert_ne!(expected.vega, 0.0);
        assert_ne!(expected.theta, 0.0);
        assert_portfolio_greeks_eq(
            &calculate_portfolio_greeks(&calculator, None).unwrap(),
            &expected,
        );
        assert_portfolio_greeks_eq(
            &calculate_portfolio_greeks(&calculator, Some(PositionSide::Long)).unwrap(),
            &(long_position.signed_qty.as_f64() * &long_greeks.to_portfolio_greeks()),
        );
        assert_portfolio_greeks_eq(
            &calculate_portfolio_greeks(&calculator, Some(PositionSide::Short)).unwrap(),
            &(short_position.signed_qty.as_f64() * &short_greeks.to_portfolio_greeks()),
        );
    }

    #[rstest]
    #[case(true, [-200.0, -1700.0, -1600.0, -1500.0, -1400.0, 1300.0, -1200.0])]
    #[case(false, [600.0, 900.0, 1200.0, 1500.0, 1800.0, -2100.0, 2400.0])]
    fn test_portfolio_greeks_scales_before_filter(
        #[case] include_short: bool,
        #[case] expected: [f64; 7],
    ) {
        let now_ns = UnixNanos::from(1_700_000_000_000_000_000);
        let expiry_ns = UnixNanos::from(1_800_000_000_000_000_000);
        let long_option = option_with_expiration("AAPL250417C00145000.OPRA", expiry_ns);
        let short_option = option_with_expiration("AAPL250417C00155000.OPRA", expiry_ns);
        let long_id = long_option.id();
        let short_id = short_option.id();
        let cache = Rc::new(RefCell::new(Cache::default()));
        let observed = Rc::new(RefCell::new(Vec::new()));

        for (option, side, quantity, entry, price, greeks) in [
            (
                long_option,
                OrderSide::Buy,
                3,
                "1.00",
                3.0,
                OptionGreekValues {
                    delta: 4.0,
                    gamma: 5.0,
                    vega: 6.0,
                    theta: -7.0,
                    rho: 8.0,
                },
            ),
            (
                short_option,
                OrderSide::Sell,
                2,
                "9.00",
                13.0,
                OptionGreekValues {
                    delta: 14.0,
                    gamma: 15.0,
                    vega: 16.0,
                    theta: -17.0,
                    rho: 18.0,
                },
            ),
        ] {
            let instrument = InstrumentAny::OptionContract(option);
            let position = position_from_fill(
                &instrument,
                instrument.id().symbol.as_str(),
                instrument.id().symbol.as_str(),
                instrument.id().symbol.as_str(),
                side,
                quantity,
                entry,
            );

            let data = GreeksData {
                instrument_id: instrument.id(),
                is_call: false,
                strike: 19.0,
                expiry: 20_271_015,
                expiry_in_days: 23,
                expiry_in_years: 0.25,
                multiplier: 100.0,
                quantity: 1.0,
                underlying_price: 29.0,
                interest_rate: 0.05,
                cost_of_carry: 0.02,
                vol: 0.5,
                pnl: 31.0,
                price,
                greeks,
                itm_prob: 0.75,
                ts_event: UnixNanos::from(13),
                ts_init: UnixNanos::from(11),
            };

            let mut cache = cache.borrow_mut();
            cache.add_instrument(instrument).unwrap();
            cache.add_position(&position, OmsType::Hedging).unwrap();
            cache.add_greeks(data).unwrap();
        }

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache.clone(), clock);
        let captured = observed.clone();
        let filter: GreeksFilter = Box::new(move |data| {
            captured.borrow_mut().push(data.clone());
            include_short || data.delta > 0.0
        });

        let result = calculator
            .portfolio_greeks(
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
                Some(true),
                None,
                None,
                None,
                None,
                None,
                None,
                Some(&filter),
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(result.ts_init, now_ns);
        assert_eq!(result.ts_event, now_ns);
        assert_eq!(
            [
                result.pnl,
                result.price,
                result.delta,
                result.gamma,
                result.vega,
                result.theta,
                result.rho
            ],
            expected
        );
        let mut observed = observed.borrow_mut();
        observed.sort_by_key(|data| data.instrument_id);
        assert_eq!(observed.len(), 2);

        for (data, id, values) in [
            (
                &observed[0],
                long_id,
                [600.0, 900.0, 1200.0, 1500.0, 1800.0, -2100.0, 2400.0],
            ),
            (
                &observed[1],
                short_id,
                [-800.0, -2600.0, -2800.0, -3000.0, -3200.0, 3400.0, -3600.0],
            ),
        ] {
            assert_eq!(
                [
                    data.pnl, data.price, data.delta, data.gamma, data.vega, data.theta, data.rho
                ],
                values
            );
            assert_eq!(data.ts_init, UnixNanos::from(11));
            assert_eq!(data.ts_event, UnixNanos::from(13));
            assert_eq!(data.instrument_id, id);
            assert!(!data.is_call);
            assert_eq!(data.strike, 19.0);
            assert_eq!(data.expiry, 20_271_015);
            assert_eq!(data.expiry_in_days, 23);
            assert_eq!(data.expiry_in_years, 0.25);
            assert_eq!(data.multiplier, 100.0);
            assert_eq!(data.quantity, 1.0);
            assert_eq!(data.underlying_price, 29.0);
            assert_eq!(data.interest_rate, 0.05);
            assert_eq!(data.cost_of_carry, 0.02);
            assert_eq!(data.vol, 0.5);
            assert_eq!(data.itm_prob, 0.75);
        }

        for (id, price, greeks) in [
            (
                long_id,
                3.0,
                OptionGreekValues {
                    delta: 4.0,
                    gamma: 5.0,
                    vega: 6.0,
                    theta: -7.0,
                    rho: 8.0,
                },
            ),
            (
                short_id,
                13.0,
                OptionGreekValues {
                    delta: 14.0,
                    gamma: 15.0,
                    vega: 16.0,
                    theta: -17.0,
                    rho: 18.0,
                },
            ),
        ] {
            let cached = cache.borrow().greeks(&id).unwrap();
            assert_eq!(cached.pnl, 31.0);
            assert_eq!(cached.price, price);
            assert_eq!(cached.greeks, greeks);
        }
    }

    #[rstest]
    fn test_expiry_in_days_multi_day_unchanged() {
        let now = utc_timestamp(2025, 3, 8, 12, 0, 0);
        let expiry = now + jiff::SignedDuration::from_hours(24 * (30));
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);
        let option = option_with_expiration("AAPL250417C00150000.OPRA", expiry_ns);
        let option_id = option.id();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let cache = setup_cache_with_option_and_quotes(option, underlying_id, now_ns);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let calculator = GreeksCalculator::new(cache, clock);

        let greeks = calculator
            .instrument_greeks(
                option_id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(greeks.expiry_in_days, 30);
        assert_eq!(greeks.expiry, 20_250_407);
        assert!((greeks.expiry_in_years - 30.0 / 365.0).abs() < 1e-9);
    }

    #[rstest]
    #[case::one_hour(3_600_000_000_000)]
    #[case::one_day(86_400_000_000_000)]
    #[case::forty_seven_hours(169_200_000_000_000)]
    #[case::one_nanosecond(1)]
    fn test_instrument_greeks_uses_fractional_expiry(#[case] remaining_ns: u64) {
        let now = UnixNanos::from(utc_timestamp(2025, 3, 8, 12, 0, 0));
        let expiration = now + DurationNanos::new(remaining_ns);
        let option = option_with_expiration("AAPL250308C00150000.OPRA", expiration);
        let option_id = option.id();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let cache = setup_cache_with_option_and_quotes(option, underlying_id, now);
        let tenors = vec![0.0, 0.002, 0.006];

        let interest_curve = YieldCurve::new(
            "USD".to_string(),
            tenors.clone(),
            vec![0.02, 0.04, 0.05],
            now,
            now,
        );

        let dividend_curve = YieldCurve::new(
            underlying_id.to_string(),
            tenors,
            vec![0.005, 0.01, 0.03],
            now,
            now,
        );

        cache
            .borrow_mut()
            .add_yield_curve(interest_curve.clone())
            .unwrap();
        cache
            .borrow_mut()
            .add_yield_curve(dividend_curve.clone())
            .unwrap();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let calculator = GreeksCalculator::new(cache, clock);

        let mut params = InstrumentGreeksParams::builder()
            .instrument_id(option_id)
            .ts_event(now)
            .vega_time_weight_base(4)
            .build();
        let greeks = params.calculate(&calculator).unwrap();
        params.spot_shock = 1.0;
        let shocked = params.calculate(&calculator).unwrap();
        let years = remaining_ns as f64 / 31_536_000_000_000_000.0;
        let rate = interest_curve.get_rate(years);
        let carry = rate - dividend_curve.get_rate(years);
        let expected =
            imply_vol_and_greeks_checked(150.05, rate, carry, true, 149.0, years, 10.55, 1.0, None)
                .unwrap();
        let expected_shocked = black_scholes_greeks_checked(
            151.05,
            rate,
            carry,
            expected.vol,
            true,
            149.0,
            years,
            1.0,
        )
        .unwrap();

        assert_eq!(greeks.expiry_in_days, 1);
        assert_eq!(greeks.expiry_in_years, years);
        assert_eq!(greeks.interest_rate, rate);
        assert_eq!(greeks.cost_of_carry, carry);
        assert_eq!(greeks.vol, expected.vol);
        assert_eq!(greeks.price, expected.price);
        assert_eq!(greeks.itm_prob, expected.itm_prob);
        assert_eq!(
            greeks.greeks,
            OptionGreekValues {
                delta: expected.delta,
                gamma: expected.gamma,
                vega: expected.vega * 2.0,
                theta: expected.theta,
                rho: expected.rho,
            }
        );
        assert_eq!(shocked.expiry_in_days, 1);
        assert_eq!(shocked.expiry_in_years, years);
        assert_eq!(shocked.vega, expected_shocked.vega * 2.0);
    }

    #[rstest]
    fn test_instrument_greeks_beta_weights_vega_to_vol_index() {
        let now = utc_timestamp(2025, 3, 8, 12, 0, 0);
        let expiry = now + jiff::SignedDuration::from_hours(24 * (30));
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);
        let option = option_with_expiration("AAPL250417C00150000.OPRA", expiry_ns);
        let option_id = option.id();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let vol_index_id = InstrumentId::from("VIX.XCBF");
        let cache = setup_cache_with_option_and_quotes(option, underlying_id, now_ns);
        cache
            .borrow_mut()
            .add_quote(QuoteTick::new(
                vol_index_id,
                Price::from("25.00"),
                Price::from("25.00"),
                Quantity::from(100),
                Quantity::from(100),
                now_ns,
                now_ns,
            ))
            .unwrap();

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let calculator = GreeksCalculator::new(cache, clock);
        let greeks = calculator
            .instrument_greeks(
                option_id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let mut vol_beta_weights = HashMap::new();
        vol_beta_weights.insert(underlying_id, 0.75);
        let vol_weighted_greeks = calculator
            .instrument_greeks(
                option_id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                Some(vol_index_id),
                Some(&vol_beta_weights),
            )
            .unwrap();

        let expected_vega = greeks.vega * 0.75 * (greeks.vol * 100.0) / 25.0;
        assert_eq!(
            (vol_weighted_greeks.delta * 1e12).round(),
            (greeks.delta * 1e12).round()
        );
        assert_eq!(
            (vol_weighted_greeks.gamma * 1e12).round(),
            (greeks.gamma * 1e12).round()
        );
        assert_eq!(
            (vol_weighted_greeks.vega * 1e12).round(),
            (expected_vega * 1e12).round()
        );
    }

    #[rstest]
    fn test_instrument_greeks_errors_when_vol_index_price_missing() {
        let now = utc_timestamp(2025, 3, 8, 12, 0, 0);
        let expiry = now + jiff::SignedDuration::from_hours(24 * (30));
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);
        let option = option_with_expiration("AAPL250417C00150000.OPRA", expiry_ns);
        let option_id = option.id();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let vol_index_id = InstrumentId::from("VIX.XCBF");
        let cache = setup_cache_with_option_and_quotes(option, underlying_id, now_ns);

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let calculator = GreeksCalculator::new(cache, clock);
        let error = calculator
            .instrument_greeks(
                option_id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                Some(vol_index_id),
                None,
            )
            .unwrap_err();

        assert_eq!(error.to_string(), "No price available for VIX.XCBF");
    }

    #[rstest]
    fn test_modify_greeks_errors_when_vol_index_price_missing() {
        let calculator = create_test_calculator();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let vol_index_id = InstrumentId::from("VIX.XCBF");

        let error = calculator
            .modify_greeks(
                1.0,
                2.0,
                underlying_id,
                150.0,
                150.0,
                false,
                None,
                None,
                2.0,
                0.30,
                0,
                None,
                0.0,
                Some(vol_index_id),
                None,
                None,
                None,
            )
            .unwrap_err();

        assert_eq!(error.to_string(), "No price available for VIX.XCBF");
    }

    #[cfg(feature = "defi")]
    #[rstest]
    #[case(16, true)]
    #[case(17, false)]
    #[case(18, false)]
    fn test_modify_greeks_checks_cached_index_precision(
        #[case] precision: u8,
        #[case] supported: bool,
    ) {
        let now_ns = UnixNanos::from(1);
        let calculator = create_test_calculator();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let index_id = InstrumentId::from("SPX.XCBF");
        let price = Price::from_decimal_dp(200.into(), precision).unwrap();

        let trade = TradeTick::new(
            index_id,
            price,
            Quantity::from(1),
            AggressorSide::Buy,
            TradeId::new("INDEX-1"),
            now_ns,
            now_ns,
        );

        calculator.cache.borrow_mut().add_trade(trade).unwrap();

        let result = calculator.modify_greeks(
            1.0,
            2.0,
            underlying_id,
            100.0,
            100.0,
            false,
            Some(index_id),
            None,
            3.0,
            0.0,
            0,
            None,
            0.0,
            None,
            None,
            None,
            None,
        );

        if supported {
            assert_eq!(result.unwrap(), (0.5, 0.5, 3.0));
        } else {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "Cannot convert cached price for {index_id}: Fixed-point precision {precision} exceeds maximum float precision 16"
                ),
            );
        }
    }

    #[rstest]
    fn test_modify_greeks_accepts_explicit_index_prices() {
        let calculator = create_test_calculator();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let mut beta_weights = HashMap::new();
        beta_weights.insert(underlying_id, 0.5);
        let mut vol_beta_weights = HashMap::new();
        vol_beta_weights.insert(underlying_id, 0.75);

        let (delta, gamma, vega) = calculator
            .modify_greeks(
                1.0,
                2.0,
                underlying_id,
                150.0,
                150.0,
                false,
                None,
                Some(&beta_weights),
                2.0,
                0.30,
                0,
                None,
                0.0,
                None,
                Some(&vol_beta_weights),
                Some(200.0),
                Some(25.0),
            )
            .unwrap();

        assert_eq!((delta * 1e12).round(), 375_000_000_000.0);
        assert_eq!((gamma * 1e12).round(), 281_250_000_000.0);
        assert_eq!((vega * 1e12).round(), 1_800_000_000_000.0);

        let (delta, gamma, vega) = calculator
            .modify_greeks(
                1.0,
                2.0,
                underlying_id,
                150.0,
                150.0,
                true,
                None,
                Some(&beta_weights),
                2.0,
                0.30,
                0,
                None,
                0.0,
                None,
                Some(&vol_beta_weights),
                Some(200.0),
                Some(25.0),
            )
            .unwrap();

        assert_eq!((delta * 1e12).round(), 750_000_000_000.0);
        assert_eq!((gamma * 1e12).round(), 1_125_000_000_000.0);
        assert_eq!((vega * 1e12).round(), 4_500_000_000.0);
    }

    #[rstest]
    fn test_instrument_greeks_errors_when_future_underlying_price_missing_without_cached_spread() {
        let now = utc_timestamp(2024, 2, 14, 16, 0, 0);
        let expiry = utc_timestamp(2024, 3, 15, 16, 0, 0);
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);

        let future = future_with_expiration("ESH4.GLBX", "ESH4", expiry_ns);
        let call_option = future_option_with_expiration(
            "ESH4C150.GLBX",
            "ESH4C150",
            "ESH4",
            OptionKind::Call,
            "150.00",
            expiry_ns,
        );
        let put_option = future_option_with_expiration(
            "ESH4P150.GLBX",
            "ESH4P150",
            "ESH4",
            OptionKind::Put,
            "150.00",
            expiry_ns,
        );

        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesContract(future))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(call_option.clone()))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(put_option.clone()))
            .unwrap();

        let call_quote = QuoteTick::new(
            call_option.id(),
            Price::from("8.50"),
            Price::from("8.50"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        let put_quote = QuoteTick::new(
            put_option.id(),
            Price::from("3.33"),
            Price::from("3.33"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        cache.borrow_mut().add_quote(call_quote).unwrap();
        cache.borrow_mut().add_quote(put_quote).unwrap();

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache, clock);

        let error = calculator
            .instrument_greeks(
                call_option.id(),
                Some(0.0425),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap_err();

        assert_eq!(error.to_string(), "No price available for ESH4.GLBX");
    }

    #[rstest]
    #[case(2, None)]
    #[cfg_attr(feature = "defi", case(16, None))]
    #[cfg_attr(feature = "defi", case(17, Some(18)))]
    #[cfg_attr(feature = "defi", case(18, Some(18)))]
    fn test_cache_futures_spread_returns_price_to_reference_future(
        #[case] precision: u8,
        #[case] rejected_mid_precision: Option<u8>,
    ) {
        let now = utc_timestamp(2024, 2, 14, 16, 0, 0);
        let expiry = utc_timestamp(2024, 3, 15, 16, 0, 0);
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);

        let future = future_with_expiration("ESH4.GLBX", "ESH4", expiry_ns);
        let reference_future = future_with_expiration("ESM4.GLBX", "ESM4", expiry_ns);
        let call_option = future_option_with_expiration(
            "ESH4C150.GLBX",
            "ESH4C150",
            "ESH4",
            OptionKind::Call,
            "150.00",
            expiry_ns,
        );
        let put_option = future_option_with_expiration(
            "ESH4P150.GLBX",
            "ESH4P150",
            "ESH4",
            OptionKind::Put,
            "150.00",
            expiry_ns,
        );

        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesContract(future))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesContract(reference_future.clone()))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(call_option.clone()))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(put_option.clone()))
            .unwrap();

        let call_quote = QuoteTick::new(
            call_option.id(),
            Price::from("8.50"),
            Price::from("8.50"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        let put_quote = QuoteTick::new(
            put_option.id(),
            Price::from("3.33"),
            Price::from("3.33"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        let reference_price = Price::from_decimal_dp(155.into(), precision).unwrap();

        let reference_future_quote = QuoteTick::new(
            reference_future.id(),
            reference_price,
            reference_price,
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        cache.borrow_mut().add_quote(call_quote).unwrap();
        cache.borrow_mut().add_quote(put_quote).unwrap();
        cache
            .borrow_mut()
            .add_quote(reference_future_quote)
            .unwrap();

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache, clock);

        let result = calculator.cache_futures_spread(
            call_option.id(),
            put_option.id(),
            reference_future.id(),
        );

        if let Some(precision) = rejected_mid_precision {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!(
                    "Cannot convert reference futures price for {}: Fixed-point precision {precision} exceeds maximum float precision 16",
                    reference_future.id(),
                ),
            );
            assert!(calculator.cached_futures_spreads.borrow().is_empty());
            return;
        }

        let expected_underlying = 150.0 + (0.0425_f64 * (30.0 / 365.0)).exp() * (8.50 - 3.33);
        let expected_cached_underlying = reference_future.make_price(expected_underlying);
        assert_eq!(result.unwrap(), expected_cached_underlying);
        assert_eq!(
            calculator.get_cached_futures_spread_price(InstrumentId::from("ESH4.GLBX")),
            Some(expected_cached_underlying)
        );
    }

    #[rstest]
    fn test_instrument_greeks_uses_cached_futures_spread_when_underlying_price_missing() {
        let now = utc_timestamp(2024, 2, 14, 16, 0, 0);
        let expiry = utc_timestamp(2024, 3, 15, 16, 0, 0);
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);

        let future = future_with_expiration("ESH4.GLBX", "ESH4", expiry_ns);
        let reference_future = future_with_expiration("ESM4.GLBX", "ESM4", expiry_ns);
        let call_option = future_option_with_expiration(
            "ESH4C150.GLBX",
            "ESH4C150",
            "ESH4",
            OptionKind::Call,
            "150.00",
            expiry_ns,
        );
        let put_option = future_option_with_expiration(
            "ESH4P150.GLBX",
            "ESH4P150",
            "ESH4",
            OptionKind::Put,
            "150.00",
            expiry_ns,
        );
        let target_call_option = future_option_with_expiration(
            "ESH4C152.GLBX",
            "ESH4C152",
            "ESH4",
            OptionKind::Call,
            "152.00",
            expiry_ns,
        );

        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesContract(future))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesContract(reference_future.clone()))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(call_option.clone()))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(put_option.clone()))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(target_call_option.clone()))
            .unwrap();

        let call_quote = QuoteTick::new(
            call_option.id(),
            Price::from("8.50"),
            Price::from("8.50"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        let put_quote = QuoteTick::new(
            put_option.id(),
            Price::from("3.33"),
            Price::from("3.33"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        let target_call_quote = QuoteTick::new(
            target_call_option.id(),
            Price::from("6.75"),
            Price::from("6.75"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        let reference_future_quote = QuoteTick::new(
            reference_future.id(),
            Price::from("155.00"),
            Price::from("155.00"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        cache.borrow_mut().add_quote(call_quote).unwrap();
        cache.borrow_mut().add_quote(put_quote).unwrap();
        cache.borrow_mut().add_quote(target_call_quote).unwrap();
        cache
            .borrow_mut()
            .add_quote(reference_future_quote)
            .unwrap();

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache, clock);
        calculator
            .cache_futures_spread(call_option.id(), put_option.id(), reference_future.id())
            .unwrap();

        let greeks = calculator
            .instrument_greeks(
                target_call_option.id(),
                Some(0.0425),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        let expected_underlying = reference_future
            .make_price(150.0 + (0.0425_f64 * (30.0 / 365.0)).exp() * (8.50 - 3.33))
            .as_f64();
        assert_eq!(greeks.underlying_price, expected_underlying);
    }

    #[rstest]
    fn test_instrument_greeks_uses_index_price_for_index_underlying() {
        let now = utc_timestamp(2024, 2, 14, 16, 0, 0);
        let expiry = utc_timestamp(2024, 3, 15, 16, 0, 0);
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);

        let future = future_with_expiration("ESH4.GLBX", "ESH4", expiry_ns);
        let call_option = future_option_with_expiration(
            "ESH4C150.GLBX",
            "ESH4C150",
            "ESH4",
            OptionKind::Call,
            "150.00",
            expiry_ns,
        );

        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesContract(future))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(call_option.clone()))
            .unwrap();

        let call_quote = QuoteTick::new(
            call_option.id(),
            Price::from("8.50"),
            Price::from("8.50"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        cache.borrow_mut().add_quote(call_quote).unwrap();
        cache
            .borrow_mut()
            .add_index_price(IndexPriceUpdate::new(
                InstrumentId::from("ESH4.GLBX"),
                Price::from("157.25"),
                now_ns,
                now_ns,
            ))
            .unwrap();

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache, clock);

        let greeks = calculator
            .instrument_greeks(
                call_option.id(),
                Some(0.0425),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(greeks.underlying_price, 157.25);
    }

    #[rstest]
    fn test_instrument_greeks_prefers_quote_over_index_price_for_index_future() {
        let now = utc_timestamp(2024, 2, 14, 16, 0, 0);
        let expiry = utc_timestamp(2024, 3, 15, 16, 0, 0);
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(expiry);

        let future = future_with_expiration("ESH4.GLBX", "ESH4", expiry_ns);
        let call_option = future_option_with_expiration(
            "ESH4C5500.GLBX",
            "ESH4C5500",
            "ESH4",
            OptionKind::Call,
            "5500.00",
            expiry_ns,
        );

        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::FuturesContract(future))
            .unwrap();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::OptionContract(call_option.clone()))
            .unwrap();

        // Both a quote and an index price for the underlying future
        let future_quote = QuoteTick::new(
            InstrumentId::from("ESH4.GLBX"),
            Price::from("158.50"),
            Price::from("159.50"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        cache.borrow_mut().add_quote(future_quote).unwrap();
        cache
            .borrow_mut()
            .add_index_price(IndexPriceUpdate::new(
                InstrumentId::from("ESH4.GLBX"),
                Price::from("157.25"),
                now_ns,
                now_ns,
            ))
            .unwrap();

        let call_quote = QuoteTick::new(
            call_option.id(),
            Price::from("8.50"),
            Price::from("8.50"),
            Quantity::from(100),
            Quantity::from(100),
            now_ns,
            now_ns,
        );

        cache.borrow_mut().add_quote(call_quote).unwrap();

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache, clock);

        let greeks = calculator
            .instrument_greeks(
                call_option.id(),
                Some(0.0425),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        // Should use the MID quote (159.00), not the index price (157.25)
        assert_eq!(greeks.underlying_price, 159.0);
    }

    /// Builds a calculator over the standard option/underlying quote pair used by the
    /// `instrument_greeks` tests, plus the option id to price.
    fn option_calculator() -> (GreeksCalculator, InstrumentId, UnixNanos) {
        option_calculator_with_time_to_expiry(DurationNanos::from_days(30))
    }

    fn option_calculator_with_time_to_expiry(
        remaining: DurationNanos,
    ) -> (GreeksCalculator, InstrumentId, UnixNanos) {
        let now_ns = UnixNanos::from(utc_timestamp(2025, 3, 8, 12, 0, 0));
        let option = option_with_expiration("AAPL250417C00150000.OPRA", now_ns + remaining);
        let option_id = option.id();
        let cache =
            setup_cache_with_option_and_quotes(option, InstrumentId::from("AAPL.OPRA"), now_ns);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        (GreeksCalculator::new(cache, clock), option_id, now_ns)
    }

    fn option_greeks_with_shocks(
        calculator: &GreeksCalculator,
        option_id: InstrumentId,
        ts_event: UnixNanos,
        spot_shock: Option<f64>,
        vol_shock: Option<f64>,
        time_to_expiry_shock: Option<f64>,
    ) -> GreeksData {
        calculator
            .instrument_greeks(
                option_id,
                None,
                None,
                spot_shock,
                vol_shock,
                time_to_expiry_shock,
                None,
                None,
                None,
                None,
                Some(ts_event),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap()
    }

    #[rstest]
    #[case::spot(Some(5.0), None, None)]
    #[case::vol(None, Some(0.05), None)]
    #[case::time_to_expiry(None, None, Some(0.01))]
    fn test_instrument_greeks_applies_each_shock_dimension_on_its_own(
        #[case] spot_shock: Option<f64>,
        #[case] vol_shock: Option<f64>,
        #[case] time_to_expiry_shock: Option<f64>,
    ) {
        let (calculator, option_id, now_ns) = option_calculator();

        let unshocked = option_greeks_with_shocks(&calculator, option_id, now_ns, None, None, None);
        let shocked = option_greeks_with_shocks(
            &calculator,
            option_id,
            now_ns,
            spot_shock,
            vol_shock,
            time_to_expiry_shock,
        );

        assert_ne!(
            scaled(shocked.price),
            scaled(unshocked.price),
            "a single non-zero shock must still reprice the option"
        );
    }

    #[rstest]
    fn test_instrument_greeks_leaves_the_price_unshocked_when_every_shock_is_zero() {
        let (calculator, option_id, now_ns) = option_calculator();

        let unshocked = option_greeks_with_shocks(&calculator, option_id, now_ns, None, None, None);
        let zero_shocks = option_greeks_with_shocks(
            &calculator,
            option_id,
            now_ns,
            Some(0.0),
            Some(0.0),
            Some(0.0),
        );

        assert_eq!(scaled(zero_shocks.price), scaled(unshocked.price));
    }

    #[rstest]
    fn test_instrument_greeks_pnl_is_price_less_the_position_open_price() {
        let (calculator, option_id, now_ns) = option_calculator();
        let instrument = calculator
            .cache
            .borrow()
            .instrument(&option_id)
            .cloned()
            .unwrap();
        let position = position_from_fill(
            &instrument,
            "P-GREEKS-1",
            "O-GREEKS-1",
            "T-GREEKS-1",
            OrderSide::Buy,
            1,
            "9.00",
        );

        let unshocked = option_greeks_with_shocks(&calculator, option_id, now_ns, None, None, None);
        let with_position = calculator
            .instrument_greeks(
                option_id,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                Some(position),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(scaled(with_position.price), scaled(unshocked.price));
        assert_eq!(
            scaled(with_position.pnl),
            scaled(unshocked.price - 9.0),
            "pnl must subtract the position open price from the option price"
        );
        assert_eq!(scaled(unshocked.pnl), 0.0);
    }

    #[rstest]
    #[case::multiple_days(DurationNanos::from_days(30), 0.01, 26)]
    #[case::whole_day(DurationNanos::from_days(30), 29.0 / 365.0, 1)]
    #[case::below_whole_day(DurationNanos::from_days(30), 2_505_600.000_000_001 / 31_536_000.0, 0)]
    #[case::subday(DurationNanos::from_days(30), 29.5 / 365.0, 0)]
    #[case::decimal_day_shock_preserves_day_boundary(DurationNanos::from_hours(26) + DurationNanos::from_mins(24), 0.1 / 365.0, 1)]
    #[case::whole_day_after_47_day_shock(DurationNanos::from_days(48), 47.0 / 365.0, 1)]
    #[case::whole_day_after_91_day_shock(DurationNanos::from_days(92), 91.0 / 365.0, 1)]
    #[case::long_horizon_one_day_shock(DurationNanos::from_days(184), 1.0 / 365.0, 183)]
    #[case::whole_day_after_half_year_shock(DurationNanos::new(15_854_400_000_000_000), 0.5, 1)]
    #[case::whole_day_after_exact_fractional_shock(
        DurationNanos::new(15_977_587_500_000_000),
        0.50390625,
        1
    )]
    #[case::below_whole_day_after_exact_fractional_shock(
        DurationNanos::new(15_977_587_499_999_999),
        0.50390625,
        0
    )]
    #[case::whole_day_after_subsecond_shock(DurationNanos::new(8_121_600_500_000_000), 8_035_200.5 / 31_536_000.0, 1)]
    #[case::whole_day_after_105_day_subsecond_shock(
        DurationNanos::new(9_158_400_500_000_000),
        9_072_000.5 / 31_536_000.0,
        1
    )]
    #[case::below_whole_day_after_105_day_subsecond_shock(
        DurationNanos::new(9_158_400_499_999_999),
        9_072_000.5 / 31_536_000.0,
        0
    )]
    #[case::below_whole_day_after_106_day_subsecond_shock(
        DurationNanos::new(9_244_800_499_999_999),
        9_158_400.5 / 31_536_000.0,
        0
    )]
    #[case::whole_day_after_200_day_subsecond_shock(
        DurationNanos::new(17_366_400_500_000_000),
        17_280_000.5 / 31_536_000.0,
        1
    )]
    #[case::below_whole_day_after_200_day_subsecond_shock(
        DurationNanos::new(17_366_400_499_999_999),
        17_280_000.5 / 31_536_000.0,
        0
    )]
    #[case::below_whole_day_after_half_year_shock(
        DurationNanos::new(15_854_399_999_999_999),
        0.5,
        0
    )]
    fn test_instrument_greeks_records_the_shocked_market_state(
        #[case] remaining: DurationNanos,
        #[case] time_shock: f64,
        #[case] expiry_in_days: i32,
        #[values(false, true)] use_cached: bool,
    ) {
        let (calculator, option_id, now_ns) = option_calculator_with_time_to_expiry(remaining);

        let mut params = InstrumentGreeksParams::builder()
            .instrument_id(option_id)
            .ts_event(now_ns)
            .cache_greeks(true)
            .vega_time_weight_base(4)
            .build();
        let unshocked = params.calculate(&calculator).unwrap();
        params.cache_greeks = false;
        params.use_cached_greeks = use_cached;
        params.spot_shock = 5.0;
        params.vol_shock = 0.05;
        params.time_to_expiry_shock = time_shock;
        let shocked = params.calculate(&calculator).unwrap();
        let expected = black_scholes_greeks_checked(
            155.05,
            unshocked.interest_rate,
            unshocked.cost_of_carry,
            unshocked.vol + 0.05,
            true,
            149.0,
            unshocked.expiry_in_years - time_shock,
            0.0,
        )
        .unwrap();

        let vega_weight = if expiry_in_days == 0 {
            1.0
        } else {
            (4.0 / f64::from(expiry_in_days)).sqrt()
        };

        // The underlying mid of the 150.00 / 150.10 quote plus the spot shock.
        assert_eq!(scaled(unshocked.underlying_price), 150_050_000_000_000.0);
        assert_eq!(scaled(shocked.underlying_price), 155_050_000_000_000.0);
        assert_eq!(scaled(shocked.vol), scaled(unshocked.vol + 0.05));
        assert_eq!(
            scaled(shocked.expiry_in_years),
            scaled(unshocked.expiry_in_years - time_shock)
        );
        assert_eq!(unshocked.expiry_in_days, remaining.as_days() as i32);
        assert_eq!(shocked.expiry_in_days, expiry_in_days);
        assert_eq!(shocked.vega, expected.vega * vega_weight);
    }

    #[rstest]
    #[case::decimal_day_shock_at_expiry(
        25_920_000_000_000,
        0.3 / 365.0,
        Err(OptionValuationError::InvalidInput("time to expiry"))
    )]
    #[case::decimal_second_shock_before_expiry(
        17_280_000_200_000_001,
        17_280_000.2 / 31_536_000.0,
        Ok((2.0 / 31_536_000_000_000_000.0, 0))
    )]
    #[case::whole_seconds_at_expiry(
        31_536_000_000_000_000,
        1.0,
        Err(OptionValuationError::InvalidInput("time to expiry"))
    )]
    #[case::whole_seconds_before_expiry(
        31_536_000_000_000_001,
        1.0,
        Ok((1.0 / 31_536_000_000_000_000.0, 0))
    )]
    #[case::whole_seconds_two_nanos_before_expiry(
        31_536_000_000_000_002,
        1.0,
        Ok((2.0 / 31_536_000_000_000_000.0, 0))
    )]
    #[case::fractional_seconds_at_expiry(
        31_659_187_500_000_000,
        1.00390625,
        Err(OptionValuationError::InvalidInput("time to expiry"))
    )]
    #[case::fractional_seconds_before_expiry(
        31_659_187_500_000_001,
        1.00390625,
        Ok((1.0 / 31_536_000_000_000_000.0, 0))
    )]
    fn test_instrument_greeks_time_shock_near_expiry(
        #[case] remaining_nanos: u64,
        #[case] time_shock: f64,
        #[case] expected: Result<(f64, i32), OptionValuationError>,
        #[values(false, true)] use_cached: bool,
    ) {
        let remaining = DurationNanos::new(remaining_nanos);
        let (calculator, option_id, now) = option_calculator_with_time_to_expiry(remaining);
        let mut params = InstrumentGreeksParams::builder()
            .instrument_id(option_id)
            .ts_event(now)
            .cache_greeks(use_cached)
            .vega_time_weight_base(4)
            .build();
        params.calculate(&calculator).unwrap();
        params.use_cached_greeks = use_cached;
        params.cache_greeks = false;
        params.time_to_expiry_shock = time_shock;

        let result = params
            .calculate(&calculator)
            .map(|greeks| (greeks.expiry_in_years, greeks.expiry_in_days))
            .map_err(|e| e.downcast::<OptionValuationError>().unwrap());

        assert_eq!(result, expected);
    }

    #[rstest]
    #[case::subday(DurationNanos::from_hours(29), 5.0 / (24.0 * 365.0), 0)]
    #[case::whole_day(DurationNanos::from_days(2), 1.0 / 365.25, 1)]
    fn test_instrument_greeks_time_shock_uses_saved_horizon_for_legacy_greeks(
        #[case] remaining: DurationNanos,
        #[case] time_shock: f64,
        #[case] expiry_in_days: i32,
    ) {
        let (calculator, option_id, now) = option_calculator_with_time_to_expiry(remaining);
        let mut params = InstrumentGreeksParams::builder()
            .instrument_id(option_id)
            .ts_event(now)
            .vega_time_weight_base(4)
            .build();
        let mut cached = params.calculate(&calculator).unwrap();
        let legacy_years = f64::from(cached.expiry_in_days) / 365.25;
        cached.expiry_in_years = legacy_years;
        let shocked_years = legacy_years - time_shock;
        let expected = black_scholes_greeks_checked(
            cached.underlying_price,
            cached.interest_rate,
            cached.cost_of_carry,
            cached.vol,
            cached.is_call,
            cached.strike,
            shocked_years,
            0.0,
        )
        .unwrap();

        let vega_weight = if expiry_in_days == 0 { 1.0 } else { 2.0 };
        calculator.cache.borrow_mut().add_greeks(cached).unwrap();

        params.use_cached_greeks = true;
        params.time_to_expiry_shock = time_shock;
        let shocked = params.calculate(&calculator).unwrap();

        assert_eq!(shocked.expiry_in_years, shocked_years);
        assert_eq!(shocked.expiry_in_days, expiry_in_days);
        assert_eq!(shocked.vega, expected.vega * vega_weight);
    }

    #[rstest]
    fn test_instrument_greeks_cost_of_carry_subtracts_the_flat_dividend_yield() {
        let (calculator, option_id, now_ns) = option_calculator();

        let greeks = calculator
            .instrument_greeks(
                option_id,
                Some(0.05),
                Some(0.02),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(scaled(greeks.interest_rate), 50_000_000_000.0);
        assert_eq!(scaled(greeks.cost_of_carry), 30_000_000_000.0);
    }

    #[rstest]
    fn test_instrument_greeks_cost_of_carry_is_zero_without_a_dividend_yield() {
        let (calculator, option_id, now_ns) = option_calculator();

        let greeks = calculator
            .instrument_greeks(
                option_id,
                Some(0.05),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(scaled(greeks.cost_of_carry), 0.0);
    }

    #[rstest]
    fn test_instrument_greeks_reports_the_option_kind() {
        let now = utc_timestamp(2025, 3, 8, 12, 0, 0);
        let expiry = now + jiff::SignedDuration::from_hours(24 * 30);
        let now_ns = UnixNanos::from(now);
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let mut put = option_with_expiration("AAPL250417P00150000.OPRA", UnixNanos::from(expiry));
        put.option_kind = OptionKind::Put;
        let put_id = put.id();
        let cache = setup_cache_with_option_and_quotes(put, underlying_id, now_ns);
        cache
            .borrow_mut()
            .add_quote(QuoteTick::new(
                put_id,
                Price::from("10.50"),
                Price::from("10.60"),
                Quantity::from(100),
                Quantity::from(100),
                now_ns,
                now_ns,
            ))
            .unwrap();
        let calculator = GreeksCalculator::new(cache, Rc::new(RefCell::new(VirtualClock::new())));

        let greeks = option_greeks_with_shocks(&calculator, put_id, now_ns, None, None, None);

        assert!(!greeks.is_call);
    }

    /// Builds a calculator over a single equity quote, for the `instrument_greeks` paths that
    /// price a non-option instrument.
    fn equity_calculator() -> (GreeksCalculator, InstrumentId, UnixNanos) {
        let now_ns = UnixNanos::from(utc_timestamp(2025, 3, 8, 12, 0, 0));
        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        let equity = equity_aapl_opra();
        let equity_id = equity.id();
        cache
            .borrow_mut()
            .add_instrument(InstrumentAny::Equity(equity))
            .unwrap();
        cache
            .borrow_mut()
            .add_quote(QuoteTick::new(
                equity_id,
                Price::from("150.00"),
                Price::from("150.10"),
                Quantity::from(100),
                Quantity::from(100),
                now_ns,
                now_ns,
            ))
            .unwrap();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        (GreeksCalculator::new(cache, clock), equity_id, now_ns)
    }

    #[rstest]
    fn test_instrument_greeks_for_a_non_option_shocks_the_spot_and_prices_the_position() {
        let (calculator, equity_id, now_ns) = equity_calculator();
        let instrument = calculator
            .cache
            .borrow()
            .instrument(&equity_id)
            .cloned()
            .unwrap();
        let position = position_from_fill(
            &instrument,
            "P-EQUITY-1",
            "O-EQUITY-1",
            "T-EQUITY-1",
            OrderSide::Buy,
            10,
            "140.00",
        );

        let greeks = calculator
            .instrument_greeks(
                equity_id,
                None,
                None,
                Some(5.0),
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                Some(position),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        // Underlying mid 150.05 plus the 5.00 spot shock, less the 140.00 open price.
        assert_eq!(scaled(greeks.pnl), 15_050_000_000_000.0);
        assert_eq!(scaled(greeks.price), 15_050_000_000_000.0);
    }

    #[rstest]
    fn test_instrument_greeks_for_a_non_option_scales_percent_delta_by_the_shocked_spot() {
        let (calculator, equity_id, now_ns) = equity_calculator();

        let greeks = calculator
            .instrument_greeks(
                equity_id,
                None,
                None,
                Some(5.0),
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                Some(true),
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        // Percent delta scales the unit delta by the shocked spot of 150.05 + 5.00.
        assert_eq!(scaled(greeks.delta), 1_550_500_000_000.0);
    }

    #[rstest]
    fn test_instrument_greeks_cost_of_carry_prefers_the_dividend_curve_over_the_flat_yield() {
        let (calculator, option_id, now_ns) = option_calculator();
        calculator
            .cache
            .borrow_mut()
            .add_yield_curve(YieldCurve::new(
                "AAPL.OPRA".to_string(),
                vec![0.0, 5.0, 10.0],
                vec![0.02, 0.02, 0.02],
                now_ns,
                now_ns,
            ))
            .unwrap();

        let greeks = calculator
            .instrument_greeks(
                option_id,
                Some(0.05),
                Some(0.04),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(scaled(greeks.interest_rate), 50_000_000_000.0);
        assert_eq!(
            scaled(greeks.cost_of_carry),
            30_000_000_000.0,
            "the dividend curve must take precedence over the flat dividend yield"
        );
    }

    /// Scales a Greek to picounits so exact expectations avoid raw float equality.
    fn scaled(value: f64) -> f64 {
        (value * 1e12).round()
    }

    #[rstest]
    fn test_modify_greeks_reprices_the_index_when_the_underlying_is_shocked() {
        let calculator = create_test_calculator();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let mut beta_weights = HashMap::new();
        beta_weights.insert(underlying_id, 0.5);

        let (delta, gamma, vega) = calculator
            .modify_greeks(
                1.0,
                2.0,
                underlying_id,
                165.0,
                150.0,
                false,
                None,
                Some(&beta_weights),
                3.0,
                0.30,
                0,
                None,
                0.0,
                None,
                None,
                Some(200.0),
                None,
            )
            .unwrap();

        // Index moves to 200 + (1 / 0.5) * (200 / 150) * (165 - 150) = 240, so the delta
        // multiplier is 0.5 * 165 / 240.
        assert_eq!(scaled(delta), 343_750_000_000.0);
        assert_eq!(scaled(gamma), 236_328_125_000.0);
        assert_eq!(scaled(vega), 3_000_000_000_000.0);
    }

    #[rstest]
    fn test_modify_greeks_reprices_the_vol_index_when_the_vol_is_shocked() {
        let calculator = create_test_calculator();
        let underlying_id = InstrumentId::from("AAPL.OPRA");
        let mut vol_beta_weights = HashMap::new();
        vol_beta_weights.insert(underlying_id, 0.75);

        let (delta, gamma, vega) = calculator
            .modify_greeks(
                1.0,
                2.0,
                underlying_id,
                150.0,
                150.0,
                false,
                None,
                None,
                2.0,
                0.35,
                0,
                None,
                0.30,
                None,
                Some(&vol_beta_weights),
                None,
                Some(25.0),
            )
            .unwrap();

        assert_eq!(scaled(delta), 1_000_000_000_000.0);
        assert_eq!(scaled(gamma), 2_000_000_000_000.0);
        assert_eq!(scaled(vega), 1_718_181_818_182.0);
    }

    #[rstest]
    fn test_modify_greeks_uses_the_shocked_vol_as_the_baseline_when_unshocked_vol_is_zero() {
        let calculator = create_test_calculator();

        let (_, _, vega) = calculator
            .modify_greeks(
                1.0,
                2.0,
                InstrumentId::from("AAPL.OPRA"),
                150.0,
                150.0,
                false,
                None,
                None,
                2.0,
                0.40,
                0,
                None,
                0.0,
                None,
                None,
                None,
                Some(25.0),
            )
            .unwrap();

        // A zero unshocked vol means no vol shock, so vega only rescales by 0.40 / 0.25.
        assert_eq!(scaled(vega), 3_200_000_000_000.0);
    }

    #[rstest]
    fn test_modify_greeks_leaves_vega_untouched_for_a_zero_vol_index() {
        let calculator = create_test_calculator();

        let (_, _, vega) = calculator
            .modify_greeks(
                1.0,
                2.0,
                InstrumentId::from("AAPL.OPRA"),
                150.0,
                150.0,
                false,
                None,
                None,
                2.0,
                0.40,
                0,
                None,
                0.0,
                None,
                None,
                None,
                Some(0.0),
            )
            .unwrap();

        assert_eq!(scaled(vega), 2_000_000_000_000.0);
    }

    #[rstest]
    fn test_modify_greeks_percent_scaling_falls_back_to_the_underlying_and_vol() {
        let calculator = create_test_calculator();

        let (delta, gamma, vega) = calculator
            .modify_greeks(
                1.0,
                2.0,
                InstrumentId::from("AAPL.OPRA"),
                150.0,
                150.0,
                true,
                None,
                None,
                2.0,
                0.30,
                0,
                None,
                0.0,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(scaled(delta), 1_500_000_000_000.0);
        assert_eq!(scaled(gamma), 4_500_000_000_000.0);
        assert_eq!(scaled(vega), 6_000_000_000.0);
    }

    #[rstest]
    fn test_modify_greeks_applies_vega_time_weighting() {
        let calculator = create_test_calculator();

        let (_, _, vega) = calculator
            .modify_greeks(
                1.0,
                2.0,
                InstrumentId::from("AAPL.OPRA"),
                150.0,
                150.0,
                false,
                None,
                None,
                2.0,
                0.30,
                120,
                Some(30),
                0.0,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        // sqrt(30 / 120) = 0.5
        assert_eq!(scaled(vega), 1_000_000_000_000.0);
    }

    #[rstest]
    fn test_modify_greeks_skips_vega_time_weighting_without_days_to_expiry() {
        let calculator = create_test_calculator();

        let (_, _, vega) = calculator
            .modify_greeks(
                1.0,
                2.0,
                InstrumentId::from("AAPL.OPRA"),
                150.0,
                150.0,
                false,
                None,
                None,
                2.0,
                0.30,
                0,
                Some(30),
                0.0,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(scaled(vega), 2_000_000_000_000.0);
    }

    const SPREAD_CALL_ID: &str = "ESH4C150.GLBX";
    const SPREAD_PUT_ID: &str = "ESH4P150.GLBX";
    const SPREAD_REFERENCE_ID: &str = "ESM4.GLBX";
    const SPREAD_UNDERLYING_ID: &str = "ESH4.GLBX";

    fn spread_now_ns() -> UnixNanos {
        UnixNanos::from(utc_timestamp(2024, 2, 14, 16, 0, 0))
    }

    fn spread_expiry_ns() -> UnixNanos {
        UnixNanos::from(utc_timestamp(2024, 3, 15, 16, 0, 0))
    }

    fn spread_call() -> OptionContract {
        future_option_with_expiration(
            SPREAD_CALL_ID,
            "ESH4C150",
            "ESH4",
            OptionKind::Call,
            "150.00",
            spread_expiry_ns(),
        )
    }

    fn spread_put() -> OptionContract {
        future_option_with_expiration(
            SPREAD_PUT_ID,
            "ESH4P150",
            "ESH4",
            OptionKind::Put,
            "150.00",
            spread_expiry_ns(),
        )
    }

    fn spread_reference_future() -> FuturesContract {
        future_with_expiration(SPREAD_REFERENCE_ID, "ESM4", spread_expiry_ns())
    }

    fn spread_quote(instrument_id: InstrumentId, price: &str) -> QuoteTick {
        let price = Price::from(price);

        QuoteTick::new(
            instrument_id,
            price,
            price,
            Quantity::from(100),
            Quantity::from(100),
            spread_now_ns(),
            spread_now_ns(),
        )
    }

    /// Builds a calculator over exactly the supplied instruments and quotes.
    ///
    /// Each `cache_futures_spread` error test drops or replaces one entry relative to
    /// [`spread_instruments`] and [`spread_quotes`], so the resulting failure isolates a
    /// single validation branch.
    fn spread_calculator(
        instruments: Vec<InstrumentAny>,
        quotes: Vec<QuoteTick>,
    ) -> GreeksCalculator {
        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        for instrument in instruments {
            cache.borrow_mut().add_instrument(instrument).unwrap();
        }

        for quote in quotes {
            cache.borrow_mut().add_quote(quote).unwrap();
        }

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(spread_now_ns());

        GreeksCalculator::new(cache, clock)
    }

    fn spread_instruments() -> Vec<InstrumentAny> {
        vec![
            InstrumentAny::OptionContract(spread_call()),
            InstrumentAny::OptionContract(spread_put()),
            InstrumentAny::FuturesContract(spread_reference_future()),
        ]
    }

    fn spread_quotes() -> Vec<QuoteTick> {
        vec![
            spread_quote(InstrumentId::from(SPREAD_CALL_ID), "8.50"),
            spread_quote(InstrumentId::from(SPREAD_PUT_ID), "3.33"),
            spread_quote(InstrumentId::from(SPREAD_REFERENCE_ID), "155.00"),
        ]
    }

    #[rstest]
    #[case::one_hour(3_600_000_000_000, 1.0)]
    #[case::one_day(86_400_000_000_000, 1.0)]
    #[case::forty_seven_hours(169_200_000_000_000, 1.0)]
    // Make the one-nanosecond rate adjustment observable at the futures price precision
    #[case::one_nanosecond(1, 1.0e15)]
    fn test_implied_future_uses_fractional_expiry(
        #[case] remaining_ns: u64,
        #[case] rate_scale: f64,
    ) {
        let now = spread_now_ns();
        let expiration = now + DurationNanos::new(remaining_ns);
        let mut call = spread_call();
        let mut put = spread_put();
        call.expiration_ns = expiration;
        put.expiration_ns = expiration;
        let call_id = call.id();
        let put_id = put.id();
        let reference = spread_reference_future();
        let reference_id = reference.id();
        let call = call.into_any();
        let calculator = spread_calculator(
            vec![call.clone(), put.into_any(), reference.clone().into_any()],
            spread_quotes(),
        );

        let curve = YieldCurve::new(
            "USD".to_string(),
            vec![0.0, 0.002, 0.006],
            vec![0.1 * rate_scale, 0.2 * rate_scale, 0.4 * rate_scale],
            now,
            now,
        );

        calculator
            .cache
            .borrow_mut()
            .add_yield_curve(curve.clone())
            .unwrap();

        let price = calculator
            .calculate_implied_future_price(&call, Currency::USD(), 8.50, 3.33)
            .unwrap();
        let cached_price = calculator
            .cache_futures_spread(call_id, put_id, reference_id)
            .unwrap();
        let years = remaining_ns as f64 / 31_536_000_000_000_000.0;
        let expected = 150.0 + (curve.get_rate(years) * years).exp() * (8.50 - 3.33);

        assert_eq!(price, expected);
        assert_eq!(cached_price, reference.make_price(expected));
    }

    #[rstest]
    #[case::at_expiry(0)]
    #[case::after_expiry(1)]
    fn test_cache_futures_spread_rejects_expired_pair(#[case] elapsed_ns: u64) {
        let expiration = spread_now_ns() - DurationNanos::new(elapsed_ns);
        let mut call = spread_call();
        let mut put = spread_put();
        call.expiration_ns = expiration;
        put.expiration_ns = expiration;
        let call_id = call.id();
        let put_id = put.id();
        let reference = spread_reference_future();
        let reference_id = reference.id();
        let calculator = spread_calculator(
            vec![call.into_any(), put.into_any(), reference.into_any()],
            spread_quotes(),
        );

        let error = calculator
            .cache_futures_spread(call_id, put_id, reference_id)
            .unwrap_err();

        assert_eq!(
            error.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::Expired(call_id))
        );
        assert!(calculator.cached_futures_spreads.borrow().is_empty());
    }

    fn cache_spread_error(instruments: Vec<InstrumentAny>, quotes: Vec<QuoteTick>) -> String {
        spread_calculator(instruments, quotes)
            .cache_futures_spread(
                InstrumentId::from(SPREAD_CALL_ID),
                InstrumentId::from(SPREAD_PUT_ID),
                InstrumentId::from(SPREAD_REFERENCE_ID),
            )
            .unwrap_err()
            .to_string()
    }

    #[rstest]
    #[case::call_exact(Some(OptionKind::Call))]
    #[case::put_exact(Some(OptionKind::Put))]
    #[case::legacy_cross_venue(None)]
    fn test_cache_futures_spread_resolves_cross_venue_underlying(
        #[case] explicit_leg: Option<OptionKind>,
    ) {
        let underlying = future_with_expiration("ESH4.XCME", "ESH4", spread_expiry_ns());
        let underlying_id = underlying.id();
        let mut call = spread_call();
        let mut put = spread_put();

        match explicit_leg {
            Some(OptionKind::Call) => call.underlying_instrument_id = Some(underlying_id),
            Some(OptionKind::Put) => put.underlying_instrument_id = Some(underlying_id),
            None => put.id = InstrumentId::from("ESH4P150.XCME"),
        }

        let call_id = call.id();
        let put_id = put.id();
        let reference = spread_reference_future();
        let reference_id = reference.id();
        let quotes = vec![
            spread_quote(call_id, "8.50"),
            spread_quote(put_id, "3.33"),
            spread_quote(reference_id, "155.00"),
        ];
        let calculator = spread_calculator(
            vec![
                call.into_any(),
                put.into_any(),
                underlying.into_any(),
                reference.into_any(),
            ],
            quotes,
        );

        let price = calculator
            .cache_futures_spread(call_id, put_id, reference_id)
            .unwrap();

        assert_eq!(price, Price::from("155.19"));
        assert_eq!(
            calculator.get_cached_futures_spread_price(underlying_id),
            Some(price)
        );
    }

    #[rstest]
    #[case::usd(Currency::USD(), 0.23)]
    #[case::btc(Currency::BTC(), 0.61)]
    fn test_greeks_and_implied_future_use_strike_currency_and_unit_prices(
        #[case] currency: Currency,
        #[case] rate: f64,
    ) {
        let now = spread_now_ns();
        let underlying_id = InstrumentId::from("ESH4.XCME");
        let mut call = spread_call();
        let mut put = spread_put();
        for option in [&mut call, &mut put] {
            option.underlying_instrument_id = Some(underlying_id);
            option.strike_currency = currency;
            option.quote_currency = currency;
            option.settlement_currency = currency;
            option.multiplier = Quantity::from(25);
        }

        let mut reference = spread_reference_future();
        reference.currency = currency;
        let call_id = call.id();
        let put_id = put.id();
        let reference_id = reference.id();
        let instruments = vec![call.into_any(), put.into_any(), reference.into_any()];
        let mut quotes = spread_quotes();
        quotes.push(spread_quote(underlying_id, "999.00"));
        let calculator = spread_calculator(instruments, quotes);
        for (name, value) in [("USD", 0.23), ("BTC", 0.61)] {
            calculator
                .cache
                .borrow_mut()
                .add_yield_curve(YieldCurve::new(
                    name.to_string(),
                    vec![0.0],
                    vec![value],
                    now,
                    now,
                ))
                .unwrap();
        }

        let implied = calculator
            .cache_futures_spread(call_id, put_id, reference_id)
            .unwrap();
        let greeks = InstrumentGreeksParams::builder()
            .instrument_id(call_id)
            .ts_event(now)
            .flat_interest_rate(0.01)
            .build()
            .calculate(&calculator)
            .unwrap();
        let portfolio = greeks.to_portfolio_greeks();
        let years = 30.0 / 365.0;
        let expected = 150.0 + (rate * years).exp() * (8.50 - 3.33);
        let expected = spread_reference_future().make_price(expected);
        let unit = imply_vol_and_greeks_checked(
            expected.as_f64(),
            rate,
            0.0,
            true,
            150.0,
            years,
            8.50,
            0.0,
            None,
        )
        .unwrap();

        assert_eq!(implied, expected);
        assert_eq!(
            calculator.get_cached_futures_spread_price(underlying_id),
            Some(expected)
        );
        assert_eq!(greeks.interest_rate, rate);
        assert_eq!(greeks.underlying_price, expected.as_f64());
        assert_eq!(greeks.multiplier, 25.0);
        assert_eq!(greeks.price, unit.price);
        assert_eq!(
            greeks.greeks,
            OptionGreekValues {
                delta: unit.delta,
                gamma: unit.gamma,
                vega: unit.vega,
                theta: unit.theta,
                rho: unit.rho,
            }
        );
        assert_eq!(portfolio.price, unit.price * 25.0);
        assert_eq!(portfolio.greeks, greeks.greeks * 25.0);
    }

    #[rstest]
    #[case::put_premium(true, "premium and strike currencies differ")]
    #[case::reference_currency(false, "price currency differs from option strike currency")]
    fn test_cache_futures_spread_rejects_incompatible_price_currencies(
        #[case] put_premium: bool,
        #[case] reason: &'static str,
    ) {
        let call = spread_call();
        let mut put = spread_put();
        let mut reference = spread_reference_future();

        let offending_id = if put_premium {
            put.quote_currency = Currency::BTC();
            put.id()
        } else {
            reference.currency = Currency::BTC();
            reference.id()
        };

        let calculator = spread_calculator(
            vec![call.into_any(), put.into_any(), reference.into_any()],
            spread_quotes(),
        );

        let error = calculator
            .cache_futures_spread(
                InstrumentId::from(SPREAD_CALL_ID),
                InstrumentId::from(SPREAD_PUT_ID),
                InstrumentId::from(SPREAD_REFERENCE_ID),
            )
            .unwrap_err();

        assert_eq!(
            error.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::UnsupportedConvention(
                offending_id,
                reason
            ))
        );
        assert!(calculator.cached_futures_spreads.borrow().is_empty());
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_call_instrument_missing() {
        let instruments = vec![
            InstrumentAny::OptionContract(spread_put()),
            InstrumentAny::FuturesContract(spread_reference_future()),
        ];

        assert_eq!(
            cache_spread_error(instruments, spread_quotes()),
            "Cannot cache futures spread: missing option instrument ESH4C150.GLBX"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_put_instrument_missing() {
        let instruments = vec![
            InstrumentAny::OptionContract(spread_call()),
            InstrumentAny::FuturesContract(spread_reference_future()),
        ];

        assert_eq!(
            cache_spread_error(instruments, spread_quotes()),
            "Cannot cache futures spread: missing option instrument ESH4P150.GLBX"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_reference_future_instrument_missing() {
        let instruments = vec![
            InstrumentAny::OptionContract(spread_call()),
            InstrumentAny::OptionContract(spread_put()),
        ];

        assert_eq!(
            cache_spread_error(instruments, spread_quotes()),
            "Cannot cache futures spread: no reference futures instrument for ESM4.GLBX"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_call_leg_is_not_an_option() {
        let non_option = future_with_expiration(SPREAD_CALL_ID, "ESH4", spread_expiry_ns());
        let instruments = vec![
            InstrumentAny::FuturesContract(non_option),
            InstrumentAny::OptionContract(spread_put()),
            InstrumentAny::FuturesContract(spread_reference_future()),
        ];

        assert_eq!(
            cache_spread_error(instruments, spread_quotes()),
            "Cannot cache futures spread: non-option instruments provided \
             call_instrument_id=ESH4C150.GLBX put_instrument_id=ESH4P150.GLBX"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_legs_are_not_a_call_put_pair() {
        let second_put = future_option_with_expiration(
            SPREAD_CALL_ID,
            "ESH4P150",
            "ESH4",
            OptionKind::Put,
            "150.00",
            spread_expiry_ns(),
        );
        let instruments = vec![
            InstrumentAny::OptionContract(second_put),
            InstrumentAny::OptionContract(spread_put()),
            InstrumentAny::FuturesContract(spread_reference_future()),
        ];

        assert_eq!(
            cache_spread_error(instruments, spread_quotes()),
            "Cannot cache futures spread: expected call/put pair \
             call_instrument_id=ESH4C150.GLBX put_instrument_id=ESH4P150.GLBX"
        );
    }

    #[rstest]
    #[case::legacy_symbols(false)]
    #[case::explicit_ids(true)]
    fn test_cache_futures_spread_errors_when_underlyings_differ(#[case] explicit: bool) {
        let mut call = spread_call();
        let mut put = spread_put();

        if explicit {
            call.underlying_instrument_id = Some(InstrumentId::from("ESH4.XCME"));
            put.underlying_instrument_id = Some(InstrumentId::from(SPREAD_UNDERLYING_ID));
        } else {
            put.underlying = Ustr::from("ESM4");
        }

        let instruments = vec![
            call.into_any(),
            put.into_any(),
            InstrumentAny::FuturesContract(spread_reference_future()),
        ];

        assert_eq!(
            cache_spread_error(instruments, spread_quotes()),
            "Cannot cache futures spread: option underlyings differ \
             call_instrument_id=ESH4C150.GLBX put_instrument_id=ESH4P150.GLBX"
        );
    }

    #[rstest]
    #[case::different_currency_future(true, "price currency differs from option strike currency")]
    #[case::same_currency_equity(false, "reference instrument is not a futures contract")]
    fn test_cached_futures_spread_rejects_incompatible_reference(
        #[case] is_future: bool,
        #[case] reason: &'static str,
    ) {
        let call_id = InstrumentId::from(SPREAD_CALL_ID);
        let put_id = InstrumentId::from(SPREAD_PUT_ID);
        let reference_id = InstrumentId::from(SPREAD_REFERENCE_ID);
        let underlying_id = InstrumentId::from(SPREAD_UNDERLYING_ID);
        let calculator = spread_calculator(spread_instruments(), spread_quotes());
        calculator
            .cache_futures_spread(call_id, put_id, reference_id)
            .unwrap();
        let before = calculator.get_cached_futures_spread_price(underlying_id);

        let reference = if is_future {
            let mut future = spread_reference_future();
            future.currency = Currency::BTC();
            future.into_any()
        } else {
            equity_with_id(SPREAD_REFERENCE_ID).into_any()
        };

        calculator
            .cache
            .borrow_mut()
            .add_instrument(reference)
            .unwrap();

        let after = calculator.get_cached_futures_spread_price(underlying_id);
        let error = InstrumentGreeksParams::builder()
            .instrument_id(call_id)
            .ts_event(spread_now_ns())
            .build()
            .calculate(&calculator)
            .unwrap_err();
        let new_spread_error = calculator
            .cache_futures_spread(call_id, put_id, reference_id)
            .unwrap_err();
        let expected_error = OptionValuationError::UnsupportedConvention(reference_id, reason);

        assert_eq!(before, Some(Price::from("155.19")));
        assert_eq!(after, None);
        assert_eq!(
            error.downcast_ref::<OptionValuationError>(),
            Some(&expected_error)
        );
        assert_eq!(
            new_spread_error.downcast_ref::<OptionValuationError>(),
            Some(&expected_error)
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_strike_prices_differ() {
        let mismatched_put = future_option_with_expiration(
            SPREAD_PUT_ID,
            "ESH4P155",
            "ESH4",
            OptionKind::Put,
            "155.00",
            spread_expiry_ns(),
        );
        let instruments = vec![
            InstrumentAny::OptionContract(spread_call()),
            InstrumentAny::OptionContract(mismatched_put),
            InstrumentAny::FuturesContract(spread_reference_future()),
        ];

        assert_eq!(
            cache_spread_error(instruments, spread_quotes()),
            "Cannot cache futures spread: strike prices differ \
             call_instrument_id=ESH4C150.GLBX put_instrument_id=ESH4P150.GLBX"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_expirations_differ() {
        let mismatched_put = future_option_with_expiration(
            SPREAD_PUT_ID,
            "ESH4P150",
            "ESH4",
            OptionKind::Put,
            "150.00",
            UnixNanos::from(utc_timestamp(2024, 6, 21, 16, 0, 0)),
        );
        let instruments = vec![
            InstrumentAny::OptionContract(spread_call()),
            InstrumentAny::OptionContract(mismatched_put),
            InstrumentAny::FuturesContract(spread_reference_future()),
        ];

        assert_eq!(
            cache_spread_error(instruments, spread_quotes()),
            "Cannot cache futures spread: expiration dates differ \
             call_instrument_id=ESH4C150.GLBX put_instrument_id=ESH4P150.GLBX"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_reference_future_price_missing() {
        let quotes = vec![
            spread_quote(InstrumentId::from(SPREAD_CALL_ID), "8.50"),
            spread_quote(InstrumentId::from(SPREAD_PUT_ID), "3.33"),
        ];

        assert_eq!(
            cache_spread_error(spread_instruments(), quotes),
            "Cannot cache futures spread: no reference futures price for ESM4.GLBX"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_call_price_missing() {
        let quotes = vec![
            spread_quote(InstrumentId::from(SPREAD_PUT_ID), "3.33"),
            spread_quote(InstrumentId::from(SPREAD_REFERENCE_ID), "155.00"),
        ];

        assert_eq!(
            cache_spread_error(spread_instruments(), quotes),
            "Cannot cache futures spread: missing option price for ESH4C150.GLBX"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_put_price_missing() {
        let quotes = vec![
            spread_quote(InstrumentId::from(SPREAD_CALL_ID), "8.50"),
            spread_quote(InstrumentId::from(SPREAD_REFERENCE_ID), "155.00"),
        ];

        assert_eq!(
            cache_spread_error(spread_instruments(), quotes),
            "Cannot cache futures spread: missing option price for ESH4P150.GLBX"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_errors_when_cached_underlying_is_not_a_future() {
        let underlying_equity = Equity::builder()
            .instrument_id(InstrumentId::from(SPREAD_UNDERLYING_ID))
            .raw_symbol(Symbol::from("ESH4"))
            .currency(Currency::from("USD"))
            .price_precision(2)
            .price_increment(Price::from("0.01"))
            .ts_event(UnixNanos::default())
            .ts_init(UnixNanos::default())
            .build()
            .unwrap();

        let mut instruments = spread_instruments();
        instruments.push(InstrumentAny::Equity(underlying_equity));

        assert_eq!(
            cache_spread_error(instruments, spread_quotes()),
            "Cannot cache futures spread: underlying ESH4.GLBX is not a futures contract"
        );
    }

    #[rstest]
    fn test_cache_futures_spread_leaves_no_entry_when_validation_fails() {
        let calculator = spread_calculator(
            vec![
                InstrumentAny::OptionContract(spread_call()),
                InstrumentAny::OptionContract(spread_put()),
            ],
            spread_quotes(),
        );

        calculator
            .cache_futures_spread(
                InstrumentId::from(SPREAD_CALL_ID),
                InstrumentId::from(SPREAD_PUT_ID),
                InstrumentId::from(SPREAD_REFERENCE_ID),
            )
            .unwrap_err();

        assert_eq!(
            calculator.get_cached_futures_spread_price(InstrumentId::from(SPREAD_UNDERLYING_ID)),
            None
        );
    }

    #[rstest]
    #[case::usable_spread(false)]
    #[case::incompatible_spread(true)]
    fn test_instrument_greeks_keeps_same_venue_spread_key(#[case] replace_reference: bool) {
        let future = future_with_expiration("ESH4.XCME", "ESH4", spread_expiry_ns());
        let mut quotes = spread_quotes();
        quotes.push(spread_quote(future.id(), "157.00"));
        let mut instruments = spread_instruments();
        instruments.push(future.into_any());
        let calculator = spread_calculator(instruments, quotes);
        calculator
            .cache_futures_spread(
                InstrumentId::from(SPREAD_CALL_ID),
                InstrumentId::from(SPREAD_PUT_ID),
                InstrumentId::from(SPREAD_REFERENCE_ID),
            )
            .unwrap();

        if replace_reference {
            calculator
                .cache
                .borrow_mut()
                .add_instrument(equity_with_id(SPREAD_REFERENCE_ID).into_any())
                .unwrap();
        }

        let result = InstrumentGreeksParams::builder()
            .instrument_id(InstrumentId::from(SPREAD_CALL_ID))
            .ts_event(spread_now_ns())
            .build()
            .calculate(&calculator);

        if replace_reference {
            assert_eq!(
                result.unwrap_err().downcast_ref::<OptionValuationError>(),
                Some(&OptionValuationError::UnsupportedConvention(
                    InstrumentId::from(SPREAD_REFERENCE_ID),
                    "reference instrument is not a futures contract",
                ))
            );
        } else {
            assert_eq!(result.unwrap().underlying_price, 155.19);
        }
    }

    #[rstest]
    fn test_cached_greeks_shock_works_after_spread_reference_is_purged() {
        let mut instruments = spread_instruments();

        for id in ["ESH4.XCME", "ESH4.XCBT"] {
            let future = future_with_expiration(id, "ESH4", spread_expiry_ns());
            instruments.push(future.into_any());
        }

        let calculator = spread_calculator(instruments, spread_quotes());
        let call_id = InstrumentId::from(SPREAD_CALL_ID);
        let reference_id = InstrumentId::from(SPREAD_REFERENCE_ID);
        calculator
            .cache_futures_spread(call_id, InstrumentId::from(SPREAD_PUT_ID), reference_id)
            .unwrap();
        let original = InstrumentGreeksParams::builder()
            .instrument_id(call_id)
            .ts_event(spread_now_ns())
            .cache_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap();
        calculator.cache.borrow_mut().purge_instrument(reference_id);

        let shocked = InstrumentGreeksParams::builder()
            .instrument_id(call_id)
            .ts_event(spread_now_ns())
            .use_cached_greeks(true)
            .spot_shock(1.0)
            .build()
            .calculate(&calculator)
            .unwrap();

        assert_eq!(original.underlying_price, 155.19);
        assert_eq!(shocked.underlying_price, 156.19);
        assert_eq!(shocked.vol, original.vol);
    }

    #[rstest]
    fn test_get_cached_futures_spread_price_returns_none_for_unknown_underlying() {
        let calculator = spread_calculator(spread_instruments(), spread_quotes());

        assert_eq!(
            calculator.get_cached_futures_spread_price(InstrumentId::from("CLZ4.NYMEX")),
            None
        );
    }

    #[rstest]
    #[case::different_currency_future(true)]
    #[case::same_currency_equity(false)]
    fn test_get_cached_futures_spread_price_rejects_incompatible_underlying(
        #[case] is_future: bool,
    ) {
        let underlying_id = InstrumentId::from(SPREAD_UNDERLYING_ID);
        let calculator = spread_calculator(spread_instruments(), spread_quotes());
        calculator
            .cache_futures_spread(
                InstrumentId::from(SPREAD_CALL_ID),
                InstrumentId::from(SPREAD_PUT_ID),
                InstrumentId::from(SPREAD_REFERENCE_ID),
            )
            .unwrap();
        let before = calculator.get_cached_futures_spread_price(underlying_id);

        let underlying = if is_future {
            let mut future =
                future_with_expiration(SPREAD_UNDERLYING_ID, "ESH4", spread_expiry_ns());
            future.currency = Currency::EUR();
            future.into_any()
        } else {
            equity_with_id(SPREAD_UNDERLYING_ID).into_any()
        };

        calculator
            .cache
            .borrow_mut()
            .add_instrument(underlying)
            .unwrap();
        let after = calculator.get_cached_futures_spread_price(underlying_id);

        assert_eq!(before, Some(Price::from("155.19")));
        assert_eq!(after, None);
    }

    #[cfg(feature = "defi")]
    #[rstest]
    fn test_instrument_greeks_converts_mid_of_max_float_precision_quote() {
        let now = utc_timestamp(2025, 3, 8, 12, 0, 0);
        let now_ns = UnixNanos::from(now);
        let expiry_ns = UnixNanos::from(now + jiff::SignedDuration::from_hours(24 * 30));
        let future = future_with_expiration("ES.GLBX", "ES", expiry_ns);
        let instrument = InstrumentAny::FuturesContract(future.clone());
        let cache = Rc::new(RefCell::new(Cache::new(None, None)));
        cache
            .borrow_mut()
            .add_instrument(instrument.clone())
            .unwrap();

        let quote = QuoteTick::new(
            future.id(),
            Price::from("100.0000000000000000"),
            Price::from("100.0000000000000001"),
            Quantity::from(1),
            Quantity::from(1),
            now_ns,
            now_ns,
        );

        cache.borrow_mut().add_quote(quote).unwrap();
        let position =
            position_from_fill(&instrument, "P-1", "O-1", "T-1", OrderSide::Buy, 1, "99.00");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(cache, clock);

        let greeks = calculator
            .instrument_greeks(
                future.id(),
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                None,
                Some(now_ns),
                Some(position),
                None,
                None,
                None,
                None,
                None,
                None,
            )
            .unwrap();

        assert_eq!(greeks.delta, 1.0);
        assert_eq!(greeks.pnl, 1.0);
        assert_eq!(greeks.price, 1.0);
    }

    #[rstest]
    #[case(false, -1)]
    #[case(false, 0)]
    #[case(true, -1)]
    #[case(true, 0)]
    fn test_instrument_greeks_rejects_expired_options_before_cached_return(
        #[case] cached: bool,
        #[case] offset_ns: i64,
        #[values(false, true)] clock_default: bool,
    ) {
        let now_ns = UnixNanos::from(1_000_000_000);
        let expiry_ns = UnixNanos::from((1_000_000_000_i64 + offset_ns) as u64);
        let option = option_with_expiration("AAPL250417C00150000.OPRA", expiry_ns);
        let id = option.id();
        let calculator = calculator_with_option_and_equities(option, &[]);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(now_ns);
        let calculator = GreeksCalculator::new(calculator.cache, clock);

        if cached {
            let mut data = GreeksData::from_delta(id, 0.5, 100.0, now_ns);
            data.underlying_price = 150.0;
            data.strike = 150.0;
            data.vol = 0.2;
            data.expiry_in_years = 1.0;
            calculator.cache.borrow_mut().add_greeks(data).unwrap();
        }

        let mut params = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now_ns)
            .use_cached_greeks(cached)
            .build();

        if clock_default {
            params.ts_event = None;
        }

        let result = params.calculate(&calculator).unwrap_err();
        assert_eq!(
            result.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::Expired(id))
        );
    }

    #[rstest]
    #[case(InstrumentAny::OptionSpread(option_spread()))]
    #[case(InstrumentAny::CryptoOptionSpread(crypto_option_spread_btc_deribit()))]
    fn test_instrument_greeks_rejects_option_spreads(#[case] instrument: InstrumentAny) {
        let id = instrument.id();
        let calculator = create_test_calculator();
        calculator
            .cache
            .borrow_mut()
            .add_instrument(instrument)
            .unwrap();
        let result = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .build()
            .calculate(&calculator)
            .unwrap_err();
        assert_eq!(
            result.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::UnsupportedSpread(id))
        );
    }

    #[rstest]
    #[case::coin_premium(
        Currency::BTC(),
        Currency::BTC(),
        true,
        false,
        0.0,
        "premium and strike currencies differ"
    )]
    #[case::cached_coin_premium(
        Currency::BTC(),
        Currency::BTC(),
        true,
        true,
        0.0,
        "premium and strike currencies differ"
    )]
    #[case::shocked_cached_coin_premium(
        Currency::BTC(),
        Currency::BTC(),
        true,
        true,
        1.0,
        "premium and strike currencies differ"
    )]
    #[case::coin_settlement(
        Currency::USD(),
        Currency::BTC(),
        false,
        false,
        0.0,
        "settlement and strike currencies differ"
    )]
    #[case::inverse(
        Currency::USD(),
        Currency::USD(),
        true,
        false,
        0.0,
        "inverse option pricing"
    )]
    #[case::stablecoin_premium(
        Currency::USDC(),
        Currency::USDC(),
        false,
        false,
        0.0,
        "premium and strike currencies differ"
    )]
    fn test_instrument_greeks_rejects_unsupported_option_convention(
        #[case] quote_currency: Currency,
        #[case] settlement_currency: Currency,
        #[case] is_inverse: bool,
        #[case] use_cached: bool,
        #[case] spot_shock: f64,
        #[case] reason: &'static str,
    ) {
        let now = spread_now_ns();
        let underlying_id = InstrumentId::from("BTCUSD.XCME");
        let mut option =
            crypto_option_btc_deribit(3, 1, Price::from("0.001"), Quantity::from("0.1"));
        option.underlying_instrument_id = Some(underlying_id);
        option.quote_currency = quote_currency;
        option.settlement_currency = settlement_currency;
        option.is_inverse = is_inverse;
        option.expiration_ns = spread_expiry_ns();
        let id = option.id();
        let underlying = future_with_expiration("BTCUSD.XCME", "BTC", spread_expiry_ns());
        let calculator = spread_calculator(
            vec![option.into_any(), underlying.into_any()],
            vec![
                spread_quote(id, "0.050"),
                spread_quote(underlying_id, "16000.00"),
            ],
        );

        if use_cached {
            let mut cached = GreeksData::from_delta(id, -0.5, 1.0, now);
            cached.is_call = false;
            cached.price = 0.05;
            cached.strike = 16000.0;
            cached.underlying_price = 16000.0;
            cached.vol = 0.2;
            cached.expiry_in_days = 30;
            cached.expiry_in_years = 30.0 / 365.0;
            calculator.cache.borrow_mut().add_greeks(cached).unwrap();
        }

        let error = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .use_cached_greeks(use_cached)
            .spot_shock(spot_shock)
            .build()
            .calculate(&calculator)
            .unwrap_err();

        assert_eq!(
            error.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::UnsupportedConvention(id, reason))
        );
    }

    #[rstest]
    #[case(-200.0, 0.0, 0.0, "underlying price")]
    #[case(0.0, -2.0, 0.0, "volatility")]
    #[case(0.0, 0.0, 1.0, "time to expiry")]
    #[case(f64::NAN, 0.0, 0.0, "spot shock")]
    #[case(0.0, f64::INFINITY, 0.0, "volatility shock")]
    #[case(0.0, 0.0, f64::NAN, "time to expiry shock")]
    fn test_instrument_greeks_rejects_invalid_shocks_without_caching(
        #[case] spot: f64,
        #[case] vol: f64,
        #[case] time: f64,
        #[case] input: &'static str,
    ) {
        let (calculator, id, now) = option_calculator();
        let result = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .spot_shock(spot)
            .vol_shock(vol)
            .time_to_expiry_shock(time)
            .cache_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap_err();
        assert_eq!(
            result.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::InvalidInput(input))
        );
        assert!(calculator.cache.borrow().greeks(&id).is_none());
    }

    #[rstest]
    fn test_instrument_greeks_rejects_unattainable_price() {
        let (calculator, id, now) = option_calculator();
        calculator
            .cache
            .borrow_mut()
            .add_quote(QuoteTick::new(
                id,
                Price::from("200.00"),
                Price::from("201.00"),
                Quantity::from(100),
                Quantity::from(100),
                now,
                now,
            ))
            .unwrap();
        let result = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .cache_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap_err();
        assert_eq!(
            result.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::ImpliedVolatilityUnavailable)
        );
        assert!(calculator.cache.borrow().greeks(&id).is_none());
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_instrument_greeks_rho_uses_explicit_carry_source(#[case] dividend_linked: bool) {
        let (calculator, id, now) = option_calculator();
        let mut params = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .flat_interest_rate(0.05)
            .build();
        params.flat_dividend_yield = dividend_linked.then_some(0.05);
        let greeks = params.calculate(&calculator).unwrap();
        let expected = if dividend_linked {
            greeks.expiry_in_years
                * greeks.strike
                * (-greeks.interest_rate * greeks.expiry_in_years).exp()
                * greeks.itm_prob
                * 0.01
        } else {
            -greeks.expiry_in_years * greeks.price * 0.01
        };

        assert_eq!(greeks.cost_of_carry, 0.0);
        assert!((greeks.rho - expected).abs() < 1e-12);
    }

    #[rstest]
    fn test_portfolio_greeks_propagates_invalid_valuation() {
        let (calculator, position, now) = portfolio_option_calculator();
        let id = position.instrument_id;
        calculator
            .cache
            .borrow_mut()
            .add_quote(QuoteTick::new(
                id,
                Price::from("200.00"),
                Price::from("201.00"),
                Quantity::from(100),
                Quantity::from(100),
                now,
                now,
            ))
            .unwrap();
        let result = PortfolioGreeksParams::builder()
            .instrument_id(id)
            .build()
            .calculate(&calculator)
            .unwrap_err();
        assert_eq!(
            result.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::ImpliedVolatilityUnavailable)
        );
    }

    #[rstest]
    #[case::unshocked(0.0)]
    #[case::shocked(1.0)]
    fn test_instrument_greeks_cached_valuation_does_not_publish(#[case] spot_shock: f64) {
        msgbus::set_message_bus(Rc::new(RefCell::new(msgbus::MessageBus::default())));
        let (calculator, id, now) = option_calculator();
        let base = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .cache_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let captured = Rc::clone(&observed);
        calculator.subscribe_greeks(
            "AAPL",
            Some(move |data: &GreeksData| {
                captured.borrow_mut().push(data.clone());
            }),
        );

        let result = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(UnixNanos::from(now.as_u64() + 1_000_000_000))
            .use_cached_greeks(true)
            .spot_shock(spot_shock)
            .cache_greeks(true)
            .publish_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap();
        let cached = calculator.cache.borrow().greeks(&id).unwrap();

        assert!(observed.borrow().is_empty());
        assert_greeks_eq(&cached, &base);
        assert_eq!(result.underlying_price, base.underlying_price + spot_shock);
        assert_eq!(result.ts_event, base.ts_event);
    }

    #[rstest]
    fn test_instrument_greeks_rejects_invalid_shocks_without_publishing() {
        let (calculator, id, now) = option_calculator();
        let observed = Rc::new(RefCell::new(Vec::new()));
        let captured = Rc::clone(&observed);
        calculator.subscribe_greeks(
            "AAPL",
            Some(move |data: &GreeksData| {
                captured.borrow_mut().push(data.clone());
            }),
        );

        let mut params = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .spot_shock(-200.0)
            .cache_greeks(true)
            .publish_greeks(true)
            .build();
        let e = params.calculate(&calculator).unwrap_err();
        assert_eq!(
            e.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::InvalidInput("underlying price"))
        );
        assert_eq!(observed.borrow().len(), 0);
        assert!(calculator.cache.borrow().greeks(&id).is_none());
        params.spot_shock = 1.0;
        let result = params.calculate(&calculator).unwrap();
        let cached = calculator.cache.borrow().greeks(&id).unwrap();
        let observed = observed.borrow();
        assert_eq!(observed.len(), 1);
        assert_greeks_eq(&observed[0], &cached);
        assert_eq!(cached.underlying_price, 150.05);
        assert_eq!(result.underlying_price, 151.05);
    }

    #[rstest]
    #[case("probability below zero", -0.1)]
    #[case("probability above one", 1.1)]
    #[case("price", -1.0)]
    #[case("multiplier", f64::NAN)]
    #[case("quantity", f64::INFINITY)]
    fn test_instrument_greeks_rejects_invalid_cached_results(
        #[case] field: &str,
        #[case] value: f64,
    ) {
        let (calculator, id, now) = option_calculator();
        let mut data = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .build()
            .calculate(&calculator)
            .unwrap();

        match field {
            "probability below zero" | "probability above one" => data.itm_prob = value,
            "price" => data.price = value,
            "multiplier" => data.multiplier = value,
            "quantity" => data.quantity = value,
            _ => unreachable!(),
        }

        calculator.cache.borrow_mut().add_greeks(data).unwrap();
        let error = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .use_cached_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::InvalidResult)
        );
    }

    #[rstest]
    fn test_instrument_greeks_rejects_invalid_cached_volatility_seed() {
        let (calculator, id, now) = option_calculator();
        let mut data = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .build()
            .calculate(&calculator)
            .unwrap();
        data.vol = f64::NAN;
        calculator.cache.borrow_mut().add_greeks(data).unwrap();
        let error = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .update_vol(true)
            .build()
            .calculate(&calculator)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::InvalidInput("volatility"))
        );
    }

    #[rstest]
    fn test_portfolio_greeks_rejects_overflow_after_scaling() {
        let (calculator, position, now) = portfolio_option_calculator();
        let id = position.instrument_id;
        let mut data = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .build()
            .calculate(&calculator)
            .unwrap();
        data.multiplier = f64::MAX;
        calculator.cache.borrow_mut().add_greeks(data).unwrap();
        let error = PortfolioGreeksParams::builder()
            .instrument_id(id)
            .use_cached_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap_err();
        assert_eq!(
            error.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::InvalidResult)
        );
    }

    #[rstest]
    fn test_instrument_greeks_projects_extreme_decimal_price() {
        let (calculator, mut position, now) = portfolio_option_calculator();
        let id = position.instrument_id;
        position.avg_px_open = Decimal::MAX;
        let observed = Rc::new(RefCell::new(Vec::new()));
        let captured = Rc::clone(&observed);
        calculator.subscribe_greeks(
            "AAPL",
            Some(move |data: &GreeksData| {
                captured.borrow_mut().push(data.clone());
            }),
        );

        let result = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .position(position)
            .spot_shock(1.0)
            .cache_greeks(true)
            .publish_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap();
        assert_eq!(result.pnl, result.price - Decimal::MAX.as_f64());
        let cached = calculator.cache.borrow().greeks(&id).unwrap();
        assert_eq!(observed.borrow().len(), 1);
        assert_greeks_eq(&observed.borrow()[0], &cached);
    }

    #[rstest]
    fn test_instrument_greeks_rho_uses_dividend_curve_source() {
        let (calculator, id, now) = option_calculator();
        calculator
            .cache
            .borrow_mut()
            .add_yield_curve(YieldCurve::new(
                "AAPL.OPRA".to_string(),
                vec![0.0],
                vec![0.05],
                now,
                now,
            ))
            .unwrap();
        let result = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .flat_interest_rate(0.05)
            .build()
            .calculate(&calculator)
            .unwrap();
        assert_eq!(result.cost_of_carry, 0.0);
        let reference = result.expiry_in_years
            * result.strike
            * (-result.interest_rate * result.expiry_in_years).exp()
            * result.itm_prob
            * 0.01;
        assert!((result.rho - reference).abs() < 1e-12);
    }

    #[rstest]
    fn test_instrument_greeks_shocked_cache_uses_current_carry_sensitivity() {
        let (calculator, id, now) = option_calculator();
        let base = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .cache_greeks(true)
            .build()
            .calculate(&calculator)
            .unwrap();
        let mut params = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .use_cached_greeks(true)
            .spot_shock(1.0)
            .build();
        params.flat_dividend_yield = Some(base.interest_rate);
        let result = params.calculate(&calculator).unwrap();
        assert_eq!(result.cost_of_carry, 0.0);
        let reference = result.expiry_in_years
            * result.strike
            * (-result.interest_rate * result.expiry_in_years).exp()
            * result.itm_prob
            * 0.01;
        assert!((result.rho - reference).abs() < 1e-12);
        assert_eq!(base.rho, -base.expiry_in_years * base.price * 0.01);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_instrument_greeks_rejects_nonfinite_transformed_sensitivities(
        #[case] beta_weight: bool,
    ) {
        let (calculator, id, now) = option_calculator();
        let mut params = InstrumentGreeksParams::builder()
            .instrument_id(id)
            .ts_event(now)
            .cache_greeks(true)
            .build();

        if beta_weight {
            let underlying = InstrumentId::from("AAPL.OPRA");
            params.index_instrument_id = Some(underlying);
            params.beta_weights = Some(HashMap::from([(underlying, f64::NAN)]));
        } else {
            params.vega_time_weight_base = Some(-1);
        }

        let e = params.calculate(&calculator).unwrap_err();
        assert_eq!(
            e.downcast_ref::<OptionValuationError>(),
            Some(&OptionValuationError::InvalidResult)
        );
        assert!(calculator.cache.borrow().greeks(&id).is_none());
    }
}
