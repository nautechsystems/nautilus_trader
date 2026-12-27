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
    clock::{Clock, VirtualClock},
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
    instruments::{FixedTickScheme, tick_scheme::price_limit_raw},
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
    count: usize,
    updates_applied: u64,
    last_close: Option<Price>,
    open: Option<Price>,
    high: Option<Price>,
    low: Option<Price>,
    close: Option<Price>,
    volume: Quantity,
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
            count: 0,
            updates_applied: 0,
            last_close: None,
            open: None,
            high: None,
            low: None,
            close: None,
            volume: Quantity::zero(size_precision),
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

        if self.open.is_none() {
            self.open = Some(price);
            self.high = Some(price);
            self.low = Some(price);
            self.initialized = true;
        } else {
            if price > self.high.unwrap() {
                self.high = Some(price);
            }

            if price < self.low.unwrap() {
                self.low = Some(price);
            }
        }

        self.close = Some(price);
        self.volume = self.volume.add(size);
        self.count += 1;
        self.updates_applied += 1;
        self.ts_last = ts_init;

        debug_assert!(self.high >= self.low, "OHLC invariant violated: high < low");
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

        let bar_open = self.apply_adjustment_to_price(bar.open);
        let bar_high = self.apply_adjustment_to_price(bar.high);
        let bar_low = self.apply_adjustment_to_price(bar.low);
        let bar_close = self.apply_adjustment_to_price(bar.close);

        if self.open.is_none() {
            self.open = Some(bar_open);
            self.high = Some(bar_high);
            self.low = Some(bar_low);
            self.initialized = true;
        } else {
            if bar_high > self.high.unwrap() {
                self.high = Some(bar_high);
            }

            if bar_low < self.low.unwrap() {
                self.low = Some(bar_low);
            }
        }

        self.close = Some(bar_close);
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

        let mut size_update = size;
        let step = self.step;

        while size_update.non_zero() {
            debug_assert!(
                self.core.builder.volume < step,
                "builder volume must stay below the step threshold between emissions"
            );

            let mut size_diff = step - self.core.builder.volume;
            size_diff.precision = size.precision;

            if size_update < size_diff {
                self.core.builder.update(price, size_update, ts_init);
                break;
            }

            self.core.builder.update(price, size_diff, ts_init);

            self.core.build_now_and_send();
            size_update = size_update - size_diff;
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        if self.core.is_stale(ts_init) || !self.core.builder.accepts_bar_precision(&bar, volume) {
            return;
        }

        let mut volume_update = volume;
        let step = self.step;

        while volume_update.non_zero() {
            debug_assert!(
                self.core.builder.volume < step,
                "builder volume must stay below the step threshold between emissions"
            );

            let mut volume_diff = step - self.core.builder.volume;
            volume_diff.precision = volume.precision;

            if volume_update < volume_diff {
                self.core.builder.update_bar(bar, volume_update, ts_init);
                break;
            }

            self.core.builder.update_bar(bar, volume_diff, ts_init);

            self.core.build_now_and_send();
            volume_update = volume_update - volume_diff;
        }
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

        let step_value = Decimal::from(self.core.builder.bar_type.spec().step.get());
        let price_value = price.as_decimal();
        let mut size_update = size.as_decimal();

        while size_update > Decimal::ZERO {
            // cum_value < step_value holds between emissions, so a zero value_update
            // (zero price) always falls into the accumulate branch below and the
            // division cannot see a zero divisor.
            debug_assert!(self.cum_value < step_value);
            let value_update = price_value * size_update;

            if self.cum_value + value_update < step_value {
                self.cum_value += value_update;
                self.core.builder.update(
                    price,
                    quantity_from_decimal(size_update, size.precision),
                    ts_init,
                );
                break;
            }

            let value_diff = step_value - self.cum_value;
            let mut size_diff = size_update * (value_diff / value_update);

            // Clamp to minimum representable size to avoid zero-volume bars
            if is_below_min_size_decimal(size_diff, size.precision) {
                if is_below_min_size_decimal(size_update, size.precision) {
                    break;
                }
                size_diff = min_size_decimal(size.precision);
            }

            // Subtract the representable quantity actually applied, not the ideal
            // fraction, so rounding does not leak volume from the accounting
            let applied = quantity_from_decimal(size_diff, size.precision);
            self.core.builder.update(price, applied, ts_init);

            self.core.build_now_and_send();
            self.cum_value = Decimal::ZERO;
            size_update -= applied.as_decimal();
        }
    }

    fn update_bar(&mut self, bar: Bar, volume: Quantity, ts_init: UnixNanos) {
        if self.core.is_stale(ts_init) || !self.core.builder.accepts_bar_precision(&bar, volume) {
            return;
        }

        let step_value = Decimal::from(self.core.builder.bar_type.spec().step.get());

        let precision = if bar.instrument_id().is_synthetic() {
            bar.close.precision
        } else {
            self.core.builder.price_precision
        };

        let average_price =
            ((bar.high.as_decimal() + bar.low.as_decimal() + bar.close.as_decimal())
                / Decimal::from(3))
            .round_dp(u32::from(precision));
        let mut volume_update = volume.as_decimal();

        while volume_update > Decimal::ZERO {
            // See `update` for why a zero divisor cannot occur here.
            debug_assert!(self.cum_value < step_value);
            let value_update = average_price * volume_update;

            if self.cum_value + value_update < step_value {
                self.cum_value += value_update;
                self.core.builder.update_bar(
                    bar,
                    quantity_from_decimal(volume_update, volume.precision),
                    ts_init,
                );
                break;
            }

            let value_diff = step_value - self.cum_value;
            let mut volume_diff = volume_update * (value_diff / value_update);

            // Clamp to minimum representable size to avoid zero-volume bars
            if is_below_min_size_decimal(volume_diff, volume.precision) {
                if is_below_min_size_decimal(volume_update, volume.precision) {
                    break;
                }
                volume_diff = min_size_decimal(volume.precision);
            }

            // Subtract the representable quantity actually applied, not the ideal
            // fraction, so rounding does not leak volume from the accounting
            let applied = quantity_from_decimal(volume_diff, volume.precision);
            self.core.builder.update_bar(bar, applied, ts_init);

            self.core.build_now_and_send();
            self.cum_value = Decimal::ZERO;
            volume_update -= applied.as_decimal();
        }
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

impl ValueImbalanceBarAggregator {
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

impl RenkoBarAggregator {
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

/// Provides a means of building time bars aggregated from quote and trades.
///
/// At each aggregation time interval, a bar is created and sent to the handler.
pub struct TimeBarAggregator {
    core: BarAggregatorCore,
    clock: Rc<RefCell<dyn Clock>>,
    build_with_no_updates: bool,
    timestamp_on_close: bool,
    is_left_open: bool,
    aggregates_ticks: bool,
    stored_open_ns: UnixNanos,
    timer_name: String,
    timer_active: Rc<Cell<bool>>,
    timer_callback: Option<Weak<dyn Fn(TimeEvent)>>,
    timer_source: Option<BarAggregatorWeak>,
    warmup_source: Option<BarAggregatorWeak>,
    warmup_dependents: Vec<BarAggregatorWeak>,
    warmup_time_dependents: Vec<BarAggregatorWeak>,
    interval_ns: DurationNanos,
    last_close_ns: Option<UnixNanos>,
    next_close_ns: UnixNanos,
    first_close_ns: UnixNanos,
    bar_build_delay: u64,
    time_bars_origin_offset: Option<SignedDuration>,
    calendar_origin: Option<Date>,
    warmup_origin: Option<Date>,
    time_zone: TimeZone,
    skip_first_non_full_bar: bool,
    skip_gap_bar: bool,
    history_end_ns: Option<UnixNanos>,
    live_start_ns: Option<UnixNanos>,
    pub historical_mode: bool,
    historical_events: Vec<TimeEvent>,
    historical_event_at_ts_init: Option<TimeEvent>,
    aggregator_weak: Option<BarAggregatorWeak>,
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

        Self {
            clock,
            build_with_no_updates,
            timestamp_on_close,
            is_left_open,
            aggregates_ticks: !bar_type.is_composite(),
            stored_open_ns: UnixNanos::default(),
            timer_name: format!("{TIME_BAR_TIMER_PREFIX}{}", core.builder.bar_type),
            timer_active: Rc::new(Cell::new(false)),
            timer_callback: None,
            timer_source: None,
            warmup_source: None,
            warmup_dependents: Vec::new(),
            warmup_time_dependents: Vec::new(),
            interval_ns: get_bar_interval_ns(&bar_type),
            last_close_ns: None,
            core,
            next_close_ns: UnixNanos::default(),
            first_close_ns: UnixNanos::default(),
            bar_build_delay,
            time_bars_origin_offset,
            calendar_origin: None,
            warmup_origin: None,
            time_zone,
            skip_first_non_full_bar,
            skip_gap_bar: skip_first_non_full_bar,
            history_end_ns: None,
            live_start_ns: None,
            historical_mode: false,
            historical_events: Vec::new(),
            historical_event_at_ts_init: None,
            aggregator_weak: None,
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

        // An interval already being tracked is no more partial than when tracking began, and
        // request history also tracks the later intervals it had no data to advance into
        let is_tracked = prior_pending.is_some_and(|pending| {
            pending == first_close_ns
                || (pending < first_close_ns
                    && !self.historical_mode
                    && self.history_end_ns.is_some())
        });

        if self.skip_first_non_full_bar && !is_tracked {
            self.first_close_ns = if starts_on_close {
                start_time_ns
            } else {
                first_close_ns
            };
        }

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

// Bounds the relative rounding error of vega pricing across the leg count of a spread.
const VEGA_PRICE_ERROR_ULPS: f64 = 16.0;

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

/// Spread quote aggregator: builds synthetic quotes from leg quotes.
///
/// Quote-driven mode (`update_interval_seconds == None`): emits when all legs have quotes.
/// Timer-driven mode: emits on timer fire when `_has_update` is true.
/// Historical mode: defers timer event at `ts_init` until after the update.
pub struct SpreadQuoteAggregator {
    spread_instrument_id: InstrumentId,
    leg_ids: Vec<InstrumentId>,
    ratios: Vec<i64>,
    is_futures_spread: bool,
    price_precision: u8,
    size_precision: u8,
    price_step: Option<i128>,
    size_step: Option<QuantityRaw>,
    last_quotes: AHashMap<InstrumentId, QuoteTick>,
    mid_prices: Vec<f64>,
    vegas: Vec<f64>,
    bid_ask_spreads: Vec<f64>,
    handler: Box<dyn FnMut(QuoteTick)>,
    clock: Rc<RefCell<dyn Clock>>,
    historical_mode: bool,
    update_interval_seconds: Option<u64>,
    quote_build_delay: u64,
    has_update: bool,
    quote_build_error: Option<String>,
    timer_name: String,
    historical_event_at_ts_init: Option<TimeEvent>,
    vega_provider: Option<Box<dyn VegaProvider>>,
    disable_vega_pricing: bool,
    vega_pricing_timeout_seconds: u64,
    vega_pricing_timeout_deadline: UnixNanos,
    price_rounder: Option<Box<dyn SpreadPriceRounder>>,
    max_quote_age_ns: Option<u64>,
    is_running: bool,
    aggregator_weak: Option<Weak<RefCell<Self>>>,
}

impl Debug for SpreadQuoteAggregator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(SpreadQuoteAggregator))
            .field("spread_instrument_id", &self.spread_instrument_id)
            .field("n_legs", &self.leg_ids.len())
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
        let n_legs = legs.len();
        let leg_ids: Vec<InstrumentId> = legs.iter().map(|(id, _)| *id).collect();
        let ratios: Vec<i64> = legs.iter().map(|(_, r)| *r).collect();
        for &r in &ratios {
            assert!(r != 0, "Ratio cannot be zero");
        }
        let timer_name = format!("SPREAD_QUOTE_{spread_instrument_id}");
        Self {
            spread_instrument_id,
            leg_ids,
            ratios,
            is_futures_spread,
            price_precision,
            size_precision,
            price_step: FIXED_PRECISION
                .checked_sub(price_precision)
                .map(|digits| 10_i128.pow(u32::from(digits))),
            size_step: FIXED_PRECISION
                .checked_sub(size_precision)
                .map(|digits| QuantityRaw::pow(10, u32::from(digits))),
            last_quotes: AHashMap::new(),
            mid_prices: vec![0.0; n_legs],
            vegas: vec![0.0; n_legs],
            bid_ask_spreads: vec![0.0; n_legs],
            handler,
            clock,
            historical_mode,
            update_interval_seconds,
            quote_build_delay,
            has_update: false,
            quote_build_error: None,
            timer_name,
            historical_event_at_ts_init: None,
            vega_provider,
            disable_vega_pricing,
            vega_pricing_timeout_seconds,
            vega_pricing_timeout_deadline: UnixNanos::default(),
            price_rounder,
            max_quote_age_ns: None,
            is_running: false,
            aggregator_weak: None,
        }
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
        if self.last_quotes.len() == self.leg_ids.len() {
            self.build_and_send_quote(ts_event);
        }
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

        if self.update_interval_seconds.is_none() && self.last_quotes.len() == self.leg_ids.len() {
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

        if self.last_quotes.len() == self.leg_ids.len() {
            self.build_and_send_quote(event.ts_event);
        }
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

        if self.last_quotes.len() == self.leg_ids.len()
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
            } else if self.last_quotes.len() == self.leg_ids.len() {
                self.build_and_send_quote(event.ts_event);
            }
        }
    }

    /// Builds and sends one spread quote.
    fn build_and_send_quote(&mut self, ts_event: UnixNanos) {
        if !self.has_update {
            return;
        }

        if let Some(max_age) = self.max_quote_age_ns
            && self
                .leg_ids
                .iter()
                .filter_map(|id| self.last_quotes.get(id))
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
            for (idx, &leg_id) in self.leg_ids.iter().enumerate() {
                self.vegas[idx] = self
                    .vega_provider
                    .as_ref()
                    .and_then(|vp| vp.vega_for_leg(leg_id))
                    .filter(|vega| vega.is_finite())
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

        for (idx, (&leg_id, &ratio)) in self.leg_ids.iter().zip(&self.ratios).enumerate() {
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
                let ask_price = tick.ask_price.as_f64();
                let bid_price = tick.bid_price.as_f64();
                self.mid_prices[idx] = f64::midpoint(ask_price, bid_price);
                self.bid_ask_spreads[idx] = ask_price - bid_price;
            }
        }

        Ok((bid_size, ask_size))
    }

    fn create_option_spread_prices(
        &mut self,
        ts_event: UnixNanos,
    ) -> anyhow::Result<(Price, Price)> {
        if self.vegas.contains(&0.0) {
            return self.fallback_vega_pricing(ts_event);
        }

        let (vega_multiplier_sum, mid_multiplier_sum, vega_multiplier_count) =
            (0..self.leg_ids.len())
                .filter_map(|i| {
                    let multiplier = self.bid_ask_spreads[i] / self.vegas[i];
                    (multiplier != 0.0).then(|| {
                        let mid_multiplier = self.mid_prices[i] / self.vegas[i];
                        (multiplier.abs(), mid_multiplier.abs())
                    })
                })
                .fold(
                    (0.0, 0.0, 0_usize),
                    |(sum, mid_sum, count), (multiplier, mid_multiplier)| {
                        (sum + multiplier, mid_sum + mid_multiplier, count + 1)
                    },
                );

        if vega_multiplier_count == 0 {
            return self.fallback_vega_pricing(ts_event);
        }
        let vega_multiplier = vega_multiplier_sum / vega_multiplier_count as f64;
        let spread_vega = self
            .vegas
            .iter()
            .zip(self.ratios.iter())
            .map(|(v, r)| v * (*r as f64))
            .sum::<f64>()
            .abs();
        let bid_ask_spread = spread_vega * vega_multiplier;
        let spread_mid_price: f64 = self
            .mid_prices
            .iter()
            .zip(self.ratios.iter())
            .map(|(m, r)| m * (*r as f64))
            .sum();
        let bid = spread_mid_price - bid_ask_spread * 0.5;
        let ask = spread_mid_price + bid_ask_spread * 0.5;
        if !bid.is_finite() || !ask.is_finite() {
            return self.fallback_vega_pricing(ts_event);
        }

        // Floating-point error in the sums above must not move an on-grid price by a tick.
        // The error of a leg's `ask - bid` scales with its mid price and is divided by its vega.
        // An allowance of at most a quarter step keeps float spacing within 1/64 of the step, so
        // adding it cannot cross the rounded bid and ask. A larger allowance is not applied.
        let gross_price: f64 = self
            .mid_prices
            .iter()
            .zip(self.ratios.iter())
            .map(|(m, r)| (m * (*r as f64)).abs())
            .sum();
        let gross_vega: f64 = self
            .vegas
            .iter()
            .zip(self.ratios.iter())
            .map(|(v, r)| (v * (*r as f64)).abs())
            .sum();
        let mid_multiplier = mid_multiplier_sum / vega_multiplier_count as f64;
        let error_scale = gross_price + gross_vega * (vega_multiplier + mid_multiplier);
        let price_step = 10_f64.powi(-i32::from(self.price_precision));
        let allowance = VEGA_PRICE_ERROR_ULPS * f64::EPSILON * error_scale;
        let allowance = if allowance <= price_step * 0.25 {
            allowance
        } else {
            0.0
        };
        // Retry without the allowance when it alone moves the price out of range
        let limit_raw = |side, price: f64, allowance: f64| {
            price_limit_raw(side, price + allowance, self.price_precision)
                .or_else(|| price_limit_raw(side, price, self.price_precision))
        };
        let raw_bid =
            limit_raw(OrderSide::Buy, bid, allowance).context("vega bid exceeds price range")?;
        let raw_ask =
            limit_raw(OrderSide::Sell, ask, -allowance).context("vega ask exceeds price range")?;
        #[allow(clippy::useless_conversion, reason = "PriceRaw can be i64 or i128")]
        let (bid, ask) = self.round_prices(i128::from(raw_bid), i128::from(raw_ask))?;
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

        for (leg_id, &ratio) in self.leg_ids.iter().zip(&self.ratios) {
            let quote = &self.last_quotes[leg_id];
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
mod tests {
    use std::sync::Arc;

    use nautilus_common::{clock::VirtualClock, timer::TimeEvent};
    use nautilus_core::{UUID4, UnixNanos};
    #[cfg(feature = "defi")]
    use nautilus_model::identifiers::TradeId;
    use nautilus_model::{
        data::{BarSpecification, BarType, QuoteTick},
        enums::{AggregationSource, AggressorSide, BarAggregation, PriceType},
        identifiers::InstrumentId,
        instruments::{CurrencyPair, Equity, Instrument, InstrumentAny, stubs::*},
        types::{Price, Quantity, price::PRICE_RAW_MAX, quantity::QUANTITY_UNDEF},
    };
    use parking_lot::Mutex;
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;

    #[cfg(feature = "defi")]
    #[rstest]
    #[case::ratio_tick(false, PriceType::Last, 3_500_000_000)]
    #[case::ratio_bar(true, PriceType::Last, 3_500_000_000)]
    #[case::ratio_bar_replaced_on_close(true, PriceType::Last, 2_000_000_000)]
    #[case::mid_quote(false, PriceType::Mid, 3_500_000_000)]
    fn test_historical_time_bar_closes_after_rejecting_native_precision(
        equity_aapl: Equity,
        #[case] completed_bar: bool,
        #[case] price_type: PriceType,
        #[case] rejected_ts: u64,
        #[values(17, 18)] precision: u8,
    ) {
        let id = equity_aapl.id();

        let bar_type = BarType::new(
            id,
            BarSpecification::new(1, BarAggregation::Second, price_type),
            AggregationSource::Internal,
        );

        let (handler, record) = recording_handler();
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));

        let mut aggregator = TimeBarAggregator::new(
            bar_type,
            16,
            0,
            Rc::clone(&clock),
            record,
            false,
            true,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            0,
            false,
        );

        aggregator.historical_mode = true;
        let price = Price::from("100.0000000000000000");

        let expected = if price_type == PriceType::Last {
            aggregator.set_adjustment(Decimal::TWO, ContinuousFutureAdjustmentType::ForwardRatio);
            Price::from("200.0000000000000000")
        } else {
            price
        };

        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
        rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
        let first = UnixNanos::from(1_500_000_000);
        let close = UnixNanos::from(2_000_000_000);
        let later = UnixNanos::from(rejected_ts);
        let rejected = Price::from_decimal_dp(123.into(), precision).unwrap();
        let volume = Quantity::from(4);

        rc.borrow_mut().update(price, volume, first);
        if price_type == PriceType::Mid {
            let quote = QuoteTick::new(id, rejected, rejected, volume, volume, later, later);
            rc.borrow_mut().handle_quote(quote);
        } else if completed_bar {
            let bar = Bar::new(
                bar_type, rejected, rejected, rejected, rejected, volume, later, later,
            );

            rc.borrow_mut().update_bar(bar, volume, later);
        } else {
            rc.borrow_mut().update(rejected, volume, later);
        }

        let (high, total_volume) = if later == close {
            assert!(handler.lock().is_empty());
            let replacement = Price::from("150.0000000000000000");
            let size = Quantity::from(6);

            let bar = Bar::new(
                bar_type,
                replacement,
                replacement,
                replacement,
                replacement,
                size,
                close,
                close,
            );

            rc.borrow_mut().update_bar(bar, size, close);
            (Price::from("300.0000000000000000"), Quantity::from(10))
        } else {
            rc.borrow_mut()
                .update(price, volume, UnixNanos::from(2_500_000_000));
            (expected, volume)
        };

        assert_eq!(clock.borrow().timestamp_ns(), later);
        assert_eq!(
            *handler.lock(),
            [Bar::new(
                bar_type,
                expected,
                high,
                expected,
                high,
                total_volume,
                close,
                close,
            )]
        );
    }

    #[rstest]
    #[case::day(BarAggregation::Day, "2026-10-30T16:00:00Z", "2026-11-02T12:00:00Z", ["2026-10-31T04:00:00Z", "2026-11-01T04:00:00Z", "2026-11-02T05:00:00Z"])]
    #[case::month(BarAggregation::Month, "2026-10-15T16:00:00Z", "2027-01-15T12:00:00Z", ["2026-11-01T04:00:00Z", "2026-12-01T05:00:00Z", "2027-01-01T05:00:00Z"])]
    #[case::year(BarAggregation::Year, "2024-06-15T16:00:00Z", "2027-06-15T12:00:00Z", ["2025-01-01T05:00:00Z", "2026-01-01T05:00:00Z", "2027-01-01T05:00:00Z"])]
    #[case::week(BarAggregation::Week, "2026-10-30T16:00:00Z", "2026-11-17T12:00:00Z", ["2026-11-02T05:00:00Z", "2026-11-09T05:00:00Z", "2026-11-16T05:00:00Z"])]
    fn test_time_bar_local_calendar_closes_every_period_across_gap(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
        #[case] start: &str,
        #[case] finish: &str,
        #[case] expected: [&str; 3],
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);

        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(1, aggregation, PriceType::Last),
            AggregationSource::Internal,
        );
        let (handler, record) = recording_handler();

        let mut agg = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::new(RefCell::new(VirtualClock::new())),
            record,
            true,
            true,
            BarIntervalType::LeftOpen,
            None,
            nautilus_core::datetime::get_timezone("America/New_York").unwrap(),
            0,
            false,
        );
        agg.historical_mode = true;
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(agg)));
        rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
        for ts in [start, finish] {
            rc.borrow_mut().update(
                Price::from("103.25"),
                Quantity::from(2),
                UnixNanos::from(ts.parse::<jiff::Timestamp>().unwrap()),
            );
        }

        let bars = handler.lock();
        assert_eq!(bars.len(), 3);

        for (i, expected) in expected.into_iter().enumerate() {
            assert_eq!(
                bars[i],
                Bar::new(
                    bar_type,
                    Price::from("103.25"),
                    Price::from("103.25"),
                    Price::from("103.25"),
                    Price::from("103.25"),
                    Quantity::from(if i == 0 { 2 } else { 0 }),
                    UnixNanos::from(expected.parse::<jiff::Timestamp>().unwrap()),
                    UnixNanos::from(expected.parse::<jiff::Timestamp>().unwrap())
                )
            );
        }
    }

    #[rstest]
    #[case::gap_and_delay((1, BarAggregation::Day), "America/New_York", 9000, 3_600_000_000, ["2026-03-07T12:00:00Z", "2026-03-10T12:00:00Z"], ["2026-03-08T08:30:00Z", "2026-03-09T07:30:00Z", "2026-03-10T07:30:00Z"])]
    #[case::clamped_month((1, BarAggregation::Month), "America/New_York", 2_592_000, 0, ["2026-02-01T12:00:00Z", "2026-05-01T12:00:00Z"], ["2026-02-28T05:00:00Z", "2026-03-31T04:00:00Z", "2026-04-30T04:00:00Z"])]
    #[case::month_leap_to_common_year((1, BarAggregation::Month), "UTC", 5_097_600, 0, ["2024-12-01T12:00:00Z", "2025-03-01T12:00:00Z"], ["2024-12-29T00:00:00Z", "2025-01-29T00:00:00Z", "2025-02-28T00:00:00Z"])]
    #[case::month_common_to_leap_year((1, BarAggregation::Month), "UTC", 5_097_600, 0, ["2023-12-01T12:00:00Z", "2024-03-02T12:00:00Z"], ["2024-01-01T00:00:00Z", "2024-02-01T00:00:00Z", "2024-03-01T00:00:00Z"])]
    #[case::multi_day_large_origin((2, BarAggregation::Day), "America/New_York", 129_600, 0, ["2026-10-30T16:00:00Z", "2026-11-05T17:00:00Z"], ["2026-10-31T16:00:00Z", "2026-11-02T17:00:00Z", "2026-11-04T17:00:00Z"])]
    #[case::multi_week_large_origin((2, BarAggregation::Week), "America/New_York", 907_200, 0, ["2026-10-30T16:00:00Z", "2026-12-04T17:00:00Z"], ["2026-11-05T17:00:00Z", "2026-11-19T17:00:00Z", "2026-12-03T17:00:00Z"])]
    #[case::multi_year_large_origin((2, BarAggregation::Year), "UTC", 43_200_000, 0, ["2026-01-01T12:00:00Z", "2031-06-01T12:00:00Z"], ["2027-05-16T00:00:00Z", "2029-05-15T00:00:00Z", "2031-05-16T00:00:00Z"])]
    fn test_time_bar_calendar_preserves_origin_and_delay(
        equity_aapl: Equity,
        #[case] interval: (usize, BarAggregation),
        #[case] zone: &str,
        #[case] origin_secs: i64,
        #[case] delay_micros: u64,
        #[case] window: [&str; 2],
        #[case] expected: [&str; 3],
    ) {
        let bar_type = BarType::new(
            equity_aapl.id,
            BarSpecification::new(interval.0, interval.1, PriceType::Last),
            AggregationSource::Internal,
        );
        let (handler, record) = recording_handler();

        let mut agg = TimeBarAggregator::new(
            bar_type,
            equity_aapl.price_precision,
            equity_aapl.size_precision(),
            Rc::new(RefCell::new(VirtualClock::new())),
            record,
            true,
            true,
            BarIntervalType::LeftOpen,
            Some(SignedDuration::from_secs(origin_secs)),
            nautilus_core::datetime::get_timezone(zone).unwrap(),
            delay_micros,
            false,
        );
        agg.historical_mode = true;
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(agg)));
        rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
        for ts in window {
            rc.borrow_mut().update(
                Price::from("103.25"),
                Quantity::from(2),
                UnixNanos::from(ts.parse::<jiff::Timestamp>().unwrap()),
            );
        }

        let expected: Vec<Bar> = expected
            .into_iter()
            .enumerate()
            .map(|(i, ts)| {
                let ts = UnixNanos::from(ts.parse::<jiff::Timestamp>().unwrap());

                Bar::new(
                    bar_type,
                    Price::from("103.25"),
                    Price::from("103.25"),
                    Price::from("103.25"),
                    Price::from("103.25"),
                    Quantity::from(if i == 0 { 2 } else { 0 }),
                    ts,
                    ts,
                )
            })
            .collect();

        assert_eq!(*handler.lock(), expected);
    }

    #[rstest]
    #[case::day(
        BarAggregation::Day,
        "America/New_York",
        "2026-11-02T05:00:00Z",
        "2026-10-31T04:00:00Z"
    )]
    #[case::week(
        BarAggregation::Week,
        "America/New_York",
        "2026-11-09T05:00:00Z",
        "2026-10-26T04:00:00Z"
    )]
    #[case::year(
        BarAggregation::Year,
        "UTC",
        "2026-01-01T00:00:00Z",
        "2024-01-01T00:00:00Z"
    )]
    fn test_time_bar_calendar_first_open_spans_full_step(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
        #[case] zone: &str,
        #[case] now: &str,
        #[case] previous_open: &str,
    ) {
        let bar_type = BarType::new(
            equity_aapl.id,
            BarSpecification::new(2, aggregation, PriceType::Last),
            AggregationSource::Internal,
        );
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let now = UnixNanos::from(now.parse::<jiff::Timestamp>().unwrap());
        clock.borrow_mut().set_time(now);
        let (handler, record) = recording_handler();

        let agg = TimeBarAggregator::new(
            bar_type,
            equity_aapl.price_precision,
            equity_aapl.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true,
            false,
            BarIntervalType::LeftOpen,
            None,
            nautilus_core::datetime::get_timezone(zone).unwrap(),
            0,
            false,
        );
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(agg)));
        rc.borrow_mut()
            .as_any_mut()
            .downcast_mut::<TimeBarAggregator>()
            .unwrap()
            .start_timer_internal(Some(Rc::clone(&rc)));
        rc.borrow_mut()
            .update(Price::from("103.25"), Quantity::from(2), now);
        let events = clock.borrow_mut().advance_time(now, true);
        let callbacks = clock.borrow().match_handlers(events);
        for callback in callbacks {
            callback.callback.call(callback.event);
        }

        assert_eq!(
            *handler.lock(),
            vec![Bar::new(
                bar_type,
                Price::from("103.25"),
                Price::from("103.25"),
                Price::from("103.25"),
                Price::from("103.25"),
                Quantity::from(2),
                UnixNanos::from(previous_open.parse::<jiff::Timestamp>().unwrap()),
                now
            )]
        );
    }

    #[rstest]
    fn test_time_bar_timer_callback_does_not_retain_aggregator(equity_aapl: Equity) {
        let bar_type = BarType::new(
            equity_aapl.id,
            BarSpecification::new(1, BarAggregation::Second, PriceType::Last),
            AggregationSource::Internal,
        );

        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let aggregator = TimeBarAggregator::new(
            bar_type,
            equity_aapl.price_precision,
            equity_aapl.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            |_bar: Bar| {},
            false,
            true,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            0,
            false,
        );

        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
        let weak = Rc::downgrade(&rc);
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        drop(rc);

        assert!(weak.upgrade().is_none());
        let events = clock
            .borrow_mut()
            .advance_time(UnixNanos::from(1_000_000_000), true);
        let callbacks = clock.borrow().match_handlers(events);
        assert_eq!(callbacks.len(), 2);

        for callback in callbacks {
            callback.callback.call(callback.event);
        }
    }

    #[rstest]
    #[case::day(BarAggregation::Day, "2026-10-31T04:00:00Z", "2026-11-01T04:00:00Z")]
    #[case::week(BarAggregation::Week, "2026-11-02T05:00:00Z", "2026-11-09T05:00:00Z")]
    #[case::month(BarAggregation::Month, "2026-11-01T04:00:00Z", "2026-12-01T05:00:00Z")]
    #[case::year(BarAggregation::Year, "2027-01-01T05:00:00Z", "2028-01-01T05:00:00Z")]
    fn test_time_bar_stopped_calendar_timer_ignores_queued_event(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
        #[case] first: &str,
        #[case] following: &str,
    ) {
        let bar_type = BarType::new(
            equity_aapl.id,
            BarSpecification::new(1, aggregation, PriceType::Last),
            AggregationSource::Internal,
        );
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let now = UnixNanos::from("2026-10-30T16:00:00Z".parse::<jiff::Timestamp>().unwrap());
        let first = UnixNanos::from(first.parse::<jiff::Timestamp>().unwrap());
        let following = UnixNanos::from(following.parse::<jiff::Timestamp>().unwrap());
        clock.borrow_mut().set_time(now);

        let aggregator = TimeBarAggregator::new(
            bar_type,
            equity_aapl.price_precision,
            equity_aapl.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            |_bar: Bar| {},
            true,
            true,
            BarIntervalType::LeftOpen,
            None,
            nautilus_core::datetime::get_timezone("America/New_York").unwrap(),
            0,
            false,
        );
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
        let timer_name = format!("TIME_BAR_{bar_type}");
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(first));
        let events = clock.borrow_mut().advance_time(first, true);
        let callbacks = clock.borrow().match_handlers(events);
        rc.borrow_mut().stop();

        for callback in callbacks {
            callback.callback.call(callback.event);
        }

        assert_eq!(clock.borrow().timer_count(), 0);
        assert_eq!(clock.borrow().next_time_ns(&timer_name), None);

        clock.borrow_mut().set_time(first + DurationNanos::new(1));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        assert_eq!(clock.borrow().timer_count(), 1);
        assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(following));
    }

    #[rstest]
    #[case::day(
        BarAggregation::Day,
        "2026-10-31T04:00:00Z",
        "2026-11-01T04:00:00Z",
        "2026-11-02T05:00:00Z"
    )]
    #[case::week(
        BarAggregation::Week,
        "2026-11-02T05:00:00Z",
        "2026-11-09T05:00:00Z",
        "2026-11-16T05:00:00Z"
    )]
    #[case::month(
        BarAggregation::Month,
        "2026-11-01T04:00:00Z",
        "2026-12-01T05:00:00Z",
        "2027-01-01T05:00:00Z"
    )]
    #[case::year(
        BarAggregation::Year,
        "2027-01-01T05:00:00Z",
        "2028-01-01T05:00:00Z",
        "2029-01-01T05:00:00Z"
    )]
    #[case::hour(
        BarAggregation::Hour,
        "2026-10-30T16:00:00Z",
        "2026-10-30T17:00:00Z",
        "2026-10-30T18:00:00Z"
    )]
    fn test_time_bar_restarted_timer_ignores_previous_registration_event(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
        #[case] first: &str,
        #[case] following: &str,
        #[case] after_restart: &str,
        #[values(true, false)] stop_before_restart: bool,
    ) {
        let bar_type = BarType::new(
            equity_aapl.id,
            BarSpecification::new(1, aggregation, PriceType::Last),
            AggregationSource::Internal,
        );
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let now = UnixNanos::from("2026-10-30T16:00:00Z".parse::<jiff::Timestamp>().unwrap());
        let first = UnixNanos::from(first.parse::<jiff::Timestamp>().unwrap());
        let following = UnixNanos::from(following.parse::<jiff::Timestamp>().unwrap());
        let after_restart = UnixNanos::from(after_restart.parse::<jiff::Timestamp>().unwrap());
        clock.borrow_mut().set_time(now);
        let (handler, record) = recording_handler();

        let aggregator = TimeBarAggregator::new(
            bar_type,
            equity_aapl.price_precision,
            equity_aapl.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true,
            false,
            BarIntervalType::LeftOpen,
            None,
            nautilus_core::datetime::get_timezone("America/New_York").unwrap(),
            0,
            false,
        );
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
        let timer_name = format!("TIME_BAR_{bar_type}");
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(first));
        let events = clock.borrow_mut().advance_time(first, true);
        let callbacks = clock.borrow().match_handlers(events);

        if stop_before_restart {
            rc.borrow_mut().stop();
        }

        clock
            .borrow_mut()
            .set_time(following + DurationNanos::new(1));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        assert_eq!(
            clock.borrow().next_time_ns(&timer_name),
            Some(after_restart)
        );
        rc.borrow_mut().update(
            Price::from("103.25"),
            Quantity::from(2),
            following + DurationNanos::new(1),
        );
        {
            let _aggregator = rc.borrow_mut();

            for callback in callbacks {
                callback.callback.call(callback.event);
            }
        }

        assert_eq!(*handler.lock(), Vec::<Bar>::new());
        assert_eq!(clock.borrow().timer_count(), 1);
        assert_eq!(
            clock.borrow().next_time_ns(&timer_name),
            Some(after_restart)
        );
        let events = clock.borrow_mut().advance_time(after_restart, true);
        let callbacks = clock.borrow().match_handlers(events);
        for callback in callbacks {
            callback.callback.call(callback.event);
        }

        assert_eq!(
            *handler.lock(),
            vec![Bar::new(
                bar_type,
                Price::from("103.25"),
                Price::from("103.25"),
                Price::from("103.25"),
                Price::from("103.25"),
                Quantity::from(2),
                following,
                after_restart,
            )]
        );
    }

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
        assert!(bar.high > bar.low);
        assert_eq!(bar.open, Price::from("100.00"));
        assert_eq!(bar.high, Price::from("105.00"));
        assert_eq!(bar.low, Price::from("95.00"));
        assert_eq!(bar.close, Price::from("105.00"));
    }

    #[rstest]
    fn test_update_ignores_earlier_timestamps(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(100, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
        );

        builder.update(Price::from("1.00000"), Quantity::from(1), 1_000.into());
        builder.update(Price::from("1.00001"), Quantity::from(1), 500.into());

        assert_eq!(builder.ts_last, 1_000);
        assert_eq!(builder.count, 1);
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
    fn test_bar_builder_single_update_when_timestamp_less_than_last_update_ignores(
        equity_aapl: Equity,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(3, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        let mut builder = BarBuilder::new(bar_type, 2, 0);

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
    #[should_panic]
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

    #[cfg(feature = "defi")]
    #[rstest]
    #[case(BarAggregation::Tick)]
    #[case(BarAggregation::TickImbalance)]
    #[case(BarAggregation::TickRuns)]
    fn test_bar_aggregator_rejects_incompatible_trade_size_before_accumulating(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
        #[values((16, 18), (17, 18), (18, 17))] precisions: (u8, u8),
    ) {
        let id = equity_aapl.id();

        let bar_type = BarType::new(
            id,
            BarSpecification::new(2, aggregation, PriceType::Last),
            AggregationSource::Internal,
        );

        let (handler, record) = recording_handler();
        let (size_precision, rejected_precision) = precisions;

        let mut aggregator: Box<dyn BarAggregator> = match aggregation {
            BarAggregation::Tick => {
                Box::new(TickBarAggregator::new(bar_type, 2, size_precision, record))
            }
            BarAggregation::TickImbalance => Box::new(TickImbalanceBarAggregator::new(
                bar_type,
                2,
                size_precision,
                record,
            )),
            BarAggregation::TickRuns => Box::new(TickRunsBarAggregator::new(
                bar_type,
                2,
                size_precision,
                record,
            )),
            _ => unreachable!(),
        };

        let size = Quantity::from_decimal_dp(Decimal::ONE, size_precision).unwrap();
        let rejected = Quantity::from_decimal_dp(Decimal::ONE, rejected_precision).unwrap();
        let first = Price::from("100.00");
        let last = Price::from("103.00");

        for (ts, price, size, side) in [
            (1_u64, first, size, AggressorSide::Buy),
            (2, Price::from("200.00"), rejected, AggressorSide::Sell),
            (3, last, size, AggressorSide::Buy),
        ] {
            aggregator.handle_trade(TradeTick::new(
                id,
                price,
                size,
                side,
                TradeId::new("VOLUME"),
                ts.into(),
                ts.into(),
            ));
        }

        assert_eq!(
            *handler.lock(),
            [Bar::new(
                bar_type,
                first,
                last,
                first,
                last,
                size + size,
                3.into(),
                3.into()
            )]
        );
    }

    #[cfg(feature = "defi")]
    #[rstest]
    #[case(BarAggregation::Tick, 2)]
    #[case(BarAggregation::Renko, 1)]
    fn test_bar_aggregator_rejects_incompatible_trade_price_before_accumulating(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
        #[case] step: usize,
        #[values((16, 18), (17, 18), (18, 17))] precisions: (u8, u8),
    ) {
        let id = equity_aapl.id();

        let bar_type = BarType::new(
            id,
            BarSpecification::new(step, aggregation, PriceType::Last),
            AggregationSource::Internal,
        );

        let (handler, record) = recording_handler();
        let (precision, rejected_precision) = precisions;
        let first = Price::from_decimal_dp(Decimal::ONE, precision).unwrap();
        let last = Price::from_decimal_dp(Decimal::TWO, precision).unwrap();
        let rejected = Price::from_decimal_dp(10.into(), rejected_precision).unwrap();

        let mut aggregator: Box<dyn BarAggregator> = match aggregation {
            BarAggregation::Tick => {
                Box::new(TickBarAggregator::new(bar_type, precision, 0, record))
            }
            BarAggregation::Renko => Box::new(RenkoBarAggregator::new(
                bar_type, precision, 0, first, record,
            )),
            _ => unreachable!(),
        };

        for (ts, price, size) in [(1_u64, first, 1), (2, rejected, 9), (3, last, 2)] {
            aggregator.handle_trade(TradeTick::new(
                id,
                price,
                Quantity::from(size),
                AggressorSide::Buy,
                TradeId::new("PRICE"),
                ts.into(),
                ts.into(),
            ));
        }

        let bars = handler.lock();
        assert_eq!(
            *bars,
            [Bar::new(
                bar_type,
                first,
                last,
                first,
                last,
                Quantity::from(3),
                3.into(),
                3.into()
            )]
        );
        let bar = &bars[0];
        assert_eq!(
            [
                bar.open.precision,
                bar.high.precision,
                bar.low.precision,
                bar.close.precision
            ],
            [precision; 4]
        );
    }

    #[cfg(feature = "defi")]
    #[rstest]
    #[case(BarAggregation::Volume)]
    #[case(BarAggregation::VolumeImbalance)]
    #[case(BarAggregation::VolumeRuns)]
    fn test_volume_aggregators_preserve_legacy_native_raw_threshold(
        #[case] aggregation: BarAggregation,
        equity_aapl: Equity,
    ) {
        let bar_type = BarType::new(
            equity_aapl.id(),
            BarSpecification::new(1, aggregation, PriceType::Last),
            AggregationSource::Internal,
        );
        let (handler, record) = recording_handler();

        let mut aggregator: Box<dyn BarAggregator> = match aggregation {
            BarAggregation::Volume => Box::new(VolumeBarAggregator::new(bar_type, 2, 18, record)),
            BarAggregation::VolumeImbalance => {
                Box::new(VolumeImbalanceBarAggregator::new(bar_type, 2, 18, record))
            }
            BarAggregation::VolumeRuns => {
                Box::new(VolumeRunsBarAggregator::new(bar_type, 2, 18, record))
            }
            _ => unreachable!(),
        };

        // Preserve the legacy threshold: 0.01 native units for a step of one
        let size = Quantity::from_raw(FIXED_SCALAR as QuantityRaw, 18);
        aggregator.handle_trade(TradeTick {
            price: Price::from("1.00"),
            size,
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        });

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].volume, size);
        assert_eq!(bars[0].volume.precision, 18);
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

    #[rstest]
    fn test_forming_tick_bar_handles_mixed_price_precision(equity_aapl: Equity) {
        let bar_spec = BarSpecification::new(3, BarAggregation::Tick, PriceType::Last);
        let bar_type = BarType::new(equity_aapl.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickBarAggregator::new(
            bar_type,
            equity_aapl.price_precision(),
            equity_aapl.size_precision(),
            record,
        );

        let open = Price::from("100.00");
        let close = Price::from("101.00");

        aggregator.update(open, Quantity::from(2), 10.into());
        aggregator.update(Price::from("100.0"), Quantity::from(3), 20.into());
        let forming = aggregator.bar_forming().unwrap();
        aggregator.update(close, Quantity::from(7), 30.into());

        assert_eq!(
            forming,
            Bar::new(
                bar_type,
                open,
                open,
                open,
                open,
                Quantity::from(5),
                20.into(),
                20.into()
            )
        );
        assert_eq!(forming.close.precision, open.precision);
        assert_eq!(
            handler.lock().as_slice(),
            [Bar::new(
                bar_type,
                open,
                close,
                open,
                close,
                Quantity::from(12),
                30.into(),
                30.into()
            )]
        );
    }

    #[rstest]
    fn test_tick_bar_aggregator_handle_trade_when_step_count_below_threshold(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(3, BarAggregation::Tick, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let trade = TradeTick::default();
        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 0);
    }

    #[rstest]
    fn test_tick_bar_aggregator_handle_trade_when_step_count_reached(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(3, BarAggregation::Tick, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let trade = TradeTick::default();
        aggregator.handle_trade(trade);
        aggregator.handle_trade(trade);
        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        let bar = handler_guard.first().unwrap();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(bar.open, trade.price);
        assert_eq!(bar.high, trade.price);
        assert_eq!(bar.low, trade.price);
        assert_eq!(bar.close, trade.price);
        assert_eq!(bar.volume, Quantity::from(300000));
        assert_eq!(bar.ts_event, trade.ts_event);
        assert_eq!(bar.ts_init, trade.ts_init);
    }

    #[rstest]
    fn test_tick_bar_aggregator_aggregates_to_step_size(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(3, BarAggregation::Tick, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        aggregator.update(
            Price::from("1.00001"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        aggregator.update(
            Price::from("1.00002"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );
        aggregator.update(
            Price::from("1.00003"),
            Quantity::from(1),
            UnixNanos::from(2000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);

        let bar = handler_guard.first().unwrap();
        assert_eq!(bar.open, Price::from("1.00001"));
        assert_eq!(bar.high, Price::from("1.00003"));
        assert_eq!(bar.low, Price::from("1.00001"));
        assert_eq!(bar.close, Price::from("1.00003"));
        assert_eq!(bar.volume, Quantity::from(3));
    }

    #[rstest]
    fn test_tick_bar_aggregator_resets_after_bar_created(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::Tick, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        aggregator.update(
            Price::from("1.00001"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        aggregator.update(
            Price::from("1.00002"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );
        aggregator.update(
            Price::from("1.00003"),
            Quantity::from(1),
            UnixNanos::from(2000),
        );
        aggregator.update(
            Price::from("1.00004"),
            Quantity::from(1),
            UnixNanos::from(3000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);

        let bar1 = &handler_guard[0];
        assert_eq!(bar1.open, Price::from("1.00001"));
        assert_eq!(bar1.close, Price::from("1.00002"));
        assert_eq!(bar1.volume, Quantity::from(2));

        let bar2 = &handler_guard[1];
        assert_eq!(bar2.open, Price::from("1.00003"));
        assert_eq!(bar2.close, Price::from("1.00004"));
        assert_eq!(bar2.volume, Quantity::from(2));
    }

    #[rstest]
    #[case(PriceType::Bid, Price::from("100.00"), Quantity::from(10))]
    #[case(PriceType::Ask, Price::from("102.00"), Quantity::from(14))]
    #[case(PriceType::Mid, Price::from("101.000"), Quantity::from("12.0"))]
    fn test_bar_aggregator_handle_quote_selects_price_and_size(
        equity_aapl: Equity,
        #[case] price_type: PriceType,
        #[case] expected_price: Price,
        #[case] expected_size: Quantity,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(1, BarAggregation::Tick, price_type),
            AggregationSource::Internal,
        );
        let (handler, record) = recording_handler();
        let mut aggregator = TickBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );
        let ts_init = UnixNanos::from(2_000);
        let quote = QuoteTick::new(
            instrument.id(),
            Price::from("100.00"),
            Price::from("102.00"),
            Quantity::from(10),
            Quantity::from(14),
            UnixNanos::from(1_000),
            ts_init,
        );

        aggregator.handle_quote(quote);

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].open, expected_price);
        assert_eq!(bars[0].high, expected_price);
        assert_eq!(bars[0].low, expected_price);
        assert_eq!(bars[0].close, expected_price);
        assert_eq!(bars[0].volume, expected_size);
        assert_eq!(bars[0].ts_event, ts_init);
        assert_eq!(bars[0].ts_init, ts_init);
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
    fn test_bar_aggregator_handle_quote_rejects_last_price(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(1, BarAggregation::Tick, PriceType::Last),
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
    }

    #[rstest]
    fn test_non_time_bar_aggregators_use_historical_handler(
        equity_aapl: Equity,
        audusd_sim: CurrencyPair,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let instrument_id = instrument.id();
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();
        let make_sink = |bars: Arc<Mutex<Vec<Bar>>>| {
            move |bar: Bar| {
                bars.lock().push(bar);
            }
        };
        let make_trade = |price: &str, size: i64, ts: u64| TradeTick {
            instrument_id,
            price: Price::from(price),
            size: Quantity::from(size),
            aggressor_side: AggressorSide::Buy,
            ts_event: UnixNanos::from(ts),
            ts_init: UnixNanos::from(ts),
            ..TradeTick::default()
        };

        macro_rules! assert_historical_sink_receives {
            ($name:expr, $aggregator:expr, $update:expr) => {{
                let initial_bars = Arc::new(Mutex::new(Vec::new()));
                let historical_bars = Arc::new(Mutex::new(Vec::new()));
                let mut aggregator = $aggregator(Arc::clone(&initial_bars));
                aggregator
                    .set_historical_mode(true, Box::new(make_sink(Arc::clone(&historical_bars))));
                {
                    let aggregator: &mut dyn BarAggregator = &mut aggregator;
                    $update(aggregator);
                }

                assert_eq!(initial_bars.lock().len(), 0, "{}", $name,);
                assert_eq!(historical_bars.lock().len(), 1, "{}", $name,);
            }};
        }

        let tick_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
        );
        assert_historical_sink_receives!(
            "TickBarAggregator",
            |bars| TickBarAggregator::new(
                tick_type,
                price_precision,
                size_precision,
                make_sink(bars)
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.handle_trade(make_trade("100.00", 1, 1_000));
            }
        );

        let tick_imbalance_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::TickImbalance, PriceType::Last),
            AggregationSource::Internal,
        );
        assert_historical_sink_receives!(
            "TickImbalanceBarAggregator",
            |bars| TickImbalanceBarAggregator::new(
                tick_imbalance_type,
                price_precision,
                size_precision,
                make_sink(bars),
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.handle_trade(make_trade("100.00", 1, 1_000));
            }
        );

        let tick_runs_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::TickRuns, PriceType::Last),
            AggregationSource::Internal,
        );
        assert_historical_sink_receives!(
            "TickRunsBarAggregator",
            |bars| TickRunsBarAggregator::new(
                tick_runs_type,
                price_precision,
                size_precision,
                make_sink(bars),
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.handle_trade(make_trade("100.00", 1, 1_000));
            }
        );

        let volume_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::Volume, PriceType::Last),
            AggregationSource::Internal,
        );
        assert_historical_sink_receives!(
            "VolumeBarAggregator",
            |bars| VolumeBarAggregator::new(
                volume_type,
                price_precision,
                size_precision,
                make_sink(bars),
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.handle_trade(make_trade("100.00", 1, 1_000));
            }
        );

        let volume_imbalance_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::VolumeImbalance, PriceType::Last),
            AggregationSource::Internal,
        );
        assert_historical_sink_receives!(
            "VolumeImbalanceBarAggregator",
            |bars| VolumeImbalanceBarAggregator::new(
                volume_imbalance_type,
                price_precision,
                size_precision,
                make_sink(bars),
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.handle_trade(make_trade("100.00", 1, 1_000));
            }
        );

        let volume_runs_type = BarType::new(
            instrument_id,
            BarSpecification::new(1, BarAggregation::VolumeRuns, PriceType::Last),
            AggregationSource::Internal,
        );
        assert_historical_sink_receives!(
            "VolumeRunsBarAggregator",
            |bars| VolumeRunsBarAggregator::new(
                volume_runs_type,
                price_precision,
                size_precision,
                make_sink(bars),
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.handle_trade(make_trade("100.00", 1, 1_000));
            }
        );

        let value_type = BarType::new(
            instrument_id,
            BarSpecification::new(100, BarAggregation::Value, PriceType::Last),
            AggregationSource::Internal,
        );
        assert_historical_sink_receives!(
            "ValueBarAggregator",
            |bars| ValueBarAggregator::new(
                value_type,
                price_precision,
                size_precision,
                make_sink(bars)
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.handle_trade(make_trade("100.00", 1, 1_000));
            }
        );

        let value_imbalance_type = BarType::new(
            instrument_id,
            BarSpecification::new(100, BarAggregation::ValueImbalance, PriceType::Last),
            AggregationSource::Internal,
        );
        assert_historical_sink_receives!(
            "ValueImbalanceBarAggregator",
            |bars| ValueImbalanceBarAggregator::new(
                value_imbalance_type,
                price_precision,
                size_precision,
                make_sink(bars),
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.handle_trade(make_trade("100.00", 1, 1_000));
            }
        );

        let value_runs_type = BarType::new(
            instrument_id,
            BarSpecification::new(100, BarAggregation::ValueRuns, PriceType::Last),
            AggregationSource::Internal,
        );
        assert_historical_sink_receives!(
            "ValueRunsBarAggregator",
            |bars| ValueRunsBarAggregator::new(
                value_runs_type,
                price_precision,
                size_precision,
                make_sink(bars),
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.handle_trade(make_trade("100.00", 1, 1_000));
            }
        );

        let fx = InstrumentAny::CurrencyPair(audusd_sim);
        let renko_type = BarType::new(
            fx.id(),
            BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid),
            AggregationSource::Internal,
        );
        let fx_price_precision = fx.price_precision();
        let fx_size_precision = fx.size_precision();
        let fx_price_increment = fx.price_increment();
        assert_historical_sink_receives!(
            "RenkoBarAggregator",
            |bars| RenkoBarAggregator::new(
                renko_type,
                fx_price_precision,
                fx_size_precision,
                fx_price_increment,
                make_sink(bars),
            ),
            |aggregator: &mut dyn BarAggregator| {
                aggregator.update(
                    Price::from("1.00000"),
                    Quantity::from(1),
                    UnixNanos::from(1_000),
                );
                aggregator.update(
                    Price::from("1.00010"),
                    Quantity::from(1),
                    UnixNanos::from(2_000),
                );
            }
        );
    }

    #[rstest]
    fn test_tick_imbalance_bar_aggregator_emits_at_threshold(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::TickImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let trade = TradeTick::default();
        aggregator.handle_trade(trade);
        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        let bar = handler_guard.first().unwrap();
        assert_eq!(bar.volume, Quantity::from(200000));
    }

    #[rstest]
    fn test_tick_imbalance_bar_aggregator_handles_seller_direction(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::TickImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let sell = TradeTick {
            aggressor_side: AggressorSide::Sell,
            ..TradeTick::default()
        };

        aggregator.handle_trade(sell);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
    }

    #[rstest]
    fn test_tick_runs_bar_aggregator_resets_on_side_change(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::TickRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            instrument_id: instrument.id(),
            price: Price::from("100.00"),
            size: Quantity::from(1),
            ts_event: UnixNanos::from(1_000),
            ts_init: UnixNanos::from(1_000),
            ..TradeTick::default()
        };
        let sell_one = TradeTick {
            price: Price::from("200.00"),
            size: Quantity::from(2),
            aggressor_side: AggressorSide::Sell,
            ts_event: UnixNanos::from(2_000),
            ts_init: UnixNanos::from(2_000),
            ..buy
        };
        let sell_two = TradeTick {
            price: Price::from("201.00"),
            size: Quantity::from(3),
            ts_event: UnixNanos::from(3_000),
            ts_init: UnixNanos::from(3_000),
            ..sell_one
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(sell_one);
        aggregator.handle_trade(sell_two);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(handler_guard[0].open, Price::from("200.00"));
        assert_eq!(handler_guard[0].high, Price::from("201.00"));
        assert_eq!(handler_guard[0].low, Price::from("200.00"));
        assert_eq!(handler_guard[0].close, Price::from("201.00"));
        assert_eq!(handler_guard[0].volume, Quantity::from(5));
        assert_eq!(handler_guard[0].ts_event, UnixNanos::from(3_000));
        assert_eq!(handler_guard[0].ts_init, UnixNanos::from(3_000));
    }

    #[rstest]
    fn test_tick_runs_bar_aggregator_volume_conservation(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::TickRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            size: Quantity::from(1),
            ..TradeTick::default()
        };
        let sell = TradeTick {
            aggressor_side: AggressorSide::Sell,
            size: Quantity::from(1),
            ..buy
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(buy);
        aggregator.handle_trade(sell);
        aggregator.handle_trade(sell);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        assert_eq!(handler_guard[0].volume, Quantity::from(2));
        assert_eq!(handler_guard[1].volume, Quantity::from(2));
    }

    #[rstest]
    fn test_volume_bar_aggregator_builds_multiple_bars_from_large_update(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::Volume, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let price = Price::from("1.00001");
        let now = UnixNanos::from(1);
        aggregator.update(price, Quantity::from(25), now);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        let bar1 = &handler_guard[0];
        assert_eq!(bar1.volume, Quantity::from(10));
        let bar2 = &handler_guard[1];
        assert_eq!(bar2.volume, Quantity::from(10));
        assert_eq!(
            aggregator.bar_forming(),
            Some(Bar::new(
                bar_type,
                price,
                price,
                price,
                price,
                Quantity::from(5),
                now,
                now,
            )),
        );
    }

    #[rstest]
    fn test_volume_bar_aggregator_zero_size_update_is_noop(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::Volume, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        aggregator.update(
            Price::from("100.00"),
            Quantity::from(0),
            UnixNanos::default(),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 0);
    }

    #[rstest]
    fn test_volume_bar_aggregator_ignores_out_of_order_update(equity_aapl: Equity) {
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

        aggregator.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(1_000),
        );
        aggregator.update(
            Price::from("200.00"),
            Quantity::from(3),
            UnixNanos::from(500),
        );

        let handler_guard = handler.lock();
        assert!(handler_guard.is_empty());
        assert_eq!(aggregator.core.builder.count, 1);
        assert_eq!(aggregator.core.builder.volume, Quantity::from(1));
        assert_eq!(aggregator.core.builder.close, Some(Price::from("100.00")));
        assert_eq!(aggregator.core.builder.ts_last, UnixNanos::from(1_000));
    }

    #[rstest]
    fn test_volume_bar_aggregator_ignores_out_of_order_bar(equity_aapl: Equity) {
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

        aggregator.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(1_000),
        );
        let stale_bar = Bar::new(
            bar_type,
            Price::from("200.00"),
            Price::from("201.00"),
            Price::from("199.00"),
            Price::from("200.50"),
            Quantity::from(3),
            UnixNanos::from(500),
            UnixNanos::from(500),
        );
        aggregator.update_bar(stale_bar, stale_bar.volume, stale_bar.ts_init);

        let handler_guard = handler.lock();
        assert!(handler_guard.is_empty());
        assert_eq!(aggregator.core.builder.count, 1);
        assert_eq!(aggregator.core.builder.volume, Quantity::from(1));
        assert_eq!(aggregator.core.builder.close, Some(Price::from("100.00")));
        assert_eq!(aggregator.core.builder.ts_last, UnixNanos::from(1_000));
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
    #[case(BarAggregation::TickImbalance)]
    #[case(BarAggregation::TickRuns)]
    #[case(BarAggregation::VolumeRuns)]
    #[case(BarAggregation::ValueImbalance)]
    #[case(BarAggregation::ValueRuns)]
    fn test_stateful_trade_aggregators_ignore_out_of_order_trade(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let (step, price) = match aggregation {
            BarAggregation::ValueImbalance | BarAggregation::ValueRuns => {
                (100, Price::from("50.00"))
            }
            _ => (2, Price::from("100.00")),
        };
        let bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(step, aggregation, PriceType::Last),
            AggregationSource::Internal,
        );
        let (handler, record) = recording_handler();
        let make_handler = record;
        let mut aggregator: Box<dyn BarAggregator> = match aggregation {
            BarAggregation::TickImbalance => Box::new(TickImbalanceBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                make_handler,
            )),
            BarAggregation::TickRuns => Box::new(TickRunsBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                make_handler,
            )),
            BarAggregation::VolumeRuns => Box::new(VolumeRunsBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                make_handler,
            )),
            BarAggregation::ValueImbalance => Box::new(ValueImbalanceBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                make_handler,
            )),
            BarAggregation::ValueRuns => Box::new(ValueRunsBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                make_handler,
            )),
            _ => unreachable!(),
        };
        let first = TradeTick {
            instrument_id: instrument.id(),
            price,
            size: Quantity::from(1),
            aggressor_side: AggressorSide::Buy,
            ts_event: UnixNanos::from(1_000),
            ts_init: UnixNanos::from(1_000),
            ..TradeTick::default()
        };
        let stale = TradeTick {
            price: Price::from("999.00"),
            ts_event: UnixNanos::from(500),
            ts_init: UnixNanos::from(500),
            ..first
        };
        let second = TradeTick {
            ts_event: UnixNanos::from(2_000),
            ts_init: UnixNanos::from(2_000),
            ..first
        };

        aggregator.handle_trade(first);
        aggregator.handle_trade(stale);
        aggregator.handle_trade(second);

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].open, price);
        assert_eq!(bars[0].high, price);
        assert_eq!(bars[0].low, price);
        assert_eq!(bars[0].close, price);
        assert_eq!(bars[0].volume, Quantity::from(2));
        assert_eq!(bars[0].ts_event, UnixNanos::from(2_000));
        assert_eq!(bars[0].ts_init, UnixNanos::from(2_000));
    }

    #[rstest]
    fn test_volume_bar_aggregator_exact_threshold_emits_single_bar(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::Volume, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        aggregator.update(
            Price::from("100.00"),
            Quantity::from(7),
            UnixNanos::from(1_000),
        );
        aggregator.update(
            Price::from("101.00"),
            Quantity::from(3),
            UnixNanos::from(2_000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(handler_guard[0].volume, Quantity::from(10));
        assert_eq!(handler_guard[0].close, Price::from("101.00"));
    }

    #[rstest]
    fn test_volume_bar_aggregator_step_of_one_emits_per_unit(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Volume, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        aggregator.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::default(),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(handler_guard[0].volume, Quantity::from(1));
    }

    #[rstest]
    fn test_volume_runs_bar_aggregator_side_change_resets(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::VolumeRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            instrument_id: instrument.id(),
            price: Price::from("100.00"),
            size: Quantity::from(4),
            ts_event: UnixNanos::from(1_000),
            ts_init: UnixNanos::from(1_000),
            ..TradeTick::default()
        };
        let sell_one = TradeTick {
            price: Price::from("200.00"),
            size: Quantity::from(6),
            aggressor_side: AggressorSide::Sell,
            ts_event: UnixNanos::from(2_000),
            ts_init: UnixNanos::from(2_000),
            ..buy
        };
        let sell_two = TradeTick {
            price: Price::from("201.00"),
            size: Quantity::from(4),
            ts_event: UnixNanos::from(3_000),
            ts_init: UnixNanos::from(3_000),
            ..sell_one
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(sell_one);
        aggregator.handle_trade(sell_two);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(handler_guard[0].open, Price::from("200.00"));
        assert_eq!(handler_guard[0].high, Price::from("201.00"));
        assert_eq!(handler_guard[0].low, Price::from("200.00"));
        assert_eq!(handler_guard[0].close, Price::from("201.00"));
        assert_eq!(handler_guard[0].volume, Quantity::from(10));
        assert_eq!(handler_guard[0].ts_event, UnixNanos::from(3_000));
        assert_eq!(handler_guard[0].ts_init, UnixNanos::from(3_000));
    }

    #[rstest]
    fn test_volume_runs_bar_aggregator_handles_large_single_trade(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(3, BarAggregation::VolumeRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let trade = TradeTick {
            instrument_id: instrument.id(),
            price: Price::from("1.0"),
            size: Quantity::from(5),
            ..TradeTick::default()
        };

        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert!(!handler_guard.is_empty());
        assert!(handler_guard[0].volume.as_f64() > 0.0);
        assert!(handler_guard[0].volume.as_f64() < trade.size.as_f64());
    }

    #[rstest]
    fn test_volume_imbalance_bar_aggregator_splits_large_trade(equity_aapl: Equity) {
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

        let trade_small = TradeTick {
            instrument_id: instrument.id(),
            price: Price::from("1.0"),
            size: Quantity::from(1),
            ..TradeTick::default()
        };
        let trade_large = TradeTick {
            size: Quantity::from(3),
            ..trade_small
        };

        aggregator.handle_trade(trade_small);
        aggregator.handle_trade(trade_large);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        let total_output = handler_guard
            .iter()
            .map(|bar| bar.volume.as_f64())
            .sum::<f64>();
        let total_input = trade_small.size.as_f64() + trade_large.size.as_f64();
        assert!((total_output - total_input).abs() < f64::EPSILON);
    }

    #[rstest]
    fn test_value_bar_aggregator_builds_at_value_threshold(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1000, BarAggregation::Value, PriceType::Last); // $1000 value step
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // Updates to reach value threshold: 100 * 5 + 100 * 5 = $1000
        aggregator.update(
            Price::from("100.00"),
            Quantity::from(5),
            UnixNanos::default(),
        );
        aggregator.update(
            Price::from("100.00"),
            Quantity::from(5),
            UnixNanos::from(1000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        let bar = handler_guard.first().unwrap();
        assert_eq!(bar.volume, Quantity::from(10));
    }

    #[rstest]
    fn test_value_bar_aggregator_handles_large_update(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1000, BarAggregation::Value, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // Single large update: $100 * 25 = $2500 (should create 2 bars)
        aggregator.update(
            Price::from("100.00"),
            Quantity::from(25),
            UnixNanos::default(),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        let remaining_value = aggregator.get_cumulative_value();
        assert!(remaining_value < Decimal::from(1_000)); // Should be less than threshold
    }

    #[rstest]
    fn test_value_bar_aggregator_handles_zero_price(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1000, BarAggregation::Value, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // Update with zero price should not cause division by zero
        aggregator.update(
            Price::from("0.00"),
            Quantity::from(100),
            UnixNanos::default(),
        );

        // No bars should be emitted since value is zero
        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 0);

        // Cumulative value should remain zero
        assert_eq!(aggregator.get_cumulative_value(), Decimal::ZERO);
    }

    #[rstest]
    fn test_value_bar_aggregator_handles_zero_size(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1000, BarAggregation::Value, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // Update with zero size should not cause issues
        aggregator.update(
            Price::from("100.00"),
            Quantity::from(0),
            UnixNanos::default(),
        );

        // No bars should be emitted
        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 0);

        // Cumulative value should remain zero
        assert_eq!(aggregator.get_cumulative_value(), Decimal::ZERO);
    }

    #[rstest]
    fn test_value_bar_aggregator_conserves_volume_across_rounded_chunks(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::Value, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // Step 10 at price 3.00 needs fractional 3.33... chunks; the rounded
        // 3-unit chunks must still conserve the 10 input units (3 + 3 + 3 + 1)
        aggregator.update(
            Price::from("3.00"),
            Quantity::from(10),
            UnixNanos::from(1_000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from(3));
        }
        assert_eq!(aggregator.core.builder.volume, Quantity::from(1));
    }

    #[rstest]
    fn test_value_bar_aggregator_uses_synthetic_source_precision() {
        let bar_type = BarType::from("INDEX.SYNTH-1-VALUE-LAST-INTERNAL@1-TICK-INTERNAL");
        let (handler, record) = recording_handler();
        let mut aggregator = ValueBarAggregator::new(bar_type, 2, 0, record);
        let price = Price::from("0.249");

        for i in 1..=4 {
            let ts = UnixNanos::from(i);
            aggregator.handle_bar(Bar::new(
                bar_type.composite(),
                price,
                price,
                price,
                price,
                Quantity::from(1),
                ts,
                ts,
            ));
        }

        assert!(handler.lock().is_empty());
        assert_eq!(aggregator.get_cumulative_value(), Decimal::new(996, 3));
    }

    #[rstest]
    fn test_value_bar_aggregator_update_bar_conserves_volume_across_rounded_chunks(
        equity_aapl: Equity,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::Value, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // Average price 3.00 with volume 10 mirrors the tick-path conservation case
        let input_bar = Bar::new(
            bar_type,
            Price::from("3.00"),
            Price::from("3.00"),
            Price::from("3.00"),
            Price::from("3.00"),
            Quantity::from(10),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
        );
        aggregator.handle_bar(input_bar);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from(3));
        }
        assert_eq!(aggregator.core.builder.volume, Quantity::from(1));
    }

    #[rstest]
    fn test_value_bar_aggregator_exact_threshold_emits_one_bar(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1000, BarAggregation::Value, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        aggregator.update(
            Price::from("100.00"),
            Quantity::from(5),
            UnixNanos::from(1_000),
        );
        aggregator.update(
            Price::from("100.00"),
            Quantity::from(5),
            UnixNanos::from(2_000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(handler_guard[0].volume, Quantity::from(10));
        assert_eq!(aggregator.get_cumulative_value(), Decimal::ZERO);
    }

    #[rstest]
    fn test_value_bar_aggregator_precision_boundary_min_size_clamp(equity_aapl: Equity) {
        // step=100, price=100 per-unit value=100 with size_precision=0 lands the divided
        // size_chunk at the precision floor. Verifies the min-size clamp branch in update()
        // emits one bar per unit rather than looping on zero-volume chunks.
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(100, BarAggregation::Value, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // 4 units at $100 = $400 value, with step $100 gives 4 bars exactly.
        aggregator.update(
            Price::from("100.00"),
            Quantity::from(4),
            UnixNanos::default(),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 4);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from(1));
        }
    }

    #[rstest]
    fn test_value_imbalance_bar_aggregator_emits_on_opposing_overflow(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::ValueImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            price: Price::from("5.0"),
            size: Quantity::from(2), // value 10, should emit one bar
            instrument_id: instrument.id(),
            ..TradeTick::default()
        };
        let sell = TradeTick {
            price: Price::from("5.0"),
            size: Quantity::from(2), // value 10, should emit another bar
            aggressor_side: AggressorSide::Sell,
            instrument_id: instrument.id(),
            ..buy
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(sell);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
    }

    #[rstest]
    fn test_value_runs_bar_aggregator_emits_on_consecutive_side(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(100, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let trade = TradeTick {
            price: Price::from("10.0"),
            size: Quantity::from(5),
            instrument_id: instrument.id(),
            ..TradeTick::default()
        };

        aggregator.handle_trade(trade);
        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        let bar = handler_guard.first().unwrap();
        assert_eq!(bar.volume, Quantity::from(10));
    }

    #[rstest]
    fn test_value_runs_bar_aggregator_resets_on_side_change(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(100, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            price: Price::from("10.0"),
            size: Quantity::from(5),
            instrument_id: instrument.id(),
            ..TradeTick::default()
        }; // value 50
        let sell = TradeTick {
            price: Price::from("10.0"),
            size: Quantity::from(10),
            aggressor_side: AggressorSide::Sell,
            ..buy
        }; // value 100

        aggregator.handle_trade(buy);
        aggregator.handle_trade(sell);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(handler_guard[0].volume, Quantity::from(10));
    }

    #[rstest]
    fn test_tick_runs_bar_aggregator_continues_run_after_bar_emission(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::TickRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick::default();

        aggregator.handle_trade(buy);
        aggregator.handle_trade(buy); // Emit bar 1 (run complete)
        aggregator.handle_trade(buy); // Start new run
        aggregator.handle_trade(buy); // Emit bar 2 (new run complete)

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
    }

    #[rstest]
    fn test_tick_runs_bar_aggregator_handles_no_aggressor_trades(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::TickRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick::default();
        let no_aggressor = TradeTick {
            aggressor_side: AggressorSide::NoAggressor,
            ..buy
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(no_aggressor); // Should not affect run count
        aggregator.handle_trade(no_aggressor); // Should not affect run count
        aggregator.handle_trade(buy); // Continue run to threshold

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
    }

    #[rstest]
    fn test_volume_runs_bar_aggregator_continues_run_after_bar_emission(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::VolumeRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            instrument_id: instrument.id(),
            price: Price::from("1.0"),
            size: Quantity::from(1),
            ..TradeTick::default()
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(buy); // Emit bar 1 (2.0 volume reached)
        aggregator.handle_trade(buy); // Start new run
        aggregator.handle_trade(buy); // Emit bar 2 (new 2.0 volume reached)

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        assert_eq!(handler_guard[0].volume, Quantity::from(2));
        assert_eq!(handler_guard[1].volume, Quantity::from(2));
    }

    #[rstest]
    fn test_value_runs_bar_aggregator_continues_run_after_bar_emission(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(100, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            instrument_id: instrument.id(),
            price: Price::from("10.0"),
            size: Quantity::from(5),
            ..TradeTick::default()
        }; // value 50 per trade

        aggregator.handle_trade(buy);
        aggregator.handle_trade(buy); // Emit bar 1 (100 value reached)
        aggregator.handle_trade(buy); // Start new run
        aggregator.handle_trade(buy); // Emit bar 2 (new 100 value reached)

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        assert_eq!(handler_guard[0].volume, Quantity::from(10));
        assert_eq!(handler_guard[1].volume, Quantity::from(10));
    }

    #[rstest]
    fn test_time_bar_aggregator_builds_at_interval(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        // One second bars
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true,  // build_with_no_updates
            false, // timestamp_on_close
            BarIntervalType::LeftOpen,
            None, // time_bars_origin_offset
            TimeZone::UTC,
            15,    // bar_build_delay
            false, // skip_first_non_full_bar
        );

        aggregator.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::default(),
        );

        let next_sec = UnixNanos::from(1_000_000_000);
        clock.borrow_mut().set_time(next_sec);

        let event = TimeEvent::new(
            Ustr::from("1-SECOND-LAST"),
            UUID4::new(),
            next_sec,
            next_sec,
        );
        aggregator.build_bar(&event);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        let bar = handler_guard.first().unwrap();
        assert_eq!(bar.ts_event, UnixNanos::default());
        assert_eq!(bar.ts_init, next_sec);
    }

    #[rstest]
    fn test_time_bar_aggregator_updates_applied_skips_stale_update(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (_, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true,  // build_with_no_updates
            false, // timestamp_on_close
            BarIntervalType::LeftOpen,
            None, // time_bars_origin_offset
            TimeZone::UTC,
            15,    // bar_build_delay
            false, // skip_first_non_full_bar
        );

        aggregator.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(2_000),
        );
        aggregator.update(
            Price::from("101.00"),
            Quantity::from(1),
            UnixNanos::from(1_000),
        );

        assert_eq!(BarAggregator::updates_applied(&aggregator), 1);
    }

    #[rstest]
    #[case::trade(false)]
    #[case::source_bar(true)]
    fn test_time_bar_skip_keeps_stale_cutoff_after_warmup(
        equity_aapl: Equity,
        #[case] completed_bar: bool,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(10_000_000_001));
        let (aggregator, bars) = start_time_bar_aggregator(
            &instrument,
            bar_spec,
            &clock,
            false,
            BarIntervalType::LeftOpen,
        );
        let mut aggregator = aggregator.borrow_mut();
        let aggregator = aggregator
            .as_any_mut()
            .downcast_mut::<TimeBarAggregator>()
            .unwrap();

        let price = Price::from("100.00");
        let volume = Quantity::from(2);
        aggregator.historical_mode = true;
        aggregator.update(price, volume, UnixNanos::from(10_500_000_000));
        aggregator.skip_update(UnixNanos::from(11_250_000_000), completed_bar);
        aggregator.historical_mode = false;
        aggregator.update(
            Price::from("101.00"),
            Quantity::from(3),
            UnixNanos::from(10_750_000_000),
        );

        assert_eq!(aggregator.updates_applied(), 1);

        let expected = Bar::new(
            aggregator.bar_type(),
            price,
            price,
            price,
            price,
            volume,
            UnixNanos::from(10_000_000_000),
            UnixNanos::from(11_000_000_000),
        );

        assert_eq!(bars.lock().as_slice(), &[expected]);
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
    fn test_time_bar_aggregator_stop_clears_timer_and_allows_restart(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let timer_name = format!("TIME_BAR_{bar_type}");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            |_bar: Bar| {},
            true,
            false,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            15,
            false,
        );

        let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
        let rc = Rc::new(RefCell::new(boxed));

        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        assert_eq!(clock.borrow().timer_names(), vec![timer_name.as_str()]);

        rc.borrow_mut().stop();
        assert!(clock.borrow().timer_names().is_empty());

        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        assert_eq!(clock.borrow().timer_names(), vec![timer_name.as_str()]);
    }

    #[rstest]
    fn test_time_bar_aggregator_accepts_interval_above_i64_nanos(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(106_752, BarAggregation::Day, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let interval_ns = get_bar_interval_ns(&bar_type);
        let timer_name = format!("TIME_BAR_{bar_type}");
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(1));
        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            |_bar: Bar| {},
            true,
            false,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            0,
            false,
        );
        let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
        let rc = Rc::new(RefCell::new(boxed));

        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

        assert_eq!(
            clock.borrow().next_time_ns(&timer_name),
            UnixNanos::from(1).checked_add(interval_ns)
        );
    }

    #[rstest]
    fn test_time_bar_aggregator_left_open_interval(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true, // build_with_no_updates
            true, // timestamp_on_close - changed to true to verify left-open behavior
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            15,
            false, // skip_first_non_full_bar
        );

        // Update in first interval
        aggregator.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::default(),
        );

        // First interval close
        let ts1 = UnixNanos::from(1_000_000_000);
        clock.borrow_mut().set_time(ts1);
        let event = TimeEvent::new(Ustr::from("1-SECOND-LAST"), UUID4::new(), ts1, ts1);
        aggregator.build_bar(&event);

        // Update in second interval
        aggregator.update(Price::from("101.00"), Quantity::from(1), ts1);

        // Second interval close
        let ts2 = UnixNanos::from(2_000_000_000);
        clock.borrow_mut().set_time(ts2);
        let event = TimeEvent::new(Ustr::from("1-SECOND-LAST"), UUID4::new(), ts2, ts2);
        aggregator.build_bar(&event);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);

        let bar1 = &handler_guard[0];
        assert_eq!(bar1.ts_event, ts1); // For left-open with timestamp_on_close=true
        assert_eq!(bar1.ts_init, ts1);
        assert_eq!(bar1.close, Price::from("100.00"));
        let bar2 = &handler_guard[1];
        assert_eq!(bar2.ts_event, ts2);
        assert_eq!(bar2.ts_init, ts2);
        assert_eq!(bar2.close, Price::from("101.00"));
    }

    #[rstest]
    fn test_time_bar_aggregator_right_open_interval(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true, // build_with_no_updates
            true, // timestamp_on_close
            BarIntervalType::RightOpen,
            None,
            TimeZone::UTC,
            15,
            false, // skip_first_non_full_bar
        );

        // Update in first interval
        aggregator.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::default(),
        );

        // First interval close
        let ts1 = UnixNanos::from(1_000_000_000);
        clock.borrow_mut().set_time(ts1);
        let event = TimeEvent::new(Ustr::from("1-SECOND-LAST"), UUID4::new(), ts1, ts1);
        aggregator.build_bar(&event);

        // Update in second interval
        aggregator.update(Price::from("101.00"), Quantity::from(1), ts1);

        // Second interval close
        let ts2 = UnixNanos::from(2_000_000_000);
        clock.borrow_mut().set_time(ts2);
        let event = TimeEvent::new(Ustr::from("1-SECOND-LAST"), UUID4::new(), ts2, ts2);
        aggregator.build_bar(&event);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);

        let bar1 = &handler_guard[0];
        assert_eq!(bar1.ts_event, ts1);
        assert_eq!(bar1.ts_init, ts1);
        assert_eq!(bar1.close, Price::from("100.00"));

        let bar2 = &handler_guard[1];
        assert_eq!(bar2.ts_event, ts2);
        assert_eq!(bar2.ts_init, ts2);
        assert_eq!(bar2.close, Price::from("101.00"));
    }

    #[rstest]
    fn test_time_bar_aggregator_no_updates_behavior(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        // First test with build_with_no_updates = false
        let mut aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            false, // build_with_no_updates disabled
            true,  // timestamp_on_close
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            15,
            false, // skip_first_non_full_bar
        );

        // No updates, just interval close
        let ts1 = UnixNanos::from(1_000_000_000);
        clock.borrow_mut().set_time(ts1);
        let event = TimeEvent::new(Ustr::from("1-SECOND-LAST"), UUID4::new(), ts1, ts1);
        aggregator.build_bar(&event);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 0); // No bar should be built without updates
        drop(handler_guard);

        // Now test with build_with_no_updates = true
        let (handler, record) = recording_handler();
        let mut aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true, // build_with_no_updates enabled
            true, // timestamp_on_close
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            15,
            false, // skip_first_non_full_bar
        );

        aggregator.update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::default(),
        );

        // First interval with update
        let ts1 = UnixNanos::from(1_000_000_000);
        clock.borrow_mut().set_time(ts1);
        let event = TimeEvent::new(Ustr::from("1-SECOND-LAST"), UUID4::new(), ts1, ts1);
        aggregator.build_bar(&event);

        // Second interval without updates
        let ts2 = UnixNanos::from(2_000_000_000);
        clock.borrow_mut().set_time(ts2);
        let event = TimeEvent::new(Ustr::from("1-SECOND-LAST"), UUID4::new(), ts2, ts2);
        aggregator.build_bar(&event);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2); // Both bars should be built
        let bar1 = &handler_guard[0];
        assert_eq!(bar1.close, Price::from("100.00"));
        let bar2 = &handler_guard[1];
        assert_eq!(bar2.close, Price::from("100.00")); // Should use last close
    }

    #[rstest]
    fn test_time_bar_calendar_schedule_exhausts_at_unix_nanos_limit(equity_aapl: Equity) {
        let utc_nanos = |time: &str| UnixNanos::from(time.parse::<jiff::Timestamp>().unwrap());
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
        let utc_nanos = |time: &str| UnixNanos::from(time.parse::<jiff::Timestamp>().unwrap());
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
    fn test_time_bar_calendar_callback_catches_up_skipped_close(equity_aapl: Equity) {
        let utc_nanos = |time: &str| UnixNanos::from(time.parse::<jiff::Timestamp>().unwrap());
        let start = utc_nanos("2026-10-30T16:00:00Z");
        let boundaries = [
            utc_nanos("2026-10-30T04:00:00Z"),
            utc_nanos("2026-10-31T04:00:00Z"),
            utc_nanos("2026-11-01T04:00:00Z"),
            utc_nanos("2026-11-02T05:00:00Z"),
        ];
        let bar_type = BarType::new(
            equity_aapl.id(),
            BarSpecification::new(1, BarAggregation::Day, PriceType::Last),
            AggregationSource::Internal,
        );
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(start);
        let (bars, record) = recording_handler();
        let aggregator = TimeBarAggregator::new(
            bar_type,
            equity_aapl.price_precision(),
            equity_aapl.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true,
            false,
            BarIntervalType::LeftOpen,
            None,
            nautilus_core::datetime::get_timezone("America/New_York").unwrap(),
            0,
            false,
        );
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        let open = Price::from("100.00");
        let high = Price::from("103.00");
        let low = Price::from("99.00");
        let close = Price::from("101.00");
        for (i, price) in [open, high, low, close].into_iter().enumerate() {
            rc.borrow_mut().update(
                price,
                Quantity::from(2),
                start + DurationNanos::from_secs(i as u64),
            );
        }

        let events = clock.borrow_mut().advance_time(boundaries[3], true);
        let [first, _, third]: [_; 3] = clock.borrow().match_handlers(events).try_into().unwrap();
        first.run();
        third.run();

        let expected = [
            Bar::new(
                bar_type,
                open,
                high,
                low,
                close,
                Quantity::from(8),
                boundaries[0],
                boundaries[1],
            ),
            Bar::new(
                bar_type,
                close,
                close,
                close,
                close,
                Quantity::from(0),
                boundaries[1],
                boundaries[2],
            ),
            Bar::new(
                bar_type,
                close,
                close,
                close,
                close,
                Quantity::from(0),
                boundaries[2],
                boundaries[3],
            ),
        ];
        assert_eq!(*bars.lock(), expected);
        let timer_name = format!("{TIME_BAR_TIMER_PREFIX}{bar_type}");
        assert_eq!(
            clock.borrow().next_time_ns(&timer_name),
            Some(utc_nanos("2026-11-03T05:00:00Z"))
        );
    }

    #[expect(clippy::type_complexity)]
    fn month_from_external_days(
        clock: Rc<RefCell<dyn Clock>>,
        build_with_no_updates: bool,
        skip_first_non_full_bar: bool,
    ) -> (Rc<RefCell<Box<dyn BarAggregator>>>, Arc<Mutex<Vec<Bar>>>) {
        aggregator_from_external_days(
            "AAPL.XNAS-1-MONTH-LAST-INTERNAL",
            clock,
            build_with_no_updates,
            skip_first_non_full_bar,
            0,
        )
    }

    #[expect(clippy::type_complexity)]
    fn aggregator_from_external_days(
        target: &str,
        clock: Rc<RefCell<dyn Clock>>,
        build_with_no_updates: bool,
        skip_first_non_full_bar: bool,
        bar_build_delay: u64,
    ) -> (Rc<RefCell<Box<dyn BarAggregator>>>, Arc<Mutex<Vec<Bar>>>) {
        let (bars, record) = recording_handler();
        let aggregator = TimeBarAggregator::new(
            BarType::from(format!("{target}@1-DAY-EXTERNAL").as_str()),
            2,
            0,
            clock,
            record,
            build_with_no_updates,
            true,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            bar_build_delay,
            skip_first_non_full_bar,
        );
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
        rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
        (rc, bars)
    }

    fn update_external_day(
        aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>,
        price: &str,
        ts: UnixNanos,
    ) {
        let bar_type = BarType::from("AAPL.XNAS-1-DAY-LAST-EXTERNAL");
        let price = Price::from(price);
        let volume = Quantity::from(2);
        let bar = Bar::new(bar_type, price, price, price, price, volume, ts, ts);
        aggregator.borrow_mut().update_bar(bar, volume, ts);
    }

    fn external_month(open: &str, close: &str, volume: u64, ts: UnixNanos) -> Bar {
        external_days_bar("AAPL.XNAS-1-MONTH-LAST-INTERNAL", open, close, volume, ts)
    }

    fn external_days_bar(target: &str, open: &str, close: &str, volume: u64, ts: UnixNanos) -> Bar {
        let open = Price::from(open);
        let close = Price::from(close);
        Bar::new(
            BarType::from(target),
            open,
            close,
            open,
            close,
            Quantity::from(volume),
            ts,
            ts,
        )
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
        let set_historical = |value: bool| {
            rc.borrow_mut()
                .as_any_mut()
                .downcast_mut::<TimeBarAggregator>()
                .unwrap()
                .historical_mode = value;
        };
        set_historical(true);
        update_external_day(&rc, "100.00", UnixNanos::from(JAN_20_2024));
        update_external_day(&rc, "101.00", close);
        set_historical(false);

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(close);
        rc.borrow_mut()
            .set_clock(Rc::clone(&clock) as Rc<RefCell<dyn Clock>>);
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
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
    fn test_time_bar_calendar_external_source_after_overdue_close(
        #[values(false, true)] build_with_no_updates: bool,
        #[values(false, true)] callback_runs_late: bool,
    ) {
        let close = UnixNanos::from(FEB_01_2024);
        let next_close = UnixNanos::from(MAR_01_2024);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(JAN_15_2024));
        let (rc, bars) = month_from_external_days(
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            build_with_no_updates,
            false,
        );
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        update_external_day(&rc, "100.00", UnixNanos::from(JAN_20_2024));
        update_external_day(&rc, "101.00", close);

        let events = clock.borrow_mut().advance_time(close, true);
        let [overdue]: [_; 1] = clock.borrow().match_handlers(events).try_into().unwrap();
        update_external_day(&rc, "102.00", close + DurationNanos::from_days(1));

        if callback_runs_late {
            overdue.run();
        }

        update_external_day(&rc, "103.00", next_close);
        advance_and_fire(&clock, next_close);

        assert_eq!(
            *bars.lock(),
            [
                external_month("100.00", "101.00", 4, close),
                external_month("102.00", "103.00", 4, next_close),
            ]
        );
    }

    #[rstest]
    fn test_time_bar_calendar_keeps_external_source_received_after_close() {
        let close = UnixNanos::from(FEB_01_2024);
        let next_close = UnixNanos::from(MAR_01_2024);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(JAN_15_2024));
        let (rc, bars) =
            month_from_external_days(Rc::clone(&clock) as Rc<RefCell<dyn Clock>>, true, false);
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        update_external_day(&rc, "100.00", UnixNanos::from(JAN_20_2024));
        advance_and_fire(&clock, close);
        update_external_day(&rc, "101.00", close);
        update_external_day(&rc, "102.00", next_close);
        advance_and_fire(&clock, next_close);

        assert_eq!(
            *bars.lock(),
            [
                external_month("100.00", "100.00", 2, close),
                external_month("101.00", "102.00", 4, next_close),
            ]
        );
    }

    // Replays `warmup` on a private historical clock, then starts the live timer at `start`
    fn start_live_after_warmup(
        aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>,
        warmup: &[(&str, UnixNanos)],
        start: UnixNanos,
    ) -> Rc<RefCell<VirtualClock>> {
        let set_historical = |value: bool| {
            aggregator
                .borrow_mut()
                .as_any_mut()
                .downcast_mut::<TimeBarAggregator>()
                .unwrap()
                .historical_mode = value;
        };
        set_historical(true);

        for (price, ts) in warmup {
            update_external_day(aggregator, price, *ts);
        }
        set_historical(false);

        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(start);
        aggregator
            .borrow_mut()
            .set_clock(Rc::clone(&clock) as Rc<RefCell<dyn Clock>>);
        aggregator
            .borrow_mut()
            .start_timer(Some(Rc::clone(aggregator)));
        clock
    }

    fn utc_nanos(time: &str) -> UnixNanos {
        UnixNanos::from(time.parse::<jiff::Timestamp>().unwrap())
    }

    const MONTH: &str = "AAPL.XNAS-1-MONTH-LAST-INTERNAL";
    const WEEK: &str = "AAPL.XNAS-1-WEEK-LAST-INTERNAL";

    #[rstest]
    #[case::month(
        MONTH,
        "2024-01-20T00:00:00Z",
        "2024-01-31T00:00:00Z",
        "2024-02-01T00:00:00Z"
    )]
    #[case::week(
        WEEK,
        "2024-01-17T00:00:00Z",
        "2024-01-20T00:00:00Z",
        "2024-01-22T00:00:00Z"
    )]
    fn test_time_bar_live_start_on_pending_close_waits_for_timer(
        #[case] target: &str,
        #[case] first: &str,
        #[case] second: &str,
        #[case] close: &str,
    ) {
        let close = utc_nanos(close);
        let (rc, bars) = aggregator_from_external_days(
            target,
            Rc::new(RefCell::new(VirtualClock::new())),
            true,
            false,
            0,
        );

        let clock = start_live_after_warmup(
            &rc,
            &[("100.00", utc_nanos(first)), ("101.00", utc_nanos(second))],
            close,
        );
        assert_eq!(*bars.lock(), []);
        update_external_day(&rc, "102.00", close);
        advance_and_fire(&clock, close);

        assert_eq!(
            *bars.lock(),
            [external_days_bar(target, "100.00", "102.00", 6, close)]
        );
    }

    #[rstest]
    #[case::month_before_delayed_close(
        MONTH,
        "2024-01-20T00:00:00Z",
        "2024-02-01T00:00:00Z",
        "2024-02-01T00:00:00.5Z",
        "2024-02-01T00:00:01Z",
        "2024-02-10T00:00:00Z",
        "2024-03-01T00:00:01Z"
    )]
    #[case::week_before_delayed_close(
        WEEK,
        "2024-01-17T00:00:00Z",
        "2024-01-22T00:00:00Z",
        "2024-01-22T00:00:00.5Z",
        "2024-01-22T00:00:01Z",
        "2024-01-24T00:00:00Z",
        "2024-01-29T00:00:01Z"
    )]
    fn test_time_bar_live_start_fires_delayed_close_pending_after_warmup(
        #[case] target: &str,
        #[case] first_ts: &str,
        #[case] second_ts: &str,
        #[case] start: &str,
        #[case] close: &str,
        #[case] live: &str,
        #[case] next_close: &str,
    ) {
        let (start, close) = (utc_nanos(start), utc_nanos(close));
        let next_close = utc_nanos(next_close);
        let (rc, bars) = aggregator_from_external_days(
            target,
            Rc::new(RefCell::new(VirtualClock::new())),
            true,
            false,
            1_000_000,
        );

        let clock = start_live_after_warmup(
            &rc,
            &[
                ("100.00", utc_nanos(first_ts)),
                ("101.00", utc_nanos(second_ts)),
            ],
            start,
        );
        let first = external_days_bar(target, "100.00", "101.00", 4, close);

        assert_eq!(*bars.lock(), []);
        advance_and_fire(&clock, close);
        assert_eq!(*bars.lock(), [first]);
        update_external_day(&rc, "102.00", utc_nanos(live));
        advance_and_fire(&clock, next_close);

        let second = external_days_bar(target, "102.00", "102.00", 2, next_close);
        assert_eq!(*bars.lock(), [first, second]);
    }

    #[rstest]
    #[case::month(
        MONTH,
        "2024-01-20T00:00:00Z",
        "2024-02-01T00:00:00Z",
        "2024-03-01T00:00:00Z"
    )]
    #[case::week(
        WEEK,
        "2024-01-17T00:00:00Z",
        "2024-01-22T00:00:00Z",
        "2024-01-29T00:00:00Z"
    )]
    fn test_time_bar_live_start_on_processed_close_publishes_once(
        #[case] target: &str,
        #[case] first_ts: &str,
        #[case] close: &str,
        #[case] next_close: &str,
        #[values(0, 1_000_000)] bar_build_delay: u64,
    ) {
        let delay = DurationNanos::from_micros(bar_build_delay);
        let close = utc_nanos(close) + delay;
        let next_close = utc_nanos(next_close) + delay;
        let (rc, bars) = aggregator_from_external_days(
            target,
            Rc::new(RefCell::new(VirtualClock::new())),
            true,
            false,
            bar_build_delay,
        );

        let clock = start_live_after_warmup(
            &rc,
            &[("100.00", utc_nanos(first_ts)), ("101.00", close)],
            close,
        );
        advance_and_fire(&clock, close);

        assert_eq!(
            *bars.lock(),
            [external_days_bar(target, "100.00", "101.00", 4, close)]
        );
        let timer_name = format!("{TIME_BAR_TIMER_PREFIX}{target}");
        assert_eq!(clock.borrow().next_time_ns(&timer_name), Some(next_close));
    }

    #[rstest]
    #[case::month(
        MONTH,
        ["2024-01-20T00:00:00Z", "2024-02-01T00:00:00Z"],
        "2024-02-01T00:00:05Z",
        "2024-02-10T00:00:00Z",
        "2024-03-01T00:00:00Z"
    )]
    #[case::week(
        WEEK,
        ["2024-01-17T00:00:00Z", "2024-01-22T00:00:00Z"],
        "2024-01-22T00:00:05Z",
        "2024-01-24T00:00:00Z",
        "2024-01-29T00:00:00Z"
    )]
    fn test_time_bar_live_start_skips_only_partial_interval(
        #[case] target: &str,
        #[case] warmup: [&str; 2],
        #[case] start: &str,
        #[case] live: &str,
        #[case] next_close: &str,
    ) {
        let next_close = utc_nanos(next_close);
        let (rc, bars) = aggregator_from_external_days(
            target,
            Rc::new(RefCell::new(VirtualClock::new())),
            true,
            true,
            0,
        );

        let clock = start_live_after_warmup(
            &rc,
            &[
                ("100.00", utc_nanos(warmup[0])),
                ("101.00", utc_nanos(warmup[1])),
            ],
            utc_nanos(start),
        );
        update_external_day(&rc, "102.00", utc_nanos(live));
        advance_and_fire(&clock, next_close);

        assert_eq!(
            *bars.lock(),
            [external_days_bar(target, "102.00", "102.00", 2, next_close)]
        );
    }

    #[rstest]
    fn test_time_bar_live_start_after_gap_skips_new_partial_interval() {
        let next_close = utc_nanos("2024-04-01T00:00:00Z");
        let following_close = utc_nanos("2024-05-01T00:00:00Z");
        let (rc, bars) =
            month_from_external_days(Rc::new(RefCell::new(VirtualClock::new())), true, true);

        let clock = start_live_after_warmup(
            &rc,
            &[
                ("100.00", utc_nanos("2024-01-20T00:00:00Z")),
                ("101.00", utc_nanos("2024-01-31T00:00:00Z")),
            ],
            utc_nanos("2024-03-10T00:00:00Z"),
        );
        update_external_day(&rc, "102.00", utc_nanos("2024-03-11T00:00:00Z"));
        advance_and_fire(&clock, next_close);
        update_external_day(&rc, "103.00", utc_nanos("2024-04-10T00:00:00Z"));
        advance_and_fire(&clock, following_close);

        assert_eq!(
            *bars.lock(),
            [external_month("103.00", "103.00", 2, following_close)]
        );
    }

    // The live start is one day, week, or year into the warmup's two-period bar
    #[rstest]
    #[case::days_local(
        "2-DAY",
        "America/New_York",
        ["2024-01-15T15:00:00Z", "2024-01-16T15:00:00Z"],
        ["2024-01-17T05:00:00Z", "2024-01-18T05:00:00Z"]
    )]
    #[case::days_utc(
        "2-DAY",
        "UTC",
        ["2024-01-15T15:00:00Z", "2024-01-16T15:00:00Z"],
        ["2024-01-17T00:00:00Z", "2024-01-18T00:00:00Z"]
    )]
    #[case::weeks_local(
        "2-WEEK",
        "America/New_York",
        ["2024-01-15T15:00:00Z", "2024-01-22T15:00:00Z"],
        ["2024-01-29T05:00:00Z", "2024-02-05T05:00:00Z"]
    )]
    #[case::years(
        "2-YEAR",
        "UTC",
        ["2024-06-01T00:00:00Z", "2025-06-01T00:00:00Z"],
        ["2026-01-01T00:00:00Z", "2027-01-01T00:00:00Z"]
    )]
    fn test_time_bar_live_start_keeps_warmup_calendar_grid(
        equity_aapl: Equity,
        #[case] step: &str,
        #[case] zone: &str,
        #[case] times: [&str; 2],
        #[case] closes: [&str; 2],
        #[values(true, false)] has_warmup: bool,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::from(format!("{}-{step}-LAST-INTERNAL", instrument.id()).as_str());
        let [warmup, start] = times.map(utc_nanos);
        // A fresh start keeps the grid of its own start date
        let close = utc_nanos(closes[usize::from(!has_warmup)]);
        let (bars, record) = recording_handler();
        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::new(RefCell::new(VirtualClock::new())),
            |_: Bar| {},
            true,
            true,
            BarIntervalType::LeftOpen,
            None,
            nautilus_core::datetime::get_timezone(zone).unwrap(),
            0,
            false,
        );
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
        rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
        let price = Price::from("100.00");
        let size = Quantity::from(2);

        if has_warmup {
            rc.borrow_mut()
                .set_historical_mode(true, Box::new(|_: Bar| {}));
            rc.borrow_mut().update(price, size, warmup);
        }
        rc.borrow_mut().set_historical_mode(false, Box::new(record));
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(start);
        rc.borrow_mut()
            .set_clock(Rc::clone(&clock) as Rc<RefCell<dyn Clock>>);
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        rc.borrow_mut().update(price, size, start);
        advance_and_fire(&clock, close);

        let volume = Quantity::from(if has_warmup { 4 } else { 2 });
        assert_eq!(
            *bars.lock(),
            [Bar::new(
                bar_type, price, price, price, price, volume, close, close
            )]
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
    fn test_time_bar_aggregator_respects_timestamp_on_close(
        equity_aapl: Equity,
        #[values(BarIntervalType::LeftOpen, BarIntervalType::RightOpen)] interval: BarIntervalType,
        #[values(false, true)] timestamp_on_close: bool,
        #[values(0, 15)] build_delay: u64,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let (handler, record) = recording_handler();

        let delay = DurationNanos::from_micros(build_delay);
        let open = UnixNanos::from(1_000_000_000) + delay;
        let close = UnixNanos::from(2_000_000_000) + delay;
        let ts_trade = UnixNanos::from(1_500_000_000);
        clock.borrow_mut().set_time(ts_trade);

        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true, // build_with_no_updates
            timestamp_on_close,
            interval,
            None,
            TimeZone::UTC,
            build_delay,
            false, // skip_first_non_full_bar
        );

        let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
        let rc = Rc::new(RefCell::new(boxed));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        let price = Price::from("100.00");
        let size = Quantity::from(1);
        rc.borrow_mut().update(price, size, ts_trade);
        let forming = rc.borrow().bar_forming();
        advance_and_fire(&clock, close);
        let ts_event = if timestamp_on_close { close } else { open };
        let expected = Bar::new(bar_type, price, price, price, price, size, ts_event, close);
        assert_eq!(forming, Some(expected));
        assert_eq!(*handler.lock(), vec![expected]);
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
    fn test_renko_bar_aggregator_initialization(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (_handler, record) = recording_handler();

        let aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        assert_eq!(aggregator.bar_type(), bar_type);
        assert!(!aggregator.is_running());
        // 10 pips * price_increment.raw (depends on precision mode)
        let expected_brick_size = Price::from_decimal_dp(
            instrument.price_increment() * Decimal::from(10),
            instrument.price_precision(),
        )
        .unwrap();
        assert_eq!(aggregator.brick_size, expected_brick_size);
    }

    #[rstest]
    fn test_renko_bar_aggregator_update_below_brick_size_no_bar(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // Small price movement (5 pips, less than 10 pip brick size)
        aggregator.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        aggregator.update(
            Price::from("1.00005"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 0); // No bar created yet
    }

    #[rstest]
    fn test_renko_bar_aggregator_ignores_out_of_order_bar(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );
        let first = Bar::new(
            bar_type,
            Price::from("1.00000"),
            Price::from("1.00000"),
            Price::from("1.00000"),
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
        );
        let stale = Bar::new(
            bar_type,
            Price::from("1.00020"),
            Price::from("1.00020"),
            Price::from("1.00020"),
            Price::from("1.00020"),
            Quantity::from(1),
            UnixNanos::from(500),
            UnixNanos::from(500),
        );

        aggregator.update_bar(first, first.volume, first.ts_init);
        aggregator.update_bar(stale, stale.volume, stale.ts_init);

        assert!(handler.lock().is_empty());
        assert_eq!(aggregator.last_close, Some(Price::from("1.00000")));
        assert_eq!(aggregator.core.builder.ts_last, UnixNanos::from(1_000));
    }

    #[rstest]
    fn test_renko_bar_aggregator_update_exceeds_brick_size_creates_bar(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // Price movement exceeding brick size (15 pips)
        aggregator.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        aggregator.update(
            Price::from("1.00015"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);

        let bar = handler_guard.first().unwrap();
        assert_eq!(bar.open, Price::from("1.00000"));
        assert_eq!(bar.high, Price::from("1.00010"));
        assert_eq!(bar.low, Price::from("1.00000"));
        assert_eq!(bar.close, Price::from("1.00010"));
        assert_eq!(bar.volume, Quantity::from(2));
        assert_eq!(bar.ts_event, UnixNanos::from(1000));
        assert_eq!(bar.ts_init, UnixNanos::from(1000));
    }

    #[rstest]
    fn test_renko_bar_aggregator_applies_continuous_future_adjustment(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );
        aggregator.set_adjustment(Decimal::ONE, ContinuousFutureAdjustmentType::BackwardSpread);

        aggregator.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        aggregator.update(
            Price::from("1.00010"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].open, Price::from("2.00000"));
        assert_eq!(bars[0].high, Price::from("2.00010"));
        assert_eq!(bars[0].low, Price::from("2.00000"));
        assert_eq!(bars[0].close, Price::from("2.00010"));
        assert_eq!(bars[0].volume, Quantity::from(2));
        assert_eq!(bars[0].ts_event, UnixNanos::from(1000));
    }

    #[rstest]
    fn test_renko_bar_aggregator_handle_bar_applies_continuous_future_adjustment(
        audusd_sim: CurrencyPair,
    ) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);

        let source_bar_type = BarType::new(
            instrument.id(),
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
            AggregationSource::Internal,
        );
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );
        aggregator.set_adjustment(Decimal::ONE, ContinuousFutureAdjustmentType::BackwardSpread);

        aggregator.handle_bar(Bar::new(
            source_bar_type,
            Price::from("1.00000"),
            Price::from("1.00005"),
            Price::from("0.99995"),
            Price::from("1.00000"),
            Quantity::from(100),
            UnixNanos::default(),
            UnixNanos::default(),
        ));
        aggregator.handle_bar(Bar::new(
            source_bar_type,
            Price::from("1.00000"),
            Price::from("1.00015"),
            Price::from("0.99995"),
            Price::from("1.00010"),
            Quantity::from(50),
            UnixNanos::from(60_000_000_000),
            UnixNanos::from(60_000_000_000),
        ));

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].open, Price::from("2.00000"));
        assert_eq!(bars[0].high, Price::from("2.00010"));
        assert_eq!(bars[0].low, Price::from("2.00000"));
        assert_eq!(bars[0].close, Price::from("2.00010"));
        assert_eq!(bars[0].volume, Quantity::from(150));
        assert_eq!(bars[0].ts_event, UnixNanos::from(60_000_000_000));
    }

    #[rstest]
    fn test_renko_bar_aggregator_multiple_bricks_in_one_update(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // Large price movement creating multiple bricks (25 pips = 2 bricks)
        aggregator.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        aggregator.update(
            Price::from("1.00025"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);

        let bar1 = &handler_guard[0];
        assert_eq!(bar1.open, Price::from("1.00000"));
        assert_eq!(bar1.high, Price::from("1.00010"));
        assert_eq!(bar1.low, Price::from("1.00000"));
        assert_eq!(bar1.close, Price::from("1.00010"));

        let bar2 = &handler_guard[1];
        assert_eq!(bar2.open, Price::from("1.00010"));
        assert_eq!(bar2.high, Price::from("1.00020"));
        assert_eq!(bar2.low, Price::from("1.00010"));
        assert_eq!(bar2.close, Price::from("1.00020"));
    }

    #[rstest]
    fn test_renko_preserves_brick_precision_when_tick_precision_decreases() {
        let bar_type = BarType::from("INDEX.SYNTH-1-RENKO-LAST-INTERNAL");
        let (handler, record) = recording_handler();
        let mut aggregator = RenkoBarAggregator::new(bar_type, 3, 0, Price::from("0.001"), record);

        aggregator.update(Price::from("100.008"), Quantity::from(1), 1.into());
        aggregator.update(Price::from("100.01"), Quantity::from(1), 2.into());

        let bars = handler.lock();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[1].open, Price::from("100.009"));
        assert_eq!(bars[1].close, Price::from("100.010"));

        for bar in bars.iter() {
            let prices = [bar.open, bar.high, bar.low, bar.close];
            assert_eq!(prices.map(|p| p.precision), [3; 4]);
        }
    }

    #[rstest]
    fn test_renko_bar_aggregator_downward_movement(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // Start at higher price and move down
        aggregator.update(
            Price::from("1.00020"),
            Quantity::from(1),
            UnixNanos::default(),
        );
        aggregator.update(
            Price::from("1.00005"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);

        let bar = handler_guard.first().unwrap();
        assert_eq!(bar.open, Price::from("1.00020"));
        assert_eq!(bar.high, Price::from("1.00020"));
        assert_eq!(bar.low, Price::from("1.00010"));
        assert_eq!(bar.close, Price::from("1.00010"));
        assert_eq!(bar.volume, Quantity::from(2));
    }

    #[rstest]
    fn test_renko_bar_aggregator_handle_bar_below_brick_size(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // Create a bar with small price movement (5 pips)
        let input_bar = Bar::new(
            BarType::new(
                instrument.id(),
                BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
                AggregationSource::Internal,
            ),
            Price::from("1.00000"),
            Price::from("1.00005"),
            Price::from("0.99995"),
            Price::from("1.00005"), // 5 pip move up (less than 10 pip brick)
            Quantity::from(100),
            UnixNanos::default(),
            UnixNanos::from(1000),
        );

        aggregator.handle_bar(input_bar);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 0); // No bar created yet
    }

    #[rstest]
    fn test_renko_bar_aggregator_handle_bar_exceeds_brick_size(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // First bar to establish baseline
        let bar1 = Bar::new(
            BarType::new(
                instrument.id(),
                BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
                AggregationSource::Internal,
            ),
            Price::from("1.00000"),
            Price::from("1.00005"),
            Price::from("0.99995"),
            Price::from("1.00000"),
            Quantity::from(100),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        // Second bar with price movement exceeding brick size (10 pips)
        let bar2 = Bar::new(
            BarType::new(
                instrument.id(),
                BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
                AggregationSource::Internal,
            ),
            Price::from("1.00000"),
            Price::from("1.00015"),
            Price::from("0.99995"),
            Price::from("1.00010"), // 10 pip move up (exactly 1 brick)
            Quantity::from(50),
            UnixNanos::from(60_000_000_000),
            UnixNanos::from(60_000_000_000),
        );

        aggregator.handle_bar(bar1);
        aggregator.handle_bar(bar2);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);

        let bar = handler_guard.first().unwrap();
        assert_eq!(bar.open, Price::from("1.00000"));
        assert_eq!(bar.high, Price::from("1.00010"));
        assert_eq!(bar.low, Price::from("1.00000"));
        assert_eq!(bar.close, Price::from("1.00010"));
        assert_eq!(bar.volume, Quantity::from(150));
    }

    #[rstest]
    fn test_renko_bar_aggregator_handle_bar_multiple_bricks(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // First bar to establish baseline
        let bar1 = Bar::new(
            BarType::new(
                instrument.id(),
                BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
                AggregationSource::Internal,
            ),
            Price::from("1.00000"),
            Price::from("1.00005"),
            Price::from("0.99995"),
            Price::from("1.00000"),
            Quantity::from(100),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        // Second bar with large price movement (30 pips = 3 bricks)
        let bar2 = Bar::new(
            BarType::new(
                instrument.id(),
                BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
                AggregationSource::Internal,
            ),
            Price::from("1.00000"),
            Price::from("1.00035"),
            Price::from("0.99995"),
            Price::from("1.00030"), // 30 pip move up (exactly 3 bricks)
            Quantity::from(50),
            UnixNanos::from(60_000_000_000),
            UnixNanos::from(60_000_000_000),
        );

        aggregator.handle_bar(bar1);
        aggregator.handle_bar(bar2);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);

        let bar1 = &handler_guard[0];
        assert_eq!(bar1.open, Price::from("1.00000"));
        assert_eq!(bar1.close, Price::from("1.00010"));

        let bar2 = &handler_guard[1];
        assert_eq!(bar2.open, Price::from("1.00010"));
        assert_eq!(bar2.close, Price::from("1.00020"));

        let bar3 = &handler_guard[2];
        assert_eq!(bar3.open, Price::from("1.00020"));
        assert_eq!(bar3.close, Price::from("1.00030"));
    }

    #[rstest]
    fn test_renko_bar_aggregator_handle_bar_downward_movement(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // First bar to establish baseline
        let bar1 = Bar::new(
            BarType::new(
                instrument.id(),
                BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
                AggregationSource::Internal,
            ),
            Price::from("1.00020"),
            Price::from("1.00025"),
            Price::from("1.00015"),
            Price::from("1.00020"),
            Quantity::from(100),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        // Second bar with downward price movement (10 pips down)
        let bar2 = Bar::new(
            BarType::new(
                instrument.id(),
                BarSpecification::new(1, BarAggregation::Minute, PriceType::Mid),
                AggregationSource::Internal,
            ),
            Price::from("1.00020"),
            Price::from("1.00025"),
            Price::from("1.00005"),
            Price::from("1.00010"), // 10 pip move down (exactly 1 brick)
            Quantity::from(50),
            UnixNanos::from(60_000_000_000),
            UnixNanos::from(60_000_000_000),
        );

        aggregator.handle_bar(bar1);
        aggregator.handle_bar(bar2);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);

        let bar = handler_guard.first().unwrap();
        assert_eq!(bar.open, Price::from("1.00020"));
        assert_eq!(bar.high, Price::from("1.00020"));
        assert_eq!(bar.low, Price::from("1.00010"));
        assert_eq!(bar.close, Price::from("1.00010"));
        assert_eq!(bar.volume, Quantity::from(150));
    }

    #[rstest]
    fn test_renko_bar_aggregator_brick_size_calculation(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);

        // Test different brick sizes
        let bar_spec_5 = BarSpecification::new(5, BarAggregation::Renko, PriceType::Mid); // 5 pip brick size
        let bar_type_5 = BarType::new(instrument.id(), bar_spec_5, AggregationSource::Internal);
        let (_handler_5, record) = recording_handler();

        let aggregator_5 = RenkoBarAggregator::new(
            bar_type_5,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // 5 pips * price_increment.raw (depends on precision mode)
        let expected_brick_size_5 = Price::from_decimal_dp(
            instrument.price_increment() * Decimal::from(5),
            instrument.price_precision(),
        )
        .unwrap();
        assert_eq!(aggregator_5.brick_size, expected_brick_size_5);

        let bar_spec_20 = BarSpecification::new(20, BarAggregation::Renko, PriceType::Mid); // 20 pip brick size
        let bar_type_20 = BarType::new(instrument.id(), bar_spec_20, AggregationSource::Internal);
        let (_handler_20, record) = recording_handler();

        let aggregator_20 = RenkoBarAggregator::new(
            bar_type_20,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // 20 pips * price_increment.raw (depends on precision mode)
        let expected_brick_size_20 = Price::from_decimal_dp(
            instrument.price_increment() * Decimal::from(20),
            instrument.price_precision(),
        )
        .unwrap();
        assert_eq!(aggregator_20.brick_size, expected_brick_size_20);
    }

    #[rstest]
    fn test_renko_bar_aggregator_sequential_updates(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // Sequential updates creating multiple bars
        aggregator.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );
        aggregator.update(
            Price::from("1.00010"),
            Quantity::from(1),
            UnixNanos::from(2000),
        ); // First brick
        aggregator.update(
            Price::from("1.00020"),
            Quantity::from(1),
            UnixNanos::from(3000),
        ); // Second brick
        aggregator.update(
            Price::from("1.00025"),
            Quantity::from(1),
            UnixNanos::from(4000),
        ); // Partial third brick
        let forming = aggregator.bar_forming();

        aggregator.update(
            Price::from("1.00030"),
            Quantity::from(1),
            UnixNanos::from(5000),
        ); // Complete third brick

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);
        assert_eq!(
            forming,
            Some(Bar::new(
                bar_type,
                Price::from("1.00020"),
                Price::from("1.00025"),
                Price::from("1.00020"),
                Price::from("1.00025"),
                Quantity::from(1),
                UnixNanos::from(4000),
                UnixNanos::from(4000),
            ))
        );

        let bar1 = &handler_guard[0];
        assert_eq!(bar1.open, Price::from("1.00000"));
        assert_eq!(bar1.close, Price::from("1.00010"));

        let bar2 = &handler_guard[1];
        assert_eq!(bar2.open, Price::from("1.00010"));
        assert_eq!(bar2.close, Price::from("1.00020"));

        let bar3 = &handler_guard[2];
        assert_eq!(bar3.open, Price::from("1.00020"));
        assert_eq!(bar3.close, Price::from("1.00030"));
    }

    #[rstest]
    fn test_renko_bar_aggregator_mixed_direction_movement(audusd_sim: CurrencyPair) {
        let instrument = InstrumentAny::CurrencyPair(audusd_sim);
        let bar_spec = BarSpecification::new(10, BarAggregation::Renko, PriceType::Mid); // 10 pip brick size
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = RenkoBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            instrument.price_increment(),
            record,
        );

        // Mixed direction movement: up then down
        aggregator.update(
            Price::from("1.00000"),
            Quantity::from(1),
            UnixNanos::from(1000),
        );
        aggregator.update(
            Price::from("1.00010"),
            Quantity::from(1),
            UnixNanos::from(2000),
        ); // Up brick
        aggregator.update(
            Price::from("0.99990"),
            Quantity::from(1),
            UnixNanos::from(3000),
        ); // Down 2 bricks (20 pips)

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);

        let bar1 = &handler_guard[0]; // Up brick
        assert_eq!(bar1.open, Price::from("1.00000"));
        assert_eq!(bar1.high, Price::from("1.00010"));
        assert_eq!(bar1.low, Price::from("1.00000"));
        assert_eq!(bar1.close, Price::from("1.00010"));

        let bar2 = &handler_guard[1]; // First down brick
        assert_eq!(bar2.open, Price::from("1.00010"));
        assert_eq!(bar2.high, Price::from("1.00010"));
        assert_eq!(bar2.low, Price::from("1.00000"));
        assert_eq!(bar2.close, Price::from("1.00000"));

        let bar3 = &handler_guard[2]; // Second down brick
        assert_eq!(bar3.open, Price::from("1.00000"));
        assert_eq!(bar3.high, Price::from("1.00000"));
        assert_eq!(bar3.low, Price::from("0.99990"));
        assert_eq!(bar3.close, Price::from("0.99990"));
    }

    #[rstest]
    fn test_tick_imbalance_bar_aggregator_mixed_trades_cancel_out(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(3, BarAggregation::TickImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        let sell = TradeTick {
            aggressor_side: AggressorSide::Sell,
            ..TradeTick::default()
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(sell);
        aggregator.handle_trade(buy);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 0);
    }

    #[rstest]
    fn test_tick_imbalance_bar_aggregator_no_aggressor_ignored(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::TickImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        let no_aggressor = TradeTick {
            aggressor_side: AggressorSide::NoAggressor,
            ..TradeTick::default()
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(no_aggressor);
        aggregator.handle_trade(buy);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
    }

    #[rstest]
    fn test_tick_runs_bar_aggregator_multiple_consecutive_runs(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(2, BarAggregation::TickRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = TickRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        let sell = TradeTick {
            aggressor_side: AggressorSide::Sell,
            ..TradeTick::default()
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(buy);
        aggregator.handle_trade(sell);
        aggregator.handle_trade(sell);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
    }

    #[rstest]
    fn test_volume_imbalance_bar_aggregator_large_trade_spans_bars(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::VolumeImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let large_trade = TradeTick {
            size: Quantity::from(25),
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };

        aggregator.handle_trade(large_trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
    }

    #[rstest]
    fn test_volume_imbalance_bar_aggregator_no_aggressor_does_not_affect_imbalance(
        equity_aapl: Equity,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::VolumeImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let buy = TradeTick {
            size: Quantity::from(5),
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        let no_aggressor = TradeTick {
            size: Quantity::from(3),
            aggressor_side: AggressorSide::NoAggressor,
            ..TradeTick::default()
        };

        aggregator.handle_trade(buy);
        aggregator.handle_trade(no_aggressor);
        aggregator.handle_trade(buy);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
    }

    #[rstest]
    fn test_volume_runs_bar_aggregator_large_trade_spans_bars(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::VolumeRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let large_trade = TradeTick {
            size: Quantity::from(25),
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };

        aggregator.handle_trade(large_trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
    }

    #[rstest]
    fn test_value_runs_bar_aggregator_large_trade_spans_bars(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(50, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let large_trade = TradeTick {
            price: Price::from("5.00"),
            size: Quantity::from(25),
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };

        aggregator.handle_trade(large_trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
    }

    #[rstest]
    fn test_value_runs_bar_aggregator_keeps_leftover_volume_for_same_side_run(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(100, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // First trade spans one bar (value 150 = step 100 + 50 leftover), the
        // leftover 5 units must survive as the start of a new same-side run.
        let first = TradeTick {
            price: Price::from("10.00"),
            size: Quantity::from(15),
            aggressor_side: AggressorSide::Sell,
            ts_event: UnixNanos::from(1_000),
            ts_init: UnixNanos::from(1_000),
            ..TradeTick::default()
        };
        aggregator.handle_trade(first);

        // Second same-side trade completes the run (50 + 50 >= 100).
        let second = TradeTick {
            price: Price::from("10.00"),
            size: Quantity::from(5),
            aggressor_side: AggressorSide::Sell,
            ts_event: UnixNanos::from(2_000),
            ts_init: UnixNanos::from(2_000),
            ..TradeTick::default()
        };
        aggregator.handle_trade(second);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        assert_eq!(handler_guard[0].volume, Quantity::from(10));
        assert_eq!(handler_guard[1].volume, Quantity::from(10));
    }

    #[rstest]
    fn test_value_bar_high_price_low_step_no_zero_volume_bars(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(100, BarAggregation::Value, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // price=1000, size=3, value=3000, step=100 → size_chunk=0.1 rounds to 0 at precision 0
        aggregator.update(
            Price::from("1000.00"),
            Quantity::from(3),
            UnixNanos::default(),
        );

        // 3 bars (one per min-size unit), not 30 zero-volume bars
        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from(1));
        }
    }

    #[rstest]
    fn test_value_imbalance_high_price_low_step_no_zero_volume_bars(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(100, BarAggregation::ValueImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let trade = TradeTick {
            price: Price::from("1000.00"),
            size: Quantity::from(3),
            aggressor_side: AggressorSide::Buy,
            instrument_id: instrument.id(),
            ..TradeTick::default()
        };

        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from(1));
        }
    }

    #[rstest]
    fn test_value_imbalance_opposite_side_overshoot_emits_bar(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(100, BarAggregation::ValueImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueImbalanceBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        // Build seller imbalance of -50 (below step=100, no bar yet)
        let sell_tick = TradeTick {
            price: Price::from("10.00"),
            size: Quantity::from(5),
            aggressor_side: AggressorSide::Sell,
            instrument_id: instrument.id(),
            ..TradeTick::default()
        };

        // Opposite-side buyer: flatten amount 50/1000=0.05 < min_size (1),
        // clamp overshoots imbalance from -50 to +950, crossing threshold
        let buy_tick = TradeTick {
            price: Price::from("1000.00"),
            size: Quantity::from(1),
            aggressor_side: AggressorSide::Buy,
            instrument_id: instrument.id(),
            ts_init: UnixNanos::from(1),
            ts_event: UnixNanos::from(1),
            ..TradeTick::default()
        };

        aggregator.handle_trade(sell_tick);
        aggregator.handle_trade(buy_tick);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(handler_guard[0].volume, Quantity::from(6));
    }

    #[rstest]
    fn test_value_runs_high_price_low_step_no_zero_volume_bars(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(100, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let trade = TradeTick {
            price: Price::from("1000.00"),
            size: Quantity::from(3),
            aggressor_side: AggressorSide::Buy,
            instrument_id: instrument.id(),
            ..TradeTick::default()
        };

        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from(1));
        }
    }

    #[rstest]
    fn test_value_imbalance_bar_aggregator_exact_below_step_retains_pending() {
        // step=9_007_199_254; a single buy of 9007199253.999999999 @ price 1 has a notional
        // exactly one raw unit below the step. Exact Decimal arithmetic must NOT emit a bar; the
        // prior f64 path rounded the size up to 9007199254.0 and emitted early.
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let bar_spec = BarSpecification::new(
            9_007_199_254,
            BarAggregation::ValueImbalance,
            PriceType::Last,
        );
        let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueImbalanceBarAggregator::new(bar_type, 0, 9, record);

        let below_step = TradeTick {
            instrument_id,
            price: Price::from("1"),
            size: Quantity::from("9007199253.999999999"),
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        aggregator.handle_trade(below_step);

        assert!(handler.lock().is_empty());
        assert_eq!(
            aggregator.core.builder.volume,
            Quantity::from("9007199253.999999999"),
        );

        // One additional raw unit lifts the notional to exactly the step, emitting one bar whose
        // volume is the exact total raw input.
        let one_raw_unit = TradeTick {
            instrument_id,
            price: Price::from("1"),
            size: Quantity::from("0.000000001"),
            aggressor_side: AggressorSide::Buy,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
            ..TradeTick::default()
        };
        aggregator.handle_trade(one_raw_unit);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(
            handler_guard[0].volume,
            Quantity::from("9007199254.000000000")
        );
        assert_eq!(aggregator.core.builder.volume, Quantity::zero(9));
    }

    #[rstest]
    fn test_value_imbalance_bar_aggregator_conserves_volume_across_split_bars() {
        // step=4, price=1: a same-side buy of 10.000000003 splits into two full bars of value 4
        // and leaves a fractional 2.000000003 pending. Emitted plus pending volume must equal the
        // exact input across the several split bars.
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let bar_spec = BarSpecification::new(4, BarAggregation::ValueImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueImbalanceBarAggregator::new(bar_type, 0, 9, record);

        let input = Quantity::from("10.000000003");
        let trade = TradeTick {
            instrument_id,
            price: Price::from("1"),
            size: input,
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from("4.000000000"));
        }
        assert_eq!(
            aggregator.core.builder.volume,
            Quantity::from("2.000000003"),
        );
        let emitted_plus_pending = handler_guard
            .iter()
            .map(|bar| bar.volume.as_decimal())
            .sum::<Decimal>()
            + aggregator.core.builder.volume.as_decimal();
        assert_eq!(emitted_plus_pending, input.as_decimal());
    }

    #[rstest]
    fn test_value_runs_bar_aggregator_exact_below_step_retains_pending() {
        // step=9_007_199_254; a single buy of 9007199253.999999999 @ price 1 sits one raw unit
        // below the step. Exact Decimal arithmetic must NOT emit a bar; the prior f64 path rounded
        // the size up and emitted early.
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let bar_spec =
            BarSpecification::new(9_007_199_254, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(bar_type, 0, 9, record);

        let below_step = TradeTick {
            instrument_id,
            price: Price::from("1"),
            size: Quantity::from("9007199253.999999999"),
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        aggregator.handle_trade(below_step);

        assert!(handler.lock().is_empty());
        assert_eq!(
            aggregator.core.builder.volume,
            Quantity::from("9007199253.999999999"),
        );

        // One additional same-side raw unit completes the run at exactly the step, emitting one bar
        // whose volume is the exact total raw input.
        let one_raw_unit = TradeTick {
            instrument_id,
            price: Price::from("1"),
            size: Quantity::from("0.000000001"),
            aggressor_side: AggressorSide::Buy,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
            ..TradeTick::default()
        };
        aggregator.handle_trade(one_raw_unit);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(
            handler_guard[0].volume,
            Quantity::from("9007199254.000000000")
        );
        assert_eq!(aggregator.core.builder.volume, Quantity::zero(9));
    }

    #[rstest]
    fn test_value_runs_bar_aggregator_conserves_volume_across_split_bars() {
        // step=4, price=1: a same-side buy of 10.000000003 splits into two full bars of value 4 and
        // keeps a fractional 2.000000003 as the leftover of the same-side run. Emitted plus pending
        // volume must equal the exact input across the several split bars.
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let bar_spec = BarSpecification::new(4, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(bar_type, 0, 9, record);

        let input = Quantity::from("10.000000003");
        let trade = TradeTick {
            instrument_id,
            price: Price::from("1"),
            size: input,
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from("4.000000000"));
        }
        assert_eq!(
            aggregator.core.builder.volume,
            Quantity::from("2.000000003"),
        );
        let emitted_plus_pending = handler_guard
            .iter()
            .map(|bar| bar.volume.as_decimal())
            .sum::<Decimal>()
            + aggregator.core.builder.volume.as_decimal();
        assert_eq!(emitted_plus_pending, input.as_decimal());
    }

    #[rstest]
    fn test_value_imbalance_bar_aggregator_no_aggressor_and_zero_price_fall_back_to_plain_volume() {
        // NoAggressor and zero-price trades carry no usable side signal, so they bypass imbalance
        // splitting and accumulate as plain builder volume without emitting a bar.
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let bar_spec = BarSpecification::new(100, BarAggregation::ValueImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueImbalanceBarAggregator::new(bar_type, 2, 0, record);

        let no_aggressor = TradeTick {
            instrument_id,
            price: Price::from("10.00"),
            size: Quantity::from(3),
            aggressor_side: AggressorSide::NoAggressor,
            ..TradeTick::default()
        };
        let zero_price = TradeTick {
            instrument_id,
            price: Price::from("0.00"),
            size: Quantity::from(4),
            aggressor_side: AggressorSide::Buy,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
            ..TradeTick::default()
        };
        aggregator.handle_trade(no_aggressor);
        aggregator.handle_trade(zero_price);

        assert!(handler.lock().is_empty());
        assert_eq!(aggregator.core.builder.volume, Quantity::from(7));
    }

    #[rstest]
    fn test_value_runs_bar_aggregator_no_aggressor_and_zero_price_fall_back_to_plain_volume() {
        // NoAggressor and zero-price trades carry no usable side signal, so they bypass the run
        // splitting and accumulate as plain builder volume without emitting a bar or resetting.
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let bar_spec = BarSpecification::new(100, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(bar_type, 2, 0, record);

        let no_aggressor = TradeTick {
            instrument_id,
            price: Price::from("10.00"),
            size: Quantity::from(3),
            aggressor_side: AggressorSide::NoAggressor,
            ..TradeTick::default()
        };
        let zero_price = TradeTick {
            instrument_id,
            price: Price::from("0.00"),
            size: Quantity::from(4),
            aggressor_side: AggressorSide::Buy,
            ts_event: UnixNanos::from(1),
            ts_init: UnixNanos::from(1),
            ..TradeTick::default()
        };
        aggregator.handle_trade(no_aggressor);
        aggregator.handle_trade(zero_price);

        assert!(handler.lock().is_empty());
        assert_eq!(aggregator.core.builder.volume, Quantity::from(7));
    }

    #[rstest]
    fn test_value_imbalance_bar_aggregator_conserves_volume_with_indivisible_price() {
        // step=1, price=3, size precision 1: the ideal split 1/3 rounds to 0.3, so each emitted bar
        // carries a notional of 0.9 (below the step) exactly as the reference ValueBarAggregator
        // does with a non-dividing price. Per-bar notional is approximate by design, but total
        // volume (emitted plus pending) must still equal the exact input.
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let bar_spec = BarSpecification::new(1, BarAggregation::ValueImbalance, PriceType::Last);
        let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueImbalanceBarAggregator::new(bar_type, 2, 1, record);

        let input = Quantity::from("1.0");
        let trade = TradeTick {
            instrument_id,
            price: Price::from("3.00"),
            size: input,
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from("0.3"));
        }
        assert_eq!(aggregator.core.builder.volume, Quantity::from("0.1"));
        let emitted_plus_pending = handler_guard
            .iter()
            .map(|bar| bar.volume.as_decimal())
            .sum::<Decimal>()
            + aggregator.core.builder.volume.as_decimal();
        assert_eq!(emitted_plus_pending, input.as_decimal());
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
    fn test_value_runs_bar_aggregator_conserves_volume_with_indivisible_price() {
        // step=1, price=3, size precision 1: the ideal split 1/3 rounds to 0.3, so each emitted bar
        // carries a notional of 0.9 (below the step) exactly as the reference ValueBarAggregator
        // does with a non-dividing price. Per-bar notional is approximate by design, but total
        // volume (emitted plus pending) must still equal the exact input.
        let instrument_id = InstrumentId::from("AAPL.XNAS");
        let bar_spec = BarSpecification::new(1, BarAggregation::ValueRuns, PriceType::Last);
        let bar_type = BarType::new(instrument_id, bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = ValueRunsBarAggregator::new(bar_type, 2, 1, record);

        let input = Quantity::from("1.0");
        let trade = TradeTick {
            instrument_id,
            price: Price::from("3.00"),
            size: input,
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };
        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 3);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume, Quantity::from("0.3"));
        }
        assert_eq!(aggregator.core.builder.volume, Quantity::from("0.1"));
        let emitted_plus_pending = handler_guard
            .iter()
            .map(|bar| bar.volume.as_decimal())
            .sum::<Decimal>()
            + aggregator.core.builder.volume.as_decimal();
        assert_eq!(emitted_plus_pending, input.as_decimal());
    }

    #[rstest]
    #[case(1000_u64)]
    #[case(1500_u64)]
    fn test_volume_imbalance_bar_aggregator_large_step_no_overflow(
        equity_aapl: Equity,
        #[case] step: u64,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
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

        let trade = TradeTick {
            size: Quantity::from(step * 2),
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };

        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume.as_f64(), step as f64);
        }
    }

    #[rstest]
    fn test_volume_imbalance_bar_aggregator_different_large_steps_produce_different_bar_counts(
        equity_aapl: Equity,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let total_volume = 3000_u64;
        let mut results = Vec::new();

        for step in [1000_usize, 1500] {
            let bar_spec =
                BarSpecification::new(step, BarAggregation::VolumeImbalance, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let (handler, record) = recording_handler();

            let mut aggregator = VolumeImbalanceBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                record,
            );

            let trade = TradeTick {
                size: Quantity::from(total_volume),
                aggressor_side: AggressorSide::Buy,
                ..TradeTick::default()
            };

            aggregator.handle_trade(trade);

            let handler_guard = handler.lock();
            results.push(handler_guard.len());
        }

        assert_eq!(results[0], 3); // 3000 / 1000
        assert_eq!(results[1], 2); // 3000 / 1500
        assert_ne!(results[0], results[1]);
    }

    #[rstest]
    #[case(1000_u64)]
    #[case(1500_u64)]
    fn test_volume_runs_bar_aggregator_large_step_no_overflow(
        equity_aapl: Equity,
        #[case] step: u64,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec =
            BarSpecification::new(step as usize, BarAggregation::VolumeRuns, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();

        let mut aggregator = VolumeRunsBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let trade = TradeTick {
            size: Quantity::from(step * 2),
            aggressor_side: AggressorSide::Buy,
            ..TradeTick::default()
        };

        aggregator.handle_trade(trade);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 2);
        for bar in handler_guard.iter() {
            assert_eq!(bar.volume.as_f64(), step as f64);
        }
    }

    #[rstest]
    fn test_volume_runs_bar_aggregator_different_large_steps_produce_different_bar_counts(
        equity_aapl: Equity,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let total_volume = 3000_u64;
        let mut results = Vec::new();

        for step in [1000_usize, 1500] {
            let bar_spec = BarSpecification::new(step, BarAggregation::VolumeRuns, PriceType::Last);
            let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
            let (handler, record) = recording_handler();

            let mut aggregator = VolumeRunsBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                record,
            );

            let trade = TradeTick {
                size: Quantity::from(total_volume),
                aggressor_side: AggressorSide::Buy,
                ..TradeTick::default()
            };

            aggregator.handle_trade(trade);

            let handler_guard = handler.lock();
            results.push(handler_guard.len());
        }

        assert_eq!(results[0], 3); // 3000 / 1000
        assert_eq!(results[1], 2); // 3000 / 1500
        assert_ne!(results[0], results[1]);
    }

    #[rstest]
    #[case::right_open(BarIntervalType::RightOpen, "100.00", 1)]
    #[case::left_open(BarIntervalType::LeftOpen, "102.00", 3)]
    fn test_time_bar_historical_boundary_waits_for_equal_timestamp_ticks(
        equity_aapl: Equity,
        #[case] interval: BarIntervalType,
        #[case] close: &str,
        #[case] volume: u64,
    ) {
        let bar_type = BarType::from(format!("{}-1-SECOND-LAST-INTERNAL", equity_aapl.id).as_str());
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut agg = TimeBarAggregator::new(
            bar_type,
            2,
            0,
            clock,
            record,
            true,
            true,
            interval,
            None,
            TimeZone::UTC,
            0,
            false,
        );
        agg.historical_mode = true;
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(agg)));
        rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));
        for (ts, price) in [
            (10_500_000_000_u64, "100.00"),
            (11_000_000_000, "101.00"),
            (11_000_000_000, "102.00"),
            (10_750_000_000, "999.00"),
            (11_500_000_000, "103.00"),
        ] {
            rc.borrow_mut()
                .update(Price::from(price), Quantity::from(1), UnixNanos::from(ts));
        }

        let expected = Bar::new(
            bar_type,
            Price::from("100.00"),
            Price::from(close),
            Price::from("100.00"),
            Price::from(close),
            Quantity::from(volume),
            UnixNanos::from(11_000_000_000),
            UnixNanos::from(11_000_000_000),
        );

        assert_eq!(*handler.lock(), vec![expected]);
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
    fn test_spread_quote_futures_pricing_signed_ratios(equity_aapl: Equity) {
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
        agg.handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("10.00"),
            Price::from("10.10"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));
        agg.handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("20.00"),
            Price::from("20.10"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));
        let quotes = handler.lock();
        assert_eq!(quotes.len(), 1);
        let q = &quotes[0];
        assert_eq!(q.instrument_id, spread_id);
        assert_eq!(q.bid_price, Price::from("-10.10"));
        assert_eq!(q.ask_price, Price::from("-9.90"));
    }

    #[rstest]
    fn test_spread_quote_size_calculation_non_unit_ratios(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let leg1 = instrument.id();
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = vec![(leg1, 2_i64), (leg2, -1_i64)];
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
        agg.handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("10.00"),
            Price::from("10.10"),
            Quantity::from(100),
            Quantity::from(40),
            ts,
            ts,
        ));
        agg.handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("10.00"),
            Price::from("10.10"),
            Quantity::from(50),
            Quantity::from(30),
            ts,
            ts,
        ));
        let quotes = handler.lock();
        assert_eq!(quotes.len(), 1);
        let q = &quotes[0];
        assert_eq!(q.bid_size, Quantity::from(30));
        assert_eq!(q.ask_size, Quantity::from(20));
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

    #[rstest]
    fn test_spread_quote_timer_driven_emission_cadence(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let leg1 = instrument.id();
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(0));

        let agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            true,
            instrument.price_precision(),
            0,
            Box::new(record),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            false,
            Some(1),
            0,
            false,
            60,
            None,
            None,
        );
        let rc = Rc::new(RefCell::new(agg));
        rc.borrow_mut().prepare_for_timer_mode(&rc);
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

        for event in clock.borrow_mut().advance_time(UnixNanos::from(0), true) {
            rc.borrow_mut().on_timer_fire(event.ts_event);
        }
        assert_eq!(handler.lock().len(), 0);

        let ts1 = UnixNanos::from(1_000_000_000);
        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("100.00"),
            Price::from("100.10"),
            Quantity::from(10),
            Quantity::from(10),
            ts1,
            ts1,
        ));
        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("99.00"),
            Price::from("99.10"),
            Quantity::from(10),
            Quantity::from(10),
            ts1,
            ts1,
        ));

        for event in clock.borrow_mut().advance_time(ts1, true) {
            rc.borrow_mut().on_timer_fire(event.ts_event);
        }

        {
            let quotes = handler.lock();
            assert_eq!(quotes.len(), 1);
            assert_eq!(quotes[0].ts_event, ts1);
            assert_eq!(quotes[0].ts_init, ts1);
        }

        let ts2 = UnixNanos::from(2_000_000_000);
        for event in clock.borrow_mut().advance_time(ts2, true) {
            rc.borrow_mut().on_timer_fire(event.ts_event);
        }

        let quotes = handler.lock();
        assert_eq!(quotes.len(), 1);
    }

    #[rstest]
    fn test_spread_quote_historical_timer_waits_for_all_legs(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let leg1 = instrument.id();
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            true,
            instrument.price_precision(),
            0,
            Box::new(record),
            // need clock for set_clock after
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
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
        rc.borrow_mut().set_clock(clock);

        let ts1 = UnixNanos::from(1_000_000_000);
        let ts2 = UnixNanos::from(2_000_000_000);
        let ts3 = UnixNanos::from(3_000_000_000);
        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("100.00"),
            Price::from("100.10"),
            Quantity::from(10),
            Quantity::from(10),
            ts1,
            ts1,
        ));
        assert_eq!(handler.lock().len(), 0);

        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("99.00"),
            Price::from("99.10"),
            Quantity::from(10),
            Quantity::from(10),
            ts2,
            ts2,
        ));
        assert_eq!(handler.lock().len(), 0);

        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("100.00"),
            Price::from("100.10"),
            Quantity::from(10),
            Quantity::from(10),
            ts3,
            ts3,
        ));
        let quotes = handler.lock();
        assert_eq!(
            quotes.len(),
            1,
            "deferred event at ts2 is processed when we have all legs and advance to ts3"
        );
    }

    #[rstest]
    fn test_spread_quote_historical_flush_emits_pending_final_quote(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let leg1 = instrument.id();
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            true,
            instrument.price_precision(),
            0,
            Box::new(record),
            // need clock for set_clock after
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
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
        rc.borrow_mut().set_clock(clock);

        let ts1 = UnixNanos::from(1_000_000_000);
        let ts2 = UnixNanos::from(2_000_000_000);
        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("100.00"),
            Price::from("100.10"),
            Quantity::from(10),
            Quantity::from(10),
            ts1,
            ts1,
        ));
        rc.borrow_mut().handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("99.00"),
            Price::from("99.10"),
            Quantity::from(10),
            Quantity::from(10),
            ts2,
            ts2,
        ));

        assert_eq!(handler.lock().len(), 0);

        rc.borrow_mut().flush_pending_historical_quote();

        let quotes = handler.lock();
        assert_eq!(
            quotes.len(),
            1,
            "final historical quote should be emitted when the deferred event is flushed",
        );
        assert_eq!(quotes[0].ts_event, ts2);
    }

    #[rstest]
    #[case::exact_price(2, 0, ("8", "10"), ("0.80", "0.95"), ("4", "5"))]
    #[case::one_sided(-2, 0, ("0", "9"), ("-0.70", "-0.55"), ("4", "0"))]
    #[case::whole(2, 0, ("7", "9"), ("0.80", "0.95"), ("3", "4"))]
    #[case::negative(-2, 0, ("7", "9"), ("-0.70", "-0.55"), ("4", "3"))]
    #[case::zero(2, 0, ("1", "1"), ("0.80", "0.95"), ("0", "0"))]
    #[case::fractional(2, 1, ("7.1", "9.1"), ("0.80", "0.95"), ("3.5", "4.5"))]
    fn test_spread_quote_net_prices_are_exact_and_sizes_floor_to_whole_packages(
        equity_aapl: Equity,
        #[case] ratio: i64,
        #[case] size_precision: u8,
        #[case] leg_sizes: (&str, &str),
        #[case] expected_prices: (&str, &str),
        #[case] expected_sizes: (&str, &str),
    ) {
        let leg1 = equity_aapl.id();
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = [(leg1, ratio), (leg2, 1)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let rounder = FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap();

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            true,
            2,
            size_precision,
            Box::new(record),
            clock,
            false,
            None,
            0,
            true,
            60,
            None,
            Some(Box::new(rounder)),
        );

        let ts = UnixNanos::from(1_000_000_000);
        agg.handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("0.35"),
            Price::from("0.40"),
            Quantity::from(leg_sizes.0),
            Quantity::from(leg_sizes.1),
            ts,
            ts,
        ));
        agg.handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("0.10"),
            Price::from("0.15"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));

        let quotes = handler.lock();
        assert_eq!(quotes.len(), 1);
        let q = &quotes[0];
        assert_eq!(q.bid_size, Quantity::from(expected_sizes.0));
        assert_eq!(q.ask_size, Quantity::from(expected_sizes.1));
        assert_eq!(q.bid_price, Price::from(expected_prices.0));
        assert_eq!(q.ask_price, Price::from(expected_prices.1));
        assert_eq!(q.bid_price.precision, 2);
        assert_eq!(q.ask_price.precision, 2);
        assert_eq!(q.bid_size.precision, size_precision);
        assert_eq!(q.ask_size.precision, size_precision);
        assert_eq!(q.instrument_id, spread_id);
        assert_eq!(q.ts_event, ts);
        assert_eq!(q.ts_init, ts);
    }

    #[rstest]
    #[case::large_ratio(
        &[("9000000000", 9_000_000_000_000_000_000), ("9000000000", -9_000_000_000_000_000_000)],
        "0.00", "0.00", "0"
    )]
    #[case::min_ratio(&[("1", i64::MIN), ("1", i64::MAX), ("1", 1)], "0.00", "0.00", "0")]
    #[cfg_attr(not(feature = "high-precision"), case::mixed_precision_below(
        &[("1.00", 1), ("0.000000001", -1)], "0.99", "1.00", "100"
    ))]
    #[cfg_attr(feature = "high-precision", case::mixed_precision_below(
        &[("1.00", 1), ("0.0000000000000001", -1)], "0.99", "1.00", "100"
    ))]
    #[cfg_attr(not(feature = "high-precision"), case::mixed_precision_above(
        &[("1.00", 1), ("0.000000001", 1)], "1.00", "1.01", "100"
    ))]
    #[cfg_attr(feature = "high-precision", case::mixed_precision_above(
        &[("1.00", 1), ("0.0000000000000001", 1)], "1.00", "1.01", "100"
    ))]
    #[case::large_sum_cancellation(
        &[("9000000000", 9_000_000_000_000_000_000), ("9000000000", 9_000_000_000_000_000_000),
          ("9000000000", 9_000_000_000_000_000_000), ("9000000000", -9_000_000_000_000_000_000),
          ("9000000000", -9_000_000_000_000_000_000), ("9000000000", -9_000_000_000_000_000_000)],
        "0.00", "0.00", "0"
    )]
    #[cfg_attr(feature = "high-precision", case::high_precision_cancellation(
        &[("10000000000000.0000000000000006", 1), ("10000000000000.0000000000000000", -1),
          ("0.0099999999999994", 1)],
        "0.01", "0.01", "100"
    ))]
    #[case::between_positive(&[("1.003", 1), ("0.001", 1)], "1.00", "1.01", "100")]
    #[case::between_negative(&[("1.003", -1), ("0.001", -1)], "-1.01", "-1.00", "100")]
    fn test_spread_quote_exact_net_price(
        #[case] legs: &[(&str, i64)],
        #[case] bid: &str,
        #[case] ask: &str,
        #[case] size: &str,
        #[values(false, true)] use_rounder: bool,
    ) {
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let leg_ids: Vec<_> = legs
            .iter()
            .enumerate()
            .map(|(i, &(_, ratio))| (InstrumentId::from(format!("LEG{i}.XNAS").as_str()), ratio))
            .collect();
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let rounder = use_rounder.then(|| {
            Box::new(FixedTickSchemeRounder::new(Price::from("0.01"), 2).unwrap())
                as Box<dyn SpreadPriceRounder>
        });
        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &leg_ids,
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
        for ((leg_id, _), (price, _)) in leg_ids.iter().zip(legs) {
            let price = Price::from(*price);
            let size = Quantity::from(100);
            agg.handle_quote_tick(QuoteTick::new(*leg_id, price, price, size, size, ts, ts));
        }
        let expected = QuoteTick::new(
            spread_id,
            Price::from(bid),
            Price::from(ask),
            Quantity::from(size),
            Quantity::from(size),
            ts,
            ts,
        );
        let quotes = handler.lock();
        assert_eq!(*quotes, vec![expected]);
        assert_eq!(quotes[0].bid_price.precision, 2);
        assert_eq!(quotes[0].ask_price.precision, 2);
        assert_eq!(quotes[0].bid_size.precision, 0);
        assert_eq!(quotes[0].ask_size.precision, 0);
    }

    #[rstest]
    fn test_spread_quote_mixed_precision_one_raw_unit() {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            true,
            FIXED_PRECISION,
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
        let ts = UnixNanos::from(1);
        let size = Quantity::from(1);
        let price = Price::from("1.00");
        agg.handle_quote_tick(QuoteTick::new(leg1, price, price, size, size, ts, ts));
        let bid = Price::from_raw(price.raw() - 1, FIXED_PRECISION);
        let ask = Price::from_raw(price.raw(), FIXED_PRECISION);
        agg.handle_quote_tick(QuoteTick::new(leg2, bid, ask, size, size, ts, ts));
        let expected = QuoteTick::new(
            spread_id,
            Price::zero(FIXED_PRECISION),
            Price::from_raw(1, FIXED_PRECISION),
            size,
            size,
            ts,
            ts,
        );
        assert_eq!(*handler.lock(), vec![expected]);
        assert_eq!(handler.lock()[0].bid_price.precision, FIXED_PRECISION);
        assert_eq!(handler.lock()[0].ask_price.precision, FIXED_PRECISION);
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
    #[case::precision(false, false, ("21.92", "22.16"), ("44.42", "44.44"), "-22.39", "-22.38")]
    #[case::fixed_tick(false, true, ("21.75", "22.25"), ("44.25", "44.75"), "-22.50", "-22.45")]
    #[case::unlocked(false, true, ("21.92", "22.16"), ("44.42", "44.44"), "-22.40", "-22.35")]
    #[case::net_precision(true, false, ("22.00", "22.00"), ("44.50", "44.50"), "-22.50", "-22.50")]
    #[case::net_fixed_tick(true, true, ("22.00", "22.00"), ("44.50", "44.50"), "-22.50", "-22.50")]
    #[case::fallback(false, false, ("22.00", "22.00"), ("44.50", "44.50"), "-22.50", "-22.50")]
    fn test_spread_quote_vega_on_grid(
        #[case] disable_vega_pricing: bool,
        #[case] use_rounder: bool,
        #[case] call: (&str, &str),
        #[case] put: (&str, &str),
        #[case] expected_bid: &str,
        #[case] expected_ask: &str,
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
            Box::new(FixedTickSchemeRounder::new(Price::from("0.05"), 2).unwrap())
                as Box<dyn SpreadPriceRounder>
        });
        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            false,
            2,
            0,
            Box::new(record),
            clock,
            false,
            None,
            0,
            disable_vega_pricing,
            60,
            Some(Box::new(provider)),
            rounder,
        );
        let ts = UnixNanos::from(1);
        let size = Quantity::from(100);

        for (leg, bid, ask) in [(leg1, call.0, call.1), (leg2, put.0, put.1)] {
            let bid = Price::from(bid);
            let ask = Price::from(ask);
            agg.handle_quote_tick(QuoteTick::new(leg, bid, ask, size, size, ts, ts));
        }

        let expected = QuoteTick::new(
            spread_id,
            Price::from(expected_bid),
            Price::from(expected_ask),
            size,
            size,
            ts,
            ts,
        );
        assert_eq!(*handler.lock(), vec![expected]);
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
    #[case::noisy_bid(
        2, "0.01", [("2.01", "2.05"), ("1.04", "1.06")], (0.30, 0.15), ("0.97", "0.99")
    )]
    #[case::off_grid(
        2, "0.01", [("2.01", "2.06"), ("1.04", "1.06")], (0.30, 0.15), ("0.97", "1.00")
    )]
    #[case::large_scaled_price(
        9,
        "0.000000005",
        [("10000000.000000015", "10000000.000000045"), ("0.000000000", "0.000000000")],
        (1.0, 2.0),
        ("10000000.000000015", "10000000.000000045")
    )]
    #[case::never_crossed(
        9,
        "0.000000001",
        [("3000000.000000000", "3000000.000000003"), ("0.000000000", "0.000000000")],
        (1.0, 1.0),
        ("3000000.000000001", "3000000.000000002")
    )]
    #[case::small_vega(
        2, "0.01", [("499.95", "500.05"), ("20.00", "20.00")], (0.001, 0.978), ("431.15", "528.85")
    )]
    #[case::just_off_grid(
        2, "0.01", [("0.969", "0.991"), ("0.000", "0.000")], (1.0, 2.0), ("0.96", "1.00")
    )]
    fn test_spread_quote_vega_rounds_to_price_grid(
        #[case] precision: u8,
        #[case] tick: &str,
        #[case] prices: [(&str, &str); 2],
        #[case] vegas: (f64, f64),
        #[case] expected: (&str, &str),
        #[values(false, true)] use_rounder: bool,
    ) {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let mut provider = MapVegaProvider::new();
        provider.insert(leg1, vegas.0);
        provider.insert(leg2, vegas.1);
        let rounder = use_rounder.then(|| {
            Box::new(FixedTickSchemeRounder::new(Price::from(tick), precision).unwrap())
                as Box<dyn SpreadPriceRounder>
        });
        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            false,
            precision,
            0,
            Box::new(record),
            Rc::new(RefCell::new(VirtualClock::new())),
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

        for (leg, (bid, ask)) in [leg1, leg2].into_iter().zip(prices) {
            let bid = Price::from(bid);
            let ask = Price::from(ask);
            agg.handle_quote_tick(QuoteTick::new(leg, bid, ask, size, size, ts, ts));
        }

        let expected = QuoteTick::new(
            spread_id,
            Price::from(expected.0),
            Price::from(expected.1),
            size,
            size,
            ts,
            ts,
        );
        assert_eq!(*handler.lock(), vec![expected]);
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
    #[case(0.15, "-1.03", "-0.97")]
    #[case(f64::NAN, "-1.20", "-0.80")]
    fn test_spread_quote_option_vega_weighting(
        equity_aapl: Equity,
        #[case] vega: f64,
        #[case] bid: &str,
        #[case] ask: &str,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let leg1 = instrument.id();
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut vega_provider = MapVegaProvider::new();
        vega_provider.insert(leg1, vega);
        vega_provider.insert(leg2, 0.12);

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &legs,
            false,
            instrument.price_precision(),
            0,
            Box::new(record),
            clock,
            false,
            None,
            0,
            false,
            60,
            Some(Box::new(vega_provider)),
            None,
        );

        let ts = UnixNanos::from(1_000_000_000);
        agg.handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("10.00"),
            Price::from("10.20"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));
        agg.handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("11.00"),
            Price::from("11.20"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));
        let quotes = handler.lock();
        assert_eq!(quotes.len(), 1);
        let q = &quotes[0];
        assert_eq!(q.instrument_id, spread_id);
        assert_eq!(q.bid_price, Price::from(bid));
        assert_eq!(q.ask_price, Price::from(ask));
        assert_eq!(q.bid_size, Quantity::from(100));
        assert_eq!(q.ask_size, Quantity::from(100));
        assert_eq!(q.ts_event, ts);
        assert_eq!(q.ts_init, ts);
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
    #[case::missing(None)]
    #[case::zero(Some(0.0))]
    #[case::nan(Some(f64::NAN))]
    #[case::infinite(Some(f64::INFINITY))]
    fn test_spread_quote_unusable_leg_vega_uses_component_quotes(
        #[case] vega: Option<f64>,
        #[values(false, true)] had_vega_quote: bool,
    ) {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (initial_handler, initial_record) = recording_handler();
        let (handler, record) = recording_handler();
        let mut provider = MapVegaProvider::new();
        provider.insert(leg1, 0.15);
        provider.insert(leg2, 0.12);
        let mut unusable_provider = MapVegaProvider::new();
        unusable_provider.insert(leg1, 0.15);

        if let Some(vega) = vega {
            unusable_provider.insert(leg2, vega);
        }

        let mut agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            false,
            2,
            0,
            Box::new(initial_record),
            Rc::new(RefCell::new(VirtualClock::new())),
            false,
            None,
            0,
            false,
            60,
            Some(Box::new(provider)),
            None,
        );

        agg.handle_quote_tick(quote_at(leg1, "10.00", "10.20", 1));

        if had_vega_quote {
            agg.handle_quote_tick(quote_at(leg2, "11.00", "11.20", 1));
        }

        agg.set_historical_mode(false, Box::new(record), Some(Box::new(unusable_provider)));
        agg.handle_quote_tick(quote_at(leg2, "11.00", "11.20", 2));

        let initial_expected = had_vega_quote.then(|| quote_at(spread_id, "-1.03", "-0.97", 1));
        assert_eq!(*initial_handler.lock(), Vec::from_iter(initial_expected));
        assert_eq!(
            *handler.lock(),
            vec![quote_at(spread_id, "-1.20", "-0.80", 2)]
        );
    }

    #[rstest]
    fn test_spread_quote_vega_timeout_ends_at_deadline() {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let mut provider = MapVegaProvider::new();
        provider.insert(leg1, 0.15);
        provider.insert(leg2, 0.12);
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
            None,
        );
        let start = 1_000_000_000;
        let deadline = 61_000_000_000;

        // Locked legs give no vega width, which starts the timeout
        agg.handle_quote_tick(quote_at(leg1, "10.10", "10.10", start));
        agg.handle_quote_tick(quote_at(leg2, "11.10", "11.10", start));
        agg.handle_quote_tick(quote_at(leg1, "10.00", "10.20", deadline - 1));
        agg.handle_quote_tick(quote_at(leg2, "11.00", "11.20", deadline));

        assert_eq!(
            *handler.lock(),
            vec![
                quote_at(spread_id, "-1.00", "-1.00", start),
                quote_at(spread_id, "-1.10", "-0.90", deadline - 1),
                quote_at(spread_id, "-1.03", "-0.97", deadline),
            ]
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
    #[case::ends_at_deadline(3_500_000_000, 4_500_000_000, 4_000_000_000)]
    #[case::adds_no_quote(4_200_000_000, 5_500_000_000, 5_000_000_000)]
    fn test_spread_quote_historical_timer_vega_timeout(
        #[case] update_ts: u64,
        #[case] close_ts: u64,
        #[case] resumed_ts: u64,
    ) {
        let leg1 = InstrumentId::from("AAPL.XNAS");
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let (handler, record) = recording_handler();
        let mut provider = MapVegaProvider::new();
        provider.insert(leg1, 0.15);
        provider.insert(leg2, 0.12);
        let agg = SpreadQuoteAggregator::new(
            spread_id,
            &[(leg1, 1), (leg2, -1)],
            false,
            2,
            0,
            Box::new(record),
            Rc::new(RefCell::new(VirtualClock::new())),
            true,
            Some(1),
            0,
            false,
            2,
            Some(Box::new(provider)),
            None,
        );
        let rc = Rc::new(RefCell::new(agg));
        rc.borrow_mut().prepare_for_timer_mode(&rc);

        // The 2s build runs at 2.5s on the clock, and its timeout ends at 4s
        for (leg, bid, ask, ts) in [
            (leg1, "10.10", "10.10", 1_500_000_000),
            (leg2, "11.10", "11.10", 1_500_000_000),
            (leg1, "10.00", "10.20", 2_500_000_000),
            (leg2, "11.00", "11.20", update_ts),
            (leg1, "10.00", "10.20", close_ts),
        ] {
            rc.borrow_mut()
                .handle_quote_tick(quote_at(leg, bid, ask, ts));
        }

        assert_eq!(
            *handler.lock(),
            vec![
                quote_at(spread_id, "-1.00", "-1.00", 2_000_000_000),
                quote_at(spread_id, "-1.10", "-0.90", 3_000_000_000),
                quote_at(spread_id, "-1.03", "-0.97", resumed_ts),
            ]
        );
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

    fn quote_at(instrument_id: InstrumentId, bid: &str, ask: &str, ts: u64) -> QuoteTick {
        let size = Quantity::from(100);
        let ts = UnixNanos::from(ts);
        QuoteTick::new(
            instrument_id,
            Price::from(bid),
            Price::from(ask),
            size,
            size,
            ts,
            ts,
        )
    }

    #[rstest]
    fn test_spread_quote_negative_prices_tick_scheme(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let leg1 = instrument.id();
        let leg2 = InstrumentId::from("MSFT.XNAS");
        let spread_id = InstrumentId::from("SPREAD.XNAS");
        let legs = vec![(leg1, 1_i64), (leg2, -1_i64)];
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        let rounder = FixedTickSchemeRounder::new(Price::from("0.01"), 2).unwrap();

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
            false,
            60,
            None,
            Some(Box::new(rounder)),
        );

        let ts = UnixNanos::from(1_000_000_000);
        agg.handle_quote_tick(QuoteTick::new(
            leg1,
            Price::from("10.00"),
            Price::from("10.10"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));
        agg.handle_quote_tick(QuoteTick::new(
            leg2,
            Price::from("20.00"),
            Price::from("20.10"),
            Quantity::from(100),
            Quantity::from(100),
            ts,
            ts,
        ));
        let quotes = handler.lock();
        assert_eq!(quotes.len(), 1);
        let q = &quotes[0];
        assert_eq!(q.bid_price, Price::from("-10.10"));
        assert_eq!(q.ask_price, Price::from("-9.90"));
    }

    #[rstest]
    #[case(BarIntervalType::LeftOpen)]
    #[case(BarIntervalType::RightOpen)]
    fn test_time_bar_skip_first_non_full_bar_noop_on_boundary(
        equity_aapl: Equity,
        #[case] interval_type: BarIntervalType,
    ) {
        // When the clock sits on a bar boundary, fire_immediately=true and
        // first_close_ns equals that boundary. Every subsequent bar closes
        // strictly after first_close_ns, so skip_first_non_full_bar never
        // triggers and both bars emit.
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(1_000_000_000));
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
            UnixNanos::from(1_000_000_000),
        );
        rc.borrow_mut().build_bar(&TimeEvent::new(
            event_name,
            UUID4::new(),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(2_000_000_000),
        ));
        rc.borrow_mut().update(
            Price::from("101.00"),
            Quantity::from(1),
            UnixNanos::from(2_500_000_000),
        );
        rc.borrow_mut().build_bar(&TimeEvent::new(
            event_name,
            UUID4::new(),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        ));

        let bars = handler.lock();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].close, Price::from("100.00"));
        assert_eq!(bars[1].close, Price::from("101.00"));
    }

    #[rstest]
    #[case(BarIntervalType::LeftOpen)]
    #[case(BarIntervalType::RightOpen)]
    fn test_time_bar_skip_first_non_full_bar_drops_partial_bar(
        equity_aapl: Equity,
        #[case] interval_type: BarIntervalType,
    ) {
        // When the clock starts past a boundary (mid-interval), first_close_ns
        // is the upcoming boundary. The bar closing at first_close_ns is partial,
        // so skip_first_non_full_bar drops it; subsequent full bars emit.
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(1_500_000_000));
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
            UnixNanos::from(1_500_000_000),
        );
        let forming = rc.borrow().bar_forming();
        rc.borrow_mut().build_bar(&TimeEvent::new(
            event_name,
            UUID4::new(),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(2_000_000_000),
        ));
        rc.borrow_mut().update(
            Price::from("101.00"),
            Quantity::from(1),
            UnixNanos::from(2_500_000_000),
        );
        rc.borrow_mut().build_bar(&TimeEvent::new(
            event_name,
            UUID4::new(),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        ));

        let bars = handler.lock();
        let price = Price::from("100.00");
        assert_eq!(
            forming,
            Some(Bar::new(
                bar_type,
                price,
                price,
                price,
                price,
                Quantity::from(1),
                1_000_000_000.into(),
                2_000_000_000.into()
            ))
        );
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].close, Price::from("101.00"));
    }

    #[rstest]
    fn test_time_bar_skip_first_non_full_bar_then_empty_interval_builds_flat_bar(
        equity_aapl: Equity,
    ) {
        // The skipped partial bar's close seeds the flat bar for the following empty interval
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(1_500_000_000));
        let event_name = Ustr::from(&format!("TIME_BAR_{bar_type}"));

        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            clock,
            record,
            true, // build_with_no_updates
            true, // timestamp_on_close
            BarIntervalType::LeftOpen,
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
            UnixNanos::from(1_500_000_000),
        );
        rc.borrow_mut().build_bar(&TimeEvent::new(
            event_name,
            UUID4::new(),
            UnixNanos::from(2_000_000_000),
            UnixNanos::from(2_000_000_000),
        ));
        rc.borrow_mut().build_bar(&TimeEvent::new(
            event_name,
            UUID4::new(),
            UnixNanos::from(3_000_000_000),
            UnixNanos::from(3_000_000_000),
        ));

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].open, Price::from("100.00"));
        assert_eq!(bars[0].high, Price::from("100.00"));
        assert_eq!(bars[0].low, Price::from("100.00"));
        assert_eq!(bars[0].close, Price::from("100.00"));
        assert_eq!(bars[0].volume, Quantity::from(0));
        assert_eq!(bars[0].ts_event, UnixNanos::from(3_000_000_000));
        assert_eq!(bars[0].ts_init, UnixNanos::from(3_000_000_000));
    }

    #[rstest]
    fn test_time_bar_skip_first_non_full_bar_skips_every_call_before_first_close(
        equity_aapl: Equity,
    ) {
        // The flag must remain set across every build_and_send call whose
        // ts_init <= first_close_ns, and only flip once a bar actually emits.
        // Catches a mutation that flips skip_first_non_full_bar early.
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(10, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(5_000_000_000));
        let event_name = Ustr::from(&format!("TIME_BAR_{bar_type}"));

        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            clock,
            record,
            false,
            false,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            0,
            true, // skip_first_non_full_bar
        );

        let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
        let rc = Rc::new(RefCell::new(boxed));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

        // first_close_ns is 10_000_000_000 (first 10s boundary after start).
        // Drive three build_bar calls at ts <= first_close_ns, each preceded by a
        // distinct update. Every one of them must be skipped.
        for (price, update_ts, event_ts) in [
            ("100.00", 5_500_000_000_u64, 7_000_000_000_u64),
            ("101.00", 7_500_000_000_u64, 8_000_000_000_u64),
            ("102.00", 9_000_000_000_u64, 10_000_000_000_u64),
        ] {
            rc.borrow_mut().update(
                Price::from(price),
                Quantity::from(1),
                UnixNanos::from(update_ts),
            );
            rc.borrow_mut().build_bar(&TimeEvent::new(
                event_name,
                UUID4::new(),
                UnixNanos::from(event_ts),
                UnixNanos::from(event_ts),
            ));
        }

        // Final update + build past first_close_ns emits for the first time.
        rc.borrow_mut().update(
            Price::from("103.00"),
            Quantity::from(1),
            UnixNanos::from(10_500_000_000),
        );
        rc.borrow_mut().build_bar(&TimeEvent::new(
            event_name,
            UUID4::new(),
            UnixNanos::from(11_000_000_000),
            UnixNanos::from(11_000_000_000),
        ));

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].close, Price::from("103.00"));
    }

    #[rstest]
    fn test_time_bar_build_delay_shifts_first_close(
        equity_aapl: Equity,
        #[values(false, true)] skip_first_non_full_bar: bool,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(2_000_000_000));

        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            false,
            false,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            100,
            skip_first_non_full_bar,
        );

        let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
        let rc = Rc::new(RefCell::new(boxed));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

        let first = Price::from("99.00");
        let middle = Price::from("100.00");
        let next = Price::from("101.00");
        let size = Quantity::from(1);
        rc.borrow_mut().update(first, size, 2_000_000_000.into());
        rc.borrow_mut().update(middle, size, 2_500_000_000.into());
        advance_and_fire(&clock, 3_000_100_000.into());
        rc.borrow_mut().update(next, size, 3_500_000_000.into());
        advance_and_fire(&clock, 4_000_100_000.into());

        let mut expected = Vec::new();
        if !skip_first_non_full_bar {
            expected.push(Bar::new(
                bar_type,
                first,
                middle,
                first,
                middle,
                Quantity::from(2),
                2_000_100_000.into(),
                3_000_100_000.into(),
            ));
        }

        expected.push(Bar::new(
            bar_type,
            next,
            next,
            next,
            next,
            size,
            3_000_100_000.into(),
            4_000_100_000.into(),
        ));
        assert_eq!(*handler.lock(), expected);
    }

    #[rstest]
    #[case(
        BarAggregation::Month,
        1_735_689_600_000_000_000_u64,
        1_733_011_200_000_000_000_u64
    )]
    #[case(
        BarAggregation::Year,
        1_735_689_600_000_000_000_u64,
        1_704_067_200_000_000_000_u64
    )]
    fn test_time_bar_fire_immediately_month_year_stored_open_points_to_previous_period(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
        #[case] start_ns: u64,
        #[case] expected_stored_open_ns: u64,
    ) {
        // When the clock is exactly on a month/year boundary, fire_immediately=true.
        // stored_open_ns must resolve to one step before start_time (close_time - step)
        // so the first bar's open timestamp marks the true start of the in-progress interval.
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, aggregation, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(start_ns));

        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            false,
            false,
            BarIntervalType::RightOpen, // ts_event = stored_open_ns
            None,
            TimeZone::UTC,
            0,
            false, // skip_first_non_full_bar
        );

        let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
        let rc = Rc::new(RefCell::new(boxed));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

        rc.borrow_mut().update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(start_ns - 1),
        );
        advance_and_fire(&clock, start_ns.into());

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].ts_event, UnixNanos::from(expected_stored_open_ns));
        assert_eq!(bars[0].ts_init, UnixNanos::from(start_ns));
    }

    #[rstest]
    fn test_time_bar_historical_prevents_bars_for_timer_before_last_data(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Second, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut agg = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true,
            true,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            0,
            false,
        );
        agg.historical_mode = true;
        agg.set_clock_internal(clock);
        let boxed: Box<dyn BarAggregator> = Box::new(agg);
        let rc = Rc::new(RefCell::new(boxed));
        rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));

        let ts1 = UnixNanos::from(2_000_000_000);
        rc.borrow_mut()
            .update(Price::from("100.00"), Quantity::from(1), ts1);

        let ts2 = UnixNanos::from(3_000_000_000);
        rc.borrow_mut()
            .update(Price::from("101.00"), Quantity::from(1), ts2);

        let bars = handler.lock();
        assert!(
            !bars.is_empty(),
            "advancing time from ts1 to ts2 should produce at least one bar"
        );
        assert_eq!(bars[0].close, Price::from("100.00"));
    }

    #[rstest]
    #[case(BarAggregation::Tick)]
    #[case(BarAggregation::TickImbalance)]
    #[case(BarAggregation::TickRuns)]
    #[case(BarAggregation::Volume)]
    #[case(BarAggregation::VolumeImbalance)]
    #[case(BarAggregation::VolumeRuns)]
    #[case(BarAggregation::Value)]
    #[case(BarAggregation::ValueImbalance)]
    #[case(BarAggregation::ValueRuns)]
    #[case(BarAggregation::Renko)]
    fn test_aggregators_standardize_composite_bar_type(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
    ) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new_composite(
            instrument.id(),
            BarSpecification::new(10, aggregation, PriceType::Last),
            AggregationSource::Internal,
            1,
            BarAggregation::Minute,
            AggregationSource::External,
        );
        let handler = |_: Bar| {};

        let aggregator: Box<dyn BarAggregator> = match aggregation {
            BarAggregation::Tick => Box::new(TickBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                handler,
            )),
            BarAggregation::TickImbalance => Box::new(TickImbalanceBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                handler,
            )),
            BarAggregation::TickRuns => Box::new(TickRunsBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                handler,
            )),
            BarAggregation::Volume => Box::new(VolumeBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                handler,
            )),
            BarAggregation::VolumeImbalance => Box::new(VolumeImbalanceBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                handler,
            )),
            BarAggregation::VolumeRuns => Box::new(VolumeRunsBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                handler,
            )),
            BarAggregation::Value => Box::new(ValueBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                handler,
            )),
            BarAggregation::ValueImbalance => Box::new(ValueImbalanceBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                handler,
            )),
            BarAggregation::ValueRuns => Box::new(ValueRunsBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                handler,
            )),
            BarAggregation::Renko => Box::new(RenkoBarAggregator::new(
                bar_type,
                instrument.price_precision(),
                instrument.size_precision(),
                Price::from("0.01"),
                handler,
            )),
            _ => unreachable!(),
        };

        assert!(aggregator.bar_type().is_standard());
        assert_eq!(aggregator.bar_type(), bar_type.standard());
    }

    #[rstest]
    fn test_composite_tick_bar_aggregator_emits_standard_bar_type(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new_composite(
            instrument.id(),
            BarSpecification::new(1, BarAggregation::Tick, PriceType::Last),
            AggregationSource::Internal,
            1,
            BarAggregation::Minute,
            AggregationSource::External,
        );
        let (handler, record) = recording_handler();

        let mut aggregator = TickBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            record,
        );

        let input_bar = Bar::new(
            bar_type.composite(),
            Price::from("100.00"),
            Price::from("101.00"),
            Price::from("99.00"),
            Price::from("100.50"),
            Quantity::from(10),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
        );
        aggregator.handle_bar(input_bar);

        let handler_guard = handler.lock();
        assert_eq!(handler_guard.len(), 1);
        assert_eq!(handler_guard[0].bar_type, bar_type.standard());
    }

    #[rstest]
    fn test_composite_time_bar_aggregator_uses_standard_timer_name(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_type = BarType::new_composite(
            instrument.id(),
            BarSpecification::new(5, BarAggregation::Minute, PriceType::Last),
            AggregationSource::Internal,
            1,
            BarAggregation::Minute,
            AggregationSource::External,
        );
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            |_: Bar| {},
            false,
            true,
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            0,
            false,
        );

        let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
        let rc = Rc::new(RefCell::new(boxed));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));

        let expected = format!("TIME_BAR_{}", bar_type.standard());
        assert!(
            clock.borrow().timer_names().contains(&expected.as_str()),
            "timer names {:?} should contain {expected}",
            clock.borrow().timer_names(),
        );
    }

    const JAN_15_2024: u64 = 1_705_276_800_000_000_000;
    const JAN_20_2024: u64 = 1_705_708_800_000_000_000;
    const FEB_01_2024: u64 = 1_706_745_600_000_000_000;
    const FEB_10_2024: u64 = 1_707_523_200_000_000_000;
    const MAR_01_2024: u64 = 1_709_251_200_000_000_000;
    const MAR_10_2024: u64 = 1_710_028_800_000_000_000;
    const APR_01_2024: u64 = 1_711_929_600_000_000_000;

    #[rstest]
    fn test_time_bar_month_timer_continues_without_updates(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(JAN_15_2024));
        let (rc, handler) = start_time_bar_aggregator(
            &instrument,
            bar_spec,
            &clock,
            false, // build_with_no_updates
            BarIntervalType::LeftOpen,
        );
        let timer_name = format!("TIME_BAR_{}", rc.borrow().bar_type());

        rc.borrow_mut().update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(JAN_20_2024),
        );
        advance_and_fire(&clock, UnixNanos::from(FEB_01_2024));
        assert_eq!(handler.lock().len(), 1);

        // February has no updates, so no bar is built at March 1
        advance_and_fire(&clock, UnixNanos::from(MAR_01_2024));
        assert_eq!(handler.lock().len(), 1);
        let next_close = clock.borrow().next_time_ns(&timer_name);

        rc.borrow_mut().update(
            Price::from("101.00"),
            Quantity::from(1),
            UnixNanos::from(MAR_10_2024),
        );
        advance_and_fire(&clock, UnixNanos::from(APR_01_2024));

        let bars = handler.lock();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[1].close, Price::from("101.00"));
        assert_eq!(bars[1].ts_event, UnixNanos::from(MAR_01_2024));
        assert_eq!(bars[1].ts_init, UnixNanos::from(APR_01_2024));
        assert_eq!(next_close, Some(UnixNanos::from(APR_01_2024)));
    }

    #[rstest]
    fn test_time_bar_month_timer_continues_without_initial_data(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(UnixNanos::from(JAN_15_2024));
        let (rc, handler) = start_time_bar_aggregator(
            &instrument,
            bar_spec,
            &clock,
            true, // build_with_no_updates
            BarIntervalType::LeftOpen,
        );
        let timer_name = format!("TIME_BAR_{}", rc.borrow().bar_type());

        // No data before the first close, so the builder is not initialized
        advance_and_fire(&clock, UnixNanos::from(FEB_01_2024));
        assert_eq!(handler.lock().len(), 0);
        let next_close = clock.borrow().next_time_ns(&timer_name);

        rc.borrow_mut().update(
            Price::from("100.00"),
            Quantity::from(1),
            UnixNanos::from(FEB_10_2024),
        );
        advance_and_fire(&clock, UnixNanos::from(MAR_01_2024));

        let bars = handler.lock();
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].close, Price::from("100.00"));
        assert_eq!(bars[0].ts_event, UnixNanos::from(FEB_01_2024));
        assert_eq!(bars[0].ts_init, UnixNanos::from(MAR_01_2024));
        assert_eq!(next_close, Some(UnixNanos::from(MAR_01_2024)));
    }

    #[rstest]
    fn test_time_bar_historical_month_keeps_calendar_alignment_across_gap(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Month, PriceType::Last);
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let clock = Rc::new(RefCell::new(VirtualClock::new()));

        let mut agg = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true, // build_with_no_updates
            true, // timestamp_on_close
            BarIntervalType::LeftOpen,
            None,
            TimeZone::UTC,
            0,
            false,
        );
        agg.historical_mode = true;
        agg.set_clock_internal(clock);
        let boxed: Box<dyn BarAggregator> = Box::new(agg);
        let rc = Rc::new(RefCell::new(boxed));
        rc.borrow_mut().set_aggregator_weak(Rc::downgrade(&rc));

        for (price, ts) in [
            ("100.00", "2024-01-15T00:00:00Z"),
            ("101.00", "2024-02-01T00:00:00Z"),
            ("102.00", "2024-02-01T00:00:00Z"),
            ("103.00", "2024-04-01T00:00:00Z"),
            ("104.00", "2024-05-10T00:00:00Z"),
        ] {
            let ts = UnixNanos::from(ts.parse::<jiff::Timestamp>().unwrap());
            rc.borrow_mut()
                .update(Price::from(price), Quantity::from(1), ts);
        }

        let expected: Vec<_> = [
            ("100.00", "102.00", 3, "2024-02-01T00:00:00Z"),
            ("102.00", "102.00", 0, "2024-03-01T00:00:00Z"),
            ("103.00", "103.00", 1, "2024-04-01T00:00:00Z"),
            ("103.00", "103.00", 0, "2024-05-01T00:00:00Z"),
        ]
        .into_iter()
        .map(|(open, close, volume, ts)| {
            let ts = UnixNanos::from(ts.parse::<jiff::Timestamp>().unwrap());

            Bar::new(
                bar_type,
                Price::from(open),
                Price::from(close),
                Price::from(open),
                Price::from(close),
                Quantity::from(volume),
                ts,
                ts,
            )
        })
        .collect();

        assert_eq!(*handler.lock(), expected);
    }

    #[rstest]
    fn test_time_bar_right_open_ts_event_after_interval_without_updates(equity_aapl: Equity) {
        let instrument = InstrumentAny::Equity(equity_aapl);
        let bar_spec = BarSpecification::new(1, BarAggregation::Minute, PriceType::Last);
        // A start time of 0 means "now" to the clock, so offset from a real date
        let secs = |s: u64| UnixNanos::from(JAN_15_2024 + s * 1_000_000_000);
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(secs(30));
        let (rc, handler) = start_time_bar_aggregator(
            &instrument,
            bar_spec,
            &clock,
            false,                      // build_with_no_updates
            BarIntervalType::RightOpen, // ts_event = interval open
        );

        rc.borrow_mut()
            .update(Price::from("100.00"), Quantity::from(1), secs(40));
        advance_and_fire(&clock, secs(60));

        // No updates in [60s, 120s)
        advance_and_fire(&clock, secs(120));

        rc.borrow_mut()
            .update(Price::from("101.00"), Quantity::from(1), secs(130));
        advance_and_fire(&clock, secs(180));

        let bars = handler.lock();
        assert_eq!(bars.len(), 2);
        assert_eq!(bars[0].ts_event, secs(0));
        assert_eq!(bars[0].ts_init, secs(60));
        assert_eq!(bars[1].close, Price::from("101.00"));
        assert_eq!(bars[1].ts_event, secs(120));
        assert_eq!(bars[1].ts_init, secs(180));
    }

    #[rstest]
    #[case::utc_day(
        BarAggregation::Day, "UTC", "2024-01-15T12:00:00Z",
        ["2024-01-15T00:00:00Z", "2024-01-16T00:00:00Z", "2024-01-17T00:00:00Z", "2024-01-18T00:00:00Z"],
        "2024-01-19T00:00:00Z",
    )]
    #[case::utc_month(
        BarAggregation::Month, "UTC", "2024-01-15T12:00:00Z",
        ["2024-01-01T00:00:00Z", "2024-02-01T00:00:00Z", "2024-03-01T00:00:00Z", "2024-04-01T00:00:00Z"],
        "2024-05-01T00:00:00Z",
    )]
    #[case::utc_year(
        BarAggregation::Year, "UTC", "2024-01-15T12:00:00Z",
        ["2024-01-01T00:00:00Z", "2025-01-01T00:00:00Z", "2026-01-01T00:00:00Z", "2027-01-01T00:00:00Z"],
        "2028-01-01T00:00:00Z",
    )]
    #[case::new_york_day_across_fall_back(
        BarAggregation::Day, "America/New_York", "2026-10-30T16:00:00Z",
        ["2026-10-30T04:00:00Z", "2026-10-31T04:00:00Z", "2026-11-01T04:00:00Z", "2026-11-02T05:00:00Z"],
        "2026-11-03T05:00:00Z",
    )]
    #[case::new_york_month_across_fall_back(
        BarAggregation::Month, "America/New_York", "2026-10-15T16:00:00Z",
        ["2026-10-01T04:00:00Z", "2026-11-01T04:00:00Z", "2026-12-01T05:00:00Z", "2027-01-01T05:00:00Z"],
        "2027-02-01T05:00:00Z",
    )]
    fn test_time_bar_calendar_periods_all_close_in_one_advance(
        equity_aapl: Equity,
        #[case] aggregation: BarAggregation,
        #[case] zone: &str,
        #[case] now: &str,
        #[case] boundaries: [&str; 4],
        #[case] expected_next_close: &str,
    ) {
        let utc_nanos = |time: &str| UnixNanos::from(time.parse::<jiff::Timestamp>().unwrap());
        let bar_type = BarType::new(
            equity_aapl.id(),
            BarSpecification::new(1, aggregation, PriceType::Last),
            AggregationSource::Internal,
        );
        let clock = Rc::new(RefCell::new(VirtualClock::new()));
        clock.borrow_mut().set_time(utc_nanos(now));
        let (bars, record) = recording_handler();
        let aggregator = TimeBarAggregator::new(
            bar_type,
            equity_aapl.price_precision(),
            equity_aapl.size_precision(),
            Rc::clone(&clock) as Rc<RefCell<dyn Clock>>,
            record,
            true,
            false,
            BarIntervalType::LeftOpen,
            None,
            nautilus_core::datetime::get_timezone(zone).unwrap(),
            0,
            false,
        );
        let rc: Rc<RefCell<Box<dyn BarAggregator>>> = Rc::new(RefCell::new(Box::new(aggregator)));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        let timer_name = format!("{TIME_BAR_TIMER_PREFIX}{bar_type}");

        for (i, price) in ["100.00", "103.00", "99.00", "101.00"]
            .into_iter()
            .enumerate()
        {
            rc.borrow_mut().update(
                Price::from(price),
                Quantity::from(2),
                utc_nanos(now) + DurationNanos::from_secs(i as u64),
            );
        }
        advance_and_fire(&clock, utc_nanos(boundaries[3]));

        let close = Price::from("101.00");
        let expected = [
            Bar::new(
                bar_type,
                Price::from("100.00"),
                Price::from("103.00"),
                Price::from("99.00"),
                close,
                Quantity::from(8),
                utc_nanos(boundaries[0]),
                utc_nanos(boundaries[1]),
            ),
            Bar::new(
                bar_type,
                close,
                close,
                close,
                close,
                Quantity::zero(equity_aapl.size_precision()),
                utc_nanos(boundaries[1]),
                utc_nanos(boundaries[2]),
            ),
            Bar::new(
                bar_type,
                close,
                close,
                close,
                close,
                Quantity::zero(equity_aapl.size_precision()),
                utc_nanos(boundaries[2]),
                utc_nanos(boundaries[3]),
            ),
        ];
        assert_eq!(*bars.lock(), expected);
        assert_eq!(
            clock.borrow().next_time_ns(&timer_name),
            Some(utc_nanos(expected_next_close))
        );
    }

    // Starts the timer with timestamp_on_close=false so ts_event is the bar open
    #[expect(clippy::type_complexity)]
    fn start_time_bar_aggregator(
        instrument: &InstrumentAny,
        bar_spec: BarSpecification,
        clock: &Rc<RefCell<VirtualClock>>,
        build_with_no_updates: bool,
        interval_type: BarIntervalType,
    ) -> (Rc<RefCell<Box<dyn BarAggregator>>>, Arc<Mutex<Vec<Bar>>>) {
        let bar_type = BarType::new(instrument.id(), bar_spec, AggregationSource::Internal);
        let (handler, record) = recording_handler();
        let aggregator = TimeBarAggregator::new(
            bar_type,
            instrument.price_precision(),
            instrument.size_precision(),
            Rc::clone(clock) as Rc<RefCell<dyn Clock>>,
            record,
            build_with_no_updates,
            false, // timestamp_on_close
            interval_type,
            None,
            TimeZone::UTC,
            0,
            false, // skip_first_non_full_bar
        );
        let boxed: Box<dyn BarAggregator> = Box::new(aggregator);
        let rc = Rc::new(RefCell::new(boxed));
        rc.borrow_mut().start_timer(Some(Rc::clone(&rc)));
        (rc, handler)
    }

    fn advance_and_fire(clock: &Rc<RefCell<VirtualClock>>, to: UnixNanos) {
        let events = clock.borrow_mut().advance_time(to, true);
        let handlers = clock.borrow().match_handlers(events);
        for handler in handlers {
            handler.run();
        }
    }

    pub(super) fn recording_handler<T: 'static>() -> (Arc<Mutex<Vec<T>>>, impl FnMut(T)) {
        let events = Arc::new(Mutex::new(Vec::new()));
        let recorded_events = Arc::clone(&events);
        (events, move |event| recorded_events.lock().push(event))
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

    use super::{tests::recording_handler, *};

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
