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

#[cfg(feature = "indicators")]
use std::cell::RefCell;
use std::{any::Any, fmt::Debug, rc::Rc};

use ahash::AHashMap;
#[cfg(feature = "indicators")]
use nautilus_indicators::indicator::Indicator;
use nautilus_model::{
    data::{Bar, BarSpecification, BarType, QuoteTick, TradeTick},
    identifiers::InstrumentId,
};

/// Shared indicator handle used by actor and strategy registration.
pub type SharedActorIndicator = Rc<dyn ActorIndicator>;

/// Indicator callback interface used by the actor core.
pub trait ActorIndicator: Any {
    /// Returns a stable key used to de-duplicate indicator registrations.
    fn key(&self) -> usize;

    /// Returns this indicator as [`Any`] for adapter-specific downcasting.
    fn as_any(&self) -> &dyn Any;

    /// Checks if the indicator is initialized.
    ///
    /// # Errors
    ///
    /// Returns an error if the indicator cannot report readiness.
    fn initialized(&self) -> anyhow::Result<bool>;

    /// Handles a quote tick.
    ///
    /// # Errors
    ///
    /// Returns an error if the indicator cannot handle the quote tick.
    fn handle_quote(&self, quote: &QuoteTick) -> anyhow::Result<()>;

    /// Handles a trade tick.
    ///
    /// # Errors
    ///
    /// Returns an error if the indicator cannot handle the trade tick.
    fn handle_trade(&self, trade: &TradeTick) -> anyhow::Result<()>;

    /// Handles a bar.
    ///
    /// # Errors
    ///
    /// Returns an error if the indicator cannot handle the bar.
    fn handle_bar(&self, bar: &Bar) -> anyhow::Result<()>;
}

#[cfg(feature = "indicators")]
impl<T> ActorIndicator for RefCell<T>
where
    T: Indicator + 'static,
{
    fn key(&self) -> usize {
        std::ptr::from_ref(self).cast::<()>() as usize
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn initialized(&self) -> anyhow::Result<bool> {
        Ok(self.borrow().initialized())
    }

    fn handle_quote(&self, quote: &QuoteTick) -> anyhow::Result<()> {
        self.borrow_mut().handle_quote(quote)
    }

    fn handle_trade(&self, trade: &TradeTick) -> anyhow::Result<()> {
        self.borrow_mut().handle_trade(trade);
        Ok(())
    }

    fn handle_bar(&self, bar: &Bar) -> anyhow::Result<()> {
        self.borrow_mut().handle_bar(bar);
        Ok(())
    }
}

/// Registry for actor and strategy indicator callbacks.
#[derive(Clone, Default)]
#[allow(
    clippy::struct_field_names,
    reason = "indicator-prefixed fields denote distinct indicator collections"
)]
pub struct Indicators {
    indicators: Vec<SharedActorIndicator>,
    indicators_for_quotes: AHashMap<InstrumentId, Vec<SharedActorIndicator>>,
    indicators_for_trades: AHashMap<InstrumentId, Vec<SharedActorIndicator>>,
    indicators_for_bars: AHashMap<(InstrumentId, BarSpecification), Vec<SharedActorIndicator>>,
}

impl Debug for Indicators {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(Indicators))
            .field("indicators", &self.indicators.len())
            .field("indicators_for_quotes", &self.indicators_for_quotes.len())
            .field("indicators_for_trades", &self.indicators_for_trades.len())
            .field("indicators_for_bars", &self.indicators_for_bars.len())
            .finish()
    }
}

impl Indicators {
    /// Returns the registered indicators.
    #[must_use]
    pub fn registered_indicators(&self) -> Vec<SharedActorIndicator> {
        self.indicators.clone()
    }

    #[cfg(feature = "python")]
    pub(crate) fn for_quotes(&self, instrument_id: &InstrumentId) -> Vec<SharedActorIndicator> {
        self.indicators_for_quotes
            .get(instrument_id)
            .cloned()
            .unwrap_or_default()
    }

    #[cfg(feature = "python")]
    pub(crate) fn for_trades(&self, instrument_id: &InstrumentId) -> Vec<SharedActorIndicator> {
        self.indicators_for_trades
            .get(instrument_id)
            .cloned()
            .unwrap_or_default()
    }

    #[cfg(feature = "python")]
    pub(crate) fn for_bars(&self, bar: &Bar) -> Vec<SharedActorIndicator> {
        self.indicators_for_bars
            .get(&bar.bar_type.id_spec_key())
            .cloned()
            .unwrap_or_default()
    }

    /// Returns whether all registered indicators are initialized.
    ///
    /// # Errors
    ///
    /// Returns an error if a registered indicator cannot report readiness.
    pub fn initialized(&self) -> anyhow::Result<bool> {
        all_initialized(&self.indicators)
    }

    /// Registers an indicator to receive quote ticks for an instrument.
    pub fn register_indicator_for_quotes(
        &mut self,
        instrument_id: InstrumentId,
        indicator: SharedActorIndicator,
    ) {
        self.register_indicator(indicator.clone());
        self.register_by_key(instrument_id, indicator, IndicatorKind::Quote);
    }

    /// Registers an indicator to receive trade ticks for an instrument.
    pub fn register_indicator_for_trades(
        &mut self,
        instrument_id: InstrumentId,
        indicator: SharedActorIndicator,
    ) {
        self.register_indicator(indicator.clone());
        self.register_by_key(instrument_id, indicator, IndicatorKind::Trade);
    }

    /// Registers an indicator to receive bars for a bar type.
    pub fn register_indicator_for_bars(
        &mut self,
        bar_type: BarType,
        indicator: SharedActorIndicator,
    ) {
        self.register_indicator(indicator.clone());
        self.register_bar(bar_type.id_spec_key(), indicator);
    }

    /// Handles a quote tick with registered indicators.
    ///
    /// # Errors
    ///
    /// Returns an error if a registered indicator cannot handle the quote tick.
    pub fn handle_quote(&self, quote: &QuoteTick) -> anyhow::Result<()> {
        if let Some(indicators) = self.indicators_for_quotes.get(&quote.instrument_id) {
            for indicator in indicators {
                indicator.handle_quote(quote)?;
            }
        }

        Ok(())
    }

    /// Handles quote ticks with registered indicators.
    ///
    /// # Errors
    ///
    /// Returns an error if a registered indicator cannot handle a quote tick.
    pub fn handle_quotes(&self, quotes: &[QuoteTick]) -> anyhow::Result<()> {
        for quote in quotes {
            self.handle_quote(quote)?;
        }

        Ok(())
    }

    /// Handles a trade tick with registered indicators.
    ///
    /// # Errors
    ///
    /// Returns an error if a registered indicator cannot handle the trade tick.
    pub fn handle_trade(&self, trade: &TradeTick) -> anyhow::Result<()> {
        if let Some(indicators) = self.indicators_for_trades.get(&trade.instrument_id) {
            for indicator in indicators {
                indicator.handle_trade(trade)?;
            }
        }

        Ok(())
    }

    /// Handles trade ticks with registered indicators.
    ///
    /// # Errors
    ///
    /// Returns an error if a registered indicator cannot handle a trade tick.
    pub fn handle_trades(&self, trades: &[TradeTick]) -> anyhow::Result<()> {
        for trade in trades {
            self.handle_trade(trade)?;
        }

        Ok(())
    }

    /// Handles a bar with registered indicators.
    ///
    /// # Errors
    ///
    /// Returns an error if a registered indicator cannot handle the bar.
    pub fn handle_bar(&self, bar: &Bar) -> anyhow::Result<()> {
        if let Some(indicators) = self.indicators_for_bars.get(&bar.bar_type.id_spec_key()) {
            for indicator in indicators {
                indicator.handle_bar(bar)?;
            }
        }

        Ok(())
    }

    /// Handles bars with registered indicators.
    ///
    /// # Errors
    ///
    /// Returns an error if a registered indicator cannot handle a bar.
    pub fn handle_bars(&self, bars: &[Bar]) -> anyhow::Result<()> {
        for bar in bars {
            self.handle_bar(bar)?;
        }

        Ok(())
    }

    fn register_indicator(&mut self, indicator: SharedActorIndicator) {
        if !contains_indicator(&self.indicators, &indicator) {
            self.indicators.push(indicator);
        }
    }

    fn register_by_key(
        &mut self,
        instrument_id: InstrumentId,
        indicator: SharedActorIndicator,
        kind: IndicatorKind,
    ) {
        let indicators = match kind {
            IndicatorKind::Quote => self.indicators_for_quotes.entry(instrument_id).or_default(),
            IndicatorKind::Trade => self.indicators_for_trades.entry(instrument_id).or_default(),
        };

        if !contains_indicator(indicators, &indicator) {
            indicators.push(indicator);
        }
    }

    fn register_bar(
        &mut self,
        bar_key: (InstrumentId, BarSpecification),
        indicator: SharedActorIndicator,
    ) {
        let indicators = self.indicators_for_bars.entry(bar_key).or_default();

        if !contains_indicator(indicators, &indicator) {
            indicators.push(indicator);
        }
    }
}

#[derive(Clone, Copy)]
enum IndicatorKind {
    Quote,
    Trade,
}

fn contains_indicator(
    indicators: &[SharedActorIndicator],
    indicator: &SharedActorIndicator,
) -> bool {
    let indicator_key = indicator.key();
    indicators
        .iter()
        .any(|registered| registered.key() == indicator_key)
}

/// Returns whether `indicators` is not empty and every indicator in it is initialized.
///
/// # Errors
///
/// Returns an error if an indicator cannot report readiness.
#[doc(hidden)]
pub fn all_initialized(indicators: &[SharedActorIndicator]) -> anyhow::Result<bool> {
    if indicators.is_empty() {
        return Ok(false);
    }

    for indicator in indicators {
        if !indicator.initialized()? {
            return Ok(false);
        }
    }

    Ok(true)
}

#[cfg(test)]
mod tests {
    #[cfg(feature = "indicators")]
    use std::cell::RefCell;
    use std::{
        any::Any,
        cell::Cell,
        rc::Rc,
        str::FromStr,
        sync::atomic::{AtomicUsize, Ordering},
    };

    #[cfg(feature = "indicators")]
    use nautilus_indicators::indicator::Indicator;
    use nautilus_model::data::{Bar, BarType, QuoteTick, TradeTick};
    use rstest::rstest;

    use super::{ActorIndicator, Indicators, SharedActorIndicator};

    static NEXT_KEY: AtomicUsize = AtomicUsize::new(1);

    #[derive(Debug)]
    struct TrackingIndicator {
        key: usize,
        initialized: Cell<bool>,
        quotes: Cell<usize>,
        trades: Cell<usize>,
        bars: Cell<usize>,
    }

    impl TrackingIndicator {
        fn new() -> Self {
            Self {
                key: NEXT_KEY.fetch_add(1, Ordering::Relaxed),
                initialized: Cell::new(false),
                quotes: Cell::new(0),
                trades: Cell::new(0),
                bars: Cell::new(0),
            }
        }

        fn set_initialized(&self, initialized: bool) {
            self.initialized.set(initialized);
        }
    }

    impl ActorIndicator for TrackingIndicator {
        fn key(&self) -> usize {
            self.key
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn initialized(&self) -> anyhow::Result<bool> {
            Ok(self.initialized.get())
        }

        fn handle_quote(&self, _quote: &QuoteTick) -> anyhow::Result<()> {
            self.quotes.set(self.quotes.get() + 1);
            Ok(())
        }

        fn handle_trade(&self, _trade: &TradeTick) -> anyhow::Result<()> {
            self.trades.set(self.trades.get() + 1);
            Ok(())
        }

        fn handle_bar(&self, _bar: &Bar) -> anyhow::Result<()> {
            self.bars.set(self.bars.get() + 1);
            Ok(())
        }
    }

    #[derive(Debug)]
    struct ErrorIndicator {
        key: usize,
    }

    impl ErrorIndicator {
        fn new() -> Self {
            Self {
                key: NEXT_KEY.fetch_add(1, Ordering::Relaxed),
            }
        }
    }

    impl ActorIndicator for ErrorIndicator {
        fn key(&self) -> usize {
            self.key
        }

        fn as_any(&self) -> &dyn Any {
            self
        }

        fn initialized(&self) -> anyhow::Result<bool> {
            Ok(true)
        }

        fn handle_quote(&self, _quote: &QuoteTick) -> anyhow::Result<()> {
            anyhow::bail!("indicator failed");
        }

        fn handle_trade(&self, _trade: &TradeTick) -> anyhow::Result<()> {
            anyhow::bail!("trade indicator failed");
        }

        fn handle_bar(&self, _bar: &Bar) -> anyhow::Result<()> {
            anyhow::bail!("bar indicator failed");
        }
    }

    #[cfg(feature = "indicators")]
    #[derive(Debug, Default)]
    struct NativeIndicator {
        initialized: bool,
        quotes: Vec<QuoteTick>,
        trades: Vec<TradeTick>,
        bars: Vec<Bar>,
    }

    #[cfg(feature = "indicators")]
    impl Indicator for NativeIndicator {
        fn name(&self) -> String {
            stringify!(NativeIndicator).to_string()
        }

        fn has_inputs(&self) -> bool {
            !(self.quotes.is_empty() && self.trades.is_empty() && self.bars.is_empty())
        }

        fn initialized(&self) -> bool {
            self.initialized
        }

        fn handle_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
            self.quotes.push(*quote);
            Ok(())
        }

        fn handle_trade(&mut self, trade: &TradeTick) {
            self.trades.push(*trade);
        }

        fn handle_bar(&mut self, bar: &Bar) {
            self.bars.push(*bar);
        }

        fn reset(&mut self) {
            self.initialized = false;
            self.quotes.clear();
            self.trades.clear();
            self.bars.clear();
        }
    }

    #[rstest]
    fn test_register_indicator_routes_quote_trade_and_bar_with_deduplication() {
        let mut indicators = Indicators::default();
        let indicator = Rc::new(TrackingIndicator::new());
        let registered: SharedActorIndicator = indicator.clone();
        let quote = QuoteTick::default();
        let trade = TradeTick::default();
        let bar = Bar::default();
        let external_bar_type = BarType::from_str(&format!(
            "{}-1-MINUTE-LAST-EXTERNAL",
            bar.bar_type.instrument_id()
        ))
        .unwrap();

        indicators.register_indicator_for_quotes(quote.instrument_id, registered.clone());
        indicators.register_indicator_for_quotes(quote.instrument_id, registered.clone());
        indicators.register_indicator_for_trades(trade.instrument_id, registered.clone());
        indicators.register_indicator_for_trades(trade.instrument_id, registered.clone());
        indicators.register_indicator_for_bars(external_bar_type, registered.clone());
        indicators.register_indicator_for_bars(external_bar_type, registered);

        indicators.handle_quote(&quote).unwrap();
        indicators.handle_trade(&trade).unwrap();
        indicators.handle_bar(&bar).unwrap();

        assert_eq!(indicators.registered_indicators().len(), 1);
        assert_eq!(indicator.quotes.get(), 1);
        assert_eq!(indicator.trades.get(), 1);
        assert_eq!(indicator.bars.get(), 1);
    }

    #[rstest]
    fn test_initialized_requires_all_registered_indicators() {
        let mut indicators = Indicators::default();
        let first = Rc::new(TrackingIndicator::new());
        let second = Rc::new(TrackingIndicator::new());
        let quote = QuoteTick::default();

        indicators.register_indicator_for_quotes(quote.instrument_id, first.clone());
        indicators.register_indicator_for_quotes(quote.instrument_id, second.clone());

        first.set_initialized(true);

        assert!(!indicators.initialized().unwrap());

        second.set_initialized(true);

        assert!(indicators.initialized().unwrap());
    }

    #[rstest]
    fn test_handle_quote_propagates_indicator_error() {
        let mut indicators = Indicators::default();
        let indicator = Rc::new(ErrorIndicator::new());
        let quote = QuoteTick::default();

        indicators.register_indicator_for_quotes(quote.instrument_id, indicator);

        let err = indicators.handle_quote(&quote).unwrap_err();

        assert_eq!(err.to_string(), "indicator failed");
    }

    #[rstest]
    fn test_handle_trade_and_bar_propagate_indicator_errors() {
        let trade = TradeTick::default();
        let bar = Bar::default();
        let trade_indicator = Rc::new(ErrorIndicator::new());
        let bar_indicator = Rc::new(ErrorIndicator::new());
        let mut indicators = Indicators::default();

        indicators.register_indicator_for_trades(trade.instrument_id, trade_indicator);
        indicators.register_indicator_for_bars(bar.bar_type, bar_indicator);

        let trade_error = indicators.handle_trade(&trade).unwrap_err();
        let bar_error = indicators.handle_bar(&bar).unwrap_err();

        assert_eq!(trade_error.to_string(), "trade indicator failed");
        assert_eq!(bar_error.to_string(), "bar indicator failed");
    }

    #[rstest]
    fn test_handle_quotes_stops_after_first_indicator_error() {
        let quote = QuoteTick::default();
        let error_indicator = Rc::new(ErrorIndicator::new());
        let tracking_indicator = Rc::new(TrackingIndicator::new());
        let mut indicators = Indicators::default();

        indicators.register_indicator_for_quotes(quote.instrument_id, tracking_indicator.clone());
        indicators.register_indicator_for_quotes(quote.instrument_id, error_indicator);

        let error = indicators.handle_quotes(&[quote, quote]).unwrap_err();

        assert_eq!(error.to_string(), "indicator failed");
        assert_eq!(tracking_indicator.quotes.get(), 1);
    }

    #[cfg(feature = "indicators")]
    #[rstest]
    fn test_native_indicator_bridge_forwards_readiness_and_market_data() {
        let quote = QuoteTick::default();
        let trade = TradeTick::default();
        let bar = Bar::default();
        let indicator = Rc::new(RefCell::new(NativeIndicator::default()));
        let registered: SharedActorIndicator = indicator.clone();
        let mut indicators = Indicators::default();

        indicators.register_indicator_for_quotes(quote.instrument_id, registered.clone());
        indicators.register_indicator_for_trades(trade.instrument_id, registered.clone());
        indicators.register_indicator_for_bars(bar.bar_type, registered);

        assert!(!indicators.initialized().unwrap());

        indicator.borrow_mut().initialized = true;
        indicators.handle_quote(&quote).unwrap();
        indicators.handle_trade(&trade).unwrap();
        indicators.handle_bar(&bar).unwrap();

        let registered = indicators.registered_indicators();
        let indicator = indicator.borrow();
        assert_eq!(registered.len(), 1);
        assert!(registered[0].as_any().is::<RefCell<NativeIndicator>>());
        assert!(indicators.initialized().unwrap());
        assert_eq!(indicator.quotes, vec![quote]);
        assert_eq!(indicator.trades, vec![trade]);
        assert_eq!(indicator.bars, vec![bar]);
    }
}
