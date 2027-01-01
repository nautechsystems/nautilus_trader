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

use std::num::NonZero;

use nautilus_core::UnixNanos;
use nautilus_model::{
    enums::{
        AggregationSource, AggressorSide, BarAggregation, BookAction, FromU16, GreeksConvention,
        InstrumentCloseType, MarketStatusAction, OrderSide, PriceType,
    },
    identifiers::{InstrumentId, Symbol, Venue},
    types::{Price, Quantity, fixed::FIXED_PRECISION, price::PriceRaw, quantity::QuantityRaw},
};
use rust_decimal::Decimal;
use ustr::Ustr;

use super::{
    super::{GroupSize16Encoding, SbeCursor, SbeDecodeError, SbeEncodeError, SbeWriter},
    MARKET_SCHEMA_ID, MARKET_SCHEMA_VERSION,
};
use crate::numeric::{raw_to_wire, wire_to_raw};

pub(super) const PRICE_BLOCK_LENGTH: u16 = 17;
pub(super) const QUANTITY_BLOCK_LENGTH: u16 = 17;
pub(super) const DECIMAL_BLOCK_LENGTH: u16 = 16;
pub(super) const BAR_TYPE_BLOCK_LENGTH: u16 = 7;
pub(super) const BOOK_ORDER_BLOCK_LENGTH: u16 = 43;
pub(super) const ORDER_BOOK_DELTA_GROUP_BLOCK_LENGTH: u16 = 69;
pub(super) const DEPTH10_LEVEL_BLOCK_LENGTH: u16 = 34;
pub(super) const DEPTH10_LEVEL_COUNT: usize = 10;
pub(super) const DEPTH10_COUNTS_BLOCK_LENGTH: usize =
    DEPTH10_LEVEL_COUNT * std::mem::size_of::<u32>();
pub(super) const HEADER_LENGTH: usize = 8;
pub(super) const GROUP_HEADER_16_LENGTH: usize = GroupSize16Encoding::ENCODED_LENGTH;

const VAR_STRING16_MAX_LEN: usize = (VAR_STRING16_NULL - 1) as usize;

#[derive(Clone, Copy, Debug)]
pub(in crate::sbe) struct MessageHeader {
    pub block_length: u16,
    pub template_id: u16,
    pub schema_id: u16,
    pub version: u16,
}

#[inline]
pub(super) fn encode_header(
    writer: &mut SbeWriter<'_>,
    block_length: u16,
    template_id: u16,
    schema_id: u16,
    version: u16,
) {
    writer.write_u16_le(block_length);
    writer.write_u16_le(template_id);
    writer.write_u16_le(schema_id);
    writer.write_u16_le(version);
}

#[inline]
pub(super) fn decode_header(cursor: &mut SbeCursor<'_>) -> Result<MessageHeader, SbeDecodeError> {
    cursor.require(HEADER_LENGTH)?;
    Ok(MessageHeader {
        block_length: cursor.read_u16_le()?,
        template_id: cursor.read_u16_le()?,
        schema_id: cursor.read_u16_le()?,
        version: cursor.read_u16_le()?,
    })
}

#[inline]
pub(super) fn validate_header(
    header: MessageHeader,
    expected_template_id: u16,
    expected_block_length: u16,
) -> Result<(), SbeDecodeError> {
    if header.block_length != expected_block_length {
        return Err(SbeDecodeError::InvalidBlockLength {
            expected: expected_block_length,
            actual: header.block_length,
        });
    }

    if header.template_id != expected_template_id {
        return Err(SbeDecodeError::UnknownTemplateId(header.template_id));
    }

    if header.schema_id != MARKET_SCHEMA_ID {
        return Err(SbeDecodeError::SchemaMismatch {
            expected: MARKET_SCHEMA_ID,
            actual: header.schema_id,
        });
    }

    if header.version != MARKET_SCHEMA_VERSION {
        return Err(SbeDecodeError::VersionMismatch {
            expected: MARKET_SCHEMA_VERSION,
            actual: header.version,
        });
    }

    Ok(())
}

#[inline]
pub(super) fn encode_price(writer: &mut SbeWriter<'_>, price: &Price) {
    let raw_i128: i128 = raw_to_wire(price.raw());

    writer.write_i128_le(raw_i128);
    writer.write_u8(price.precision);
}

#[inline]
pub(super) fn decode_price(cursor: &mut SbeCursor<'_>) -> Result<Price, SbeDecodeError> {
    let raw_i128 = cursor.read_i128_le()?;
    let precision = cursor.read_u8()?;
    validate_precision("Price.precision", precision)?;

    let raw: PriceRaw =
        wire_to_raw(raw_i128).ok_or(SbeDecodeError::NumericOverflow { type_name: "Price" })?;

    Price::from_raw_checked(raw, precision)
        .map_err(|_| SbeDecodeError::InvalidValue { field: "Price" })
}

#[inline]
pub(super) fn encode_quantity(writer: &mut SbeWriter<'_>, quantity: &Quantity) {
    let raw_u128: u128 = raw_to_wire(quantity.raw());

    writer.write_u128_le(raw_u128);
    writer.write_u8(quantity.precision);
}

#[inline]
pub(super) fn decode_quantity(cursor: &mut SbeCursor<'_>) -> Result<Quantity, SbeDecodeError> {
    let raw_u128 = cursor.read_u128_le()?;
    let precision = cursor.read_u8()?;
    validate_precision("Quantity.precision", precision)?;

    let raw: QuantityRaw = wire_to_raw(raw_u128).ok_or(SbeDecodeError::NumericOverflow {
        type_name: "Quantity",
    })?;

    Quantity::from_raw_checked(raw, precision)
        .map_err(|_| SbeDecodeError::InvalidValue { field: "Quantity" })
}

#[inline]
pub(super) fn encode_decimal(writer: &mut SbeWriter<'_>, value: &Decimal) {
    writer.write_bytes(&value.serialize());
}

pub(super) fn decode_decimal(cursor: &mut SbeCursor<'_>) -> Result<Decimal, SbeDecodeError> {
    Ok(Decimal::deserialize(cursor.read_u128_le()?.to_le_bytes()))
}

#[inline]
pub(super) fn encode_unix_nanos(writer: &mut SbeWriter<'_>, value: UnixNanos) {
    writer.write_u64_le(*value);
}

#[inline]
pub(super) fn decode_unix_nanos(cursor: &mut SbeCursor<'_>) -> Result<UnixNanos, SbeDecodeError> {
    Ok(cursor.read_u64_le()?.into())
}

#[inline]
pub(super) fn encode_instrument_id(
    writer: &mut SbeWriter<'_>,
    instrument_id: &InstrumentId,
) -> Result<(), SbeEncodeError> {
    encode_var_string16(writer, "InstrumentId.symbol", instrument_id.symbol.as_str())?;
    encode_var_string16(writer, "InstrumentId.venue", instrument_id.venue.as_str())
}

#[inline]
pub(super) fn decode_instrument_id(
    cursor: &mut SbeCursor<'_>,
) -> Result<InstrumentId, SbeDecodeError> {
    let symbol = Symbol::new_checked(cursor.read_var_string16_ref()?).map_err(|_| {
        SbeDecodeError::InvalidValue {
            field: "InstrumentId.symbol",
        }
    })?;
    let venue = Venue::new_checked(cursor.read_var_string16_ref()?).map_err(|_| {
        SbeDecodeError::InvalidValue {
            field: "InstrumentId.venue",
        }
    })?;
    Ok(InstrumentId::new(symbol, venue))
}

// Sentinel length that marks a var-string16 slot as absent (None)
const VAR_STRING16_NULL: u16 = u16::MAX;

#[inline]
pub(super) fn encode_optional_ustr(
    writer: &mut SbeWriter<'_>,
    field: &'static str,
    value: Option<Ustr>,
) -> Result<(), SbeEncodeError> {
    match value {
        None => {
            writer.write_u16_le(VAR_STRING16_NULL);
            Ok(())
        }
        Some(s) => encode_var_string16(writer, field, s.as_str()),
    }
}

pub(super) fn decode_optional_ustr(
    cursor: &mut SbeCursor<'_>,
) -> Result<Option<Ustr>, SbeDecodeError> {
    let len = cursor.read_u16_le()?;
    if len == VAR_STRING16_NULL {
        return Ok(None);
    }

    let bytes = cursor.read_bytes(usize::from(len))?;
    let s = std::str::from_utf8(bytes).map_err(|_| SbeDecodeError::InvalidUtf8)?;
    Ok(Some(Ustr::from(s)))
}

#[inline]
pub(super) fn encode_group_header_16(
    writer: &mut SbeWriter<'_>,
    group: &'static str,
    count: usize,
    block_length: u16,
) -> Result<(), SbeEncodeError> {
    let count_u16 = u16::try_from(count).map_err(|_| SbeEncodeError::GroupSizeTooLarge {
        group,
        count,
        max: u16::MAX as u32,
    })?;

    writer.write_u16_le(block_length);
    writer.write_u16_le(count_u16);
    Ok(())
}

// Accepts any `u16` count, as `encode_group_header_16` can write, and checks that the buffer holds
// the fixed blocks before the caller allocates.
#[inline]
pub(super) fn decode_group_header_16(
    cursor: &mut SbeCursor<'_>,
    block_length: u16,
) -> Result<usize, SbeDecodeError> {
    let actual = cursor.read_u16_le()?;
    let count = usize::from(cursor.read_u16_le()?);

    if actual != block_length {
        return Err(SbeDecodeError::InvalidBlockLength {
            expected: block_length,
            actual,
        });
    }

    cursor.require(count * usize::from(block_length))?;
    Ok(count)
}

#[inline]
pub(super) fn encode_var_string16(
    writer: &mut SbeWriter<'_>,
    field: &'static str,
    value: &str,
) -> Result<(), SbeEncodeError> {
    let len = value.len();
    if len > VAR_STRING16_MAX_LEN {
        return Err(SbeEncodeError::StringTooLong {
            field,
            len,
            max: VAR_STRING16_MAX_LEN,
        });
    }

    writer.write_u16_le(len as u16);
    writer.write_bytes(value.as_bytes());
    Ok(())
}

#[inline]
pub(super) fn encoded_instrument_id_size(instrument_id: &InstrumentId) -> usize {
    encoded_var_string16_size(instrument_id.symbol.as_str())
        + encoded_var_string16_size(instrument_id.venue.as_str())
}

#[inline]
pub(super) fn encoded_optional_ustr_size(value: Option<Ustr>) -> usize {
    match value {
        None => std::mem::size_of::<u16>(),
        Some(s) => encoded_var_string16_size(s.as_str()),
    }
}

#[inline]
pub(super) fn encoded_var_string16_size(value: &str) -> usize {
    std::mem::size_of::<u16>() + value.len()
}

pub(super) fn validate_precision(field: &'static str, precision: u8) -> Result<(), SbeDecodeError> {
    if precision > FIXED_PRECISION {
        return Err(SbeDecodeError::InvalidValue { field });
    }
    Ok(())
}

// Sentinel byte that marks an optional bool as absent (None)
const OPTIONAL_BOOL_NULL: u8 = 0xff;

#[must_use]
pub(super) fn encode_optional_bool(value: Option<bool>) -> u8 {
    match value {
        None => OPTIONAL_BOOL_NULL,
        Some(true) => 1,
        Some(false) => 0,
    }
}

pub(super) fn decode_optional_bool(
    cursor: &mut SbeCursor<'_>,
    field: &'static str,
) -> Result<Option<bool>, SbeDecodeError> {
    match cursor.read_u8()? {
        0 => Ok(Some(false)),
        1 => Ok(Some(true)),
        OPTIONAL_BOOL_NULL => Ok(None),
        _ => Err(SbeDecodeError::InvalidValue { field }),
    }
}

#[inline]
pub(super) fn decode_aggressor_side(
    cursor: &mut SbeCursor<'_>,
) -> Result<AggressorSide, SbeDecodeError> {
    decode_enum_u8(cursor, "AggressorSide", AggressorSide::from_repr)
}

#[inline]
pub(super) fn decode_book_action(cursor: &mut SbeCursor<'_>) -> Result<BookAction, SbeDecodeError> {
    decode_enum_u8(cursor, "BookAction", BookAction::from_repr)
}

#[inline]
pub(super) fn decode_order_side(
    cursor: &mut SbeCursor<'_>,
) -> Result<Option<OrderSide>, SbeDecodeError> {
    let value = cursor.read_u8()?;
    match value {
        0 => Ok(None),
        1 => Ok(Some(OrderSide::Buy)),
        2 => Ok(Some(OrderSide::Sell)),
        _ => Err(SbeDecodeError::InvalidEnumValue {
            type_name: "Option<OrderSide>",
            value: u16::from(value),
        }),
    }
}

pub(super) fn decode_instrument_close_type(
    cursor: &mut SbeCursor<'_>,
) -> Result<InstrumentCloseType, SbeDecodeError> {
    decode_enum_u8(
        cursor,
        "InstrumentCloseType",
        InstrumentCloseType::from_repr,
    )
}

pub(super) fn decode_greeks_convention(
    cursor: &mut SbeCursor<'_>,
) -> Result<GreeksConvention, SbeDecodeError> {
    decode_enum_u8(cursor, "GreeksConvention", GreeksConvention::from_repr)
}

pub(super) fn decode_market_status_action(
    cursor: &mut SbeCursor<'_>,
) -> Result<MarketStatusAction, SbeDecodeError> {
    let value = cursor.read_u16_le()?;
    MarketStatusAction::from_u16(value).ok_or(SbeDecodeError::InvalidEnumValue {
        type_name: "MarketStatusAction",
        value,
    })
}

pub(super) fn decode_aggregation_source(
    cursor: &mut SbeCursor<'_>,
) -> Result<AggregationSource, SbeDecodeError> {
    decode_enum_u8(cursor, "AggregationSource", AggregationSource::from_repr)
}

pub(super) fn decode_bar_aggregation(
    cursor: &mut SbeCursor<'_>,
) -> Result<BarAggregation, SbeDecodeError> {
    decode_enum_u8(cursor, "BarAggregation", BarAggregation::from_repr)
}

pub(super) fn decode_price_type(cursor: &mut SbeCursor<'_>) -> Result<PriceType, SbeDecodeError> {
    decode_enum_u8(cursor, "PriceType", PriceType::from_repr)
}

#[inline]
fn decode_enum_u8<T>(
    cursor: &mut SbeCursor<'_>,
    type_name: &'static str,
    from_repr: impl Fn(usize) -> Option<T>,
) -> Result<T, SbeDecodeError> {
    let value = cursor.read_u8()?;
    from_repr(usize::from(value)).ok_or(SbeDecodeError::InvalidEnumValue {
        type_name,
        value: u16::from(value),
    })
}

pub(super) fn decode_non_zero_step(step_raw: u32) -> Result<NonZero<usize>, SbeDecodeError> {
    let step = usize::try_from(step_raw).map_err(|_| SbeDecodeError::NumericOverflow {
        type_name: "BarSpecification.step",
    })?;
    NonZero::new(step).ok_or(SbeDecodeError::InvalidValue {
        field: "BarSpecification.step",
    })
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    type DecodeEnum = fn(&[u8]) -> Result<(), SbeDecodeError>;

    #[rstest]
    #[case::aggressor_side(
        |buf: &[u8]| decode_aggressor_side(&mut SbeCursor::new(buf)).map(drop),
        "AggressorSide"
    )]
    #[case::book_action(|buf: &[u8]| decode_book_action(&mut SbeCursor::new(buf)).map(drop), "BookAction")]
    #[case::instrument_close_type(
        |buf: &[u8]| decode_instrument_close_type(&mut SbeCursor::new(buf)).map(drop),
        "InstrumentCloseType"
    )]
    #[case::greeks_convention(
        |buf: &[u8]| decode_greeks_convention(&mut SbeCursor::new(buf)).map(drop),
        "GreeksConvention"
    )]
    #[case::aggregation_source(
        |buf: &[u8]| decode_aggregation_source(&mut SbeCursor::new(buf)).map(drop),
        "AggregationSource"
    )]
    #[case::bar_aggregation(
        |buf: &[u8]| decode_bar_aggregation(&mut SbeCursor::new(buf)).map(drop),
        "BarAggregation"
    )]
    #[case::price_type(|buf: &[u8]| decode_price_type(&mut SbeCursor::new(buf)).map(drop), "PriceType")]
    fn test_decode_enum_rejects_unknown_value(
        #[case] decode: DecodeEnum,
        #[case] type_name: &'static str,
    ) {
        let result = decode(&[u8::MAX]);

        assert_eq!(
            result,
            Err(SbeDecodeError::InvalidEnumValue {
                type_name,
                value: u16::from(u8::MAX),
            })
        );
    }

    #[rstest]
    #[case(-1)]
    #[case(1)]
    fn test_decode_price_rejects_spurious_digits(#[case] raw: PriceRaw) {
        let wire: i128 = raw_to_wire(raw);
        let mut bytes = wire.to_le_bytes().to_vec();
        bytes.push(0);
        let mut cursor = SbeCursor::new(&bytes);

        let result = decode_price(&mut cursor);

        assert_eq!(result, Err(SbeDecodeError::InvalidValue { field: "Price" }));
    }

    #[rstest]
    fn test_decode_quantity_rejects_spurious_digits() {
        let wire: u128 = raw_to_wire(QuantityRaw::from(1_u8));
        let mut bytes = wire.to_le_bytes().to_vec();
        bytes.push(0);
        let mut cursor = SbeCursor::new(&bytes);

        let result = decode_quantity(&mut cursor);

        assert_eq!(
            result,
            Err(SbeDecodeError::InvalidValue { field: "Quantity" })
        );
    }

    #[rstest]
    #[case(&[0, 0, 1, 0, b'X'], "InstrumentId.symbol")]
    #[case(&[1, 0, b' ', 1, 0, b'X'], "InstrumentId.symbol")]
    #[case(&[1, 0, b'A', 0, 0], "InstrumentId.venue")]
    #[case(&[1, 0, b'A', 2, 0, 0xC3, 0xA9], "InstrumentId.venue")]
    fn test_decode_instrument_id_rejects_invalid_components(
        #[case] bytes: &[u8],
        #[case] field: &'static str,
    ) {
        let mut cursor = SbeCursor::new(bytes);

        let result = decode_instrument_id(&mut cursor);

        assert_eq!(result, Err(SbeDecodeError::InvalidValue { field }));
    }
}
