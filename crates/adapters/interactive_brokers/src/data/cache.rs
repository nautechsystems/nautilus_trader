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

//! Caches for accumulating Interactive Brokers tick updates.

use ahash::AHashMap;
use ibapi::{
    contracts::{OptionComputation, tick_types::TickType},
    market_data::QuoteSide,
};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{QuoteTick, greeks::OptionGreekValues, option_chain::OptionGreeks},
    enums::{GreeksConvention, OrderSide},
    identifiers::InstrumentId,
    types::{Price, Quantity},
};

use super::{
    convert::IbPriceConverter,
    parse::{computed_greek_values, is_representable_size},
};

fn checked_quantity(size: f64, precision: u8) -> Option<Quantity> {
    let quantity = match Quantity::new_checked(size, precision) {
        Ok(quantity) => quantity,
        Err(e) => {
            log::warn!("Ignoring invalid IB quote size {size}: {e}");
            return None;
        }
    };

    if !is_representable_size(quantity, size, precision) {
        log::warn!("Ignoring unrepresentable IB quote size {size} with precision {precision}");
        return None;
    }

    Some(quantity)
}

fn checked_price(price: anyhow::Result<Price>, ib_price: f64) -> Option<Price> {
    match price {
        Ok(price) => Some(price),
        Err(e) => {
            log::warn!("Ignoring invalid IB quote price {ib_price}: {e}");
            None
        }
    }
}

/// Quote cache that accumulates IB tick updates to build complete quotes.
///
/// Interactive Brokers sends individual tick price and size updates (bid price,
/// ask price, bid size, ask size). This cache accumulates these updates until
/// we have a complete quote with both bid and ask sides.
#[derive(Debug, Default)]
pub struct QuoteCache {
    /// Cached quote state per instrument.
    quotes: AHashMap<InstrumentId, CachedQuote>,
    /// Last `preOpen` price tick attribute per instrument.
    pre_open: AHashMap<InstrumentId, bool>,
}

/// Cached quote state for an instrument.
#[derive(Debug, Clone, Default)]
struct CachedQuote {
    /// Last bid price (tick type 1).
    bid_price: Option<f64>,
    /// Last ask price (tick type 2).
    ask_price: Option<f64>,
    /// Last bid size (tick type 0).
    bid_size: Option<f64>,
    /// Last ask size (tick type 3).
    ask_size: Option<f64>,
    /// Last emitted bid price (for filtering size-only updates).
    last_emitted_bid_price: Option<f64>,
    /// Last emitted ask price (for filtering size-only updates).
    last_emitted_ask_price: Option<f64>,
    /// Last complete quote tick (for fallback).
    last_complete_quote: Option<QuoteTick>,
    cross: QuoteCross,
    pending_bid_price: Option<f64>,
    pending_ask_price: Option<f64>,
}

/// One side of a cached quote.
struct CachedQuoteSide<'a> {
    price: &'a mut Option<f64>,
    size: &'a mut Option<f64>,
    last_emitted_price: &'a mut Option<f64>,
    pending_price: &'a mut Option<f64>,
}

#[derive(Debug, Clone, Copy, Default)]
enum QuoteCross {
    #[default]
    Ready,
    Held(OrderSide),
    Persistent,
}

impl CachedQuote {
    fn side_mut(&mut self, side: OrderSide) -> CachedQuoteSide<'_> {
        match side {
            OrderSide::Sell => CachedQuoteSide {
                price: &mut self.ask_price,
                size: &mut self.ask_size,
                last_emitted_price: &mut self.last_emitted_ask_price,
                pending_price: &mut self.pending_ask_price,
            },
            _ => CachedQuoteSide {
                price: &mut self.bid_price,
                size: &mut self.bid_size,
                last_emitted_price: &mut self.last_emitted_bid_price,
                pending_price: &mut self.pending_bid_price,
            },
        }
    }

    fn clear_side(&mut self, side: OrderSide) {
        self.cross = QuoteCross::Ready;
        let cached_side = self.side_mut(side);
        *cached_side.price = None;
        *cached_side.size = None;
        *cached_side.pending_price = None;
    }
}

impl QuoteCache {
    /// Create a new quote cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Records the `preOpen` attribute of a price tick and returns it when it changed.
    ///
    /// The first tick of an instrument counts as a change only when it is pre-open.
    pub fn update_pre_open(&mut self, instrument_id: InstrumentId, pre_open: bool) -> Option<bool> {
        let previous = self.pre_open.insert(instrument_id, pre_open);
        (previous.unwrap_or(false) != pre_open).then_some(pre_open)
    }

    /// Updates the price of the bid (`OrderSide::Buy`) or ask (`OrderSide::Sell`) side, and its
    /// size when given, and returns a complete quote if available.
    #[allow(clippy::too_many_arguments)]
    pub fn update_price(
        &mut self,
        instrument_id: InstrumentId,
        side: OrderSide,
        price: f64,
        size: Option<f64>,
        prices: IbPriceConverter,
        size_precision: u8,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Option<QuoteTick> {
        // IB reports a side with no quote as a placeholder price with size 0
        if size.is_some_and(|size| QuoteSide::new(price, size).is_none()) {
            if let Some(cached) = self.quotes.get_mut(&instrument_id) {
                cached.clear_side(side);
            }

            return None;
        }

        let cached_side = self.quotes.entry(instrument_id).or_default().side_mut(side);

        // A size-less placeholder is ambiguous until TWS sends the matching size
        if size.is_none() && QuoteSide::new(price, 0.0).is_none() {
            *cached_side.pending_price = Some(price);
            return None;
        }

        *cached_side.pending_price = None;
        *cached_side.price = Some(price);
        if let Some(size) = size
            && checked_quantity(size, size_precision).is_some()
        {
            *cached_side.size = Some(size);
        }
        self.try_build_quote(
            instrument_id,
            prices,
            size_precision,
            ts_event,
            ts_init,
            Some(side),
        )
    }

    /// Updates the size of the bid (`OrderSide::Buy`) or ask (`OrderSide::Sell`) side and returns
    /// a complete quote if available. With `ignore_size_only`, a size update whose side's price
    /// equals the last emitted one emits nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn update_size(
        &mut self,
        instrument_id: InstrumentId,
        side: OrderSide,
        size: f64,
        prices: IbPriceConverter,
        size_precision: u8,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
        ignore_size_only: bool,
    ) -> Option<QuoteTick> {
        if !size.is_finite() || size <= 0.0 {
            if let Some(cached) = self.quotes.get_mut(&instrument_id) {
                let cached_side = cached.side_mut(side);
                if size == 0.0 && cached_side.pending_price.is_some() {
                    cached.clear_side(side);
                } else {
                    *cached_side.size = None;
                }
            }

            return None;
        }

        checked_quantity(size, size_precision)?;

        let cached_side = self.quotes.entry(instrument_id).or_default().side_mut(side);
        let pending_price = cached_side.pending_price.take();
        if let Some(price) = pending_price {
            *cached_side.price = Some(price);
        }
        *cached_side.size = Some(size);

        // A size update at the last emitted price changes only the size
        if ignore_size_only
            && pending_price.is_none()
            && let Some(last_emitted) = *cached_side.last_emitted_price
            && let Some(current) = *cached_side.price
            && (last_emitted - current).abs() < f64::EPSILON
        {
            return None;
        }

        self.try_build_quote(
            instrument_id,
            prices,
            size_precision,
            ts_event,
            ts_init,
            pending_price.map(|_| side),
        )
    }

    /// Try to build a complete quote from cached data.
    fn try_build_quote(
        &mut self,
        instrument_id: InstrumentId,
        prices: IbPriceConverter,
        size_precision: u8,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
        price_side: Option<OrderSide>,
    ) -> Option<QuoteTick> {
        let cached = self.quotes.get_mut(&instrument_id)?;
        if cached.pending_bid_price.is_some() || cached.pending_ask_price.is_some() {
            return None;
        }

        let bid_price = cached.bid_price?;
        let ask_price = cached.ask_price?;
        let bid = checked_price(prices.bid_price(bid_price), bid_price)?;
        let ask = checked_price(prices.ask_price(ask_price), ask_price)?;

        // TWS can move one side through the other before sending the matching price tick
        if bid <= ask {
            cached.cross = QuoteCross::Ready;
        } else if let Some(side) = price_side {
            cached.cross = match cached.cross {
                QuoteCross::Ready => QuoteCross::Held(side),
                QuoteCross::Held(held) if held != side => QuoteCross::Ready,
                QuoteCross::Held(_) | QuoteCross::Persistent => QuoteCross::Persistent,
            };
        }

        if matches!(cached.cross, QuoteCross::Held(_)) {
            return None;
        }

        let bid_qty = checked_quantity(cached.bid_size?, size_precision)?;
        let ask_qty = checked_quantity(cached.ask_size?, size_precision)?;
        let quote = QuoteTick::new(instrument_id, bid, ask, bid_qty, ask_qty, ts_event, ts_init);

        // TWS follows each price tick with a size tick repeating its size, which changes nothing
        if cached.last_complete_quote.is_some_and(|last| {
            last.bid_price == quote.bid_price
                && last.ask_price == quote.ask_price
                && last.bid_size == quote.bid_size
                && last.ask_size == quote.ask_size
        }) {
            return None;
        }

        // Cache the complete quote
        cached.last_complete_quote = Some(quote);

        // Track emitted prices for filtering size-only updates
        cached.last_emitted_bid_price = Some(bid_price);
        cached.last_emitted_ask_price = Some(ask_price);

        Some(quote)
    }

    pub(super) fn is_holding_cross(&self, instrument_id: InstrumentId) -> bool {
        self.quotes
            .get(&instrument_id)
            .is_some_and(|cached| matches!(cached.cross, QuoteCross::Held(_)))
    }

    /// Clear all cached quotes.
    pub fn clear(&mut self) {
        self.quotes.clear();
    }

    /// Forget the cached quote of an instrument, so its next quote waits for both sides.
    pub fn remove(&mut self, instrument_id: &InstrumentId) {
        self.quotes.remove(instrument_id);
    }

    /// Get the last complete quote for an instrument (if available).
    #[must_use]
    pub fn get_last_quote(&self, instrument_id: &InstrumentId) -> Option<&QuoteTick> {
        self.quotes
            .get(instrument_id)
            .and_then(|cached| cached.last_complete_quote.as_ref())
    }
}

/// Option greeks cache that merges IB option-computation and open-interest ticks.
#[derive(Debug, Default)]
pub struct OptionGreeksCache {
    greeks: AHashMap<InstrumentId, CachedOptionGreeks>,
}

#[derive(Clone, Debug, Default)]
struct CachedOptionGreeks {
    greeks: Option<OptionGreekValues>,
    mark_iv: Option<f64>,
    bid_iv: Option<f64>,
    ask_iv: Option<f64>,
    underlying_price: Option<f64>,
    open_interest: Option<f64>,
}

impl OptionGreeksCache {
    /// Create a new option greeks cache.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Updates cached state from an IB option computation tick.
    ///
    /// IB reports a magnified option's computation in the contract's currency, not in its market
    /// data unit: for an OZC option quoted in cents, the underlying price is in dollars and the
    /// greeks are per dollar. The computation is therefore already in the instrument's units and
    /// no price magnifier applies.
    pub fn update_from_computation(
        &mut self,
        instrument_id: InstrumentId,
        computation: &OptionComputation,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Option<OptionGreeks> {
        let cached = self.greeks.entry(instrument_id).or_default();

        match computation.tick_type {
            TickType::ModelOption | TickType::DelayedModelOption => {
                // Greeks IB has not computed keep their last values, and none publish before
                // IB has computed each once
                cached.greeks = match cached.greeks {
                    Some(mut greeks) => {
                        if let Some(delta) = computation.delta {
                            greeks.delta = delta;
                        }

                        if let Some(gamma) = computation.gamma {
                            greeks.gamma = gamma;
                        }

                        if let Some(vega) = computation.vega {
                            greeks.vega = vega;
                        }

                        if let Some(theta) = computation.theta {
                            greeks.theta = theta;
                        }
                        Some(greeks)
                    }
                    None => computed_greek_values(computation),
                };

                if let Some(mark_iv) = computation.implied_volatility {
                    cached.mark_iv = Some(mark_iv);
                }
            }
            TickType::BidOption | TickType::DelayedBidOption => {
                if let Some(bid_iv) = computation.implied_volatility {
                    cached.bid_iv = Some(bid_iv);
                }
            }
            TickType::AskOption | TickType::DelayedAskOption => {
                if let Some(ask_iv) = computation.implied_volatility {
                    cached.ask_iv = Some(ask_iv);
                }
            }
            TickType::LastOption
            | TickType::DelayedLastOption
            | TickType::CustOptionComputation => {}
            _ => return None,
        }

        if let Some(underlying_price) = computation.underlying_price {
            cached.underlying_price = Some(underlying_price);
        }

        self.try_build_greeks(instrument_id, ts_event, ts_init)
    }

    /// Updates cached state from an open-interest tick.
    pub fn update_open_interest(
        &mut self,
        instrument_id: InstrumentId,
        open_interest: f64,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Option<OptionGreeks> {
        let cached = self.greeks.entry(instrument_id).or_default();
        cached.open_interest = Some(open_interest);
        self.try_build_greeks(instrument_id, ts_event, ts_init)
    }

    fn try_build_greeks(
        &self,
        instrument_id: InstrumentId,
        ts_event: UnixNanos,
        ts_init: UnixNanos,
    ) -> Option<OptionGreeks> {
        let cached = self.greeks.get(&instrument_id)?;
        let greeks = cached.greeks?;

        Some(OptionGreeks {
            instrument_id,
            greeks,
            convention: GreeksConvention::BlackScholes,
            mark_iv: cached.mark_iv,
            bid_iv: cached.bid_iv,
            ask_iv: cached.ask_iv,
            underlying_price: cached.underlying_price,
            open_interest: cached.open_interest,
            ts_event,
            ts_init,
        })
    }

    /// Clear all cached greeks.
    pub fn clear(&mut self) {
        self.greeks.clear();
    }

    /// Remove the cached greeks of one instrument.
    pub fn remove(&mut self, instrument_id: &InstrumentId) {
        self.greeks.remove(instrument_id);
    }
}

#[cfg(test)]
mod tests {
    use ibapi::contracts::{OptionComputation, tick_types::TickType};
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        data::QuoteTick,
        enums::OrderSide,
        identifiers::{InstrumentId, Symbol, Venue},
        instruments::Instrument,
        types::{Price, Quantity},
    };
    use rstest::rstest;

    use super::{OptionGreeksCache, QuoteCache};
    use crate::{data::convert::IbPriceConverter, stubs::currency_pair};

    fn instrument_id() -> InstrumentId {
        InstrumentId::new(Symbol::from("AAPL"), Venue::from("NASDAQ"))
    }

    #[rstest]
    fn test_quote_cache_clears_side_on_magnified_sentinel() {
        // IB sends a magnified option's missing bid as -100 (OZC, magnifier 100, delayed data)
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();
        let prices = IbPriceConverter::new(5).with_price_magnifier(100);

        cache.update_price(
            instrument_id,
            OrderSide::Buy,
            5.5,
            None,
            prices,
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
        );
        cache.update_price(
            instrument_id,
            OrderSide::Sell,
            5.875,
            None,
            prices,
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
        );
        cache.update_size(
            instrument_id,
            OrderSide::Buy,
            10.0,
            prices,
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
            false,
        );
        let quote = cache
            .update_size(
                instrument_id,
                OrderSide::Sell,
                12.0,
                prices,
                0,
                UnixNanos::new(1),
                UnixNanos::new(1),
                false,
            )
            .unwrap();
        assert_eq!(quote.bid_price.as_f64(), 0.055);
        assert_eq!(quote.ask_price.as_f64(), 0.05875);

        let cleared = cache.update_price(
            instrument_id,
            OrderSide::Buy,
            -100.0,
            Some(0.0),
            prices,
            0,
            UnixNanos::new(2),
            UnixNanos::new(2),
        );
        let after = cache.update_size(
            instrument_id,
            OrderSide::Sell,
            12.0,
            prices,
            0,
            UnixNanos::new(3),
            UnixNanos::new(3),
            false,
        );

        assert!(cleared.is_none());
        assert!(after.is_none());
    }

    // A new stream after a gap must not pair a fresh side with one cached before the gap
    #[rstest]
    fn test_quote_cache_remove_forgets_instrument_sides() {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();
        let other_id = InstrumentId::new(Symbol::from("MSFT"), Venue::from("NASDAQ"));
        let prices = IbPriceConverter::new(2);
        let ts = UnixNanos::new(1);
        for id in [instrument_id, other_id] {
            cache.update_price(id, OrderSide::Buy, 100.0, Some(1.0), prices, 0, ts, ts);
            cache.update_price(id, OrderSide::Sell, 100.5, Some(2.0), prices, 0, ts, ts);
        }

        cache.remove(&instrument_id);
        let after_gap = cache.update_price(
            instrument_id,
            OrderSide::Buy,
            99.0,
            Some(3.0),
            prices,
            0,
            ts,
            ts,
        );
        let other =
            cache.update_price(other_id, OrderSide::Buy, 99.0, Some(3.0), prices, 0, ts, ts);

        assert!(after_gap.is_none());
        assert!(cache.get_last_quote(&instrument_id).is_none());
        assert_eq!(other.unwrap().bid_price, Price::from("99.00"));
    }

    #[rstest]
    fn test_quote_cache_clears_combo_side_without_size() {
        // IB sends a combo's empty side as price 0 with size 0
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();
        let prices = IbPriceConverter::new(2);
        let ts = UnixNanos::new(1);
        cache.update_price(
            instrument_id,
            OrderSide::Buy,
            -71.0,
            Some(1.0),
            prices,
            0,
            ts,
            ts,
        );
        let quote = cache.update_price(
            instrument_id,
            OrderSide::Sell,
            -68.75,
            Some(2.0),
            prices,
            0,
            ts,
            ts,
        );

        let cleared = cache.update_price(
            instrument_id,
            OrderSide::Buy,
            0.0,
            Some(0.0),
            prices,
            0,
            ts,
            ts,
        );
        let after = cache.update_size(
            instrument_id,
            OrderSide::Sell,
            3.0,
            prices,
            0,
            ts,
            ts,
            false,
        );

        assert_eq!(quote.unwrap().bid_price, Price::from("-71.00"));
        assert!(cleared.is_none());
        assert!(after.is_none());
    }

    #[rstest]
    fn test_quote_cache_emits_negative_spread_prices() {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();

        cache.update_price(
            instrument_id,
            OrderSide::Buy,
            -3.25,
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
        );
        cache.update_price(
            instrument_id,
            OrderSide::Sell,
            -2.75,
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(2),
            UnixNanos::new(2),
        );
        cache.update_size(
            instrument_id,
            OrderSide::Buy,
            5.0,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(3),
            UnixNanos::new(3),
            false,
        );
        let quote = cache
            .update_size(
                instrument_id,
                OrderSide::Sell,
                7.0,
                IbPriceConverter::new(2),
                0,
                UnixNanos::new(4),
                UnixNanos::new(4),
                false,
            )
            .unwrap();

        assert_eq!(quote.bid_price.as_f64(), -3.25);
        assert_eq!(quote.ask_price.as_f64(), -2.75);
        assert_eq!(quote.bid_size.as_f64(), 5.0);
        assert_eq!(quote.ask_size.as_f64(), 7.0);
    }

    #[rstest]
    fn test_quote_cache_requires_both_prices() {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();

        let quote = cache.update_price(
            instrument_id,
            OrderSide::Buy,
            100.0,
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
        );

        assert!(quote.is_none());
        assert!(cache.get_last_quote(&instrument_id).is_none());
    }

    #[rstest]
    fn test_quote_cache_requires_both_sizes() {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();

        cache.update_price(
            instrument_id,
            OrderSide::Buy,
            100.0,
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
        );
        let quote = cache.update_price(
            instrument_id,
            OrderSide::Sell,
            101.0,
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(2),
            UnixNanos::new(2),
        );

        assert!(quote.is_none());
        cache.update_size(
            instrument_id,
            OrderSide::Buy,
            10.0,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(3),
            UnixNanos::new(3),
            false,
        );
        let quote = cache
            .update_size(
                instrument_id,
                OrderSide::Sell,
                11.0,
                IbPriceConverter::new(2),
                0,
                UnixNanos::new(4),
                UnixNanos::new(4),
                false,
            )
            .unwrap();
        assert_eq!(quote.bid_price.as_f64(), 100.0);
        assert_eq!(quote.ask_price.as_f64(), 101.0);
        assert_eq!(quote.bid_size.as_f64(), 10.0);
        assert_eq!(quote.ask_size.as_f64(), 11.0);
        assert!(cache.get_last_quote(&instrument_id).is_some());
    }

    // Bid 100 x 10 and ask 101 x 11, emitted
    fn seed_complete_quote(cache: &mut QuoteCache, instrument_id: InstrumentId) {
        let prices = IbPriceConverter::new(2);
        for (side, price, size, ts) in [
            (OrderSide::Buy, 100.0, 10.0, 1),
            (OrderSide::Sell, 101.0, 11.0, 2),
        ] {
            let ts = UnixNanos::new(ts);
            cache.update_price(instrument_id, side, price, None, prices, 0, ts, ts);
            cache.update_size(instrument_id, side, size, prices, 0, ts, ts, false);
        }
    }

    // A size update that emits no quote leaves the last quote as it was: a size-only update with
    // filtering on, and a size the instrument cannot represent
    #[rstest]
    #[case::bid_size_only(OrderSide::Buy, 12.0, true)]
    #[case::ask_size_only(OrderSide::Sell, 12.0, true)]
    #[case::bid_unrepresentable(OrderSide::Buy, 0.5, false)]
    #[case::ask_unrepresentable(OrderSide::Sell, 0.5, false)]
    fn test_quote_cache_size_update_without_quote_keeps_last_quote(
        #[case] side: OrderSide,
        #[case] size: f64,
        #[case] ignore_size_only: bool,
    ) {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();
        seed_complete_quote(&mut cache, instrument_id);

        let quote = cache.update_size(
            instrument_id,
            side,
            size,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(5),
            UnixNanos::new(5),
            ignore_size_only,
        );

        assert!(quote.is_none());
        let last_quote = cache.get_last_quote(&instrument_id).unwrap();
        assert_eq!(
            (last_quote.bid_size.as_f64(), last_quote.ask_size.as_f64()),
            (10.0, 11.0)
        );
    }

    #[rstest]
    #[case::bid_crosses(OrderSide::Buy, 102.0, OrderSide::Sell, 103.0, "102.00", "103.00")]
    #[case::ask_crosses(OrderSide::Sell, 99.0, OrderSide::Buy, 98.0, "98.00", "99.00")]
    #[case::opposite_stays_crossed(
        OrderSide::Buy,
        103.0,
        OrderSide::Sell,
        102.0,
        "103.00",
        "102.00"
    )]
    fn test_quote_cache_holds_crossed_quote(
        #[case] first_side: OrderSide,
        #[case] first_price: f64,
        #[case] second_side: OrderSide,
        #[case] second_price: f64,
        #[case] expected_bid: &str,
        #[case] expected_ask: &str,
    ) {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();
        seed_complete_quote(&mut cache, instrument_id);
        let previous = *cache.get_last_quote(&instrument_id).unwrap();
        let prices = IbPriceConverter::new(2);
        let ts = UnixNanos::new(3);

        let crossed = cache.update_price(
            instrument_id,
            first_side,
            first_price,
            None,
            prices,
            0,
            ts,
            ts,
        );
        let size_only = cache.update_size(
            instrument_id,
            OrderSide::Buy,
            12.0,
            prices,
            0,
            ts,
            ts,
            false,
        );
        let held = cache.get_last_quote(&instrument_id).copied();

        let ts = UnixNanos::new(4);
        let recovered = cache.update_price(
            instrument_id,
            second_side,
            second_price,
            None,
            prices,
            0,
            ts,
            ts,
        );
        let expected = QuoteTick::new(
            instrument_id,
            Price::from(expected_bid),
            Price::from(expected_ask),
            Quantity::from(12),
            Quantity::from(11),
            ts,
            ts,
        );

        assert_eq!(crossed, None);
        assert_eq!(size_only, None);
        assert_eq!(held, Some(previous));
        assert_eq!(recovered, Some(expected));
        assert_eq!(cache.get_last_quote(&instrument_id), Some(&expected));
    }

    #[rstest]
    #[case::bid(OrderSide::Buy, [102.0, 102.0, 104.0, 101.0, 102.0],
        [None, Some(("102.00", "101.00")), Some(("104.00", "101.00")), Some(("101.00", "101.00")), None])]
    #[case::ask(OrderSide::Sell, [99.0, 99.0, 97.0, 100.0, 99.0],
        [None, Some(("100.00", "99.00")), Some(("100.00", "97.00")), Some(("100.00", "100.00")), None])]
    fn test_quote_cache_releases_persistent_cross(
        #[case] side: OrderSide,
        #[case] updates: [f64; 5],
        #[case] expected: [Option<(&str, &str)>; 5],
    ) {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();
        seed_complete_quote(&mut cache, instrument_id);
        let prices = IbPriceConverter::new(2);

        let updates = updates.into_iter().enumerate().map(|(index, price)| {
            let ts = UnixNanos::new(index as u64 + 3);
            cache.update_price(instrument_id, side, price, None, prices, 0, ts, ts)
        });
        let expected = expected.into_iter().enumerate().map(|(index, quote)| {
            let ts = UnixNanos::new(index as u64 + 3);
            quote.map(|(bid, ask)| {
                QuoteTick::new(
                    instrument_id,
                    Price::from(bid),
                    Price::from(ask),
                    Quantity::from(10),
                    Quantity::from(11),
                    ts,
                    ts,
                )
            })
        });

        assert_eq!(updates.collect::<Vec<_>>(), expected.collect::<Vec<_>>());
    }

    #[rstest]
    fn test_quote_cache_clears_held_side_and_publishes_locked_quote() {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();
        seed_complete_quote(&mut cache, instrument_id);
        let previous = *cache.get_last_quote(&instrument_id).unwrap();
        let prices = IbPriceConverter::new(2);
        let ts = UnixNanos::new(3);

        let crossed = cache.update_price(
            instrument_id,
            OrderSide::Buy,
            102.0,
            None,
            prices,
            0,
            ts,
            ts,
        );
        assert!(cache.is_holding_cross(instrument_id));

        let cleared = cache.update_price(
            instrument_id,
            OrderSide::Buy,
            -1.0,
            Some(0.0),
            prices,
            0,
            ts,
            ts,
        );
        assert!(!cache.is_holding_cross(instrument_id));

        let ask_update = cache.update_price(
            instrument_id,
            OrderSide::Sell,
            103.0,
            None,
            prices,
            0,
            ts,
            ts,
        );
        let held = cache.get_last_quote(&instrument_id).copied();

        let ts = UnixNanos::new(4);
        let locked = cache.update_price(
            instrument_id,
            OrderSide::Buy,
            103.0,
            Some(12.0),
            prices,
            0,
            ts,
            ts,
        );
        let expected = QuoteTick::new(
            instrument_id,
            Price::from("103.00"),
            Price::from("103.00"),
            Quantity::from(12),
            Quantity::from(11),
            ts,
            ts,
        );

        assert_eq!(crossed, None);
        assert_eq!(cleared, None);
        assert_eq!(ask_update, None);
        assert_eq!(held, Some(previous));
        assert_eq!(locked, Some(expected));
    }

    #[rstest]
    fn test_quote_cache_accepts_large_size_at_size_precision() {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();

        cache.update_price(
            instrument_id,
            OrderSide::Buy,
            1.16375,
            None,
            IbPriceConverter::new(5),
            2,
            UnixNanos::new(1),
            UnixNanos::new(1),
        );
        cache.update_price(
            instrument_id,
            OrderSide::Sell,
            1.1638,
            None,
            IbPriceConverter::new(5),
            2,
            UnixNanos::new(2),
            UnixNanos::new(2),
        );
        cache.update_size(
            instrument_id,
            OrderSide::Buy,
            2_500_000.0,
            IbPriceConverter::new(5),
            2,
            UnixNanos::new(3),
            UnixNanos::new(3),
            false,
        );
        let quote = cache
            .update_size(
                instrument_id,
                OrderSide::Sell,
                1_975_139.0,
                IbPriceConverter::new(5),
                2,
                UnixNanos::new(4),
                UnixNanos::new(4),
                false,
            )
            .unwrap();

        assert_eq!(quote.ask_size, Quantity::new(1_975_139.0, 2));
    }

    #[rstest]
    fn test_quote_cache_emits_update_after_price_change() {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();

        cache.update_price(
            instrument_id,
            OrderSide::Buy,
            100.0,
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
        );
        cache.update_price(
            instrument_id,
            OrderSide::Sell,
            101.0,
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(2),
            UnixNanos::new(2),
        );
        cache.update_size(
            instrument_id,
            OrderSide::Buy,
            10.0,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(3),
            UnixNanos::new(3),
            false,
        );
        cache.update_size(
            instrument_id,
            OrderSide::Sell,
            11.0,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(4),
            UnixNanos::new(4),
            false,
        );

        let quote = cache.update_price(
            instrument_id,
            OrderSide::Buy,
            100.5,
            None,
            IbPriceConverter::new(2),
            0,
            UnixNanos::new(5),
            UnixNanos::new(5),
        );

        assert!(quote.is_some());
        let quote = quote.unwrap();
        assert_eq!(quote.bid_price.as_f64(), 100.5);
        assert_eq!(quote.bid_size.as_f64(), 10.0);
    }

    #[rstest]
    fn test_option_greeks_cache_waits_for_model_tick_before_emitting() {
        let mut cache = OptionGreeksCache::new();
        let instrument_id = instrument_id();

        let bid_only = cache.update_from_computation(
            instrument_id,
            &OptionComputation {
                tick_type: TickType::BidOption,
                implied_volatility: Some(0.24),
                underlying_price: Some(155.0),
                ..Default::default()
            },
            UnixNanos::new(1),
            UnixNanos::new(1),
        );

        assert!(bid_only.is_none());

        let model = cache.update_from_computation(
            instrument_id,
            &OptionComputation {
                tick_type: TickType::ModelOption,
                implied_volatility: Some(0.25),
                delta: Some(0.55),
                gamma: Some(0.02),
                vega: Some(0.15),
                theta: Some(-0.05),
                underlying_price: Some(155.0),
                ..Default::default()
            },
            UnixNanos::new(2),
            UnixNanos::new(2),
        );

        let greeks = model.unwrap();
        assert_eq!(greeks.delta, 0.55);
        assert_eq!(greeks.gamma, 0.02);
        assert_eq!(greeks.vega, 0.15);
        assert_eq!(greeks.theta, -0.05);
        assert_eq!(greeks.rho, 0.0);
        assert_eq!(greeks.mark_iv, Some(0.25));
        assert_eq!(greeks.bid_iv, Some(0.24));
        assert_eq!(greeks.ask_iv, None);
        assert_eq!(greeks.underlying_price, Some(155.0));
        assert_eq!(greeks.open_interest, None);
    }

    // IB sends -2 for a greek it has not computed, which ibapi reads as None, and a real theta
    // can be -1
    #[rstest]
    fn test_option_greeks_cache_waits_for_every_greek_then_keeps_uncomputed_ones() {
        let mut cache = OptionGreeksCache::new();
        let instrument_id = instrument_id();
        let model = |delta, gamma, vega, theta| OptionComputation {
            tick_type: TickType::DelayedModelOption,
            implied_volatility: Some(0.25),
            delta,
            gamma,
            vega,
            theta,
            underlying_price: Some(155.0),
            ..Default::default()
        };

        let partial = cache.update_from_computation(
            instrument_id,
            &model(Some(0.55), None, None, Some(-1.0)),
            UnixNanos::new(1),
            UnixNanos::new(1),
        );
        let full = cache
            .update_from_computation(
                instrument_id,
                &model(Some(0.55), Some(0.02), Some(0.15), Some(-0.05)),
                UnixNanos::new(2),
                UnixNanos::new(2),
            )
            .unwrap();
        let theta_only = cache
            .update_from_computation(
                instrument_id,
                &model(None, None, None, Some(-1.0)),
                UnixNanos::new(3),
                UnixNanos::new(3),
            )
            .unwrap();

        assert!(partial.is_none());
        assert_eq!(
            (full.delta, full.gamma, full.vega, full.theta),
            (0.55, 0.02, 0.15, -0.05)
        );
        assert_eq!(
            (
                theta_only.delta,
                theta_only.gamma,
                theta_only.vega,
                theta_only.theta
            ),
            (0.55, 0.02, 0.15, -1.0)
        );
    }

    #[rstest]
    fn test_option_greeks_cache_keeps_magnified_option_computation_units() {
        // OZCX6 C0480 (priceMagnifier 100) on the IB paper Gateway: quotes in cents (bid 5.5),
        // while the model computation is in dollars (option price 0.056, underlying 4.81)
        let mut cache = OptionGreeksCache::new();

        let computation = OptionComputation {
            tick_type: TickType::DelayedModelOption,
            implied_volatility: Some(0.168_589_714_471_248_57),
            delta: Some(0.536_139_125_076_405),
            option_price: Some(0.055_970_557_886_452_07),
            gamma: Some(3.126_512_157_892_507_5),
            vega: Some(0.002_999_584_948_674_465),
            theta: Some(-0.002_886_804_069_145_994),
            underlying_price: Some(4.810_008_049_011_230_5),
            ..Default::default()
        };

        let greeks = cache
            .update_from_computation(
                instrument_id(),
                &computation,
                UnixNanos::new(1),
                UnixNanos::new(1),
            )
            .unwrap();

        assert_eq!(greeks.underlying_price, computation.underlying_price);
        assert_eq!(Some(greeks.delta), computation.delta);
        assert_eq!(Some(greeks.gamma), computation.gamma);
        assert_eq!(Some(greeks.vega), computation.vega);
        assert_eq!(Some(greeks.theta), computation.theta);
        assert_eq!(greeks.mark_iv, computation.implied_volatility);
    }

    #[rstest]
    fn test_option_greeks_cache_merges_open_interest_after_model_tick() {
        let mut cache = OptionGreeksCache::new();
        let instrument_id = instrument_id();

        let _ = cache.update_from_computation(
            instrument_id,
            &OptionComputation {
                tick_type: TickType::ModelOption,
                implied_volatility: Some(0.25),
                delta: Some(0.55),
                gamma: Some(0.02),
                vega: Some(0.15),
                theta: Some(-0.05),
                underlying_price: Some(155.0),
                ..Default::default()
            },
            UnixNanos::new(1),
            UnixNanos::new(1),
        );

        let greeks = cache
            .update_open_interest(instrument_id, 1000.0, UnixNanos::new(2), UnixNanos::new(2))
            .unwrap();

        assert_eq!(greeks.open_interest, Some(1000.0));
        assert_eq!(greeks.mark_iv, Some(0.25));
        assert_eq!(greeks.delta, 0.55);
    }

    #[rstest]
    fn test_quote_cache_rounds_fx_quote_to_increment() {
        let mut cache = QuoteCache::new();
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);

        cache.update_price(
            instrument.id(),
            OrderSide::Buy,
            1.12097,
            Some(1_000_000.0),
            prices,
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
        );
        let quote = cache
            .update_price(
                instrument.id(),
                OrderSide::Sell,
                1.12098,
                Some(1_000_000.0),
                prices,
                0,
                UnixNanos::new(1),
                UnixNanos::new(1),
            )
            .unwrap();

        assert_eq!(quote.bid_price.as_f64(), 1.12095);
        assert_eq!(quote.ask_price.as_f64(), 1.12100);
    }

    #[rstest]
    fn test_quote_cache_does_not_lock_tight_fx_quote() {
        let mut cache = QuoteCache::new();
        let instrument = currency_pair("EUR", "USD", 5, "0.00005");
        let prices = IbPriceConverter::for_instrument(&instrument, 1);
        let (ts_event, ts_init) = (UnixNanos::new(1), UnixNanos::new(1));

        cache.update_price(
            instrument.id(),
            OrderSide::Buy,
            1.12098,
            Some(1_000_000.0),
            prices,
            0,
            ts_event,
            ts_init,
        );
        let quote = cache
            .update_price(
                instrument.id(),
                OrderSide::Sell,
                1.12099,
                Some(1_000_000.0),
                prices,
                0,
                ts_event,
                ts_init,
            )
            .unwrap();

        assert_eq!(quote.bid_price.as_f64(), 1.12095);
        assert_eq!(quote.ask_price.as_f64(), 1.12100);
    }

    #[rstest]
    fn test_quote_cache_divides_magnified_quote() {
        let mut cache = QuoteCache::new();
        let instrument_id = instrument_id();
        let prices = IbPriceConverter::new(4).with_price_magnifier(100);

        cache.update_price(
            instrument_id,
            OrderSide::Buy,
            425.25,
            Some(10.0),
            prices,
            0,
            UnixNanos::new(1),
            UnixNanos::new(1),
        );
        let quote = cache
            .update_price(
                instrument_id,
                OrderSide::Sell,
                425.5,
                Some(20.0),
                prices,
                0,
                UnixNanos::new(1),
                UnixNanos::new(1),
            )
            .unwrap();

        assert_eq!(quote.bid_price.as_f64(), 4.2525);
        assert_eq!(quote.ask_price.as_f64(), 4.255);
    }
}
