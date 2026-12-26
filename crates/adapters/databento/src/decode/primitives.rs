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

use std::ffi::c_char;

use databento::dbn;
use nautilus_core::UnixNanos;
use nautilus_model::{
    enums::{
        AggressorSide, AssetClass, BookAction, ExerciseStyle, InstrumentClass, OptionKind,
        OrderSide, SettlementType,
    },
    identifiers::{InstrumentId, Symbol},
    types::{
        Currency, Price, Quantity,
        fixed::{FIXED_PRECISION, FIXED_PRECISION_STANDARD},
        price::{PRICE_UNDEF, decode_raw_price_i64},
    },
};
use ustr::Ustr;

#[must_use]
pub const fn parse_optional_bool(c: c_char) -> Option<bool> {
    match c.to_ne_bytes()[0] {
        b'Y' => Some(true),
        b'N' => Some(false),
        _ => None,
    }
}

#[must_use]
pub const fn parse_order_side(c: c_char) -> Option<OrderSide> {
    match c.to_ne_bytes()[0] {
        b'A' => Some(OrderSide::Sell),
        b'B' => Some(OrderSide::Buy),
        _ => None,
    }
}

#[must_use]
pub const fn parse_aggressor_side(c: c_char) -> AggressorSide {
    match c.to_ne_bytes()[0] {
        b'A' => AggressorSide::Sell,
        b'B' => AggressorSide::Buy,
        _ => AggressorSide::NoAggressor,
    }
}

/// Parses a Databento book action character into a `BookAction` enum.
///
/// # Errors
///
/// Returns an error if `c` is not a valid `BookAction` character.
pub fn parse_book_action(c: c_char) -> anyhow::Result<BookAction> {
    match char::from(c.to_ne_bytes()[0]) {
        'A' => Ok(BookAction::Add),
        'C' => Ok(BookAction::Delete),
        'M' => Ok(BookAction::Update),
        'R' => Ok(BookAction::Clear),
        // 'F' (Fill) and 'N' (None) are deliberately NOT book actions: fills
        // are attribution records whose book impact arrives as the explicit
        // Cancel/Modify of the same match event (`decode_mbo_msg` filters
        // them out before calling this).
        invalid => anyhow::bail!("Invalid `BookAction`, was '{invalid}'"),
    }
}

/// Parses a Databento option kind character into an `OptionKind` enum.
///
/// # Errors
///
/// Returns an error if `c` is not a valid `OptionKind` character.
pub fn parse_option_kind(c: c_char) -> anyhow::Result<OptionKind> {
    match char::from(c.to_ne_bytes()[0]) {
        'C' => Ok(OptionKind::Call),
        'P' => Ok(OptionKind::Put),
        invalid => anyhow::bail!("Invalid `OptionKind`, was '{invalid}'"),
    }
}

pub(super) fn parse_currency_or_usd_default(
    value: Result<&str, impl std::error::Error>,
) -> Currency {
    match value {
        Ok(value) if !value.is_empty() => Currency::try_from_str(value).unwrap_or_else(|| {
            log::warn!("Unknown currency code '{value}', defaulting to USD");
            Currency::USD()
        }),
        Ok(_) => Currency::USD(),
        Err(e) => {
            log::warn!("Error parsing currency: {e}");
            Currency::USD()
        }
    }
}

/// Derives asset and instrument classes from the first three characters of a CFI
/// (Classification of Financial Instruments) code.
///
/// Category `D` maps to debt and `E` maps to equity. A first attribute of `I` overrides the
/// asset class to index. Group `I` maps to futures. Unmapped classes are `None`.
/// Returns `(None, None)` if `value` has fewer than three characters.
#[must_use]
pub fn parse_cfi_iso10926(value: &str) -> (Option<AssetClass>, Option<InstrumentClass>) {
    let chars: Vec<char> = value.chars().collect();
    if chars.len() < 3 {
        return (None, None);
    }

    let cfi_category = chars[0];
    let cfi_group = chars[1];
    let cfi_attribute1 = chars[2];

    let mut asset_class = match cfi_category {
        'D' => Some(AssetClass::Debt),
        'E' => Some(AssetClass::Equity),
        'S' => None,
        _ => None,
    };

    let instrument_class = match cfi_group {
        'I' => Some(InstrumentClass::Future),
        _ => None,
    };

    if cfi_attribute1 == 'I' {
        asset_class = Some(AssetClass::Index);
    }

    (asset_class, instrument_class)
}

// ISO 10962 call and put codes carry the exercise style third and the delivery method fifth
pub(super) fn parse_cfi_option_terms(
    value: &str,
) -> (Option<ExerciseStyle>, Option<SettlementType>) {
    let code = value.as_bytes();

    if !matches!(code, [b'O', b'C' | b'P', ..]) {
        return (None, None);
    }

    let exercise_style = match code.get(2) {
        Some(b'A') => Some(ExerciseStyle::American),
        Some(b'E') => Some(ExerciseStyle::European),
        Some(b'B') => Some(ExerciseStyle::Bermudan),
        _ => None,
    };

    let settlement_type = match code.get(4) {
        Some(b'C') => Some(SettlementType::Cash),
        Some(b'P') => Some(SettlementType::Physical),
        _ => None,
    };

    (exercise_style, settlement_type)
}

pub(super) fn decode_underlying(underlying_str: &str, symbol: &Symbol) -> Ustr {
    if underlying_str.is_empty() {
        // Fall back to first whitespace-separated token from symbol
        symbol
            .as_str()
            .split_whitespace()
            .next()
            .map_or_else(|| symbol.inner(), Ustr::from)
    } else {
        Ustr::from(underlying_str)
    }
}

/// Parses a Databento status reason code into a human-readable string.
///
/// See: <https://databento.com/docs/schemas-and-data-formats/status#types-of-status-reasons>
///
/// # Errors
///
/// Returns an error if `value` is an invalid status reason code.
pub fn parse_status_reason(value: u16) -> anyhow::Result<Option<Ustr>> {
    let value_str = match value {
        0 => return Ok(None),
        1 => "Scheduled",
        2 => "Surveillance intervention",
        3 => "Market event",
        4 => "Instrument activation",
        5 => "Instrument expiration",
        6 => "Recovery in process",
        10 => "Regulatory",
        11 => "Administrative",
        12 => "Non-compliance",
        13 => "Filings not current",
        14 => "SEC trading suspension",
        15 => "New issue",
        16 => "Issue available",
        17 => "Issues reviewed",
        18 => "Filing requirements satisfied",
        30 => "News pending",
        31 => "News released",
        32 => "News and resumption times",
        33 => "News not forthcoming",
        40 => "Order imbalance",
        50 => "LULD pause",
        60 => "Operational",
        70 => "Additional information requested",
        80 => "Merger effective",
        90 => "ETF",
        100 => "Corporate action",
        110 => "New Security offering",
        120 => "Market wide halt level 1",
        121 => "Market wide halt level 2",
        122 => "Market wide halt level 3",
        123 => "Market wide halt carryover",
        124 => "Market wide halt resumption",
        130 => "Quotation not available",
        invalid => anyhow::bail!("Invalid `StatusMsg` reason, was '{invalid}'"),
    };

    Ok(Some(Ustr::from(value_str)))
}

/// Parses a Databento status trading event code into a human-readable string.
///
/// # Errors
///
/// Returns an error if `value` is an invalid status trading event code.
pub fn parse_status_trading_event(value: u16) -> anyhow::Result<Option<Ustr>> {
    let value_str = match value {
        0 => return Ok(None),
        1 => "No cancel",
        2 => "Change trading session",
        3 => "Implied matching on",
        4 => "Implied matching off",
        _ => anyhow::bail!("Invalid `StatusMsg` trading_event, was '{value}'"),
    };

    Ok(Some(Ustr::from(value_str)))
}

/// Decodes a price, returning an error if undefined.
///
/// Databento uses `i64::MAX` as a sentinel value for unset/null prices (see
/// [`UNDEF_PRICE`](https://docs.rs/dbn/latest/dbn/constant.UNDEF_PRICE.html)).
///
/// # Errors
///
/// Returns an error if `value` is undefined or cannot be represented exactly at `precision`.
#[inline(always)]
pub fn decode_price(value: i64, precision: u8, field_name: &str) -> anyhow::Result<Price> {
    if value == i64::MAX {
        anyhow::bail!("Missing required price for `{field_name}`")
    } else {
        decode_price_or_undef(value, precision)
            .map_err(|e| anyhow::anyhow!("Invalid price for `{field_name}`: {e}"))
    }
}

/// Decodes a price from the given optional value, expressed in units of 1e-9.
///
/// Databento uses `i64::MAX` as a sentinel value for unset/null prices (see
/// [`UNDEF_PRICE`](https://docs.rs/dbn/latest/dbn/constant.UNDEF_PRICE.html)).
///
/// # Errors
///
/// Returns an error if a defined value cannot be represented exactly at `precision`.
#[inline(always)]
pub fn decode_optional_price(value: i64, precision: u8) -> anyhow::Result<Option<Price>> {
    if value == i64::MAX {
        Ok(None)
    } else {
        decode_price_or_undef(value, precision).map(Some)
    }
}

#[inline(always)]
pub(super) fn decode_price_field(
    value: i64,
    precision: u8,
    instrument_id: InstrumentId,
    field_name: &str,
) -> anyhow::Result<Price> {
    decode_price_or_undef(value, precision)
        .map_err(|e| anyhow::anyhow!("Invalid `{field_name}` for {instrument_id}: {e}"))
}

/// Decodes a price, returning `PRICE_UNDEF` if the value is undefined.
///
/// This is used for market data where undefined prices should pass through
/// as `PRICE_UNDEF` rather than causing an error.
///
/// # Errors
///
/// Returns an error if a defined value cannot be represented exactly at `precision`.
#[inline(always)]
pub fn decode_price_or_undef(value: i64, precision: u8) -> anyhow::Result<Price> {
    if value == i64::MAX {
        Ok(Price::from_raw(PRICE_UNDEF, 0))
    } else {
        let raw = decode_raw_price_i64(value);

        // Extended precision uses a finer raw scale than decode_raw_price_i64
        let result = if precision > FIXED_PRECISION {
            Price::from_mantissa_exponent_checked(
                value,
                -(FIXED_PRECISION_STANDARD as i8),
                precision,
            )
        } else {
            Price::from_raw_checked(raw, precision)
        };

        result.map_err(|e| {
            let required = precision_from_raw(value);
            if required > precision
                && let Ok(price) = Price::from_raw_checked(raw, FIXED_PRECISION_STANDARD)
            {
                let price = price.to_string();
                let price = price.trim_end_matches('0').trim_end_matches('.');
                anyhow::anyhow!(
                    "Price {price} requires at least {required} decimal places, \
                     but resolved precision is {precision}; increase `price_precision` explicitly"
                )
            } else {
                anyhow::anyhow!("Invalid price raw {value} at precision {precision}: {e}")
            }
        })
    }
}

/// Computes the minimum decimal precision needed to represent a raw price value
/// expressed in units of 1e-9, by counting trailing decimal zeros.
///
/// For example, a raw value of `3_906_250` (representing 0.00390625) has 1 trailing
/// zero, so the precision is `9 - 1 = 8`.
#[inline(always)]
#[must_use]
pub fn precision_from_raw(value: i64) -> u8 {
    let mut v = value.unsigned_abs();
    if v == 0 {
        return 0;
    }

    let mut trailing = 0_u8;
    while trailing < 9 && v.is_multiple_of(10) {
        v /= 10;
        trailing += 1;
    }
    9 - trailing
}

/// Decodes a minimum price increment from the given value, expressed in units of 1e-9.
///
/// The precision is derived from the actual tick value to avoid truncation of
/// fractional tick sizes (e.g., treasury futures with 1/256 or 1/32 ticks).
/// The derived precision is floored at `precision` (typically the currency precision).
///
/// # Panics
///
/// Panics if `precision` exceeds the supported `Price` precision.
#[inline(always)]
#[must_use]
pub fn decode_price_increment(value: i64, precision: u8) -> Price {
    match value {
        0 | i64::MAX => {
            let exponent = i8::try_from(precision).expect("precision exceeded i8 range");
            Price::from_mantissa_exponent(1, -exponent, precision)
        }
        _ => {
            let derived = precision_from_raw(value).max(precision);
            Price::from_raw(decode_raw_price_i64(value), derived)
        }
    }
}

/// Decodes a quantity from the given value, expressed in standard whole-number units.
#[inline(always)]
#[must_use]
pub fn decode_quantity(value: u64) -> Quantity {
    quantity_from_whole(value)
}

/// Decodes a quantity from the given optional value, where `i64::MAX` indicates missing data.
///
/// # Errors
///
/// Returns an error if the quantity is negative.
#[inline(always)]
pub fn decode_optional_quantity(value: i64) -> anyhow::Result<Option<Quantity>> {
    match value {
        i64::MAX => Ok(None),
        value if value >= 0 => Ok(Some(quantity_from_whole(value as u64))),
        value => anyhow::bail!("Invalid negative quantity: {value}"),
    }
}

/// Decodes a timestamp, returning an error if undefined.
///
/// Databento uses `u64::MAX` as `UNDEF_TIMESTAMP` sentinel for null timestamps.
///
/// # Errors
///
/// Returns an error if `value` is `u64::MAX` (undefined).
#[inline(always)]
pub fn decode_timestamp(value: u64, field_name: &str) -> anyhow::Result<UnixNanos> {
    if value == dbn::UNDEF_TIMESTAMP {
        anyhow::bail!("Missing required timestamp for `{field_name}`")
    } else {
        Ok(UnixNanos::from(value))
    }
}

/// Decodes a timestamp from the given optional value.
///
/// Databento uses `u64::MAX` as `UNDEF_TIMESTAMP` sentinel for null timestamps.
#[inline(always)]
#[must_use]
pub fn decode_optional_timestamp(value: u64) -> Option<UnixNanos> {
    if value == dbn::UNDEF_TIMESTAMP {
        None
    } else {
        Some(UnixNanos::from(value))
    }
}

/// Decodes a multiplier from the given value, expressed in units of 1e-9.
/// Uses exact integer arithmetic to avoid precision loss in financial calculations.
///
/// # Errors
///
/// Returns an error if value is negative (invalid multiplier).
pub fn decode_multiplier(value: i64) -> anyhow::Result<Quantity> {
    const SCALE: u64 = 1_000_000_000;

    match value {
        0 | i64::MAX => Ok(quantity_from_whole(1)),
        v if v < 0 => anyhow::bail!("Invalid negative multiplier: {v}"),
        v => {
            let mantissa = v as u64;
            let mut frac_part = mantissa % SCALE;
            let mut precision = 9_u8;
            while precision > 0 && frac_part.is_multiple_of(10) {
                frac_part /= 10;
                precision -= 1;
            }

            Ok(Quantity::from_mantissa_exponent_checked(
                mantissa, -9, precision,
            )?)
        }
    }
}

/// Decodes a lot size from the given value, expressed in standard whole-number units.
///
/// # Panics
///
/// Panics if `value` is negative.
#[inline(always)]
#[must_use]
pub fn decode_lot_size(value: i32) -> Quantity {
    match value {
        0 | i32::MAX => quantity_from_whole(1),
        value => {
            assert!(value >= 0, "Invalid negative lot size: {value}");
            quantity_from_whole(value as u64)
        }
    }
}

#[inline(always)]
#[must_use]
fn quantity_from_whole(value: u64) -> Quantity {
    Quantity::from_mantissa_exponent(value, 0, 0)
}
