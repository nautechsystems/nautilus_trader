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

//! Tick scheme definitions for price-level navigation.

use std::{
    fmt::Display,
    str::FromStr,
    sync::{LazyLock, PoisonError, RwLock},
};

use ahash::AHashMap;
use nautilus_core::correctness::{
    CorrectnessError, CorrectnessResult, check_in_range_inclusive_u8, check_predicate_true,
    check_valid_string_ascii, check_valid_string_ascii_optional,
};
use rust_decimal::{Decimal, RoundingStrategy, prelude::ToPrimitive};
use thiserror::Error;

#[cfg(not(feature = "high-precision"))]
use crate::types::fixed::{check_fixed_raw_i64 as check_fixed_raw, f64_to_fixed_i64};
#[cfg(feature = "high-precision")]
use crate::types::fixed::{check_fixed_raw_i128 as check_fixed_raw, f64_to_fixed_i128};
use crate::{
    enums::OrderSide,
    types::{
        Price,
        fixed::{FIXED_PRECISION, FIXED_SCALAR, POWERS_OF_10, check_fixed_precision},
        price::{PRICE_MAX, PRICE_MIN, PRICE_RAW_MAX, PRICE_RAW_MIN, PriceRaw},
    },
};

pub trait TickSchemeRule: Display {
    fn next_bid_price(&self, value: f64, n: i32, precision: u8) -> Option<Price>;

    fn next_ask_price(&self, value: f64, n: i32, precision: u8) -> Option<Price>;

    /// Navigates the tick grid from a decimal limit price.
    fn next_price_from_decimal(
        &self,
        _side: OrderSide,
        _value: Decimal,
        _n: i32,
        _precision: u8,
    ) -> Option<Price> {
        None
    }
}

/// Error returned when tick scheme construction or parsing fails.
#[derive(Clone, Debug, PartialEq, Error)]
pub enum TickSchemeError {
    /// A fixed tick size was not positive.
    #[error("tick must be positive")]
    TickNotPositive {
        /// The invalid tick size.
        tick: Price,
    },
    /// No tier definitions were supplied.
    #[error("tiers must not be empty")]
    EmptyTiers,
    /// A tier contained a NaN value.
    #[error("tier {index}: values must not be NaN")]
    TierValuesNaN {
        /// The invalid tier index.
        index: usize,
        /// The tier start value.
        start: f64,
        /// The tier stop value.
        stop: f64,
        /// The tier step value.
        step: f64,
    },
    /// A tier start was not less than its stop.
    #[error("tier {index}: start ({start}) must be less than stop ({stop})")]
    TierStartNotLessThanStop {
        /// The invalid tier index.
        index: usize,
        /// The tier start value.
        start: f64,
        /// The tier stop value.
        stop: f64,
    },
    /// A tier step was not positive.
    #[error("tier {index}: step ({step}) must be positive")]
    TierStepNotPositive {
        /// The invalid tier index.
        index: usize,
        /// The tier step value.
        step: f64,
    },
    /// A finite tier step was not smaller than the tier range.
    #[error("tier {index}: step ({step}) must be less than range ({stop} - {start} = {range})")]
    TierStepNotLessThanRange {
        /// The invalid tier index.
        index: usize,
        /// The tier start value.
        start: f64,
        /// The tier stop value.
        stop: f64,
        /// The tier step value.
        step: f64,
        /// The tier range.
        range: f64,
    },
    /// A tier overlaps the previous tier.
    #[error("tier {index}: start ({start}) overlaps previous tier stop ({prev_stop})")]
    TierOverlapsPrevious {
        /// The invalid tier index.
        index: usize,
        /// The tier start value.
        start: f64,
        /// The previous tier stop value.
        prev_stop: f64,
    },
    /// A tier start was outside the representable price range.
    #[error("tier {index}: start ({start}) outside Price range")]
    TierStartOutsidePriceRange {
        /// The invalid tier index.
        index: usize,
        /// The tier start value.
        start: f64,
    },
    /// A tier stop was outside the representable price range.
    #[error("tier {index}: stop ({stop}) outside Price range")]
    TierStopOutsidePriceRange {
        /// The invalid tier index.
        index: usize,
        /// The tier stop value.
        stop: f64,
    },
    /// The requested price precision is invalid.
    #[error("{source}")]
    InvalidPrecision {
        /// The source correctness error.
        #[source]
        source: CorrectnessError,
    },
    /// The fixed tick cannot be represented at the requested precision.
    #[error("tick {tick} cannot be represented at precision {precision}")]
    TickNotRepresentable {
        /// The invalid tick size.
        tick: Price,
        /// The requested price precision.
        precision: u8,
    },
    /// A tick scheme name was invalid.
    #[error("{source}")]
    InvalidName {
        /// The source correctness error.
        #[source]
        source: CorrectnessError,
    },
    /// A tick scheme name was already registered.
    #[error("tick scheme {name} is already registered")]
    DuplicateName {
        /// The normalized duplicate name.
        name: String,
    },
    /// Tier expansion produced no ticks.
    #[error("tier expansion produced no ticks")]
    EmptyTickExpansion,
    /// An expanded tick value was outside the representable price range.
    #[error("expanded tick value {value} outside Price range")]
    ExpandedTickOutsidePriceRange {
        /// The invalid expanded tick value.
        value: f64,
    },
    /// The requested tick scheme name is not registered.
    #[error("unknown tick scheme {name}")]
    UnknownName {
        /// The requested tick scheme name.
        name: String,
    },
    /// Expanded ticks were not strictly increasing.
    #[error("tick at index {index} is not greater than the previous tick")]
    TicksNotIncreasing {
        /// The invalid tick index.
        index: usize,
    },
}

pub const BETFAIR_TICK_SCHEME_NAME: &str = "BETFAIR";
pub const TOPIX100_TICK_SCHEME_NAME: &str = "TOPIX100";
pub const CRYPTO_0_01_TICK_SCHEME_NAME: &str = "CRYPTO_0_01";
pub const FOREX_3DECIMAL_TICK_SCHEME_NAME: &str = "FOREX_3DECIMAL";
pub const FOREX_5DECIMAL_TICK_SCHEME_NAME: &str = "FOREX_5DECIMAL";
pub const FIXED_TICK_SCHEME_NAME: &str = "FIXED";
pub const FIXED_PRECISION_TICK_SCHEME_PREFIX: &str = "FIXED_PRECISION_";
pub const SIGNIFICANT_FIGURES_TICK_SCHEME_NAME: &str = "SIGNIFICANT_FIGURES_5";
pub const SIGNIFICANT_FIGURES_TICK_SCHEME_DIGITS: u32 = 5;

static SIGNIFICANT_FIGURES_TICK_SCHEME: TickScheme = TickScheme::SignificantFigures;

/// Prefix of a name that describes its own open-ended tiered scheme, see [`TieredTickScheme`].
pub const TIERED_TICK_SCHEME_PREFIX: &str = "TIERED_";

// Bounds the ticks a `TIERED_` name expands to below its last band
const TIERED_NAME_TICKS_MAX: usize = 1_000_000;

const BETFAIR_PRICE_TIERS: [(f64, f64, f64); 10] = [
    (1.01, 2.0, 0.01),
    (2.0, 3.0, 0.02),
    (3.0, 4.0, 0.05),
    (4.0, 6.0, 0.1),
    (6.0, 10.0, 0.2),
    (10.0, 20.0, 0.5),
    (20.0, 30.0, 1.0),
    (30.0, 50.0, 2.0),
    (50.0, 100.0, 5.0),
    (100.0, 1010.0, 10.0),
];

pub static BETFAIR_TICK_SCHEME: LazyLock<TieredTickScheme> = LazyLock::new(|| {
    TieredTickScheme::new(&BETFAIR_PRICE_TIERS, 2, 100)
        .expect("BETFAIR tick scheme tiers are valid by construction")
});

pub static TOPIX100_TICK_SCHEME: LazyLock<TieredTickScheme> = LazyLock::new(|| {
    TieredTickScheme::new(
        &[
            (0.1, 1_000.0, 0.1),
            (1_000.0, 3_000.0, 0.5),
            (3_000.0, 10_000.0, 1.0),
            (10_000.0, 30_000.0, 5.0),
            (30_000.0, 100_000.0, 10.0),
            (100_000.0, 300_000.0, 50.0),
            (300_000.0, 1_000_000.0, 100.0),
            (1_000_000.0, 3_000_000.0, 500.0),
            (3_000_000.0, 10_000_000.0, 1_000.0),
            (10_000_000.0, 30_000_000.0, 5_000.0),
            (30_000_000.0, f64::INFINITY, 10_000.0),
        ],
        4,
        10_000,
    )
    .expect("TOPIX100 tick scheme tiers are valid by construction")
});

static FIXED_TICK_SCHEME: LazyLock<FixedTickScheme> =
    LazyLock::new(|| FixedTickScheme::new(Price::from("1")).expect("fixed tick scheme is valid"));

pub(crate) static CRYPTO_0_01_TICK_SCHEME: LazyLock<FixedTickScheme> = LazyLock::new(|| {
    FixedTickScheme::new(Price::from("0.01")).expect("crypto tick scheme is valid")
});

static FIXED_PRECISION_TICK_SCHEMES: LazyLock<Vec<FixedTickScheme>> = LazyLock::new(|| {
    (0..=FIXED_PRECISION)
        .map(|precision| {
            let raw = PriceRaw::pow(10, u32::from(FIXED_PRECISION - precision));
            let tick = Price::from_raw(raw, precision);
            FixedTickScheme::new(tick).expect("fixed precision tick scheme is valid")
        })
        .collect()
});

static TICK_SCHEMES: LazyLock<RwLock<AHashMap<String, &'static TickScheme>>> =
    LazyLock::new(|| RwLock::new(AHashMap::new()));

/// Fixed price grid with an exact, positive tick size.
///
/// Navigation returns `None` if the requested output precision cannot represent the tick exactly.
#[derive(Clone, Copy, Debug, Eq)]
pub struct FixedTickScheme {
    tick: Price,
}

impl FixedTickScheme {
    /// Creates a new [`FixedTickScheme`] with the given tick size.
    ///
    /// # Errors
    ///
    /// Returns an error if the tick is not positive, is outside the representable price range,
    /// has invalid precision, or contains fractional digits beyond its precision.
    pub fn new(tick: Price) -> Result<Self, TickSchemeError> {
        check_in_range_inclusive_u8(tick.precision, 0, FIXED_PRECISION, "precision")
            .map_err(|source| TickSchemeError::InvalidPrecision { source })?;

        if tick.is_zero() || tick.is_negative() {
            return Err(TickSchemeError::TickNotPositive { tick });
        }

        if tick > Price::max(tick.precision) || fixed_tick_raw(tick, tick.precision).is_none() {
            return Err(TickSchemeError::TickNotRepresentable {
                tick,
                precision: tick.precision,
            });
        }

        Ok(Self { tick })
    }

    /// Creates a fixed tick scheme with an explicit default output precision.
    ///
    /// # Errors
    ///
    /// Returns an error if the tick is invalid, the output precision is invalid,
    /// or the tick is not exactly representable at that precision.
    pub fn new_with_precision(tick: Price, price_precision: u8) -> Result<Self, TickSchemeError> {
        Self::new(tick)?;
        check_in_range_inclusive_u8(price_precision, 0, FIXED_PRECISION, "precision")
            .map_err(|source| TickSchemeError::InvalidPrecision { source })?;

        if fixed_tick_raw(tick, price_precision).is_none() {
            return Err(TickSchemeError::TickNotRepresentable {
                tick,
                precision: price_precision,
            });
        }

        Ok(Self {
            tick: Price::from_raw(tick.raw(), price_precision),
        })
    }

    /// Returns the fixed tick size.
    #[must_use]
    pub const fn tick(&self) -> Price {
        self.tick
    }

    /// Returns the default output price precision.
    #[must_use]
    pub const fn precision(&self) -> u8 {
        self.tick.precision
    }
}

impl PartialEq for FixedTickScheme {
    fn eq(&self, other: &Self) -> bool {
        self.tick == other.tick && self.precision() == other.precision()
    }
}

impl TickSchemeRule for FixedTickScheme {
    #[inline(always)]
    fn next_bid_price(&self, value: f64, n: i32, precision: u8) -> Option<Price> {
        fixed_next_price(OrderSide::Buy, self.tick, value, n, precision)
    }

    #[inline(always)]
    fn next_ask_price(&self, value: f64, n: i32, precision: u8) -> Option<Price> {
        fixed_next_price(OrderSide::Sell, self.tick, value, n, precision)
    }

    fn next_price_from_decimal(
        &self,
        side: OrderSide,
        value: Decimal,
        n: i32,
        precision: u8,
    ) -> Option<Price> {
        next_price_on_increment(side, value, n, self.tick, precision)
    }
}

impl Display for FixedTickScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(FIXED_TICK_SCHEME_NAME)
    }
}

/// Tick scheme with price-dependent tick sizes.
///
/// Stores expanded ticks as raw fixed-point integers for exact comparison
/// and fast binary search. Each tier defines a (start, stop, step) range
/// that is expanded at construction.
///
/// A name such as `TIERED_0:0.0001_1:0.01` describes its own open-ended scheme. Each
/// `_`-separated band is `low:step`, with strictly increasing lows. A band holds the prices from
/// its low in steps up to the next band's low, and the last band continues without bound, past
/// the ticks that [`Self::ticks`] and [`Self::max_price`] report. Such a name resolves wherever
/// it is read, without prior registration, so instruments that carry it can be persisted and
/// restored in any process.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TieredTickScheme {
    ticks: Vec<PriceRaw>,
    precision: u8,
    tail_step: Option<PriceRaw>,
}

impl TieredTickScheme {
    /// Creates a new [`TieredTickScheme`] from tier definitions.
    ///
    /// Each tier is `(start, stop, step)` where `start < stop` and `step > 0`.
    /// Use `f64::INFINITY` for the last tier's stop value.
    ///
    /// # Errors
    ///
    /// Returns an error if any tier is invalid or contains out-of-range values.
    pub fn new(
        tiers: &[(f64, f64, f64)],
        price_precision: u8,
        max_ticks_per_tier: usize,
    ) -> Result<Self, TickSchemeError> {
        if tiers.is_empty() {
            return Err(TickSchemeError::EmptyTiers);
        }

        let mut prev_stop = None;
        for (index, &tier) in tiers.iter().enumerate() {
            Self::check_tier(index, tier, prev_stop)?;
            prev_stop = Some(tier.1);
        }

        let _ = Price::new_checked(0.0, price_precision)
            .map_err(|source| TickSchemeError::InvalidPrecision { source })?;

        let ticks = Self::build_ticks(tiers, price_precision, max_ticks_per_tier)?;
        if ticks.is_empty() {
            return Err(TickSchemeError::EmptyTickExpansion);
        }

        Ok(Self {
            ticks,
            precision: price_precision,
            tail_step: None,
        })
    }

    /// Reconstructs a tiered scheme from exact expanded prices.
    ///
    /// # Errors
    ///
    /// Returns an error if ticks are empty, are not strictly increasing, or cannot
    /// be represented exactly at the requested price precision.
    pub fn from_ticks(ticks: Vec<Price>, price_precision: u8) -> Result<Self, TickSchemeError> {
        check_in_range_inclusive_u8(price_precision, 0, FIXED_PRECISION, "precision")
            .map_err(|source| TickSchemeError::InvalidPrecision { source })?;

        if ticks.is_empty() {
            return Err(TickSchemeError::EmptyTickExpansion);
        }

        let mut raw_ticks = Vec::with_capacity(ticks.len());

        for (index, tick) in ticks.into_iter().enumerate() {
            if !(PRICE_RAW_MIN..=PRICE_RAW_MAX).contains(&tick.raw())
                || fixed_tick_raw(tick, tick.precision).is_none()
                || fixed_tick_raw(tick, price_precision).is_none()
            {
                return Err(TickSchemeError::TickNotRepresentable {
                    tick,
                    precision: price_precision,
                });
            }

            if raw_ticks
                .last()
                .is_some_and(|previous| *previous >= tick.raw())
            {
                return Err(TickSchemeError::TicksNotIncreasing { index });
            }

            raw_ticks.push(tick.raw());
        }

        Ok(Self {
            ticks: raw_ticks,
            precision: price_precision,
            tail_step: None,
        })
    }

    /// Returns whether the last band continues without bound, which only a `TIERED_` name
    /// describes.
    #[must_use]
    pub fn is_open_ended(&self) -> bool {
        self.tail_step.is_some()
    }

    // Expands `(low, step)` bands exactly at the finest precision they use, the last band
    // continuing without bound
    fn from_bands(bands: &[(Decimal, Decimal)]) -> Option<Self> {
        let scale = bands
            .iter()
            .flat_map(|(low, step)| [low.normalize().scale(), step.normalize().scale()])
            .max()?;
        let precision = u8::try_from(scale)
            .ok()
            .filter(|precision| *precision <= FIXED_PRECISION)?;
        let raw = |value: Decimal| {
            Price::from_decimal_dp(value, precision)
                .ok()
                .map(|price| price.raw)
        };

        // Counting the ticks first rejects a name over the cap without expanding it
        let mut tick_count: usize = 1;

        for (index, &(low, step)) in bands.iter().enumerate() {
            if step <= Decimal::ZERO || index > 0 && bands[index - 1].0 >= low {
                return None;
            }

            if let Some(&(next_low, _)) = bands.get(index + 1) {
                let band_ticks = next_low.checked_sub(low)?.checked_div(step)?.ceil();
                tick_count = tick_count.checked_add(usize::try_from(band_ticks).ok()?)?;
                if tick_count > TIERED_NAME_TICKS_MAX + 1 {
                    return None;
                }
            }
        }

        let mut ticks = Vec::with_capacity(tick_count);
        let mut tail_step = None;

        for (index, &(low, step)) in bands.iter().enumerate() {
            let (low, step) = (raw(low)?, raw(step)?);
            let Some(&(next_low, _)) = bands.get(index + 1) else {
                ticks.push(low);
                tail_step = Some(step);
                break;
            };

            let next_low = raw(next_low)?;
            let mut tick = low;
            while tick < next_low {
                ticks.push(tick);
                tick = tick.checked_add(step)?;
            }
        }

        Some(Self {
            ticks,
            precision,
            tail_step,
        })
    }

    fn check_tier(
        index: usize,
        (start, stop, step): (f64, f64, f64),
        prev_stop: Option<f64>,
    ) -> Result<(), TickSchemeError> {
        if start.is_nan() || stop.is_nan() || step.is_nan() {
            return Err(TickSchemeError::TierValuesNaN {
                index,
                start,
                stop,
                step,
            });
        }

        if start >= stop {
            return Err(TickSchemeError::TierStartNotLessThanStop { index, start, stop });
        }

        if step <= 0.0 {
            return Err(TickSchemeError::TierStepNotPositive { index, step });
        }

        if !stop.is_infinite() && step >= (stop - start) {
            return Err(TickSchemeError::TierStepNotLessThanRange {
                index,
                start,
                stop,
                step,
                range: stop - start,
            });
        }

        if let Some(prev_stop) = prev_stop
            && start < prev_stop
        {
            return Err(TickSchemeError::TierOverlapsPrevious {
                index,
                start,
                prev_stop,
            });
        }

        if !(PRICE_MIN..=PRICE_MAX).contains(&start) {
            return Err(TickSchemeError::TierStartOutsidePriceRange { index, start });
        }

        if !stop.is_infinite() && !(PRICE_MIN..=PRICE_MAX).contains(&stop) {
            return Err(TickSchemeError::TierStopOutsidePriceRange { index, stop });
        }

        Ok(())
    }

    fn build_ticks(
        tiers: &[(f64, f64, f64)],
        precision: u8,
        max_ticks_per_tier: usize,
    ) -> Result<Vec<PriceRaw>, TickSchemeError> {
        let mut all_ticks = Vec::new();

        for &(start, stop, step) in tiers {
            let effective_stop = if stop.is_infinite() {
                start + (max_ticks_per_tier.saturating_add(1) as f64) * step
            } else {
                stop
            };

            let mut i = 0;
            while i < max_ticks_per_tier {
                let value = start + (i as f64) * step;
                if value >= effective_stop {
                    break;
                }

                if !(PRICE_MIN..=PRICE_MAX).contains(&value) {
                    return Err(TickSchemeError::ExpandedTickOutsidePriceRange { value });
                }

                let raw = f64_to_raw(value, precision);
                if all_ticks.last() != Some(&raw) {
                    all_ticks.push(raw);
                }

                i += 1;
            }
        }

        Ok(all_ticks)
    }

    #[inline(always)]
    fn price_at(&self, index: usize) -> Price {
        Price {
            raw: self.ticks[index],
            precision: self.precision,
        }
    }

    /// Returns the expanded ticks as `Price` objects.
    #[must_use]
    pub fn ticks(&self) -> Vec<Price> {
        self.ticks
            .iter()
            .map(|&raw| Price {
                raw,
                precision: self.precision,
            })
            .collect()
    }

    /// Returns the number of ticks.
    #[must_use]
    pub fn tick_count(&self) -> usize {
        self.ticks.len()
    }

    /// Returns the minimum tick price.
    #[must_use]
    pub fn min_price(&self) -> Price {
        self.price_at(0)
    }

    /// Returns the maximum tick price.
    #[must_use]
    pub fn max_price(&self) -> Price {
        self.price_at(self.ticks.len() - 1)
    }

    /// Returns the price precision.
    #[must_use]
    pub fn precision(&self) -> u8 {
        self.precision
    }

    /// Creates the TOPIX100 tick scheme.
    ///
    /// # Panics
    ///
    /// Panics if the hardcoded TOPIX100 tiers fail validation (should not happen).
    #[must_use]
    pub fn topix100() -> Self {
        TOPIX100_TICK_SCHEME.clone()
    }

    /// Creates the BETFAIR tick scheme.
    ///
    /// # Panics
    ///
    /// Panics if the hardcoded BETFAIR tiers fail validation (should not happen).
    #[must_use]
    pub fn betfair() -> Self {
        BETFAIR_TICK_SCHEME.clone()
    }
}

impl TickSchemeRule for TieredTickScheme {
    fn next_bid_price(&self, value: f64, n: i32, precision: u8) -> Option<Price> {
        if value.is_nan() {
            return None;
        }

        let raw = limit_raw(OrderSide::Buy, value, self.precision);
        let tick = self.next_price_from_raw(OrderSide::Buy, raw, n)?;
        tick_at_precision(tick, precision)
    }

    fn next_ask_price(&self, value: f64, n: i32, precision: u8) -> Option<Price> {
        if value.is_nan() {
            return None;
        }

        let raw = limit_raw(OrderSide::Sell, value, self.precision);
        let tick = self.next_price_from_raw(OrderSide::Sell, raw, n)?;
        tick_at_precision(tick, precision)
    }

    fn next_price_from_decimal(
        &self,
        side: OrderSide,
        value: Decimal,
        n: i32,
        precision: u8,
    ) -> Option<Price> {
        let raw = saturate_limit_raw(
            decimal_limit_raw(side, value, FIXED_PRECISION),
            value.is_sign_negative(),
        );
        let tick = self.next_price_from_raw(side, raw, n)?;
        Price::from_raw_checked(tick_raw_at_precision(tick, precision)?, precision).ok()
    }
}

impl TieredTickScheme {
    fn next_price_from_raw(&self, side: OrderSide, raw: PriceRaw, n: i32) -> Option<Price> {
        let n = usize::try_from(n).ok()?;
        let last_index = self.ticks.len() - 1;
        let last = self.ticks[last_index];

        // Past the last tick an open-ended scheme indexes its tail grid from the last tick
        let target = match (side, self.tail_step) {
            (OrderSide::Buy, Some(step)) if raw > last => last_index
                .checked_add(usize::try_from(raw.checked_sub(last)? / step).ok()?)?
                .checked_sub(n)?,
            (OrderSide::Sell, Some(step)) if raw > last => {
                let distance = raw.checked_sub(last)?;
                let offset = distance / step + PriceRaw::from(distance % step != 0);
                last_index
                    .checked_add(usize::try_from(offset).ok()?)?
                    .checked_add(n)?
            }
            (OrderSide::Buy, _) => self
                .ticks
                .partition_point(|&tick| tick <= raw)
                .checked_sub(1)?
                .checked_sub(n)?,
            (OrderSide::Sell, _) => self
                .ticks
                .partition_point(|&tick| tick < raw)
                .checked_add(n)?,
        };

        if target <= last_index {
            return Some(self.price_at(target));
        }

        let steps = PriceRaw::try_from(target - last_index).ok()?;
        let raw = last.checked_add(self.tail_step?.checked_mul(steps)?)?;
        Price::from_raw_checked(raw, self.precision).ok()
    }
}

impl Display for TieredTickScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "TIERED")
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TickScheme {
    Fixed(FixedTickScheme),
    Tiered(TieredTickScheme),
    Betfair,
    Crypto,
    /// A price grid with a decimal cap and up to five significant figures for fractional prices.
    /// Integer prices are valid at any magnitude within the price range.
    SignificantFigures,
}

impl TickSchemeRule for TickScheme {
    #[inline(always)]
    fn next_bid_price(&self, value: f64, n: i32, precision: u8) -> Option<Price> {
        match self {
            Self::Fixed(scheme) => scheme.next_bid_price(value, n, precision),
            Self::Tiered(scheme) => scheme.next_bid_price(value, n, precision),
            Self::Betfair => BETFAIR_TICK_SCHEME.next_bid_price(value, n, precision),
            Self::Crypto => CRYPTO_0_01_TICK_SCHEME.next_bid_price(value, n, precision),
            Self::SignificantFigures => self.next_price_from_decimal(
                OrderSide::Buy,
                Decimal::try_from(value).ok()?,
                n,
                precision,
            ),
        }
    }

    #[inline(always)]
    fn next_ask_price(&self, value: f64, n: i32, precision: u8) -> Option<Price> {
        match self {
            Self::Fixed(scheme) => scheme.next_ask_price(value, n, precision),
            Self::Tiered(scheme) => scheme.next_ask_price(value, n, precision),
            Self::Betfair => BETFAIR_TICK_SCHEME.next_ask_price(value, n, precision),
            Self::Crypto => CRYPTO_0_01_TICK_SCHEME.next_ask_price(value, n, precision),
            Self::SignificantFigures => self.next_price_from_decimal(
                OrderSide::Sell,
                Decimal::try_from(value).ok()?,
                n,
                precision,
            ),
        }
    }

    fn next_price_from_decimal(
        &self,
        side: OrderSide,
        value: Decimal,
        n: i32,
        precision: u8,
    ) -> Option<Price> {
        match self {
            Self::Fixed(scheme) => scheme.next_price_from_decimal(side, value, n, precision),
            Self::Tiered(scheme) => scheme.next_price_from_decimal(side, value, n, precision),
            Self::Betfair => BETFAIR_TICK_SCHEME.next_price_from_decimal(side, value, n, precision),
            Self::Crypto => {
                CRYPTO_0_01_TICK_SCHEME.next_price_from_decimal(side, value, n, precision)
            }
            Self::SignificantFigures => next_significant_figures_price(side, value, n, precision),
        }
    }
}

impl Display for TickScheme {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Fixed(scheme) => write!(f, "{scheme}"),
            Self::Tiered(scheme) => write!(f, "{scheme}"),
            Self::Betfair => write!(f, "{BETFAIR_TICK_SCHEME_NAME}"),
            Self::Crypto => write!(f, "{CRYPTO_0_01_TICK_SCHEME_NAME}"),
            Self::SignificantFigures => write!(f, "{SIGNIFICANT_FIGURES_TICK_SCHEME_NAME}"),
        }
    }
}

impl FromStr for TickScheme {
    type Err = TickSchemeError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_uppercase().as_str() {
            FIXED_TICK_SCHEME_NAME => Ok(Self::Fixed(*FIXED_TICK_SCHEME)),
            FOREX_3DECIMAL_TICK_SCHEME_NAME => Ok(Self::Fixed(FIXED_PRECISION_TICK_SCHEMES[3])),
            FOREX_5DECIMAL_TICK_SCHEME_NAME => Ok(Self::Fixed(FIXED_PRECISION_TICK_SCHEMES[5])),
            TOPIX100_TICK_SCHEME_NAME => Ok(Self::Tiered(TieredTickScheme::topix100())),
            BETFAIR_TICK_SCHEME_NAME => Ok(Self::Betfair),
            CRYPTO_0_01_TICK_SCHEME_NAME => Ok(Self::Crypto),
            SIGNIFICANT_FIGURES_TICK_SCHEME_NAME => Ok(Self::SignificantFigures),
            name => {
                if let Some(precision) = parse_fixed_precision_name_ignore_ascii_case(name)
                    && precision <= FIXED_PRECISION
                {
                    return Ok(Self::Fixed(
                        FIXED_PRECISION_TICK_SCHEMES[usize::from(precision)],
                    ));
                }

                if let Some(scheme) = TICK_SCHEMES
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(name)
                {
                    return Ok((*scheme).clone());
                }

                if let Some(scheme) = register_tiered_name(name) {
                    return Ok(scheme.clone());
                }

                Err(TickSchemeError::UnknownName {
                    name: s.to_string(),
                })
            }
        }
    }
}

/// Returns a registered tick scheme rule by name.
#[must_use]
pub fn tick_scheme_rule_from_name(name: &str) -> Option<&'static dyn TickSchemeRule> {
    let name = name.trim();
    if name.eq_ignore_ascii_case(FIXED_TICK_SCHEME_NAME) {
        Some(&*FIXED_TICK_SCHEME)
    } else if name.eq_ignore_ascii_case(FOREX_3DECIMAL_TICK_SCHEME_NAME) {
        Some(&FIXED_PRECISION_TICK_SCHEMES[3])
    } else if name.eq_ignore_ascii_case(FOREX_5DECIMAL_TICK_SCHEME_NAME) {
        Some(&FIXED_PRECISION_TICK_SCHEMES[5])
    } else if name.eq_ignore_ascii_case(TOPIX100_TICK_SCHEME_NAME) {
        Some(&*TOPIX100_TICK_SCHEME)
    } else if name.eq_ignore_ascii_case(BETFAIR_TICK_SCHEME_NAME) {
        Some(&*BETFAIR_TICK_SCHEME)
    } else if name.eq_ignore_ascii_case(CRYPTO_0_01_TICK_SCHEME_NAME) {
        Some(&*CRYPTO_0_01_TICK_SCHEME)
    } else if name.eq_ignore_ascii_case(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME) {
        Some(&SIGNIFICANT_FIGURES_TICK_SCHEME)
    } else {
        parse_fixed_precision_name_ignore_ascii_case(name)
            .and_then(|precision| {
                FIXED_PRECISION_TICK_SCHEMES
                    .get(usize::from(precision))
                    .map(|scheme| scheme as &dyn TickSchemeRule)
            })
            .or_else(|| {
                let name = name.to_ascii_uppercase();
                let registered = TICK_SCHEMES
                    .read()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get(&name)
                    .copied();
                registered
                    .or_else(|| register_tiered_name(&name))
                    .map(|scheme| scheme as &dyn TickSchemeRule)
            })
    }
}

// Registers the scheme an uppercase `TIERED_` name describes on first use; concurrent first
// uses keep the scheme registered first
fn register_tiered_name(name: &str) -> Option<&'static TickScheme> {
    let bands = name
        .strip_prefix(TIERED_TICK_SCHEME_PREFIX)?
        .split('_')
        .map(|band| {
            let (low, step) = band.split_once(':')?;
            Some((Decimal::from_str(low).ok()?, Decimal::from_str(step).ok()?))
        })
        .collect::<Option<Vec<_>>>()?;
    let scheme = TieredTickScheme::from_bands(&bands)?;

    let mut schemes = TICK_SCHEMES.write().unwrap_or_else(PoisonError::into_inner);
    Some(
        *schemes
            .entry(name.to_string())
            .or_insert_with(|| Box::leak(Box::new(TickScheme::Tiered(scheme)))),
    )
}

/// Registers a named tick scheme for the lifetime of the process.
///
/// Names are trimmed and matched without regard to ASCII case. Registered names,
/// including built-in names and aliases, cannot be replaced or removed.
///
/// # Errors
///
/// Returns an error if the name is invalid or already registered.
pub fn register_tick_scheme(name: &str, scheme: TickScheme) -> Result<(), TickSchemeError> {
    let name = name.trim().to_ascii_uppercase();
    check_valid_string_ascii(&name, "name")
        .map_err(|source| TickSchemeError::InvalidName { source })?;

    if tick_scheme_rule_from_name(&name).is_some() {
        return Err(TickSchemeError::DuplicateName { name });
    }

    let mut schemes = TICK_SCHEMES.write().unwrap_or_else(PoisonError::into_inner);
    if schemes.contains_key(&name) {
        return Err(TickSchemeError::DuplicateName { name });
    }

    // The registry is append-only so borrowed rules remain valid after the lock is released
    schemes.insert(name, Box::leak(Box::new(scheme)));
    Ok(())
}

/// Returns a copy of a registered scheme, matching trimmed names without regard to ASCII case.
#[must_use]
pub fn get_tick_scheme(name: &str) -> Option<TickScheme> {
    name.parse().ok()
}

/// Returns all registered names in uppercase, sorted lexicographically.
#[must_use]
pub fn list_tick_schemes() -> Vec<String> {
    let mut names: Vec<String> = [
        FIXED_TICK_SCHEME_NAME,
        FOREX_3DECIMAL_TICK_SCHEME_NAME,
        FOREX_5DECIMAL_TICK_SCHEME_NAME,
        TOPIX100_TICK_SCHEME_NAME,
        BETFAIR_TICK_SCHEME_NAME,
        CRYPTO_0_01_TICK_SCHEME_NAME,
        SIGNIFICANT_FIGURES_TICK_SCHEME_NAME,
    ]
    .into_iter()
    .map(String::from)
    .chain(
        (0..=FIXED_PRECISION)
            .map(|precision| format!("{FIXED_PRECISION_TICK_SCHEME_PREFIX}{precision}")),
    )
    .collect();
    names.extend(
        TICK_SCHEMES
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .keys()
            .cloned(),
    );
    names.sort_unstable();
    names
}

/// Validates an optional tick scheme name.
///
/// # Errors
///
/// Returns an error if the name is not valid ASCII or does not identify a registered scheme.
pub fn check_tick_scheme<T: AsRef<str> + Copy>(tick_scheme: Option<T>) -> CorrectnessResult<()> {
    check_valid_string_ascii_optional(tick_scheme, "tick_scheme")?;

    if let Some(name) = tick_scheme {
        check_predicate_true(
            tick_scheme_rule_from_name(name.as_ref()).is_some(),
            "tick_scheme not found in tick schemes",
        )?;
    }

    Ok(())
}

/// Converts an f64 value to a `PriceRaw` fixed-point integer.
#[inline(always)]
fn f64_to_raw(value: f64, precision: u8) -> PriceRaw {
    #[cfg(feature = "high-precision")]
    {
        f64_to_fixed_i128(value, precision)
    }

    #[cfg(not(feature = "high-precision"))]
    {
        f64_to_fixed_i64(value, precision)
    }
}

fn parse_fixed_precision_name_ignore_ascii_case(name: &str) -> Option<u8> {
    let prefix_len = FIXED_PRECISION_TICK_SCHEME_PREFIX.len();
    let prefix = name.get(..prefix_len)?;
    if !prefix.eq_ignore_ascii_case(FIXED_PRECISION_TICK_SCHEME_PREFIX) {
        return None;
    }

    name.get(prefix_len..)?.parse::<u8>().ok()
}

fn next_significant_figures_price(
    side: OrderSide,
    value: Decimal,
    n: i32,
    precision: u8,
) -> Option<Price> {
    const FIRST_TICK_IN_DECADE: i64 = 10_i64.pow(SIGNIFICANT_FIGURES_TICK_SCHEME_DIGITS - 1);
    const TICKS_PER_DECADE: i64 = 9 * FIRST_TICK_IN_DECADE;

    let n = i64::from(u32::try_from(n).ok()?);
    let precision = i64::from(precision);
    let value = value.max(Decimal::ZERO);
    let band = if value.is_zero() {
        0
    } else {
        let magnitude =
            i64::from(value.mantissa().unsigned_abs().ilog10()) - i64::from(value.scale());
        (magnitude + precision + 1 - i64::from(SIGNIFICANT_FIGURES_TICK_SCHEME_DIGITS))
            .clamp(0, precision)
    };

    let units = value.checked_div(decimal_power_of_ten(band - precision)?)?;
    let indexed_band = band * TICKS_PER_DECADE;

    // Each band adds the same number of ticks until the step reaches one.
    let index = match side {
        OrderSide::Buy => indexed_band.checked_add(units.floor().to_i64()?)? - n,
        OrderSide::Sell => indexed_band
            .checked_add(units.ceil().to_i64()?)?
            .max(1)
            .checked_add(n)?,
    };

    if index < 1 {
        return None;
    }

    let band = ((index - FIRST_TICK_IN_DECADE) / TICKS_PER_DECADE).clamp(0, precision);
    let units = Decimal::from(index - band * TICKS_PER_DECADE);
    let price = units.checked_mul(decimal_power_of_ten(band - precision)?)?;
    Price::from_decimal_dp(price, u8::try_from(precision).ok()?).ok()
}

fn decimal_power_of_ten(exponent: i64) -> Option<Decimal> {
    if exponent < 0 {
        Decimal::try_from_i128_with_scale(1, u32::try_from(-exponent).ok()?).ok()
    } else {
        let mantissa = 10_i128.checked_pow(u32::try_from(exponent).ok()?)?;
        Decimal::try_from_i128_with_scale(mantissa, 0).ok()
    }
}

pub(super) fn next_price_on_increment(
    side: OrderSide,
    value: Decimal,
    n: i32,
    increment: Price,
    precision: u8,
) -> Option<Price> {
    let tick = tick_raw_at_precision(increment, precision)?;
    #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
    let value = PriceRaw::try_from(decimal_limit_raw(
        side,
        value,
        precision.max(FIXED_PRECISION),
    )?)
    .ok()?;
    let raw = next_price_on_raw_grid(side, value, tick, n)?;

    price_from_raw_checked(raw, precision)
}

fn fixed_next_price(
    side: OrderSide,
    tick: Price,
    value: f64,
    n: i32,
    precision: u8,
) -> Option<Price> {
    let tick_raw = fixed_tick_raw(tick, precision)?;
    let value_raw = price_limit_raw(side, value, precision)?;
    let raw = next_price_on_raw_grid(side, value_raw, tick_raw, n)?;
    price_from_raw_checked(raw, precision)
}

fn next_price_on_raw_grid(
    side: OrderSide,
    value: PriceRaw,
    tick: PriceRaw,
    n: i32,
) -> Option<PriceRaw> {
    if tick <= 0 {
        return None;
    }

    let offset = PriceRaw::from(u32::try_from(n).ok()?);
    let floor = value.div_euclid(tick);
    let index = match side {
        OrderSide::Buy => floor.checked_sub(offset)?,
        OrderSide::Sell => floor
            .checked_add(PriceRaw::from(u8::from(value.rem_euclid(tick) != 0)))?
            .checked_add(offset)?,
    };

    index.checked_mul(tick)
}

fn decimal_limit_raw(side: OrderSide, value: Decimal, scale: u8) -> Option<i128> {
    let rounding = match side {
        OrderSide::Buy => RoundingStrategy::ToNegativeInfinity,
        OrderSide::Sell => RoundingStrategy::ToPositiveInfinity,
    };

    let scale = u32::from(scale);
    let value = value.round_dp_with_strategy(scale, rounding);

    value
        .mantissa()
        .checked_mul(10_i128.pow(scale - value.scale()))
}

fn saturate_limit_raw(raw: Option<i128>, negative: bool) -> PriceRaw {
    let raw = raw.unwrap_or(if negative { i128::MIN } else { i128::MAX });

    #[cfg(feature = "high-precision")]
    {
        raw
    }

    #[cfg(not(feature = "high-precision"))]
    {
        raw.clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }
}

fn tick_at_precision(tick: Price, precision: u8) -> Option<Price> {
    // Avoids the conversion cost on this hot path
    if precision == tick.precision {
        return Some(tick);
    }

    Price::from_raw_checked(tick_raw_at_precision(tick, precision)?, precision).ok()
}

fn tick_raw_at_precision(tick: Price, precision: u8) -> Option<PriceRaw> {
    check_fixed_precision(tick.precision).ok()?;
    check_fixed_precision(precision).ok()?;
    let source = tick.precision.max(FIXED_PRECISION);
    let target = precision.max(FIXED_PRECISION);
    let factor = PriceRaw::pow(10, u32::from(source.abs_diff(target)));
    let raw = if target >= source {
        tick.raw().checked_mul(factor)?
    } else {
        if tick.raw() % factor != 0 {
            return None;
        }

        tick.raw() / factor
    };

    check_fixed_raw(raw, precision).ok()?;

    Some(raw)
}

fn fixed_tick_raw(tick: Price, precision: u8) -> Option<PriceRaw> {
    if precision > FIXED_PRECISION {
        return None;
    }

    check_fixed_raw(tick.raw(), precision).ok()?;
    Some(tick.raw())
}

/// Converts a floating-point limit price to a raw price for directed rounding.
///
/// Rounding the result down for a buy or up for a sell gives the same price as rounding the exact
/// `value`, on any grid whose prices are representable at `precision`. The nearest double to a
/// price at `precision` counts as that price.
///
/// Returns `None` if `value` is not finite or is outside the representable price range, or if
/// `precision` exceeds [`FIXED_PRECISION`].
#[must_use]
pub fn price_limit_raw(side: OrderSide, value: f64, precision: u8) -> Option<PriceRaw> {
    if precision > FIXED_PRECISION || !(PRICE_MIN..=PRICE_MAX).contains(&value) {
        return None;
    }

    Some(limit_raw(side, value, precision))
}

#[inline(always)]
fn limit_raw(side: OrderSide, value: f64, precision: u8) -> PriceRaw {
    const EXACT_LIMIT: f64 = (1_u64 << 52) as f64;

    let scaled = value * FIXED_SCALAR;
    if scaled.abs() < EXACT_LIMIT {
        let raw = scaled as PriceRaw;
        if raw as f64 / FIXED_SCALAR == value {
            return raw;
        }
    }

    let scale = POWERS_OF_10[usize::from(precision)] as f64;
    let units = (value * scale).round();
    // Leave one bit for rounding the scaled product. Above this threshold
    // an on-grid decimal can land half a unit away from its integer.
    if units.abs() >= EXACT_LIMIT / 2.0 {
        let raw = value
            .to_string()
            .parse::<Decimal>()
            .ok()
            .and_then(|value| decimal_limit_raw(side, value, FIXED_PRECISION));
        return saturate_limit_raw(raw, value.is_sign_negative());
    }

    // Compare at the grid precision before scaling. A single raw unit excludes
    // the nearest boundary when the limit is strictly on the other side.
    let boundary = units / scale;
    let raw = (units as PriceRaw)
        .saturating_mul(POWERS_OF_10[usize::from(FIXED_PRECISION - precision)] as PriceRaw);

    match side {
        OrderSide::Buy if value < boundary => raw.saturating_sub(1),
        OrderSide::Sell if value > boundary => raw.saturating_add(1),
        _ => raw,
    }
}

fn price_from_raw_checked(raw: PriceRaw, precision: u8) -> Option<Price> {
    if !(PRICE_RAW_MIN..=PRICE_RAW_MAX).contains(&raw) {
        return None;
    }

    Some(Price { raw, precision })
}

#[cfg(test)]
mod tests {
    use std::{
        str::FromStr,
        sync::{Arc, Barrier},
    };

    use proptest::prelude::*;
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::instruments::{CurrencyPair, Instrument, stubs::currency_pair_btcusdt};

    #[rstest]
    #[case::below_band_edge(0.99995, "0.9999", "1.0000")]
    #[case::on_band_edge(1.0, "1.0000", "1.0000")]
    #[case::above_band_edge(1.00005, "1.0000", "1.0100")]
    #[case::open_band(250_000.005, "250000.0000", "250000.0100")]
    fn tiered_name_navigates_open_ended_bands(
        #[case] value: f64,
        #[case] bid: &str,
        #[case] ask: &str,
    ) {
        let rule = tick_scheme_rule_from_name("TIERED_0:0.0001_1:0.01").unwrap();

        assert_eq!(rule.next_bid_price(value, 0, 4), Some(Price::from(bid)));
        assert_eq!(rule.next_ask_price(value, 0, 4), Some(Price::from(ask)));
    }

    #[rstest]
    fn tiered_name_steps_across_bands() {
        let rule = tick_scheme_rule_from_name("tiered_0:0.05_5:0.1_20:0.25_100:0.5").unwrap();

        assert_eq!(rule.next_ask_price(4.95, 1, 2), Some(Price::from("5.00")));
        assert_eq!(rule.next_ask_price(4.95, 2, 2), Some(Price::from("5.10")));
        assert_eq!(rule.next_bid_price(5.1, 2, 2), Some(Price::from("4.95")));
        assert_eq!(rule.next_bid_price(100.0, 1, 2), Some(Price::from("99.75")));
        assert_eq!(rule.next_ask_price(99.8, 1, 2), Some(Price::from("100.50")));
        assert_eq!(rule.next_bid_price(-0.01, 0, 2), None);
        assert_eq!(
            rule.next_price_from_decimal(OrderSide::Buy, Decimal::new(100_026, 2), 1, 2),
            Some(Price::from("999.50"))
        );
        assert_eq!(
            rule.next_price_from_decimal(OrderSide::Sell, Decimal::new(100_026, 2), 0, 2),
            Some(Price::from("1000.50"))
        );
    }

    #[rstest]
    fn tiered_name_resolves_to_one_registered_scheme() {
        let name = "TIERED_0:0.001_0.25:0.005_10:0.01";
        #[allow(
            clippy::needless_collect,
            reason = "every thread starts before any is joined"
        )]
        let handles: Vec<_> = (0..8)
            .map(|_| {
                std::thread::spawn(move || {
                    std::ptr::from_ref(tick_scheme_rule_from_name(name).unwrap()).cast::<()>()
                        as usize
                })
            })
            .collect();
        let rules: Vec<usize> = handles.into_iter().map(|h| h.join().unwrap()).collect();
        let scheme = get_tick_scheme(name).unwrap();
        let TickScheme::Tiered(tiered) = &scheme else {
            panic!("expected a tiered scheme");
        };

        assert!(rules.iter().all(|rule| *rule == rules[0]));
        assert_eq!(tiered.precision(), 3);
        assert_eq!(tiered.tick_count(), 250 + 1950 + 1);
        assert_eq!(tiered.max_price(), Price::from("10.000"));
        assert_eq!(
            TickScheme::from_str(&name.to_lowercase()),
            Ok(scheme.clone())
        );
        assert_eq!(
            register_tick_scheme(name, scheme),
            Err(TickSchemeError::DuplicateName {
                name: name.to_string()
            })
        );
        assert!(list_tick_schemes().contains(&name.to_string()));
    }

    #[rstest]
    #[case::no_bands("TIERED_")]
    #[case::missing_step("TIERED_0")]
    #[case::zero_step("TIERED_0:0")]
    #[case::negative_step("TIERED_0:-0.01")]
    #[case::decreasing_lows("TIERED_1:0.01_0:0.0001")]
    #[case::repeated_low("TIERED_0:0.01_0:0.02")]
    #[case::not_a_number("TIERED_0:abc")]
    #[case::too_many_ticks("TIERED_0:0.000001_10:1")]
    #[case::finer_than_fixed_precision("TIERED_0:0.0000000000000000000000000001")]
    #[case::tick_count_overflows("TIERED_0:0.000000001_79228162514264337593543950335:1")]
    fn tiered_name_rejects_malformed_bands(#[case] name: &str) {
        assert!(tick_scheme_rule_from_name(name).is_none());
        assert_eq!(
            TickScheme::from_str(name),
            Err(TickSchemeError::UnknownName {
                name: name.to_string()
            })
        );
        assert!(check_tick_scheme(Some(name)).is_err());
    }

    #[rstest]
    #[case(1.07)]
    #[case(1.12)]
    #[case(1.13)]
    fn test_decimal_tick_boundary(#[case] value: f64) {
        let fixed = FixedTickScheme::new(Price::from("0.01")).unwrap();
        for scheme in [&fixed as &dyn TickSchemeRule, &*BETFAIR_TICK_SCHEME] {
            let tick = Price::new(value, 2);
            assert_eq!(scheme.next_bid_price(value, 0, 2), Some(tick));
            assert_eq!(scheme.next_ask_price(value, 0, 2), Some(tick));
            assert_eq!(
                scheme.next_bid_price(value.next_down(), 0, 2),
                Some(Price::new(value - 0.01, 2))
            );
            assert_eq!(
                scheme.next_ask_price(value.next_up(), 0, 2),
                Some(Price::new(value + 0.01, 2))
            );
        }
    }

    #[rstest]
    #[cfg(feature = "high-precision")]
    #[case(4.4)]
    #[case(-4.4)]
    fn test_fixed_tick_near_precision_limit(#[case] value: f64) {
        let fixed = FixedTickScheme::new(Price::from("0.01")).unwrap();
        let expected = Price::new(value, 2);
        assert_eq!(fixed.next_bid_price(value, 0, 15), Some(expected));
        assert_eq!(fixed.next_ask_price(value, 0, 15), Some(expected));
    }

    #[rstest]
    #[case(1.12)]
    #[case(-1.13)]
    fn test_fixed_tick_at_max_output_precision(#[case] value: f64) {
        let fixed = FixedTickScheme::new(Price::from("0.01")).unwrap();
        let expected = Price::new(value, 2);

        for price in [
            fixed.next_bid_price(value, 0, FIXED_PRECISION),
            fixed.next_ask_price(value, 0, FIXED_PRECISION),
        ] {
            let price = price.unwrap();
            assert_eq!(price, expected);
            assert_eq!(price.precision, FIXED_PRECISION);
        }
    }

    #[rstest]
    #[case::nan(f64::NAN, 2)]
    #[case::infinite(f64::INFINITY, 2)]
    #[case::above_range(PRICE_MAX.next_up(), 2)]
    #[case::below_range(PRICE_MIN.next_down(), 2)]
    #[case::precision(1.0, FIXED_PRECISION + 1)]
    fn price_limit_raw_rejects_invalid_input(#[case] value: f64, #[case] precision: u8) {
        assert_eq!(price_limit_raw(OrderSide::Buy, value, precision), None);
        assert_eq!(price_limit_raw(OrderSide::Sell, value, precision), None);
    }

    #[rstest]
    #[case::round_buy(OrderSide::Buy, "2600.09", 0, 2, Some("2600.00"))]
    #[case::round_sell(OrderSide::Sell, "2600.01", 0, 2, Some("2600.10"))]
    #[case::buy_below_band(OrderSide::Buy, "1000", 1, 2, Some("999.99"))]
    #[case::sell_above_band(OrderSide::Sell, "999.99", 2, 2, Some("1000.10"))]
    #[case::sell_across_bands(OrderSide::Sell, "1000", 90_001, 2, Some("10001.00"))]
    #[case::buy_integer(OrderSide::Buy, "123456", 0, 2, Some("123456.00"))]
    #[case::sell_to_integer(OrderSide::Sell, "123456.1", 1, 2, Some("123458.00"))]
    #[case::buy_across_integer_band(OrderSide::Buy, "100001", 90_002, 2, Some("9999.90"))]
    #[case::sell_across_integer_band(OrderSide::Sell, "99999", 2, 2, Some("100001.00"))]
    #[case::index_overflow(OrderSide::Sell, "9223372036854775807", 1, 0, None)]
    #[case::decimal_cap(OrderSide::Sell, "999.99", 0, 1, Some("1000.0"))]
    #[case::below_grid(OrderSide::Buy, "0.01", 1, 2, None)]
    #[case::first_price(OrderSide::Sell, "0", 0, 2, Some("0.01"))]
    fn test_significant_figures_tick_scheme(
        #[case] side: OrderSide,
        #[case] value: &str,
        #[case] ticks: i32,
        #[case] precision: u8,
        #[case] expected: Option<&str>,
    ) {
        let scheme = tick_scheme_rule_from_name(SIGNIFICANT_FIGURES_TICK_SCHEME_NAME).unwrap();

        assert_eq!(
            scheme.next_price_from_decimal(
                side,
                Decimal::from_str(value).unwrap(),
                ticks,
                precision
            ),
            expected.map(Price::from),
        );
    }

    #[rstest]
    fn tiered_from_ticks_preserves_exact_prices_and_precision() {
        let ticks = vec![
            Price::from("-0.000000001"),
            Price::from("0.000000002"),
            Price::from("0.123456789"),
        ];
        let scheme = TieredTickScheme::from_ticks(ticks.clone(), 9).unwrap();

        assert_eq!(scheme.ticks(), ticks);
        assert_eq!(scheme.precision(), 9);
        assert_eq!(scheme.tick_count(), 3);
        assert_eq!(scheme.min_price(), ticks[0]);
        assert_eq!(scheme.max_price(), ticks[2]);
    }

    #[rstest]
    fn decimal_tick_navigation_at_tier_boundary() {
        let grid = TieredTickScheme::betfair();
        let value = Decimal::new(2_000_000_000_000_000_001, 18);

        assert_eq!(
            grid.next_price_from_decimal(OrderSide::Buy, value, 0, 2),
            Some(Price::from("2.00")),
        );
        assert_eq!(
            grid.next_price_from_decimal(OrderSide::Sell, value, 0, 2),
            Some(Price::from("2.02")),
        );
    }

    #[cfg(not(feature = "high-precision"))]
    #[rstest]
    fn decimal_tick_navigation_rejects_error_sentinel() {
        let price = next_price_on_increment(
            OrderSide::Buy,
            Decimal::new(i64::MIN, 9),
            0,
            Price::from("0.000000001"),
            9,
        );

        assert_eq!(price, None);
    }

    #[cfg(feature = "high-precision")]
    #[rstest]
    #[case(OrderSide::Buy, -1)]
    #[case(OrderSide::Sell, 2)]
    fn decimal_tick_navigation_preserves_a_wide_raw_price(
        #[case] side: OrderSide,
        #[case] adjustment: PriceRaw,
    ) {
        let grid = FixedTickScheme::new(Price::from("0.0000000000000003")).unwrap();
        let decimal = Decimal::from(10_000_000_000_000_i64);
        let expected = 100_000_000_000_000_000_000_000_000_000_i128 + adjustment;

        let price = grid.next_price_from_decimal(side, decimal, 0, 16).unwrap();

        assert_eq!(price.raw(), expected);
        assert_eq!(price.precision, 16);
    }

    #[cfg(feature = "defi")]
    #[rstest]
    #[case(TickScheme::Crypto, "2.010000000000000000")]
    #[case(TickScheme::Betfair, "2.020000000000000000")]
    fn decimal_tick_navigation_returns_named_tick_at_native_precision(
        #[case] grid: TickScheme,
        #[case] expected: &str,
    ) {
        let value = Decimal::new(2_000_000_000_000_000_001, 18);
        let price = grid
            .next_price_from_decimal(OrderSide::Sell, value, 0, 18)
            .unwrap();
        let expected = Price::from(expected);

        assert_eq!(price.raw(), expected.raw());
        assert_eq!(price.precision, 18);
    }

    #[rstest]
    #[case::empty(vec![], TickSchemeError::EmptyTickExpansion)]
    #[case::duplicate(vec![Price::from("0.01"), Price::from("0.01")], TickSchemeError::TicksNotIncreasing { index: 1 })]
    #[case::descending(vec![Price::from("0.03"), Price::from("0.01")], TickSchemeError::TicksNotIncreasing { index: 1 })]
    #[case::inexact(vec![Price::from("0.001")], TickSchemeError::TickNotRepresentable { tick: Price::from("0.001"), precision: 2 })]
    fn tiered_from_ticks_rejects_invalid_prices(
        #[case] ticks: Vec<Price>,
        #[case] expected_error: TickSchemeError,
    ) {
        assert_eq!(TieredTickScheme::from_ticks(ticks, 2), Err(expected_error));
    }

    #[rstest]
    fn tiered_from_ticks_rejects_invalid_precision() {
        let precision = FIXED_PRECISION + 1;
        let source =
            check_in_range_inclusive_u8(precision, 0, FIXED_PRECISION, "precision").unwrap_err();

        assert_eq!(
            TieredTickScheme::from_ticks(vec![Price::from("0.01")], precision),
            Err(TickSchemeError::InvalidPrecision { source })
        );
    }

    #[rstest]
    #[case::raw_fraction(Price { raw: 1, precision: 2 })]
    #[case::out_of_range(Price { raw: PRICE_RAW_MAX + 1, precision: FIXED_PRECISION })]
    #[case::invalid_precision(Price { raw: 0, precision: FIXED_PRECISION + 1 })]
    fn tiered_from_ticks_rejects_invalid_raw_price(#[case] tick: Price) {
        assert_eq!(
            TieredTickScheme::from_ticks(vec![tick], 2),
            Err(TickSchemeError::TickNotRepresentable { tick, precision: 2 })
        );
    }

    #[rstest]
    #[case(" test_builder_registered_scheme ", true)]
    #[case(" test_builder_unknown_scheme ", false)]
    fn instrument_builder_validates_registered_scheme_names(
        mut currency_pair_btcusdt: CurrencyPair,
        #[case] name: &str,
        #[case] registered: bool,
    ) {
        if registered {
            register_tick_scheme(
                name,
                TickScheme::Fixed(FixedTickScheme::new(Price::from("0.05")).unwrap()),
            )
            .unwrap();
        }

        currency_pair_btcusdt.tick_scheme = Some(Ustr::from(name));
        let expected = currency_pair_btcusdt;
        let result = CurrencyPair::builder()
            .instrument_id(expected.id)
            .raw_symbol(expected.raw_symbol)
            .base_currency(expected.base_currency)
            .quote_currency(expected.quote_currency)
            .price_precision(expected.price_precision)
            .size_precision(expected.size_precision)
            .price_increment(expected.price_increment)
            .size_increment(expected.size_increment)
            .max_quantity(expected.max_quantity.unwrap())
            .min_quantity(expected.min_quantity.unwrap())
            .max_price(expected.max_price.unwrap())
            .min_price(expected.min_price.unwrap())
            .margin_init(expected.margin_init)
            .margin_maint(expected.margin_maint)
            .tick_scheme(Ustr::from(name))
            .ts_event(expected.ts_event)
            .ts_init(expected.ts_init)
            .build();

        if registered {
            let instrument = result.unwrap();

            assert_eq!(
                serde_json::to_value(&instrument).unwrap(),
                serde_json::to_value(&expected).unwrap()
            );
            assert_eq!(
                instrument.next_bid_price(1.13, 0),
                Some(Price::from("1.10"))
            );
            assert_eq!(
                instrument.next_ask_price(1.13, 0),
                Some(Price::from("1.15"))
            );
        } else {
            assert_eq!(
                result.unwrap_err(),
                CorrectnessError::PredicateViolation {
                    message: "tick_scheme not found in tick schemes".into(),
                }
            );
        }
    }

    #[rstest]
    fn registered_fixed_scheme_rounds_and_rejects_duplicate_cases() {
        let name = "TEST_REGISTERED_FIXED_CASES";
        let scheme = FixedTickScheme::new_with_precision(Price::from("0.05"), 2).unwrap();
        register_tick_scheme(name, TickScheme::Fixed(scheme)).unwrap();

        let registered = get_tick_scheme(" test_registered_fixed_cases ").unwrap();
        let rule = tick_scheme_rule_from_name(name).unwrap();
        let duplicate = register_tick_scheme(
            "test_registered_fixed_cases",
            TickScheme::Fixed(FixedTickScheme::new(Price::from("1.0")).unwrap()),
        );

        assert_eq!(registered, TickScheme::Fixed(scheme));
        assert_eq!(rule.next_bid_price(1.13, 0, 2), Some(Price::from("1.10")));
        assert_eq!(rule.next_ask_price(1.13, 1, 2), Some(Price::from("1.20")));
        assert_eq!(
            duplicate,
            Err(TickSchemeError::DuplicateName { name: name.into() })
        );
        assert_eq!(get_tick_scheme(name), Some(TickScheme::Fixed(scheme)));
        let names = list_tick_schemes();
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        assert!(names.iter().any(|i| i == name));
    }

    #[rstest]
    #[case("FIXED")]
    #[case("forex_3decimal")]
    #[case("FOREX_5DECIMAL")]
    #[case("TOPIX100")]
    #[case("betfair")]
    #[case("CRYPTO_0_01")]
    #[case("FIXED_PRECISION_1")]
    #[case(" fixed_precision_01 ")]
    fn registration_protects_builtins(#[case] name: &str) {
        let original = get_tick_scheme(name).unwrap();
        let result = register_tick_scheme(
            name,
            TickScheme::Fixed(FixedTickScheme::new(Price::from("2.0")).unwrap()),
        );

        assert_eq!(
            result,
            Err(TickSchemeError::DuplicateName {
                name: name.trim().to_ascii_uppercase()
            })
        );
        assert_eq!(get_tick_scheme(name), Some(original));
    }

    #[rstest]
    #[case("")]
    #[case("   ")]
    #[case("\u{e9}")]
    fn registration_rejects_invalid_names(#[case] name: &str) {
        let source = check_valid_string_ascii(name.trim(), "name").unwrap_err();
        let result = register_tick_scheme(name, TickScheme::Betfair);

        assert_eq!(result, Err(TickSchemeError::InvalidName { source }));
    }

    #[rstest]
    #[case(PRICE_RAW_MAX + 1)]
    #[case(crate::types::price::PRICE_UNDEF)]
    fn fixed_tick_rejects_out_of_range_raw_values(#[case] raw: PriceRaw) {
        let tick = Price { raw, precision: 0 };

        assert_eq!(
            FixedTickScheme::new(tick),
            Err(TickSchemeError::TickNotRepresentable { tick, precision: 0 })
        );
    }

    #[rstest]
    fn registration_is_atomic_across_threads() {
        let barrier = Arc::new(Barrier::new(8));

        #[allow(
            clippy::needless_collect,
            reason = "all threads must start before any joins so the barrier can open"
        )]
        let handles: Vec<_> = (0..8)
            .map(|index| {
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();

                    let name = if index % 2 == 0 {
                        "TEST_ATOMIC_REGISTRATION"
                    } else {
                        "test_atomic_registration"
                    };

                    register_tick_scheme(name, TickScheme::Crypto)
                })
            })
            .collect();

        let results: Vec<_> = handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect();

        assert_eq!(results.iter().filter(|result| result.is_ok()).count(), 1);
        assert_eq!(
            results
                .iter()
                .filter(|result| **result
                    == Err(TickSchemeError::DuplicateName {
                        name: "TEST_ATOMIC_REGISTRATION".into()
                    }))
                .count(),
            7
        );
        assert_eq!(
            get_tick_scheme("test_atomic_registration"),
            Some(TickScheme::Crypto)
        );
    }

    #[rstest]
    fn registered_tiered_scheme_preserves_exact_transition_rounding() {
        let scheme =
            TieredTickScheme::new(&[(0.05, 10.0, 0.05), (10.0, f64::INFINITY, 0.25)], 2, 1000)
                .unwrap();
        register_tick_scheme(
            "TEST_REGISTERED_TIERED_TRANSITION",
            TickScheme::Tiered(scheme.clone()),
        )
        .unwrap();
        let rule = tick_scheme_rule_from_name("test_registered_tiered_transition").unwrap();

        assert_eq!(rule.next_bid_price(9.99, 0, 2), Some(Price::from("9.95")));
        assert_eq!(rule.next_ask_price(9.99, 0, 2), Some(Price::from("10.00")));
        assert_eq!(rule.next_bid_price(10.63, 0, 2), Some(Price::from("10.50")));
        assert_eq!(rule.next_ask_price(10.63, 0, 2), Some(Price::from("10.75")));
        assert_eq!(
            get_tick_scheme("TEST_REGISTERED_TIERED_TRANSITION"),
            Some(TickScheme::Tiered(scheme))
        );
    }

    #[rstest]
    fn fixed_explicit_precision_validates_and_preserves_tick() {
        let scheme = FixedTickScheme::new_with_precision(Price::from("0.25"), 3).unwrap();

        assert_eq!(scheme.tick(), Price::from("0.250"));
        assert_eq!(scheme.precision(), 3);
        assert_eq!(scheme, FixedTickScheme::new(Price::from("0.250")).unwrap());
        assert_ne!(scheme, FixedTickScheme::new(Price::from("0.25")).unwrap());
        assert_eq!(
            scheme.next_bid_price(1.63, 0, 3),
            Some(Price::from("1.500"))
        );
        assert_eq!(
            scheme.next_ask_price(1.63, 0, 3),
            Some(Price::from("1.750"))
        );
    }

    #[rstest]
    #[case("0.015", 2)]
    #[case("0.001", 2)]
    #[case("0.050000001", 2)]
    fn fixed_explicit_precision_rejects_unrepresentable_ticks(
        #[case] value: &str,
        #[case] precision: u8,
    ) {
        let tick = Price::from(value);

        assert_eq!(
            FixedTickScheme::new_with_precision(tick, precision),
            Err(TickSchemeError::TickNotRepresentable { tick, precision })
        );
    }

    #[rstest]
    fn fixed_explicit_precision_returns_typed_precision_error() {
        let precision = FIXED_PRECISION + 1;
        let source =
            check_in_range_inclusive_u8(precision, 0, FIXED_PRECISION, "precision").unwrap_err();

        assert_eq!(
            FixedTickScheme::new_with_precision(Price::from("0.01"), precision),
            Err(TickSchemeError::InvalidPrecision { source })
        );
    }

    #[rstest]
    fn fixed_explicit_precision_accepts_large_exact_tick() {
        let scheme = FixedTickScheme::new_with_precision(Price::from("1000000.25"), 2).unwrap();

        assert_eq!(scheme.precision(), 2);
        assert_eq!(
            scheme.next_bid_price(1_000_000.26, 0, 2),
            Some(Price::from("1000000.25"))
        );
    }

    #[rstest]
    fn fixed_tick_scheme_prices() {
        let scheme = FixedTickScheme::new(Price::from("0.5")).unwrap();
        let bid = scheme.next_bid_price(10.3, 0, 2).unwrap();
        let ask = scheme.next_ask_price(10.3, 0, 2).unwrap();
        assert_eq!(bid, Price::from("10.00"));
        assert_eq!(ask, Price::from("10.50"));
    }

    #[rstest]
    fn fixed_tick_negative_returns_typed_error_with_display() {
        let error = FixedTickScheme::new(Price::from("-0.01")).unwrap_err();

        assert_eq!(
            error,
            TickSchemeError::TickNotPositive {
                tick: Price::from("-0.01")
            }
        );
        assert_eq!(error.to_string(), "tick must be positive");
    }

    #[rstest]
    fn fixed_tick_boundary() {
        let scheme = FixedTickScheme::new(Price::from("0.5")).unwrap();
        let price = scheme.next_bid_price(10.5, 0, 2).unwrap();
        assert_eq!(price, Price::new(10.5, 2));
    }

    #[rstest]
    fn fixed_tick_scheme_preserves_decimal_boundaries() {
        let tenth = FixedTickScheme::new(Price::from("0.1")).unwrap();
        let cent = FixedTickScheme::new(Price::from("0.01")).unwrap();

        assert_eq!(tenth.next_bid_price(0.3, 0, 1), Some(Price::new(0.3, 1)));
        assert_eq!(tenth.next_ask_price(0.3, 0, 1), Some(Price::new(0.3, 1)));
        assert_eq!(cent.next_bid_price(0.07, 0, 2), Some(Price::new(0.07, 2)));
        assert_eq!(cent.next_ask_price(0.07, 0, 2), Some(Price::new(0.07, 2)));
    }

    #[rstest]
    fn fixed_tick_multiple_steps() {
        let scheme = FixedTickScheme::new(Price::from("1.0")).unwrap();
        let bid = scheme.next_bid_price(10.0, 2, 1).unwrap();
        let ask = scheme.next_ask_price(10.0, 3, 1).unwrap();
        assert_eq!(bid, Price::new(8.0, 1));
        assert_eq!(ask, Price::new(13.0, 1));
    }

    #[rstest]
    fn tick_scheme_round_trip() {
        let scheme = TickScheme::from_str("CRYPTO_0_01").unwrap();
        assert_eq!(scheme.to_string(), "CRYPTO_0_01");
    }

    #[rstest]
    fn tick_scheme_rule_from_fixed_precision_name() {
        let scheme = tick_scheme_rule_from_name("fixed_precision_1").unwrap();

        assert_eq!(scheme.next_bid_price(0.3, 0, 1), Some(Price::new(0.3, 1)));
        assert_eq!(scheme.next_ask_price(0.31, 0, 1), Some(Price::new(0.4, 1)));
    }

    #[rstest]
    fn tick_scheme_unknown() {
        let error = TickScheme::from_str("UNKNOWN").unwrap_err();

        assert_eq!(
            error,
            TickSchemeError::UnknownName {
                name: "UNKNOWN".to_string(),
            }
        );
        assert_eq!(error.to_string(), "unknown tick scheme UNKNOWN");
    }

    #[rstest]
    fn tick_scheme_fixed_precision_above_max_returns_unknown_name() {
        let name = format!("FIXED_PRECISION_{}", FIXED_PRECISION + 1);
        let error = TickScheme::from_str(&name).unwrap_err();

        assert_eq!(error, TickSchemeError::UnknownName { name: name.clone() });
        assert_eq!(error.to_string(), format!("unknown tick scheme {name}"));
    }

    #[rstest]
    fn fixed_tick_zero() {
        let error = FixedTickScheme::new(Price::from("0.0")).unwrap_err();

        assert_eq!(
            error,
            TickSchemeError::TickNotPositive {
                tick: Price::from("0.0")
            }
        );
        assert_eq!(error.to_string(), "tick must be positive");
    }

    #[rstest]
    fn fixed_tick_rejects_fractional_digits_beyond_precision() {
        let tick = Price {
            raw: 1,
            precision: 2,
        };

        assert_eq!(
            FixedTickScheme::new(tick),
            Err(TickSchemeError::TickNotRepresentable { tick, precision: 2 })
        );
    }

    #[rstest]
    fn fixed_tick_rejects_invalid_input_precision() {
        let precision = FIXED_PRECISION + 1;
        let mut tick = Price::from("1");
        tick.precision = precision;
        let source =
            check_in_range_inclusive_u8(precision, 0, FIXED_PRECISION, "precision").unwrap_err();

        assert_eq!(
            FixedTickScheme::new(tick),
            Err(TickSchemeError::InvalidPrecision { source })
        );
    }

    #[rstest]
    #[case(0)]
    #[case(1)]
    #[case(FIXED_PRECISION + 1)]
    fn fixed_tick_rejects_output_precision_that_cannot_represent_tick(#[case] precision: u8) {
        let scheme = FixedTickScheme::new(Price::from("0.25")).unwrap();

        assert_eq!(scheme.next_bid_price(1.63, 0, precision), None);
        assert_eq!(scheme.next_ask_price(1.63, 0, precision), None);
    }

    #[rstest]
    fn fixed_tick_accepts_lower_output_precision_when_tick_is_representable() {
        let scheme = FixedTickScheme::new(Price::from("0.250")).unwrap();
        let rescaled = FixedTickScheme::new_with_precision(scheme.tick(), 2).unwrap();

        assert_eq!(rescaled.tick(), Price::from("0.25"));
        assert_eq!(rescaled.precision(), 2);
        assert_eq!(scheme.next_bid_price(1.63, 0, 2), Some(Price::from("1.50")));
        assert_eq!(scheme.next_ask_price(1.63, 0, 2), Some(Price::from("1.75")));
    }

    #[rstest]
    fn fixed_tick_preserves_digits_beyond_float_accuracy() {
        let tick = Price::from("9000000000.000000001");
        let scheme = FixedTickScheme::new(tick).unwrap();

        assert_eq!(scheme.tick().raw, tick.raw);
        assert_eq!(scheme.precision(), 9);
        assert_eq!(scheme.next_ask_price(0.0, 1, 9), Some(tick));
        assert_eq!(scheme.next_bid_price(0.0, 1, 9), Some(-tick));
    }

    #[rstest]
    fn fixed_tick_steps_at_max_precision() {
        let scheme = FixedTickScheme::new(Price::from_raw(1, FIXED_PRECISION)).unwrap();

        assert_eq!(
            scheme.next_ask_price(0.0, 2, FIXED_PRECISION),
            Some(Price::from_raw(2, FIXED_PRECISION))
        );
        assert_eq!(
            scheme.next_bid_price(0.0, 2, FIXED_PRECISION),
            Some(Price::from_raw(-2, FIXED_PRECISION))
        );
    }

    #[rstest]
    fn fixed_tick_scheme_nan_value_returns_none() {
        let scheme = FixedTickScheme::new(Price::from("1.0")).unwrap();
        assert!(scheme.next_bid_price(f64::NAN, 0, 2).is_none());
        assert!(scheme.next_ask_price(f64::NAN, 0, 2).is_none());
    }

    #[rstest]
    fn fixed_tick_scheme_out_of_range_returns_none() {
        // Stepping one tick above PRICE_MAX must yield None rather than panicking
        let scheme = FixedTickScheme::new(Price::from_raw(PRICE_RAW_MAX, 0)).unwrap();
        assert!(scheme.next_ask_price(PRICE_MAX, 1, 2).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_topix100_construction() {
        let scheme = TieredTickScheme::topix100();
        assert!(scheme.tick_count() > 0);
        assert_eq!(scheme.precision(), 4);
        assert_eq!(scheme.min_price(), Price::new(0.1, 4));
    }

    #[rstest]
    fn tiered_tick_scheme_betfair_construction() {
        let scheme = TieredTickScheme::betfair();
        assert_eq!(scheme.tick_count(), 350);
        assert_eq!(scheme.precision(), 2);
        assert_eq!(scheme.min_price(), Price::new(1.01, 2));
        assert_eq!(scheme.max_price(), Price::new(1000.0, 2));
    }

    #[rstest]
    fn tiered_tick_scheme_ask_at_low_price() {
        let scheme = TieredTickScheme::topix100();
        let ask = scheme.next_ask_price(500.0, 0, 4).unwrap();
        assert_eq!(ask, Price::new(500.0, 4));
    }

    #[rstest]
    fn tiered_tick_scheme_bid_at_low_price() {
        let scheme = TieredTickScheme::topix100();
        let bid = scheme.next_bid_price(500.0, 0, 4).unwrap();
        assert_eq!(bid, Price::new(500.0, 4));
    }

    #[rstest]
    fn tiered_tick_scheme_ask_steps() {
        let scheme = TieredTickScheme::topix100();
        let ask0 = scheme.next_ask_price(500.0, 0, 4).unwrap();
        let ask1 = scheme.next_ask_price(500.0, 1, 4).unwrap();
        assert!(ask1 > ask0);
        assert_eq!(ask1, Price::new(500.1, 4));
    }

    #[rstest]
    fn tiered_tick_scheme_bid_steps() {
        let scheme = TieredTickScheme::topix100();
        let bid0 = scheme.next_bid_price(500.0, 0, 4).unwrap();
        let bid1 = scheme.next_bid_price(500.0, 1, 4).unwrap();
        assert!(bid1 < bid0);
        assert_eq!(bid1, Price::new(499.9, 4));
    }

    #[rstest]
    fn tiered_tick_scheme_tier_boundary_1000() {
        let scheme = TieredTickScheme::topix100();
        // At 1000.0 we cross from 0.1 step to 0.5 step
        let ask = scheme.next_ask_price(1000.0, 1, 4).unwrap();
        assert_eq!(ask, Price::new(1000.5, 4));
    }

    #[rstest]
    #[case(3.90, 1, "3.95")]
    #[case(4.0, 1, "4.10")]
    fn tiered_tick_scheme_betfair_ask_transition(
        #[case] value: f64,
        #[case] n: i32,
        #[case] expected: &str,
    ) {
        let scheme = TieredTickScheme::betfair();
        let ask = scheme.next_ask_price(value, n, 2).unwrap();
        assert_eq!(ask, Price::from(expected));
    }

    #[rstest]
    #[case(1.499, 0, "1.49")]
    #[case(2.011, 0, "2.00")]
    #[case(2.027, 2, "1.99")]
    fn tiered_tick_scheme_betfair_bid_transition(
        #[case] value: f64,
        #[case] n: i32,
        #[case] expected: &str,
    ) {
        let scheme = TieredTickScheme::betfair();
        let bid = scheme.next_bid_price(value, n, 2).unwrap();
        assert_eq!(bid, Price::from(expected));
    }

    #[rstest]
    fn tiered_tick_scheme_between_ticks() {
        let scheme = TieredTickScheme::topix100();
        // 1000.3 is between ticks in the 0.5-step tier (1000.0, 1000.5)
        let ask = scheme.next_ask_price(1000.3, 0, 4).unwrap();
        assert!(ask.as_f64() >= 1000.3);
        let bid = scheme.next_bid_price(1000.3, 0, 4).unwrap();
        assert!(bid.as_f64() <= 1000.3);
    }

    #[rstest]
    fn tiered_tick_scheme_off_grid_bid_below_tick() {
        // 1.049 is below the 1.05 tick; bid should be 1.00, not 1.05
        let scheme = TieredTickScheme::new(&[(1.0, 2.0, 0.05)], 2, 100).unwrap();
        let bid = scheme.next_bid_price(1.049, 0, 2).unwrap();
        assert_eq!(bid, Price::new(1.0, 2));
    }

    #[rstest]
    fn tiered_tick_scheme_off_grid_ask_above_tick() {
        // 1.051 is above the 1.05 tick; ask should be 1.10, not 1.05
        let scheme = TieredTickScheme::new(&[(1.0, 2.0, 0.05)], 2, 100).unwrap();
        let ask = scheme.next_ask_price(1.051, 0, 2).unwrap();
        assert_eq!(ask, Price::new(1.10, 2));
    }

    #[rstest]
    #[case::lower(1, "1000.0", "1000.5")]
    #[case::higher(6, "1000.000000", "1000.500000")]
    fn tiered_tick_scheme_returns_requested_precision(
        #[case] precision: u8,
        #[case] expected_bid: &str,
        #[case] expected_ask: &str,
    ) {
        let scheme = TieredTickScheme::topix100();

        let bid = scheme.next_bid_price(1000.3, 0, precision).unwrap();
        let ask = scheme.next_ask_price(1000.3, 0, precision).unwrap();

        assert_eq!(bid, Price::from(expected_bid));
        assert_eq!(bid.precision, precision);
        assert_eq!(ask, Price::from(expected_ask));
        assert_eq!(ask.precision, precision);
    }

    #[rstest]
    fn tiered_tick_scheme_unrepresentable_tick_returns_none() {
        let scheme = TieredTickScheme::topix100();

        // Both values resolve to the 1000.5 tick, which precision 0 cannot represent
        assert_eq!(scheme.next_bid_price(1000.7, 0, 0), None);
        assert_eq!(scheme.next_ask_price(1000.3, 0, 0), None);
    }

    #[rstest]
    fn tiered_tick_scheme_bid_below_min_returns_none() {
        let scheme = TieredTickScheme::topix100();
        assert!(scheme.next_bid_price(0.05, 0, 4).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_ask_beyond_last_tick_returns_none() {
        let scheme = TieredTickScheme::topix100();
        let last = scheme.max_price().as_f64();
        assert!(scheme.next_ask_price(last, 1, 4).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_bid_beyond_last_tick_returns_last() {
        let scheme = TieredTickScheme::new(&[(1.0, 10.0, 1.0)], 1, 100).unwrap();
        // 9.5 is beyond last tick (9.0) but bid should be 9.0
        let bid = scheme.next_bid_price(9.5, 0, 1).unwrap();
        assert_eq!(bid, Price::new(9.0, 1));
    }

    #[rstest]
    fn tiered_tick_scheme_negative_n_returns_none() {
        let scheme = TieredTickScheme::topix100();
        assert!(scheme.next_bid_price(500.0, -1, 4).is_none());
        assert!(scheme.next_ask_price(500.0, -1, 4).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_nan_value_returns_none() {
        let scheme = TieredTickScheme::topix100();
        assert!(scheme.next_bid_price(f64::NAN, 0, 4).is_none());
        assert!(scheme.next_ask_price(f64::NAN, 0, 4).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_infinite_value_saturates() {
        let scheme = TieredTickScheme::topix100();
        assert_eq!(
            scheme.next_bid_price(f64::INFINITY, 0, 4),
            Some(scheme.max_price())
        );
        assert!(scheme.next_ask_price(f64::INFINITY, 0, 4).is_none());
        assert!(scheme.next_bid_price(f64::NEG_INFINITY, 0, 4).is_none());
    }

    #[rstest]
    fn crypto_tick_scheme_out_of_range_returns_none() {
        // Values beyond the Price range must yield None rather than panicking
        let scheme = TickScheme::Crypto;
        assert!(scheme.next_ask_price(PRICE_MAX * 2.0, 0, 2).is_none());
        assert!(scheme.next_bid_price(PRICE_MIN * 2.0, 0, 2).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_validation_empty_tiers() {
        let error = TieredTickScheme::new(&[], 2, 100).unwrap_err();

        assert_eq!(error, TickSchemeError::EmptyTiers);
        assert_eq!(error.to_string(), "tiers must not be empty");
    }

    #[rstest]
    #[case(
        vec![(100.0, 50.0, 1.0)],
        TickSchemeError::TierStartNotLessThanStop {
            index: 0,
            start: 100.0,
            stop: 50.0,
        },
        "tier 0: start (100) must be less than stop (50)"
    )]
    #[case(
        vec![(2.0, 2.0, 0.1)],
        TickSchemeError::TierStartNotLessThanStop {
            index: 0,
            start: 2.0,
            stop: 2.0,
        },
        "tier 0: start (2) must be less than stop (2)"
    )]
    #[case(
        vec![(0.0, 100.0, -1.0)],
        TickSchemeError::TierStepNotPositive {
            index: 0,
            step: -1.0,
        },
        "tier 0: step (-1) must be positive"
    )]
    #[case(
        vec![(1.0, 2.0, 0.0)],
        TickSchemeError::TierStepNotPositive {
            index: 0,
            step: 0.0,
        },
        "tier 0: step (0) must be positive"
    )]
    #[case(
        vec![(0.0, 100.0, 200.0)],
        TickSchemeError::TierStepNotLessThanRange {
            index: 0,
            start: 0.0,
            stop: 100.0,
            step: 200.0,
            range: 100.0,
        },
        "tier 0: step (200) must be less than range (100 - 0 = 100)"
    )]
    #[case(
        vec![(10.0, 20.0, 1.0), (1.0, 10.0, 1.0)],
        TickSchemeError::TierOverlapsPrevious {
            index: 1,
            start: 1.0,
            prev_stop: 20.0,
        },
        "tier 1: start (1) overlaps previous tier stop (20)"
    )]
    #[case(
        vec![(1.0, 10.0, 1.0), (5.0, 15.0, 1.0)],
        TickSchemeError::TierOverlapsPrevious {
            index: 1,
            start: 5.0,
            prev_stop: 10.0,
        },
        "tier 1: start (5) overlaps previous tier stop (10)"
    )]
    fn tiered_tick_scheme_invalid_tiers_return_typed_errors(
        #[case] tiers: Vec<(f64, f64, f64)>,
        #[case] expected_error: TickSchemeError,
        #[case] expected_display: &str,
    ) {
        let error = TieredTickScheme::new(&tiers, 2, 100).unwrap_err();

        assert_eq!(error, expected_error);
        assert_eq!(error.to_string(), expected_display);
    }

    #[rstest]
    #[case(vec![(f64::NAN, 10.0, 1.0)])]
    #[case(vec![(1.0, f64::NAN, 1.0)])]
    #[case(vec![(1.0, 10.0, f64::NAN)])]
    fn tiered_tick_scheme_nan_tiers_return_typed_error(#[case] tiers: Vec<(f64, f64, f64)>) {
        let error = TieredTickScheme::new(&tiers, 2, 100).unwrap_err();
        match &error {
            TickSchemeError::TierValuesNaN {
                index,
                start,
                stop,
                step,
            } => {
                assert_eq!(*index, 0);
                assert!(
                    start.is_nan() || stop.is_nan() || step.is_nan(),
                    "expected one NaN tier value in {error:?}",
                );
            }
            _ => panic!("unexpected error variant: {error:?}"),
        }

        assert_eq!(error.to_string(), "tier 0: values must not be NaN");
    }

    #[rstest]
    fn tiered_tick_scheme_start_outside_price_range_returns_typed_error() {
        let start = PRICE_MIN - 1.0;
        let stop = PRICE_MIN + 1.0;
        let error = TieredTickScheme::new(&[(start, stop, 1.0)], 2, 100).unwrap_err();

        assert_eq!(
            error,
            TickSchemeError::TierStartOutsidePriceRange { index: 0, start }
        );
        assert_eq!(
            error.to_string(),
            format!("tier 0: start ({start}) outside Price range")
        );
    }

    #[rstest]
    fn tiered_tick_scheme_stop_outside_price_range_returns_typed_error() {
        let start = PRICE_MAX - 2.0;
        let stop = PRICE_MAX + 1.0;
        let error = TieredTickScheme::new(&[(start, stop, 1.0)], 2, 100).unwrap_err();

        assert_eq!(
            error,
            TickSchemeError::TierStopOutsidePriceRange { index: 0, stop }
        );
        assert_eq!(
            error.to_string(),
            format!("tier 0: stop ({stop}) outside Price range")
        );
    }

    #[rstest]
    fn tiered_tick_scheme_invalid_precision_wraps_source_error() {
        let invalid_precision = FIXED_PRECISION + 1;
        let source = Price::new_checked(0.0, invalid_precision).unwrap_err();
        let error = TieredTickScheme::new(&[(1.0, 10.0, 1.0)], invalid_precision, 100).unwrap_err();

        assert_eq!(
            error,
            TickSchemeError::InvalidPrecision {
                source: source.clone(),
            }
        );
        assert_eq!(error.to_string(), source.to_string());
    }

    #[rstest]
    fn tiered_tick_scheme_empty_expansion_returns_typed_error() {
        let error = TieredTickScheme::new(&[(1.0, f64::INFINITY, 1.0)], 2, 0).unwrap_err();

        assert_eq!(error, TickSchemeError::EmptyTickExpansion);
        assert_eq!(error.to_string(), "tier expansion produced no ticks");
    }

    #[rstest]
    fn tiered_tick_scheme_expanded_tick_outside_range_returns_typed_error() {
        let invalid_value = PRICE_MAX + 1.0;
        let error = TieredTickScheme::new(&[(PRICE_MAX, f64::INFINITY, 1.0)], 2, 2).unwrap_err();

        assert_eq!(
            error,
            TickSchemeError::ExpandedTickOutsidePriceRange {
                value: invalid_value,
            }
        );
        assert_eq!(
            error.to_string(),
            format!("expanded tick value {invalid_value} outside Price range")
        );
    }

    #[rstest]
    fn tiered_tick_scheme_finite_tier_includes_all_ticks() {
        // (0.0, 0.3, 0.1) should produce 0.0, 0.1, 0.2 (3 ticks, not 2)
        let scheme = TieredTickScheme::new(&[(0.0, 0.3, 0.1)], 1, 100).unwrap();
        assert_eq!(scheme.tick_count(), 3);
    }

    #[rstest]
    fn tiered_tick_scheme_simple_two_tiers() {
        let scheme =
            TieredTickScheme::new(&[(1.0, 10.0, 1.0), (10.0, 100.0, 5.0)], 2, 100).unwrap();
        let ticks = scheme.ticks();
        // First tier: 1, 2, 3, ..., 9
        // Second tier: 10, 15, 20, ..., 95
        assert_eq!(ticks[0], Price::new(1.0, 2));
        assert_eq!(ticks[8], Price::new(9.0, 2));
        assert_eq!(ticks[9], Price::new(10.0, 2));
        assert_eq!(ticks[10], Price::new(15.0, 2));
    }

    #[rstest]
    fn tiered_tick_scheme_infinity_tier() {
        let scheme = TieredTickScheme::new(&[(100.0, f64::INFINITY, 10.0)], 1, 5).unwrap();
        assert_eq!(scheme.tick_count(), 5);
        let ticks = scheme.ticks();
        assert_eq!(ticks[0], Price::new(100.0, 1));
        assert_eq!(ticks[4], Price::new(140.0, 1));
    }

    #[rstest]
    fn tiered_tick_scheme_from_str_topix100() {
        let scheme = TickScheme::from_str("TOPIX100").unwrap();
        assert_eq!(scheme.to_string(), "TIERED");
    }

    #[rstest]
    fn tiered_tick_scheme_from_str_betfair() {
        let scheme = TickScheme::from_str("BETFAIR").unwrap();
        assert_eq!(scheme.to_string(), BETFAIR_TICK_SCHEME_NAME);
        assert_eq!(
            scheme.next_ask_price(4.0, 1, 2).unwrap(),
            Price::new(4.1, 2)
        );
    }

    #[rstest]
    fn tiered_tick_scheme_display() {
        let scheme = TieredTickScheme::new(&[(1.0, 10.0, 1.0)], 2, 100).unwrap();
        assert_eq!(scheme.to_string(), "TIERED");
    }

    #[rstest]
    fn tiered_tick_scheme_min_tick_bid() {
        let scheme = TieredTickScheme::topix100();
        let result = scheme.next_bid_price(0.1, 0, 4).unwrap();
        assert_eq!(result, Price::new(0.1, 4));
    }

    #[rstest]
    fn tiered_tick_scheme_min_tick_bid_n1_returns_none() {
        let scheme = TieredTickScheme::topix100();
        assert!(scheme.next_bid_price(0.1, 1, 4).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_boundary_tick_equality() {
        let scheme = TieredTickScheme::topix100();
        let bid = scheme.next_bid_price(1000.0, 0, 4).unwrap();
        assert_eq!(bid, Price::new(1000.0, 4));
        let ask = scheme.next_ask_price(1000.0, 0, 4).unwrap();
        assert_eq!(ask, Price::new(1000.0, 4));
    }

    #[rstest]
    fn tiered_tick_scheme_tier_transition_ask_from_999_9() {
        let scheme = TieredTickScheme::topix100();
        let ask = scheme.next_ask_price(999.9, 0, 4).unwrap();
        assert_eq!(ask, Price::new(999.9, 4));
    }

    #[rstest]
    fn tiered_tick_scheme_tier_transition_bid_from_1000_5() {
        let scheme = TieredTickScheme::topix100();
        let bid = scheme.next_bid_price(1000.5, 1, 4).unwrap();
        assert_eq!(bid, Price::new(1000.0, 4));
    }

    #[rstest]
    fn tiered_tick_scheme_large_n_beyond_bounds_ask() {
        let scheme = TieredTickScheme::topix100();
        let max = scheme.max_price().as_f64();
        assert!(scheme.next_ask_price(max - 1000.0, 100_000, 4).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_large_n_beyond_bounds_bid() {
        let scheme = TieredTickScheme::topix100();
        let min = scheme.min_price().as_f64();
        assert!(scheme.next_bid_price(min + 1000.0, 100_000, 4).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_out_of_bounds_ask_far_above() {
        let scheme = TieredTickScheme::topix100();
        assert!(scheme.next_ask_price(999_999_999.0, 0, 4).is_none());
    }

    #[rstest]
    fn tiered_tick_scheme_idempotent_on_tick() {
        let scheme = TieredTickScheme::topix100();
        let price = 500.0;
        let ask = scheme.next_ask_price(price, 0, 4).unwrap();
        let ask2 = scheme.next_ask_price(ask.as_f64(), 0, 4).unwrap();
        assert_eq!(ask, ask2);
        let bid = scheme.next_bid_price(price, 0, 4).unwrap();
        let bid2 = scheme.next_bid_price(bid.as_f64(), 0, 4).unwrap();
        assert_eq!(bid, bid2);
    }

    #[rstest]
    fn tiered_tick_scheme_consistency_forward_backward() {
        let scheme = TieredTickScheme::topix100();
        let start = 5000.0;
        let forward = scheme.next_ask_price(start, 10, 4).unwrap();
        let back = scheme.next_bid_price(forward.as_f64(), 10, 4).unwrap();
        assert!(back.as_f64() <= start);
    }

    #[rstest]
    fn tiered_tick_scheme_cumulative_equals_direct() {
        let scheme = TieredTickScheme::topix100();
        let price = 1000.0;
        let mut cumulative = price;
        for _ in 0..5 {
            if let Some(result) = scheme.next_ask_price(cumulative, 1, 4) {
                cumulative = result.as_f64();
            }
        }

        let direct = scheme.next_ask_price(price, 5, 4).unwrap();
        assert!((cumulative - direct.as_f64()).abs() < 1e-10);
    }

    #[rstest]
    #[case(1000.0, 0, 1000.0)]
    #[case(1000.25, 0, 1000.5)]
    #[case(10_001.0, 0, 10_005.0)]
    #[case(10_000_001.0, 0, 10_005_000.0)]
    #[case(9999.0, 2, 10_005.0)]
    fn tiered_tick_scheme_topix100_ask_parametrized(
        #[case] value: f64,
        #[case] n: i32,
        #[case] expected: f64,
    ) {
        let scheme = TieredTickScheme::topix100();
        let ask = scheme.next_ask_price(value, n, 4).unwrap();
        assert_eq!(ask, Price::new(expected, 4));
    }

    #[rstest]
    #[case(1000.75, 0, 1000.5)]
    #[case(10_007.0, 0, 10_005.0)]
    #[case(10_000_001.0, 0, 10_000_000.0)]
    #[case(10_006.0, 2, 9999.0)]
    fn tiered_tick_scheme_topix100_bid_parametrized(
        #[case] value: f64,
        #[case] n: i32,
        #[case] expected: f64,
    ) {
        let scheme = TieredTickScheme::topix100();
        let bid = scheme.next_bid_price(value, n, 4).unwrap();
        assert_eq!(bid, Price::new(expected, 4));
    }

    // Property: bid(value, 0) <= value for any value in range
    proptest! {
        #[rstest]
        fn prop_tiered_bid_at_or_below_value(value in 0.1_f64..100_000.0) {
            let scheme = TieredTickScheme::topix100();
            if let Some(bid) = scheme.next_bid_price(value, 0, 4) {
                prop_assert!(bid.as_f64() <= value + 1e-9);
            }
        }
    }

    // Property: ask(value, 0) >= value for any value in range
    proptest! {
        #[rstest]
        fn prop_tiered_ask_at_or_above_value(value in 0.1_f64..100_000.0) {
            let scheme = TieredTickScheme::topix100();
            if let Some(ask) = scheme.next_ask_price(value, 0, 4) {
                prop_assert!(ask.as_f64() >= value - 1e-9);
            }
        }
    }

    proptest! {
        #[rstest]
        fn prop_tiered_bid_ask_match_adjacent_ticks(
            raw_index in any::<usize>(),
            offset in 0_usize..=4,
        ) {
            let scheme = TieredTickScheme::topix100();
            let ticks = scheme.ticks();
            let index = raw_index % (ticks.len() - 1);
            let lower = ticks[index];
            let upper = ticks[index + 1];
            let value = f64::midpoint(lower.as_f64(), upper.as_f64());
            let steps = i32::try_from(offset).unwrap();

            let expected_bid = index
                .checked_sub(offset)
                .map(|target| ticks[target]);
            let expected_ask = index
                .checked_add(offset + 1)
                .filter(|target| *target < ticks.len())
                .map(|target| ticks[target]);

            prop_assert_eq!(scheme.next_bid_price(value, steps, 4), expected_bid);
            prop_assert_eq!(scheme.next_ask_price(value, steps, 4), expected_ask);
        }
    }

    // Property: ask(value, n) is monotonically increasing in n
    proptest! {
        #[rstest]
        fn prop_tiered_ask_monotonic_in_n(value in 1.0_f64..10_000.0) {
            let scheme = TieredTickScheme::topix100();
            let mut prev: Option<Price> = None;

            for n in 0..5 {
                if let Some(ask) = scheme.next_ask_price(value, n, 4) {
                    if let Some(p) = prev {
                        prop_assert!(ask >= p);
                    }
                    prev = Some(ask);
                }
            }
        }
    }

    // Property: ticks are strictly sorted
    proptest! {
        #[rstest]
        fn prop_tiered_ticks_sorted(
            start in 1.0_f64..100.0,
            step in 0.01_f64..10.0,
        ) {
            let stop = start + step * 10.0;
            if let Ok(scheme) = TieredTickScheme::new(&[(start, stop, step)], 2, 100) {
                let ticks = scheme.ticks();
                for i in 1..ticks.len() {
                    prop_assert!(ticks[i] > ticks[i - 1]);
                }
            }
        }
    }
}
