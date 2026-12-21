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

use std::{cell::RefCell, fmt::Debug, hash::Hash, rc::Rc};

use nautilus_common::{cache::fifo::FifoCacheMap, msgbus::Handler};
use nautilus_core::{UnixNanos, WeakCell};
use nautilus_model::{
    data::{Bar, BarType, HasTsInit, QuoteTick, TradeTick},
    identifiers::{InstrumentId, TradeId},
};
use ustr::Ustr;

use super::bar::BarAggregatorWarmup;
use crate::aggregation::{BarAggregator, SpreadQuoteAggregator};

// Between built-in handlers (10) and default user handlers (0)
pub(super) const BAR_AGGREGATOR_PRIORITY: u32 = 5;

const WARMING_UP: &str = "a warm-up in the engine is not yet released";

/// The most counted historical keys a warm-up keeps, evicting the oldest, so a live copy of an
/// evicted item is replayed.
const WARMUP_HISTORY_CAPACITY: usize = 10_000;

/// Holds live data back from a bar aggregator that is still replaying a historical request.
///
/// The buffer collects while it is `Some` and is emptied by [`WarmupBuffer::release`], after which
/// the handlers holding it pass data straight through again.
#[derive(Debug)]
pub(super) struct WarmupBuffer<T: WarmupData>(Rc<RefCell<Option<WarmupState<T>>>>);

impl<T: WarmupData> Clone for WarmupBuffer<T> {
    fn clone(&self) -> Self {
        Self(Rc::clone(&self.0))
    }
}

impl<T: WarmupData> WarmupBuffer<T> {
    pub(super) fn new() -> Self {
        Self(Rc::new(RefCell::new(Some(WarmupState {
            held: Vec::new(),
            counted: None,
        }))))
    }

    /// Holds `item` and returns `true` while warming up, otherwise returns `false`.
    pub(super) fn hold(&self, item: &T) -> bool {
        match self.0.borrow_mut().as_mut() {
            Some(warmup) => {
                warmup.held.push(*item);
                true
            }
            None => false,
        }
    }

    /// Drops the held data and keeps holding.
    pub(super) fn drop_held(&self) {
        let mut warmup = self.0.borrow_mut();
        let warmup = warmup.as_mut().expect(WARMING_UP);
        warmup.held = Vec::new();
    }

    /// Records a historical `item` the aggregator counted while warming up.
    pub(super) fn record_history(&self, item: &T) {
        let Some(key) = item.warmup_key() else {
            return;
        };
        let mut warmup = self.0.borrow_mut();
        let warmup = warmup.as_mut().expect(WARMING_UP);
        let counted = warmup.counted.get_or_insert_with(FifoCacheMap::new);

        match counted.get_mut(&key) {
            Some(count) => *count += 1,
            None => counted.insert(key, 1),
        }
    }

    /// Ends the warm-up and returns the held data in arrival order.
    ///
    /// Each counted historical item turns one held item with its key into a skip, so a second
    /// live copy of one item is still replayed.
    pub(super) fn release(&self) -> Vec<Released<T>> {
        let WarmupState { held, mut counted } = self.0.borrow_mut().take().expect(WARMING_UP);

        held.into_iter()
            .map(|item| {
                let count = counted
                    .as_mut()
                    .zip(item.warmup_key())
                    .and_then(|(counted, key)| counted.get_mut(&key));

                match count {
                    Some(count) if *count > 0 => {
                        *count -= 1;
                        Released::Skip(item.ts_init())
                    }
                    _ => Released::Replay(item),
                }
            })
            .collect()
    }
}

/// A held item at the end of a warm-up.
#[derive(Debug, PartialEq)]
pub(super) enum Released<T> {
    /// Data the history did not deliver, which the aggregator handles.
    Replay(T),
    /// The `ts_init` of a copy of a counted historical item, which only moves the aggregator's
    /// time.
    Skip(UnixNanos),
}

/// The live data held during a warm-up, and how many counted historical items have each key,
/// indexed from the first one counted.
#[derive(Debug)]
struct WarmupState<T: WarmupData> {
    held: Vec<T>,
    counted: Option<FifoCacheMap<T::Key, u32, WARMUP_HISTORY_CAPACITY>>,
}

/// Data a [`WarmupBuffer`] can match against the history it is replayed with.
pub(super) trait WarmupData: Copy + HasTsInit {
    /// What identifies one venue item across its historical and live copies.
    type Key: Clone + Eq + Hash + Debug;

    /// Returns the key that confirms another copy of this item, or `None` if no field does.
    fn warmup_key(&self) -> Option<Self::Key>;

    /// Returns the buffer in `warmup` that holds this data type, if any.
    fn warmup_buffer(warmup: &BarAggregatorWarmup) -> Option<&WarmupBuffer<Self>>;
}

impl WarmupData for QuoteTick {
    type Key = ();

    // A quote carries no venue identity, and two distinct quotes can share every field
    fn warmup_key(&self) -> Option<Self::Key> {
        None
    }

    fn warmup_buffer(warmup: &BarAggregatorWarmup) -> Option<&WarmupBuffer<Self>> {
        match warmup {
            BarAggregatorWarmup::Quote(buffer) => Some(buffer),
            _ => None,
        }
    }
}

impl WarmupData for TradeTick {
    type Key = (UnixNanos, TradeId);

    fn warmup_key(&self) -> Option<Self::Key> {
        Some((self.ts_event, self.trade_id))
    }

    fn warmup_buffer(warmup: &BarAggregatorWarmup) -> Option<&WarmupBuffer<Self>> {
        match warmup {
            BarAggregatorWarmup::Trade(buffer) => Some(buffer),
            _ => None,
        }
    }
}

impl WarmupData for Bar {
    type Key = (UnixNanos, BarType);

    // A time bar type closes one bar at each `ts_event`, other bar types can close several
    fn warmup_key(&self) -> Option<Self::Key> {
        self.bar_type
            .spec()
            .is_time_aggregated()
            .then_some((self.ts_event, self.bar_type))
    }

    fn warmup_buffer(warmup: &BarAggregatorWarmup) -> Option<&WarmupBuffer<Self>> {
        match warmup {
            BarAggregatorWarmup::Bar(buffer) => Some(buffer),
            _ => None,
        }
    }
}

/// Message handler for processing quote ticks through bar aggregators.
///
/// This handler receives quote tick messages and forwards them to the underlying
/// bar aggregator for processing. It's used as part of the data engine's message
/// routing infrastructure to build bars from incoming quote data.
#[derive(Debug)]
pub(super) struct BarQuoteHandler {
    aggregator: WeakCell<Box<dyn BarAggregator>>,
    bar_type: BarType,
    warmup: Option<WarmupBuffer<QuoteTick>>,
}

impl BarQuoteHandler {
    pub(crate) fn new(aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>, bar_type: BarType) -> Self {
        Self {
            aggregator: WeakCell::from(Rc::downgrade(aggregator)),
            bar_type,
            warmup: None,
        }
    }

    /// Holds incoming data in `warmup` until the buffer is released.
    pub(super) fn with_warmup(mut self, warmup: Option<WarmupBuffer<QuoteTick>>) -> Self {
        self.warmup = warmup;
        self
    }
}

impl Handler<QuoteTick> for BarQuoteHandler {
    fn id(&self) -> Ustr {
        Ustr::from(&format!("BarQuoteHandler|{}", self.bar_type))
    }

    fn handle(&self, quote: &QuoteTick) {
        if self
            .warmup
            .as_ref()
            .is_some_and(|warmup| warmup.hold(quote))
        {
            return;
        }

        if let Some(agg) = self.aggregator.upgrade() {
            agg.borrow_mut().handle_quote(*quote);
        }
    }
}

/// Message handler for processing trade ticks through bar aggregators.
///
/// This handler receives trade tick messages and forwards them to the underlying
/// bar aggregator for processing. It's used as part of the data engine's message
/// routing infrastructure to build bars from incoming trade data.
#[derive(Debug)]
pub(super) struct BarTradeHandler {
    aggregator: WeakCell<Box<dyn BarAggregator>>,
    bar_type: BarType,
    warmup: Option<WarmupBuffer<TradeTick>>,
}

impl BarTradeHandler {
    pub(crate) fn new(aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>, bar_type: BarType) -> Self {
        Self {
            aggregator: WeakCell::from(Rc::downgrade(aggregator)),
            bar_type,
            warmup: None,
        }
    }

    /// Holds incoming data in `warmup` until the buffer is released.
    pub(super) fn with_warmup(mut self, warmup: Option<WarmupBuffer<TradeTick>>) -> Self {
        self.warmup = warmup;
        self
    }
}

impl Handler<TradeTick> for BarTradeHandler {
    fn id(&self) -> Ustr {
        Ustr::from(&format!("BarTradeHandler|{}", self.bar_type))
    }

    fn handle(&self, trade: &TradeTick) {
        if self
            .warmup
            .as_ref()
            .is_some_and(|warmup| warmup.hold(trade))
        {
            return;
        }

        if let Some(agg) = self.aggregator.upgrade() {
            agg.borrow_mut().handle_trade(*trade);
        }
    }
}

/// Message handler for processing bars through composite bar aggregators.
///
/// This handler receives bar messages and forwards them to the underlying
/// bar aggregator for further processing. It's used for building composite
/// bars from existing bars, such as creating higher timeframe bars from
/// lower timeframe bars.
#[derive(Debug)]
pub(super) struct BarBarHandler {
    aggregator: WeakCell<Box<dyn BarAggregator>>,
    bar_type: BarType,
    warmup: Option<WarmupBuffer<Bar>>,
}

impl BarBarHandler {
    pub(crate) fn new(aggregator: &Rc<RefCell<Box<dyn BarAggregator>>>, bar_type: BarType) -> Self {
        Self {
            aggregator: WeakCell::from(Rc::downgrade(aggregator)),
            bar_type,
            warmup: None,
        }
    }

    /// Holds incoming data in `warmup` until the buffer is released.
    pub(super) fn with_warmup(mut self, warmup: Option<WarmupBuffer<Bar>>) -> Self {
        self.warmup = warmup;
        self
    }
}

impl Handler<Bar> for BarBarHandler {
    fn id(&self) -> Ustr {
        Ustr::from(&format!("BarBarHandler|{}", self.bar_type))
    }

    fn handle(&self, bar: &Bar) {
        if self.warmup.as_ref().is_some_and(|warmup| warmup.hold(bar)) {
            return;
        }

        if let Some(agg) = self.aggregator.upgrade() {
            agg.borrow_mut().handle_bar(*bar);
        }
    }
}

/// Message handler for processing leg quotes through spread quote aggregators.
#[derive(Debug)]
pub(super) struct SpreadQuoteHandler {
    aggregator: WeakCell<SpreadQuoteAggregator>,
    spread_instrument_id: InstrumentId,
    leg_instrument_id: InstrumentId,
}

impl SpreadQuoteHandler {
    pub(crate) fn new(
        aggregator: &Rc<RefCell<SpreadQuoteAggregator>>,
        spread_instrument_id: InstrumentId,
        leg_instrument_id: InstrumentId,
    ) -> Self {
        Self {
            aggregator: WeakCell::from(Rc::downgrade(aggregator)),
            spread_instrument_id,
            leg_instrument_id,
        }
    }
}

impl Handler<QuoteTick> for SpreadQuoteHandler {
    fn id(&self) -> Ustr {
        Ustr::from(&format!(
            "SpreadQuoteHandler|{}|{}",
            self.spread_instrument_id, self.leg_instrument_id,
        ))
    }

    fn handle(&self, quote: &QuoteTick) {
        if let Some(agg) = self.aggregator.upgrade() {
            agg.borrow_mut().handle_quote_tick(*quote);
        }
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        enums::AggressorSide,
        identifiers::TradeId,
        types::{Price, Quantity},
    };
    use rstest::rstest;

    use super::*;

    fn trade(trade_id: &str, ts_event: u64, ts_init: u64) -> TradeTick {
        TradeTick::new(
            InstrumentId::from("AUD/USD.SIM"),
            Price::from("1.00000"),
            Quantity::from("1000"),
            AggressorSide::Buy,
            TradeId::new(trade_id),
            UnixNanos::from(ts_event),
            UnixNanos::from(ts_init),
        )
    }

    #[rstest]
    #[case::one_held_copy_per_historical_trade(
        vec![
            trade("trade-1", 1_000, 1_500),
            trade("trade-2", 2_000, 2_500),
            trade("trade-2", 2_000, 2_600),
            trade("trade-2", 2_000, 2_650),
            trade("trade-3", 2_000, 2_700),
            trade("trade-4", 3_000, 3_000),
        ],
        vec![3, 4, 5],
    )]
    #[case::distinct_trade_before_copies_of_two_historical_trades(
        vec![
            trade("trade-2", 2_100, 2_400),
            trade("trade-1", 1_000, 1_500),
            trade("trade-2", 2_000, 2_500),
        ],
        vec![0],
    )]
    fn test_warmup_release_drops_one_held_copy_per_historical_trade(
        #[case] held: Vec<TradeTick>,
        #[case] replayed: Vec<usize>,
    ) {
        let warmup = WarmupBuffer::new();

        for item in &held {
            assert!(warmup.hold(item));
        }
        warmup.record_history(&trade("trade-1", 1_000, 1_000));
        warmup.record_history(&trade("trade-2", 2_000, 2_000));
        warmup.record_history(&trade("trade-2", 2_000, 2_000));

        let expected: Vec<_> = held
            .iter()
            .enumerate()
            .map(|(i, item)| {
                if replayed.contains(&i) {
                    Released::Replay(*item)
                } else {
                    Released::Skip(item.ts_init)
                }
            })
            .collect();
        assert_eq!(warmup.release(), expected);
        assert!(!warmup.hold(&held[0]));
    }

    #[rstest]
    fn test_warmup_release_drops_held_bar_for_a_historical_close() {
        let bar_type = BarType::from("AUD/USD.SIM-1-MINUTE-BID-EXTERNAL");
        let bar = |close: &str, ts_init: u64| {
            Bar::new(
                bar_type,
                Price::from("1.00000"),
                Price::from("1.00010"),
                Price::from("0.99990"),
                Price::from(close),
                Quantity::from("1000"),
                UnixNanos::from(60_000),
                UnixNanos::from(ts_init),
            )
        };
        let warmup = WarmupBuffer::new();
        let revised = bar("1.00005", 60_500);
        let newer = Bar {
            ts_event: UnixNanos::from(120_000),
            ..revised
        };

        for item in [revised, newer] {
            assert!(warmup.hold(&item));
        }
        warmup.record_history(&bar("1.00000", 60_000));

        assert_eq!(
            warmup.release(),
            vec![Released::Skip(revised.ts_init), Released::Replay(newer)]
        );
    }

    #[rstest]
    fn test_warmup_release_keeps_held_non_time_bar_at_a_historical_close() {
        let bar = Bar::new(
            BarType::from("AUD/USD.SIM-100-VOLUME-BID-EXTERNAL"),
            Price::from("1.00000"),
            Price::from("1.00010"),
            Price::from("0.99990"),
            Price::from("1.00005"),
            Quantity::from("100"),
            UnixNanos::from(60_000),
            UnixNanos::from(60_000),
        );
        let warmup = WarmupBuffer::new();
        let held = Bar {
            close: Price::from("1.00010"),
            ts_init: UnixNanos::from(60_500),
            ..bar
        };
        assert!(warmup.hold(&held));
        warmup.record_history(&bar);

        assert_eq!(warmup.release(), vec![Released::Replay(held)]);
    }

    #[rstest]
    fn test_warmup_release_replays_copy_of_evicted_history() {
        let warmup = WarmupBuffer::new();
        let oldest = trade("trade-0", 1_000, 1_500);
        let newest = trade("trade-last", 2_000, 2_500);
        assert!(warmup.hold(&oldest));
        assert!(warmup.hold(&newest));

        for i in 0..WARMUP_HISTORY_CAPACITY {
            warmup.record_history(&trade(&format!("trade-{i}"), 1_000, 1_000));
        }
        warmup.record_history(&trade("trade-last", 2_000, 2_000));

        assert_eq!(
            warmup.release(),
            vec![Released::Replay(oldest), Released::Skip(newest.ts_init)]
        );
    }
}
