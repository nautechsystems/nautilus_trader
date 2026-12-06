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

//! Shared primitives and utilities for the Kraken adapter.

use ahash::AHashMap;
use nautilus_model::{
    identifiers::{InstrumentId, Symbol},
    instruments::InstrumentAny,
};

pub mod consts;
pub mod credential;
pub mod enums;
pub mod models;
pub mod order_params;
pub mod parse;
pub mod urls;

pub(crate) mod serialization;

/// Looks up a Kraken instrument from a preloaded map snapshot by raw exchange symbol.
///
/// Returns `None` if `raw_symbol` is not a valid symbol (empty or whitespace-only) or is absent
/// from `instruments`.
pub(crate) fn lookup_instrument_in_snapshot<'a>(
    instruments: &'a AHashMap<InstrumentId, InstrumentAny>,
    raw_symbol: &str,
) -> Option<&'a InstrumentAny> {
    let symbol = Symbol::new_checked(raw_symbol).ok()?;
    let instrument_id = InstrumentId::new(symbol, *consts::KRAKEN_VENUE);
    instruments.get(&instrument_id)
}

#[cfg(test)]
mod tests {
    use nautilus_core::UnixNanos;
    use nautilus_model::{
        instruments::{Instrument, currency_pair::CurrencyPair},
        types::{Currency, Price, Quantity},
    };
    use rstest::rstest;

    use super::*;

    fn test_instruments() -> AHashMap<InstrumentId, InstrumentAny> {
        let instrument = InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(InstrumentId::new(
                    Symbol::new("BTC/USD"),
                    *consts::KRAKEN_VENUE,
                ))
                .raw_symbol(Symbol::new("BTC/USD"))
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USD())
                .price_precision(1)
                .size_precision(8)
                .price_increment(Price::from("0.1"))
                .size_increment(Quantity::from("0.00000001"))
                .ts_event(UnixNanos::default())
                .ts_init(UnixNanos::default())
                .build()
                .unwrap(),
        );
        let mut map = AHashMap::new();
        map.insert(instrument.id(), instrument);
        map
    }

    #[rstest]
    fn test_lookup_instrument_in_snapshot_finds_valid_symbol() {
        let instruments = test_instruments();
        let found = lookup_instrument_in_snapshot(&instruments, "BTC/USD");
        assert!(found.is_some());
    }

    #[rstest]
    #[case::empty("")]
    #[case::whitespace("   ")]
    #[case::unknown("ETH/USD")]
    fn test_lookup_instrument_in_snapshot_returns_none_without_panic(#[case] raw_symbol: &str) {
        let instruments = test_instruments();
        assert!(lookup_instrument_in_snapshot(&instruments, raw_symbol).is_none());
    }
}
