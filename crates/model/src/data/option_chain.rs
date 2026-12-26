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

//! Option chain data types for aggregated option series snapshots.

use std::{
    collections::{BTreeMap, HashSet},
    fmt::Display,
    ops::Deref,
};

use nautilus_core::{
    UnixNanos,
    correctness::{CorrectnessResult, check_non_negative_f64, check_predicate_true},
    serialization::Serializable,
};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde::{Deserialize, Serialize};
use strum::{Display as StrumDisplay, EnumIter, EnumString};

use super::HasTsInit;
use crate::{
    data::{
        BarType, QuoteTick, TradeTick,
        greeks::{HasGreeks, OptionGreekValues},
    },
    enums::{GreeksConvention, PriceType},
    identifiers::{InstrumentId, OptionSeriesId},
    types::Price,
};

/// Number of strikes either side of ATM that [`StrikeRange::Delta`] selects as a
/// fallback when Greeks are not yet available for delta resolution.
pub(crate) const DEFAULT_DELTA_FALLBACK_STRIKES: usize = 5;

/// An ordered set of strike grids and a bound on definition candidates per slot.
///
/// Increments express discovery preference. They do not prove that a strike is listed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct StrikeSearchProfile {
    increments: Vec<Decimal>,
    origin: Decimal,
    max_candidates_per_slot: usize,
}

impl StrikeSearchProfile {
    /// Creates a checked strike-search profile.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The increments are empty, non-positive, or duplicated.
    /// - The origin is negative.
    /// - The candidate bound is zero.
    pub fn new(
        increments: Vec<Decimal>,
        origin: Decimal,
        max_candidates_per_slot: usize,
    ) -> anyhow::Result<Self> {
        anyhow::ensure!(
            !increments.is_empty(),
            "strike search profile requires at least one increment"
        );
        anyhow::ensure!(
            increments.iter().all(|value| *value > Decimal::ZERO),
            "strike search profile increments must be positive"
        );
        let mut seen = HashSet::with_capacity(increments.len());

        for increment in &increments {
            anyhow::ensure!(
                seen.insert(increment.normalize()),
                "strike search profile increments must be unique (duplicate {increment})"
            );
        }

        anyhow::ensure!(
            origin >= Decimal::ZERO,
            "strike search profile origin must be non-negative"
        );
        anyhow::ensure!(
            max_candidates_per_slot > 0,
            "strike search profile requires a positive candidate bound"
        );
        Ok(Self {
            increments,
            origin,
            max_candidates_per_slot,
        })
    }

    /// Returns strike increments in discovery preference order.
    #[must_use]
    pub fn increments(&self) -> &[Decimal] {
        &self.increments
    }

    /// Returns the origin shared by the strike grids.
    #[must_use]
    pub const fn origin(&self) -> Decimal {
        self.origin
    }

    /// Returns the maximum number of candidates probed per strike slot.
    #[must_use]
    pub const fn max_candidates_per_slot(&self) -> usize {
        self.max_candidates_per_slot
    }
}

impl<'de> Deserialize<'de> for StrikeSearchProfile {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        #[derive(Deserialize)]
        struct Fields {
            increments: Vec<Decimal>,
            origin: Decimal,
            max_candidates_per_slot: usize,
        }
        let fields = Fields::deserialize(deserializer)?;
        Self::new(
            fields.increments,
            fields.origin,
            fields.max_candidates_per_slot,
        )
        .map_err(serde::de::Error::custom)
    }
}

/// Defines which strikes to include in an option chain subscription.
///
/// [`Self::atm_percent`] and [`Self::delta`] validate numeric inputs at construction.
/// Direct variants and deserialization leave input validity to the caller.
///
/// Existing variants support direct construction. Downstream matches require a
/// wildcard arm so new selection modes can be added without changing those matches.
/// Use [`Self::resolve`] for model-level selection, or reject unsupported modes
/// explicitly when implementing a custom selector.
///
/// A downstream caller can construct ranges and use a wildcard for other modes.
///
/// ```
/// use nautilus_model::{data::StrikeRange, types::Price};
///
/// let ranges = [
///     StrikeRange::Fixed(vec![Price::from("95.00"), Price::from("100.00")]),
///     StrikeRange::AtmRelative {
///         strikes_above: 2,
///         strikes_below: 1,
///     },
///     StrikeRange::AtmPercent { pct: 0.05 },
///     StrikeRange::Delta {
///         target: 0.25,
///         tolerance: 0.05,
///     },
/// ];
/// let descriptions = ranges.map(|range| match range {
///     StrikeRange::Fixed(strikes) => format!("{} fixed strikes", strikes.len()),
///     StrikeRange::AtmRelative {
///         strikes_above,
///         strikes_below,
///     } => {
///         format!("{strikes_above} above ATM, {strikes_below} below")
///     }
///     StrikeRange::AtmPercent { pct } => format!("{:.0}% around ATM", pct * 100.0),
///     StrikeRange::Delta { target, tolerance } => format!("delta {target} +/- {tolerance}"),
///     _ => "other strike range".to_owned(),
/// });
/// assert_eq!(
///     descriptions,
///     [
///         "2 fixed strikes",
///         "2 above ATM, 1 below",
///         "5% around ATM",
///         "delta 0.25 +/- 0.05",
///     ],
/// );
/// ```
///
/// An exhaustive match outside this crate does not compile:
///
/// ```compile_fail,E0004
/// use nautilus_model::data::StrikeRange;
///
/// fn is_fixed(range: &StrikeRange) -> bool {
///     match range {
///         StrikeRange::Fixed(_) => true,
///         StrikeRange::AtmRelative { .. } => false,
///         StrikeRange::AtmPercent { .. } => false,
///         StrikeRange::Delta { .. } => false,
///     }
/// }
/// ```
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub enum StrikeRange {
    /// Subscribe to a fixed set of strike prices.
    Fixed(Vec<Price>),
    /// Subscribe to strikes relative to ATM: N strikes above and N below.
    AtmRelative {
        strikes_above: usize,
        strikes_below: usize,
    },
    /// Subscribe to strikes within a percentage band around ATM price.
    AtmPercent { pct: f64 },
    /// Subscribe to strikes whose absolute option delta is near `target`.
    ///
    /// Delta resolution needs Greeks, so the option chain aggregator performs it.
    /// The model-level [`StrikeRange::resolve`] has no Greeks and falls back to an
    /// ATM-relative window of `DEFAULT_DELTA_FALLBACK_STRIKES` strikes either side
    /// of ATM until Greeks are available.
    Delta { target: f64, tolerance: f64 },
}

impl StrikeRange {
    /// Creates an ATM-percentage strike range.
    ///
    /// # Errors
    ///
    /// Returns an error if `pct` is non-finite or negative.
    pub fn atm_percent(pct: f64) -> CorrectnessResult<Self> {
        check_non_negative_f64(pct, "pct")?;
        Ok(Self::AtmPercent { pct })
    }

    /// Creates an absolute-delta strike range.
    ///
    /// # Errors
    ///
    /// Returns an error if `target` or `tolerance` is non-finite or outside [0, 1].
    pub fn delta(target: f64, tolerance: f64) -> CorrectnessResult<Self> {
        let bounds = 0.0..=1.0;
        check_predicate_true(
            bounds.contains(&target),
            "target must be finite and in [0, 1]",
        )?;
        check_predicate_true(
            bounds.contains(&tolerance),
            "tolerance must be finite and in [0, 1]",
        )?;
        Ok(Self::Delta { target, tolerance })
    }

    /// Resolves the filtered set of strikes from all available strikes.
    ///
    /// - `Fixed`: returns the fixed strikes directly (intersected with available).
    /// - `AtmRelative`: finds the closest strike to ATM, takes N above and N below.
    /// - `AtmPercent`: filters strikes within a percentage band around ATM.
    /// - `Delta`: has no Greeks at this level, so it falls back to an ATM-relative
    ///   window of `DEFAULT_DELTA_FALLBACK_STRIKES` strikes either side of ATM. The
    ///   option chain aggregator resolves `Delta` from Greeks instead.
    ///
    /// If `atm_price` is `None` for ATM-based variants, returns an empty vec
    /// (subscriptions are deferred until ATM is known).
    #[must_use]
    pub fn resolve(&self, atm_price: Option<Price>, all_strikes: &[Price]) -> Vec<Price> {
        match self {
            Self::Fixed(strikes) => {
                if all_strikes.is_empty() {
                    strikes.clone()
                } else {
                    let available: HashSet<Price> = all_strikes.iter().copied().collect();
                    strikes
                        .iter()
                        .filter(|s| available.contains(s))
                        .copied()
                        .collect()
                }
            }
            Self::AtmRelative {
                strikes_above,
                strikes_below,
            } => {
                let Some(atm) = atm_price else {
                    return vec![]; // Defer until ATM is known
                };

                // Find index of closest strike to ATM
                let atm_idx = match all_strikes.binary_search(&atm) {
                    Ok(idx) => idx,
                    Err(idx) => {
                        if idx == 0 {
                            0
                        } else if idx >= all_strikes.len() {
                            all_strikes.len() - 1
                        } else {
                            // Pick the closer of the two neighbors
                            let diff_below = all_strikes[idx - 1].raw().abs_diff(atm.raw());
                            let diff_above = all_strikes[idx].raw().abs_diff(atm.raw());
                            if diff_below <= diff_above {
                                idx - 1
                            } else {
                                idx
                            }
                        }
                    }
                };

                let start = atm_idx.saturating_sub(*strikes_below);
                let end = atm_idx
                    .saturating_add(*strikes_above)
                    .saturating_add(1)
                    .min(all_strikes.len());
                all_strikes[start..end].to_vec()
            }
            Self::AtmPercent { pct } => {
                let Some(atm) = atm_price else {
                    return vec![]; // Defer until ATM is known
                };

                let atm_decimal = atm.as_decimal();
                if atm_decimal.is_zero() {
                    return all_strikes.to_vec();
                }

                all_strikes
                    .iter()
                    .filter(|s| {
                        let distance = (s.as_decimal() - atm_decimal).abs();
                        let pct_diff = distance / atm_decimal.abs();
                        pct_diff.to_f64().is_some_and(|pct_diff| pct_diff <= *pct)
                    })
                    .copied()
                    .collect()
            }
            Self::Delta { .. } => Self::AtmRelative {
                strikes_above: DEFAULT_DELTA_FALLBACK_STRIKES,
                strikes_below: DEFAULT_DELTA_FALLBACK_STRIKES,
            }
            .resolve(atm_price, all_strikes),
        }
    }
}

/// Exchange-provided option Greeks and implied volatility for a single instrument.
#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type")]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct OptionGreeks {
    /// The instrument ID these Greeks apply to.
    pub instrument_id: InstrumentId,
    /// The numeraire convention these Greeks are expressed in.
    pub convention: GreeksConvention,
    /// Core Greek sensitivity values.
    pub greeks: OptionGreekValues,
    /// Mark implied volatility as a fraction (0.552 represents 55.2%).
    pub mark_iv: Option<f64>,
    /// Bid implied volatility as a fraction (0.552 represents 55.2%).
    pub bid_iv: Option<f64>,
    /// Ask implied volatility as a fraction (0.552 represents 55.2%).
    pub ask_iv: Option<f64>,
    /// Underlying price at time of Greeks calculation.
    pub underlying_price: Option<f64>,
    /// Open interest for the instrument.
    pub open_interest: Option<f64>,
    /// UNIX timestamp (nanoseconds) when the event occurred.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    pub ts_init: UnixNanos,
}

impl HasTsInit for OptionGreeks {
    fn ts_init(&self) -> UnixNanos {
        self.ts_init
    }
}

impl Deref for OptionGreeks {
    type Target = OptionGreekValues;

    fn deref(&self) -> &Self::Target {
        &self.greeks
    }
}

impl HasGreeks for OptionGreeks {
    fn greeks(&self) -> OptionGreekValues {
        self.greeks
    }
}

impl Default for OptionGreeks {
    fn default() -> Self {
        Self {
            instrument_id: InstrumentId::from("NULL.NULL"),
            convention: GreeksConvention::default(),
            greeks: OptionGreekValues::default(),
            mark_iv: None,
            bid_iv: None,
            ask_iv: None,
            underlying_price: None,
            open_interest: None,
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        }
    }
}

impl Display for OptionGreeks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "OptionGreeks({}, {}, delta={:.4}, gamma={:.4}, vega={:.4}, theta={:.4}, mark_iv={:?})",
            self.instrument_id,
            self.convention,
            self.delta,
            self.gamma,
            self.vega,
            self.theta,
            self.mark_iv
        )
    }
}

impl Serializable for OptionGreeks {}

/// Market data to collect for each option leg.
///
/// The engine can attach venue Greeks in each mode when they are available.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, EnumIter, EnumString, StrumDisplay)]
#[strum(ascii_case_insensitive, serialize_all = "SCREAMING_SNAKE_CASE")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.model")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        frozen,
        eq,
        eq_int,
        module = "nautilus_trader.model",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OptionChainLegSource {
    /// Collects quotes.
    #[default]
    Quotes,
    /// Collects trades.
    Trades,
    /// Collects quotes and trades as separate observations.
    QuotesAndTrades,
}

crate::enum_strum_serde!(OptionChainLegSource);

/// Source of the moving at-the-money price for an option chain subscription.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_complex_enum(module = "nautilus_trader.model")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
pub enum OptionChainReference {
    /// The selected price from the instrument's market data.
    Price {
        instrument_id: InstrumentId,
        price_type: PriceType,
    },
    /// The close of each completed bar of the selected type.
    Bar { bar_type: BarType },
}

/// Observed market data for a single strike in an option chain.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct OptionStrikeData {
    /// The latest quote for this strike, if available.
    pub quote: Option<QuoteTick>,
    /// The latest trade for this strike, if available.
    pub trade: Option<TradeTick>,
    /// Exchange-provided Greeks (if available).
    pub greeks: Option<OptionGreeks>,
}

/// A point-in-time snapshot of an option chain for a single series.
#[derive(Clone, Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.model", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.model")
)]
pub struct OptionChainSlice {
    /// The option series identifier.
    pub series_id: OptionSeriesId,
    /// The current ATM strike price (if determined).
    pub atm_strike: Option<Price>,
    /// Call option data keyed by strike price (sorted).
    pub calls: BTreeMap<Price, OptionStrikeData>,
    /// Put option data keyed by strike price (sorted).
    pub puts: BTreeMap<Price, OptionStrikeData>,
    /// Source event time as a UNIX timestamp (nanoseconds).
    ///
    /// For engine-produced slices, this is the maximum `ts_event` of observations
    /// accepted by the subscription.
    pub ts_event: UnixNanos,
    /// UNIX timestamp (nanoseconds) when the instance was initialized.
    ///
    /// For engine-produced slices, this comes from the engine clock at publication.
    pub ts_init: UnixNanos,
}

impl HasTsInit for OptionChainSlice {
    fn ts_init(&self) -> UnixNanos {
        self.ts_init
    }
}

impl Display for OptionChainSlice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "OptionChainSlice({}, atm={:?}, calls={}, puts={})",
            self.series_id,
            self.atm_strike,
            self.calls.len(),
            self.puts.len()
        )
    }
}

impl OptionChainSlice {
    /// Creates a new empty [`OptionChainSlice`] for the given series.
    #[must_use]
    pub fn new(series_id: OptionSeriesId) -> Self {
        Self {
            series_id,
            atm_strike: None,
            calls: BTreeMap::new(),
            puts: BTreeMap::new(),
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        }
    }

    /// Returns the number of call entries.
    #[must_use]
    pub fn call_count(&self) -> usize {
        self.calls.len()
    }

    /// Returns the number of put entries.
    #[must_use]
    pub fn put_count(&self) -> usize {
        self.puts.len()
    }

    /// Returns the call data for a given strike price.
    #[must_use]
    pub fn get_call(&self, strike: &Price) -> Option<&OptionStrikeData> {
        self.calls.get(strike)
    }

    /// Returns the put data for a given strike price.
    #[must_use]
    pub fn get_put(&self, strike: &Price) -> Option<&OptionStrikeData> {
        self.puts.get(strike)
    }

    /// Returns the call quote for a given strike price.
    #[must_use]
    pub fn get_call_quote(&self, strike: &Price) -> Option<&QuoteTick> {
        self.calls.get(strike).and_then(|d| d.quote.as_ref())
    }

    /// Returns the call Greeks for a given strike price.
    #[must_use]
    pub fn get_call_greeks(&self, strike: &Price) -> Option<&OptionGreeks> {
        self.calls.get(strike).and_then(|d| d.greeks.as_ref())
    }

    /// Returns the put quote for a given strike price.
    #[must_use]
    pub fn get_put_quote(&self, strike: &Price) -> Option<&QuoteTick> {
        self.puts.get(strike).and_then(|d| d.quote.as_ref())
    }

    /// Returns the put Greeks for a given strike price.
    #[must_use]
    pub fn get_put_greeks(&self, strike: &Price) -> Option<&OptionGreeks> {
        self.puts.get(strike).and_then(|d| d.greeks.as_ref())
    }

    /// Returns all strike prices present in the chain (union of calls and puts).
    #[must_use]
    pub fn strikes(&self) -> Vec<Price> {
        let mut strikes: Vec<Price> = self.calls.keys().chain(self.puts.keys()).copied().collect();
        strikes.sort();
        strikes.dedup();
        strikes
    }

    /// Returns the total number of unique strikes.
    #[must_use]
    pub fn strike_count(&self) -> usize {
        self.strikes().len()
    }

    /// Returns `true` if the chain has no data.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.calls.is_empty() && self.puts.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use rstest::*;

    use super::*;
    use crate::{identifiers::Venue, types::Quantity};

    fn make_quote(instrument_id: InstrumentId) -> QuoteTick {
        QuoteTick::new(
            instrument_id,
            Price::from("100.00"),
            Price::from("101.00"),
            Quantity::from("1.0"),
            Quantity::from("1.0"),
            UnixNanos::from(1_u64),
            UnixNanos::from(1_u64),
        )
    }

    fn make_series_id() -> OptionSeriesId {
        OptionSeriesId::new_derived(
            Venue::new("DERIBIT"),
            ustr::Ustr::from("BTC"),
            ustr::Ustr::from("BTC"),
            UnixNanos::from(1_700_000_000_000_000_000_u64),
        )
    }

    #[rstest]
    #[case(OptionChainLegSource::Quotes, "QUOTES")]
    #[case(OptionChainLegSource::Trades, "TRADES")]
    #[case(OptionChainLegSource::QuotesAndTrades, "QUOTES_AND_TRADES")]
    fn test_option_chain_leg_source_wire_format(
        #[case] source: OptionChainLegSource,
        #[case] name: &str,
    ) {
        let encoded = serde_json::to_value(source).unwrap();
        assert_eq!(encoded, serde_json::json!(name));
        assert_eq!(
            serde_json::from_value::<OptionChainLegSource>(encoded).unwrap(),
            source
        );
        assert_eq!(
            name.to_ascii_lowercase()
                .parse::<OptionChainLegSource>()
                .unwrap(),
            source
        );
    }

    #[rstest]
    #[case::fixed(
        StrikeRange::Fixed(vec![Price::from("95.00"), Price::from("110.00")]),
        serde_json::json!({"Fixed": ["95.00", "110.00"]}),
    )]
    #[case::atm_relative(
        StrikeRange::AtmRelative { strikes_above: 2, strikes_below: 1 },
        serde_json::json!({"AtmRelative": {"strikes_above": 2, "strikes_below": 1}}),
    )]
    #[case::atm_percent(
        StrikeRange::atm_percent(0.05).unwrap(),
        serde_json::json!({"AtmPercent": {"pct": 0.05}}),
    )]
    #[case::delta(
        StrikeRange::delta(0.25, 0.05).unwrap(),
        serde_json::json!({"Delta": {"target": 0.25, "tolerance": 0.05}}),
    )]
    fn test_strike_range_wire_format(
        #[case] range: StrikeRange,
        #[case] expected: serde_json::Value,
    ) {
        let expected_msgpack = rmp_serde::to_vec_named(&expected).unwrap();

        assert_eq!(serde_json::to_value(&range).unwrap(), expected);
        assert_eq!(rmp_serde::to_vec_named(&range).unwrap(), expected_msgpack);
        assert_eq!(
            serde_json::from_value::<StrikeRange>(expected).unwrap(),
            range
        );
        assert_eq!(
            rmp_serde::from_slice::<StrikeRange>(&expected_msgpack).unwrap(),
            range
        );
    }

    #[rstest]
    #[case(f64::NAN, "invalid f64 for 'pct', was NaN")]
    #[case(f64::INFINITY, "invalid f64 for 'pct', was inf")]
    #[case(f64::NEG_INFINITY, "invalid f64 for 'pct', was -inf")]
    #[case(-1e-16, "invalid f64 for 'pct' negative, was -0.0000000000000001")]
    fn test_strike_range_rejects_invalid_atm_percent(#[case] pct: f64, #[case] expected: &str) {
        let error = StrikeRange::atm_percent(pct).unwrap_err();

        assert_eq!(error.to_string(), expected);
    }

    #[rstest]
    #[case(f64::NAN)]
    #[case(f64::INFINITY)]
    #[case(f64::NEG_INFINITY)]
    #[case(0.0_f64.next_down())]
    #[case(1.0_f64.next_up())]
    fn test_strike_range_rejects_invalid_delta(#[case] value: f64) {
        let target = StrikeRange::delta(value, 0.05).unwrap_err();
        let tolerance = StrikeRange::delta(0.25, value).unwrap_err();

        assert_eq!(target.to_string(), "target must be finite and in [0, 1]");
        assert_eq!(
            tolerance.to_string(),
            "tolerance must be finite and in [0, 1]"
        );
    }

    #[rstest]
    #[case(-0.0)]
    #[case(f64::MIN_POSITIVE)]
    #[case(1.0)]
    fn test_strike_range_accepts_numeric_boundaries(#[case] value: f64) {
        let percent = StrikeRange::atm_percent(value).unwrap();
        let delta = StrikeRange::delta(value, value).unwrap();

        assert_eq!(percent, StrikeRange::AtmPercent { pct: value });
        assert_eq!(
            delta,
            StrikeRange::Delta {
                target: value,
                tolerance: value
            }
        );
    }

    #[rstest]
    fn test_strike_range_accepts_large_finite_atm_percent() {
        let range = StrikeRange::atm_percent(f64::MAX).unwrap();

        assert_eq!(range, StrikeRange::AtmPercent { pct: f64::MAX });
    }

    #[rstest]
    fn test_option_greeks_default_fields() {
        let greeks = OptionGreeks {
            instrument_id: InstrumentId::from("BTC-20240101-50000-C.DERIBIT"),
            convention: GreeksConvention::BlackScholes,
            greeks: OptionGreekValues::default(),
            mark_iv: None,
            bid_iv: None,
            ask_iv: None,
            underlying_price: None,
            open_interest: None,
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        };

        assert_eq!(greeks.delta, 0.0);
        assert_eq!(greeks.gamma, 0.0);
        assert_eq!(greeks.vega, 0.0);
        assert_eq!(greeks.theta, 0.0);
        assert!(greeks.mark_iv.is_none());
        assert_eq!(greeks.convention, GreeksConvention::BlackScholes);
    }

    #[rstest]
    fn test_option_greeks_default_is_black_scholes() {
        let greeks = OptionGreeks::default();
        assert_eq!(greeks.convention, GreeksConvention::BlackScholes);
    }

    #[rstest]
    fn test_option_greeks_display() {
        let greeks = OptionGreeks {
            instrument_id: InstrumentId::from("BTC-20240101-50000-C.DERIBIT"),
            convention: GreeksConvention::PriceAdjusted,
            greeks: OptionGreekValues {
                delta: 0.55,
                gamma: 0.001,
                vega: 10.0,
                theta: -5.0,
                rho: 0.0,
            },
            mark_iv: Some(0.65),
            bid_iv: None,
            ask_iv: None,
            underlying_price: None,
            open_interest: None,
            ts_event: UnixNanos::default(),
            ts_init: UnixNanos::default(),
        };

        let display = format!("{greeks}");
        assert!(display.contains("OptionGreeks"));
        assert!(display.contains("PRICE_ADJUSTED"));
        assert!(display.contains("0.55"));
    }

    #[rstest]
    fn test_option_greeks_data_serde_round_trip() {
        let greeks = OptionGreeks {
            instrument_id: InstrumentId::from("BTC-20240101-50000-C.DERIBIT"),
            convention: GreeksConvention::PriceAdjusted,
            greeks: OptionGreekValues {
                delta: 0.55,
                gamma: 0.001,
                vega: 10.0,
                theta: -5.0,
                rho: 0.2,
            },
            mark_iv: Some(0.65),
            bid_iv: None,
            ask_iv: Some(0.66),
            underlying_price: Some(50_000.0),
            open_interest: None,
            ts_event: UnixNanos::from(1_u64),
            ts_init: UnixNanos::from(2_u64),
        };

        let data = crate::data::Data::OptionGreeks(greeks);

        let json = serde_json::to_string(&data).unwrap();
        let roundtripped: crate::data::Data = serde_json::from_str(&json).unwrap();

        assert_eq!(roundtripped, data);
    }

    #[rstest]
    fn test_option_chain_slice_empty() {
        let slice = OptionChainSlice {
            series_id: make_series_id(),
            atm_strike: None,
            calls: BTreeMap::new(),
            puts: BTreeMap::new(),
            ts_event: UnixNanos::from(1_u64),
            ts_init: UnixNanos::from(1_u64),
        };

        assert!(slice.is_empty());
        assert_eq!(slice.strike_count(), 0);
        assert!(slice.strikes().is_empty());
    }

    #[rstest]
    fn test_option_chain_slice_with_data() {
        let call_id = InstrumentId::from("BTC-20240101-50000-C.DERIBIT");
        let put_id = InstrumentId::from("BTC-20240101-50000-P.DERIBIT");
        let strike = Price::from("50000");

        let mut calls = BTreeMap::new();
        calls.insert(
            strike,
            OptionStrikeData {
                quote: Some(make_quote(call_id)),
                trade: None,
                greeks: Some(OptionGreeks {
                    instrument_id: call_id,
                    greeks: OptionGreekValues {
                        delta: 0.55,
                        ..Default::default()
                    },
                    ..Default::default()
                }),
            },
        );

        let mut puts = BTreeMap::new();
        puts.insert(
            strike,
            OptionStrikeData {
                quote: Some(make_quote(put_id)),
                trade: None,
                greeks: None,
            },
        );

        let slice = OptionChainSlice {
            series_id: make_series_id(),
            atm_strike: Some(strike),
            calls,
            puts,
            ts_event: UnixNanos::from(1_u64),
            ts_init: UnixNanos::from(1_u64),
        };

        assert!(!slice.is_empty());
        assert_eq!(slice.strike_count(), 1);
        assert_eq!(slice.strikes(), vec![strike]);
        assert!(slice.get_call(&strike).is_some());
        assert!(slice.get_put(&strike).is_some());
        assert!(slice.get_call_greeks(&strike).is_some());
        assert!(slice.get_put_greeks(&strike).is_none());
        assert_eq!(slice.get_call_greeks(&strike).unwrap().delta, 0.55);
    }

    #[rstest]
    fn test_option_chain_slice_display() {
        let slice = OptionChainSlice {
            series_id: make_series_id(),
            atm_strike: None,
            calls: BTreeMap::new(),
            puts: BTreeMap::new(),
            ts_event: UnixNanos::from(1_u64),
            ts_init: UnixNanos::from(1_u64),
        };

        let display = format!("{slice}");
        assert!(display.contains("OptionChainSlice"));
        assert!(display.contains("DERIBIT"));
    }

    #[rstest]
    fn test_option_chain_slice_ts_init() {
        let slice = OptionChainSlice {
            series_id: make_series_id(),
            atm_strike: None,
            calls: BTreeMap::new(),
            puts: BTreeMap::new(),
            ts_event: UnixNanos::from(1_u64),
            ts_init: UnixNanos::from(42_u64),
        };

        assert_eq!(slice.ts_init(), UnixNanos::from(42_u64));
    }

    // -- StrikeRange::resolve tests --

    #[rstest]
    fn test_strike_range_preserves_subprecision_atm() {
        let mut atm = Price::from("100.75");
        atm.precision = 0;
        let strikes = [Price::from("100"), Price::from("101")];

        let range = StrikeRange::AtmRelative {
            strikes_above: 0,
            strikes_below: 0,
        };

        assert_eq!(range.resolve(Some(atm), &strikes), vec![strikes[1]]);
    }

    #[rstest]
    fn test_strike_range_resolve_fixed() {
        let range = StrikeRange::Fixed(vec![Price::from("50000"), Price::from("55000")]);
        let result = range.resolve(None, &[]);
        assert_eq!(result, vec![Price::from("50000"), Price::from("55000")]);
    }

    #[rstest]
    fn test_strike_range_resolve_fixed_intersects_available_strikes() {
        let range = StrikeRange::Fixed(vec![
            Price::from("50000"),
            Price::from("55000"),
            Price::from("60000"),
        ]);

        let available = [
            Price::from("45000"),
            Price::from("50000"),
            Price::from("60000"),
        ];

        let result = range.resolve(None, &available);

        assert_eq!(result, vec![Price::from("50000"), Price::from("60000")]);
    }

    #[rstest]
    fn test_strike_range_resolve_atm_relative() {
        let range = StrikeRange::AtmRelative {
            strikes_above: 2,
            strikes_below: 1,
        };

        let strikes: Vec<Price> = [45000, 47000, 50000, 53000, 55000, 57000]
            .iter()
            .map(|s| Price::from(&s.to_string()))
            .collect();
        let atm = Some(Price::from("50000"));
        let result = range.resolve(atm, &strikes);

        assert_eq!(result, strikes[1..5]);
    }

    #[rstest]
    #[case("49750", "50000")]
    #[case("50250", "50000")]
    #[case("51750", "52000")]
    fn test_strike_range_resolve_atm_relative_selects_nearest_strike(
        #[case] atm: &str,
        #[case] expected: &str,
    ) {
        let range = StrikeRange::AtmRelative {
            strikes_above: 0,
            strikes_below: 0,
        };

        let strikes = [
            Price::from("48000"),
            Price::from("50000"),
            Price::from("52000"),
        ];

        let result = range.resolve(Some(Price::from(atm)), &strikes);

        assert_eq!(result, vec![Price::from(expected)]);
    }

    #[rstest]
    fn test_strike_range_resolve_atm_relative_exact_high_value() {
        let range = StrikeRange::AtmRelative {
            strikes_above: 0,
            strikes_below: 0,
        };

        let atm = Price::from("9007199253.999000000");
        let collapsed = Price::from("9007199253.999000001");
        let strikes = [atm, collapsed];
        assert_eq!(collapsed.as_f64(), atm.as_f64());

        let result = range.resolve(Some(atm), &strikes);

        assert_eq!(result, vec![atm]);
    }

    #[rstest]
    fn test_strike_range_resolve_atm_relative_saturates_extreme_window() {
        // An extreme window must clamp to the available strikes without overflowing
        let range = StrikeRange::AtmRelative {
            strikes_above: usize::MAX,
            strikes_below: usize::MAX,
        };

        let strikes: Vec<Price> = [45000, 50000, 55000]
            .iter()
            .map(|s| Price::from(&s.to_string()))
            .collect();
        let atm = Some(Price::from("50000"));

        let result = range.resolve(atm, &strikes);

        assert_eq!(result, strikes);
    }

    #[rstest]
    fn test_strike_range_resolve_atm_relative_no_atm() {
        let range = StrikeRange::AtmRelative {
            strikes_above: 2,
            strikes_below: 2,
        };

        let strikes = vec![Price::from("50000"), Price::from("55000")];
        let result = range.resolve(None, &strikes);
        // No ATM → return empty (deferred until ATM known)
        assert!(result.is_empty());
    }

    #[rstest]
    fn test_strike_range_resolve_atm_percent() {
        let range = StrikeRange::AtmPercent { pct: 0.1 }; // 10%
        let strikes: Vec<Price> = [45000, 48000, 50000, 52000, 55000, 60000]
            .iter()
            .map(|s| Price::from(&s.to_string()))
            .collect();
        let atm = Some(Price::from("50000"));
        let result = range.resolve(atm, &strikes);

        assert_eq!(result, strikes[..5]);
    }

    #[rstest]
    fn test_strike_range_resolve_atm_percent_zero_exact_high_value() {
        let range = StrikeRange::AtmPercent { pct: 0.0 };
        let atm = Price::from("9007199253.999000000");
        let collapsed = Price::from("9007199253.999000001");
        let strikes = [atm, collapsed];
        assert_eq!(atm.as_f64(), collapsed.as_f64());

        let result = range.resolve(Some(atm), &strikes);

        assert_eq!(result, vec![atm]);
    }

    #[rstest]
    fn test_option_chain_slice_new_empty() {
        let slice = OptionChainSlice::new(make_series_id());
        assert!(slice.is_empty());
        assert_eq!(slice.call_count(), 0);
        assert_eq!(slice.put_count(), 0);
        assert!(slice.atm_strike.is_none());
    }

    #[rstest]
    #[case::centered(21, 10, 5..16)]
    #[case::off_center_short_chain(6, 2, 0..6)]
    fn test_strike_range_resolve_delta_falls_back_to_atm_relative(
        #[case] strike_count: usize,
        #[case] atm_index: usize,
        #[case] expected: std::ops::Range<usize>,
    ) {
        let strikes: Vec<Price> = (0..strike_count)
            .map(|i| Price::from(&(40000 + i * 1000).to_string()))
            .collect();

        let delta = StrikeRange::Delta {
            target: 0.25,
            tolerance: 0.05,
        };

        let result = delta.resolve(Some(strikes[atm_index]), &strikes);

        assert_eq!(result, strikes[expected]);
    }

    #[rstest]
    fn test_strike_range_resolve_delta_empty_without_atm() {
        let delta = StrikeRange::Delta {
            target: 0.25,
            tolerance: 0.05,
        };

        let strikes = vec![Price::from("50000"), Price::from("55000")];
        // No ATM -> deferred (empty), matching ATM-relative behavior.
        assert!(delta.resolve(None, &strikes).is_empty());
    }

    #[rstest]
    fn test_strike_search_profile_roundtrip() {
        let profile = StrikeSearchProfile::new(
            vec![Decimal::from(5), Decimal::from(25)],
            Decimal::from(2),
            7,
        )
        .unwrap();
        let encoded = serde_json::to_value(&profile).unwrap();
        let restored: StrikeSearchProfile = serde_json::from_value(encoded.clone()).unwrap();
        assert_eq!(restored, profile);
        assert_eq!(profile.increments(), &[Decimal::from(5), Decimal::from(25)]);
        assert_eq!(profile.origin(), Decimal::from(2));
        assert_eq!(profile.max_candidates_per_slot(), 7);
        assert_eq!(encoded["max_candidates_per_slot"], serde_json::json!(7));
    }

    #[rstest]
    #[case(vec![], Decimal::ZERO, 7, "at least one increment")]
    #[case(vec![Decimal::ZERO], Decimal::ZERO, 7, "increments must be positive")]
    #[case(vec![Decimal::from(-1)], Decimal::ZERO, 7, "increments must be positive")]
    #[case(vec![Decimal::from(5), Decimal::new(50, 1)], Decimal::ZERO, 7, "increments must be unique")]
    #[case(vec![Decimal::from(5)], Decimal::from(-1), 7, "origin must be non-negative")]
    #[case(vec![Decimal::from(5)], Decimal::ZERO, 0, "positive candidate bound")]
    fn test_strike_search_profile_invalid(
        #[case] increments: Vec<Decimal>,
        #[case] origin: Decimal,
        #[case] candidates: usize,
        #[case] expected: &str,
    ) {
        let encoded = serde_json::json!({"increments": increments, "origin": origin, "max_candidates_per_slot": candidates});
        let error = StrikeSearchProfile::new(increments, origin, candidates).unwrap_err();
        let decoded_error = serde_json::from_value::<StrikeSearchProfile>(encoded).unwrap_err();
        assert!(error.to_string().contains(expected));
        assert!(decoded_error.to_string().contains(expected));
    }
}
