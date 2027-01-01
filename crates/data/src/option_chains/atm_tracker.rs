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

//! Reactive ATM (at-the-money) price tracker for option chain subscriptions.
//!
//! ATM price is always derived from the exchange-provided forward price
//! embedded in each option greeks/ticker update.

use nautilus_core::correctness::CorrectnessResult;
use nautilus_model::{data::option_chain::OptionGreeks, types::Price};

/// Tracks the raw ATM price reactively from the forward price in option greeks.
///
/// Does not interact with cache - receives updates via handler callbacks.
/// Closest-strike resolution is delegated to `StrikeRange::resolve()`.
#[derive(Debug)]
pub struct AtmTracker {
    atm_price: Option<Price>,
    /// Precision used when converting forward prices from f64 to Price.
    forward_precision: u8,
}

impl AtmTracker {
    /// Creates a new [`AtmTracker`].
    pub fn new() -> Self {
        Self {
            atm_price: None,
            forward_precision: 2,
        }
    }

    /// Sets the precision used when converting forward prices from f64 to Price.
    pub fn set_forward_precision(&mut self, precision: u8) {
        self.forward_precision = precision;
    }

    /// Returns the current raw ATM price (if available).
    #[must_use]
    pub fn atm_price(&self) -> Option<Price> {
        self.atm_price
    }

    /// Sets the initial ATM price (e.g. from a forward price fetched via HTTP).
    ///
    /// This allows instant bootstrap without waiting for the first WebSocket tick.
    /// Subsequent live updates will overwrite this value normally.
    pub fn set_initial_price(&mut self, price: Price) {
        self.atm_price = Some(price);
    }

    /// Updates from an option greeks event.
    ///
    /// Extracts `underlying_price` from the greeks - the exchange-provided
    /// forward price for this expiry. Returns `true` if the ATM price was updated.
    pub fn update_from_option_greeks(&mut self, greeks: &OptionGreeks) -> bool {
        self.try_update_from_option_greeks(greeks).unwrap_or(false)
    }

    /// Updates from an option greeks event with correctness checking.
    ///
    /// # Errors
    ///
    /// Returns an error if the exchange-provided forward price is outside the
    /// representable [`Price`] range.
    pub fn try_update_from_option_greeks(
        &mut self,
        greeks: &OptionGreeks,
    ) -> CorrectnessResult<bool> {
        if let Some(fwd) = greeks.underlying_price {
            self.atm_price = Some(Price::new_checked(fwd, self.forward_precision)?);
            return Ok(true);
        }
        Ok(false)
    }
}

impl Default for AtmTracker {
    fn default() -> Self {
        Self::new()
    }
}
