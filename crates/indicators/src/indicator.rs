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

//! A common `Indicator` trait.

use std::fmt::Debug;

use nautilus_model::{
    data::{Bar, OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick},
    orderbook::OrderBook,
};

const IMPL_ERR: &str = "is not implemented for";

#[allow(unused_variables)]
pub trait Indicator {
    fn name(&self) -> String;

    fn has_inputs(&self) -> bool;

    fn initialized(&self) -> bool;

    fn handle_delta(&mut self, delta: &OrderBookDelta) {
        panic!("`handle_delta` {IMPL_ERR} `{}`", self.name());
    }

    fn handle_deltas(&mut self, deltas: &OrderBookDeltas) {
        panic!("`handle_deltas` {IMPL_ERR} `{}`", self.name());
    }

    fn handle_depth(&mut self, depth: &OrderBookDepth) {
        panic!("`handle_depth` {IMPL_ERR} `{}`", self.name());
    }

    fn handle_book(&mut self, book: &OrderBook) {
        panic!("`handle_book_mbo` {IMPL_ERR} `{}`", self.name());
    }

    /// Updates the indicator with the given quote tick.
    ///
    /// # Errors
    ///
    /// Returns an error if the configured price type cannot be extracted from the quote
    /// or its precision exceeds the indicator's float precision limit.
    fn handle_quote(&mut self, quote: &QuoteTick) -> anyhow::Result<()> {
        anyhow::bail!("`handle_quote_tick` {IMPL_ERR} `{}`", self.name());
    }

    fn handle_trade(&mut self, trade: &TradeTick) {
        panic!("`handle_trade_tick` {IMPL_ERR} `{}`", self.name());
    }

    fn handle_bar(&mut self, bar: &Bar) {
        panic!("`handle_bar` {IMPL_ERR} `{}`", self.name());
    }

    fn reset(&mut self);
}

pub trait MovingAverage: Indicator {
    fn value(&self) -> f64;
    fn count(&self) -> usize;
    fn update_raw(&mut self, value: f64);
}

impl Debug for dyn Indicator + Send {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        // Implement custom formatting for the Indicator trait object
        write!(f, "Indicator {{ ... }}")
    }
}

impl Debug for dyn MovingAverage + Send {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        // Implement custom formatting for the Indicator trait object
        write!(f, "MovingAverage()")
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::types::fixed::{
        FIXED_PRECISION, MAX_FLOAT_PRECISION, check_fixed_precision,
    };
    use rstest::rstest;

    use super::Indicator;
    use crate::{momentum::aroon::AroonOscillator, stubs::*};

    #[rstest]
    #[case(indicator_ama_10())]
    #[case(indicator_dema_10())]
    #[case(indicator_ema_10())]
    #[case(indicator_hma_10())]
    #[case(indicator_rma_10())]
    #[case(indicator_sma_10())]
    #[case(indicator_vidya_10())]
    #[case(indicator_wma_10())]
    #[case(indicator_zscore_10())]
    #[case(AroonOscillator::new(10))]
    #[case(bb_10())]
    #[case(macd_10())]
    #[case(rsi_10())]
    #[case(efficiency_ratio_10())]
    #[case(spread_analyzer_10())]
    fn test_quote_price_precision(
        #[case] mut indicator: impl Indicator,
        #[values(17, 18)] precision: u8,
    ) {
        let precision = if check_fixed_precision(precision).is_ok() {
            precision
        } else {
            FIXED_PRECISION
        };

        let width = usize::from(precision);
        let quote = stub_quote(&format!("1.{:0width$}", 1), &format!("3.{:0width$}", 3));
        let result = indicator.handle_quote(&quote);

        if precision > MAX_FLOAT_PRECISION {
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("Fixed-point precision {precision} exceeds maximum float precision 16")
            );
            assert!(!indicator.has_inputs());
            assert!(!indicator.initialized());
        } else {
            result.unwrap();
            assert!(indicator.has_inputs());
        }
    }
}
