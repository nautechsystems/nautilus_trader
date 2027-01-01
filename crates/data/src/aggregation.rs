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

//! Bar aggregation machinery.
//!
//! Defines the `BarAggregator` trait and core aggregation types (tick, volume, value, time),
//! along with the `BarBuilder` and `BarAggregatorCore` components for constructing bars.

use std::{
    any::Any,
    cell::{Cell, RefCell},
    fmt::Debug,
    ops::Add,
    rc::{Rc, Weak},
    sync::Arc,
};

use ahash::AHashMap;
use anyhow::Context;
use jiff::{SignedDuration, civil::Date, tz::TimeZone};
use nautilus_common::{
    cache::Cache,
    clock::{Clock, VirtualClock},
    greeks::{GreeksCalculator, InstrumentGreeksParams},
    timer::{TimeEvent, TimeEventCallback, TimerSchedule},
};
use nautilus_core::{
    DurationNanos, UnixNanos,
    correctness::{self, FAILED},
    datetime::try_datetime_to_unix_nanos,
};
use nautilus_model::{
    data::{
        QuoteTick, TradeTick,
        bar::{Bar, BarType, get_bar_interval_ns, get_time_bar_bounds},
    },
    enums::{
        AggregationSource, AggressorSide, BarAggregation, BarIntervalType,
        ContinuousFutureAdjustmentType, OrderSide, PriceType,
    },
    identifiers::InstrumentId,
    instruments::{FixedTickScheme, TickScheme, TickSchemeRule, TieredTickScheme},
    types::{
        Price, Quantity,
        fixed::{
            FIXED_PRECISION, FIXED_SCALAR, check_float_precision, mantissa_exponent_to_fixed_i128,
            raw_scales_match,
        },
        price::{PRICE_RAW_MAX, PRICE_RAW_MIN, PriceRaw},
        quantity::QuantityRaw,
    },
};
use num_bigint::{BigInt, BigUint};
use num_integer::Integer;
use rust_decimal::{Decimal, prelude::ToPrimitive};

pub(crate) const TIME_BAR_TIMER_PREFIX: &str = "TIME_BAR_";

/// Type alias for bar handler to reduce type complexity.
type BarHandler = Box<dyn FnMut(Bar)>;

/// Trait for aggregating incoming price and trade events into time-, tick-, volume-, or value-based bars.
///
/// Implementors receive updates and produce completed bars via handlers.
pub trait BarAggregator: Any + Debug {
    /// The [`BarType`] to be aggregated.
    fn bar_type(&self) -> BarType;

    /// Returns the bar formed from inputs received since the previous bar closed, if any.
    /// The default implementation returns `None`.
    fn bar_forming(&self) -> Option<Bar> {
        None
    }

    /// If the aggregator is running and will receive data from the message bus.
    fn is_running(&self) -> bool;
    /// Sets the running state of the aggregator (receiving updates when `true`).
    fn set_is_running(&mut self, value: bool);
    /// Updates the aggregator  with the given price and size.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos);

    /// Updates the aggregator with the given quote.
    ///
    /// Skips midpoint quotes whose raw precision exceeds the standard fixed-point scale.
    fn handle_quote(&mut self, quote: QuoteTick) {
        if let Some((price, size)) = bar_quote_values(self.bar_type(), &quote) {
            self.update(price, size, quote.ts_init);
        }
    }
    /// Updates the aggregator with the given trade.
    fn handle_trade(&mut self, trade: TradeTick) {
        self.update(trade.price, trade.size, trade.ts_init);
    }
    /// Updates the aggregator with the given bar.
    fn handle_bar(&mut self, bar: Bar) {
        self.update_bar(bar, bar.volume, bar.ts_init);
    }
    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos);

    /// Advances the input timestamp for a skipped warmup copy.
    ///
    /// For a `completed_bar`, time aggregators also flush any close at `ts_init`.
    fn skip_update(&mut self, _ts_init: UnixNanos, _completed_bar: bool) {}

    /// Returns how many updates the aggregator has applied since it was created.
    ///
    /// Handling an input counts it toward the bars only if this changes, as a stale or
    /// unsupported input is skipped. The default implementation returns `0`.
    fn updates_applied(&self) -> u64 {
        0
    }
    /// Stop the aggregator, e.g., cancel timers. Default is no-op.
    fn stop(&mut self) {}
    /// Sets historical mode and the handler used for completed bars.
    fn set_historical_mode(&mut self, _historical_mode: bool, _handler: Box<dyn FnMut(Bar)>) {}
    /// Sets historical events (default implementation does nothing, `TimeBarAggregator` overrides)
    fn set_historical_events(&mut self, _events: Vec<TimeEvent>) {}
    /// Sets clock for time bar aggregators (default implementation does nothing, `TimeBarAggregator` overrides)
    fn set_clock(&mut self, _clock: Rc<RefCell<dyn Clock>>) {}
    /// Builds a bar from a time event (default implementation does nothing, `TimeBarAggregator` overrides)
    fn build_bar(&mut self, _event: &TimeEvent) {}
    /// Starts the timer for time bar aggregators.
    /// Default implementation does nothing, `TimeBarAggregator` overrides.
    /// Takes an optional Rc to create weak reference internally.
    fn start_timer(&mut self, _aggregator_rc: Option<Rc<RefCell<Box<dyn BarAggregator>>>>) {}

    /// Sets the weak reference to the aggregator wrapper (for historical mode).
    /// Default implementation does nothing, `TimeBarAggregator` overrides.
    fn set_aggregator_weak(&mut self, _weak: BarAggregatorWeak) {}

    /// Configures the continuous-future price adjustment for the underlying builder.
    fn set_adjustment(&mut self, _adjustment: Decimal, _mode: ContinuousFutureAdjustmentType) {}
    /// Sets whether empty intervals emit bars at the last close.
    /// Default implementation does nothing, `TimeBarAggregator` overrides.
    fn set_build_with_no_updates(&mut self, _value: bool) {}
    /// If the aggregator is processing historical data on a private clock.
    /// Default implementation returns `false`, `TimeBarAggregator` overrides.
    fn is_historical(&self) -> bool {
        false
    }
}

impl dyn BarAggregator {
    /// Returns a reference to this aggregator as `Any` for downcasting.
    pub fn as_any(&self) -> &dyn Any {
        self
    }
    /// Returns a mutable reference to this aggregator as `Any` for downcasting.
    pub fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

type BarAggregatorWeak = Weak<RefCell<Box<dyn BarAggregator>>>;

/// Provides a generic bar builder for aggregation.
#[derive(Debug)]
pub struct BarBuilder {
    bar_type: BarType,
    price_precision: u8,
    size_precision: u8,
    initialized: bool,
    ts_last: UnixNanos,
    updates_applied: u64,
    last_close: Option<Price>,
    open: Option<Price>,
    high: Option<Price>,
    low: Option<Price>,
    close: Option<Price>,
    volume: Quantity,
    count: usize,
    adjustment_spread: Price,
    adjustment_ratio: f64,
    adjustment_active: bool,
    adjustment_is_ratio: bool,
}

impl BarBuilder {
    /// Creates a new [`BarBuilder`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    #[must_use]
    pub fn new(bar_type: BarType, price_precision: u8, size_precision: u8) -> Self {
        correctness::check_equal(
            &bar_type.aggregation_source(),
            &AggregationSource::Internal,
            "bar_type.aggregation_source",
            "AggregationSource::Internal",
        )
        .expect(FAILED);

        Self {
            bar_type,
            price_precision,
            size_precision,
            initialized: false,
            ts_last: UnixNanos::default(),
            updates_applied: 0,
            last_close: None,
            open: None,
            high: None,
            low: None,
            close: None,
            volume: Quantity::zero(size_precision),
            count: 0,
            adjustment_spread: Price::zero(0),
            adjustment_ratio: 1.0,
            adjustment_active: false,
            adjustment_is_ratio: false,
        }
    }

    /// Configures the per-tick continuous-future price adjustment.
    ///
    /// Adjustment applies on ingress in [`Self::update`] and [`Self::update_bar`], so the running
    /// OHLC state is always in the adjusted (common) frame. The adjustment configuration is
    /// retained across [`Self::reset`] so it spans subsequent bars within the same continuous-
    /// future segment.
    ///
    /// # Panics
    ///
    /// Panics if scaling the spread `adjustment` to the fixed-point representation overflows.
    pub fn set_adjustment(&mut self, adjustment: Decimal, mode: ContinuousFutureAdjustmentType) {
        if mode.is_ratio() {
            self.adjustment_is_ratio = true;
            self.adjustment_ratio = adjustment.to_f64().unwrap_or(1.0);
            self.adjustment_active = adjustment != Decimal::ONE;
            return;
        }

        // Retain sub-display-precision offsets when adding the spread to each price.
        self.adjustment_is_ratio = false;
        let exponent = -(adjustment.scale() as i8);
        let raw_i128 =
            mantissa_exponent_to_fixed_i128(adjustment.mantissa(), exponent, FIXED_PRECISION)
                .expect("Failed to scale continuous-future adjustment to fixed precision");

        #[allow(
            clippy::useless_conversion,
            reason = "i128 to PriceRaw is real when not high-precision"
        )]
        let raw: PriceRaw = raw_i128
            .try_into()
            .expect("Continuous-future adjustment exceeds PriceRaw range");

        self.adjustment_spread = Price::from_raw(raw, FIXED_PRECISION);
        self.adjustment_active = !self.adjustment_spread.is_zero();
    }

    fn apply_adjustment_to_price(&self, price: Price) -> Price {
        if !self.adjustment_active {
            return price;
        }

        if self.adjustment_is_ratio {
            // Multiply in double; `Price::new` rounds to the target precision.
            // Float can shift 1 ULP for high-precision raws (spread mode is exact).
            return Price::new(price.as_f64() * self.adjustment_ratio, price.precision);
        }

        let mut spread = self.adjustment_spread;
        spread.precision = price.precision;
        let mut adjusted = price
            .checked_add(spread)
            .expect("Continuous-future adjustment exceeds Price bounds");
        adjusted.precision = price.precision;
        adjusted
    }

    fn accepts_price_precision(&self, precision: u8) -> bool {
        if self.adjustment_active
            && self.adjustment_is_ratio
            && let Err(e) = check_float_precision(precision)
        {
            log::warn!("Cannot apply ratio adjustment for {}: {e}", self.bar_type);
            return false;
        }

        if !raw_scales_match(self.price_precision, precision) {
            log::warn!(
                "Cannot aggregate {} with price precision {precision} at bar precision {}",
                self.bar_type,
                self.price_precision,
            );
            return false;
        }

        true
    }

    fn accepts_update_precision(&self, price: u8, size: u8) -> bool {
        if !raw_scales_match(self.size_precision, size) {
            log::warn!(
                "Cannot aggregate {} with size precision {size} at volume precision {}",
                self.bar_type,
                self.size_precision,
            );
            return false;
        }

        self.accepts_price_precision(price)
    }

    fn accepts_bar_precision(&self, bar: &Bar, volume: Quantity) -> bool {
        let [open, high, low, close] = [
            bar.open.precision,
            bar.high.precision,
            bar.low.precision,
            bar.close.precision,
        ];

        let min = open.min(high).min(low).min(close);
        let max = open.max(high).max(low).max(close);
        if !raw_scales_match(min, max) {
            log::warn!(
                "Cannot aggregate {} with mixed source bar price scales",
                self.bar_type
            );
            return false;
        }

        self.accepts_update_precision(max, volume.precision)
    }

    /// Updates the builder state with the given price, size, and init timestamp.
    ///
    /// Skips the update when price or volume scales differ or a ratio adjustment requires unsupported
    /// float precision.
    ///
    /// # Panics
    ///
    /// Panics if `high` or `low` values are unexpectedly `None` when updating.
    pub fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        if ts_init < self.ts_last || !self.accepts_update_precision(price.precision, size.precision)
        {
            return; // Not applicable
        }

        let price = self.apply_adjustment_to_price(price);
        self.accumulate([price; 4], size, ts_init);
    }

    /// Updates the builder state with a completed bar, its volume, and the bar init timestamp.
    ///
    /// Skips the update when price or volume scales differ or a ratio adjustment requires unsupported
    /// float precision.
    ///
    /// # Panics
    ///
    /// Panics if `high` or `low` values are unexpectedly `None` when updating.
    pub fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        if ts_init < self.ts_last || !self.accepts_bar_precision(&bar, volume) {
            return; // Not applicable
        }

        let prices = [bar.open, bar.high, bar.low, bar.close]
            .map(|price| self.apply_adjustment_to_price(price));
        self.accumulate(prices, volume, ts_init);
    }

    #[inline]
    fn accumulate(
        &mut self,
        [open, high, low, close]: [Price; 4],
        volume: Quantity,
        ts_init: UnixNanos,
    ) {
        if self.open.is_none() {
            self.open = Some(open);
            self.high = Some(high);
            self.low = Some(low);
            self.initialized = true;
        } else {
            if high > self.high.expect("An open bar has a high") {
                self.high = Some(high);
            }

            if low < self.low.expect("An open bar has a low") {
                self.low = Some(low);
            }
        }

        self.close = Some(close);
        self.volume = self.volume.add(volume);
        self.count += 1;
        self.updates_applied += 1;
        self.ts_last = ts_init;

        debug_assert!(self.high >= self.low, "OHLC invariant violated: high < low");
    }

    /// Resets per-bar OHLCV state.
    ///
    /// Adjustment configuration set via [`Self::set_adjustment`] is retained across resets so it
    /// spans subsequent bars within the same continuous-future segment.
    pub fn reset(&mut self) {
        self.open = None;
        self.high = None;
        self.low = None;
        self.close = None;
        self.volume = Quantity::zero(self.size_precision);
        self.count = 0;
    }

    /// Return the aggregated bar and reset.
    pub fn build_now(&mut self) -> Bar {
        self.build(self.ts_last, self.ts_last)
    }

    /// Returns the aggregated bar for the given timestamps, then resets the builder.
    ///
    /// # Panics
    ///
    /// Panics if `open`, `high`, `low`, or `close` values are `None` when building the bar.
    pub fn build(&mut self, ts_event: UnixNanos, ts_init: UnixNanos) -> Bar {
        if self.open.is_none() {
            self.open = self.last_close;
            self.high = self.last_close;
            self.low = self.last_close;
            self.close = self.last_close;
        }

        let prices = self
            .bar_prices()
            .expect("a bar requires OHLC prices or a previous close");
        let bar = self.bar(prices, ts_event, ts_init);
        self.last_close = Some(bar.close);
        self.reset();
        bar
    }

    fn bar_prices(&self) -> Option<[Price; 4]> {
        Some([self.open?, self.high?, self.low?, self.close?])
    }

    fn bar(&self, mut prices: [Price; 4], ts_event: UnixNanos, ts_init: UnixNanos) -> Bar {
        let precision = prices
            .iter()
            .fold(0, |precision, price| precision.max(price.precision));

        for price in &mut prices {
            price.precision = precision;
        }

        let [open, high, low, close] = prices;
        Bar::new(
            self.bar_type,
            open,
            if close > high { close } else { high },
            if close < low { close } else { low },
            close,
            self.volume,
            ts_event,
            ts_init,
        )
    }
}

/// Provides a means of aggregating specified bar types and sending to a registered handler.
pub struct BarAggregatorCore {
    builder: BarBuilder,
    handler: BarHandler,
    is_running: bool,
}

impl Debug for BarAggregatorCore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BarAggregatorCore))
            .field("bar_type", &self.builder.bar_type)
            .field("builder", &self.builder)
            .field("is_running", &self.is_running)
            .finish()
    }
}

impl BarAggregatorCore {
    /// Creates a new [`BarAggregatorCore`] instance.
    ///
    /// The `bar_type` is standardized so aggregators always emit bars carrying the
    /// standard form: the composite suffix is a local aggregation detail and must not
    /// leak into emitted bars, publish topics, or cache keys.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        let bar_type = bar_type.standard();
        Self {
            builder: BarBuilder::new(bar_type, price_precision, size_precision),
            handler: Box::new(handler),
            is_running: false,
        }
    }

    /// Sets the running state of the aggregator (receives updates when `true`).
    pub const fn set_is_running(&mut self, value: bool) {
        self.is_running = value;
    }

    fn set_handler(&mut self, handler: BarHandler) {
        self.handler = handler;
    }

    fn is_stale(&self, ts_init: UnixNanos) -> bool {
        ts_init < self.builder.ts_last
    }

    fn build_now_and_send(&mut self) {
        let bar = self.builder.build_now();
        (self.handler)(bar);
    }

    fn build_and_send(&mut self, ts_event: UnixNanos, ts_init: UnixNanos) {
        let bar = self.builder.build(ts_event, ts_init);
        (self.handler)(bar);
    }

    fn set_adjustment(&mut self, adjustment: Decimal, mode: ContinuousFutureAdjustmentType) {
        self.builder.set_adjustment(adjustment, mode);
    }
}

macro_rules! impl_core_bar_aggregator {
    () => {
        impl_core_bar_aggregator! {
            fn bar_forming(&self) -> Option<Bar> {
                let builder = &self.core.builder;
                let prices = builder.bar_prices()?;
                Some(builder.bar(prices, builder.ts_last, builder.ts_last))
            }
        }
    };
    ($bar_forming:item) => {
        fn bar_type(&self) -> BarType {
            self.core.builder.bar_type
        }

        $bar_forming

        fn is_running(&self) -> bool {
            self.core.is_running
        }

        fn set_is_running(&mut self, value: bool) {
            self.core.set_is_running(value);
        }

        fn skip_update(&mut self, ts_init: UnixNanos, _completed_bar: bool) {
            let builder = &mut self.core.builder;
            builder.ts_last = builder.ts_last.max(ts_init);
        }

        fn updates_applied(&self) -> u64 {
            self.core.builder.updates_applied
        }

        fn set_historical_mode(&mut self, _historical_mode: bool, handler: Box<dyn FnMut(Bar)>) {
            self.core.set_handler(handler);
        }

        fn set_adjustment(&mut self, adjustment: Decimal, mode: ContinuousFutureAdjustmentType) {
            self.core.set_adjustment(adjustment, mode);
        }
    };
}

/// Provides a means of building tick bars aggregated from quote and trades.
///
/// When received tick count reaches the step threshold of the bar
/// specification, then a bar is created and sent to the handler.
#[derive(Debug)]
pub struct TickBarAggregator {
    core: BarAggregatorCore,
}

impl TickBarAggregator {
    /// Creates a new [`TickBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
        }
    }
}

impl BarAggregator for TickBarAggregator {
    impl_core_bar_aggregator!();

    /// Apply the given update to the aggregator.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        self.core.builder.update(price, size, ts_init);
        let spec = self.core.builder.bar_type.spec();

        if self.core.builder.count >= spec.step.get() {
            self.core.build_now_and_send();
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        self.core.builder.update_bar(bar, volume, ts_init);
        let spec = self.core.builder.bar_type.spec();

        if self.core.builder.count >= spec.step.get() {
            self.core.build_now_and_send();
        }
    }
}

/// Aggregates bars based on tick buy/sell imbalance.
///
/// Increments imbalance by +1 for buyer-aggressed trades and -1 for seller-aggressed trades.
/// Emits a bar when the absolute imbalance reaches the step threshold.
#[derive(Debug)]
pub struct TickImbalanceBarAggregator {
    core: BarAggregatorCore,
    imbalance: isize,
}

impl TickImbalanceBarAggregator {
    /// Creates a new [`TickImbalanceBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
            imbalance: 0,
        }
    }
}

impl BarAggregator for TickImbalanceBarAggregator {
    impl_core_bar_aggregator!();

    /// Apply the given update to the aggregator.
    ///
    /// Note: side-aware logic lives in `handle_trade`. This method is used for
    /// quote/bar updates where no aggressor side is available.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        self.core.builder.update(price, size, ts_init);
    }

    fn handle_trade(&mut self, trade: TradeTick) {
        if self.core.is_stale(trade.ts_init)
            || !self
                .core
                .builder
                .accepts_update_precision(trade.price.precision, trade.size.precision)
        {
            return;
        }

        self.core
            .builder
            .update(trade.price, trade.size, trade.ts_init);

        let delta = match trade.aggressor_side {
            AggressorSide::Buy => 1,
            AggressorSide::Sell => -1,
            AggressorSide::NoAggressor => return,
        };

        self.imbalance += delta;
        let threshold = self.core.builder.bar_type.spec().step.get();
        if self.imbalance.unsigned_abs() >= threshold {
            self.core.build_now_and_send();
            self.imbalance = 0;
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        self.core.builder.update_bar(bar, volume, ts_init);
    }
}

/// Aggregates bars based on consecutive buy/sell tick runs.
#[derive(Debug)]
pub struct TickRunsBarAggregator {
    core: BarAggregatorCore,
    current_run_side: Option<AggressorSide>,
    run_count: usize,
}

impl TickRunsBarAggregator {
    /// Creates a new [`TickRunsBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
            current_run_side: None,
            run_count: 0,
        }
    }
}

impl BarAggregator for TickRunsBarAggregator {
    impl_core_bar_aggregator!();

    /// Apply the given update to the aggregator.
    ///
    /// Note: side-aware logic lives in `handle_trade`. This method is used for
    /// quote/bar updates where no aggressor side is available.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        self.core.builder.update(price, size, ts_init);
    }

    fn handle_trade(&mut self, trade: TradeTick) {
        if self.core.is_stale(trade.ts_init)
            || !self
                .core
                .builder
                .accepts_update_precision(trade.price.precision, trade.size.precision)
        {
            return;
        }

        let side = match trade.aggressor_side {
            AggressorSide::Buy => AggressorSide::Buy,
            AggressorSide::Sell => AggressorSide::Sell,
            AggressorSide::NoAggressor => {
                self.core
                    .builder
                    .update(trade.price, trade.size, trade.ts_init);
                return;
            }
        };

        if self.current_run_side != Some(side) {
            self.current_run_side = Some(side);
            self.run_count = 0;
            self.core.builder.reset();
        }

        self.core
            .builder
            .update(trade.price, trade.size, trade.ts_init);
        self.run_count += 1;

        let threshold = self.core.builder.bar_type.spec().step.get();
        if self.run_count >= threshold {
            self.core.build_now_and_send();
            self.run_count = 0;
            self.current_run_side = None;
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        self.core.builder.update_bar(bar, volume, ts_init);
    }
}

/// Provides a means of building volume bars aggregated from quote and trades.
#[derive(Debug)]
pub struct VolumeBarAggregator {
    core: BarAggregatorCore,
    step: Quantity,
}

impl VolumeBarAggregator {
    /// Creates a new [`VolumeBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
            step: step_as_quantity(bar_type.spec().step.get(), size_precision),
        }
    }

    fn aggregate_volume(&mut self, volume: Quantity, update: impl Fn(&mut BarBuilder, Quantity)) {
        let mut remaining = volume;
        let step = self.step;

        while remaining.non_zero() {
            debug_assert!(
                self.core.builder.volume < step,
                "builder volume must stay below the step threshold between emissions"
            );

            let mut volume_diff = step - self.core.builder.volume;
            volume_diff.precision = volume.precision;

            if remaining < volume_diff {
                update(&mut self.core.builder, remaining);
                break;
            }

            update(&mut self.core.builder, volume_diff);

            self.core.build_now_and_send();
            remaining = remaining - volume_diff;
        }
    }
}

impl BarAggregator for VolumeBarAggregator {
    impl_core_bar_aggregator!();

    /// Apply the given update to the aggregator.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        if self.core.is_stale(ts_init)
            || !self
                .core
                .builder
                .accepts_update_precision(price.precision, size.precision)
        {
            return;
        }

        self.aggregate_volume(size, |builder, volume| {
            builder.update(price, volume, ts_init);
        });
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        if self.core.is_stale(ts_init) || !self.core.builder.accepts_bar_precision(&bar, volume) {
            return;
        }

        self.aggregate_volume(volume, |builder, volume| {
            builder.update_bar(bar, volume, ts_init);
        });
    }
}

/// Aggregates bars based on buy/sell volume imbalance.
#[derive(Debug)]
pub struct VolumeImbalanceBarAggregator {
    core: BarAggregatorCore,
    imbalance: Quantity,
    imbalance_side: AggressorSide,
    step: Quantity,
}

impl VolumeImbalanceBarAggregator {
    /// Creates a new [`VolumeImbalanceBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        let step = step_as_quantity(bar_type.spec().step.get(), size_precision);

        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
            imbalance: Quantity::zero(size_precision),
            imbalance_side: AggressorSide::NoAggressor,
            step,
        }
    }
}

impl BarAggregator for VolumeImbalanceBarAggregator {
    impl_core_bar_aggregator!();

    /// Apply the given update to the aggregator.
    ///
    /// Note: side-aware logic lives in `handle_trade`. This method is used for
    /// quote/bar updates where no aggressor side is available.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        self.core.builder.update(price, size, ts_init);
    }

    fn handle_trade(&mut self, trade: TradeTick) {
        if self.core.is_stale(trade.ts_init)
            || !self
                .core
                .builder
                .accepts_update_precision(trade.price.precision, trade.size.precision)
        {
            return;
        }

        let side = match trade.aggressor_side {
            AggressorSide::Buy => AggressorSide::Buy,
            AggressorSide::Sell => AggressorSide::Sell,
            AggressorSide::NoAggressor => {
                self.core
                    .builder
                    .update(trade.price, trade.size, trade.ts_init);
                return;
            }
        };

        let mut remaining = trade.size;
        while remaining.non_zero() {
            let mut needed = self.step - self.imbalance;
            needed.precision = trade.size.precision;
            let qty_chunk = remaining.min(needed);

            self.core
                .builder
                .update(trade.price, qty_chunk, trade.ts_init);

            if self.imbalance_side == side {
                self.imbalance = self.imbalance + qty_chunk;
            } else if qty_chunk >= self.imbalance {
                self.imbalance = qty_chunk - self.imbalance;
                self.imbalance_side = side;
            } else {
                self.imbalance = self.imbalance - qty_chunk;
            }

            remaining = remaining - qty_chunk;

            if self.imbalance >= self.step {
                self.core.build_now_and_send();
                self.imbalance = Quantity::zero(trade.size.precision);
                self.imbalance_side = AggressorSide::NoAggressor;
            }
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        self.core.builder.update_bar(bar, volume, ts_init);
    }
}

/// Aggregates bars based on consecutive buy/sell volume runs.
#[derive(Debug)]
pub struct VolumeRunsBarAggregator {
    core: BarAggregatorCore,
    current_run_side: Option<AggressorSide>,
    run_volume: Quantity,
    step: Quantity,
}

impl VolumeRunsBarAggregator {
    /// Creates a new [`VolumeRunsBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        let step = step_as_quantity(bar_type.spec().step.get(), size_precision);

        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
            current_run_side: None,
            run_volume: Quantity::zero(size_precision),
            step,
        }
    }
}

impl BarAggregator for VolumeRunsBarAggregator {
    impl_core_bar_aggregator!();

    /// Apply the given update to the aggregator.
    ///
    /// Note: side-aware logic lives in `handle_trade`. This method is used for
    /// quote/bar updates where no aggressor side is available.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        self.core.builder.update(price, size, ts_init);
    }

    fn handle_trade(&mut self, trade: TradeTick) {
        if self.core.is_stale(trade.ts_init)
            || !self
                .core
                .builder
                .accepts_update_precision(trade.price.precision, trade.size.precision)
        {
            return;
        }

        let side = match trade.aggressor_side {
            AggressorSide::Buy => AggressorSide::Buy,
            AggressorSide::Sell => AggressorSide::Sell,
            AggressorSide::NoAggressor => {
                self.core
                    .builder
                    .update(trade.price, trade.size, trade.ts_init);
                return;
            }
        };

        if self.current_run_side != Some(side) {
            self.current_run_side = Some(side);
            self.run_volume = Quantity::zero(trade.size.precision);
            self.core.builder.reset();
        }

        let mut remaining = trade.size;
        while remaining.non_zero() {
            let mut needed = self.step - self.run_volume;
            needed.precision = trade.size.precision;
            let chunk = remaining.min(needed);

            self.core.builder.update(trade.price, chunk, trade.ts_init);

            self.run_volume = self.run_volume + chunk;
            remaining = remaining - chunk;

            if self.run_volume >= self.step {
                self.core.build_now_and_send();
                self.run_volume = Quantity::zero(trade.size.precision);
                self.current_run_side = None;
            }
        }

        // Leftover volume past the last emitted bar starts a new run on the same
        // side; without this the next same-side trade reads as a side change and
        // resets the builder, silently dropping the pending volume.
        if self.run_volume.non_zero() {
            self.current_run_side = Some(side);
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        self.core.builder.update_bar(bar, volume, ts_init);
    }
}

/// Provides a means of building value bars aggregated from quote and trades.
///
/// When received value reaches the step threshold of the bar
/// specification, then a bar is created and sent to the handler.
#[derive(Debug)]
pub struct ValueBarAggregator {
    core: BarAggregatorCore,
    cum_value: Decimal,
}

impl ValueBarAggregator {
    /// Creates a new [`ValueBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
            cum_value: Decimal::ZERO,
        }
    }

    #[must_use]
    /// Returns the cumulative value for the aggregator.
    pub const fn get_cumulative_value(&self) -> Decimal {
        self.cum_value
    }

    fn aggregate_value(
        &mut self,
        price: Decimal,
        volume: Quantity,
        update: impl Fn(&mut BarBuilder, Quantity),
    ) {
        let step_value = Decimal::from(self.core.builder.bar_type.spec().step.get());
        let precision = volume.precision;
        let mut remaining = volume.as_decimal();
        while remaining > Decimal::ZERO {
            // cum_value < step_value holds between emissions, so a zero value_update
            // (zero price) always falls into the accumulate branch below and the
            // division cannot see a zero divisor.
            debug_assert!(self.cum_value < step_value);
            let value_update = price * remaining;
            if self.cum_value + value_update < step_value {
                self.cum_value += value_update;
                update(
                    &mut self.core.builder,
                    quantity_from_decimal(remaining, precision),
                );
                break;
            }

            let value_diff = step_value - self.cum_value;
            let mut volume_diff = remaining * (value_diff / value_update);

            // Clamp to minimum representable size to avoid zero-volume bars
            if is_below_min_size_decimal(volume_diff, precision) {
                if is_below_min_size_decimal(remaining, precision) {
                    break;
                }

                volume_diff = min_size_decimal(precision);
            }

            // Subtract the representable quantity actually applied, not the ideal
            // fraction, so rounding does not leak volume from the accounting
            let applied = quantity_from_decimal(volume_diff, precision);
            update(&mut self.core.builder, applied);

            self.core.build_now_and_send();
            self.cum_value = Decimal::ZERO;
            remaining -= applied.as_decimal();
        }
    }
}

impl BarAggregator for ValueBarAggregator {
    impl_core_bar_aggregator!();

    /// Apply the given update to the aggregator.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        if self.core.is_stale(ts_init)
            || !self
                .core
                .builder
                .accepts_update_precision(price.precision, size.precision)
        {
            return;
        }

        self.aggregate_value(price.as_decimal(), size, |builder, volume| {
            builder.update(price, volume, ts_init);
        });
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        if self.core.is_stale(ts_init) || !self.core.builder.accepts_bar_precision(&bar, volume) {
            return;
        }

        let precision = if bar.instrument_id().is_synthetic() {
            bar.close.precision
        } else {
            self.core.builder.price_precision
        };

        let average_price =
            ((bar.high.as_decimal() + bar.low.as_decimal() + bar.close.as_decimal())
                / Decimal::from(3))
            .round_dp(u32::from(precision));

        self.aggregate_value(average_price, volume, |builder, volume| {
            builder.update_bar(bar, volume, ts_init);
        });
    }
}

/// Aggregates bars based on buy/sell notional imbalance.
#[derive(Debug)]
pub struct ValueImbalanceBarAggregator {
    core: BarAggregatorCore,
    imbalance_value: Decimal,
    step_value: Decimal,
}

impl ValueImbalanceBarAggregator {
    /// Creates a new [`ValueImbalanceBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
            imbalance_value: Decimal::ZERO,
            step_value: Decimal::from(bar_type.spec().step.get()),
        }
    }

    fn apply_chunk(
        &mut self,
        trade: TradeTick,
        mut value_chunk: Decimal,
        size_remaining: Decimal,
        side_sign: Decimal,
    ) -> Option<Decimal> {
        let precision = trade.size.precision;
        let price_value = trade.price.as_decimal();
        let mut size_chunk = value_chunk / price_value;
        if is_below_min_size_decimal(size_chunk, precision) {
            if is_below_min_size_decimal(size_remaining, precision) {
                return None;
            }

            size_chunk = min_size_decimal(precision);
            value_chunk = price_value * size_chunk;
        }

        // Account for ideal notional unless clamped, but conserve the representable volume
        let applied = quantity_from_decimal(size_chunk, precision);
        self.core
            .builder
            .update(trade.price, applied, trade.ts_init);
        self.imbalance_value += side_sign * value_chunk;

        self.build_if_complete();

        Some(applied.as_decimal())
    }

    fn build_if_complete(&mut self) {
        if self.imbalance_value.abs() >= self.step_value {
            self.core.build_now_and_send();
            self.imbalance_value = Decimal::ZERO;
        }
    }
}

impl BarAggregator for ValueImbalanceBarAggregator {
    impl_core_bar_aggregator!();

    /// Apply the given update to the aggregator.
    ///
    /// Note: side-aware logic lives in `handle_trade`. This method is used for
    /// quote/bar updates where no aggressor side is available.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        self.core.builder.update(price, size, ts_init);
    }

    fn handle_trade(&mut self, trade: TradeTick) {
        if self.core.is_stale(trade.ts_init)
            || !self
                .core
                .builder
                .accepts_update_precision(trade.price.precision, trade.size.precision)
        {
            return;
        }

        let price_value = trade.price.as_decimal();
        if price_value.is_zero() {
            self.core
                .builder
                .update(trade.price, trade.size, trade.ts_init);
            return;
        }

        let (side_sign, side_is_buy) = match trade.aggressor_side {
            AggressorSide::Buy => (Decimal::ONE, true),
            AggressorSide::Sell => (Decimal::NEGATIVE_ONE, false),
            AggressorSide::NoAggressor => {
                self.core
                    .builder
                    .update(trade.price, trade.size, trade.ts_init);
                return;
            }
        };

        let precision = trade.size.precision;
        let mut size_remaining = trade.size.as_decimal();
        while size_remaining > Decimal::ZERO {
            let value_remaining = price_value * size_remaining;

            let value_chunk = if self.imbalance_value.is_zero()
                || self.imbalance_value.is_sign_positive() == side_is_buy
            {
                let needed = self.step_value - self.imbalance_value.abs();
                if value_remaining <= needed {
                    self.imbalance_value += side_sign * value_remaining;
                    self.core.builder.update(
                        trade.price,
                        quantity_from_decimal(size_remaining, precision),
                        trade.ts_init,
                    );

                    self.build_if_complete();
                    break;
                }

                needed
            } else {
                self.imbalance_value.abs().min(value_remaining)
            };

            let Some(size_applied) =
                self.apply_chunk(trade, value_chunk, size_remaining, side_sign)
            else {
                break;
            };

            size_remaining -= size_applied;
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        self.core.builder.update_bar(bar, volume, ts_init);
    }
}

/// Aggregates bars based on consecutive buy/sell notional runs.
#[derive(Debug)]
pub struct ValueRunsBarAggregator {
    core: BarAggregatorCore,
    current_run_side: Option<AggressorSide>,
    run_value: Decimal,
    step_value: Decimal,
}

impl ValueRunsBarAggregator {
    /// Creates a new [`ValueRunsBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        handler: H,
    ) -> Self {
        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
            current_run_side: None,
            run_value: Decimal::ZERO,
            step_value: Decimal::from(bar_type.spec().step.get()),
        }
    }
}

impl BarAggregator for ValueRunsBarAggregator {
    impl_core_bar_aggregator!();

    /// Apply the given update to the aggregator.
    ///
    /// Note: side-aware logic lives in `handle_trade`. This method is used for
    /// quote/bar updates where no aggressor side is available.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        self.core.builder.update(price, size, ts_init);
    }

    fn handle_trade(&mut self, trade: TradeTick) {
        if self.core.is_stale(trade.ts_init)
            || !self
                .core
                .builder
                .accepts_update_precision(trade.price.precision, trade.size.precision)
        {
            return;
        }

        let price_value = trade.price.as_decimal();
        if price_value.is_zero() {
            self.core
                .builder
                .update(trade.price, trade.size, trade.ts_init);
            return;
        }

        let side = match trade.aggressor_side {
            AggressorSide::Buy => AggressorSide::Buy,
            AggressorSide::Sell => AggressorSide::Sell,
            AggressorSide::NoAggressor => {
                self.core
                    .builder
                    .update(trade.price, trade.size, trade.ts_init);
                return;
            }
        };

        if self.current_run_side != Some(side) {
            self.current_run_side = Some(side);
            self.run_value = Decimal::ZERO;
            self.core.builder.reset();
        }

        let precision = trade.size.precision;
        let mut size_remaining = trade.size.as_decimal();
        while size_remaining > Decimal::ZERO {
            let value_update = price_value * size_remaining;
            if self.run_value + value_update < self.step_value {
                self.run_value += value_update;
                self.core.builder.update(
                    trade.price,
                    quantity_from_decimal(size_remaining, precision),
                    trade.ts_init,
                );
                break;
            }

            let value_needed = self.step_value - self.run_value;
            let mut size_chunk = value_needed / price_value;

            // Clamp to minimum representable size to avoid zero-volume bars
            if is_below_min_size_decimal(size_chunk, precision) {
                if is_below_min_size_decimal(size_remaining, precision) {
                    break;
                }
                size_chunk = min_size_decimal(precision);
            }

            // Subtract the representable quantity actually applied, not the ideal
            // fraction, so rounding does not leak volume from the accounting
            let applied = quantity_from_decimal(size_chunk, precision);
            self.core
                .builder
                .update(trade.price, applied, trade.ts_init);

            self.core.build_now_and_send();
            self.run_value = Decimal::ZERO;
            self.current_run_side = None;
            size_remaining -= applied.as_decimal();
        }

        // Leftover value past the last emitted bar starts a new run on the same
        // side; without this the next same-side trade reads as a side change and
        // resets the builder, silently dropping the pending volume.
        if self.run_value > Decimal::ZERO {
            self.current_run_side = Some(side);
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        self.core.builder.update_bar(bar, volume, ts_init);
    }
}

/// Provides a means of building Renko bars aggregated from quote and trades.
///
/// Renko bars are created when the price moves by a fixed amount (brick size)
/// regardless of time or volume. Each bar represents a price movement equal
/// to the step size in the bar specification.
#[derive(Debug)]
pub struct RenkoBarAggregator {
    core: BarAggregatorCore,
    pub brick_size: Price,
    last_close: Option<Price>,
}

impl RenkoBarAggregator {
    /// Creates a new [`RenkoBarAggregator`] instance.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        price_increment: Price,
        handler: H,
    ) -> Self {
        let brick_size = Price::from_raw(
            price_increment.raw() * bar_type.spec().step.get() as PriceRaw,
            price_increment.precision,
        );

        Self {
            core: BarAggregatorCore::new(bar_type, price_precision, size_precision, handler),
            brick_size,
            last_close: None,
        }
    }

    fn build_bricks(&mut self, price: Price, ts_init: UnixNanos) {
        let Some(last_close) = self.last_close else {
            self.last_close = Some(price);
            return;
        };

        let rising = price > last_close;

        let mut remaining_move = if rising {
            price - last_close
        } else {
            last_close - price
        };

        if remaining_move < self.brick_size {
            return;
        }

        assert!(
            self.brick_size.is_positive(),
            "Renko brick size must be positive"
        );
        let mut current_close = last_close;
        let total_volume = self.core.builder.volume;

        while remaining_move >= self.brick_size {
            let mut brick_close = if rising {
                current_close + self.brick_size
            } else {
                current_close - self.brick_size
            };

            brick_close.precision = brick_close.precision.max(price.precision);
            let (brick_high, brick_low) = if rising {
                (brick_close, current_close)
            } else {
                (current_close, brick_close)
            };

            self.core.builder.open = Some(current_close);
            self.core.builder.high = Some(brick_high);
            self.core.builder.low = Some(brick_low);
            self.core.builder.close = Some(brick_close);
            self.core.builder.volume = total_volume;
            self.core.builder.count = 1;
            self.core.builder.ts_last = ts_init;
            self.core.builder.initialized = true;
            self.core.build_and_send(ts_init, ts_init);

            current_close = brick_close;
            self.last_close = Some(brick_close);
            remaining_move = remaining_move - self.brick_size;
        }
    }
}

impl BarAggregator for RenkoBarAggregator {
    impl_core_bar_aggregator! {
        fn bar_forming(&self) -> Option<Bar> {
            let builder = &self.core.builder;
            let open = self.last_close?;
            let close = builder.close?;
            let prices = [open, open.max(close), open.min(close), close];
            Some(builder.bar(prices, builder.ts_last, builder.ts_last))
        }
    }

    /// Apply the given update to the aggregator.
    ///
    /// For Renko bars, we check if the price movement from the last close
    /// is greater than or equal to the brick size. If so, we create new bars.
    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        if self.core.is_stale(ts_init)
            || !self
                .core
                .builder
                .accepts_update_precision(price.precision, size.precision)
        {
            return;
        }

        // Always update the builder with the current tick
        self.core.builder.update(price, size, ts_init);
        let price = self.core.builder.apply_adjustment_to_price(price);
        self.build_bricks(price, ts_init);
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        if self.core.is_stale(ts_init) || !self.core.builder.accepts_bar_precision(&bar, volume) {
            return;
        }

        // Always update the builder with the current bar
        self.core.builder.update_bar(bar, volume, ts_init);
        let close = self.core.builder.apply_adjustment_to_price(bar.close);
        self.build_bricks(close, ts_init);
    }
}

/// Provides a means of building time bars aggregated from quote and trades.
///
/// At each aggregation time interval, a bar is created and sent to the handler.
pub struct TimeBarAggregator {
    core: BarAggregatorCore,
    clock: Rc<RefCell<dyn Clock>>,
    interval_ns: DurationNanos,
    build_with_no_updates: bool,
    timestamp_on_close: bool,
    is_left_open: bool,
    time_bars_origin_offset: Option<SignedDuration>,
    time_zone: TimeZone,
    bar_build_delay: u64,
    calendar_origin: Option<Date>,
    warmup_origin: Option<Date>,
    timer_name: String,
    timer_active: Rc<Cell<bool>>,
    timer_callback: Option<Weak<dyn Fn(TimeEvent)>>,
    aggregator_weak: Option<BarAggregatorWeak>,
    stored_open_ns: UnixNanos,
    last_close_ns: Option<UnixNanos>,
    next_close_ns: UnixNanos,
    skip_first_non_full_bar: bool,
    first_close_ns: UnixNanos,
    skip_gap_bar: bool,
    aggregates_ticks: bool,
    timer_source: Option<BarAggregatorWeak>,
    pub historical_mode: bool,
    historical_events: Vec<TimeEvent>,
    historical_event_at_ts_init: Option<TimeEvent>,
    history_end_ns: Option<UnixNanos>,
    live_start_ns: Option<UnixNanos>,
    warmup_source: Option<BarAggregatorWeak>,
    warmup_dependents: Vec<BarAggregatorWeak>,
    warmup_time_dependents: Vec<BarAggregatorWeak>,
}

impl Debug for TimeBarAggregator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(TimeBarAggregator))
            .field("core", &self.core)
            .field("build_with_no_updates", &self.build_with_no_updates)
            .field("timestamp_on_close", &self.timestamp_on_close)
            .field("is_left_open", &self.is_left_open)
            .field("timer_name", &self.timer_name)
            .field("timer_active", &self.timer_active.get())
            .field("interval_ns", &self.interval_ns)
            .field("bar_build_delay", &self.bar_build_delay)
            .field("skip_first_non_full_bar", &self.skip_first_non_full_bar)
            .finish()
    }
}

impl TimeBarAggregator {
    /// Creates a new [`TimeBarAggregator`] instance.
    ///
    /// `time_zone` aligns day, week, month, and year boundaries to local civil time. Shorter
    /// periods keep UTC alignment. `time_bars_origin_offset` shifts the nominal boundary;
    /// `bar_build_delay` adds an elapsed delay in microseconds after each resolved boundary.
    ///
    /// # Panics
    ///
    /// Panics if `bar_type.aggregation_source` is not `AggregationSource::Internal`.
    #[expect(clippy::too_many_arguments)]
    pub fn new<H: FnMut(Bar) + 'static>(
        bar_type: BarType,
        price_precision: u8,
        size_precision: u8,
        clock: Rc<RefCell<dyn Clock>>,
        handler: H,
        build_with_no_updates: bool,
        timestamp_on_close: bool,
        interval_type: BarIntervalType,
        time_bars_origin_offset: Option<SignedDuration>,
        time_zone: TimeZone,
        bar_build_delay: u64,
        skip_first_non_full_bar: bool,
    ) -> Self {
        let is_left_open = match interval_type {
            BarIntervalType::LeftOpen => true,
            BarIntervalType::RightOpen => false,
        };

        let core = BarAggregatorCore::new(bar_type, price_precision, size_precision, handler);
        let timer_name = format!("{TIME_BAR_TIMER_PREFIX}{}", core.builder.bar_type);

        Self {
            core,
            clock,
            interval_ns: get_bar_interval_ns(&bar_type),
            build_with_no_updates,
            timestamp_on_close,
            is_left_open,
            time_bars_origin_offset,
            time_zone,
            bar_build_delay,
            calendar_origin: None,
            warmup_origin: None,
            timer_name,
            timer_active: Rc::new(Cell::new(false)),
            timer_callback: None,
            aggregator_weak: None,
            stored_open_ns: UnixNanos::default(),
            last_close_ns: None,
            next_close_ns: UnixNanos::default(),
            skip_first_non_full_bar,
            first_close_ns: UnixNanos::default(),
            skip_gap_bar: skip_first_non_full_bar,
            aggregates_ticks: !bar_type.is_composite(),
            timer_source: None,
            historical_mode: false,
            historical_events: Vec::new(),
            historical_event_at_ts_init: None,
            history_end_ns: None,
            live_start_ns: None,
            warmup_source: None,
            warmup_dependents: Vec::new(),
            warmup_time_dependents: Vec::new(),
        }
    }

    /// Returns the calendar time zone used to align bar boundaries.
    #[must_use]
    pub(crate) fn time_zone(&self) -> &TimeZone {
        &self.time_zone
    }

    /// Returns the origin offset used to align bar boundaries.
    #[must_use]
    pub(crate) fn time_bars_origin_offset(&self) -> Option<SignedDuration> {
        self.time_bars_origin_offset
    }

    /// Sets the clock for the aggregator (internal method).
    pub fn set_clock_internal(&mut self, clock: Rc<RefCell<dyn Clock>>) {
        self.clock = clock;
    }

    /// Starts the time bar aggregator, scheduling periodic bar builds on the clock.
    ///
    /// Creates a callback to `build_bar` using a weak reference to the aggregator.
    ///
    /// # Panics
    ///
    /// Panics if `aggregator_rc` is None and `aggregator_weak` hasn't been set, or if timer registration fails.
    pub fn start_timer_internal(
        &mut self,
        aggregator_rc: Option<Rc<RefCell<Box<dyn BarAggregator>>>>,
    ) {
        // Read before the new callback resets the timer flag, a stopped timer tracks no close
        let prior_pending = self.next_close();
        let callback = self.create_timer_callback(aggregator_rc);

        let now = self.clock.borrow().utc_now();
        let today = self.time_zone.to_datetime(now).date();

        if self.historical_mode {
            self.warmup_origin = Some(today);
        }
        // A live timer which continues warmup stays on the warmup's grid
        self.calendar_origin = Some(self.warmup_origin.unwrap_or(today));
        let (previous, open, close) = get_time_bar_bounds(
            now,
            &self.bar_type(),
            self.time_bars_origin_offset,
            &self.time_zone,
            self.calendar_origin,
        );
        let delay = SignedDuration::from_micros(self.bar_build_delay as i64);
        let start_time = open + delay;
        let start_time_ns = UnixNanos::from(start_time);
        let uses_calendar_timer = self.uses_calendar_timer();
        let starts_on_close = start_time == now;
        // Warmup can process the close at the start time before the live timer starts, or with a
        // build delay leave it pending just ahead
        let fire_immediately = if starts_on_close {
            self.last_close_ns != Some(start_time_ns)
        } else {
            start_time > now && prior_pending == Some(start_time_ns)
        };
        let first_close_ns = if fire_immediately {
            start_time_ns
        } else {
            UnixNanos::from(close + delay)
        };

        if uses_calendar_timer {
            self.clock
                .borrow_mut()
                .set_timer_schedule(
                    &self.timer_name,
                    Arc::new(TimeBarCloseSchedule {
                        bar_type: self.bar_type(),
                        origin_offset: self.time_bars_origin_offset,
                        time_zone: self.time_zone.clone(),
                        calendar_origin: self.calendar_origin,
                        delay,
                        start_time_ns,
                    }),
                    None,
                    Some(callback),
                    Some(true),
                    Some(fire_immediately),
                )
                .expect(FAILED);

            self.stored_open_ns = if fire_immediately {
                UnixNanos::from(previous + delay)
            } else {
                start_time_ns
            };
        } else {
            self.clock
                .borrow_mut()
                .set_timer_ns(
                    &self.timer_name,
                    self.interval_ns,
                    Some(start_time_ns),
                    None,
                    Some(callback),
                    Some(true),
                    Some(fire_immediately),
                )
                .expect(FAILED);

            self.stored_open_ns = first_close_ns.saturating_sub(self.interval_ns);
        }

        self.set_first_partial_close(
            prior_pending,
            first_close_ns,
            starts_on_close.then_some(start_time_ns),
        );
        self.remember_timer_callback();

        self.next_close_ns = if uses_calendar_timer {
            first_close_ns
        } else {
            self.clock
                .borrow()
                .next_time_ns(&self.timer_name)
                .unwrap_or(first_close_ns)
        };

        log::debug!(
            "Started timer {}, start_time={:?}, historical_mode={}, fire_immediately={}, now={:?}, bar_build_delay={}",
            self.timer_name,
            start_time,
            self.historical_mode,
            fire_immediately,
            now,
            self.bar_build_delay
        );
    }

    fn create_timer_callback(
        &mut self,
        aggregator_rc: Option<Rc<RefCell<Box<dyn BarAggregator>>>>,
    ) -> TimeEventCallback {
        let aggregator_weak = if let Some(rc) = aggregator_rc {
            let weak = Rc::downgrade(&rc);
            self.aggregator_weak = Some(Weak::clone(&weak));
            weak
        } else {
            self.aggregator_weak
                .as_ref()
                .map(Weak::clone)
                .expect("Aggregator weak reference must be set before calling start_timer()")
        };

        self.timer_active.set(false);
        self.timer_active = Rc::new(Cell::new(true));
        let active = Rc::clone(&self.timer_active);
        TimeEventCallback::RustLocal(Rc::new(move |event: TimeEvent| {
            if !active.get() {
                return;
            }

            if let Some(agg) = aggregator_weak.upgrade() {
                Self::dispatch_timer(&agg, &event);
            }
        }))
    }

    fn set_first_partial_close(
        &mut self,
        prior_pending: Option<UnixNanos>,
        first_close: UnixNanos,
        close_at_start: Option<UnixNanos>,
    ) {
        // An interval already being tracked is no more partial than when tracking began, and
        // request history also tracks the later intervals it had no data to advance into.
        let is_tracked = prior_pending.is_some_and(|pending| {
            pending == first_close
                || (pending < first_close && !self.historical_mode && self.history_end_ns.is_some())
        });

        if self.skip_first_non_full_bar && !is_tracked {
            self.first_close_ns = close_at_start.unwrap_or(first_close);
        }
    }

    fn remember_timer_callback(&mut self) {
        self.timer_callback = self
            .clock
            .borrow()
            .as_any()
            .downcast_ref::<VirtualClock>()
            .and_then(|clock| match clock.timer_callback(&self.timer_name) {
                Some(TimeEventCallback::RustLocal(callback)) => Some(Rc::downgrade(&callback)),
                _ => None,
            });
    }

    pub(crate) fn set_subscription_source(&mut self, aggregates_ticks: bool) {
        self.aggregates_ticks = aggregates_ticks;
        self.timer_source = None;
    }

    pub(crate) fn zero_volume(&self) -> Quantity {
        Quantity::zero(self.core.builder.size_precision)
    }

    pub(crate) fn set_timer_source(&mut self, source: BarAggregatorWeak) {
        let mut current = Some(Weak::clone(&source));

        while let Some(candidate) = current {
            if self
                .aggregator_weak
                .as_ref()
                .is_some_and(|target| Weak::ptr_eq(target, &candidate))
            {
                log::warn!(
                    "Cannot link time bar source for {}, circular dependency",
                    self.bar_type()
                );
                return;
            }

            current = candidate.upgrade().and_then(|source| {
                source
                    .borrow()
                    .as_any()
                    .downcast_ref::<Self>()?
                    .timer_source
                    .clone()
            });
        }

        self.timer_source = Some(source);
    }

    /// Records that request history reaches `end`.
    pub(crate) fn extend_history(&mut self, end: UnixNanos) {
        self.history_end_ns = self.history_end_ns.max(Some(end));
    }

    /// Records the time from which live data continues the request history.
    pub(crate) fn set_live_start(&mut self, start: UnixNanos) {
        self.live_start_ns = Some(start);
    }

    pub(crate) const fn live_start(&self) -> Option<UnixNanos> {
        self.live_start_ns
    }

    /// Records the aggregator whose historical bars feed this one.
    pub(crate) fn set_warmup_source(&mut self, source: BarAggregatorWeak) {
        self.warmup_source = Some(source);
    }

    pub(crate) fn warmup_source(&self) -> Option<Rc<RefCell<Box<dyn BarAggregator>>>> {
        self.warmup_source.as_ref().and_then(Weak::upgrade)
    }

    /// Records the aggregators which this one feeds with historical bars, and the time bar
    /// aggregators which name this one as their warmup source.
    pub(crate) fn set_warmup_dependents(
        &mut self,
        dependents: Vec<BarAggregatorWeak>,
        time_dependents: Vec<BarAggregatorWeak>,
    ) {
        self.warmup_dependents = dependents;
        self.warmup_time_dependents = time_dependents;
    }

    /// Skips the first bar again when partial bars are skipped, for a timer which starts partway
    /// through an interval.
    pub(crate) fn restore_skip_first_bar(&mut self) {
        self.skip_first_non_full_bar = self.skip_gap_bar;
    }

    fn dispatch_timer(aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>, event: &TimeEvent) {
        let source = {
            let aggregator = aggregator.borrow();

            let Some(aggregator) = aggregator.as_any().downcast_ref::<Self>() else {
                return;
            };

            if !aggregator.timer_active.get() || event.ts_event <= aggregator.stored_open_ns {
                return;
            }

            if aggregator.aggregates_ticks {
                None
            } else {
                aggregator.timer_source.as_ref().and_then(Weak::upgrade)
            }
        };

        if let Some(source) = source {
            // A live timer can skip deadlines, so the source can be several intervals behind.
            // Release the target borrow before the source publishes back into it.
            while let Some(close) = Self::overdue_close(&source, event.ts_event) {
                let event = TimeEvent::new(event.name, event.event_id, close, event.ts_init);
                Self::dispatch_timer(&source, &event);
            }
        }

        aggregator.borrow_mut().build_bar(event);
    }

    fn overdue_close(
        aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>,
        until: UnixNanos,
    ) -> Option<UnixNanos> {
        let aggregator = aggregator.borrow();
        let aggregator = aggregator.as_any().downcast_ref::<Self>()?;
        let close = aggregator.next_close()?;

        // A close that dispatch would reject must not be returned, or the caller never finishes
        let is_open = close > aggregator.stored_open_ns
            && aggregator.last_close_ns.is_none_or(|last| close > last);

        (!aggregator.historical_mode && is_open && close <= until).then_some(close)
    }

    /// Stops the time bar aggregator.
    pub fn stop(&mut self) {
        self.timer_active.set(false);
        self.clock.borrow_mut().cancel_timer(&self.timer_name);
    }

    fn build_and_send(&mut self, ts_event: UnixNanos, ts_init: UnixNanos) {
        if self.skip_first_non_full_bar && ts_init <= self.first_close_ns {
            self.discard_interval();
        } else {
            // Clear for the transition from historical to live data; subsequent
            // bars always emit regardless of timestamp.
            self.skip_first_non_full_bar = false;
            self.core.build_and_send(ts_event, ts_init);
        }
    }

    fn discard_interval(&mut self) {
        // Carry the discarded close so a following empty interval can build a flat bar
        let builder = &mut self.core.builder;
        builder.last_close = builder.close.or(builder.last_close);
        builder.reset();
    }

    // Whether the interval closing at `close` is incomplete for want of data between the request
    // history and live data. One which closes by the live start is, when the history stops short of
    // the close. One which live data reaches is, when partial bars are skipped and the history ends
    // before the interval opens
    fn misses_data(&self, close: UnixNanos) -> bool {
        let (Some(history_end), Some(live_start)) = (self.history_end_ns, self.live_start_ns)
        else {
            return false;
        };

        history_end < live_start
            && self.stored_open_ns < live_start
            && if close <= live_start {
                history_end < close
            } else {
                self.skip_gap_bar && history_end < self.stored_open_ns
            }
    }

    fn close_interval(&mut self, close: UnixNanos) {
        if self.misses_data(close) {
            if self.core.builder.count > 0 {
                log::warn!(
                    "Discarding incomplete {} bar closing at {}: history ends before live data starts",
                    self.bar_type(),
                    close.to_rfc3339(),
                );
            }

            if self.historical_mode {
                self.feed_warmup_dependents(close);
            }

            self.discard_interval();
        } else if self.core.builder.initialized
            && (self.build_with_no_updates || self.core.builder.count > 0)
        {
            // Skip the bar before the first update, or when there were no updates and empty
            // bars are disabled, but still open the next interval
            let ts_event = self.bar_timestamp(close);
            self.build_and_send(ts_event, close);
        }

        // Close time becomes the next open time
        self.last_close_ns = Some(close);
        self.stored_open_ns = close;

        if self.uses_calendar_timer() {
            let delay = SignedDuration::from_micros(self.bar_build_delay as i64);

            if let Some(next) = next_calendar_close(
                close,
                &self.bar_type(),
                self.time_bars_origin_offset,
                &self.time_zone,
                self.calendar_origin,
                delay,
            ) {
                self.next_close_ns = next;
            } else {
                self.timer_active.set(false);
            }
        } else {
            self.next_close_ns = close.saturating_add(self.interval_ns);
        }
    }

    // The data of an incomplete interval still counts in dependents, while its bar reaches neither
    // the cache nor the message bus
    fn feed_warmup_dependents(&self, close: UnixNanos) {
        let Some(prices) = self.core.builder.bar_prices() else {
            return;
        };

        // A dependent which has not subscribed goes live no earlier than its source, and needs
        // that time before this data can close one of its intervals
        for dependent in self.warmup_time_dependents.iter().filter_map(Weak::upgrade) {
            if let Some(dependent) = dependent.borrow_mut().as_any_mut().downcast_mut::<Self>() {
                dependent.live_start_ns = dependent.live_start_ns.or(self.live_start_ns);
            }
        }

        let bar = self
            .core
            .builder
            .bar(prices, self.bar_timestamp(close), close);

        for dependent in self.warmup_dependents.iter().filter_map(Weak::upgrade) {
            dependent.borrow_mut().handle_bar(bar);
        }
    }

    fn bar_timestamp(&self, close: UnixNanos) -> UnixNanos {
        if self.timestamp_on_close {
            close
        } else {
            self.stored_open_ns
        }
    }

    pub(crate) fn closes_before_data(
        &self,
        close: UnixNanos,
        callback: &TimeEventCallback,
        is_replayed: &impl Fn(BarType) -> bool,
    ) -> bool {
        let TimeEventCallback::RustLocal(callback) = callback else {
            return false;
        };

        !self.is_left_open
            && self.pending_close() == close
            && self
                .timer_callback
                .as_ref()
                .and_then(Weak::upgrade)
                .is_some_and(|registered| Rc::ptr_eq(&registered, callback))
            && self.has_active_tick_source(is_replayed)
    }

    fn has_active_tick_source(&self, is_replayed: &impl Fn(BarType) -> bool) -> bool {
        self.core.is_running
            && !self.historical_mode
            && self.timer_active.get()
            && !is_replayed(self.bar_type())
            && (self.aggregates_ticks
                || self
                    .timer_source
                    .as_ref()
                    .and_then(Weak::upgrade)
                    .is_some_and(|source| {
                        source
                            .borrow()
                            .as_any()
                            .downcast_ref::<Self>()
                            .is_some_and(|source| source.has_active_tick_source(is_replayed))
                    }))
    }

    pub(crate) fn next_close(&self) -> Option<UnixNanos> {
        self.timer_active.get().then(|| self.pending_close())
    }

    fn pending_close(&self) -> UnixNanos {
        // At the epoch, the initial fixed timer event coincides with the open and is ignored
        if self.next_close_ns == self.stored_open_ns {
            self.next_close_ns.saturating_add(self.interval_ns)
        } else {
            self.next_close_ns
        }
    }

    fn uses_calendar_timer(&self) -> bool {
        matches!(
            self.bar_type().spec().aggregation,
            BarAggregation::Month | BarAggregation::Year
        ) || (self.time_zone != TimeZone::UTC
            && matches!(
                self.bar_type().spec().aggregation,
                BarAggregation::Day | BarAggregation::Week
            ))
    }

    fn advance_live_time(&mut self, ts_init: UnixNanos, include_close: bool) -> bool {
        if !self.timer_active.get() {
            return true;
        }

        if self
            .last_close_ns
            .is_some_and(|close| ts_init < close || (include_close && ts_init == close))
        {
            return false;
        }

        let cutoff = ts_init.saturating_sub(DurationNanos::new(u64::from(include_close)));
        while self.next_close_ns <= cutoff {
            let close = self.pending_close();
            if close <= self.stored_open_ns || close > cutoff {
                break;
            }

            self.close_interval(close);
        }

        true
    }

    fn advance_historical_time(&mut self, ts_init: UnixNanos, include_close: bool) -> bool {
        if !self.historical_mode {
            return true;
        }

        let now = self.clock.borrow().timestamp_ns();
        if self.core.is_stale(ts_init) || ts_init < now {
            return false;
        }

        self.preprocess_historical_events(ts_init, include_close, now);
        true
    }

    fn preprocess_historical_events(
        &mut self,
        ts_init: UnixNanos,
        include_close: bool,
        now: UnixNanos,
    ) {
        if now == UnixNanos::default() {
            // In historical mode, clock is always a VirtualClock (set by data engine)
            {
                let mut clock_borrow = self.clock.borrow_mut();
                let test_clock = clock_borrow
                    .as_any_mut()
                    .downcast_mut::<VirtualClock>()
                    .expect("Expected VirtualClock in historical mode");
                test_clock.set_time(ts_init);
            }
            // In historical mode, weak reference should already be set
            self.start_timer_internal(None);
        }

        if let Some(event) = &self.historical_event_at_ts_init
            && event.ts_event < ts_init
        {
            self.flush_pending_historical_bar();
        }

        let events = {
            let mut clock_borrow = self.clock.borrow_mut();
            let test_clock = clock_borrow
                .as_any_mut()
                .downcast_mut::<VirtualClock>()
                .expect("Expected VirtualClock in historical mode");
            test_clock.advance_time(ts_init, false)
        };

        for event in events {
            if include_close && event.ts_event == ts_init {
                self.historical_event_at_ts_init = Some(event);
            } else {
                self.close_interval(event.ts_event);
            }
        }

        let mut clock_borrow = self.clock.borrow_mut();
        let test_clock = clock_borrow
            .as_any_mut()
            .downcast_mut::<VirtualClock>()
            .expect("Expected VirtualClock in historical mode");
        test_clock.set_time(ts_init);
    }

    /// Flushes the deferred historical close, if any, and returns whether there was one.
    ///
    /// Call once no more updates can arrive at its timestamp.
    pub(crate) fn flush_pending_historical_bar(&mut self) -> bool {
        let Some(event) = self.historical_event_at_ts_init.take() else {
            return false;
        };

        self.close_interval(event.ts_event);
        true
    }

    /// Closes the interval warmup left open, if it holds data and its close is before `now`.
    pub(crate) fn close_warmup_interval(&mut self, now: UnixNanos) {
        // The sources closed ahead of this aggregator, so a deferred close is complete
        self.flush_pending_historical_bar();
        let close = self.pending_close();

        if self.historical_mode && self.core.builder.count > 0 && close < now {
            self.close_interval(close);
        }
    }

    /// Sets historical events (called by data engine after advancing clock)
    pub fn set_historical_events_internal(&mut self, events: Vec<TimeEvent>) {
        self.historical_events = events;
    }
}

impl BarAggregator for TimeBarAggregator {
    fn bar_type(&self) -> BarType {
        self.core.builder.bar_type
    }

    fn bar_forming(&self) -> Option<Bar> {
        let builder = &self.core.builder;
        let prices = builder.bar_prices()?;
        let close = self.next_close()?;
        let ts_event = self.bar_timestamp(close);
        Some(builder.bar(prices, ts_event, close))
    }

    fn is_running(&self) -> bool {
        self.core.is_running
    }

    fn set_is_running(&mut self, value: bool) {
        self.core.set_is_running(value);
    }

    fn updates_applied(&self) -> u64 {
        self.core.builder.updates_applied
    }

    /// Stop time-based aggregator by canceling its timer.
    fn stop(&mut self) {
        Self::stop(self);
    }

    fn handle_quote(&mut self, quote: QuoteTick) {
        if let Some((price, size)) = bar_quote_values(self.bar_type(), &quote) {
            self.update(price, size, quote.ts_init);
        } else {
            self.advance_historical_time(quote.ts_init, self.is_left_open);
        }
    }

    fn update(&mut self, price: Price, size: Quantity, ts_init: UnixNanos) {
        let accepted = if self.historical_mode {
            !(self.is_left_open && self.last_close_ns == Some(ts_init))
                && self.advance_historical_time(ts_init, self.is_left_open)
        } else {
            self.advance_live_time(ts_init, self.is_left_open)
        };

        if accepted {
            self.core.builder.update(price, size, ts_init);
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        // Completed source bars belong to the interval ending at their init timestamp
        let accepted = if self.historical_mode {
            self.advance_historical_time(ts_init, true)
        } else if self.timer_source.is_some() {
            self.advance_live_time(ts_init, true)
        } else {
            // An external source bar can arrive after a skipped calendar deadline, and one stamped
            // at or before the last close still counts towards the current interval
            if self.uses_calendar_timer() {
                self.advance_live_time(ts_init, true);
            }
            true
        };

        if !accepted || !self.core.builder.accepts_bar_precision(&bar, volume) {
            return;
        }

        self.core.builder.update_bar(bar, volume, ts_init);

        // A completed source interval needs no later update to confirm its close, while other
        // source bar types can complete several bars at one timestamp
        if self.historical_mode && bar.bar_type.spec().is_time_aggregated() {
            self.flush_pending_historical_bar();
        }
    }

    fn skip_update(&mut self, ts_init: UnixNanos, completed_bar: bool) {
        if !self.historical_mode
            || !self.advance_historical_time(ts_init, completed_bar || self.is_left_open)
        {
            return;
        }

        // The live builder keeps this cutoff after switching away from the historical clock
        self.core.builder.ts_last = ts_init;

        if completed_bar {
            self.flush_pending_historical_bar();
        }
    }

    fn set_historical_mode(&mut self, historical_mode: bool, handler: Box<dyn FnMut(Bar)>) {
        self.historical_mode = historical_mode;
        self.core.handler = handler;
    }

    fn set_historical_events(&mut self, events: Vec<TimeEvent>) {
        self.set_historical_events_internal(events);
    }

    fn set_clock(&mut self, clock: Rc<RefCell<dyn Clock>>) {
        self.set_clock_internal(clock);
    }

    fn build_bar(&mut self, event: &TimeEvent) {
        // A live schedule can skip deadlines while the timer worker is stalled
        if self.uses_calendar_timer() && !self.advance_live_time(event.ts_event, true) {
            return;
        }

        self.close_interval(event.ts_event);
    }

    fn set_aggregator_weak(&mut self, weak: BarAggregatorWeak) {
        self.aggregator_weak = Some(weak);
    }

    fn start_timer(&mut self, aggregator_rc: Option<Rc<RefCell<Box<dyn BarAggregator>>>>) {
        self.start_timer_internal(aggregator_rc);
    }

    fn set_adjustment(&mut self, adjustment: Decimal, mode: ContinuousFutureAdjustmentType) {
        self.core.set_adjustment(adjustment, mode);
    }

    fn set_build_with_no_updates(&mut self, value: bool) {
        self.build_with_no_updates = value;
    }

    fn is_historical(&self) -> bool {
        self.historical_mode
    }
}

#[derive(Debug)]
struct TimeBarCloseSchedule {
    bar_type: BarType,
    origin_offset: Option<SignedDuration>,
    time_zone: TimeZone,
    calendar_origin: Option<Date>,
    delay: SignedDuration,
    start_time_ns: UnixNanos,
}

impl TimerSchedule for TimeBarCloseSchedule {
    fn start_time_ns(&self) -> UnixNanos {
        self.start_time_ns
    }

    fn next_after(&self, time_ns: UnixNanos, _index: &mut u64) -> Option<UnixNanos> {
        next_calendar_close(
            time_ns,
            &self.bar_type,
            self.origin_offset,
            &self.time_zone,
            self.calendar_origin,
            self.delay,
        )
    }
}

fn next_calendar_close(
    time_ns: UnixNanos,
    bar_type: &BarType,
    origin_offset: Option<SignedDuration>,
    time_zone: &TimeZone,
    calendar_origin: Option<Date>,
    delay: SignedDuration,
) -> Option<UnixNanos> {
    let boundary = time_ns.to_datetime_utc().checked_sub(delay).ok()?;
    let (_, _, close) = get_time_bar_bounds(
        boundary,
        bar_type,
        origin_offset,
        time_zone,
        calendar_origin,
    );
    try_datetime_to_unix_nanos(close.checked_add(delay).ok()?).ok()
}

fn bar_quote_values(bar_type: BarType, quote: &QuoteTick) -> Option<(Price, Quantity)> {
    let price_type = bar_type.spec().price_type;
    if price_type == PriceType::Mid {
        let precision = quote
            .bid_price
            .precision
            .max(quote.ask_price.precision)
            .max(quote.bid_size.precision)
            .max(quote.ask_size.precision);

        if let Err(e) = check_float_precision(precision) {
            log::warn!("Cannot aggregate quote midpoint for {bar_type}: {e}");
            return None;
        }
    }

    if let (Ok(price), Ok(size)) = (
        quote.extract_price(price_type),
        quote.extract_size(price_type),
    ) {
        Some((price, size))
    } else {
        log::error!("Cannot aggregate quote for {bar_type}: {price_type} unsupported for quotes");
        None
    }
}

fn is_below_min_size_decimal(size: Decimal, precision: u8) -> bool {
    quantity_from_decimal(size, precision).is_zero()
}

fn min_size_decimal(precision: u8) -> Decimal {
    Decimal::new(1, u32::from(precision))
}

fn quantity_from_decimal(size: Decimal, precision: u8) -> Quantity {
    Quantity::from_decimal_dp(size, precision).expect(FAILED)
}

fn step_as_quantity(step: usize, precision: u8) -> Quantity {
    let raw = (FIXED_SCALAR as QuantityRaw)
        .checked_mul(step as QuantityRaw)
        .expect("`step` overflows raw quantity units for volume aggregation");
    Quantity::from_raw(raw, precision)
}

/// Provider for vega per leg (option spreads). Returns `None` when greeks are unavailable.
pub trait VegaProvider {
    /// Returns vega for the given leg instrument, or `None` if not available.
    fn vega_for_leg(&self, instrument_id: InstrumentId) -> Option<f64>;
}

/// Rounder for spread bid and ask prices.
///
/// Without a rounder, the aggregator rounds outward at the spread price precision.
pub trait SpreadPriceRounder {
    /// Rounds the bid down and the ask up to valid prices, including negative prices.
    ///
    /// The input integers use the common fixed-point scale of `10^FIXED_PRECISION`, where
    /// [`FIXED_PRECISION`] depends on the precision feature. Inputs may exceed the model
    /// price range or the range of `PriceRaw`.
    /// Both returned prices must have the requested precision.
    ///
    /// # Errors
    ///
    /// Returns an error if either price cannot be rounded to a valid price.
    /// An error suppresses the entire spread quote. The error text is the log deduplication
    /// key, so it should describe the reason without embedding per-quote values.
    fn round_prices(
        &self,
        raw_bid: i128,
        raw_ask: i128,
        precision: u8,
    ) -> anyhow::Result<(Price, Price)>;
}

/// Vega provider that returns leg vegas from a map (e.g. populated from greeks cache).
#[derive(Debug, Default)]
pub struct MapVegaProvider {
    vegas: AHashMap<InstrumentId, f64>,
}

impl MapVegaProvider {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&mut self, instrument_id: InstrumentId, vega: f64) {
        self.vegas.insert(instrument_id, vega);
    }

    pub fn get(&self, instrument_id: &InstrumentId) -> Option<f64> {
        self.vegas.get(instrument_id).copied()
    }
}

impl VegaProvider for MapVegaProvider {
    fn vega_for_leg(&self, instrument_id: InstrumentId) -> Option<f64> {
        self.vegas.get(&instrument_id).copied()
    }
}

/// Leg vegas from cached Greeks when the cache holds them for every leg, otherwise calculated for
/// every leg, so one quote never mixes their units.
pub(crate) struct GreeksVegaProvider {
    pub(crate) calculator: GreeksCalculator,
    pub(crate) cache: Rc<RefCell<Cache>>,
    pub(crate) leg_ids: Vec<InstrumentId>,
}

impl VegaProvider for GreeksVegaProvider {
    fn vega_for_leg(&self, instrument_id: InstrumentId) -> Option<f64> {
        let use_cached = {
            let cache = self.cache.borrow();
            self.leg_ids.iter().all(|id| cache.greeks(id).is_some())
        };

        InstrumentGreeksParams::builder()
            .instrument_id(instrument_id)
            .use_cached_greeks(use_cached)
            .percent_greeks(true)
            .vega_time_weight_base(30)
            .build()
            .calculate(&self.calculator)
            .ok()
            .map(|greeks| greeks.vega)
    }
}

/// Rounder that uses a fixed tick size, including for negative prices.
///
/// Rejects a requested output precision different from its construction precision.
#[derive(Debug)]
pub struct FixedTickSchemeRounder {
    scheme: FixedTickScheme,
}

impl FixedTickSchemeRounder {
    /// Creates a rounder for the tick size and spread price precision.
    ///
    /// # Errors
    ///
    /// Returns an error if the tick is invalid or cannot be represented at the output precision.
    pub fn new(tick: Price, precision: u8) -> anyhow::Result<Self> {
        Ok(Self {
            scheme: FixedTickScheme::new_with_precision(tick, precision)?,
        })
    }
}

impl SpreadPriceRounder for FixedTickSchemeRounder {
    fn round_prices(
        &self,
        raw_bid: i128,
        raw_ask: i128,
        precision: u8,
    ) -> anyhow::Result<(Price, Price)> {
        anyhow::ensure!(
            self.scheme.precision() == precision,
            "fixed tick rounder precision differs from spread price precision"
        );
        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let step = i128::from(self.scheme.tick().raw());
        Ok((
            round_raw_spread_price(raw_bid, step, precision, OrderSide::Buy)?,
            round_raw_spread_price(raw_ask, step, precision, OrderSide::Sell)?,
        ))
    }
}

/// Rounds spread prices on the ticks of a scheme that the spread price precision can represent.
/// A scheme without negative ticks is mirrored around zero.
pub(crate) enum TickSchemePriceRounder {
    Fixed(i128),
    Tiered {
        ticks: Vec<PriceRaw>,
        mirrored: bool,
    },
    SignificantFigures,
}

impl TickSchemePriceRounder {
    pub(crate) fn new(scheme: &TickScheme, precision: u8) -> anyhow::Result<Self> {
        let unit = spread_price_step(precision).context("unsupported spread price precision")?;
        Ok(match scheme {
            TickScheme::Fixed(fixed) => Self::fixed(fixed.tick(), unit),
            TickScheme::Crypto => {
                let tick = scheme
                    .next_price_from_decimal(OrderSide::Sell, Decimal::ZERO, 1, FIXED_PRECISION)
                    .context("missing crypto tick")?;
                Self::fixed(tick, unit)
            }
            TickScheme::Tiered(tiered) => Self::tiered(tiered, unit),
            TickScheme::Betfair => Self::tiered(&TieredTickScheme::betfair(), unit),
            TickScheme::SignificantFigures => Self::SignificantFigures,
        })
    }

    fn fixed(tick: Price, unit: i128) -> Self {
        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let tick = i128::from(tick.raw());

        // Eligible ticks are multiples of the least common multiple. Only zero fits if it overflows.
        Self::Fixed((tick / tick.gcd(&unit)).saturating_mul(unit))
    }

    fn tiered(scheme: &TieredTickScheme, unit: i128) -> Self {
        let mirrored = !scheme.min_price().is_negative();

        let ticks = scheme
            .ticks()
            .into_iter()
            .map(|price| price.raw())
            .filter(|&raw| {
                #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
                let aligned = i128::from(raw) % unit == 0;
                aligned && (PRICE_RAW_MIN..=PRICE_RAW_MAX).contains(&raw)
            })
            .collect();

        Self::Tiered { ticks, mirrored }
    }

    fn scheme_price(
        &self,
        raw: i128,
        precision: u8,
        side: OrderSide,
    ) -> anyhow::Result<Option<Price>> {
        match self {
            Self::Fixed(step) => Ok(Some(round_raw_spread_price(raw, *step, precision, side)?)),
            Self::Tiered { ticks, .. } => {
                #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
                let tick = match side {
                    OrderSide::Buy => {
                        ticks[..ticks.partition_point(|&tick| i128::from(tick) <= raw)].last()
                    }
                    OrderSide::Sell => {
                        ticks.get(ticks.partition_point(|&tick| i128::from(tick) < raw))
                    }
                };

                Ok(tick.map(|&tick| Price::from_raw(tick, precision)))
            }
            Self::SignificantFigures => {
                #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
                let max = i128::from(PRICE_RAW_MAX);
                anyhow::ensure!(raw <= max, "spread price exceeds price range");

                // Beyond Decimal's mantissa this scheme only admits integer prices
                let limit = match Decimal::try_from_i128_with_scale(raw, u32::from(FIXED_PRECISION))
                {
                    Ok(limit) => limit,
                    Err(_) => {
                        round_raw_spread_price(raw, 10, FIXED_PRECISION - 1, side)?.as_decimal()
                    }
                };

                Ok(TickScheme::SignificantFigures
                    .next_price_from_decimal(side, limit, 0, precision))
            }
        }
    }

    fn round_price(&self, raw: i128, precision: u8, side: OrderSide) -> anyhow::Result<Price> {
        const NO_TICK: &str = "spread price has no eligible tick on registered scheme";

        if matches!(
            self,
            Self::Fixed(_)
                | Self::Tiered {
                    mirrored: false,
                    ..
                }
        ) {
            return self.scheme_price(raw, precision, side)?.context(NO_TICK);
        }

        let negative = raw < 0;
        let magnitude = raw
            .checked_abs()
            .context("spread price rounding overflow")?;
        let signed = |price: Price| if negative { -price } else { price };

        // Rounding away from zero stays on the same side of it
        if (side == OrderSide::Sell) != negative {
            return self
                .scheme_price(magnitude, precision, OrderSide::Sell)?
                .map(signed)
                .context(NO_TICK);
        }

        if let Some(price) = self.scheme_price(magnitude, precision, OrderSide::Buy)? {
            return Ok(signed(price));
        }

        // No tick lies between zero and the price, so the next one is across zero
        self.scheme_price(0, precision, OrderSide::Sell)?
            .map(|price| -signed(price))
            .context(NO_TICK)
    }
}

impl SpreadPriceRounder for TickSchemePriceRounder {
    fn round_prices(
        &self,
        raw_bid: i128,
        raw_ask: i128,
        precision: u8,
    ) -> anyhow::Result<(Price, Price)> {
        Ok((
            self.round_price(raw_bid, precision, OrderSide::Buy)?,
            self.round_price(raw_ask, precision, OrderSide::Sell)?,
        ))
    }
}

/// Rounds spread prices on an instrument's grid and rejects those outside its price limits.
pub(crate) struct InstrumentPriceRounder {
    pub(crate) grid: Box<dyn SpreadPriceRounder>,
    pub(crate) min_price: Option<Price>,
    pub(crate) max_price: Option<Price>,
}

impl SpreadPriceRounder for InstrumentPriceRounder {
    fn round_prices(
        &self,
        raw_bid: i128,
        raw_ask: i128,
        precision: u8,
    ) -> anyhow::Result<(Price, Price)> {
        let (bid, ask) = self.grid.round_prices(raw_bid, raw_ask, precision)?;
        anyhow::ensure!(
            [bid, ask].into_iter().all(|price| {
                self.min_price.is_none_or(|min| price >= min)
                    && self.max_price.is_none_or(|max| price <= max)
            }),
            "spread price is outside the instrument price limits"
        );
        Ok((bid, ask))
    }
}

fn round_raw_spread_price(
    raw: i128,
    step: i128,
    precision: u8,
    side: OrderSide,
) -> anyhow::Result<Price> {
    // Native 64-bit division avoids wide-integer division when both operands fit.
    let remainder = if let (Ok(raw), Ok(step)) = (i64::try_from(raw), i64::try_from(step)) {
        i128::from(raw.rem_euclid(step))
    } else {
        raw.rem_euclid(step)
    };
    let rounded = match side {
        OrderSide::Buy => raw.checked_sub(remainder),
        OrderSide::Sell if remainder != 0 => raw.checked_add(step - remainder),
        OrderSide::Sell => Some(raw),
    }
    .context("spread price rounding overflow")?;
    #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
    let (min, max) = (i128::from(PRICE_RAW_MIN), i128::from(PRICE_RAW_MAX));
    anyhow::ensure!(
        (min..=max).contains(&rounded),
        "spread price exceeds price range"
    );
    #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
    let raw = PriceRaw::try_from(rounded).context("spread price exceeds price range")?;
    Ok(Price::from_raw_checked(raw, precision)?)
}

fn spread_price_step(precision: u8) -> Option<i128> {
    FIXED_PRECISION
        .checked_sub(precision)
        .map(|digits| 10_i128.pow(u32::from(digits)))
}

fn spread_size_step(precision: u8) -> Option<QuantityRaw> {
    FIXED_PRECISION
        .checked_sub(precision)
        .map(|digits| QuantityRaw::pow(10, u32::from(digits)))
}

/// Spread quote aggregator: builds synthetic quotes from leg quotes.
///
/// Quote-driven mode (`update_interval_seconds == None`): emits when all legs have quotes.
/// Timer-driven mode: emits on timer fire when `_has_update` is true.
/// Historical mode: defers timer event at `ts_init` until after the update.
pub struct SpreadQuoteAggregator {
    spread_instrument_id: InstrumentId,
    legs: Vec<SpreadLeg>,
    is_futures_spread: bool,
    last_quotes: AHashMap<InstrumentId, QuoteTick>,
    max_quote_age_ns: Option<u64>,
    has_update: bool,
    handler: Box<dyn FnMut(QuoteTick)>,
    quote_build_error: Option<String>,
    is_running: bool,
    clock: Rc<RefCell<dyn Clock>>,
    update_interval_seconds: Option<u64>,
    quote_build_delay: u64,
    timer_name: String,
    aggregator_weak: Option<Weak<RefCell<Self>>>,
    historical_mode: bool,
    historical_event_at_ts_init: Option<TimeEvent>,
    vega_provider: Option<Box<dyn VegaProvider>>,
    disable_vega_pricing: bool,
    vega_pricing_timeout_seconds: u64,
    vega_pricing_timeout_deadline: UnixNanos,
    price_precision: u8,
    size_precision: u8,
    price_step: Option<i128>,
    size_step: Option<QuantityRaw>,
    price_rounder: Option<Box<dyn SpreadPriceRounder>>,
}

impl Debug for SpreadQuoteAggregator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SpreadQuoteAggregator))
            .field("spread_instrument_id", &self.spread_instrument_id)
            .field("n_legs", &self.legs.len())
            .field("is_futures_spread", &self.is_futures_spread)
            .field("update_interval_seconds", &self.update_interval_seconds)
            .finish()
    }
}

impl SpreadQuoteAggregator {
    /// Creates a new [`SpreadQuoteAggregator`].
    ///
    /// # Panics
    ///
    /// Panics if `legs` has fewer than 2 entries or any ratio is zero.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        spread_instrument_id: InstrumentId,
        legs: &[(InstrumentId, i64)],
        is_futures_spread: bool,
        price_precision: u8,
        size_precision: u8,
        handler: Box<dyn FnMut(QuoteTick)>,
        clock: Rc<RefCell<dyn Clock>>,
        historical_mode: bool,
        update_interval_seconds: Option<u64>,
        quote_build_delay: u64,
        disable_vega_pricing: bool,
        vega_pricing_timeout_seconds: u64,
        vega_provider: Option<Box<dyn VegaProvider>>,
        price_rounder: Option<Box<dyn SpreadPriceRounder>>,
    ) -> Self {
        assert!(legs.len() >= 2, "Spread must have more than one leg");

        let legs = legs
            .iter()
            .map(|&(instrument_id, ratio)| {
                assert!(ratio != 0, "Ratio cannot be zero");

                SpreadLeg {
                    instrument_id,
                    ratio,
                    bid_ask_spread_raw: 0,
                    vega: Decimal::ZERO,
                }
            })
            .collect();

        let timer_name = format!("SPREAD_QUOTE_{spread_instrument_id}");

        Self {
            spread_instrument_id,
            legs,
            is_futures_spread,
            last_quotes: AHashMap::new(),
            max_quote_age_ns: None,
            has_update: false,
            handler,
            quote_build_error: None,
            is_running: false,
            clock,
            update_interval_seconds,
            quote_build_delay,
            timer_name,
            aggregator_weak: None,
            historical_mode,
            historical_event_at_ts_init: None,
            vega_provider,
            disable_vega_pricing,
            vega_pricing_timeout_seconds,
            vega_pricing_timeout_deadline: UnixNanos::default(),
            price_precision,
            size_precision,
            price_step: spread_price_step(price_precision),
            size_step: spread_size_step(size_precision),
            price_rounder,
        }
    }

    // Replaces the grid of an updated spread instrument, keeping the leg quotes
    pub(crate) fn set_instrument_grid(
        &mut self,
        price_precision: u8,
        size_precision: u8,
        price_rounder: Option<Box<dyn SpreadPriceRounder>>,
    ) {
        self.price_precision = price_precision;
        self.size_precision = size_precision;
        self.size_step = spread_size_step(size_precision);

        // An invalid instrument grid must not fall back to precision-only rounding
        self.price_step = None;
        self.price_rounder = price_rounder;
    }

    /// Sets the inclusive maximum leg quote age in nanoseconds at build time.
    ///
    /// With `None`, every age is eligible. Quotes initialized after the build timestamp
    /// have age zero.
    pub fn set_max_quote_age_ns(&mut self, max_quote_age_ns: Option<u64>) {
        self.max_quote_age_ns = max_quote_age_ns;
    }

    /// Sets the weak reference to this aggregator (used when starting the timer so the callback can call back).
    /// Prefer [`Self::prepare_for_timer_mode`] so the owner passes the owning `Rc` in one step.
    pub fn set_aggregator_weak(&mut self, weak: Weak<RefCell<Self>>) {
        self.aggregator_weak = Some(weak);
    }

    /// One-step setup for timer-driven mode (live or historical). Call this with the `Rc` that owns
    /// this aggregator before feeding any quotes when `update_interval_seconds` is set. The timer
    /// callback will use the stored weak reference to call back into this aggregator; without this,
    /// [`Self::start_timer`] will panic in historical mode or when called with `None`.
    pub fn prepare_for_timer_mode(&mut self, self_rc: &Rc<RefCell<Self>>) {
        self.aggregator_weak = Some(Rc::downgrade(self_rc));
    }

    /// Sets historical mode and handler (and optionally greeks provider when switching).
    ///
    /// A mode change or a new vega provider ends any active vega pricing timeout.
    /// A switch from live to historical mode also discards the leg quotes, the pending update,
    /// and any deferred historical timer event, so the first replayed spread quote waits for
    /// every leg.
    pub fn set_historical_mode(
        &mut self,
        historical_mode: bool,
        handler: Box<dyn FnMut(QuoteTick)>,
        vega_provider: Option<Box<dyn VegaProvider>>,
    ) {
        if historical_mode != self.historical_mode || vega_provider.is_some() {
            self.vega_pricing_timeout_deadline = UnixNanos::default();
        }

        if historical_mode && !self.historical_mode {
            self.last_quotes.clear();
            self.has_update = false;
            self.historical_event_at_ts_init = None;
        }

        self.historical_mode = historical_mode;
        self.handler = handler;

        if let Some(vp) = vega_provider {
            self.vega_provider = Some(vp);
        }
    }

    pub fn set_running(&mut self, is_running: bool) {
        self.is_running = is_running;
    }

    pub fn set_clock(&mut self, clock: Rc<RefCell<dyn Clock>>) {
        self.clock = clock;
    }

    /// Starts the timer when `update_interval_seconds` is set (timer-driven mode).
    /// In live mode pass `Some(rc)` so the weak is set and the timer can call back.
    /// In historical mode the owner must have called [`Self::prepare_for_timer_mode`] with the
    /// owning `Rc` before any quote is processed, then call with `None` here.
    ///
    /// # Panics
    ///
    /// Panics if called with `None` in timer mode without a prior [`Self::prepare_for_timer_mode`] call.
    pub fn start_timer(&mut self, aggregator_rc: Option<Rc<RefCell<Self>>>) {
        if let Some(rc) = aggregator_rc {
            self.aggregator_weak = Some(Rc::downgrade(&rc));
        }

        let Some(interval_secs) = self.update_interval_seconds else {
            return;
        };
        let aggregator_weak = self.aggregator_weak.clone().expect(
            "SpreadQuoteAggregator: timer mode requires prepare_for_timer_mode(rc) to be \
                 called first with the Rc that wraps this aggregator (before feeding quotes in \
                 historical mode or before start_timer(None)).",
        );

        let callback = TimeEventCallback::RustLocal(Rc::new(move |event: TimeEvent| {
            if let Some(agg) = aggregator_weak.upgrade() {
                agg.borrow_mut().on_timer_fire(event.ts_event);
            }
        }));

        let now_ns = self.clock.borrow().timestamp_ns();
        let interval_ns = DurationNanos::from_secs(interval_secs);
        let start_time =
            now_ns.floor(interval_ns) + DurationNanos::from_micros(self.quote_build_delay);
        let fire_immediately = now_ns == start_time;
        self.clock
            .borrow_mut()
            .set_timer_ns(
                &self.timer_name,
                interval_ns,
                Some(start_time),
                None,
                Some(callback),
                Some(true),
                Some(fire_immediately),
            )
            .expect("Failed to set spread quote timer");
    }

    /// Called when the timer fires (live mode). Builds and sends a spread quote using the timer event timestamp.
    pub fn on_timer_fire(&mut self, ts_event: UnixNanos) {
        self.build_and_send_quote(ts_event);
    }

    /// Stops the timer when in timer-driven mode.
    pub fn stop_timer(&mut self) {
        if self.update_interval_seconds.is_some()
            && self
                .clock
                .borrow()
                .timer_names()
                .contains(&self.timer_name.as_str())
        {
            self.clock.borrow_mut().cancel_timer(&self.timer_name);
        }
    }

    /// Handles an incoming leg quote.
    pub fn handle_quote_tick(&mut self, tick: QuoteTick) {
        let ts_init = tick.ts_init;

        if self.update_interval_seconds.is_some() && self.historical_mode {
            self.process_historical_events(ts_init);
        }
        self.last_quotes.insert(tick.instrument_id, tick);
        self.has_update = true;

        if self.update_interval_seconds.is_none() {
            self.build_and_send_quote(ts_init);
        }
    }

    /// Flushes the deferred historical timer event, if any.
    ///
    /// This is intended for historical request finalization, where we know no more historical
    /// quotes will arrive for the requested range and should not require a later live tick just
    /// to release the final same-timestamp spread quote.
    pub fn flush_pending_historical_quote(&mut self) {
        if self.update_interval_seconds.is_none() || !self.historical_mode {
            return;
        }

        let Some(event) = self.historical_event_at_ts_init.take() else {
            return;
        };

        self.build_and_send_quote(event.ts_event);
    }

    /// Advances the historical clock and collects timer events. Events at `ts_init` are
    /// deferred until the next call when time advances. The deferred event is only flushed
    /// when all legs have quotes and time has moved past the deferred timestamp. This
    /// prevents building a spread quote with stale leg data when multiple legs update at
    /// the same timestamp.
    fn process_historical_events(&mut self, ts_init: UnixNanos) {
        if self.clock.borrow().timestamp_ns() == UnixNanos::default() {
            let mut clock_borrow = self.clock.borrow_mut();
            let test_clock = clock_borrow
                .as_any_mut()
                .downcast_mut::<VirtualClock>()
                .expect("Expected VirtualClock in historical mode");
            test_clock.set_time(ts_init);
            drop(clock_borrow);
            self.start_timer(None);
        }

        if self.last_quotes.len() == self.legs.len()
            && let Some(ref event) = self.historical_event_at_ts_init
            && event.ts_event < ts_init
        {
            // Guarded by `let Some(ref event)` above
            let event = self.historical_event_at_ts_init.take().unwrap();
            self.build_and_send_quote(event.ts_event);
        }

        let events = {
            let mut clock_borrow = self.clock.borrow_mut();
            let test_clock = clock_borrow
                .as_any_mut()
                .downcast_mut::<VirtualClock>()
                .expect("Expected VirtualClock in historical mode");
            test_clock.advance_time(ts_init, true)
        };

        for event in events {
            if event.ts_event == ts_init {
                self.historical_event_at_ts_init = Some(event);
            } else {
                self.build_and_send_quote(event.ts_event);
            }
        }
    }

    /// Builds and sends one spread quote.
    fn build_and_send_quote(&mut self, ts_event: UnixNanos) {
        if self.last_quotes.len() != self.legs.len() || !self.has_update {
            return;
        }

        if let Some(max_age) = self.max_quote_age_ns
            && self
                .legs
                .iter()
                .filter_map(|leg| self.last_quotes.get(&leg.instrument_id))
                .any(|quote| ts_event.as_u64().saturating_sub(quote.ts_init.as_u64()) > max_age)
        {
            return;
        }

        self.has_update = false;

        match self.build_quote(ts_event) {
            Ok(quote) => {
                if self.quote_build_error.take().is_some() {
                    log::info!(
                        "Recovered spread quote construction for {}",
                        self.spread_instrument_id
                    );
                }
                (self.handler)(quote);
            }
            Err(e) => {
                let reason = format!("{e:#}");
                if self.quote_build_error.as_ref() != Some(&reason) {
                    log::warn!(
                        "Cannot build spread quote for {}: {reason}",
                        self.spread_instrument_id
                    );
                    self.quote_build_error = Some(reason);
                }
            }
        }
    }

    fn build_quote(&mut self, ts_event: UnixNanos) -> anyhow::Result<QuoteTick> {
        check_float_precision(self.price_precision.max(self.size_precision))?;
        let use_vega_pricing = !(self.is_futures_spread
            || self.disable_vega_pricing
            || ts_event < self.vega_pricing_timeout_deadline);

        let sizes = self.update_leg_prices_and_sizes()?;

        if use_vega_pricing {
            for leg in &mut self.legs {
                leg.vega = self
                    .vega_provider
                    .as_ref()
                    .and_then(|vp| vp.vega_for_leg(leg.instrument_id))
                    .and_then(|vega| Decimal::try_from(vega).ok())
                    .unwrap_or_default();
            }
        }

        let prices = if use_vega_pricing {
            self.create_option_spread_prices(ts_event)
        } else {
            self.create_net_spread_prices()
        };

        let (bid, ask) = prices?;
        self.create_quote_tick(bid, ask, sizes, ts_event)
    }

    fn update_leg_prices_and_sizes(&mut self) -> anyhow::Result<(QuantityRaw, QuantityRaw)> {
        let mut bid_size = QuantityRaw::MAX;
        let mut ask_size = QuantityRaw::MAX;

        for leg in &mut self.legs {
            let leg_id = leg.instrument_id;
            let ratio = leg.ratio;
            let tick = self
                .last_quotes
                .get(&leg_id)
                .with_context(|| format!("missing quote for leg {leg_id}"))?;

            let precision = tick
                .ask_price
                .precision
                .max(tick.bid_price.precision)
                .max(tick.ask_size.precision)
                .max(tick.bid_size.precision);

            check_float_precision(precision)
                .with_context(|| format!("invalid precision for leg {leg_id}"))?;

            let (leg_bid_size, leg_ask_size) = if ratio > 0 {
                (tick.bid_size, tick.ask_size)
            } else {
                (tick.ask_size, tick.bid_size)
            };
            anyhow::ensure!(
                !leg_bid_size.is_undefined() && !leg_ask_size.is_undefined(),
                "undefined size for leg {leg_id}"
            );
            #[allow(clippy::useless_conversion, reason = "QuantityRaw can be u64 or u128")]
            let ratio = QuantityRaw::from(ratio.unsigned_abs());
            // Skip division for unit ratios, which leave the raw sizes unchanged.
            let (leg_bid_size, leg_ask_size) = if ratio == 1 {
                (leg_bid_size.raw(), leg_ask_size.raw())
            } else {
                (leg_bid_size.raw() / ratio, leg_ask_size.raw() / ratio)
            };
            bid_size = bid_size.min(leg_bid_size);
            ask_size = ask_size.min(leg_ask_size);

            if !self.is_futures_spread {
                // The raw difference keeps a width that the two prices as doubles can lose
                #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
                let width = i128::from(tick.ask_price.raw())
                    .saturating_sub(i128::from(tick.bid_price.raw()));
                leg.bid_ask_spread_raw = width.unsigned_abs();
            }
        }

        Ok((bid_size, ask_size))
    }

    fn create_option_spread_prices(
        &mut self,
        ts_event: UnixNanos,
    ) -> anyhow::Result<(Price, Price)> {
        let mut scale = 0;

        for leg in &self.legs {
            if leg.vega.is_zero() {
                return self.fallback_vega_pricing(ts_event);
            }

            scale = scale.max(leg.vega.scale());
        }

        // A common power of ten cancels between net vega and each leg's vega.
        // Keep the sum of width / |vega| as a fraction until all legs contribute.
        let mut net_vega = BigInt::ZERO;
        let mut numerator = BigUint::ZERO;
        let mut denominator = BigUint::ONE;
        let mut count = 0_usize;

        for leg in &self.legs {
            let vega = BigInt::from(leg.vega.mantissa()) * 10_i128.pow(scale - leg.vega.scale());
            net_vega += &vega * leg.ratio;

            if leg.bid_ask_spread_raw != 0 {
                numerator = numerator * vega.magnitude() + &denominator * leg.bid_ask_spread_raw;
                denominator *= vega.magnitude();
                count += 1;
            }
        }

        if count == 0 {
            return self.fallback_vega_pricing(ts_event);
        }

        numerator *= net_vega.magnitude();
        denominator *= count;

        // Twice the midpoint is integral, so rounding the full width up here is
        // equivalent to rounding each exact endpoint outward to a raw unit.
        let width = numerator
            .div_ceil(&denominator)
            .to_i128()
            .context("vega width exceeds raw range")?;
        self.round_vega_prices(self.spread_mid_sum_raw()?, width)
    }

    // Keep twice the midpoint so a half raw unit survives until the width is applied
    fn spread_mid_sum_raw(&self) -> anyhow::Result<i128> {
        let mut sum = NetPriceSum::default();

        for leg in &self.legs {
            let quote = &self.last_quotes[&leg.instrument_id];
            sum.add(quote.bid_price.raw(), leg.ratio)
                .and_then(|()| sum.add(quote.ask_price.raw(), leg.ratio))
                .context("net mid exceeds accumulator range")?;
        }

        sum.raw().context("net mid exceeds raw range")
    }

    fn round_vega_prices(&self, mid_sum: i128, width: i128) -> anyhow::Result<(Price, Price)> {
        let raw_bid = mid_sum.saturating_sub(width).div_euclid(2);
        let raw_ask = mid_sum
            .saturating_add(width)
            .saturating_add(1)
            .div_euclid(2);
        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let (min_raw, max_raw) = (i128::from(PRICE_RAW_MIN), i128::from(PRICE_RAW_MAX));
        anyhow::ensure!(raw_bid >= min_raw, "vega bid exceeds price range");
        anyhow::ensure!(raw_ask <= max_raw, "vega ask exceeds price range");
        let (bid, ask) = self.round_prices(raw_bid, raw_ask)?;
        if bid.raw() == ask.raw() {
            // Move just above the locked grid price so the rounder selects the next ask tick.
            #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
            let raw = i128::from(ask.raw());
            let raw_ask = raw
                .checked_add(1)
                .context("spread price rounding overflow")?;
            let (_, widened_ask) = self.round_prices(raw, raw_ask)?;
            anyhow::ensure!(
                widened_ask.raw() > ask.raw(),
                "spread rounder did not widen locked vega prices"
            );
            anyhow::ensure!(
                widened_ask.raw() <= PRICE_RAW_MAX,
                "spread price exceeds price range"
            );
            return Ok((bid, widened_ask));
        }

        Ok((bid, ask))
    }

    fn fallback_vega_pricing(&mut self, ts_event: UnixNanos) -> anyhow::Result<(Price, Price)> {
        log::warn!(
            "No usable vega information available for the components of {}; will generate spread quote using component quotes only, vega pricing is disabled for {} seconds, subscribe to some underlying price information for more precise quotes",
            self.spread_instrument_id,
            self.vega_pricing_timeout_seconds
        );
        let timeout = DurationNanos::try_from_secs(self.vega_pricing_timeout_seconds)
            .unwrap_or(DurationNanos::MAX);
        self.vega_pricing_timeout_deadline = ts_event.saturating_add(timeout);
        self.create_net_spread_prices()
    }

    fn create_net_spread_prices(&self) -> anyhow::Result<(Price, Price)> {
        let mut bid = NetPriceSum::default();
        let mut ask = NetPriceSum::default();

        for leg in &self.legs {
            let quote = &self.last_quotes[&leg.instrument_id];
            let ratio = leg.ratio;
            let (leg_bid, leg_ask) = if ratio > 0 {
                (quote.bid_price, quote.ask_price)
            } else {
                (quote.ask_price, quote.bid_price)
            };
            bid.add(leg_bid.raw(), ratio)
                .context("net bid exceeds accumulator range")?;
            ask.add(leg_ask.raw(), ratio)
                .context("net ask exceeds accumulator range")?;
        }
        self.round_prices(
            bid.raw().context("net bid exceeds raw range")?,
            ask.raw().context("net ask exceeds raw range")?,
        )
    }

    fn round_prices(&self, bid: i128, ask: i128) -> anyhow::Result<(Price, Price)> {
        if let Some(ref rounder) = self.price_rounder {
            let (bid, ask) = rounder.round_prices(bid, ask, self.price_precision)?;
            anyhow::ensure!(
                bid.precision == self.price_precision && ask.precision == self.price_precision,
                "spread rounder returned incorrect price precision"
            );
            Ok((bid, ask))
        } else {
            let step = self
                .price_step
                .context("unsupported spread price precision")?;
            Ok((
                round_raw_spread_price(bid, step, self.price_precision, OrderSide::Buy)?,
                round_raw_spread_price(ask, step, self.price_precision, OrderSide::Sell)?,
            ))
        }
    }

    fn create_quote_tick(
        &self,
        bid_price: Price,
        ask_price: Price,
        sizes: (QuantityRaw, QuantityRaw),
        ts_event: UnixNanos,
    ) -> anyhow::Result<QuoteTick> {
        let scale = self
            .size_step
            .context("unsupported spread size precision")?;
        let (bid_size, ask_size) = sizes;
        let bid_size =
            Quantity::from_raw_checked(bid_size - bid_size % scale, self.size_precision)?;
        let ask_size =
            Quantity::from_raw_checked(ask_size - ask_size % scale, self.size_precision)?;

        QuoteTick::new_checked(
            self.spread_instrument_id,
            bid_price,
            ask_price,
            bid_size,
            ask_size,
            ts_event,
            ts_event,
        )
    }
}

struct SpreadLeg {
    instrument_id: InstrumentId,
    ratio: i64,
    bid_ask_spread_raw: u128,
    vega: Decimal,
}

// Accumulate raw products directly, splitting only when an intermediate product or sum
// exceeds i128. Whole and fractional contributions can still cancel before reconstruction.
#[derive(Default)]
struct NetPriceSum {
    whole: i128,
    raw: i128,
}

impl NetPriceSum {
    const SCALE: i128 = 10_i128.pow(FIXED_PRECISION as u32);

    fn add(&mut self, raw: PriceRaw, ratio: i64) -> Option<()> {
        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let raw = i128::from(raw);
        let ratio = i128::from(ratio);

        if let Some(sum) = raw
            .checked_mul(ratio)
            .and_then(|value| self.raw.checked_add(value))
        {
            self.raw = sum;
            return Some(());
        }

        self.whole = self.whole.checked_add(self.raw / Self::SCALE)?;
        self.raw %= Self::SCALE;

        let whole = (raw / Self::SCALE).checked_mul(ratio)?;
        let fraction = (raw % Self::SCALE).checked_mul(ratio)?;
        self.whole = self.whole.checked_add(whole)?;
        self.raw = self.raw.checked_add(fraction)?;
        Some(())
    }

    fn raw(&self) -> Option<i128> {
        if self.whole == 0 {
            return Some(self.raw);
        }

        let mut whole = self.whole.checked_add(self.raw / Self::SCALE)?;
        let mut remainder = self.raw % Self::SCALE;
        if whole > 0 && remainder < 0 {
            whole -= 1;
            remainder += Self::SCALE;
        } else if whole < 0 && remainder > 0 {
            whole += 1;
            remainder -= Self::SCALE;
        }
        whole.checked_mul(Self::SCALE)?.checked_add(remainder)
    }
}

#[cfg(test)]
#[path = "../tests/common/aggregation.rs"]
mod fixtures;

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use nautilus_common::clock::VirtualClock;
    use nautilus_core::UnixNanos;
    #[cfg(feature = "defi")]
    use nautilus_model::identifiers::TradeId;
    #[cfg(feature = "high-precision")]
    use nautilus_model::types::price::PRICE_MAX;
    use nautilus_model::{
        data::{BarSpecification, BarType, QuoteTick},
        enums::{AggregationSource, AggressorSide, BarAggregation, PriceType},
        identifiers::InstrumentId,
        instruments::{
            CurrencyPair, Equity, Instrument, InstrumentAny, TickScheme, TieredTickScheme,
            stubs::*, tick_scheme::price_limit_raw,
        },
        types::{Price, Quantity, price::PRICE_RAW_MAX, quantity::QUANTITY_UNDEF},
    };
    use parking_lot::Mutex;
    use rstest::rstest;

    use super::{fixtures::*, *};

    #[rstest]
    fn test_bar_builder_initialization(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        assert!(!builder.initialized);
        assert_eq!(builder.ts_last, 0);
        assert_eq!(builder.count, 0);
    }

    #[rstest]
    fn test_bar_builder_maintains_ohlc_order(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        builder.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );
        builder.update(
            Price::from("95.00"),
            Quantity::from(1),
            UnixNanos::from(2000),
        );
        builder.update(
            Price::from("105.00"),
            Quantity::from(1),
            UnixNanos::from(3000),
        );

        let bar = builder.build_now();
        assert_eq!(bar.open, Price::from("100.00"));
        assert_eq!(bar.high, Price::from("105.00"));
        assert_eq!(bar.low, Price::from("95.00"));
        assert_eq!(bar.close, Price::from("105.00"));
    }

    #[rstest]
    fn test_bar_builder_single_update_results_in_expected_properties(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        builder.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::default(),
        );

        assert!(builder.initialized);
        assert_eq!(builder.ts_last, 0);
        assert_eq!(builder.count, 1);
    }

    #[rstest]
    fn test_bar_builder_update_ignores_earlier_timestamp(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        builder.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::from(1_000),
        );
        builder.update(
            Price::from("1.00001"),
            Quantity::from(1),
            UnixNanos::from(500),
        );

        assert!(builder.initialized);
        assert_eq!(builder.close, Some(Price::from("1.00000")));
        assert_eq!(builder.volume, Quantity::from(1));
        assert_eq!(builder.ts_last, 1_000);
        assert_eq!(builder.count, 1);
    }

    #[rstest]
    fn test_bar_builder_multiple_updates_correctly_increments_count(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        for _ in 0..5 {
            builder.update(
                Price::from("1.00000"),
                Quantity::from(1),
                UnixNanos::from(1_000),
            );
        }

        assert_eq!(builder.count, 5);
    }

    #[rstest]
    #[should_panic(expected = "a bar requires OHLC prices or a previous close")]
    fn test_bar_builder_build_when_no_updates_panics(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        let _ = builder.build_now();
    }

    #[rstest]
    fn test_bar_builder_updates_applied_skips_stale_and_survives_build(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        builder.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(2000),
        );
        builder.update(
            Price::from("101.00"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );
        let _ = builder.build_now();
        builder.update(
            Price::from("102.00"),
            Quantity::from(1),
            UnixNanos::from(3000),
        );

        assert_eq!(builder.updates_applied, 2);
    }

    #[rstest]
    fn test_bar_builder_build_when_received_updates_returns_expected_bar(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        builder.update(
            Price::from("1.00001"),
            Quantity::from(2),
            UnixNanos::default(),
        );
        builder.update(
            Price::from("1.00002"),
            Quantity::from(2),
            UnixNanos::default(),
        );
        builder.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::from(1_000_000_000),
        );

        let bar = builder.build_now();

        assert_eq!(bar.open, Price::from("1.00001"));
        assert_eq!(bar.high, Price::from("1.00002"));
        assert_eq!(bar.low, Price::from("1.00000"));
        assert_eq!(bar.close, Price::from("1.00000"));
        assert_eq!(bar.volume, Quantity::from(5));
        assert_eq!(bar.ts_init, 1_000_000_000);
        assert_eq!(builder.ts_last, 1_000_000_000);
        assert_eq!(builder.count, 0);
    }

    #[rstest]
    fn test_bar_builder_build_with_previous_close(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.update(
            Price::from("1.00001"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        builder.build_now();

        builder.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        builder.update(
            Price::from("1.00003"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        builder.update(
            Price::from("1.00002"),
            Quantity::from(1),
            UnixNanos::default(),
        );

        let bar = builder.build_now();

        assert_eq!(bar.open, Price::from("1.00000"));
        assert_eq!(bar.high, Price::from("1.00003"));
        assert_eq!(bar.low, Price::from("1.00000"));
        assert_eq!(bar.close, Price::from("1.00002"));
        assert_eq!(bar.volume, Quantity::from(3));
    }

    #[rstest]
    fn test_bar_builder_update_bar_initializes_then_accumulates(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        let bar_one = Bar::new(
            bar_type,
            Price::from("100.00"),
            Price::from("102.00"),
            Price::from("99.00"),
            Price::from("101.00"),
            Quantity::from(10),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
        );
        let bar_two = Bar::new(
            bar_type,
            Price::from("101.00"),
            Price::from("103.00"),
            Price::from("98.00"),
            Price::from("102.00"),
            Quantity::from(5),
            UnixNanos::from(2_000),
            UnixNanos::from(2_000),
        );

        builder.update_bar(bar_one, bar_one.volume, bar_one.ts_init);
        builder.update_bar(bar_two, bar_two.volume, bar_two.ts_init);
        let bar = builder.build_now();

        assert_eq!(bar.open, Price::from("100.00"));
        assert_eq!(bar.high, Price::from("103.00"));
        assert_eq!(bar.low, Price::from("98.00"));
        assert_eq!(bar.close, Price::from("102.00"));
        assert_eq!(bar.volume, Quantity::from(15));
        assert_eq!(builder.count, 0);
    }

    #[rstest]
    fn test_bar_builder_update_bar_ignores_earlier_timestamp(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        let bar_later = Bar::new(
            bar_type,
            Price::from("100.00"),
            Price::from("101.00"),
            Price::from("99.00"),
            Price::from("100.50"),
            Quantity::from(10),
            UnixNanos::from(2_000),
            UnixNanos::from(2_000),
        );
        let bar_earlier = Bar::new(
            bar_type,
            Price::from("200.00"),
            Price::from("210.00"),
            Price::from("190.00"),
            Price::from("205.00"),
            Quantity::from(50),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
        );

        builder.update_bar(bar_later, bar_later.volume, bar_later.ts_init);
        builder.update_bar(bar_earlier, bar_earlier.volume, bar_earlier.ts_init);

        assert_eq!(builder.ts_last, 2_000);
        assert_eq!(builder.count, 1);
        assert_eq!(builder.volume, Quantity::from(10));
    }

    #[rstest]
    #[case::spread_zero_inactive(
        Decimal::ZERO,
        ContinuousFutureAdjustmentType::BackwardSpread,
        false
    )]
    #[case::spread_positive_active(
        Decimal::new(150, 2), // 1.50
        ContinuousFutureAdjustmentType::BackwardSpread,
        true,
    )]
    #[case::spread_negative_active(
        Decimal::new(-250, 2), // -2.50
        ContinuousFutureAdjustmentType::ForwardSpread,
        true,
    )]
    #[case::spread_sub_precision_inactive(
        // 1e-28 scales to 0 raw under banker's rounding, so should be inactive.
        Decimal::new(1, 28),
        ContinuousFutureAdjustmentType::BackwardSpread,
        false,
    )]
    #[case::ratio_one_inactive(Decimal::ONE, ContinuousFutureAdjustmentType::BackwardRatio, false)]
    #[case::ratio_non_one_active(
        Decimal::new(105, 2), // 1.05
        ContinuousFutureAdjustmentType::ForwardRatio,
        true,
    )]
    fn test_bar_builder_set_adjustment_active_flag(
        equity_aapl: Equity,
        #[case] adjustment: Decimal,
        #[case] mode: ContinuousFutureAdjustmentType,
        #[case] expected_active: bool,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.set_adjustment(adjustment, mode);

        assert_eq!(builder.adjustment_active, expected_active);
        assert_eq!(builder.adjustment_is_ratio, mode.is_ratio());
    }

    #[rstest]
    fn test_bar_builder_set_adjustment_mode_switch_resets_flags(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        // ratio -> spread: subsequent update must shift, not scale.
        builder.set_adjustment(
            Decimal::new(150, 2), // 1.50
            ContinuousFutureAdjustmentType::BackwardRatio,
        );
        builder.set_adjustment(
            Decimal::new(50, 2), // +0.50
            ContinuousFutureAdjustmentType::BackwardSpread,
        );
        assert!(!builder.adjustment_is_ratio);
        builder.update(Price::from("100.00"), Quantity::from(1), 1_000.into());
        assert_eq!(builder.build_now().close, Price::from("100.50"));

        // spread -> ratio: subsequent update must scale, not shift.
        builder.set_adjustment(
            Decimal::new(11, 1), // 1.1
            ContinuousFutureAdjustmentType::ForwardRatio,
        );
        assert!(builder.adjustment_is_ratio);
        builder.update(Price::from("100.00"), Quantity::from(1), 2_000.into());
        assert_eq!(builder.build_now().close, Price::from("110.00"));
    }

    #[cfg(feature = "defi")]
    #[rstest]
    fn test_bar_builder_spread_preserves_legacy_native_raw_units(equity_aapl: Equity) {
        let bar_type = BarType::new(
            equity_aapl.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(bar_type, 18, 0);
        builder.set_adjustment(Decimal::ONE, ContinuousFutureAdjustmentType::BackwardSpread);
        let adjusted =
            builder.apply_adjustment_to_price(Price::from_raw(1_000_000_000_000_000_000, 18));
        // Preserve the legacy fixed-scale offset, not a native-scale one-unit adjustment
        assert_eq!(adjusted.raw(), 1_010_000_000_000_000_000);
        assert_eq!(adjusted.precision, 18);
    }

    #[rstest]
    #[should_panic(expected = "Continuous-future adjustment exceeds Price bounds")]
    fn test_bar_builder_spread_rejects_out_of_domain_price(equity_aapl: Equity) {
        let bar_type = BarType::new(
            equity_aapl.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(bar_type, 2, 0);
        builder.set_adjustment(Decimal::ONE, ContinuousFutureAdjustmentType::BackwardSpread);
        builder.apply_adjustment_to_price(Price::from_raw(PRICE_RAW_MAX, 2));
    }

    #[rstest]
    fn test_bar_builder_update_applies_backward_spread_adjustment(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.set_adjustment(
            Decimal::new(250, 2), // +2.50
            ContinuousFutureAdjustmentType::BackwardSpread,
        );

        builder.update(Price::from("100.00"), Quantity::from(1), 1_000.into());
        builder.update(Price::from("99.00"), Quantity::from(1), 2_000.into());
        builder.update(Price::from("101.00"), Quantity::from(1), 3_000.into());

        let bar = builder.build_now();
        assert_eq!(bar.open, Price::from("102.50"));
        assert_eq!(bar.high, Price::from("103.50"));
        assert_eq!(bar.low, Price::from("101.50"));
        assert_eq!(bar.close, Price::from("103.50"));
    }

    #[rstest]
    fn test_bar_builder_update_applies_forward_ratio_adjustment(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.set_adjustment(
            Decimal::new(11, 1), // 1.1
            ContinuousFutureAdjustmentType::ForwardRatio,
        );

        builder.update(Price::from("100.00"), Quantity::from(1), 1_000.into());
        builder.update(Price::from("90.00"), Quantity::from(1), 2_000.into());
        builder.update(Price::from("110.00"), Quantity::from(1), 3_000.into());

        let bar = builder.build_now();
        assert_eq!(bar.open, Price::from("110.00"));
        assert_eq!(bar.high, Price::from("121.00"));
        assert_eq!(bar.low, Price::from("99.00"));
        assert_eq!(bar.close, Price::from("121.00"));
    }

    #[cfg(feature = "defi")]
    #[rstest]
    #[case(16, true)]
    #[case(17, false)]
    #[case(18, false)]
    fn test_tick_imbalance_ratio_rejects_unsupported_trade_before_accumulating(
        equity_aapl: Equity,
        #[case] precision: u8,
        #[case] supported: bool,
    ) {
        let id = equity_aapl.id();

        let bar_type = BarType::new(
            id,
            BarSpecification::new(1, BarAggregation::TickImbalance, PriceType::Last),
            AggregationSource::Internal,
        );

        let (handler, record) = recording_handler();
        let mut aggregator = TickImbalanceBarAggregator::new(bar_type, 16, 0, record);
        aggregator.set_adjustment(
            Decimal::new(15, 1),
            ContinuousFutureAdjustmentType::ForwardRatio,
        );
        let price = Price::from_decimal_dp(100.into(), precision).unwrap();
        let ts = UnixNanos::from(1);

        let trade = TradeTick::new(
            id,
            price,
            Quantity::from(1),
            AggressorSide::Buy,
            TradeId::new("RATIO-1"),
            ts,
            ts,
        );

        aggregator.handle_trade(trade);

        if !supported {
            assert!(handler.lock().is_empty());
            assert_eq!(aggregator.imbalance, 0);
            assert_eq!(aggregator.core.builder.ts_last, UnixNanos::default());
            aggregator.handle_trade(TradeTick {
                price: Price::from_decimal_dp(100.into(), 16).unwrap(),
                ..trade
            });
        }

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].close, Price::from("150.0000000000000000"));
        assert_eq!(bars[0].close.precision, 16);
        assert_eq!(bars[0].volume, Quantity::from(1));
    }

    #[cfg(feature = "defi")]
    #[rstest]
    #[case(16, true)]
    #[case(17, false)]
    #[case(18, false)]
    fn test_bar_builder_ratio_checks_bar_before_updating_ohlc(
        equity_aapl: Equity,
        #[case] precision: u8,
        #[case] supported: bool,
    ) {
        let id = equity_aapl.id();

        let bar_type = BarType::new(
            id,
            BarSpecification::new(2, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut builder = BarBuilder::new(bar_type, 16, 0);
        builder.set_adjustment(
            Decimal::new(15, 1),
            ContinuousFutureAdjustmentType::ForwardRatio,
        );
        let open = Price::from_decimal_dp(100.into(), precision).unwrap();
        let high = Price::from_decimal_dp(102.into(), precision).unwrap();
        let low = Price::from_decimal_dp(98.into(), precision).unwrap();
        let close = Price::from_decimal_dp(101.into(), precision).unwrap();
        let ts = UnixNanos::from(1);
        let volume = Quantity::from(2);
        let bar = Bar::new(bar_type, open, high, low, close, volume, ts, ts);

        builder.update_bar(bar, volume, ts);
        if supported {
            let bar = builder.build_now();
            assert_eq!(bar.open, Price::from("150.0000000000000000"));
            assert_eq!(bar.high, Price::from("153.0000000000000000"));
            assert_eq!(bar.low, Price::from("147.0000000000000000"));
            assert_eq!(bar.close, Price::from("151.5000000000000000"));
            assert_eq!(bar.volume, volume);
        } else {
            assert_eq!(builder.count, 0);
            assert_eq!(builder.ts_last, UnixNanos::default());
            assert_eq!(builder.volume, Quantity::zero(0));
            assert!(!builder.initialized);
        }
    }

    #[rstest]
    fn test_bar_builder_update_bar_applies_adjustment_to_ohlc(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.set_adjustment(
            Decimal::new(-100, 2), // -1.00
            ContinuousFutureAdjustmentType::BackwardSpread,
        );

        let input = Bar::new(
            bar_type,
            Price::from("100.00"),
            Price::from("105.00"),
            Price::from("99.00"),
            Price::from("102.00"),
            Quantity::from(10),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
        );
        builder.update_bar(input, input.volume, input.ts_init);

        let bar = builder.build_now();
        assert_eq!(bar.open, Price::from("99.00"));
        assert_eq!(bar.high, Price::from("104.00"));
        assert_eq!(bar.low, Price::from("98.00"));
        assert_eq!(bar.close, Price::from("101.00"));
    }

    #[rstest]
    fn test_bar_builder_reset_retains_adjustment(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.set_adjustment(
            Decimal::new(500, 2), // +5.00
            ContinuousFutureAdjustmentType::BackwardSpread,
        );
        builder.update(Price::from("100.00"), Quantity::from(1), 1_000.into());
        let bar_one = builder.build_now();
        assert_eq!(bar_one.close, Price::from("105.00"));

        // Adjustment must persist across the reset triggered by build_now.
        assert!(builder.adjustment_active);

        builder.update(Price::from("110.00"), Quantity::from(1), 2_000.into());
        let bar_two = builder.build_now();
        assert_eq!(bar_two.close, Price::from("115.00"));
    }

    #[rstest]
    fn test_bar_builder_update_bar_applies_ratio_adjustment(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.set_adjustment(
            Decimal::new(11, 1), // 1.1
            ContinuousFutureAdjustmentType::ForwardRatio,
        );

        let input = Bar::new(
            bar_type,
            Price::from("100.00"),
            Price::from("110.00"),
            Price::from("90.00"),
            Price::from("105.00"),
            Quantity::from(10),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
        );
        builder.update_bar(input, input.volume, input.ts_init);

        let bar = builder.build_now();
        assert_eq!(bar.open, Price::from("110.00"));
        assert_eq!(bar.high, Price::from("121.00"));
        assert_eq!(bar.low, Price::from("99.00"));
        assert_eq!(bar.close, Price::from("115.50"));
    }

    #[rstest]
    fn test_bar_builder_spread_below_zero_representable(equity_aapl: Equity) {
        // Backward-spread offsets that push prices below zero must stay representable in PriceRaw
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.set_adjustment(
            Decimal::new(-15000, 2), // -150.00
            ContinuousFutureAdjustmentType::BackwardSpread,
        );

        builder.update(Price::from("100.00"), Quantity::from(1), 1_000.into());
        let bar = builder.build_now();
        assert_eq!(bar.close, Price::from("-50.00"));
        assert!(bar.close.is_negative());
        assert_eq!(bar.close.precision, 2);
    }

    #[rstest]
    fn test_bar_builder_build_promotes_close_above_high_from_previous_close(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.update(
            Price::from("110.00"),
            Quantity::from(1),
            UnixNanos::from(100),
        );
        builder.build_now();

        builder.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(200),
        );
        builder.update(
            Price::from("101.00"),
            Quantity::from(1),
            UnixNanos::from(300),
        );
        builder.update(
            Price::from("200.00"),
            Quantity::from(1),
            UnixNanos::from(400),
        );

        let bar = builder.build_now();
        assert_eq!(bar.open, Price::from("100.00"));
        assert_eq!(bar.high, Price::from("200.00"));
        assert_eq!(bar.low, Price::from("100.00"));
        assert_eq!(bar.close, Price::from("200.00"));
    }

    #[rstest]
    fn test_bar_builder_build_clamps_low_to_close(equity_aapl: Equity) {
        // On `build`, if `close < low` the low is pulled down to close.
        // Reaching this branch requires bypassing `update`'s low tracking (e.g. via bar updates where
        // a later bar's close is below the accumulated low). We simulate by direct field assignment.
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

        builder.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(100),
        );
        builder.close = Some(Price::from("50.00"));

        let bar = builder.build_now();
        assert_eq!(bar.low, Price::from("50.00"));
        assert_eq!(bar.close, Price::from("50.00"));
        assert!(bar.low <= bar.open);
    }

    #[cfg(feature = "defi")]
    #[rstest]
    #[case(16, 16, true)]
    #[case(17, 16, false)]
    #[case(18, 16, false)]
    #[case(16, 17, false)]
    #[case(16, 18, false)]
    fn test_mid_quote_bar_rejects_native_scale_before_extracting_midpoint(
        equity_aapl: Equity,
        #[case] price_precision: u8,
        #[case] size_precision: u8,
        #[case] supported: bool,
    ) {
        let id = equity_aapl.id();

        let bar_type = BarType::new(
            id,
            BarSpecification::new(1, BarAggregation::Tick, PriceType::Mid),
            AggregationSource::Internal,
        );

        let (handler, record) = recording_handler();
        let mut aggregator = TickBarAggregator::new(bar_type, 16, 16, record);
        let bid_price = Price::from_decimal_dp(100.into(), price_precision).unwrap();
        let ask_price = Price::from_decimal_dp(102.into(), price_precision).unwrap();
        let bid_size = Quantity::from_decimal_dp(10.into(), size_precision).unwrap();
        let ask_size = Quantity::from_decimal_dp(14.into(), size_precision).unwrap();
        let ts = UnixNanos::from(1);
        let quote = QuoteTick::new(id, bid_price, ask_price, bid_size, ask_size, ts, ts);

        aggregator.handle_quote(quote);

        let bars = handler.lock();

        if supported {
            assert_eq!(bars.len(), 1);
            assert_eq!(bars[0].close, Price::from("101.0000000000000000"));
            assert_eq!(bars[0].volume, Quantity::from("12.0000000000000000"));
        } else {
            assert!(bars.is_empty());
            assert_eq!(aggregator.core.builder.ts_last, UnixNanos::default());
        }
    }

    #[rstest]
    fn test_bar_aggregator_handle_quote_rejects_last_price(
        equity_aapl: Equity,
        #[values(1, 2)] step: usize,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(step, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );

        let (handler, record) = recording_handler();

        let mut aggregator = TickBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        aggregator.handle_quote(QuoteTick::new(
            instrument.id(),
            Price::from("100.00"),
            Price::from("102.00"),
            Quantity::from(10),
            Quantity::from(14),
            UnixNanos::from(1_000),
            UnixNanos::from(2_000),
        ));

        assert!(handler.lock().is_empty());
        assert!(!aggregator.core.builder.initialized);
        assert_eq!(aggregator.core.builder.count, 0);
        assert_eq!(aggregator.core.builder.volume, Quantity::zero(0));
        assert_eq!(aggregator.updates_applied(), 0);
        assert_eq!(aggregator.bar_forming(), None);

        let open = Price::from("101.00");
        let ts = UnixNanos::from(1_000);
        aggregator.update(open, Quantity::from(3), ts);

        let expected = if step == 1 {
            Bar::new(bar_type, open, open, open, open, Quantity::from(3), ts, ts)
        } else {
            assert!(handler.lock().is_empty());
            let close = Price::from("103.00");
            let end = UnixNanos::from(1_500);
            aggregator.update(close, Quantity::from(5), end);

            Bar::new(
                bar_type,
                open,
                close,
                open,
                close,
                Quantity::from(8),
                end,
                end,
            )
        };

        assert_eq!(*handler.lock(), [expected]);
    }

    #[rstest]
    #[case::tick(false)]
    #[case::bar(true)]
    fn test_volume_bar_aggregator_ignores_out_of_order_update(
        equity_aapl: Equity,
        #[case] completed_bar: bool,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::Volume, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let price = Price::from("100.00");
        let size = Quantity::from(1);
        let ts = UnixNanos::from(1_000);
        aggregator.update(price, size, ts);

        let stale = Bar::new(
            bar_type,
            Price::from("200.00"),
            Price::from("201.00"),
            Price::from("199.00"),
            Price::from("200.50"),
            Quantity::from(3),
            UnixNanos::from(500),
            UnixNanos::from(500),
        );

        if completed_bar {
            aggregator.update_bar(stale, stale.volume, stale.ts_init);
        } else {
            aggregator.update(stale.open, stale.volume, stale.ts_init);
        }

        assert!(handler.lock().is_empty());
        assert_eq!(aggregator.core.builder.count, 1);
        assert_eq!(aggregator.updates_applied(), 1);
        assert_eq!(
            aggregator.bar_forming(),
            Some(Bar::new(bar_type, price, price, price, price, size, ts, ts))
        );
    }

    #[rstest]
    fn test_volume_bar_aggregator_splits_source_bar(equity_aapl: Equity) {
        let bar_type = BarType::new(
            equity_aapl.id(),
            BarSpecification::new(3, BarAggregation::Volume, PriceType::Last),
            AggregationSource::Internal,
        );

        let source_type = BarType::new(
            equity_aapl.id(),
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        );

        let (handler, record) = recording_handler();

        let mut aggregator = VolumeBarAggregator::new(
            bar_type,
            equity_aapl.price_precision(),
            equity_aapl.size_precision(),
            record,
        );

        let first_price = Price::from("104.00");
        aggregator.update(first_price, Quantity::from(1), UnixNanos::from(1_000));

        let ts = UnixNanos::from(2_000);

        let source = Bar::new(
            source_type,
            Price::from("102.00"),
            Price::from("110.00"),
            Price::from("98.00"),
            Price::from("106.00"),
            Quantity::from("7.25"),
            UnixNanos::from(1_999),
            ts,
        );

        aggregator.handle_bar(source);

        let second = Bar::new(
            bar_type,
            source.open,
            source.high,
            source.low,
            source.close,
            Quantity::from("3.00"),
            ts,
            ts,
        );

        let bars = handler.lock();
        let forming = aggregator.bar_forming().unwrap();

        assert_eq!(
            *bars,
            [
                Bar {
                    open: first_price,
                    ..second
                },
                second
            ]
        );
        assert_eq!(
            forming,
            Bar {
                volume: Quantity::from("2.25"),
                ..second
            }
        );
        assert_eq!(
            [
                bars[0].volume.precision,
                bars[1].volume.precision,
                forming.volume.precision
            ],
            [2; 3]
        );
        assert_eq!(aggregator.updates_applied(), 4);
    }

    #[rstest]
    fn test_volume_imbalance_bar_aggregator_ignores_out_of_order_trade(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::VolumeImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let first = TradeTick {
            price: Price::from("100.00"),
            size: Quantity::from(1),
            aggressor_side: AggressorSide::Buy,
            ts_init: UnixNanos::from(1_000),
            ..TradeTick::default()
        };

        let stale = TradeTick {
            price: Price::from("200.00"),
            size: Quantity::from(2),
            aggressor_side: AggressorSide::Buy,
            ts_init: UnixNanos::from(500),
            ..TradeTick::default()
        };

        aggregator.handle_trade(first);
        aggregator.handle_trade(stale);

        assert!(handler.lock().is_empty());
        assert_eq!(aggregator.imbalance, Quantity::from(1));
        assert_eq!(aggregator.imbalance_side, AggressorSide::Buy);
        assert_eq!(aggregator.core.builder.volume, Quantity::from(1));
        assert_eq!(aggregator.core.builder.ts_last, UnixNanos::from(1_000));
    }

    #[rstest]
    #[case::self_link(1)]
    #[case::two_levels(2)]
    #[case::three_levels(3)]
    fn test_time_bar_source_rejects_cyclic_chain(equity_aapl: Equity, #[case] depth: usize) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let aggregators: Vec<_> = (1..=depth)
            .map(|step| {
                let spec = BarSpecification::new(step, BarAggregation::Minute, PriceType::Last);
                let (aggregator, _) = start_time_bar_aggregator(
                    &instrument,
                    spec,
                    &clock,
                    true,
                    BarIntervalType::LeftOpen,
                );
                aggregator
            })
            .collect();

        for pair in aggregators.windows(2) {
            pair[1]
                .borrow_mut()
                .as_any_mut()
                .downcast_mut::<TimeBarAggregator>()
                .unwrap()
                .set_timer_source(Rc::downgrade(&pair[0]));
        }

        aggregators[0]
            .borrow_mut()
            .as_any_mut()
            .downcast_mut::<TimeBarAggregator>()
            .unwrap()
            .set_timer_source(Rc::downgrade(aggregators.last().unwrap()));

        assert!(
            aggregators[0]
                .borrow()
                .as_any()
                .downcast_ref::<TimeBarAggregator>()
                .unwrap()
                .timer_source
                .is_none()
        );

        for pair in aggregators.windows(2) {
            let target = pair[1].borrow();
            let source = target
                .as_any()
                .downcast_ref::<TimeBarAggregator>()
                .unwrap()
                .timer_source
                .as_ref()
                .unwrap();
            assert!(Weak::ptr_eq(source, &Rc::downgrade(&pair[0])));
        }
    }

    #[rstest]
    fn test_time_bar_calendar_schedule_exhausts_at_unix_nanos_limit(equity_aapl: Equity) {
        let start = utc_nanos("2554-06-15T00:00:00Z");
        let open = utc_nanos("2554-06-01T00:00:00Z");
        let last = utc_nanos("2554-07-01T00:00:00Z");
        let instrument = InstrumentAny::Equity(equity_aapl);
        let spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(start);
        let (rc, bars) =
            start_time_bar_aggregator(&instrument, spec, &clock, true, BarIntervalType::LeftOpen);
        let bar_type = rc.borrow().bar_type();
        let price = Price::from("100.00");
        let size = Quantity::from(1);
        let timer_name = format!("{TIME_BAR_TIMER_PREFIX}{bar_type}");
        rc.borrow_mut().update(price, size, start);
        assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(last));

        advance_and_fire(&clock, last);

        assert_eq!(
            *bars.lock(),
            [Bar::new(
                bar_type, price, price, price, price, size, open, last
            )]
        );
        assert_eq!(clock.borrow().next_time_ns(&timer_name), None);
        assert_eq!(
            rc.borrow()
                .as_any()
                .downcast_ref::<TimeBarAggregator>()
                .unwrap()
                .next_close(),
            None
        );
    }

    #[rstest]
    fn test_time_bar_calendar_chain_closes_source_before_year(equity_aapl: Equity) {
        let start = utc_nanos("2024-12-15T00:00:00Z");
        let close = utc_nanos("2025-01-01T00:00:00Z");
        let instrument = InstrumentAny::Equity(equity_aapl);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(start);
        let (year, years) = start_time_bar_aggregator(
            &instrument,
            BarSpecification::new(1, BarAggregation::Year, PriceType::Last),
            &clock,
            true,
            BarIntervalType::LeftOpen,
        );
        let year_type = year.borrow().bar_type();

        let month_type = BarType::new(
            instrument.id(),
            BarSpecification::new(1, BarAggregation::Month, PriceType::Last),
            AggregationSource::Internal,
        );

        let target = Rc::clone(&year);
        let (months, mut record) = recording_handler();

        let month = TimeBarAggregator::new(
            month_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            move |bar| {
                record(bar);
                target.borrow_mut().update_bar(bar, bar.volume, bar.ts_init);
            },
            true,
            false,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            0,
            false,
        );

        let month: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(month)));
        month.borrow_mut().start_timer(Some(Rc::clone(&month)));

        {
            let mut year = year.borrow_mut();
            let year = year
                .as_any_mut()
                .downcast_mut::<TimeBarAggregator>()
                .unwrap();
            year.set_subscription_source(false);
            year.set_timer_source(Rc::downgrade(&month));
        }

        let price = Price::from("100.00");
        let size = Quantity::from(2);
        month.borrow_mut().update(price, size, start);
        let events = clock.borrow_mut().advance_time(close, true);
        let mut handlers = clock.borrow().match_handlers(events);
        let year_timer = format!("{TIME_BAR_TIMER_PREFIX}{year_type}");
        handlers.sort_by_key(|handler| handler.event.name.as_str() != year_timer);
        let [year_handler, month_handler]: [_; 2] = handlers.try_into().unwrap();
        assert_eq!(year_handler.event.name.as_str(), year_timer);
        year_handler.run();
        month_handler.run();

        assert_eq!(
            *months.lock(),
            [Bar::new(
                month_type,
                price,
                price,
                price,
                price,
                size,
                utc_nanos("2024-12-01T00:00:00Z"),
                close
            )]
        );
        assert_eq!(
            *years.lock(),
            [Bar::new(
                year_type,
                price,
                price,
                price,
                price,
                size,
                utc_nanos("2024-01-01T00:00:00Z"),
                close
            )]
        );
    }

    // Starts a chain listed source first, each publishing its bars into the next
    #[expect(clippy::type_complexity)]
    fn start_time_bar_chain(
        instrument: &InstrumentAny,
        specs: &[(usize, BarAggregation)],
        clock: &Rc<RefCell<VirtualClock>>,
    ) -> Vec<(Rc<RefCell<Box<dyn BarAggregator>>>, Arc<Mutex<Vec<Bar>>>)> {
        let mut chain: Vec<(Rc<RefCell<Box<dyn BarAggregator>>>, Arc<Mutex<Vec<Bar>>>)> =
            Vec::new();

        for (step, aggregation) in specs.iter().rev() {
            let target = chain.last().map(|(target, _)| Rc::clone(target));
            let (bars, mut record) = recording_handler();

            let aggregator = TimeBarAggregator::new(
                BarType::new(
                    instrument.id(),
                    BarSpecification::new(*step, *aggregation, PriceType::Last),
                    AggregationSource::Internal,
                ),
                instrument.price_precision(),
                instrument.size_precision(),
                Rc::clone(clock) as Rc<RefCell<dyn Clock>>,
                move |bar: Bar| {
                    record(bar);

                    if let Some(target) = &target {
                        target.borrow_mut().update_bar(bar, bar.volume, bar.ts_init);
                    }
                },
                true,
                true,
                BarIntervalType::LeftOpen,
                None,
                TimeZone::UTC,
                0,
                false,
            );

            let rc: Rc<RefCell<Box<dyn BarAggregator>>> =
                Rc::new(RefCell::new(Box::new(aggregator)));
            rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
            chain.push((rc, bars));
        }

        chain.reverse();

        for pair in chain.windows(2) {
            let mut target = pair[1].0.borrow_mut();
            let target = target
                .as_any_mut()
                .downcast_mut::<TimeBarAggregator>()
                .unwrap();
            target.set_subscription_source(false);
            target.set_timer_source(Rc::downgrade(&pair[0].0));
        }

        for (aggregator, _) in &chain {
            aggregator.borrow_mut().start_timer(None);
        }

        chain
    }

    #[rstest]
    #[case::fixed_three_levels(
        &[(1, BarAggregation::Second), (2, BarAggregation::Second), (4, BarAggregation::Second)],
        "2024-01-01T00:00:00.5Z",
        "2024-01-01T00:00:04Z",
        &[
            &[
                ("2024-01-01T00:00:01Z", 2),
                ("2024-01-01T00:00:02Z", 0),
                ("2024-01-01T00:00:03Z", 0),
                ("2024-01-01T00:00:04Z", 0),
            ][..],
            &[("2024-01-01T00:00:02Z", 2), ("2024-01-01T00:00:04Z", 0)],
            &[("2024-01-01T00:00:04Z", 2)],
        ],
        &["2024-01-01T00:00:05Z", "2024-01-01T00:00:06Z", "2024-01-01T00:00:08Z"]
    )]
    #[case::weeks_under_months(
        &[(1, BarAggregation::Week), (1, BarAggregation::Month)],
        "2024-01-16T00:00:00Z",
        "2024-02-01T00:00:00Z",
        &[
            &[("2024-01-22T00:00:00Z", 2), ("2024-01-29T00:00:00Z", 0)][..],
            &[("2024-02-01T00:00:00Z", 2)],
        ],
        &["2024-02-05T00:00:00Z", "2024-03-01T00:00:00Z"]
    )]
    #[case::months_under_skipped_two_months(
        &[(1, BarAggregation::Month), (2, BarAggregation::Month)],
        "2024-01-15T00:00:00Z",
        "2024-05-01T00:00:00Z",
        &[
            &[
                ("2024-02-01T00:00:00Z", 2),
                ("2024-03-01T00:00:00Z", 0),
                ("2024-04-01T00:00:00Z", 0),
                ("2024-05-01T00:00:00Z", 0),
            ][..],
            &[("2024-03-01T00:00:00Z", 2), ("2024-05-01T00:00:00Z", 0)],
        ],
        &["2024-06-01T00:00:00Z", "2024-07-01T00:00:00Z"]
    )]
    #[case::months_under_year(
        &[(1, BarAggregation::Month), (1, BarAggregation::Year)],
        "2024-10-15T00:00:00Z",
        "2025-01-01T00:00:00Z",
        &[
            &[
                ("2024-11-01T00:00:00Z", 2),
                ("2024-12-01T00:00:00Z", 0),
                ("2025-01-01T00:00:00Z", 0),
            ][..],
            &[("2025-01-01T00:00:00Z", 2)],
        ],
        &["2025-02-01T00:00:00Z", "2026-01-01T00:00:00Z"]
    )]
    fn test_time_bar_chain_closes_overdue_source_intervals(
        equity_aapl: Equity,
        #[case] specs: &[(usize, BarAggregation)],
        #[case] start: &str,
        #[case] event: &str,
        #[case] expected: &[&[(&str, u64)]],
        #[case] next_closes: &[&str],
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(utc_nanos(start));
        let chain = start_time_bar_chain(&instrument, specs, &clock);
        let price = Price::from("100.00");
        chain[0]
            .0
            .borrow_mut()
            .update(price, Quantity::from(2), utc_nanos(start));
        let event = utc_nanos(event);
        let events = clock.borrow_mut().advance_time(event, true);
        let mut handlers = clock.borrow().match_handlers(events);
        let target_timer = format!(
            "{TIME_BAR_TIMER_PREFIX}{}",
            chain[chain.len() - 1].0.borrow().bar_type()
        );

        let position = handlers
            .iter()
            .position(|handler| {
                handler.event.ts_event == event && handler.event.name.as_str() == target_timer
            })
            .unwrap();

        let expected: Vec<Vec<Bar>> = chain
            .iter()
            .zip(expected)
            .map(|((aggregator, _), bars)| {
                let bar_type = aggregator.borrow().bar_type();
                bars.iter()
                    .map(|(ts, volume)| {
                        let ts = utc_nanos(ts);
                        let volume = Quantity::from(*volume);
                        Bar::new(bar_type, price, price, price, price, volume, ts, ts)
                    })
                    .collect()
            })
            .collect();

        let published =
            || -> Vec<Vec<Bar>> { chain.iter().map(|(_, bars)| bars.lock().clone()).collect() };

        handlers.remove(position).run();

        assert_eq!(published(), expected);

        for handler in handlers {
            handler.run();
        }

        assert_eq!(published(), expected);

        let pending: Vec<_> = chain
            .iter()
            .map(|(aggregator, _)| {
                aggregator
                    .borrow()
                    .as_any()
                    .downcast_ref::<TimeBarAggregator>()
                    .unwrap()
                    .next_close()
            })
            .collect();

        let next_closes: Vec<_> = next_closes.iter().map(|ts| Some(utc_nanos(ts))).collect();
        assert_eq!(pending, next_closes);
    }

    #[rstest]
    fn test_time_bar_forming_keeps_pending_calendar_close(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(JAN_15_2024));
        let (rc, bars) =
            start_time_bar_aggregator(&instrument, spec, &clock, true, BarIntervalType::LeftOpen);
        let bar_type = rc.borrow().bar_type();
        let open = UnixNanos::from("2024-01-01T00:00:00Z".parse::<jiff::Timestamp>().unwrap());
        let close = UnixNanos::from(FEB_01_2024);
        let next_close = UnixNanos::from(MAR_01_2024);
        let price = Price::from("100.00");
        let last = Price::from("101.00");
        let size = Quantity::from(1);
        rc.borrow_mut()
            .update(price, size, UnixNanos::from(JAN_20_2024));
        let events = clock.borrow_mut().advance_time(close, true);
        let [timer]: [_; 1] = clock.borrow().match_handlers(events).try_into().unwrap();
        let timer_name = format!("{TIME_BAR_TIMER_PREFIX}{bar_type}");
        assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(next_close));

        rc.borrow_mut().update(last, size, close);

        let expected = Bar::new(
            bar_type,
            price,
            last,
            price,
            last,
            Quantity::from(2),
            open,
            close,
        );

        {
            let aggregator = rc.borrow();
            let aggregator = aggregator
                .as_any()
                .downcast_ref::<TimeBarAggregator>()
                .unwrap();
            assert_eq!(aggregator.next_close(), Some(close));
            assert_eq!(aggregator.bar_forming(), Some(expected));
        }

        timer.run();
        assert_eq!(*bars.lock(), [expected]);
    }

    #[rstest]
    fn test_time_bar_calendar_live_start_continues_after_warmup_close(
        #[values(false, true)] build_with_no_updates: bool,
        #[values(false, true)] skip_first_non_full_bar: bool,
    ) {
        let close = UnixNanos::from(FEB_01_2024);
        let next_close = UnixNanos::from(MAR_01_2024);
        let (rc, bars) = month_from_external_days(
            Rc::new(RefCell::new(VirtualClock::new())),
            build_with_no_updates,
            skip_first_non_full_bar,
        );
        let clock = start_live_after_warmup(
            &rc,
            &bars,
            &[("100.00", UnixNanos::from(JAN_20_2024)), ("101.00", close)],
            close,
        );
        advance_and_fire(&clock, close);
        let started_close = rc
            .borrow()
            .as_any()
            .downcast_ref::<TimeBarAggregator>()
            .unwrap()
            .next_close();
        update_external_day(&rc, "102.00", close + DurationNanos::from_days(1));
        update_external_day(&rc, "103.00", next_close);
        advance_and_fire(&clock, next_close);

        let mut expected = vec![external_month("102.00", "103.00", 4, next_close)];
        if !skip_first_non_full_bar {
            expected.insert(0, external_month("100.00", "101.00", 4, close));
        }

        assert_eq!(started_close, Some(next_close));
        assert_eq!(*bars.lock(), expected);
        let timer_name = format!("{TIME_BAR_TIMER_PREFIX}{}", rc.borrow().bar_type());
        assert_eq!(
            clock.borrow().next_time_ns(&timer_name),
            Some(UnixNanos::from(APR_01_2024))
        );
    }

    #[rstest]
    fn test_time_bar_boundary_tick_rejects_obsolete_calendar_callback(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), spec, AggregationSource::Internal);
        let start = UnixNanos::from(JAN_15_2024);
        let close = UnixNanos::from("2024-02-01T00:00:00Z".parse::<jiff::Timestamp>().unwrap());
        let next_close =
            UnixNanos::from("2024-03-01T00:00:00Z".parse::<jiff::Timestamp>().unwrap());
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(start);
        let (bars, record) = recording_handler();

        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            false,
            true,
            BarIntervalType::RightOpen,
            None,
            TimeZone::UTC,
            0,
            false,
        );

        let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
        let rc = Rc::new(RefCell::new(boxed));
        rc.borrow_mut().set_is_running(true);
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        let first = Price::from("100.00");
        let boundary = Price::from("101.00");
        let size = Quantity::from(1);
        rc.borrow_mut().update(first, size, start);
        let events = clock.borrow_mut().advance_time(close, true);
        let [timer]: [_; 1] = clock.borrow().match_handlers(events).try_into().unwrap();
        let timer_name = format!("{TIME_BAR_TIMER_PREFIX}{bar_type}");

        assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(next_close));
        assert!(
            rc.borrow()
                .as_any()
                .downcast_ref::<TimeBarAggregator>()
                .unwrap()
                .closes_before_data(close, &timer.callback, &|_| false)
        );

        rc.borrow_mut().update(boundary, size, close);
        let first_bar = Bar::new(bar_type, first, first, first, first, size, close, close);
        assert_eq!(*bars.lock(), [first_bar]);
        timer.run();
        assert_eq!(*bars.lock(), [first_bar]);
        assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(next_close));
        advance_and_fire(&clock, next_close);

        let expected = [
            Bar::new(bar_type, first, first, first, first, size, close, close),
            Bar::new(
                bar_type, boundary, boundary, boundary, boundary, size, next_close, next_close,
            ),
        ];

        assert_eq!(*bars.lock(), expected);
    }

    #[rstest]
    fn test_renko_brick_preserves_subprecision_increment(audusd_sim: CurrencyPair) {
        let bar_type = BarType::new(
            audusd_sim.id(),
            BarSpecification::new(2, BarAggregation::Renko, PriceType::Last),
            AggregationSource::Internal,
        );

        let mut increment = Price::from("0.015");
        increment.precision = 2;

        let aggregator = RenkoBarAggregator::new(bar_type, 2, 0, increment, |_| {});
        assert_eq!(aggregator.brick_size, Price::from("0.03"));
    }

    #[rstest]
    fn test_renko_bar_aggregator_initialization(
        audusd_sim: CurrencyPair,
        #[values(5, 10, 20)] step: usize,
    ) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(step, BarAggregation::Renko, PriceType::Mid);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);

        let aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            |_| {},
        );

        assert_eq!(aggregator.bar_type(), bar_type);
        assert!(!aggregator.is_running());
        let expected_brick_size = Price::from_decimal_dp(
            instrument.price_increment() * Decimal::from(step),
            instrument.price_precision(),
        )
        .unwrap();
        assert_eq!(aggregator.brick_size, expected_brick_size);
    }

    #[rstest]
    #[case::partial("0.1", "0.6", Decimal::new(2, 1), vec![])]
    #[case::neutral("0.2", "0.7", Decimal::ZERO, vec![])]
    #[case::reversal("0.3", "0.8", Decimal::new(-3, 1), vec![])]
    #[case::split("1.0", "0.2", Decimal::new(-6, 1), vec!["1.0", "0.3"])]
    fn test_value_imbalance_opposing_trade_preserves_ideal_notional(
        #[case] sell_size: &str,
        #[case] pending: &str,
        #[case] imbalance: Decimal,
        #[case] emitted: Vec<&str>,
    ) {
        let instrument_id = InstrumentId::from("AAPL.XNAS");

        let bar_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::ValueImbalance, PriceType::Last),
            AggregationSource::Internal,
        );

        let (handler, record) = recording_handler();
        let mut aggregator = ValueImbalanceBarAggregator::new(bar_type, 2, 1, record);

        let buy = TradeTick {
            instrument_id,
            price: Price::from("1.00"),
            size: Quantity::from("0.5"),
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };

        let sell = TradeTick {
            price: Price::from("3.00"),
            size: Quantity::from(sell_size),
            aggressor_side: AggressorSide::Sell,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
            ..buy
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(sell);

        let expected: Vec<Bar> = emitted
            .iter()
            .enumerate()
            .map(|(index, volume)| {
                let open = if index == 0 { buy.price } else { sell.price };
                let volume = Quantity::from(*volume);

                Bar::new(
                    bar_type,
                    open,
                    sell.price,
                    open,
                    sell.price,
                    volume,
                    sell.ts_init,
                    sell.ts_init,
                )
            })
            .collect();

        assert_eq!(*handler.lock(), expected);
        assert_eq!(aggregator.core.builder.volume, Quantity::from(pending));
        assert_eq!(aggregator.imbalance_value, imbalance);
    }

    #[rstest]
    #[case("10.03", "10.07", Price::from("10.00"), Price::from("10.10"))]
    #[case("-10.07", "-10.03", Price::from("-10.10"), Price::from("-10.00"))]
    #[case("0.15", "0.15", Price::from("0.15"), Price::from("0.15"))]
    #[case("-0.15", "0.35", Price::from("-0.15"), Price::from("0.35"))]
    #[case("0", "0", Price::from("0.00"), Price::from("0.00"))]
    fn test_fixed_tick_scheme_rounder_rounds_bid_and_ask_outward(
        #[case] raw_bid: &str,
        #[case] raw_ask: &str,
        #[case] expected_bid: Price,
        #[case] expected_ask: Price,
    ) {
        let rounder = FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap();

        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let raw_bid = i128::from(Price::from(raw_bid).raw());
        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let raw_ask = i128::from(Price::from(raw_ask).raw());
        let (bid, ask) = rounder.round_prices(raw_bid, raw_ask, 2).unwrap();

        assert_eq!(bid, expected_bid);
        assert_eq!(ask, expected_ask);
    }

    #[rstest]
    #[case(
        Price::from("9000000000.000000001"),
        "-1",
        Price::from("-9000000000.000000001"),
        Price::from("0.000000000")
    )]
    #[case(
        Price::from("4000000000.000000001"),
        "-4000000001",
        Price::from("-8000000000.000000002"),
        Price::from("-4000000000.000000001")
    )]
    #[case(
        Price::from("0.000000001"),
        "-9000000000.000000001",
        Price::from("-9000000000.000000001"),
        Price::from("-9000000000.000000001")
    )]
    fn test_fixed_tick_scheme_rounder_preserves_exact_negative_prices(
        #[case] tick: Price,
        #[case] raw: &str,
        #[case] expected_bid: Price,
        #[case] expected_ask: Price,
    ) {
        let rounder = FixedTickSchemeRounder::new(tick, tick.precision).unwrap();

        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let raw = i128::from(Price::from(raw).raw());
        let (bid, ask) = rounder.round_prices(raw, raw, tick.precision).unwrap();

        assert_eq!(bid, expected_bid);
        assert_eq!(ask, expected_ask);
        assert_eq!(bid.precision, expected_bid.precision);
        assert_eq!(ask.precision, expected_ask.precision);
    }

    #[rstest]
    fn test_fixed_tick_scheme_rounder_rejects_incompatible_precision() {
        assert!(FixedTickSchemeRounder::new(Price::from("0.05"), 0).is_err());
    }

    #[rstest]
    fn test_fixed_tick_scheme_rounder_rejects_unrepresentable_price() {
        let rounder = FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap();
        assert!(rounder.round_prices(i128::MAX, i128::MAX, 2).is_err());
    }

    #[rstest]
    #[case(2, 0, true)]
    #[cfg_attr(feature = "defi", case(16, 16, true))]
    #[cfg_attr(feature = "defi", case(17, 16, false))]
    #[cfg_attr(feature = "defi", case(16, 17, false))]
    #[cfg_attr(feature = "defi", case(18, 16, false))]
    #[cfg_attr(feature = "defi", case(16, 18, false))]
    fn test_spread_quote_quote_driven_emits_when_all_legs_received(
        equity_aapl: Equity,
        #[case] price_precision: u8,
        #[case] size_precision: u8,
        #[case] supported: bool,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let leg1 = instrument.id();
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            true,
            instrument.price_precision(),
            0,
            Box::new(record),
            clock,
            false,
            None,
            0,
            false,
            60,
            None,
            None,
        );

        let ts = UnixNanos::from(1_000_000_000);
        let bid = Price::from_decimal_dp(100.into(), price_precision).unwrap();
        let ask = Price::from_decimal_dp(Decimal::new(10_010, 2), price_precision).unwrap();
        let size = Quantity::from_decimal_dp(10.into(), size_precision).unwrap();
        let leg1_quote = QuoteTick::new(leg1, bid, ask, size, size, ts, ts);
        agg.handle_quote_tick(leg1_quote);
        assert_eq!(handler.lock().len(), 0);

        agg.handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("99.00"),
            Price::from("99.10"),
            Quantity::from(10),
            Quantity::from(10),
            ts,
            ts,
        ));

        if !supported {
            assert!(handler.lock().is_empty());
            assert!(!agg.has_update);
            agg.handle_quote_tick(QuoteTick {
                bid_price: Price::from("100.00"),
                ask_price: Price::from("100.10"),
                bid_size: Quantity::from(10),
                ask_size: Quantity::from(10),
                ..leg1_quote
            });
        }

        let quotes = handler.lock();
        assert_eq!(quotes.len(), 1);
        assert_eq!(quotes[0].instrument_id, spread_id);
        assert_eq!(quotes[0].bid_price, Price::from("0.90"));
        assert_eq!(quotes[0].ask_price, Price::from("1.10"));
        assert_eq!(quotes[0].bid_size, Quantity::from(10));
        assert_eq!(quotes[0].ask_size, Quantity::from(10));
    }

    #[cfg(feature = "defi")]
    #[rstest]
    #[case(16, 16, true)]
    #[case(17, 16, false)]
    #[case(18, 16, false)]
    #[case(16, 17, false)]
    #[case(16, 18, false)]
    fn test_spread_quote_rejects_unsupported_float_output(
        #[case] price_precision: u8,
        #[case] size_precision: u8,
        #[case] supported: bool,
    ) {
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let leg_a = InstrumentId::from("AAPL.XNAS");
        let leg_b = InstrumentId::from("MSFT.XNAS");
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut aggregator = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg_a, 1), (leg_b, -1)],
            true,
            price_precision,
            size_precision,
            Box::new(record),
            clock,
            false,
            None,
            0,
            false,
            60,
            None,
            None,
        );

        let size = Quantity::from(10);

        for (id, bid, ask) in [(leg_a, "100.00", "100.25"), (leg_b, "99.00", "99.25")] {
            let bid = Price::from(bid);
            let ask = Price::from(ask);
            let ts = UnixNanos::from(1);
            let tick = QuoteTick::new(id, bid, ask, size, size, ts, ts);
            aggregator.handle_quote_tick(tick);
        }

        let quotes = handler.lock();

        if supported {
            assert_eq!(quotes.len(), 1);
            let quote = &quotes[0];
            assert_eq!(quote.bid_price, Price::from("0.7500000000000000"));
            assert_eq!(quote.ask_price, Price::from("1.2500000000000000"));
            assert_eq!(quote.bid_size, Quantity::from("10.0000000000000000"));
            assert_eq!(quote.ask_size, Quantity::from("10.0000000000000000"));
            assert_eq!(quote.bid_price.precision, price_precision);
            assert_eq!(quote.bid_size.precision, size_precision);
        } else {
            assert!(quotes.is_empty());
        }

        assert!(!aggregator.has_update);
    }

    #[rstest]
    #[case::unlimited(None, true)]
    #[case::limited(Some(500), false)]
    fn test_spread_quote_waits_for_fresh_leg_quotes(
        #[case] max_age: Option<u64>,
        #[case] publishes_stale: bool,
    ) {
        let leg_a = InstrumentId::from("AAPL.XNAS");
        let leg_b = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg_a, 1), (leg_b, -1)],
            true,
            2,
            0,
            Box::new(record),
            clock,
            false,
            None,
            0,
            true,
            60,
            None,
            None,
        );

        if max_age.is_some() {
            agg.set_max_quote_age_ns(max_age);
        }

        let quote = |id, bid: &str, ask: &str, bid_size, ask_size, ts| {
            QuoteTick::new(
                id,
                Price::from(bid),
                Price::from(ask),
                Quantity::from(bid_size),
                Quantity::from(ask_size),
                UnixNanos::from(ts),
                UnixNanos::from(ts),
            )
        };

        agg.handle_quote_tick(quote(leg_a, "10.00", "10.20", 8_u64, 11_u64, 1_000_u64));
        agg.handle_quote_tick(quote(leg_b, "11.00", "11.20", 7, 9, 2_000));
        let pending_after_stale_leg = agg.has_update;
        let quotes_after_stale_leg = handler.lock().clone();
        agg.handle_quote_tick(quote(leg_a, "10.10", "10.30", 8, 11, 2_100));

        let mut expected = Vec::new();
        if publishes_stale {
            expected.push(quote(spread_id, "-1.20", "-0.80", 8, 7, 2_000));
        }

        assert_eq!(quotes_after_stale_leg, expected);
        assert_eq!(pending_after_stale_leg, !publishes_stale);
        expected.push(quote(spread_id, "-1.10", "-0.70", 8, 7, 2_100));
        assert_eq!(*handler.lock(), expected);
        assert!(!agg.has_update);
    }

    #[rstest]
    #[case::at_limit(Some(500), 1_000, 1_000, 1_500, true)]
    #[case::past_limit(Some(500), 1_000, 1_000, 1_501, false)]
    #[case::zero_matching(Some(0), 1_000, 1_000, 1_000, true)]
    #[case::zero_past(Some(0), 1_000, 1_000, 1_001, false)]
    #[case::zero_future(Some(0), 1_001, 1_001, 1_000, true)]
    #[case::unlimited_future(None, 1_001, 1_001, 1_000, true)]
    #[case::old_event_recent_init(Some(500), 1, 1_000, 1_500, true)]
    #[case::recent_event_old_init(Some(500), 1_500, 1_000, 1_501, false)]
    fn test_spread_quote_max_age_boundaries(
        #[case] max_age: Option<u64>,
        #[case] ts_event_a: u64,
        #[case] ts_init_a: u64,
        #[case] ts_b: u64,
        #[case] eligible: bool,
    ) {
        let leg_a = InstrumentId::from("AAPL.XNAS");
        let leg_b = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg_a, 1), (leg_b, -1)],
            true,
            2,
            0,
            Box::new(record),
            clock,
            false,
            None,
            0,
            true,
            60,
            None,
            None,
        );

        if max_age.is_some() {
            agg.set_max_quote_age_ns(max_age);
        }

        agg.handle_quote_tick(QuoteTick::new(
            leg_a,
            Price::from("10.00"),
            Price::from("10.20"),
            Quantity::from(8),
            Quantity::from(11),
            ts_event_a.into(),
            ts_init_a.into(),
        ));
        agg.handle_quote_tick(QuoteTick::new(
            leg_b,
            Price::from("11.00"),
            Price::from("11.20"),
            Quantity::from(7),
            Quantity::from(9),
            ts_b.into(),
            ts_b.into(),
        ));

        let expected = if eligible {
            vec![QuoteTick::new(
                spread_id,
                Price::from("-1.20"),
                Price::from("-0.80"),
                Quantity::from(8),
                Quantity::from(7),
                ts_b.into(),
                ts_b.into(),
            )]
        } else {
            Vec::new()
        };

        assert_eq!(*handler.lock(), expected);
        assert_eq!(agg.has_update, !eligible);
    }

    #[rstest]
    fn test_spread_quote_timer_retries_stale_legs() {
        let leg_a = InstrumentId::from("AAPL.XNAS");
        let leg_b = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg_a, 1), (leg_b, -1)],
            true,
            2,
            0,
            Box::new(record),
            clock,
            false,
            Some(1),
            0,
            true,
            60,
            None,
            None,
        );

        agg.set_max_quote_age_ns(Some(2_000_000_000));

        let quote = |id, bid: &str, ask: &str, bid_size, ask_size, ts: u64| {
            QuoteTick::new(
                id,
                Price::from(bid),
                Price::from(ask),
                Quantity::from(bid_size),
                Quantity::from(ask_size),
                ts.into(),
                ts.into(),
            )
        };

        agg.handle_quote_tick(quote(leg_a, "10.00", "10.20", 8_u64, 11_u64, 1));
        agg.handle_quote_tick(quote(leg_b, "11.00", "11.20", 7, 9, 3_000_000_000));
        agg.on_timer_fire(3_000_000_000_u64.into());
        let quotes_after_stale_leg = handler.lock().clone();
        let pending_after_stale_leg = agg.has_update;

        agg.handle_quote_tick(quote(leg_a, "10.10", "10.30", 8, 11, 4_000_000_000));
        agg.on_timer_fire(4_000_000_000_u64.into());
        let quotes_after_recovery = handler.lock().clone();

        // Both legs are still within the age limit at the next timer.
        agg.on_timer_fire(5_000_000_000_u64.into());

        let expected = vec![quote(spread_id, "-1.10", "-0.70", 8, 7, 4_000_000_000)];
        assert!(quotes_after_stale_leg.is_empty());
        assert!(pending_after_stale_leg);
        assert_eq!(quotes_after_recovery, expected);
        assert_eq!(*handler.lock(), expected);
        assert!(!agg.has_update);
    }

    #[cfg(feature = "high-precision")]
    #[rstest]
    #[case(1)]
    #[case(-1)]
    fn test_net_price_sum_reconstructs_opposite_signed_remainder(#[case] sign: i64) {
        let mut sum = NetPriceSum::default();
        for (price, ratio) in [
            ("10000000000000", 1_701_411_834),
            ("1", 6_046_923_173_169),
            ("0.5", -1),
        ] {
            sum.add(Price::from(price).raw(), sign * ratio).unwrap();
        }

        let scale = NetPriceSum::SCALE;
        let expected = (i128::MAX / scale) * scale + scale / 2;
        assert_eq!(sum.raw(), Some(expected * i128::from(sign)));
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn test_spread_quote_rejects_unrepresentable_net_price(#[case] use_rounder: bool) {
        struct SpreadLogCapture;

        impl log::Log for SpreadLogCapture {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                metadata.target() == "nautilus_data::aggregation"
            }

            fn log(&self, record: &log::Record<'_>) {
                if self.enabled(record.metadata()) {
                    let message = record.args().to_string();
                    if message.contains("ERROR-SPREAD.XNAS") {
                        SPREAD_LOGS.with_borrow_mut(|logs| logs.push((record.level(), message)));
                    }
                }
            }

            fn flush(&self) {}
        }

        thread_local! {
            static SPREAD_LOGS: RefCell<Vec<(log::Level, String)>> = const { RefCell::new(Vec::new()) };
        }
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            log::set_logger(&SpreadLogCapture).unwrap();
            log::set_max_level(log::LevelFilter::Info);
        });

        SPREAD_LOGS.with_borrow_mut(Vec::clear);

        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("ERROR-SPREAD.XNAS");
        let legs = [(leg1, 2), (leg2, 1)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let rounder = use_rounder.then(|| {
            Box::new(FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap())
                as Box<dyn SpreadPriceRounder>
        });

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            true,
            2,
            0,
            Box::new(record),
            clock,
            false,
            None,
            0,
            true,
            60,
            None,
            rounder,
        );

        let ts = UnixNanos::from(1_000_000_000);
        let size = Quantity::from(100);
        let price = Price::max(2);
        agg.handle_quote_tick(QuoteTick::new(leg1, price, price, size, size, ts, ts));
        let price = Price::from("0.10");
        agg.handle_quote_tick(QuoteTick::new(leg2, price, price, size, size, ts, ts));
        agg.handle_quote_tick(QuoteTick::new(leg2, price, price, size, size, ts, ts));
        assert!(handler.lock().is_empty());
        let reason_a = "spread price exceeds price range";
        assert_eq!(agg.quote_build_error.as_deref(), Some(reason_a));

        let mut invalid_price = price;
        invalid_price.precision = 255;
        let reason_b = format!(
            "invalid precision for leg {leg1}: Fixed-point precision 255 exceeds maximum float precision 16"
        );
        let invalid = QuoteTick::new(leg1, invalid_price, invalid_price, size, size, ts, ts);
        agg.handle_quote_tick(invalid);
        agg.handle_quote_tick(invalid);
        assert_eq!(agg.quote_build_error.as_deref(), Some(reason_b.as_str()));

        agg.handle_quote_tick(QuoteTick::new(leg1, price, price, size, size, ts, ts));

        let expected = QuoteTick::new(
            spread_id,
            Price::from("0.30"),
            Price::from("0.30"),
            Quantity::from(50),
            Quantity::from(50),
            ts,
            ts,
        );

        assert_eq!(*handler.lock(), vec![expected]);
        assert!(agg.quote_build_error.is_none());
        let messages = SPREAD_LOGS.with_borrow_mut(std::mem::take);
        assert_eq!(
            messages,
            vec![
                (
                    log::Level::Warn,
                    format!("Cannot build spread quote for {spread_id}: {reason_a}")
                ),
                (
                    log::Level::Warn,
                    format!("Cannot build spread quote for {spread_id}: {reason_b}")
                ),
                (
                    log::Level::Info,
                    format!("Recovered spread quote construction for {spread_id}")
                ),
            ]
        );
    }

    #[rstest]
    #[case(0.15, "0.15", "0.15", "0.15", "0.15")]
    #[case(1.07, "1.07", "1.07", "1.05", "1.10")]
    #[case(-22.39, "-22.39", "-22.39", "-22.40", "-22.35")]
    #[case(1.0_f64.next_down(), "0.99", "1.00", "0.95", "1.00")]
    #[case(1.0_f64.next_up(), "1.00", "1.01", "1.00", "1.05")]
    #[case((-1.0_f64).next_down(), "-1.01", "-1.00", "-1.05", "-1.00")]
    #[case((-1.0_f64).next_up(), "-1.00", "-0.99", "-1.00", "-0.95")]
    #[case(1.0, "1.00", "1.00", "1.00", "1.00")]
    #[case(0.0, "0.00", "0.00", "0.00", "0.00")]
    #[case(1e-30, "0.00", "0.01", "0.00", "0.05")]
    #[case(-1e-30, "-0.01", "0.00", "-0.05", "0.00")]
    #[case(0.1 + 0.2, "0.30", "0.31", "0.30", "0.35")]
    #[case(-0.1 - 0.2, "-0.31", "-0.30", "-0.35", "-0.30")]
    fn test_vega_price_rounds_outward(
        #[case] value: f64,
        #[case] precision_bid: &str,
        #[case] precision_ask: &str,
        #[case] tick_bid: &str,
        #[case] tick_ask: &str,
    ) {
        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let (bid, ask) = (
            i128::from(price_limit_raw(OrderSide::Buy, value, 2).unwrap()),
            i128::from(price_limit_raw(OrderSide::Sell, value, 2).unwrap()),
        );

        let step = 10_i128.pow(u32::from(FIXED_PRECISION - 2));

        let precision_prices = (
            round_raw_spread_price(bid, step, 2, OrderSide::Buy).unwrap(),
            round_raw_spread_price(ask, step, 2, OrderSide::Sell).unwrap(),
        );

        let rounder = FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap();
        let tick_prices = rounder.round_prices(bid, ask, 2).unwrap();

        assert_eq!(
            precision_prices,
            (Price::from(precision_bid), Price::from(precision_ask))
        );
        assert_eq!(tick_prices, (Price::from(tick_bid), Price::from(tick_ask)));
    }

    #[rstest]
    #[case::upper(Price::max(0), Price::from("-1"), false)]
    #[case::lower(Price::min(0), Price::from("1"), true)]
    fn test_spread_quote_vega_width_at_price_bounds(
        #[case] limit: Price,
        #[case] offset: Price,
        #[case] can_widen: bool,
        #[values(false, true)] use_rounder: bool,
    ) {
        let leg1 = InstrumentId::from("CALL.XNAS");
        let leg2 = InstrumentId::from("PUT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut provider = MapVegaProvider::new();
        provider.insert(leg1, 1.0);
        provider.insert(leg2, 1.0);

        let rounder = use_rounder.then(|| {
            Box::new(FixedTickSchemeRounder::new(Price::from("1"), 0).unwrap())
                as Box<dyn SpreadPriceRounder>
        });

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            false,
            0,
            0,
            Box::new(record),
            clock,
            false,
            None,
            0,
            false,
            60,
            Some(Box::new(provider)),
            rounder,
        );

        let ts = UnixNanos::from(1);
        let size = Quantity::from(100);
        let inner = limit
            .checked_add(offset)
            .unwrap()
            .checked_add(offset)
            .unwrap();
        let bid = std::cmp::min(limit, inner);
        let ask = std::cmp::max(limit, inner);
        agg.handle_quote_tick(QuoteTick::new(leg1, bid, ask, size, size, ts, ts));
        let quote = QuoteTick::new(leg2, offset, offset, size, size, ts, ts);
        agg.handle_quote_tick(quote);
        agg.handle_quote_tick(quote);

        if can_widen {
            let expected = QuoteTick::new(
                spread_id,
                limit,
                limit.checked_add(Price::from("1")).unwrap(),
                size,
                size,
                ts,
                ts,
            );

            assert_eq!(*handler.lock(), vec![expected, expected]);
            assert!(agg.quote_build_error.is_none());
        } else {
            assert!(handler.lock().is_empty());
            assert_eq!(
                agg.quote_build_error.as_deref(),
                Some("spread price exceeds price range")
            );
        }

        assert_eq!(agg.vega_pricing_timeout_deadline, UnixNanos::default());
    }

    #[rstest]
    #[case::positive(false, 1, (1.0_f64.next_up(), 1.0), Some(("1.00", "1.01")))]
    #[case::positive_tick(true, 1, (1.0_f64.next_up(), 1.0), Some(("1.00", "1.05")))]
    #[case::negative(false, -1, (1.0_f64.next_up(), 1.0), Some(("-1.00", "-0.99")))]
    #[case::negative_tick(true, -1, (1.0_f64.next_up(), 1.0), Some(("-1.00", "-0.95")))]
    #[case::finite_raw_overflow(false, 1, (1e-20, 1e20), None)]
    #[case::finite_model_overflow(true, 1, (1e-20, 1e-1), None)]
    #[case::nonfinite(false, 1, (f64::NAN, 1.0), Some(("-1.00", "3.00")))]
    #[case::nonfinite_tick(true, 1, (f64::INFINITY, 1.0), Some(("-1.00", "3.00")))]
    fn test_spread_quote_vega_boundary_and_range(
        #[case] use_rounder: bool,
        #[case] ratio: i64,
        #[case] vegas: (f64, f64),
        #[case] expected: Option<(&str, &str)>,
    ) {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = [(leg1, ratio), (leg2, -ratio)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut provider = MapVegaProvider::new();
        provider.insert(leg1, vegas.0);
        provider.insert(leg2, vegas.1);

        let rounder = use_rounder.then(|| {
            Box::new(FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap())
                as Box<dyn SpreadPriceRounder>
        });

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            false,
            2,
            0,
            Box::new(record),
            clock,
            false,
            None,
            0,
            false,
            60,
            Some(Box::new(provider)),
            rounder,
        );

        let ts = UnixNanos::from(1_000_000_000);
        let size = Quantity::from(100);

        for (leg, bid, ask) in [(leg1, "1.00", "3.00"), (leg2, "0.00", "2.00")] {
            let bid = Price::from(bid);
            let ask = Price::from(ask);
            agg.handle_quote_tick(QuoteTick::new(leg, bid, ask, size, size, ts, ts));
        }

        let expected = expected.map(|(bid, ask)| {
            QuoteTick::new(
                spread_id,
                Price::from(bid),
                Price::from(ask),
                size,
                size,
                ts,
                ts,
            )
        });

        assert_eq!(handler.lock().as_slice(), expected.as_slice());
        assert_eq!(agg.quote_build_error.is_some(), expected.is_none());

        let expected_deadline = if vegas.0.is_finite() && vegas.1.is_finite() {
            UnixNanos::default()
        } else {
            UnixNanos::from(61_000_000_000)
        };

        assert_eq!(agg.vega_pricing_timeout_deadline, expected_deadline);
    }

    #[rstest]
    #[case::bid_side(true)]
    #[case::ask_side(false)]
    fn test_spread_quote_rejects_undefined_leg_size(#[case] bid_undefined: bool) {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, 1)],
            true,
            2,
            0,
            Box::new(record),
            Rc::new(RefCell::new(VirtualClock::new())),
            false,
            None,
            0,
            true,
            60,
            None,
            None,
        );

        let ts = UnixNanos::from(1);
        let price = Price::from("1.00");
        let size = Quantity::from(5);
        let undefined = Quantity::from_raw(QUANTITY_UNDEF, 0);
        let (bid_size, ask_size) = if bid_undefined {
            (undefined, size)
        } else {
            (size, undefined)
        };

        for leg in [leg1, leg2] {
            agg.handle_quote_tick(QuoteTick::new(
                leg, price, price, bid_size, ask_size, ts, ts,
            ));
        }

        assert!(handler.lock().is_empty());
        assert_eq!(
            agg.quote_build_error.as_deref(),
            Some(format!("undefined size for leg {leg1}").as_str())
        );
    }

    #[rstest]
    #[case(true, "spread rounder returned incorrect price precision")]
    #[case(false, "custom rounder rejected price")]
    fn test_spread_quote_rejects_invalid_rounder_output(
        #[case] wrong_precision: bool,
        #[case] expected_error: &str,
    ) {
        struct InvalidRounder(bool);

        impl SpreadPriceRounder for InvalidRounder {
            fn round_prices(&self, _: i128, _: i128, _: u8) -> anyhow::Result<(Price, Price)> {
                if self.0 {
                    Ok((Price::from("0.990"), Price::from("1.010")))
                } else {
                    anyhow::bail!("custom rounder rejected price");
                }
            }
        }

        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            true,
            2,
            0,
            Box::new(record),
            clock,
            false,
            None,
            0,
            true,
            60,
            None,
            Some(Box::new(InvalidRounder(wrong_precision))),
        );

        let ts = UnixNanos::from(1);
        let size = Quantity::from(1);

        for leg in [leg1, leg2] {
            agg.handle_quote_tick(QuoteTick::new(
                leg,
                Price::from("1.00"),
                Price::from("1.00"),
                size,
                size,
                ts,
                ts,
            ));
        }

        assert!(handler.lock().is_empty());
        assert_eq!(agg.quote_build_error.as_deref(), Some(expected_error));
    }

    #[rstest]
    fn test_spread_significant_figures_rejects_out_of_range_instead_of_crossing_zero() {
        let rounder = TickSchemePriceRounder::new(&TickScheme::SignificantFigures, 2).unwrap();
        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let outside = i128::from(PRICE_RAW_MAX) + NetPriceSum::SCALE;

        assert!(rounder.round_prices(outside, 0, 2).is_err());
        assert!(rounder.round_prices(0, -outside, 2).is_err());
    }

    #[cfg(feature = "high-precision")]
    #[rstest]
    fn test_spread_tiered_rejects_expanded_tick_above_price_max() {
        let max = PRICE_MAX;
        let scheme = TieredTickScheme::new(&[(max - 1.0, f64::INFINITY, 1.0)], 5, 2).unwrap();
        let rounder = TickSchemePriceRounder::new(&TickScheme::Tiered(scheme), 5).unwrap();

        assert!(
            rounder
                .round_prices(PRICE_RAW_MAX, PRICE_RAW_MAX, 5)
                .is_err()
        );
    }

    #[cfg(feature = "high-precision")]
    #[rstest]
    fn test_registered_spread_rounder_preserves_raw_ticks_beyond_decimal_mantissa() {
        let raw = 10_i128.pow(29);
        let ticks = [1, 3, 5].map(|offset| Price::from_raw(raw + offset, FIXED_PRECISION));
        let scheme = TieredTickScheme::from_ticks(ticks.to_vec(), FIXED_PRECISION).unwrap();
        let rounder =
            TickSchemePriceRounder::new(&TickScheme::Tiered(scheme), FIXED_PRECISION).unwrap();

        assert_eq!(
            rounder
                .round_prices(raw + 2, raw + 4, FIXED_PRECISION)
                .unwrap(),
            (ticks[0], ticks[2])
        );
        assert_eq!(
            rounder
                .round_prices(raw + 3, raw + 3, FIXED_PRECISION)
                .unwrap(),
            (ticks[1], ticks[1])
        );
        assert_eq!(
            rounder
                .round_prices(-raw - 4, -raw - 2, FIXED_PRECISION)
                .unwrap(),
            (-ticks[2], -ticks[0])
        );
    }

    // The legs lock vega pricing at -0.05, and widening must reach the first tick above zero
    #[rstest]
    fn test_registered_spread_rounder_widens_locked_vega_quote_across_zero() {
        let leg1 = InstrumentId::from("CALL.XNAS");
        let leg2 = InstrumentId::from("PUT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let mut provider = MapVegaProvider::new();
        provider.insert(leg1, 0.5);
        provider.insert(leg2, 0.5);
        let scheme = TieredTickScheme::new(&[(0.05, 10.0, 0.05)], 2, 1_000).unwrap();
        let rounder = TickSchemePriceRounder::new(&TickScheme::Tiered(scheme), 2).unwrap();

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            false,
            2,
            0,
            Box::new(record),
            Rc::new(RefCell::new(VirtualClock::new())),
            false,
            None,
            0,
            false,
            60,
            Some(Box::new(provider)),
            Some(Box::new(rounder)),
        );

        let ts = UnixNanos::from(1);
        let size = Quantity::from(100);

        for (leg, bid, ask) in [(leg1, "0.95", "1.05"), (leg2, "1.00", "1.10")] {
            let bid = Price::from(bid);
            let ask = Price::from(ask);
            agg.handle_quote_tick(QuoteTick::new(leg, bid, ask, size, size, ts, ts));
        }

        let expected = QuoteTick::new(
            spread_id,
            Price::from("-0.05"),
            Price::from("0.05"),
            size,
            size,
            ts,
            ts,
        );
        assert_eq!(*handler.lock(), vec![expected]);
    }

    #[rstest]
    fn test_instrument_price_rounder_rejects_locked_price_widened_past_max_price() {
        let rounder = InstrumentPriceRounder {
            grid: Box::new(FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap()),
            min_price: None,
            max_price: Some(Price::from("1.00")),
        };
        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let raw = i128::from(Price::from("1.00").raw());

        let locked = rounder.round_prices(raw, raw, 2).unwrap();
        let widened = rounder.round_prices(raw, raw + 1, 2).unwrap_err();

        assert_eq!(locked, (Price::from("1.00"), Price::from("1.00")));
        assert_eq!(
            widened.to_string(),
            "spread price is outside the instrument price limits"
        );
    }

    #[rstest]
    fn test_spread_quote_all_zero_vega_fallback(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let leg1 = instrument.id();
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut vega_provider = MapVegaProvider::new();
        vega_provider.insert(leg1, 0.0);
        vega_provider.insert(leg2, 0.0);

        let agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            false,
            instrument.price_precision(),
            0,
            Box::new(record),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            false,
            None,
            0,
            false,
            1,
            Some(Box::new(vega_provider)),
            None,
        );

        let rc = Rc::new(RefCell::new(agg));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

        let ts = UnixNanos::from(1_000_000_000);
        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("10.00"),
            Price::from("10.10"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));
        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("20.00"),
            Price::from("20.10"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));

        {
            let quotes = handler.lock();
            assert_eq!(quotes.len(), 1);
            let q = &quotes[0];
            assert_eq!(q.bid_price, Price::from("-10.10"));
            assert_eq!(q.ask_price, Price::from("-9.90"));
        }

        assert_eq!(
            rc.borrow().vega_pricing_timeout_deadline,
            UnixNanos::from(2_000_000_000)
        );
        assert_eq!(clock.borrow().timer_count(), 0);

        let (permanent_handler, record) = recording_handler();
        let mut permanent_vega_provider = MapVegaProvider::new();
        permanent_vega_provider.insert(leg1, 0.15);
        permanent_vega_provider.insert(leg2, 0.12);

        let mut permanent_agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            false,
            instrument.price_precision(),
            0,
            Box::new(record),
            Rc::new(RefCell::new(VirtualClock::new())),
            false,
            None,
            0,
            true,
            1,
            Some(Box::new(permanent_vega_provider)),
            None,
        );

        permanent_agg.handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("10.00"),
            Price::from("10.10"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));
        permanent_agg.handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("20.00"),
            Price::from("20.10"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));

        let permanent_quotes = permanent_handler.lock();
        assert_eq!(permanent_quotes.len(), 1);
        assert_eq!(permanent_quotes[0].bid_price, Price::from("-10.10"));
        assert_eq!(permanent_quotes[0].ask_price, Price::from("-9.90"));
        assert_eq!(
            permanent_agg.vega_pricing_timeout_deadline,
            UnixNanos::default()
        );
    }

    #[rstest]
    #[case::exceeds_duration_range(u64::MAX)]
    #[case::exceeds_timestamp_range(u64::MAX / 1_000_000_000)]
    fn test_spread_quote_vega_timeout_saturates(#[case] timeout_seconds: u64) {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            false,
            2,
            0,
            Box::new(record),
            Rc::new(RefCell::new(VirtualClock::new())),
            false,
            None,
            0,
            false,
            timeout_seconds,
            None,
            None,
        );

        let ts = 1_000_000_000;

        agg.handle_quote_tick(quote_at(leg1, "10.00", "10.20", ts));
        agg.handle_quote_tick(quote_at(leg2, "11.00", "11.20", ts));

        assert_eq!(
            *handler.lock(),
            vec![quote_at(spread_id, "-1.20", "-0.80", ts)]
        );
        assert_eq!(agg.vega_pricing_timeout_deadline, UnixNanos::max());
    }

    #[rstest]
    #[case::live_to_replay(
        false, true, false, 1_000_000_000,
        [("10.00", "10.20"), ("11.00", "11.20")],
        &[("-1.03", "-0.97")],
        0
    )]
    #[case::replay_to_live(
        true, false, false, 101_000_000_000,
        [("10.00", "10.20"), ("11.00", "11.20")],
        &[("-1.02", "-0.98"), ("-1.03", "-0.97")],
        0
    )]
    #[case::replay_to_live_unusable(
        true, false, false, 101_000_000_000,
        [("10.10", "10.10"), ("11.10", "11.10")],
        &[("-1.00", "-1.00"), ("-1.00", "-1.00")],
        161_000_000_000
    )]
    #[case::new_provider(
        false, false, true, 101_000_000_000,
        [("10.00", "10.20"), ("11.00", "11.20")],
        &[("-1.02", "-0.98"), ("-1.03", "-0.97")],
        0
    )]
    #[case::unchanged_live(
        false, false, false, 101_000_000_000,
        [("10.00", "10.20"), ("11.00", "11.20")],
        &[("-1.10", "-0.90"), ("-1.20", "-0.80")],
        160_000_000_000
    )]
    #[case::unchanged_replay(
        true, true, false, 101_000_000_000,
        [("10.00", "10.20"), ("11.00", "11.20")],
        &[("-1.10", "-0.90"), ("-1.20", "-0.80")],
        160_000_000_000
    )]
    fn test_spread_quote_vega_timeout_on_set_historical_mode(
        #[case] initial_mode: bool,
        #[case] historical_mode: bool,
        #[case] new_provider: bool,
        #[case] ts: u64,
        #[case] legs: [(&str, &str); 2],
        #[case] expected: &[(&str, &str)],
        #[case] expected_deadline: u64,
    ) {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (_, initial_record) = recording_handler();
        let (handler, record) = recording_handler();

        let provider = || {
            let mut provider = MapVegaProvider::new();
            provider.insert(leg1, 0.15);
            provider.insert(leg2, 0.12);
            Box::new(provider) as Box<dyn VegaProvider>
        };

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            false,
            2,
            0,
            Box::new(initial_record),
            Rc::new(RefCell::new(VirtualClock::new())),
            initial_mode,
            None,
            0,
            false,
            60,
            Some(provider()),
            None,
        );

        // Locked legs give no vega width, which starts a timeout that ends at 160s
        agg.handle_quote_tick(quote_at(leg1, "10.10", "10.10", 100_000_000_000));
        agg.handle_quote_tick(quote_at(leg2, "11.10", "11.10", 100_000_000_000));
        agg.set_historical_mode(
            historical_mode,
            Box::new(record),
            new_provider.then(provider),
        );
        agg.set_clock(Rc::new(RefCell::new(VirtualClock::new())));

        for (leg, (bid, ask)) in [leg1, leg2].into_iter().zip(legs) {
            agg.handle_quote_tick(quote_at(leg, bid, ask, ts));
        }

        let expected: Vec<_> = expected
            .iter()
            .map(|&(bid, ask)| quote_at(spread_id, bid, ask, ts))
            .collect();
        assert_eq!(*handler.lock(), expected);
        assert_eq!(
            agg.vega_pricing_timeout_deadline,
            UnixNanos::from(expected_deadline)
        );
    }

    #[rstest]
    fn test_spread_quote_timer_replay_waits_for_every_leg() {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (_, initial_record) = recording_handler();
        let (_, live_record) = recording_handler();
        let (handler, record) = recording_handler();

        let agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            true,
            2,
            0,
            Box::new(initial_record),
            Rc::new(RefCell::new(VirtualClock::new())),
            true,
            Some(1),
            0,
            false,
            60,
            None,
            None,
        );

        let rc = Rc::new(RefCell::new(agg));
        rc.borrow_mut().prepare_for_timer_mode(&rc);

        // The timer event at 200s stays deferred
        rc.borrow_mut()
            .handle_quote_tick(quote_at(leg1, "20.00", "20.20", 199_500_000_000));
        rc.borrow_mut()
            .handle_quote_tick(quote_at(leg2, "22.00", "22.20", 200_000_000_000));
        rc.borrow_mut()
            .set_historical_mode(false, Box::new(live_record), None);
        rc.borrow_mut()
            .set_historical_mode(true, Box::new(record), None);
        assert!(!rc.borrow().has_update);
        rc.borrow_mut()
            .set_clock(Rc::new(RefCell::new(VirtualClock::new())));

        rc.borrow_mut()
            .handle_quote_tick(quote_at(leg1, "10.00", "10.20", 1_500_000_000));
        rc.borrow_mut()
            .handle_quote_tick(quote_at(leg2, "11.00", "11.20", 2_500_000_000));
        rc.borrow_mut().flush_pending_historical_quote();
        rc.borrow_mut()
            .handle_quote_tick(quote_at(leg1, "10.00", "10.20", 3_500_000_000));

        assert_eq!(
            *handler.lock(),
            vec![quote_at(spread_id, "-1.20", "-0.80", 3_000_000_000)]
        );
    }
}

#[cfg(test)]
mod property_tests {
    use std::{cell::RefCell, rc::Rc};

    use nautilus_common::{clock::VirtualClock, timer::TimeEvent};
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        data::{Bar, BarSpecification, BarType, TradeTick, bar::get_bar_interval_ns},
        enums::{AggregationSource, AggressorSide, BarAggregation, BarIntervalType, PriceType},
        instruments::{Instrument, InstrumentAny, stubs::equity_aapl},
        types::{Price, Quantity},
    };
    use proptest::prelude::*;
    use rstest::rstest;
    use ustr::Ustr;

    use super::{fixtures::recording_handler, *};

    fn time_bar_spec_strategy() -> impl Strategy<Value = (BarAggregation, usize)> {
        prop_oneof![
            (Just(BarAggregation::Second), 1_usize..=5),
            (Just(BarAggregation::Minute), 1_usize..=5),
            (Just(BarAggregation::Hour), 1_usize..=4),
        ]
    }

    fn interval_type_strategy() -> impl Strategy<Value = BarIntervalType> {
        prop_oneof![
            Just(BarIntervalType::LeftOpen),
            Just(BarIntervalType::RightOpen),
        ]
    }

    proptest! {
        #[rstest]
        fn prop_skip_first_drops_partial_then_emits(
            (aggregation, step) in time_bar_spec_strategy(),
            interval_type in interval_type_strategy(),
            skip_first in any::<bool>(),
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(step, aggregation, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let interval_ns = get_bar_interval_ns(&bar_type);

            // Anchor the clock one full interval past epoch plus a half-interval offset
            // so start_time lands mid-interval and fire_immediately is false.
            let now_ns = UnixNanos::default() + interval_ns + interval_ns / 2;

            let (handler, record) = recording_handler();
            let clock = Rc::new(RefCell::new(VirtualClock::new()));
            clock.borrow_mut().set_time(now_ns);
            let event_name = Ustr::from(&format!("TIME_BAR_{bar_type}"));

            let aggregator = TimeBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                clock,
                record,
                false,
                false,
                interval_type,
                None,
                TimeZone::UTC,
                0,
                skip_first,
            );

            let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
            let rc = Rc::new(RefCell::new(boxed));
            rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

            // First tick + first close event. start_time = 1 * interval, first_close
            // = 2 * interval. ts_init == first_close_ns: partial bar.
            rc.borrow_mut().update(
                Price::from("100.00"),
                Quantity::from(1),
                now_ns,
            );
            let first_close = UnixNanos::default() + interval_ns * 2;
            rc.borrow_mut().build_bar(&TimeEvent::new(
                event_name,
                UUID4::new(),
                first_close,
                first_close,
            ));

            // Second tick + later close; emits unconditionally.
            rc.borrow_mut().update(
                Price::from("101.00"),
                Quantity::from(1),
                first_close + interval_ns / 2,
            );
            let second_close = first_close + interval_ns;
            rc.borrow_mut().build_bar(&TimeEvent::new(
                event_name,
                UUID4::new(),
                second_close,
                second_close,
            ));

            let bars = handler.lock();
            let expected = if skip_first { 1 } else { 2 };
            prop_assert_eq!(bars.len(), expected);
            prop_assert_eq!(bars.last().unwrap().close, Price::from("101.00"));
            for bar in bars.iter() {
                prop_assert!(bar.high >= bar.open);
                prop_assert!(bar.high >= bar.close);
                prop_assert!(bar.low <= bar.open);
                prop_assert!(bar.low <= bar.close);
            }
        }

        #[rstest]
        fn prop_skip_first_noop_on_exact_boundary(
            (aggregation, step) in time_bar_spec_strategy(),
            interval_type in interval_type_strategy(),
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(step, aggregation, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let interval_ns = get_bar_interval_ns(&bar_type);

            // Clock exactly on a bar boundary: fire_immediately=true, so the first
            // bar that reaches build_and_send must emit regardless of skip_first.
            let now_ns = UnixNanos::default() + interval_ns;
            let (handler, record) = recording_handler();
            let clock = Rc::new(RefCell::new(VirtualClock::new()));
            clock.borrow_mut().set_time(now_ns);
            let event_name = Ustr::from(&format!("TIME_BAR_{bar_type}"));

            let aggregator = TimeBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                clock,
                record,
                false,
                false,
                interval_type,
                None,
                TimeZone::UTC,
                0,
                true, // skip_first_non_full_bar
            );

            let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
            let rc = Rc::new(RefCell::new(boxed));
            rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

            rc.borrow_mut().update(
                Price::from("100.00"),
                Quantity::from(1),
                now_ns,
            );
            let next_close = now_ns + interval_ns;
            rc.borrow_mut().build_bar(&TimeEvent::new(
                event_name,
                UUID4::new(),
                next_close,
                next_close,
            ));

            let bars = handler.lock();
            prop_assert_eq!(bars.len(), 1);
            prop_assert_eq!(bars[0].close, Price::from("100.00"));
        }

        #[rstest]
        fn prop_bar_builder_ohlc_invariants(
            updates in prop::collection::vec((1_i64..=100_000_i64, 1_u64..=1_000_u64), 1..=50),
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(1, BarAggregation::Tick, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let mut builder = BarBuilder::new(bar_type, 2, 0);

            let mut total_volume: u64 = 0;

            for (i, (price_cents, size)) in updates.iter().enumerate() {
                let price = Price::new((*price_cents as f64) / 100.0, 2);
                let qty = Quantity::new(*size as f64, 0);
                let ts = UnixNanos::from((i as u64 + 1) * 1_000);
                total_volume += *size;
                builder.update(price, qty, ts);
            }

            let bar = builder.build_now();
            prop_assert!(bar.low <= bar.open);
            prop_assert!(bar.low <= bar.close);
            prop_assert!(bar.high >= bar.open);
            prop_assert!(bar.high >= bar.close);
            prop_assert!(bar.low <= bar.high);
            prop_assert_eq!(bar.volume.as_f64(), total_volume as f64);
        }

        #[rstest]
        fn prop_tick_bar_aggregator_volume_conservation(
            ticks in prop::collection::vec((1_i64..=1_000_i64, 1_u64..=100_u64), 3..=60),
            step in 1_usize..=5,
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(step, BarAggregation::Tick, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let (handler, record) = recording_handler();

            let mut aggregator = TickBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                record,
            );

            let mut total_input: u64 = 0;

            for (i, (price_cents, size)) in ticks.iter().enumerate() {
                let price = Price::new((*price_cents as f64) / 100.0, 2);
                let qty = Quantity::new(*size as f64, 0);
                aggregator.update(price, qty, UnixNanos::from((i as u64 + 1) * 1_000));
                total_input += *size;
            }

            let bars = handler.lock();
            let emitted_count = bars.len();
            prop_assert_eq!(emitted_count, ticks.len() / step);

            let mut sum_emitted: f64 = 0.0;

            for bar in bars.iter() {
                prop_assert!(bar.low <= bar.open);
                prop_assert!(bar.low <= bar.close);
                prop_assert!(bar.high >= bar.open);
                prop_assert!(bar.high >= bar.close);
                sum_emitted += bar.volume.as_f64();
            }

            // Unemitted pending size remains in the builder for the remainder `ticks.len() % step` ticks.
            let pending_size: u64 = ticks.iter()
                .skip(emitted_count * step)
                .map(|(_, s)| *s)
                .sum();
            prop_assert!((sum_emitted + pending_size as f64 - total_input as f64).abs() < 1e-6);
        }

        #[rstest]
        fn prop_volume_bar_aggregator_conservation(
            sizes in prop::collection::vec(1_u64..=50_u64, 3..=40),
            step in 2_u64..=10_u64,
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(step as usize, BarAggregation::Volume, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let (handler, record) = recording_handler();

            let mut aggregator = VolumeBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                record,
            );

            let mut total_input: u64 = 0;

            for (i, size) in sizes.iter().enumerate() {
                aggregator.update(
                    Price::from("100.00"),
                    Quantity::new(*size as f64, 0),
                    UnixNanos::from((i as u64 + 1) * 1_000),
                );
                total_input += *size;
            }

            let bars = handler.lock();

            // Every emitted bar has exactly `step` volume and OHLC ordering holds.
            for bar in bars.iter() {
                prop_assert_eq!(bar.volume, Quantity::from(step));
                prop_assert!(bar.low <= bar.open);
                prop_assert!(bar.low <= bar.close);
                prop_assert!(bar.high >= bar.open);
                prop_assert!(bar.high >= bar.close);
            }

            // Conservation: total emitted + pending builder volume equals total input.
            let emitted_total: u64 = bars.len() as u64 * step;
            let pending = aggregator.core.builder.volume.as_f64();
            prop_assert!((emitted_total as f64 + pending - total_input as f64).abs() < 1e-6);
        }

        #[rstest]
        fn prop_volume_bar_matches_unit_trade_reference(
            updates in prop::collection::vec((1_i64..=100_000_i64, 1_u64..=8_u64, 0_u64..=30_u64), 1..=30),
            step in 1_usize..=5,
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(step, BarAggregation::Volume, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let (handler, record) = recording_handler();
            let mut aggregator = VolumeBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                record,
            );
            let price = |cents| {
                Price::from_decimal_dp(Decimal::new(cents, 2), 2)
                    .expect("bounded cents must produce a valid price")
            };
            let mut last_timestamp = UnixNanos::default();
            let mut pending_units = Vec::new();
            let mut expected_bars = Vec::new();

            for (price_cents, size, timestamp) in &updates {
                let timestamp = UnixNanos::from(*timestamp);
                aggregator.update(price(*price_cents), Quantity::from(*size), timestamp);

                if timestamp < last_timestamp {
                    continue;
                }

                last_timestamp = timestamp;
                for _ in 0..*size {
                    pending_units.push((*price_cents, timestamp));
                }

                while pending_units.len() >= step {
                    let units: Vec<_> = pending_units.drain(..step).collect();
                    let first = units.first().unwrap();
                    let last = units.last().unwrap();
                    let low = units.iter().map(|(cents, _)| *cents).min().unwrap();
                    let high = units.iter().map(|(cents, _)| *cents).max().unwrap();
                    expected_bars.push((
                        price(first.0),
                        price(high),
                        price(low),
                        price(last.0),
                        Quantity::from(step as u64),
                        last.1,
                    ));
                }
            }

            let bars = handler.lock();
            prop_assert_eq!(bars.len(), expected_bars.len());
            for (actual, (open, high, low, close, volume, timestamp))
                in bars.iter().zip(expected_bars)
            {
                prop_assert_eq!(actual.open, open);
                prop_assert_eq!(actual.high, high);
                prop_assert_eq!(actual.low, low);
                prop_assert_eq!(actual.close, close);
                prop_assert_eq!(actual.volume, volume);
                prop_assert_eq!(actual.ts_event, timestamp);
                prop_assert_eq!(actual.ts_init, timestamp);
            }

            prop_assert_eq!(aggregator.core.builder.volume, Quantity::from(pending_units.len() as u64));
            prop_assert_eq!(aggregator.core.builder.ts_last, last_timestamp);

            if let Some((first, rest)) = pending_units.split_first() {
                let last = rest.last().unwrap_or(first);
                let low = pending_units.iter().map(|(cents, _)| *cents).min().unwrap();
                let high = pending_units.iter().map(|(cents, _)| *cents).max().unwrap();
                prop_assert_eq!(aggregator.core.builder.open, Some(price(first.0)));
                prop_assert_eq!(aggregator.core.builder.high, Some(price(high)));
                prop_assert_eq!(aggregator.core.builder.low, Some(price(low)));
                prop_assert_eq!(aggregator.core.builder.close, Some(price(last.0)));
            } else {
                prop_assert_eq!(aggregator.core.builder.open, None);
                prop_assert_eq!(aggregator.core.builder.high, None);
                prop_assert_eq!(aggregator.core.builder.low, None);
                prop_assert_eq!(aggregator.core.builder.close, None);
            }
        }

        #[rstest]
        fn prop_bar_builder_spread_adjustment_is_additive(
            updates in prop::collection::vec((10_000_i64..=100_000_i64, 1_u64..=100_u64), 1..=20),
            spread_cents in -10_000_i64..=10_000_i64,
            backward in any::<bool>(),
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(1, BarAggregation::Tick, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let mut builder = BarBuilder::new(bar_type, 2, 0);

            let spread = Decimal::new(spread_cents, 2);
            let mode = if backward {
                ContinuousFutureAdjustmentType::BackwardSpread
            } else {
                ContinuousFutureAdjustmentType::ForwardSpread
            };
            builder.set_adjustment(spread, mode);

            let mut min_cents = i64::MAX;
            let mut max_cents = i64::MIN;

            for (i, (price_cents, size)) in updates.iter().enumerate() {
                if *price_cents < min_cents {
                    min_cents = *price_cents;
                }

                if *price_cents > max_cents {
                    max_cents = *price_cents;
                }

                builder.update(
                    Price::new((*price_cents as f64) / 100.0, 2),
                    Quantity::new(*size as f64, 0),
                    UnixNanos::from((i as u64 + 1) * 1_000),
                );
            }

            let bar = builder.build_now();
            let first_decimal = Decimal::new(updates.first().unwrap().0, 2);
            let last_decimal = Decimal::new(updates.last().unwrap().0, 2);
            let min_decimal = Decimal::new(min_cents, 2);
            let max_decimal = Decimal::new(max_cents, 2);

            prop_assert_eq!(bar.open.as_decimal(), first_decimal + spread);
            prop_assert_eq!(bar.close.as_decimal(), last_decimal + spread);
            prop_assert_eq!(bar.low.as_decimal(), min_decimal + spread);
            prop_assert_eq!(bar.high.as_decimal(), max_decimal + spread);
        }

        #[rstest]
        fn prop_bar_builder_inactive_adjustment_is_identity(
            updates in prop::collection::vec((1_i64..=100_000_i64, 1_u64..=1_000_u64), 1..=20),
            use_ratio in any::<bool>(),
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(1, BarAggregation::Tick, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);

            let mut adjusted = BarBuilder::new(bar_type, 2, 0);
            let mut baseline = BarBuilder::new(bar_type, 2, 0);

            // Inactive in either mode: ZERO spread or ONE ratio.
            let (input, mode) = if use_ratio {
                (Decimal::ONE, ContinuousFutureAdjustmentType::BackwardRatio)
            } else {
                (Decimal::ZERO, ContinuousFutureAdjustmentType::BackwardSpread)
            };
            adjusted.set_adjustment(input, mode);

            for (i, (price_cents, size)) in updates.iter().enumerate() {
                let price = Price::new((*price_cents as f64) / 100.0, 2);
                let qty = Quantity::new(*size as f64, 0);
                let ts = UnixNanos::from((i as u64 + 1) * 1_000);
                adjusted.update(price, qty, ts);
                baseline.update(price, qty, ts);
            }

            let bar_adjusted = adjusted.build_now();
            let bar_baseline = baseline.build_now();
            prop_assert_eq!(bar_adjusted.open, bar_baseline.open);
            prop_assert_eq!(bar_adjusted.high, bar_baseline.high);
            prop_assert_eq!(bar_adjusted.low, bar_baseline.low);
            prop_assert_eq!(bar_adjusted.close, bar_baseline.close);
            prop_assert_eq!(bar_adjusted.volume, bar_baseline.volume);
        }

        #[rstest]
        fn prop_bar_builder_spread_preserves_raw_arithmetic(
            updates in prop::collection::vec((10_000_i64..=100_000_i64, 1_u64..=100_u64), 1..=20),
            // Sub-precision spread: scale 4 versus price precision 2. Locks in that
            // spread mode performs raw addition without rounding to price precision.
            spread_micro in -10_000_i64..=10_000_i64,
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(1, BarAggregation::Tick, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let mut builder = BarBuilder::new(bar_type, 2, 0);

            let spread = Decimal::new(spread_micro, 4);
            builder.set_adjustment(spread, ContinuousFutureAdjustmentType::BackwardSpread);

            let adjustment_raw_i128 = mantissa_exponent_to_fixed_i128(
                spread.mantissa(),
                -(spread.scale() as i8),
                FIXED_PRECISION,
            )
            .expect("scale within range");
            #[allow(
                clippy::useless_conversion,
                reason = "i128 to PriceRaw is real when not high-precision"
            )]
            let expected_adjustment_raw: PriceRaw =
                adjustment_raw_i128.try_into().expect("within PriceRaw range");

            let mut min_cents = i64::MAX;
            let mut max_cents = i64::MIN;
            let mut last_price = Price::new(0.0, 2);
            let mut first_price = Price::new(0.0, 2);

            for (i, (price_cents, size)) in updates.iter().enumerate() {
                if *price_cents < min_cents {
                    min_cents = *price_cents;
                }

                if *price_cents > max_cents {
                    max_cents = *price_cents;
                }

                let price = Price::new((*price_cents as f64) / 100.0, 2);

                if i == 0 {
                    first_price = price;
                }

                last_price = price;
                builder.update(
                    price,
                    Quantity::new(*size as f64, 0),
                    UnixNanos::from((i as u64 + 1) * 1_000),
                );
            }

            let bar = builder.build_now();
            let min_price = Price::new((min_cents as f64) / 100.0, 2);
            let max_price = Price::new((max_cents as f64) / 100.0, 2);
            prop_assert_eq!(bar.open.raw(), first_price.raw() + expected_adjustment_raw);
            prop_assert_eq!(bar.close.raw(), last_price.raw() + expected_adjustment_raw);
            prop_assert_eq!(bar.low.raw(), min_price.raw() + expected_adjustment_raw);
            prop_assert_eq!(bar.high.raw(), max_price.raw() + expected_adjustment_raw);
            prop_assert_eq!(bar.open.precision, 2);
            prop_assert_eq!(bar.high.precision, 2);
            prop_assert_eq!(bar.low.precision, 2);
            prop_assert_eq!(bar.close.precision, 2);
        }

        #[rstest]
        fn prop_bar_builder_active_ratio_scales_each_ohlc(
            updates in prop::collection::vec((1_000_i64..=100_000_i64, 1_u64..=100_u64), 1..=20),
            // Ratio in [0.50, 2.00] excluding exactly 1.00 to stay on the active path.
            ratio_centi in prop_oneof![50_i64..=99_i64, 101_i64..=200_i64],
            backward in any::<bool>(),
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(1, BarAggregation::Tick, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let mut builder = BarBuilder::new(bar_type, 2, 0);

            let ratio_decimal = Decimal::new(ratio_centi, 2);
            let ratio_f64 = (ratio_centi as f64) / 100.0;
            let mode = if backward {
                ContinuousFutureAdjustmentType::BackwardRatio
            } else {
                ContinuousFutureAdjustmentType::ForwardRatio
            };
            builder.set_adjustment(ratio_decimal, mode);

            let mut min_cents = i64::MAX;
            let mut max_cents = i64::MIN;
            let mut first_cents = 0_i64;
            let mut last_cents = 0_i64;

            for (i, (price_cents, size)) in updates.iter().enumerate() {
                if *price_cents < min_cents {
                    min_cents = *price_cents;
                }

                if *price_cents > max_cents {
                    max_cents = *price_cents;
                }

                if i == 0 {
                    first_cents = *price_cents;
                }

                last_cents = *price_cents;
                builder.update(
                    Price::new((*price_cents as f64) / 100.0, 2),
                    Quantity::new(*size as f64, 0),
                    UnixNanos::from((i as u64 + 1) * 1_000),
                );
            }

            let bar = builder.build_now();
            // Recompute via the same float math as the hot path so equality is exact.
            let expect = |cents: i64| Price::new((cents as f64) / 100.0 * ratio_f64, 2);
            prop_assert_eq!(bar.open, expect(first_cents));
            prop_assert_eq!(bar.close, expect(last_cents));
            // Ratio with positive ratio_f64 preserves ordering, so min/max map directly.
            prop_assert_eq!(bar.low, expect(min_cents));
            prop_assert_eq!(bar.high, expect(max_cents));
        }

        #[rstest]
        fn prop_bar_builder_spread_mode_direction_is_metadata_only(
            updates in prop::collection::vec((10_000_i64..=100_000_i64, 1_u64..=100_u64), 1..=20),
            spread_cents in -10_000_i64..=10_000_i64,
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(1, BarAggregation::Tick, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);

            let spread = Decimal::new(spread_cents, 2);
            let mut backward = BarBuilder::new(bar_type, 2, 0);
            let mut forward = BarBuilder::new(bar_type, 2, 0);
            backward.set_adjustment(spread, ContinuousFutureAdjustmentType::BackwardSpread);
            forward.set_adjustment(spread, ContinuousFutureAdjustmentType::ForwardSpread);

            for (i, (price_cents, size)) in updates.iter().enumerate() {
                let price = Price::new((*price_cents as f64) / 100.0, 2);
                let qty = Quantity::new(*size as f64, 0);
                let ts = UnixNanos::from((i as u64 + 1) * 1_000);
                backward.update(price, qty, ts);
                forward.update(price, qty, ts);
            }

            let bar_backward = backward.build_now();
            let bar_forward = forward.build_now();
            prop_assert_eq!(bar_backward.open, bar_forward.open);
            prop_assert_eq!(bar_backward.high, bar_forward.high);
            prop_assert_eq!(bar_backward.low, bar_forward.low);
            prop_assert_eq!(bar_backward.close, bar_forward.close);
        }

        #[rstest]
        fn prop_value_bar_aggregator_ohlc_invariants(
            ticks in prop::collection::vec((50_i64..=500_i64, 1_u64..=20_u64), 2..=30),
            step in 100_u64..=2_000_u64,
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(step as usize, BarAggregation::Value, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let (handler, record) = recording_handler();

            let mut aggregator = ValueBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                record,
            );

            for (i, (price_cents, size)) in ticks.iter().enumerate() {
                aggregator.update(
                    Price::new((*price_cents as f64) / 100.0, 2),
                    Quantity::new(*size as f64, 0),
                    UnixNanos::from((i as u64 + 1) * 1_000),
                );
            }

            let bars = handler.lock();
            for bar in bars.iter() {
                prop_assert!(bar.low <= bar.open);
                prop_assert!(bar.low <= bar.close);
                prop_assert!(bar.high >= bar.open);
                prop_assert!(bar.high >= bar.close);
                prop_assert!(bar.volume.as_f64() > 0.0);
            }
        }

        #[rstest]
        fn prop_renko_brick_chain(
            moves in prop::collection::vec(-500_i64..=500_i64, 1..=60),
            step in 1_usize..=10,
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(step, BarAggregation::Renko, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let (handler, record) = recording_handler();

            let price_increment = Price::from("0.01");
            let mut aggregator = RenkoBarAggregator::new(
                bar_type,
                2,
                0,
                price_increment,
                record,
            );
            let brick_size = aggregator.brick_size;

            let base_raw = Price::from("1000.00").raw();
            let mut cum_increments: i64 = 0;
            let mut first_price: Option<Price> = None;

            for (i, delta) in moves.iter().enumerate() {
                cum_increments += delta;
                let price = Price::from_raw(
                    base_raw + PriceRaw::from(cum_increments) * price_increment.raw(),
                    2,
                );

                if first_price.is_none() {
                    first_price = Some(price);
                }

                aggregator.update(price, Quantity::from(1), UnixNanos::from((i as u64 + 1) * 1_000));
            }

            let bars = handler.lock();
            let mut expected_open = first_price.unwrap();

            for bar in bars.iter() {
                // Bricks chain: each opens at the previous close.
                prop_assert_eq!(bar.open, expected_open);
                // Every brick spans exactly one brick size.
                let movement = if bar.close >= bar.open { bar.close - bar.open } else { bar.open - bar.close };
                prop_assert_eq!(movement, brick_size);
                // High/low are the brick endpoints.
                prop_assert_eq!(bar.high, bar.open.max(bar.close));
                prop_assert_eq!(bar.low, bar.open.min(bar.close));
                expected_open = bar.close;
            }
        }

        #[rstest]
        fn prop_volume_imbalance_one_sided_conservation(
            sizes in prop::collection::vec(1_u64..=50_u64, 1..=40),
            step in 2_u64..=10_u64,
            buyer in any::<bool>(),
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(
                step as usize,
                BarAggregation::VolumeImbalance,
                PriceType::Last,
            );
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let (handler, record) = recording_handler();

            let mut aggregator = VolumeImbalanceBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                record,
            );

            let side = if buyer { AggressorSide::Buy } else { AggressorSide::Sell };
            let mut total_input: u64 = 0;

            for (i, size) in sizes.iter().enumerate() {
                let trade = TradeTick {
                    instrument_id: instrument.id(),
                    price: Price::from("100.00"),
                    size: Quantity::from(*size),
                    aggressor_side: side,
                    ts_event: UnixNanos::from((i as u64 + 1) * 1_000),
                    ts_init: UnixNanos::from((i as u64 + 1) * 1_000),
                    ..TradeTick::default()
                };
                aggregator.handle_trade(trade);
                total_input += *size;
            }

            let bars = handler.lock();

            // One-sided flow: every emitted bar carries exactly `step` volume.
            for bar in bars.iter() {
                prop_assert_eq!(bar.volume, Quantity::from(step));
            }

            // Conservation: emitted volume plus pending builder volume equals input.
            let emitted: u64 = bars.len() as u64 * step;
            let pending = aggregator.core.builder.volume.as_f64();
            prop_assert!((emitted as f64 + pending - total_input as f64).abs() < 1e-9);
        }

        #[rstest]
        fn prop_volume_runs_one_sided_conservation(
            sizes in prop::collection::vec(1_u64..=50_u64, 1..=40),
            step in 2_u64..=10_u64,
            buyer in any::<bool>(),
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(
                step as usize,
                BarAggregation::VolumeRuns,
                PriceType::Last,
            );
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let (handler, record) = recording_handler();

            let mut aggregator = VolumeRunsBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                record,
            );

            let side = if buyer { AggressorSide::Buy } else { AggressorSide::Sell };
            let mut total_input: u64 = 0;

            for (i, size) in sizes.iter().enumerate() {
                let trade = TradeTick {
                    instrument_id: instrument.id(),
                    price: Price::from("100.00"),
                    size: Quantity::from(*size),
                    aggressor_side: side,
                    ts_event: UnixNanos::from((i as u64 + 1) * 1_000),
                    ts_init: UnixNanos::from((i as u64 + 1) * 1_000),
                    ..TradeTick::default()
                };
                aggregator.handle_trade(trade);
                total_input += *size;
            }

            let bars = handler.lock();

            // A single-sided run never resets, so every bar carries exactly `step` volume.
            for bar in bars.iter() {
                prop_assert_eq!(bar.volume, Quantity::from(step));
            }

            let emitted: u64 = bars.len() as u64 * step;
            let pending = aggregator.core.builder.volume.as_f64();
            prop_assert!((emitted as f64 + pending - total_input as f64).abs() < 1e-9);
        }

        #[rstest]
        fn prop_value_bar_cum_value_stays_below_step(
            ticks in prop::collection::vec((50_i64..=500_i64, 1_u64..=20_u64), 1..=30),
            step in 100_u64..=2_000_u64,
        ) {
            let instrument = InstrumentAny::Equity(equity_aapl());
            let bar_spec = BarSpecification::new(step as usize, BarAggregation::Value, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let step_decimal = Decimal::from(step);

            let mut aggregator = ValueBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                |_: Bar| {},
            );

            for (i, (price_cents, size)) in ticks.iter().enumerate() {
                aggregator.update(
                    Price::new((*price_cents as f64) / 100.0, 2),
                    Quantity::new(*size as f64, 0),
                    UnixNanos::from((i as u64 + 1) * 1_000),
                );

                // Invariant: the accumulator is always strictly below the step threshold,
                // which also guarantees the loop division never sees a zero divisor.
                prop_assert!(aggregator.get_cumulative_value() < step_decimal);
            }
        }
    }
}
