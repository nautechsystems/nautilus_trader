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

use std::{
    collections::hash_map::DefaultHasher,
    ffi::c_char,
    hash::{Hash, Hasher},
};

use nautilus_core::{UnixNanos, ffi::string::str_to_cstr};

use crate::{
    data::QuoteTick,
    identifiers::InstrumentId,
    types::{Price, Quantity},
};

#[unsafe(no_mangle)]
#[cfg_attr(feature = "high-precision", allow(improper_ctypes_definitions))]
pub extern "C" fn quote_tick_new(
    instrument_id: InstrumentId,
    bid_price: Price,
    ask_price: Price,
    bid_size: Quantity,
    ask_size: Quantity,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> QuoteTick {
    QuoteTick::new(
        instrument_id,
        bid_price,
        ask_price,
        bid_size,
        ask_size,
        ts_event,
        ts_init,
    )
}

#[unsafe(no_mangle)]
pub extern "C" fn quote_tick_eq(lhs: &QuoteTick, rhs: &QuoteTick) -> u8 {
    u8::from(lhs == rhs)
}

#[unsafe(no_mangle)]
pub extern "C" fn quote_tick_hash(delta: &QuoteTick) -> u64 {
    let mut hasher = DefaultHasher::new();
    delta.hash(&mut hasher);
    hasher.finish()
}

/// Returns a [`QuoteTick`] as a C string pointer.
#[unsafe(no_mangle)]
pub extern "C" fn quote_tick_to_cstr(quote: &QuoteTick) -> *const c_char {
    str_to_cstr(&quote.to_string())
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_quote_tick_eq_returns_one_for_equal_and_zero_for_different_quotes() {
        let base = QuoteTick::new(
            InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            Price::from("100.00"),
            Price::from("100.50"),
            Quantity::from("1.00"),
            Quantity::from("2.00"),
            UnixNanos::from(1),
            UnixNanos::from(2),
        );

        assert_eq!(quote_tick_eq(&base, &base), 1);

        let variants = [
            QuoteTick::new(
                InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                base.bid_price,
                base.ask_price,
                base.bid_size,
                base.ask_size,
                base.ts_event,
                base.ts_init,
            ),
            QuoteTick::new(
                InstrumentId::from("ETHUSDT-PERP.BYBIT"),
                base.bid_price,
                base.ask_price,
                base.bid_size,
                base.ask_size,
                base.ts_event,
                base.ts_init,
            ),
            QuoteTick::new(
                base.instrument_id,
                Price::from("99.00"),
                base.ask_price,
                base.bid_size,
                base.ask_size,
                base.ts_event,
                base.ts_init,
            ),
            QuoteTick::new(
                base.instrument_id,
                base.bid_price,
                Price::from("101.00"),
                base.bid_size,
                base.ask_size,
                base.ts_event,
                base.ts_init,
            ),
            QuoteTick::new(
                base.instrument_id,
                base.bid_price,
                base.ask_price,
                Quantity::from("3.00"),
                base.ask_size,
                base.ts_event,
                base.ts_init,
            ),
            QuoteTick::new(
                base.instrument_id,
                base.bid_price,
                base.ask_price,
                base.bid_size,
                Quantity::from("4.00"),
                base.ts_event,
                base.ts_init,
            ),
            QuoteTick::new(
                base.instrument_id,
                base.bid_price,
                base.ask_price,
                base.bid_size,
                base.ask_size,
                UnixNanos::from(10),
                base.ts_init,
            ),
            QuoteTick::new(
                base.instrument_id,
                base.bid_price,
                base.ask_price,
                base.bid_size,
                base.ask_size,
                base.ts_event,
                UnixNanos::from(20),
            ),
        ];

        for other in &variants {
            assert_eq!(quote_tick_eq(&base, other), 0);
        }
    }
}
