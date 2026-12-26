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

use std::{
    ffi::c_char,
    path::{Path, PathBuf},
    str::FromStr,
};

use databento::dbn::{
    self,
    decode::{DecodeStream, dbn::Decoder},
};
use fallible_streaming_iterator::FallibleStreamingIterator;
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::{BarType, Data, OrderBookDelta},
    enums::{
        AggressorSide, AssetClass, BookAction, ExerciseStyle, InstrumentClass, MarketStatusAction,
        OptionKind, OrderSide, SettlementType,
    },
    identifiers::{InstrumentId, TradeId},
    instruments::{Instrument, InstrumentAny},
    types::{
        Currency, Price, Quantity,
        fixed::{FIXED_PRECISION, FIXED_PRECISION_STANDARD, check_fixed_precision},
        price::{PRICE_UNDEF, decode_raw_price_i64},
    },
};
use rstest::*;
use ustr::Ustr;

use super::{
    market_data::{
        BAR_CLOSE_ADJUSTMENT_1D, BAR_CLOSE_ADJUSTMENT_1H, BAR_CLOSE_ADJUSTMENT_1M,
        BAR_CLOSE_ADJUSTMENT_1S, derive_cmbp_trade_id, is_trade_msg,
    },
    primitives::{parse_cfi_option_terms, parse_currency_or_usd_default},
    *,
};
use crate::enums::{DatabentoStatisticType, DatabentoStatisticUpdateAction};

fn test_data_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("test_data")
}

fn cstr<const N: usize>(value: &str) -> [c_char; N] {
    let mut result = [0 as c_char; N];
    for (index, byte) in value.bytes().take(N - 1).enumerate() {
        result[index] = byte as c_char;
    }
    result
}

fn quantity(value: u64) -> Quantity {
    Quantity::from_mantissa_exponent(value, 0, 0)
}

fn quantity_from_str(value: &str) -> Quantity {
    Quantity::from_str(value).expect("valid quantity literal")
}

#[rstest]
#[case(b'Y' as c_char, Some(true))]
#[case(b'N' as c_char, Some(false))]
#[case(b'X' as c_char, None)]
fn test_parse_optional_bool(#[case] input: c_char, #[case] expected: Option<bool>) {
    assert_eq!(parse_optional_bool(input), expected);
}

#[rstest]
#[case(b'A' as c_char, Some(OrderSide::Sell))]
#[case(b'B' as c_char, Some(OrderSide::Buy))]
#[case(b'X' as c_char, None)]
fn test_parse_order_side(#[case] input: c_char, #[case] expected: Option<OrderSide>) {
    assert_eq!(parse_order_side(input), expected);
}

#[rstest]
#[case(b'A' as c_char, AggressorSide::Sell)]
#[case(b'B' as c_char, AggressorSide::Buy)]
#[case(b'X' as c_char, AggressorSide::NoAggressor)]
fn test_parse_aggressor_side(#[case] input: c_char, #[case] expected: AggressorSide) {
    assert_eq!(parse_aggressor_side(input), expected);
}

#[rstest]
#[case(b'T' as c_char, true)]
#[case(b'A' as c_char, false)]
#[case(b'C' as c_char, false)]
#[case(b'F' as c_char, false)]
#[case(b'M' as c_char, false)]
#[case(b'R' as c_char, false)]
fn test_is_trade_msg(#[case] action: c_char, #[case] expected: bool) {
    assert_eq!(is_trade_msg(action), expected);
}

#[rstest]
fn test_derive_cmbp_trade_id_is_deterministic() {
    let instrument_id = InstrumentId::from("ES.c.0.GLBX");
    let first = derive_cmbp_trade_id(instrument_id, 1, 2, 100, 5, b'B' as c_char);
    let second = derive_cmbp_trade_id(instrument_id, 1, 2, 100, 5, b'B' as c_char);
    assert_eq!(first, second);
}

#[rstest]
fn test_derive_cmbp_trade_id_format_is_16_hex_chars() {
    let instrument_id = InstrumentId::from("ES.c.0.GLBX");
    let trade_id = derive_cmbp_trade_id(instrument_id, 0, 0, 0, 0, b'B' as c_char);
    let value = trade_id.as_str();
    assert_eq!(value.len(), 16);
    assert!(
        value
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_uppercase())
    );
}

#[rstest]
fn test_derive_cmbp_trade_id_value_is_stable() {
    let instrument_id = InstrumentId::from("ES.c.0.GLBX");
    let trade_id = derive_cmbp_trade_id(instrument_id, 1, 2, 100, 5, b'B' as c_char);

    assert_eq!(trade_id.as_str(), "de34b4ff8c6f2fcb");
}

#[rstest]
#[case::ts_event_changed(
    derive_cmbp_trade_id(InstrumentId::from("ES.c.0.GLBX"), 2, 2, 100, 5, b'B' as c_char),
)]
#[case::ts_recv_changed(
    derive_cmbp_trade_id(InstrumentId::from("ES.c.0.GLBX"), 1, 3, 100, 5, b'B' as c_char),
)]
#[case::price_changed(
    derive_cmbp_trade_id(InstrumentId::from("ES.c.0.GLBX"), 1, 2, 101, 5, b'B' as c_char),
)]
#[case::size_changed(
    derive_cmbp_trade_id(InstrumentId::from("ES.c.0.GLBX"), 1, 2, 100, 6, b'B' as c_char),
)]
#[case::side_changed(
    derive_cmbp_trade_id(InstrumentId::from("ES.c.0.GLBX"), 1, 2, 100, 5, b'A' as c_char),
)]
#[case::instrument_changed(
    derive_cmbp_trade_id(InstrumentId::from("NQ.c.0.GLBX"), 1, 2, 100, 5, b'B' as c_char),
)]
fn test_derive_cmbp_trade_id_each_field_affects_output(#[case] altered: TradeId) {
    let baseline = derive_cmbp_trade_id(
        InstrumentId::from("ES.c.0.GLBX"),
        1,
        2,
        100,
        5,
        b'B' as c_char,
    );
    assert_ne!(baseline, altered);
}

#[rstest]
fn test_derive_cmbp_trade_id_field_delimiter_prevents_collision() {
    let instrument_id = InstrumentId::from("ES.c.0.GLBX");
    // If fields were concatenated without delimiters, these two triples
    // would produce the same input stream.
    let a = derive_cmbp_trade_id(instrument_id, 0x100, 0, 0, 0, b'B' as c_char);
    let b = derive_cmbp_trade_id(instrument_id, 0, 0x100, 0, 0, b'B' as c_char);
    assert_ne!(a, b);
}

mod cmbp_trade_id_property_tests {
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;

    proptest! {
        #[rstest]
        fn prop_derive_cmbp_trade_id_is_stable_for_same_inputs(
            ts_event in any::<u64>(),
            ts_recv in any::<u64>(),
            price in any::<i64>(),
            size in any::<u32>(),
            side_byte in 0_u8..128,
        ) {
            let instrument_id = InstrumentId::from("ES.c.0.GLBX");
            let side = side_byte as c_char;

            let first = derive_cmbp_trade_id(
                instrument_id, ts_event, ts_recv, price, size, side,
            );
            let second = derive_cmbp_trade_id(
                instrument_id, ts_event, ts_recv, price, size, side,
            );
            prop_assert_eq!(first, second);
        }

        #[rstest]
        fn prop_derive_cmbp_trade_id_output_is_16_hex_chars(
            ts_event in any::<u64>(),
            ts_recv in any::<u64>(),
            price in any::<i64>(),
            size in any::<u32>(),
            side_byte in 0_u8..128,
        ) {
            let instrument_id = InstrumentId::from("ES.c.0.GLBX");
            let side = side_byte as c_char;
            let id = derive_cmbp_trade_id(
                instrument_id, ts_event, ts_recv, price, size, side,
            );
            let value = id.as_str();
            prop_assert_eq!(value.len(), 16);
            prop_assert!(value.chars().all(|c| c.is_ascii_hexdigit() && !c.is_uppercase()));
        }
    }
}

#[rstest]
#[case(b'A' as c_char, Ok(BookAction::Add))]
#[case(b'C' as c_char, Ok(BookAction::Delete))]
#[case(b'F' as c_char, Err("Invalid `BookAction`, was 'F'"))]
#[case(b'M' as c_char, Ok(BookAction::Update))]
#[case(b'R' as c_char, Ok(BookAction::Clear))]
#[case(b'X' as c_char, Err("Invalid `BookAction`, was 'X'"))]
fn test_parse_book_action(#[case] input: c_char, #[case] expected: Result<BookAction, &str>) {
    match parse_book_action(input) {
        Ok(action) => assert_eq!(Ok(action), expected),
        Err(e) => assert_eq!(Err(e.to_string().as_str()), expected),
    }
}

#[rstest]
#[case(b'C' as c_char, Ok(OptionKind::Call))]
#[case(b'P' as c_char, Ok(OptionKind::Put))]
#[case(b'X' as c_char, Err("Invalid `OptionKind`, was 'X'"))]
fn test_parse_option_kind(#[case] input: c_char, #[case] expected: Result<OptionKind, &str>) {
    match parse_option_kind(input) {
        Ok(kind) => assert_eq!(Ok(kind), expected),
        Err(e) => assert_eq!(Err(e.to_string().as_str()), expected),
    }
}

#[rstest]
#[case(Ok("USD"), Currency::USD())]
#[case(Ok("EUR"), Currency::try_from_str("EUR").unwrap())]
#[case(Ok(""), Currency::USD())]
#[case(Err("Error"), Currency::USD())]
fn test_parse_currency_or_usd_default(
    #[case] input: Result<&str, &'static str>, // Using `&'static str` for errors
    #[case] expected: Currency,
) {
    let actual = parse_currency_or_usd_default(input.map_err(std::io::Error::other));
    assert_eq!(actual, expected);
}

#[rstest]
#[case("DII", (Some(AssetClass::Index), Some(InstrumentClass::Future)))]
#[case("EII", (Some(AssetClass::Index), Some(InstrumentClass::Future)))]
#[case("EIA", (Some(AssetClass::Equity), Some(InstrumentClass::Future)))]
#[case("DBFXNI", (Some(AssetClass::Debt), None))]
#[case("XXX", (None, None))]
#[case("DI", (None, None))]
#[case("D", (None, None))]
#[case("", (None, None))]
fn test_parse_cfi_iso10926(
    #[case] input: &str,
    #[case] expected: (Option<AssetClass>, Option<InstrumentClass>),
) {
    let result = parse_cfi_iso10926(input);
    assert_eq!(result, expected);
}

#[rstest]
#[case("OCAFPS", (Some(ExerciseStyle::American), Some(SettlementType::Physical)))]
#[case("OPEICS", (Some(ExerciseStyle::European), Some(SettlementType::Cash)))]
#[case("OCBSCS", (Some(ExerciseStyle::Bermudan), Some(SettlementType::Cash)))]
#[case("OPAXPS", (Some(ExerciseStyle::American), Some(SettlementType::Physical)))]
#[case("OCEFNS", (Some(ExerciseStyle::European), None))]
#[case("OCXFCS", (None, Some(SettlementType::Cash)))]
#[case("OPA", (Some(ExerciseStyle::American), None))]
#[case("OCXXXX", (None, None))]
#[case("OC", (None, None))]
#[case("OMEFCS", (None, None))]
#[case("FFIXSX", (None, None))]
#[case("", (None, None))]
fn test_parse_cfi_option_terms(
    #[case] input: &str,
    #[case] expected: (Option<ExerciseStyle>, Option<SettlementType>),
) {
    let result = parse_cfi_option_terms(input);
    assert_eq!(result, expected);
}

#[rstest]
#[case(0, 2, Price::from_raw(0, 2))]
#[case(
    1_000_000_000,
    2,
    Price::from_raw(decode_raw_price_i64(1_000_000_000), 2)
)]
fn test_decode_price(#[case] value: i64, #[case] precision: u8, #[case] expected: Price) {
    let actual = decode_price(value, precision, "test_field").unwrap();
    assert_eq!(actual, expected);
}

#[rstest]
fn test_decode_price_undefined_errors() {
    let result = decode_price(i64::MAX, 2, "strike_price");
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("strike_price"));
}

#[rstest]
#[case(96_062_500_000, "96.0625", 4)]
#[case(1_083_450_000, "1.08345", 5)]
#[case(-1_083_450_000, "-1.08345", 5)]
fn test_price_decoders_reject_insufficient_precision(
    #[case] raw: i64,
    #[case] value: &str,
    #[case] required_precision: u8,
) {
    let expected = format!(
        "Price {value} requires at least {required_precision} decimal places, \
         but resolved precision is 2; increase `price_precision` explicitly"
    );
    let required = decode_price(raw, 2, "price").unwrap_err();
    let optional = decode_optional_price(raw, 2).unwrap_err();
    let sentinel = decode_price_or_undef(raw, 2).unwrap_err();

    assert_eq!(
        required.to_string(),
        format!("Invalid price for `price`: {expected}")
    );
    assert_eq!(optional.to_string(), expected);
    assert_eq!(sentinel.to_string(), expected);
}

#[rstest]
#[case(17)]
#[case(18)]
#[case(19)]
fn test_price_decoder_preserves_value_at_extended_precision(#[case] precision: u8) {
    let result = decode_price_or_undef(1_083_450_000, precision);

    if let Err(expected) = check_fixed_precision(precision) {
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Invalid price raw 1083450000 at precision {precision}: {expected}")
        );
    } else {
        let price = result.unwrap();
        assert_eq!(price.as_decimal(), "1.08345".parse().unwrap());
        assert_eq!(price.precision, precision);
    }
}

#[rstest]
fn test_price_decoding_distinguishes_range_and_precision_errors() {
    let raw = i64::MAX - 1;
    let error = decode_price_or_undef(raw, 2).unwrap_err();
    let expected = if FIXED_PRECISION == FIXED_PRECISION_STANDARD {
        let expected = Price::from_raw_checked(decode_raw_price_i64(raw), 2).unwrap_err();
        format!("Invalid price raw {raw} at precision 2: {expected}")
    } else {
        "Price 9223372036.854775806 requires at least 9 decimal places, \
         but resolved precision is 2; increase `price_precision` explicitly"
            .to_string()
    };

    assert_eq!(error.to_string(), expected);
}

#[rstest]
fn test_mbo_rejects_insufficient_precision() {
    let path = test_data_path().join("test_data.mbo.dbn.zst");
    let mut decoder = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::MboMsg>();
    let mut msg = decoder.next().unwrap().unwrap().clone();
    msg.action = b'A' as c_char;
    msg.side = b'B' as c_char;
    msg.price = 1_083_450_000;
    msg.size = 7;
    let instrument_id = InstrumentId::from("6EH6.GLBX");

    let error = decode_mbo_msg(&msg, instrument_id, 2, None, false).unwrap_err();
    let (delta, trade) = decode_mbo_msg(&msg, instrument_id, 5, None, false).unwrap();
    let price = delta.unwrap().order.price;

    assert_eq!(
        error.to_string(),
        "Invalid `price` for 6EH6.GLBX: Price 1.08345 requires at least 5 decimal places, \
         but resolved precision is 2; increase `price_precision` explicitly"
    );
    assert_eq!(price.raw(), Price::from("1.08345").raw());
    assert_eq!(price.precision, 5);
    assert_eq!(trade, None);
}

#[rstest]
fn test_mbp1_rejects_insufficient_precision_without_promoting_prices() {
    let path = test_data_path().join("test_data.mbp-1.dbn.zst");
    let mut decoder = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::Mbp1Msg>();
    let mut msg = decoder.next().unwrap().unwrap().clone();
    msg.levels[0].bid_px = 1_083_400_000;
    msg.levels[0].ask_px = 1_083_450_000;
    let instrument_id = InstrumentId::from("6EH6.GLBX");

    let error = decode_mbp1_msg(&msg, instrument_id, 2, None, false).unwrap_err();
    let (quote, trade) = decode_mbp1_msg(&msg, instrument_id, 5, None, false).unwrap();
    let quote = quote.unwrap();

    assert_eq!(
        error.to_string(),
        "Invalid `bid_px` for 6EH6.GLBX: Price 1.0834 requires at least 4 decimal places, \
         but resolved precision is 2; increase `price_precision` explicitly"
    );
    assert_eq!(quote.bid_price.raw(), Price::from("1.08340").raw());
    assert_eq!(quote.ask_price.raw(), Price::from("1.08345").raw());
    assert_eq!(quote.bid_price.precision, 5);
    assert_eq!(quote.ask_price.precision, 5);
    assert_eq!(trade, None);
}

#[rstest]
#[case(0, 0)]
#[case(1, 9)] // 0.000000001 needs 9 decimal places
#[case(10, 8)] // 0.00000001 needs 8
#[case(3_906_250, 8)] // ZT: 1/256 = 0.00390625
#[case(7_812_500, 7)] // ZF: 1/128 = 0.0078125
#[case(15_625_000, 6)] // ZN: 1/64 = 0.015625
#[case(31_250_000, 5)] // ZB: 1/32 = 0.03125
#[case(250_000_000, 2)] // ES: 0.25
#[case(1_000_000_000, 0)] // 1.0
#[case(10_000_000_000, 0)] // 10.0
fn test_precision_from_raw(#[case] value: i64, #[case] expected: u8) {
    assert_eq!(precision_from_raw(value), expected);
}

#[rstest]
#[case(0, 0, Price::from_mantissa_exponent(1, 0, 0))] // Default for 0 at whole precision
#[case(0, 2, Price::from_mantissa_exponent(1, -2, 2))] // Default for 0
#[case(i64::MAX, 2, Price::from_mantissa_exponent(1, -2, 2))] // Default for i64::MAX
#[case(i64::MAX, 6, Price::from_mantissa_exponent(1, -6, 6))] // Default preserves precision
#[case(
    10_000_000_000,
    2,
    Price::from_raw(decode_raw_price_i64(10_000_000_000), 2)
)] // 10.0: derived=0, max(0,2)=2
#[case(3_906_250, 2, Price::from_raw(decode_raw_price_i64(3_906_250), 8))] // ZT 1/256: derived=8, max(8,2)=8
#[case(7_812_500, 2, Price::from_raw(decode_raw_price_i64(7_812_500), 7))] // ZF 1/128: derived=7, max(7,2)=7
#[case(15_625_000, 2, Price::from_raw(decode_raw_price_i64(15_625_000), 6))] // ZN 1/64: derived=6, max(6,2)=6
#[case(31_250_000, 2, Price::from_raw(decode_raw_price_i64(31_250_000), 5))] // ZB 1/32: derived=5, max(5,2)=5
#[case(250_000_000, 2, Price::from_raw(decode_raw_price_i64(250_000_000), 2))] // ES 0.25: derived=2, max(2,2)=2
fn test_decode_price_increment(#[case] value: i64, #[case] precision: u8, #[case] expected: Price) {
    let actual = decode_price_increment(value, precision);
    assert_eq!(actual, expected);
    assert_eq!(actual.precision, expected.precision);
}

#[rstest]
#[case(i64::MAX, 2, None)] // None for i64::MAX
#[case(0, 2, Some(Price::from_raw(0, 2)))] // 0 is valid here
#[case(
    10_000_000_000,
    2,
    Some(Price::from_raw(decode_raw_price_i64(10_000_000_000), 2))
)]
fn test_decode_optional_price(
    #[case] value: i64,
    #[case] precision: u8,
    #[case] expected: Option<Price>,
) {
    let actual = decode_optional_price(value, precision).unwrap();
    assert_eq!(actual, expected);
}

#[rstest]
#[case(0, 2, Price::from_raw(0, 2))]
#[case(
    1_000_000_000,
    2,
    Price::from_raw(decode_raw_price_i64(1_000_000_000), 2)
)]
#[case(i64::MAX, 2, Price::from_raw(PRICE_UNDEF, 0))] // Sentinel becomes PRICE_UNDEF
fn test_decode_price_or_undef(#[case] value: i64, #[case] precision: u8, #[case] expected: Price) {
    let actual = decode_price_or_undef(value, precision).unwrap();
    assert_eq!(actual, expected);
}

#[rstest]
#[case(i64::MAX, None)] // None for i64::MAX
#[case(0, Some(quantity(0)))] // 0 is valid quantity
#[case(10, Some(quantity(10)))] // Arbitrary valid quantity
fn test_decode_optional_quantity(#[case] value: i64, #[case] expected: Option<Quantity>) {
    let actual = decode_optional_quantity(value).unwrap();
    assert_eq!(actual, expected);
    if let (Some(actual), Some(expected)) = (actual, expected) {
        assert_eq!(actual.precision, expected.precision);
    }
}

#[rstest]
fn test_decode_optional_quantity_rejects_negative_value() {
    let result = decode_optional_quantity(-1);

    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("-1"));
}

#[rstest]
#[case(0, UnixNanos::from(0))]
#[case(1_000_000_000, UnixNanos::from(1_000_000_000))]
fn test_decode_timestamp(#[case] value: u64, #[case] expected: UnixNanos) {
    let actual = decode_timestamp(value, "test_field").unwrap();
    assert_eq!(actual, expected);
}

#[rstest]
fn test_decode_timestamp_undefined_errors() {
    let result = decode_timestamp(dbn::UNDEF_TIMESTAMP, "expiration");
    assert!(result.is_err());
    assert!(result.unwrap_err().to_string().contains("expiration"));
}

#[rstest]
#[case(0, Some(UnixNanos::from(0)))]
#[case(1_000_000_000, Some(UnixNanos::from(1_000_000_000)))]
#[case(dbn::UNDEF_TIMESTAMP, None)]
fn test_decode_optional_timestamp(#[case] value: u64, #[case] expected: Option<UnixNanos>) {
    let actual = decode_optional_timestamp(value);
    assert_eq!(actual, expected);
}

#[rstest]
#[case(0, quantity(1))] // Default fallback for 0
#[case(i64::MAX, quantity(1))] // Default fallback for i64::MAX
#[case(50_000_000_000, quantity_from_str("50"))] // 50.0 exactly
#[case(12_500_000_000, quantity_from_str("12.5"))] // 12.5 exactly
#[case(1_000_000_000, quantity_from_str("1"))] // 1.0 exactly
#[case(1, quantity_from_str("0.000000001"))] // Smallest positive value
#[case(1_000_000_001, quantity_from_str("1.000000001"))] // Just over 1.0
#[case(999_999_999, quantity_from_str("0.999999999"))] // Just under 1.0
#[case(123_456_789_000, quantity_from_str("123.456789"))] // Trailing zeros trimmed
fn test_decode_multiplier_precise(#[case] raw: i64, #[case] expected: Quantity) {
    let actual = decode_multiplier(raw).unwrap();
    assert_eq!(actual, expected);
    assert_eq!(actual.precision, expected.precision);
}

#[rstest]
#[case(-1_500_000_000)] // Large negative value
#[case(-1)] // Small negative value
#[case(-999_999_999)] // Another negative value
fn test_decode_multiplier_negative_error(#[case] raw: i64) {
    let result = decode_multiplier(raw);
    assert!(result.is_err());
    assert!(
        result
            .unwrap_err()
            .to_string()
            .contains("Invalid negative multiplier")
    );
}

#[rstest]
#[case(100, quantity(100))]
#[case(1000, quantity(1000))]
#[case(5, quantity(5))]
fn test_decode_quantity(#[case] value: u64, #[case] expected: Quantity) {
    let actual = decode_quantity(value);
    assert_eq!(actual, expected);
    assert_eq!(actual.precision, expected.precision);
}

#[rstest]
#[case(0, quantity(1))] // Default for 0
#[case(i32::MAX, quantity(1))] // Default for MAX
#[case(100, quantity(100))]
#[case(1, quantity(1))]
#[case(1000, quantity(1000))]
fn test_decode_lot_size(#[case] value: i32, #[case] expected: Quantity) {
    let actual = decode_lot_size(value);
    assert_eq!(actual, expected);
    assert_eq!(actual.precision, expected.precision);
}

#[rstest]
#[should_panic(expected = "Invalid negative lot size: -1")]
fn test_decode_lot_size_rejects_negative_value() {
    let _ = decode_lot_size(-1);
}

#[rstest]
#[case(0, None)] // None for 0
#[case(1, Some(Ustr::from("Scheduled")))]
#[case(2, Some(Ustr::from("Surveillance intervention")))]
#[case(3, Some(Ustr::from("Market event")))]
#[case(10, Some(Ustr::from("Regulatory")))]
#[case(30, Some(Ustr::from("News pending")))]
#[case(40, Some(Ustr::from("Order imbalance")))]
#[case(50, Some(Ustr::from("LULD pause")))]
#[case(60, Some(Ustr::from("Operational")))]
#[case(100, Some(Ustr::from("Corporate action")))]
#[case(120, Some(Ustr::from("Market wide halt level 1")))]
fn test_parse_status_reason(#[case] value: u16, #[case] expected: Option<Ustr>) {
    assert_eq!(parse_status_reason(value).unwrap(), expected);
}

#[rstest]
#[case(999)] // Invalid code
fn test_parse_status_reason_invalid(#[case] value: u16) {
    assert!(parse_status_reason(value).is_err());
}

#[rstest]
#[case(0, None)] // None for 0
#[case(1, Some(Ustr::from("No cancel")))]
#[case(2, Some(Ustr::from("Change trading session")))]
#[case(3, Some(Ustr::from("Implied matching on")))]
#[case(4, Some(Ustr::from("Implied matching off")))]
fn test_parse_status_trading_event(#[case] value: u16, #[case] expected: Option<Ustr>) {
    assert_eq!(parse_status_trading_event(value).unwrap(), expected);
}

#[rstest]
#[case(5)] // Invalid code
#[case(100)] // Invalid code
fn test_parse_status_trading_event_invalid(#[case] value: u16) {
    assert!(parse_status_trading_event(value).is_err());
}

#[rstest]
fn test_decode_mbo_msg() {
    let path = test_data_path().join("test_data.mbo.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::MboMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (delta, _) = decode_mbo_msg(msg, instrument_id, 2, Some(0.into()), false).unwrap();
    let delta = delta.unwrap();

    assert_eq!(delta.instrument_id, instrument_id);
    assert_eq!(delta.action, BookAction::Delete);
    assert_eq!(delta.order.side, Some(OrderSide::Sell));
    assert_eq!(delta.order.price, Price::from("3722.75"));
    assert_eq!(delta.order.size, quantity_from_str("1"));
    assert_eq!(delta.order.order_id, 647_784_973_705);
    assert_eq!(delta.flags, 128);
    assert_eq!(delta.sequence, 1_170_352);
    assert_eq!(delta.ts_event, msg.ts_recv);
    assert_eq!(delta.ts_event, 1_609_160_400_000_704_060);
    assert_eq!(delta.ts_init, 0);
}

#[rstest]
fn test_decode_mbo_msg_clear_action() {
    // Create an MBO message with Clear action (action='R', side='N')
    let ts_recv = 1_609_160_400_000_000_000;
    let msg = dbn::MboMsg {
        hd: dbn::RecordHeader::new::<dbn::MboMsg>(1, 1, ts_recv as u32, 0),
        order_id: 0,
        price: i64::MAX,
        size: 0,
        flags: dbn::FlagSet::empty(),
        channel_id: 0,
        action: b'R' as c_char,
        side: b'N' as c_char, // NoOrderSide for Clear
        ts_recv,
        ts_in_delta: 0,
        sequence: 1_000_000,
    };

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (delta, trade) = decode_mbo_msg(&msg, instrument_id, 2, Some(0.into()), false).unwrap();

    // Clear messages should produce OrderBookDelta, not TradeTick
    assert!(trade.is_none());
    let delta = delta.expect("Clear action should produce OrderBookDelta");

    assert_eq!(delta.instrument_id, instrument_id);
    assert_eq!(delta.action, BookAction::Clear);
    assert_eq!(delta.order.side, None);
    assert_eq!(delta.order.size, quantity_from_str("0"));
    assert_eq!(delta.order.order_id, 0);
    assert_eq!(delta.sequence, 1_000_000);
    assert_eq!(delta.ts_event, ts_recv);
    assert_eq!(delta.ts_init, 0);
    assert!(delta.order.price.is_undefined());
    assert_eq!(delta.order.price.precision, 0);
}

#[rstest]
fn test_decode_mbo_msg_price_undef_with_precision() {
    // Test that PRICE_UNDEF (i64::MAX) forces precision to 0 even when price_precision is non-zero
    let ts_recv = 1_609_160_400_000_000_000;
    let msg = dbn::MboMsg {
        hd: dbn::RecordHeader::new::<dbn::MboMsg>(1, 1, ts_recv as u32, 0),
        order_id: 0,
        price: i64::MAX, // PRICE_UNDEF
        size: 0,
        flags: dbn::FlagSet::empty(),
        channel_id: 0,
        action: b'R' as c_char, // Clear
        side: b'N' as c_char,   // NoOrderSide
        ts_recv,
        ts_in_delta: 0,
        sequence: 0,
    };

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (delta, _) = decode_mbo_msg(&msg, instrument_id, 2, Some(0.into()), false).unwrap();
    let delta = delta.unwrap();

    assert!(delta.order.price.is_undefined());
    assert_eq!(delta.order.price.precision, 0);
    assert_eq!(delta.order.price.raw(), PRICE_UNDEF);
}

fn mbo_msg_with_action(action: c_char, flags: dbn::FlagSet) -> dbn::MboMsg {
    let ts_recv = 1_609_160_400_000_000_000;
    dbn::MboMsg {
        hd: dbn::RecordHeader::new::<dbn::MboMsg>(1, 1, ts_recv as u32, 0),
        order_id: 6_879_427_951_347, // never Added (iceberg hidden part)
        price: 4_800_250_000_000,
        size: 2, // filled amount, NOT remaining size
        flags,
        channel_id: 1,
        action,
        side: b'A' as c_char,
        ts_recv,
        ts_in_delta: 0,
        sequence: 1_000_000,
    }
}

fn push_mbo_record(
    buffer: &mut MboDeltaBuffer,
    output: &mut Vec<OrderBookDelta>,
    msg: &dbn::MboMsg,
    instrument_id: InstrumentId,
) {
    let (delta, trade) = decode_mbo_msg(msg, instrument_id, 2, Some(0.into()), false).unwrap();
    assert!(trade.is_none());
    buffer.push(msg, instrument_id, delta);
    while let Some(delta) = buffer.pop_ready() {
        output.push(delta);
    }
}

#[rstest]
fn test_mbo_delta_buffer_preserves_interleaved_record_order() {
    let instrument_a = InstrumentId::from("A.GLBX");
    let instrument_b = InstrumentId::from("B.GLBX");
    let mut a1 = mbo_msg_with_action(b'A' as c_char, dbn::FlagSet::empty());
    a1.order_id = 1;
    let mut b1 = mbo_msg_with_action(b'A' as c_char, dbn::FlagSet::empty());
    b1.order_id = 2;
    let mut a2 = mbo_msg_with_action(b'C' as c_char, dbn::FlagSet::empty());
    a2.order_id = 3;
    let boundary_a = mbo_msg_with_action(b'N' as c_char, dbn::FlagSet::empty().set_last());
    let boundary_b = mbo_msg_with_action(b'N' as c_char, dbn::FlagSet::empty().set_last());
    let mut buffer = MboDeltaBuffer::default();
    let mut output = Vec::new();

    for (msg, instrument_id) in [
        (&a1, instrument_a),
        (&b1, instrument_b),
        (&a2, instrument_a),
        (&boundary_a, instrument_a),
        (&boundary_b, instrument_b),
    ] {
        push_mbo_record(&mut buffer, &mut output, msg, instrument_id);
    }

    assert_eq!(output.len(), 3);
    assert_eq!(output[0].instrument_id, instrument_a);
    assert_eq!(output[0].order.order_id, 1);
    assert_eq!(output[0].flags, 0);
    assert_eq!(output[1].instrument_id, instrument_b);
    assert_eq!(output[1].order.order_id, 2);
    assert_eq!(output[1].flags, dbn::flags::LAST);
    assert_eq!(output[2].instrument_id, instrument_a);
    assert_eq!(output[2].order.order_id, 3);
    assert_eq!(output[2].flags, dbn::flags::LAST);
}

#[rstest]
fn test_mbo_delta_buffer_preserves_snapshot_flag_at_standalone_boundary() {
    let instrument_id = InstrumentId::from("A.GLBX");
    let mut snapshot = mbo_msg_with_action(b'A' as c_char, dbn::FlagSet::empty().set_snapshot());
    snapshot.hd.ts_event = 10;
    let mut boundary = mbo_msg_with_action(b'N' as c_char, dbn::FlagSet::empty().set_last());
    boundary.hd.ts_event = 10;
    let mut buffer = MboDeltaBuffer::default();
    let mut output = Vec::new();

    push_mbo_record(&mut buffer, &mut output, &snapshot, instrument_id);
    push_mbo_record(&mut buffer, &mut output, &boundary, instrument_id);

    assert_eq!(output.len(), 1);
    assert_eq!(output[0].flags, dbn::flags::SNAPSHOT | dbn::flags::LAST);
    assert_eq!(output[0].sequence, 0);
}

#[rstest]
fn test_mbo_delta_buffer_applies_boundary_with_distinct_record_timestamp() {
    let instrument_id = InstrumentId::from("A.GLBX");
    let mut delta_msg = mbo_msg_with_action(b'A' as c_char, dbn::FlagSet::empty());
    delta_msg.ts_recv = 10;
    let mut boundary = mbo_msg_with_action(b'N' as c_char, dbn::FlagSet::empty().set_last());
    boundary.ts_recv = 11;
    let mut buffer = MboDeltaBuffer::default();
    let mut output = Vec::new();

    push_mbo_record(&mut buffer, &mut output, &delta_msg, instrument_id);
    push_mbo_record(&mut buffer, &mut output, &boundary, instrument_id);

    assert_eq!(output.len(), 1);
    assert_eq!(output[0].flags, dbn::flags::LAST);
}

#[rstest]
fn test_mbo_delta_buffer_ignores_empty_event_boundary() {
    let instrument_id = InstrumentId::from("A.GLBX");
    let boundary = mbo_msg_with_action(b'N' as c_char, dbn::FlagSet::empty().set_last());
    let mut buffer = MboDeltaBuffer::default();
    let mut output = Vec::new();

    push_mbo_record(&mut buffer, &mut output, &boundary, instrument_id);

    assert!(output.is_empty());
    assert!(buffer.pop_ready().is_none());
}

#[rstest]
fn test_mbo_delta_buffer_releases_incomplete_event_at_end() {
    let instrument_id = InstrumentId::from("A.GLBX");
    let mut msg = mbo_msg_with_action(b'A' as c_char, dbn::FlagSet::empty());
    msg.hd.ts_event = 10;
    let (delta, trade) = decode_mbo_msg(&msg, instrument_id, 2, Some(0.into()), false).unwrap();
    let mut buffer = MboDeltaBuffer::default();
    buffer.push(&msg, instrument_id, delta);

    assert!(trade.is_none());
    assert!(buffer.pop_ready().is_none());

    buffer.finish();
    let output = buffer.pop_ready().unwrap();

    assert_eq!(output.instrument_id, instrument_id);
    assert_eq!(output.flags, 0);
    assert!(buffer.pop_ready().is_none());
}

#[rstest]
#[case::incremental(dbn::FlagSet::empty(), 1_000_000)]
#[case::snapshot(dbn::FlagSet::empty().set_snapshot(), 0)]
fn test_decode_mbo_msg_snapshot_does_not_advance_sequence(
    #[case] flags: dbn::FlagSet,
    #[case] expected_sequence: u64,
) {
    let msg = mbo_msg_with_action(b'A' as c_char, flags);
    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (delta, trade) = decode_mbo_msg(&msg, instrument_id, 2, Some(0.into()), false).unwrap();
    let delta = delta.unwrap();

    assert!(trade.is_none());
    assert_eq!(delta.flags, flags.raw());
    assert_eq!(delta.sequence, expected_sequence);
}

#[rstest]
#[case(b'F' as c_char, true)] // Fill: attribution only - book impact arrives as explicit C/M
#[case(b'F' as c_char, false)]
#[case(b'N' as c_char, true)] // None: status record, no book impact
#[case(b'N' as c_char, false)]
fn test_decode_mbo_msg_fill_and_none_produce_nothing(
    #[case] action: c_char,
    #[case] include_trades: bool,
) {
    // An iceberg hidden-part fill is the lethal case: its 'F' carries an
    // order ID that was never Added, so decoding it as a delta materializes
    // a phantom order which nothing ever deletes (crossed book on GLBX).
    // With include_trades=true it must not become a TradeTick either - the
    // trade is already conveyed by the 'T' record of the same event.
    let msg = mbo_msg_with_action(action, dbn::FlagSet::empty());

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (delta, trade) =
        decode_mbo_msg(&msg, instrument_id, 2, Some(0.into()), include_trades).unwrap();

    assert!(delta.is_none());
    assert!(trade.is_none());
}

#[rstest]
#[case(b'F' as c_char)]
#[case(b'N' as c_char)]
fn test_decode_mbo_msg_fill_and_none_with_last_flag_still_produce_nothing(#[case] action: c_char) {
    // A pure-fill match event (e.g. [T, F]) carries F_LAST on its final
    // record; flags do not promote 'F'/'N' into book actions.
    let msg = mbo_msg_with_action(action, dbn::FlagSet::empty().set_last());

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (delta, trade) = decode_mbo_msg(&msg, instrument_id, 2, Some(0.into()), true).unwrap();

    assert!(delta.is_none());
    assert!(trade.is_none());
}

#[rstest]
fn test_decode_mbo_msg_trade_event_sequence_book_records_only() {
    // A full match event as GLBX publishes it - [A, T, F, C] - must yield
    // exactly the Add and Delete deltas plus one TradeTick: the F is
    // attribution and produces nothing.
    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let seq = [
        (b'A' as c_char, b'A' as c_char),
        (b'T' as c_char, b'B' as c_char), // aggressor buy
        (b'F' as c_char, b'A' as c_char), // fill attribution on the resting ask
        (b'C' as c_char, b'A' as c_char), // explicit removal of the eaten order
    ];
    let mut deltas = Vec::new();
    let mut trades = Vec::new();

    for (action, side) in seq {
        let mut msg = mbo_msg_with_action(action, dbn::FlagSet::empty());
        msg.side = side;
        let (delta, trade) = decode_mbo_msg(&msg, instrument_id, 2, Some(0.into()), true).unwrap();
        deltas.extend(delta);
        trades.extend(trade);
    }
    assert_eq!(deltas.len(), 2);
    assert_eq!(deltas[0].action, BookAction::Add);
    assert_eq!(deltas[1].action, BookAction::Delete);
    assert_eq!(trades.len(), 1);
}

#[rstest]
fn test_decode_mbo_msg_no_order_side_update() {
    // MBO messages without a side are passed through to the book
    // The book will resolve the side from its cache using the order_id
    let ts_recv = 1_609_160_400_000_000_000;
    let msg = dbn::MboMsg {
        hd: dbn::RecordHeader::new::<dbn::MboMsg>(1, 1, ts_recv as u32, 0),
        order_id: 123_456_789,
        price: 4_800_250_000_000, // $4800.25 with precision 2
        size: 1,
        flags: dbn::FlagSet::empty(),
        channel_id: 1,
        action: b'M' as c_char, // Modify/Update action
        side: b'N' as c_char,   // NoOrderSide
        ts_recv,
        ts_in_delta: 0,
        sequence: 1_000_000,
    };

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (delta, trade) = decode_mbo_msg(&msg, instrument_id, 2, Some(0.into()), false).unwrap();

    // The book resolves the missing side
    assert!(delta.is_some());
    assert!(trade.is_none());
    let delta = delta.unwrap();
    assert_eq!(delta.order.side, None);
    assert_eq!(delta.order.order_id, 123_456_789);
    assert_eq!(delta.action, BookAction::Update);
}

#[rstest]
fn test_decode_mbp1_msg() {
    let path = test_data_path().join("test_data.mbp-1.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::Mbp1Msg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (maybe_quote, _) = decode_mbp1_msg(msg, instrument_id, 2, Some(0.into()), false).unwrap();
    let quote = maybe_quote.expect("Expected valid quote");

    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.bid_price, Price::from("3720.25"));
    assert_eq!(quote.ask_price, Price::from("3720.50"));
    assert_eq!(quote.bid_size, quantity_from_str("24"));
    assert_eq!(quote.ask_size, quantity_from_str("11"));
    assert_eq!(quote.ts_event, msg.ts_recv);
    assert_eq!(quote.ts_event, 1_609_160_400_006_136_329);
    assert_eq!(quote.ts_init, 0);
}

#[rstest]
fn test_decode_mbp1_msg_undefined_ask_skips_quote() {
    let ts_recv = 1_609_160_400_000_000_000;
    let msg = dbn::Mbp1Msg {
        hd: dbn::RecordHeader::new::<dbn::Mbp1Msg>(1, 1, ts_recv as u32, 0),
        price: 3_720_250_000_000, // Valid trade price
        size: 5,
        action: b'A' as c_char,
        side: b'B' as c_char,
        flags: dbn::FlagSet::empty(),
        depth: 0,
        ts_recv,
        ts_in_delta: 0,
        sequence: 1_170_352,
        levels: [dbn::BidAskPair {
            bid_px: 3_720_250_000_000, // Valid bid price
            ask_px: i64::MAX,          // Undefined ask price
            bid_sz: 24,
            ask_sz: 0,
            bid_ct: 1,
            ask_ct: 0,
        }],
    };

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (maybe_quote, _) = decode_mbp1_msg(&msg, instrument_id, 2, Some(0.into()), false).unwrap();

    // Quote should be None because ask price is undefined
    assert!(maybe_quote.is_none());
}

#[rstest]
fn test_decode_mbp1_msg_undefined_bid_skips_quote() {
    let ts_recv = 1_609_160_400_000_000_000;
    let msg = dbn::Mbp1Msg {
        hd: dbn::RecordHeader::new::<dbn::Mbp1Msg>(1, 1, ts_recv as u32, 0),
        price: 3_720_500_000_000, // Valid trade price
        size: 5,
        action: b'A' as c_char,
        side: b'A' as c_char,
        flags: dbn::FlagSet::empty(),
        depth: 0,
        ts_recv,
        ts_in_delta: 0,
        sequence: 1_170_352,
        levels: [dbn::BidAskPair {
            bid_px: i64::MAX,          // Undefined bid price
            ask_px: 3_720_500_000_000, // Valid ask price
            bid_sz: 0,
            ask_sz: 11,
            bid_ct: 0,
            ask_ct: 1,
        }],
    };

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (maybe_quote, _) = decode_mbp1_msg(&msg, instrument_id, 2, Some(0.into()), false).unwrap();

    // Quote should be None because bid price is undefined
    assert!(maybe_quote.is_none());
}

#[rstest]
fn test_decode_mbp1_msg_trade_still_returned_with_undefined_prices() {
    let ts_recv = 1_609_160_400_000_000_000;
    let msg = dbn::Mbp1Msg {
        hd: dbn::RecordHeader::new::<dbn::Mbp1Msg>(1, 1, ts_recv as u32, 0),
        price: 3_720_250_000_000, // Valid trade price
        size: 5,
        action: b'T' as c_char, // Trade action
        side: b'A' as c_char,
        flags: dbn::FlagSet::empty(),
        depth: 0,
        ts_recv,
        ts_in_delta: 0,
        sequence: 1_170_352,
        levels: [dbn::BidAskPair {
            bid_px: i64::MAX, // Undefined bid
            ask_px: i64::MAX, // Undefined ask
            bid_sz: 0,
            ask_sz: 0,
            bid_ct: 0,
            ask_ct: 0,
        }],
    };

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (maybe_quote, maybe_trade) =
        decode_mbp1_msg(&msg, instrument_id, 2, Some(0.into()), true).unwrap();

    // Quote should be None because both prices are undefined
    assert!(maybe_quote.is_none());

    // Trade should still be present
    let trade = maybe_trade.expect("Expected trade");
    assert_eq!(trade.instrument_id, instrument_id);
    assert_eq!(trade.price, Price::from("3720.25"));
    assert_eq!(trade.size, quantity_from_str("5"));
}

#[rstest]
fn test_decode_bbo_1s_msg() {
    let path = test_data_path().join("test_data.bbo-1s.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::BboMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let maybe_quote = decode_bbo_msg(msg, instrument_id, 2, Some(0.into())).unwrap();
    let quote = maybe_quote.expect("Expected valid quote");

    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.bid_price, Price::from("3702.25"));
    assert_eq!(quote.ask_price, Price::from("3702.75"));
    assert_eq!(quote.bid_size, quantity_from_str("18"));
    assert_eq!(quote.ask_size, quantity_from_str("13"));
    assert_eq!(quote.ts_event, msg.ts_recv);
    assert_eq!(quote.ts_event, 1_609_113_600_000_000_000);
    assert_eq!(quote.ts_init, 0);
}

#[rstest]
fn test_decode_bbo_1m_msg() {
    let path = test_data_path().join("test_data.bbo-1m.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::BboMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let maybe_quote = decode_bbo_msg(msg, instrument_id, 2, Some(0.into())).unwrap();
    let quote = maybe_quote.expect("Expected valid quote");

    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.bid_price, Price::from("3702.25"));
    assert_eq!(quote.ask_price, Price::from("3702.75"));
    assert_eq!(quote.bid_size, quantity_from_str("18"));
    assert_eq!(quote.ask_size, quantity_from_str("13"));
    assert_eq!(quote.ts_event, msg.ts_recv);
    assert_eq!(quote.ts_event, 1_609_113_600_000_000_000);
    assert_eq!(quote.ts_init, 0);
}

#[rstest]
fn test_decode_mbp10_msg() {
    let path = test_data_path().join("test_data.mbp-10.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::Mbp10Msg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let depth = decode_mbp10_msg(msg, instrument_id, 2, Some(0.into())).unwrap();

    assert_eq!(depth.instrument_id, instrument_id);
    assert_eq!(depth.bids.len(), 10);
    assert_eq!(depth.asks.len(), 10);
    assert_eq!(depth.bid_counts.len(), 10);
    assert_eq!(depth.ask_counts.len(), 10);
    assert_eq!(depth.flags, 128);
    assert_eq!(depth.sequence, 1_170_352);
    assert_eq!(depth.ts_event, msg.ts_recv);
    assert_eq!(depth.ts_event, 1_609_160_400_000_704_060);
    assert_eq!(depth.ts_init, 0);
}

#[rstest]
fn test_decode_trade_msg() {
    let path = test_data_path().join("test_data.trades.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::TradeMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let trade = decode_trade_msg(msg, instrument_id, 2, Some(0.into())).unwrap();

    assert_eq!(trade.instrument_id, instrument_id);
    assert_eq!(trade.price, Price::from("3720.25"));
    assert_eq!(trade.size, quantity_from_str("5"));
    assert_eq!(trade.aggressor_side, AggressorSide::Sell);
    assert_eq!(trade.trade_id.to_string(), "1170380");
    assert_eq!(trade.ts_event, msg.ts_recv);
    assert_eq!(trade.ts_event, 1_609_160_400_099_150_057);
    assert_eq!(trade.ts_init, 0);
}

#[rstest]
fn test_decode_tbbo_msg() {
    let path = test_data_path().join("test_data.tbbo.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::Mbp1Msg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (maybe_quote, trade) = decode_tbbo_msg(msg, instrument_id, 2, Some(0.into())).unwrap();
    let quote = maybe_quote.expect("Expected valid quote");

    assert_eq!(quote.instrument_id, instrument_id);
    assert_eq!(quote.bid_price, Price::from("3720.25"));
    assert_eq!(quote.ask_price, Price::from("3720.50"));
    assert_eq!(quote.bid_size, quantity_from_str("26"));
    assert_eq!(quote.ask_size, quantity_from_str("7"));
    assert_eq!(quote.ts_event, msg.ts_recv);
    assert_eq!(quote.ts_event, 1_609_160_400_099_150_057);
    assert_eq!(quote.ts_init, 0);

    assert_eq!(trade.instrument_id, instrument_id);
    assert_eq!(trade.price, Price::from("3720.25"));
    assert_eq!(trade.size, quantity_from_str("5"));
    assert_eq!(trade.aggressor_side, AggressorSide::Sell);
    assert_eq!(trade.trade_id.to_string(), "1170380");
    assert_eq!(trade.ts_event, msg.ts_recv);
    assert_eq!(trade.ts_event, 1_609_160_400_099_150_057);
    assert_eq!(trade.ts_init, 0);
}

#[rstest]
fn test_decode_ohlcv_msg() {
    let path = test_data_path().join("test_data.ohlcv-1s.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::OhlcvMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let bar = decode_ohlcv_msg(msg, instrument_id, 2, Some(0.into()), true).unwrap();

    assert_eq!(
        bar.bar_type,
        BarType::from("ESM4.GLBX-1-SECOND-LAST-EXTERNAL")
    );
    assert_eq!(bar.open, Price::from("372025.00"));
    assert_eq!(bar.high, Price::from("372050.00"));
    assert_eq!(bar.low, Price::from("372025.00"));
    assert_eq!(bar.close, Price::from("372050.00"));
    assert_eq!(bar.volume, quantity_from_str("57"));
    assert_eq!(
        bar.ts_event,
        UnixNanos::from(msg.hd.ts_event) + BAR_CLOSE_ADJUSTMENT_1S
    ); // timestamp_on_close=true
    assert_eq!(bar.ts_init, 0); // ts_init was Some(0)
}

#[rstest]
fn test_decode_definition_msg_equity() {
    let path = test_data_path().join("test_data.definition.equity.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::InstrumentDefMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("MSFT.XNAS");
    let result = decode_instrument_def_msg(msg, instrument_id, Some(0.into()), None)
        .expect("decode failed")
        .expect("equity class 'K' should produce an instrument");

    let InstrumentAny::Equity(equity) = result else {
        panic!("Expected Equity");
    };
    assert_eq!(equity.id, instrument_id);
    assert_eq!(equity.raw_symbol.as_str(), "MSFT");
    assert_eq!(equity.currency, Currency::from("USD"));
    assert_eq!(equity.price_precision, 2);
    assert_eq!(equity.price_increment, Price::from("0.01"));
    assert_eq!(equity.lot_size, Some(quantity(100)));
    assert_eq!(equity.ts_init, 0);
}

#[rstest]
fn test_decode_definition_msg_futures_contract() {
    let path = test_data_path().join("test_data.definition.futures_contract.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::InstrumentDefMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESU6.GLBX");
    let result = decode_instrument_def_msg(msg, instrument_id, Some(0.into()), None)
        .expect("decode failed")
        .expect("future class 'F' should produce an instrument");

    let InstrumentAny::FuturesContract(future) = result else {
        panic!("Expected FuturesContract");
    };
    assert_eq!(future.id, instrument_id);
    assert_eq!(future.raw_symbol.as_str(), "ESU6");
    assert_eq!(future.asset_class, AssetClass::Index);
    assert_eq!(future.underlying, "ES");
    assert_eq!(future.currency, Currency::from("USD"));
    assert_eq!(future.price_precision, 2);
    assert_eq!(future.price_increment, Price::from("0.25"));
    assert_eq!(future.multiplier, quantity(50));
    assert_eq!(future.ts_init, 0);
}

#[rstest]
fn test_decode_definition_msg_futures_spread() {
    let path = test_data_path().join("test_data.definition.futures_spread.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::InstrumentDefMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESU6-ESM7.GLBX");
    let result = decode_instrument_def_msg(msg, instrument_id, Some(0.into()), None)
        .expect("decode failed")
        .expect("futures spread class 'S' should produce an instrument");

    let InstrumentAny::FuturesSpread(spread) = result else {
        panic!("Expected FuturesSpread");
    };
    assert_eq!(spread.id, instrument_id);
    assert_eq!(spread.raw_symbol.as_str(), "ESU6-ESM7");
    assert_eq!(spread.asset_class, AssetClass::Index);
    assert_eq!(spread.underlying, "ES");
    assert_eq!(spread.strategy_type, "EQ");
    assert_eq!(spread.currency, Currency::from("USD"));
    assert_eq!(spread.price_precision, 2);
    assert_eq!(spread.price_increment, Price::from("0.05"));
    assert_eq!(spread.multiplier, quantity(1));
    assert_eq!(spread.ts_init, 0);
}

#[rstest]
#[case("ESU6 C9600.GLBX", "ESU6 P6575.GLBX", "ESU6")]
#[case("ESU26 C9600.GLBX", "ESU26 P6575.GLBX", "ESU26")]
fn test_decode_definition_msg_option_contract(
    #[case] call_id: InstrumentId,
    #[case] put_id: InstrumentId,
    #[case] underlying: &str,
) {
    let path = test_data_path().join("test_data.definition.option.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::InstrumentDefMsg>();

    // First record: call ('C')
    let msg = dbn_stream.next().unwrap().unwrap();
    let result = decode_instrument_def_msg(msg, call_id, Some(0.into()), None)
        .expect("decode failed")
        .expect("option class 'C' should produce an instrument");
    let InstrumentAny::OptionContract(call) = result else {
        panic!("Expected OptionContract");
    };
    assert_eq!(call.id, call_id);
    assert_eq!(call.raw_symbol.as_str(), "ESU6 C9600");
    assert_eq!(call.asset_class, AssetClass::Commodity);
    assert_eq!(call.option_kind, OptionKind::Call);
    assert_eq!(call.strike_price, Price::from("9600.00"));
    assert_eq!(call.underlying, underlying);
    assert_eq!(call.quote_currency, Currency::USD());
    assert_eq!(call.settlement_currency, Currency::USD());
    assert_eq!(call.strike_currency, Currency::USD());
    assert_eq!(call.multiplier, quantity(50));
    assert_eq!(call.exercise_style, Some(ExerciseStyle::American));
    assert_eq!(call.settlement_type, Some(SettlementType::Physical));
    // GLBX expirations carry an accurate intraday time (2026-09-18 13:30 UTC) and must not be
    // touched by the OPRA expiry correction.
    assert_eq!(
        call.expiration_ns,
        UnixNanos::from(1_789_738_200_000_000_000)
    );
    assert_eq!(call.ts_init, 0);

    // Second record: put ('P')
    let msg = dbn_stream.next().unwrap().unwrap();
    let result = decode_instrument_def_msg(msg, put_id, Some(0.into()), None)
        .expect("decode failed")
        .expect("option class 'P' should produce an instrument");
    let InstrumentAny::OptionContract(put) = result else {
        panic!("Expected OptionContract");
    };
    assert_eq!(put.id, put_id);
    assert_eq!(put.underlying, underlying);
    assert_eq!(put.raw_symbol.as_str(), "ESU6 P6575");
    assert_eq!(put.option_kind, OptionKind::Put);
    assert_eq!(put.strike_price, Price::from("6575.00"));
}

#[rstest]
#[case("futures_contract", b'F', "ESU6.XCME")]
#[case("option", b'C', "ESU6 C9600.XCME")]
#[case("option", b'P', "ESU6 P6575.XCME")]
fn test_glbx_outright_requires_multiplier(
    #[case] fixture: &str,
    #[case] class: u8,
    #[case] instrument_id: InstrumentId,
    #[values(0, dbn::UNDEF_PRICE)] missing: i64,
) {
    let path = test_data_path().join(format!("test_data.definition.{fixture}.dbn.zst"));
    let mut stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::InstrumentDefMsg>();

    let mut msg = loop {
        let msg = stream.next().unwrap().unwrap();
        if msg.instrument_class as u8 == class {
            break msg.clone();
        }
    };

    msg.unit_of_measure_qty = 1_000_000_000;
    let explicit = decode_instrument_def_msg(&msg, instrument_id, None, None)
        .unwrap()
        .unwrap();
    msg.unit_of_measure_qty = missing;
    let skipped = decode_instrument_def_msg(&msg, instrument_id, None, None).unwrap();
    let error = if class == b'F' {
        decode_futures_contract(&msg, instrument_id, None).unwrap_err()
    } else {
        decode_option_contract(&msg, instrument_id, None, None).unwrap_err()
    };

    assert_eq!(explicit.multiplier(), quantity(1));
    assert!(skipped.is_none());
    assert_eq!(
        error.to_string(),
        format!(
            "GLBX {} {instrument_id} has no multiplier in `unit_of_measure_qty`",
            if class == b'F' { "future" } else { "option" }
        )
    );
}

#[rstest]
#[case(
    "EW2F26 C9600.GLBX",
    "EW2F6 C9600",
    "ESH6",
    "2026-01-09T13:30:00Z",
    "ESH26"
)]
#[case(
    "LOZ25 C9600.GLBX",
    "LOZ5 C9600",
    "CLF6",
    "2025-12-16T13:30:00Z",
    "CLF26"
)]
fn test_decode_option_underlying_uses_definition(
    #[case] instrument_id: InstrumentId,
    #[case] raw_symbol: &str,
    #[case] underlying: &str,
    #[case] expiry: &str,
    #[case] expected: &str,
) {
    let path = test_data_path().join("test_data.definition.option.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::InstrumentDefMsg>();
    let mut msg = dbn_stream.next().unwrap().unwrap().clone();
    msg.raw_symbol = cstr(raw_symbol);
    msg.underlying = cstr(underlying);
    msg.activation = 0;
    msg.expiration = expiry.parse::<jiff::Timestamp>().unwrap().as_nanosecond() as u64;
    let option = decode_option_contract(&msg, instrument_id, Some(0.into()), None).unwrap();

    assert_eq!(option.id, instrument_id);
    assert_eq!(option.raw_symbol.as_str(), raw_symbol);
    assert_eq!(option.underlying.as_str(), expected);
    assert_eq!(option.expiration_ns, msg.expiration);
}

#[rstest]
#[case(100_000_000_000, "100.00", "USD", 2)]
#[case(100_000_000_000, "100", "JPY", 0)]
#[case(100_125_000_000, "100.125", "JPY", 3)]
#[case(96_062_500_000, "96.0625", "USD", 4)]
#[case(1_085_000_000, "1.085", "USD", 3)]
#[case(1, "0.000000001", "USD", 9)]
fn test_option_strikes_use_sufficient_precision(
    #[case] raw: i64,
    #[case] expected: &str,
    #[case] strike_currency: &str,
    #[case] precision: u8,
) {
    let path = test_data_path().join("test_data.definition.option.dbn.zst");
    let mut decoder = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::InstrumentDefMsg>();
    let mut msg = decoder.next().unwrap().unwrap().clone();
    msg.strike_price = raw;
    msg.strike_price_currency = cstr(strike_currency);
    msg.settl_currency = cstr("EUR");

    let option =
        decode_option_contract(&msg, InstrumentId::from("ESU6 C9600.GLBX"), None, None).unwrap();

    assert_eq!(option.strike_price.raw(), Price::from(expected).raw());
    assert_eq!(option.strike_price.precision, precision);
    assert_eq!(option.strike_price.as_decimal(), expected.parse().unwrap());
    assert_eq!(option.quote_currency, Currency::USD());
    assert_eq!(option.strike_currency, Currency::from(strike_currency));
    assert_eq!(option.settlement_currency, Currency::EUR());
}

#[rstest]
fn test_decode_definition_msg_option_spread() {
    let path = test_data_path().join("test_data.definition.option_spread.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::InstrumentDefMsg>();

    // First record: option spread ('T')
    let msg = dbn_stream.next().unwrap().unwrap();
    let spread_id = InstrumentId::from("UD:2E: SG 2500275.GLBX");
    let result = decode_instrument_def_msg(msg, spread_id, Some(0.into()), None)
        .expect("decode failed")
        .expect("option spread class 'T' should produce an instrument");
    let InstrumentAny::OptionSpread(spread) = result else {
        panic!("Expected OptionSpread");
    };
    assert_eq!(spread.id, spread_id);
    assert_eq!(spread.raw_symbol.as_str(), "UD:2E: SG 2500275");
    assert_eq!(spread.asset_class, AssetClass::Commodity);
    assert_eq!(spread.strategy_type, "SG");
    assert_eq!(spread.currency, Currency::from("USD"));
    assert_eq!(spread.multiplier, quantity(1));
    assert_eq!(spread.ts_init, 0);

    // Second record: mixed multi-leg spread ('M')
    let msg = dbn_stream.next().unwrap().unwrap();
    let mixed_id = InstrumentId::from("UD:T$:CFO 2632896.GLBX");
    let result = decode_instrument_def_msg(msg, mixed_id, Some(0.into()), None)
        .expect("decode failed")
        .expect("mixed spread class 'M' should produce an instrument");
    let InstrumentAny::OptionSpread(mixed) = result else {
        panic!("Expected OptionSpread");
    };
    assert_eq!(mixed.id, mixed_id);
    assert_eq!(mixed.raw_symbol.as_str(), "UD:T$:CFO 2632896");
    assert_eq!(mixed.strategy_type, "CV:FO");
}

#[rstest]
fn test_decode_opra_option_contract_uses_contract_multiplier() {
    let msg = option_definition_msg(22, "XCBO", 100, 1_000_000_000);

    let instrument_id = InstrumentId::from("SPX.XCBO");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("option should decode")
        .expect("option class 'C' should produce an instrument");
    let InstrumentAny::OptionContract(option) = result else {
        panic!("Expected OptionContract");
    };
    assert_eq!(option.multiplier, quantity(100));
    assert_eq!(option.multiplier.precision, 0);
}

#[rstest]
fn test_decode_non_opra_option_contract_uses_unit_of_measure_qty() {
    let msg = option_definition_msg(1, "XCME", 1, 50_000_000_000);

    let instrument_id = InstrumentId::from("ESU6 C9600.GLBX");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("option should decode")
        .expect("option class 'C' should produce an instrument");
    let InstrumentAny::OptionContract(option) = result else {
        panic!("Expected OptionContract");
    };
    assert_eq!(option.multiplier, quantity(50));
    assert_eq!(option.multiplier.precision, 0);
}

#[rstest]
#[case(0)]
#[case(i32::MAX)]
fn test_decode_opra_option_contract_falls_back_when_contract_multiplier_missing(
    #[case] contract_multiplier: i32,
) {
    let msg = option_definition_msg(22, "XCBO", contract_multiplier, 50_000_000_000);

    let instrument_id = InstrumentId::from("SPX.XCBO");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("option should decode")
        .expect("option class 'C' should produce an instrument");
    let InstrumentAny::OptionContract(option) = result else {
        panic!("Expected OptionContract");
    };
    assert_eq!(option.multiplier, quantity(50));
    assert_eq!(option.multiplier.precision, 0);
}

#[rstest]
#[case(i32::MAX, i64::MAX)]
#[case(0, 0)]
fn test_decode_opra_option_contract_uses_standard_multiplier_when_both_missing(
    #[case] contract_multiplier: i32,
    #[case] unit_of_measure_qty: i64,
) {
    let msg = option_definition_msg(22, "XCBO", contract_multiplier, unit_of_measure_qty);

    let instrument_id = InstrumentId::from("SPX.XCBO");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("option should decode")
        .expect("option class 'C' should produce an instrument");
    let InstrumentAny::OptionContract(option) = result else {
        panic!("Expected OptionContract");
    };
    assert_eq!(option.multiplier, quantity(100));
    assert_eq!(option.multiplier.precision, 0);
}

#[rstest]
fn test_decode_opra_option_contract_rejects_negative_contract_multiplier() {
    let msg = option_definition_msg(22, "XCBO", -1, 1_000_000_000);

    let instrument_id = InstrumentId::from("SPX.XCBO");
    let error = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect_err("negative contract_multiplier should fail")
        .to_string();
    assert!(error.contains("Invalid negative `contract_multiplier`"));
}

#[rstest]
#[case("SPX.XCBO", Some(ExerciseStyle::European), Some(SettlementType::Cash))]
#[case("XDE.XPHL", Some(ExerciseStyle::European), Some(SettlementType::Cash))]
#[case("OEX.XCBO", Some(ExerciseStyle::American), Some(SettlementType::Cash))]
#[case("XAU.XPHL", Some(ExerciseStyle::American), Some(SettlementType::Cash))]
#[case(
    "AAPL.XCBO",
    Some(ExerciseStyle::American),
    Some(SettlementType::Physical)
)]
#[case(
    "AAPL1.XCBO",
    Some(ExerciseStyle::American),
    Some(SettlementType::Physical)
)]
#[case(
    "KHYB.XCBO",
    Some(ExerciseStyle::American),
    Some(SettlementType::Physical)
)]
#[case(
    "KNDI1.XCBO",
    Some(ExerciseStyle::American),
    Some(SettlementType::Physical)
)]
#[case("KAAPL.XCBO", None, None)]
#[case("B1SPY.XCBO", None, None)]
fn test_decode_opra_option_contract_uses_listing_convention_terms(
    #[case] instrument_id: InstrumentId,
    #[case] exercise_style: Option<ExerciseStyle>,
    #[case] settlement_type: Option<SettlementType>,
) {
    let mut msg = option_definition_msg(22, "XCBO", 100, 1_000_000_000);
    msg.cfi = cstr::<7>("");

    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("option should decode")
        .expect("option class 'C' should produce an instrument");

    let InstrumentAny::OptionContract(option) = result else {
        panic!("Expected OptionContract");
    };

    assert_eq!(option.option_kind, OptionKind::Call);
    assert_eq!(option.exercise_style, exercise_style);
    assert_eq!(option.settlement_type, settlement_type);
}

#[rstest]
fn test_decode_opra_option_contract_prefers_cfi_terms() {
    let mut msg = option_definition_msg(22, "XCBO", 100, 1_000_000_000);
    msg.cfi = cstr::<7>("OCESCS");

    let instrument_id = InstrumentId::from("AAPL.XCBO");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("option should decode")
        .expect("option class 'C' should produce an instrument");

    let InstrumentAny::OptionContract(option) = result else {
        panic!("Expected OptionContract");
    };

    assert_eq!(option.exercise_style, Some(ExerciseStyle::European));
    assert_eq!(option.settlement_type, Some(SettlementType::Cash));
}

#[rstest]
fn test_decode_option_contract_leaves_undefined_cfi_terms_unset() {
    let msg = option_definition_msg(1, "XCME", 0, 50_000_000_000);

    let instrument_id = InstrumentId::from("ESZ6 C5000.GLBX");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("option should decode")
        .expect("option class 'C' should produce an instrument");

    let InstrumentAny::OptionContract(option) = result else {
        panic!("Expected OptionContract");
    };

    assert_eq!(option.exercise_style, None);
    assert_eq!(option.settlement_type, None);
}

fn option_definition_msg(
    publisher_id: u16,
    exchange: &str,
    contract_multiplier: i32,
    unit_of_measure_qty: i64,
) -> dbn::InstrumentDefMsg {
    dbn::InstrumentDefMsg {
        hd: dbn::RecordHeader::new::<dbn::InstrumentDefMsg>(
            dbn::enums::rtype::INSTRUMENT_DEF,
            publisher_id,
            1,
            1_000_000_000,
        ),
        ts_recv: 1_000_000_000,
        instrument_class: b'C' as c_char,
        raw_symbol: cstr::<{ dbn::SYMBOL_CSTR_LEN }>("RAW_OPTION"),
        exchange: cstr::<5>(exchange),
        cfi: cstr::<7>("OCXXXX"),
        currency: cstr::<4>("USD"),
        strike_price_currency: cstr::<4>("USD"),
        strike_price: 5_000_000_000_000,
        min_price_increment: 10_000_000,
        unit_of_measure_qty,
        contract_multiplier,
        min_lot_size_round_lot: 1,
        expiration: 1_782_691_200_000_000_000,
        ..Default::default()
    }
}

#[rstest]
fn test_decode_option_contract_corrects_opra_midnight_expiration() {
    // OPRA.PILLAR (publisher 22 = XCBO) supplies expirations with date-level precision: an option
    // expiring 16:00 New York on 2026-06-29 arrives stamped at midnight UTC. The decoder must
    // reinterpret it at 16:00 New York (20:00 UTC), end to end from the publisher-derived dataset.
    let msg = dbn::InstrumentDefMsg {
        hd: dbn::RecordHeader::new::<dbn::InstrumentDefMsg>(
            dbn::enums::rtype::INSTRUMENT_DEF,
            22,
            1,
            1_000_000_000,
        ),
        ts_recv: 1_000_000_000,
        instrument_class: b'C' as c_char,
        raw_symbol: cstr::<{ dbn::SYMBOL_CSTR_LEN }>("SPX"),
        exchange: cstr::<5>("XCBO"),
        currency: cstr::<4>("USD"),
        strike_price: 5_000_000_000_000,
        min_price_increment: 10_000_000,
        unit_of_measure_qty: 1_000_000_000,
        min_lot_size_round_lot: 1,
        expiration: 1_782_691_200_000_000_000, // 2026-06-29 00:00 UTC (date-level)
        ..Default::default()
    };

    let instrument_id = InstrumentId::from("SPX.XCBO");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("option should decode")
        .expect("option class 'C' should produce an instrument");
    let InstrumentAny::OptionContract(option) = result else {
        panic!("Expected OptionContract");
    };
    // 2026-06-29 16:00 America/New_York == 20:00 UTC
    assert_eq!(
        option.expiration_ns,
        UnixNanos::from(1_782_763_200_000_000_000)
    );
}

#[rstest]
fn test_decode_status_msg() {
    let path = test_data_path().join("test_data.status.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::StatusMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let status = decode_status_msg(msg, instrument_id, Some(0.into())).unwrap();

    assert_eq!(status.instrument_id, instrument_id);
    assert_eq!(status.action, MarketStatusAction::Trading);
    assert_eq!(status.ts_event, msg.hd.ts_event);
    assert_eq!(status.ts_init, 0);
    assert_eq!(status.reason, Some(Ustr::from("Scheduled")));
    assert_eq!(status.trading_event, None);
    assert_eq!(status.is_trading, Some(true));
    assert_eq!(status.is_quoting, Some(true));
    assert_eq!(status.is_short_sell_restricted, None);
}

#[rstest]
fn test_decode_imbalance_msg() {
    let path = test_data_path().join("test_data.imbalance.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::ImbalanceMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let imbalance = decode_imbalance_msg(msg, instrument_id, 2, Some(0.into())).unwrap();

    assert_eq!(imbalance.instrument_id, instrument_id);
    assert_eq!(imbalance.ref_price, Price::from("229.43"));
    assert_eq!(imbalance.cont_book_clr_price, Price::from("0.00"));
    assert_eq!(imbalance.auct_interest_clr_price, Price::from("0.00"));
    assert_eq!(imbalance.paired_qty, quantity_from_str("0"));
    assert_eq!(imbalance.total_imbalance_qty, quantity_from_str("2000"));
    assert_eq!(imbalance.paired_qty.precision, 0);
    assert_eq!(imbalance.total_imbalance_qty.precision, 0);
    assert_eq!(imbalance.side, Some(OrderSide::Buy));
    assert_eq!(imbalance.significant_imbalance, 126);
    assert_eq!(imbalance.ts_event, msg.hd.ts_event);
    assert_eq!(imbalance.ts_recv, msg.ts_recv);
    assert_eq!(imbalance.ts_init, 0);
}

#[rstest]
#[case::index(b'I' as c_char)]
#[case::bond(b'B' as c_char)]
#[case::unknown(b'Z' as c_char)]
fn test_decode_instrument_def_msg_unsupported_class_returns_none(#[case] instrument_class: c_char) {
    // Regression: dbn 0.58 publishers (e.g. CGIF.TITANIUM = 110) emit class 'I'
    let msg = dbn::InstrumentDefMsg {
        hd: dbn::RecordHeader::new::<dbn::InstrumentDefMsg>(
            dbn::enums::rtype::INSTRUMENT_DEF,
            1,
            1,
            1_000_000_000,
        ),
        ts_recv: 1_000_000_000,
        instrument_class,
        ..Default::default()
    };

    let instrument_id = InstrumentId::from("SPX.XCBO");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("decoder should not bail on unsupported class");
    assert!(result.is_none());
}

#[rstest]
fn test_decode_instrument_def_msg_fx_spot_returns_currency_pair() {
    let msg = dbn::InstrumentDefMsg {
        hd: dbn::RecordHeader::new::<dbn::InstrumentDefMsg>(
            dbn::enums::rtype::INSTRUMENT_DEF,
            1,
            1,
            1_000_000_000,
        ),
        ts_recv: 1_000_000_000,
        instrument_class: b'X' as c_char,
        raw_symbol: cstr::<{ dbn::SYMBOL_CSTR_LEN }>("EUR/USD"),
        asset: cstr::<{ dbn::ASSET_CSTR_LEN }>("EURUSD"),
        currency: cstr::<4>("USD"),
        min_price_increment: 10_000,
        unit_of_measure_qty: 1_000_000_000,
        min_lot_size_round_lot: 1,
        ..Default::default()
    };

    let instrument_id = InstrumentId::from("EURUSD.FX");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("FX spot should decode")
        .expect("FX spot should return an instrument");

    let InstrumentAny::CurrencyPair(pair) = result else {
        panic!("Expected CurrencyPair");
    };
    assert_eq!(pair.id, instrument_id);
    assert_eq!(pair.raw_symbol.as_str(), "EUR/USD");
    assert_eq!(pair.base_currency, Currency::from("EUR"));
    assert_eq!(pair.quote_currency, Currency::from("USD"));
    assert_eq!(pair.ts_init, 0);
}

#[rstest]
fn test_decode_instrument_def_msg_unparsable_fx_spot_returns_none() {
    let msg = dbn::InstrumentDefMsg {
        hd: dbn::RecordHeader::new::<dbn::InstrumentDefMsg>(
            dbn::enums::rtype::INSTRUMENT_DEF,
            1,
            1,
            1_000_000_000,
        ),
        ts_recv: 1_000_000_000,
        instrument_class: b'X' as c_char,
        raw_symbol: cstr::<{ dbn::SYMBOL_CSTR_LEN }>("INVALID"),
        asset: cstr::<{ dbn::ASSET_CSTR_LEN }>("INVALID"),
        currency: cstr::<4>("ZZZ"),
        ..Default::default()
    };

    let instrument_id = InstrumentId::from("INVALID.FX");
    let result = decode_instrument_def_msg(&msg, instrument_id, Some(0.into()), None)
        .expect("unparsable FX spot should not abort the batch");

    assert!(result.is_none());
}

#[rstest]
#[case::volatility(14, DatabentoStatisticType::Volatility)]
#[case::delta(15, DatabentoStatisticType::Delta)]
#[case::uncrossing_price(16, DatabentoStatisticType::UncrossingPrice)]
#[case::upper_price_limit(17, DatabentoStatisticType::UpperPriceLimit)]
#[case::lower_price_limit(18, DatabentoStatisticType::LowerPriceLimit)]
#[case::block_volume(19, DatabentoStatisticType::BlockVolume)]
#[case::indicative_close(20, DatabentoStatisticType::IndicativeClosePrice)]
fn test_decode_statistics_msg_dbn_058_stat_types(
    #[case] stat_type_raw: u16,
    #[case] expected: DatabentoStatisticType,
) {
    // Regression: dbn 0.58 added stat types 14-20 (Volatility..IndicativeClosePrice)
    let msg = dbn::StatMsg {
        hd: dbn::RecordHeader::new::<dbn::StatMsg>(
            dbn::enums::rtype::STATISTICS,
            1,
            1,
            1_000_000_000,
        ),
        ts_recv: 1_000_000_000,
        ts_ref: 1_000_000_000,
        stat_type: stat_type_raw,
        update_action: 1, // Added
        price: 100_000_000_000,
        ..Default::default()
    };

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let statistics = decode_statistics_msg(&msg, instrument_id, 2, Some(0.into()))
        .expect("decoder should accept dbn 0.58 stat types")
        .expect("known stat type should produce a statistics record");
    assert_eq!(statistics.stat_type, expected);
    assert_eq!(
        statistics.update_action,
        DatabentoStatisticUpdateAction::Added
    );
}

#[rstest]
#[case::venue_specific_volume1(10_001)]
#[case::venue_specific_price1(10_002)]
#[case::unknown_future(12_345)]
fn test_decode_statistics_msg_unknown_stat_type_returns_none(#[case] stat_type_raw: u16) {
    // Wire values 10001/10002 exceed the u8 Arrow column width; must skip not bail
    let msg = dbn::StatMsg {
        hd: dbn::RecordHeader::new::<dbn::StatMsg>(
            dbn::enums::rtype::STATISTICS,
            1,
            1,
            1_000_000_000,
        ),
        ts_recv: 1_000_000_000,
        ts_ref: 1_000_000_000,
        stat_type: stat_type_raw,
        update_action: 1,
        price: 100_000_000_000,
        ..Default::default()
    };

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let result = decode_statistics_msg(&msg, instrument_id, 2, Some(0.into()))
        .expect("decoder should not bail on unknown stat type");
    assert!(result.is_none());
}

#[rstest]
#[case(13, 100_125_000_000, "100.125", 2, 9)]
#[case(14, 12_345_678, "0.012345678", 2, 9)]
#[case(15, 123_456_789, "0.123456789", 2, 9)]
#[case(10, 100_000_000_000, "100.00", 2, 9)]
#[case(13, 100_125_000_000, "100.125", FIXED_PRECISION, FIXED_PRECISION)]
fn test_decode_statistics_preserves_finer_price_precision(
    #[case] stat_type: u16,
    #[case] raw: i64,
    #[case] expected: &str,
    #[case] configured_precision: u8,
    #[case] precision: u8,
) {
    let msg = dbn::StatMsg {
        hd: dbn::RecordHeader::new::<dbn::StatMsg>(
            dbn::enums::rtype::STATISTICS,
            1,
            1,
            1_000_000_000,
        ),
        ts_recv: 1_000_000_001,
        ts_ref: 1_000_000_002,
        stat_type,
        update_action: 1,
        price: raw,
        ..Default::default()
    };

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let statistics =
        decode_statistics_msg(&msg, instrument_id, configured_precision, Some(0.into()))
            .unwrap()
            .unwrap();
    let price = statistics.price.unwrap();

    assert_eq!(price.raw(), Price::from(expected).raw());
    assert_eq!(price.precision, precision);
}

#[rstest]
fn test_decode_statistics_msg() {
    let path = test_data_path().join("test_data.statistics.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::StatMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let statistics = decode_statistics_msg(msg, instrument_id, 2, Some(0.into()))
        .unwrap()
        .expect("fixture stat type should map to a Nautilus variant");

    assert_eq!(statistics.instrument_id, instrument_id);
    assert_eq!(statistics.stat_type, DatabentoStatisticType::LowestOffer);
    assert_eq!(
        statistics.update_action,
        DatabentoStatisticUpdateAction::Added
    );
    assert_eq!(statistics.price, Some(Price::from("100.00")));
    assert_eq!(statistics.quantity, None);
    assert_eq!(statistics.channel_id, 13);
    assert_eq!(statistics.stat_flags, 255);
    assert_eq!(statistics.sequence, 2);
    assert_eq!(statistics.ts_ref, 18_446_744_073_709_551_615);
    assert_eq!(statistics.ts_in_delta, 26961);
    assert_eq!(statistics.ts_event, msg.hd.ts_event);
    assert_eq!(statistics.ts_recv, msg.ts_recv);
    assert_eq!(statistics.ts_init, 0);
}

#[rstest]
fn test_decode_cmbp1_msg() {
    let path = test_data_path().join("test_data.cmbp-1.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::Cmbp1Msg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (maybe_quote, trade) =
        decode_cmbp1_msg(msg, instrument_id, 2, Some(0.into()), true).unwrap();
    let quote = maybe_quote.expect("Expected valid quote");

    assert_eq!(quote.instrument_id, instrument_id);
    assert!(quote.bid_price.is_positive());
    assert!(quote.ask_price.is_positive());
    assert!(quote.bid_size.is_positive());
    assert!(quote.ask_size.is_positive());
    assert_eq!(quote.ts_event, msg.ts_recv);
    assert_eq!(quote.ts_init, 0);

    // Check if trade is present based on action
    if is_trade_msg(msg.action) {
        assert!(trade.is_some());
        let trade = trade.unwrap();
        assert_eq!(trade.instrument_id, instrument_id);
    } else {
        assert!(trade.is_none());
    }
}

#[rstest]
fn test_decode_cbbo_1s_msg() {
    let path = test_data_path().join("test_data.cbbo-1s.dbn.zst");
    let mut dbn_stream = Decoder::from_zstd_file(path)
        .unwrap()
        .decode_stream::<dbn::CbboMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let maybe_quote = decode_cbbo_msg(msg, instrument_id, 2, Some(0.into())).unwrap();
    let quote = maybe_quote.expect("Expected valid quote");

    assert_eq!(quote.instrument_id, instrument_id);
    assert!(quote.bid_price.is_positive());
    assert!(quote.ask_price.is_positive());
    assert!(quote.bid_size.is_positive());
    assert!(quote.ask_size.is_positive());
    assert_eq!(quote.ts_event, msg.ts_recv);
    assert_eq!(quote.ts_init, 0);
}

#[rstest]
fn test_decode_mbp10_msg_with_all_levels() {
    let mut msg = dbn::Mbp10Msg::default();
    for (i, level) in msg.levels.iter_mut().enumerate() {
        level.bid_px = 100_000_000_000 - i as i64 * 10_000_000;
        level.ask_px = 100_010_000_000 + i as i64 * 10_000_000;
        level.bid_sz = 10 + i as u32;
        level.ask_sz = 10 + i as u32;
        level.bid_ct = 1 + i as u32;
        level.ask_ct = 1 + i as u32;
    }
    msg.ts_recv = 1_609_160_400_000_704_060;

    let instrument_id = InstrumentId::from("TEST.VENUE");
    let result = decode_mbp10_msg(&msg, instrument_id, 2, None);

    assert!(result.is_ok());
    let depth = result.unwrap();
    assert_eq!(depth.bids.len(), 10);
    assert_eq!(depth.asks.len(), 10);
    assert_eq!(depth.bid_counts.len(), 10);
    assert_eq!(depth.ask_counts.len(), 10);
}

#[rstest]
fn test_decode_mbp10_msg_with_undefined_levels() {
    let mut msg = dbn::Mbp10Msg::default();
    for (i, level) in msg.levels.iter_mut().enumerate() {
        level.bid_px = 100_000_000_000 - i as i64 * 10_000_000;
        level.ask_px = 100_010_000_000 + i as i64 * 10_000_000;
        level.bid_sz = 10 + i as u32;
        level.ask_sz = 10 + i as u32;
        level.bid_ct = 1 + i as u32;
        level.ask_ct = 1 + i as u32;
    }
    // Levels 5 (bid) and 7 (ask) are undefined per Databento sentinel.
    msg.levels[5].bid_px = i64::MAX;
    msg.levels[5].bid_sz = 0;
    msg.levels[5].bid_ct = 0;
    msg.levels[7].ask_px = i64::MAX;
    msg.levels[7].ask_sz = 0;
    msg.levels[7].ask_ct = 0;
    msg.hd.ts_event = 1_609_160_400_000_700_000;
    msg.ts_recv = 1_609_160_400_000_704_060;
    msg.sequence = 42;
    msg.flags = dbn::FlagSet::empty().set_snapshot();

    let instrument_id = InstrumentId::from("TEST.VENUE");
    let depth = decode_mbp10_msg(&msg, instrument_id, 2, None).unwrap();

    let expected_bids = [
        ("100.00", 10),
        ("99.99", 11),
        ("99.98", 12),
        ("99.97", 13),
        ("99.96", 14),
        ("99.94", 16),
        ("99.93", 17),
        ("99.92", 18),
        ("99.91", 19),
    ];
    let expected_asks = [
        ("100.01", 10),
        ("100.02", 11),
        ("100.03", 12),
        ("100.04", 13),
        ("100.05", 14),
        ("100.06", 15),
        ("100.07", 16),
        ("100.09", 18),
        ("100.10", 19),
    ];

    assert_eq!(depth.instrument_id, instrument_id);
    assert_eq!(depth.bids.len(), expected_bids.len());
    assert_eq!(depth.asks.len(), expected_asks.len());
    assert_eq!(depth.bid_counts.as_slice(), &[1, 2, 3, 4, 5, 7, 8, 9, 10]);
    assert_eq!(depth.ask_counts.as_slice(), &[1, 2, 3, 4, 5, 6, 7, 9, 10]);
    for (order, (price, size)) in depth.bids.iter().zip(expected_bids) {
        assert_eq!(order.side, Some(OrderSide::Buy));
        assert_eq!(order.price, Price::from(price));
        assert_eq!(order.price.precision, 2);
        assert_eq!(order.size, Quantity::from(size));
        assert_eq!(order.order_id, 0);
    }

    for (order, (price, size)) in depth.asks.iter().zip(expected_asks) {
        assert_eq!(order.side, Some(OrderSide::Sell));
        assert_eq!(order.price, Price::from(price));
        assert_eq!(order.price.precision, 2);
        assert_eq!(order.size, Quantity::from(size));
        assert_eq!(order.order_id, 0);
    }
    assert_eq!(depth.flags, msg.flags.raw());
    assert_eq!(depth.sequence, u64::from(msg.sequence));
    assert_eq!(depth.ts_event, UnixNanos::from(msg.ts_recv));
    assert_eq!(depth.ts_init, UnixNanos::from(msg.ts_recv));
}

#[rstest]
fn test_decode_tcbbo_msg() {
    let mut tcbbo_msg = dbn::TcbboMsg::default_for_schema(dbn::Schema::Tcbbo);
    tcbbo_msg.hd.instrument_id = 1;
    tcbbo_msg.hd.ts_event = 1_000_000_000;
    tcbbo_msg.price = 3_702_500_000_000;
    tcbbo_msg.size = 10;
    tcbbo_msg.action = b'T' as c_char;
    tcbbo_msg.side = b'A' as c_char;
    tcbbo_msg.ts_recv = 1_000_000_000;
    tcbbo_msg.levels[0].bid_px = 3_702_000_000_000;
    tcbbo_msg.levels[0].ask_px = 3_703_000_000_000;
    tcbbo_msg.levels[0].bid_sz = 20;
    tcbbo_msg.levels[0].ask_sz = 30;

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let (maybe_quote, trade) =
        decode_tcbbo_msg(&tcbbo_msg, instrument_id, 2, Some(0.into())).unwrap();
    let quote = maybe_quote.expect("Expected valid quote");

    assert_eq!(quote.instrument_id, instrument_id);
    assert!(quote.bid_price.is_positive());
    assert!(quote.ask_price.is_positive());
    assert!(quote.bid_size.is_positive());
    assert!(quote.ask_size.is_positive());
    assert_eq!(quote.ts_event, tcbbo_msg.ts_recv);
    assert_eq!(quote.ts_init, 0);

    assert_eq!(trade.instrument_id, instrument_id);
    assert_eq!(trade.price, Price::from("3702.50"));
    assert_eq!(trade.size, quantity(10));
    assert_eq!(trade.ts_event, tcbbo_msg.ts_recv);
    assert_eq!(trade.ts_init, 0);
}

#[rstest]
fn test_decode_record_routes_tcbbo_rtype_to_trade_decode() {
    let mut msg = dbn::TcbboMsg::default_for_schema(dbn::Schema::Tcbbo);
    msg.hd.instrument_id = 1;
    msg.hd.ts_event = 1_000_000_000;
    msg.price = 3_702_500_000_000;
    msg.size = 10;
    msg.action = b'T' as c_char;
    msg.side = b'A' as c_char;
    msg.ts_recv = 1_000_000_000;
    msg.levels[0].bid_px = 3_702_000_000_000;
    msg.levels[0].ask_px = 3_703_000_000_000;
    msg.levels[0].bid_sz = 20;
    msg.levels[0].ask_sz = 30;

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let record_ref = dbn::RecordRef::from(&msg);
    let (data1, data2) =
        decode_record(&record_ref, instrument_id, 2, Some(0.into()), true, false).unwrap();

    assert!(matches!(data1, Some(Data::Quote(_))));
    let Some(Data::Trade(trade)) = data2 else {
        panic!("Expected TCBBO record to emit a trade");
    };
    assert_eq!(trade.instrument_id, instrument_id);
    assert_eq!(trade.price, Price::from("3702.50"));
    assert_eq!(trade.size, quantity(10));
}

#[rstest]
fn test_decode_record_cbbo_does_not_emit_trade_from_last_trade_fields() {
    let mut msg = dbn::CbboMsg::default_for_schema(dbn::Schema::Cbbo1S);
    msg.hd.instrument_id = 1;
    msg.price = 3_702_500_000_000;
    msg.size = 10;
    msg.ts_recv = 1_000_000_000;
    msg.levels[0].bid_px = 3_702_000_000_000;
    msg.levels[0].ask_px = 3_703_000_000_000;
    msg.levels[0].bid_sz = 20;
    msg.levels[0].ask_sz = 30;

    let instrument_id = InstrumentId::from("ESM4.GLBX");
    let record_ref = dbn::RecordRef::from(&msg);
    let (data1, data2) =
        decode_record(&record_ref, instrument_id, 2, Some(0.into()), true, false).unwrap();

    assert!(matches!(data1, Some(Data::Quote(_))));
    assert!(data2.is_none());
}

#[rstest]
fn test_decode_bar_type() {
    let mut msg = dbn::OhlcvMsg::default_for_schema(dbn::Schema::Ohlcv1S);
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    // Test 1-second bar
    msg.hd.rtype = 32;
    let bar_type = decode_bar_type(&msg, instrument_id).unwrap();
    assert_eq!(bar_type, BarType::from("ESM4.GLBX-1-SECOND-LAST-EXTERNAL"));

    // Test 1-minute bar
    msg.hd.rtype = 33;
    let bar_type = decode_bar_type(&msg, instrument_id).unwrap();
    assert_eq!(bar_type, BarType::from("ESM4.GLBX-1-MINUTE-LAST-EXTERNAL"));

    // Test 1-hour bar
    msg.hd.rtype = 34;
    let bar_type = decode_bar_type(&msg, instrument_id).unwrap();
    assert_eq!(bar_type, BarType::from("ESM4.GLBX-1-HOUR-LAST-EXTERNAL"));

    // Test 1-day bar
    msg.hd.rtype = 35;
    let bar_type = decode_bar_type(&msg, instrument_id).unwrap();
    assert_eq!(bar_type, BarType::from("ESM4.GLBX-1-DAY-LAST-EXTERNAL"));

    // Test unsupported rtype
    msg.hd.rtype = 99;
    let result = decode_bar_type(&msg, instrument_id);
    assert!(result.is_err());
}

#[rstest]
fn test_decode_ts_event_adjustment() {
    let mut msg = dbn::OhlcvMsg::default_for_schema(dbn::Schema::Ohlcv1S);

    // Test 1-second bar adjustment
    msg.hd.rtype = 32;
    let adjustment = decode_ts_event_adjustment(&msg).unwrap();
    assert_eq!(adjustment, BAR_CLOSE_ADJUSTMENT_1S);

    // Test 1-minute bar adjustment
    msg.hd.rtype = 33;
    let adjustment = decode_ts_event_adjustment(&msg).unwrap();
    assert_eq!(adjustment, BAR_CLOSE_ADJUSTMENT_1M);

    // Test 1-hour bar adjustment
    msg.hd.rtype = 34;
    let adjustment = decode_ts_event_adjustment(&msg).unwrap();
    assert_eq!(adjustment, BAR_CLOSE_ADJUSTMENT_1H);

    // Test 1-day bar adjustment
    msg.hd.rtype = 35;
    let adjustment = decode_ts_event_adjustment(&msg).unwrap();
    assert_eq!(adjustment, BAR_CLOSE_ADJUSTMENT_1D);

    // Test eod bar adjustment (same as 1d)
    msg.hd.rtype = 36;
    let adjustment = decode_ts_event_adjustment(&msg).unwrap();
    assert_eq!(adjustment, BAR_CLOSE_ADJUSTMENT_1D);

    // Test unsupported rtype
    msg.hd.rtype = 99;
    let result = decode_ts_event_adjustment(&msg);
    assert!(result.is_err());
}

#[rstest]
fn test_decode_record() {
    // Test with MBO message
    let path = test_data_path().join("test_data.mbo.dbn.zst");
    let decoder = Decoder::from_zstd_file(path).unwrap();
    let mut dbn_stream = decoder.decode_stream::<dbn::MboMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let record_ref = dbn::RecordRef::from(msg);
    let instrument_id = InstrumentId::from("ESM4.GLBX");

    let (data1, data2) =
        decode_record(&record_ref, instrument_id, 2, Some(0.into()), true, false).unwrap();

    assert!(data1.is_some());
    assert!(data2.is_none());

    // Test with Trade message
    let path = test_data_path().join("test_data.trades.dbn.zst");
    let decoder = Decoder::from_zstd_file(path).unwrap();
    let mut dbn_stream = decoder.decode_stream::<dbn::TradeMsg>();
    let msg = dbn_stream.next().unwrap().unwrap();

    let record_ref = dbn::RecordRef::from(msg);

    let (data1, data2) =
        decode_record(&record_ref, instrument_id, 2, Some(0.into()), true, false).unwrap();

    assert!(data1.is_some());
    assert!(data2.is_none());
    assert!(matches!(data1.unwrap(), Data::Trade(_)));
}
