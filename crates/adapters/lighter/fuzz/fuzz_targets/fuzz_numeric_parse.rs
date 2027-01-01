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

#![no_main]

//! Fuzz Lighter numeric, tick, decimal, and timestamp parsers.

use std::str::FromStr;

use nautilus_core::datetime::{
    NANOSECONDS_IN_MICROSECOND, NANOSECONDS_IN_MILLISECOND, NANOSECONDS_IN_SECOND,
};
use nautilus_lighter::common::parse::{
    MAX_DECIMALS, funding_rate_from_percent, parse_micros_to_nanos, parse_millis_to_nanos,
    parse_optional_millis_to_nanos, parse_price, parse_price_from_ticks, parse_quantity,
    parse_quantity_from_ticks, parse_secs_to_nanos, price_from_decimal, quantity_from_decimal,
};
use nautilus_live::fuzz::fuzz_target;
use rust_decimal::Decimal;

const HEADER_BYTES: usize = 27;
const MAX_DECIMAL_SCALE: u32 = 28;
const MAX_TEXT_BYTES: usize = 256;

fuzz_target!(|data: &[u8]| {
    if data.len() < HEADER_BYTES {
        return;
    }

    let decimals = data[0];
    let scale = u32::from(data[1]) % (MAX_DECIMAL_SCALE + 1);
    let price_ticks = u32::from_le_bytes(data[2..6].try_into().unwrap());
    let qty_ticks = i64::from_le_bytes(data[6..14].try_into().unwrap());
    let lo = u32::from_le_bytes(data[14..18].try_into().unwrap());
    let mid = u32::from_le_bytes(data[18..22].try_into().unwrap());
    let hi = u32::from_le_bytes(data[22..26].try_into().unwrap());
    let negative = (data[26] & 1) != 0;
    let ts_u64 = qty_ticks as u64;
    let ts_i64 = qty_ticks;

    let price_res = parse_price_from_ticks(price_ticks, decimals);
    if decimals > MAX_DECIMALS {
        assert!(price_res.is_err());
    } else {
        let price = price_res.expect("valid tick price must succeed");
        assert_eq!(price.precision, decimals);
        assert_eq!(
            price.as_decimal(),
            Decimal::new(i64::from(price_ticks), u32::from(decimals)),
        );
    }

    let qty_res = parse_quantity_from_ticks(qty_ticks, decimals);
    if decimals > MAX_DECIMALS || qty_ticks < 0 {
        assert!(qty_res.is_err());
    } else if let Ok(qty) = qty_res {
        assert_eq!(qty.precision, decimals);
        assert_eq!(
            qty.as_decimal(),
            Decimal::new(qty_ticks, u32::from(decimals))
        );
    }

    let dec = Decimal::from_parts(lo, mid, hi, negative, scale);

    let dec_price = price_from_decimal(dec, decimals);
    if decimals > MAX_DECIMALS {
        assert!(dec_price.is_err());
    } else if let Ok(price) = dec_price {
        assert_eq!(price.precision, decimals);
    }

    let dec_qty = quantity_from_decimal(dec, decimals);
    if decimals > MAX_DECIMALS || dec.is_sign_negative() {
        assert!(dec_qty.is_err());
    } else if let Ok(qty) = dec_qty {
        assert_eq!(qty.precision, decimals);
    }

    let funding = funding_rate_from_percent(dec);
    if dec.is_zero() {
        assert!(funding.is_zero());
    } else if dec.is_sign_positive() {
        assert!(funding >= Decimal::ZERO);
    } else {
        assert!(funding <= Decimal::ZERO);
    }

    match ts_u64.checked_mul(NANOSECONDS_IN_MILLISECOND) {
        Some(expected) => assert_eq!(parse_millis_to_nanos(ts_u64).unwrap().as_u64(), expected),
        None => assert!(parse_millis_to_nanos(ts_u64).is_err()),
    }

    match ts_u64.checked_mul(NANOSECONDS_IN_MICROSECOND) {
        Some(expected) => assert_eq!(parse_micros_to_nanos(ts_u64).unwrap().as_u64(), expected),
        None => assert!(parse_micros_to_nanos(ts_u64).is_err()),
    }

    match ts_u64.checked_mul(NANOSECONDS_IN_SECOND) {
        Some(expected) => assert_eq!(parse_secs_to_nanos(ts_u64).unwrap().as_u64(), expected),
        None => assert!(parse_secs_to_nanos(ts_u64).is_err()),
    }

    let opt_nanos = parse_optional_millis_to_nanos(ts_i64);
    if ts_i64 < 0 {
        assert!(matches!(opt_nanos, Ok(None)));
    } else {
        match (ts_i64 as u64).checked_mul(NANOSECONDS_IN_MILLISECOND) {
            Some(expected) => assert_eq!(opt_nanos.unwrap().unwrap().as_u64(), expected),
            None => assert!(opt_nanos.is_err()),
        }
    }

    let tail = &data[HEADER_BYTES..data.len().min(HEADER_BYTES + MAX_TEXT_BYTES)];
    if let Ok(text) = std::str::from_utf8(tail) {
        let p_str = parse_price(text, decimals);
        let q_str = parse_quantity(text, decimals);

        if decimals > MAX_DECIMALS {
            assert!(p_str.is_err());
            assert!(q_str.is_err());
        } else if let Ok(parsed_dec) = Decimal::from_str(text) {
            assert_eq!(
                p_str.is_ok(),
                price_from_decimal(parsed_dec, decimals).is_ok()
            );
            assert_eq!(
                q_str.is_ok(),
                quantity_from_decimal(parsed_dec, decimals).is_ok()
            );
        } else {
            assert!(p_str.is_err());
            assert!(q_str.is_err());
        }
    }
});
