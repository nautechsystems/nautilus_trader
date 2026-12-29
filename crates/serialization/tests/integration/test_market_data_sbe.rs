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

//! SBE serialization integration tests for market data types.

#![cfg(feature = "sbe")]
#![allow(
    clippy::unreadable_literal,
    reason = "wire-format fixture timestamps and IDs are easier to compare in raw form"
)]

use nautilus_model::{
    data::{
        Bar, BarSpecification, BarType, BookOrder, FundingRateUpdate, IndexPriceUpdate,
        InstrumentClose, InstrumentStatus, MarkPriceUpdate, OptionGreekValues, OptionGreeks,
        OrderBookDelta, OrderBookDeltas, OrderBookDepth, QuoteTick, TradeTick,
        stubs::{
            quote_ethusdt_binance, stub_bar, stub_delta, stub_deltas, stub_depth10,
            stub_instrument_close, stub_instrument_status, stub_trade_ethusdt_buy,
        },
    },
    enums::{
        AggregationSource, BarAggregation, BookAction, GreeksConvention, MarketStatusAction,
        OrderSide, PriceType,
    },
    identifiers::InstrumentId,
    types::{
        Price, Quantity, fixed::FIXED_PRECISION, price::PRICE_UNDEF, quantity::QUANTITY_UNDEF,
    },
};
use nautilus_serialization::sbe::{
    DataAny, FromSbe, FromSbeReuse, SbeDecodeError, SbeEncodeError, ToSbe,
};
use rstest::rstest;
use rust_decimal_macros::dec;
use ustr::Ustr;

macro_rules! sbe_roundtrip_test {
    ($name:ident, $value:expr, $ty:ty) => {
        #[rstest]
        fn $name() {
            let value: $ty = $value;
            let bytes = value.to_sbe().unwrap();
            let decoded = <$ty>::from_sbe(&bytes).unwrap();
            assert_eq!(value, decoded);
            assert_eq!(&bytes[6..8], &u16::from(FIXED_PRECISION).to_le_bytes());

            for version in [0_u16, 9, 16, 17] {
                if version == u16::from(FIXED_PRECISION) {
                    continue;
                }
                let mut incompatible = bytes.clone();
                incompatible[6..8].copy_from_slice(&version.to_le_bytes());
                assert_eq!(
                    <$ty>::from_sbe(&incompatible),
                    Err(SbeDecodeError::VersionMismatch {
                        expected: u16::from(FIXED_PRECISION),
                        actual: version,
                    })
                );
            }
        }
    };
}

sbe_roundtrip_test!(test_quote_tick_roundtrip, sample_quote_tick(), QuoteTick);
sbe_roundtrip_test!(test_delta_header_roundtrip, stub_delta(), OrderBookDelta);
sbe_roundtrip_test!(test_deltas_header_roundtrip, stub_deltas(), OrderBookDeltas);
sbe_roundtrip_test!(test_depth_header_roundtrip, stub_depth10(), OrderBookDepth);
sbe_roundtrip_test!(
    test_data_any_header_roundtrip,
    DataAny::Quote(sample_quote_tick()),
    DataAny
);
sbe_roundtrip_test!(
    test_trade_tick_roundtrip,
    stub_trade_ethusdt_buy(),
    TradeTick
);
sbe_roundtrip_test!(
    test_bar_type_roundtrip,
    BarType::new(
        InstrumentId::from("AAPL.XNAS"),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::Internal,
    ),
    BarType
);
sbe_roundtrip_test!(test_bar_roundtrip, stub_bar(), Bar);
sbe_roundtrip_test!(
    test_mark_price_update_roundtrip,
    sample_mark_price_update(),
    MarkPriceUpdate
);
sbe_roundtrip_test!(
    test_index_price_update_roundtrip,
    sample_index_price_update(),
    IndexPriceUpdate
);
sbe_roundtrip_test!(
    test_option_greeks_roundtrip,
    sample_option_greeks(),
    OptionGreeks
);
sbe_roundtrip_test!(
    test_instrument_close_roundtrip,
    stub_instrument_close(),
    InstrumentClose
);

#[rstest]
#[case(0, 83, SbeDecodeError::InvalidBlockLength { expected: 84, actual: 83 })]
#[case(2, 0, SbeDecodeError::UnknownTemplateId(0))]
#[case(4, 2, SbeDecodeError::SchemaMismatch { expected: 1, actual: 2 })]
#[case(6, 1, SbeDecodeError::VersionMismatch { expected: FIXED_PRECISION as u16, actual: 1 })]
fn test_quote_tick_rejects_invalid_header(
    #[case] offset: usize,
    #[case] value: u16,
    #[case] expected: SbeDecodeError,
) {
    let mut bytes = sample_quote_tick().to_sbe().unwrap();
    bytes[offset..offset + 2].copy_from_slice(&value.to_le_bytes());

    let result = QuoteTick::from_sbe(&bytes);

    assert_eq!(result, Err(expected));
}

#[rstest]
#[case("")]
#[case("\u{00E9}")]
#[case("ABCDEFGHIJKLMNOPQRSTUVWXYZ01234567890")]
fn test_trade_tick_rejects_invalid_trade_id(#[case] trade_id: &str) {
    let value = stub_trade_ethusdt_buy();
    let mut bytes = value.to_sbe().unwrap();
    let trade_id_offset = bytes.len() - value.trade_id.as_str().len() - 2;
    bytes.truncate(trade_id_offset);
    bytes.extend_from_slice(&(trade_id.len() as u16).to_le_bytes());
    bytes.extend_from_slice(trade_id.as_bytes());

    let result = TradeTick::from_sbe(&bytes);

    assert_eq!(
        result,
        Err(SbeDecodeError::InvalidValue {
            field: "TradeTick.trade_id",
        })
    );
}

#[rstest]
fn test_book_order_roundtrip() {
    let value = BookOrder::new(
        OrderSide::Buy,
        Price::from("100.50"),
        Quantity::from("10"),
        123_456,
    );

    let bytes = value.to_sbe().unwrap();
    let decoded = BookOrder::from_sbe(&bytes).unwrap();

    assert_book_order_fields(&value, &decoded);
}

#[rstest]
fn test_book_order_sentinels_roundtrip() {
    let value = BookOrder::new(
        OrderSide::Buy,
        Price::from_raw(PRICE_UNDEF, 0),
        Quantity::from_raw(QUANTITY_UNDEF, 0),
        123_456,
    );
    let bytes = value.to_sbe().unwrap();

    let decoded = BookOrder::from_sbe(&bytes).unwrap();

    assert_book_order_fields(&value, &decoded);
    assert_eq!(decoded.price.raw(), PRICE_UNDEF);
    assert_eq!(decoded.price.precision, 0);
    assert_eq!(decoded.size.raw(), QUANTITY_UNDEF);
    assert_eq!(decoded.size.precision, 0);
}

#[rstest]
fn test_sbe_resolved_raw_width_roundtrip() {
    // Price and Quantity raws exceed 64 bits only under high precision, so this pins decode to
    // the model's resolved alias rather than this crate's own feature.
    let value = BookOrder::new(
        OrderSide::Buy,
        Price::from("50000.00"),
        Quantity::from("20000.00"),
        123_456,
    );

    let bytes = value.to_sbe().unwrap();
    let decoded = BookOrder::from_sbe(&bytes).unwrap();

    assert_book_order_fields(&value, &decoded);
}

#[rstest]
fn test_order_book_delta_roundtrip() {
    let value = stub_delta();

    let bytes = value.to_sbe().unwrap();
    let decoded = OrderBookDelta::from_sbe(&bytes).unwrap();

    assert_order_book_delta_fields(&value, &decoded);
}

#[rstest]
fn test_order_book_deltas_roundtrip() {
    let value = stub_deltas();

    let bytes = value.to_sbe().unwrap();
    let decoded = OrderBookDeltas::from_sbe(&bytes).unwrap();

    assert_order_book_deltas_fields(&value, &decoded);
}

#[rstest]
fn test_order_book_deltas_preserve_delta_instrument_ids() {
    // Built as a literal because `OrderBookDeltas::new` rejects children whose
    // instrument ID differs from the wrapper's. The heterogeneity is the point
    // here: SBE encodes each child's own ID, and this pins that it survives a
    // round trip. Wrapper metadata matches what the constructor derives from
    // the last child.
    let value = OrderBookDeltas {
        instrument_id: InstrumentId::from("AAPL.XNAS"),
        deltas: vec![
            OrderBookDelta::new(
                InstrumentId::from("AAPL.XNAS"),
                BookAction::Add,
                BookOrder::new(
                    OrderSide::Buy,
                    Price::from("100.00"),
                    Quantity::from("10"),
                    1,
                ),
                0,
                1,
                10.into(),
                11.into(),
            ),
            OrderBookDelta::new(
                InstrumentId::from("MSFT.XNAS"),
                BookAction::Update,
                BookOrder::new(
                    OrderSide::Sell,
                    Price::from("101.00"),
                    Quantity::from("5"),
                    2,
                ),
                1,
                2,
                12.into(),
                13.into(),
            ),
        ],
        flags: 1,
        sequence: 2,
        ts_event: 12.into(),
        ts_init: 13.into(),
    };

    let bytes = value.to_sbe().unwrap();
    let decoded = OrderBookDeltas::from_sbe(&bytes).unwrap();

    assert_order_book_deltas_fields(&value, &decoded);
}

#[rstest]
#[case(0)]
#[case(if FIXED_PRECISION == 9 { 16 } else { 9 })]
fn test_order_book_deltas_reuse_rejects_precision_version(#[case] version: u16) {
    let value = stub_deltas();
    let mut bytes = value.to_sbe().unwrap();
    bytes[6..8].copy_from_slice(&version.to_le_bytes());
    let mut scratch = value.deltas.clone();

    let result = OrderBookDeltas::from_sbe_reuse(&bytes, &mut scratch);

    assert_eq!(
        result,
        Err(SbeDecodeError::VersionMismatch {
            expected: u16::from(FIXED_PRECISION),
            actual: version,
        })
    );
    assert_eq!(scratch, value.deltas);
}

#[rstest]
fn test_order_book_deltas_from_sbe_reuse_matches_from_sbe() {
    let value = stub_deltas();
    let bytes = value.to_sbe().unwrap();

    let mut scratch: Vec<OrderBookDelta> = Vec::new();
    let reused = OrderBookDeltas::from_sbe_reuse(&bytes, &mut scratch).unwrap();
    let plain = OrderBookDeltas::from_sbe(&bytes).unwrap();

    assert_order_book_deltas_fields(&reused, &plain);
    assert!(
        scratch.is_empty(),
        "scratch must be left empty after decode"
    );
}

#[rstest]
fn test_order_book_deltas_from_sbe_reuse_preserves_allocation() {
    let value = stub_deltas();
    let bytes = value.to_sbe().unwrap();

    let mut scratch: Vec<OrderBookDelta> = Vec::new();
    let first = OrderBookDeltas::from_sbe_reuse(&bytes, &mut scratch).unwrap();

    // Move the allocation back for the second decode; capacity should be reused.
    scratch = first.deltas;
    let cap_before = scratch.capacity();
    assert!(cap_before >= value.deltas.len());

    let second = OrderBookDeltas::from_sbe_reuse(&bytes, &mut scratch).unwrap();
    assert_eq!(second.deltas.capacity(), cap_before);
    assert_order_book_deltas_fields(&value, &second);
}

#[rstest]
fn test_order_book_deltas_snapshot_roundtrip_at_maximum_group_size() {
    let instrument_id = InstrumentId::from("BTCUSDT.BINANCE");
    let clear = OrderBookDelta::clear(instrument_id, 7, 11.into(), 13.into());

    let levels = (1..65_535_u64).map(|level| {
        let side = if level % 2 == 0 {
            OrderSide::Buy
        } else {
            OrderSide::Sell
        };

        let order = BookOrder::new(
            side,
            Price::from_decimal_dp(level.into(), 2).unwrap(),
            Quantity::from_decimal_dp(level.into(), 3).unwrap(),
            level,
        );

        OrderBookDelta::new(
            instrument_id,
            BookAction::Add,
            order,
            0,
            7,
            11.into(),
            13.into(),
        )
    });

    let value = OrderBookDeltas::new(
        instrument_id,
        std::iter::once(clear).chain(levels).collect(),
    );

    let bytes = value.to_sbe().unwrap();
    let decoded = OrderBookDeltas::from_sbe(&bytes).unwrap();

    assert_order_book_deltas_fields(&value, &decoded);
}

#[rstest]
fn test_order_book_deltas_rejects_invalid_group_block_length() {
    let deltas = stub_deltas();
    let mut bytes = deltas.to_sbe().unwrap();
    let offset = deltas_group_header_offset(&deltas);
    bytes[offset..offset + 2].copy_from_slice(&0_u16.to_le_bytes());

    let result = OrderBookDeltas::from_sbe(&bytes);

    assert_eq!(
        result,
        Err(SbeDecodeError::InvalidBlockLength {
            expected: 69,
            actual: 0,
        })
    );
}

#[rstest]
fn test_order_book_deltas_rejects_truncated_group_before_allocating() {
    let deltas = stub_deltas();
    let mut bytes = deltas.to_sbe().unwrap();
    let offset = deltas_group_header_offset(&deltas);
    bytes[offset + 2..offset + 4].copy_from_slice(&u16::MAX.to_le_bytes());
    let mut scratch = Vec::new();

    let result = OrderBookDeltas::from_sbe_reuse(&bytes, &mut scratch);

    assert_eq!(
        result,
        Err(SbeDecodeError::BufferTooShort {
            expected: offset + 4 + 69 * usize::from(u16::MAX),
            actual: bytes.len(),
        })
    );
    assert_eq!(scratch.capacity(), 0);
}

#[rstest]
fn test_order_book_deltas_rejects_group_above_maximum() {
    let mut value = stub_deltas();
    value.deltas = vec![stub_delta(); usize::from(u16::MAX) + 1];

    let result = value.to_sbe();

    assert_eq!(
        result,
        Err(SbeEncodeError::GroupSizeTooLarge {
            group: "OrderBookDeltas.deltas",
            count: 65_536,
            max: 65_535,
        })
    );
}

#[rstest]
fn test_order_book_depth_roundtrip() {
    let value = stub_depth10();

    let bytes = value.to_sbe().unwrap();
    let decoded = OrderBookDepth::from_sbe(&bytes).unwrap();

    assert_order_book_depth_matches_wire(&value, &decoded);
}

#[rstest]
#[case(0)]
#[case(9)]
#[case(11)]
#[case(10_001)]
fn test_depth_encoding_preserves_variable_depth(#[case] levels: usize) {
    let mut depth = stub_depth10();
    depth.bids.resize(levels, depth.bids[0]);
    depth.bid_counts.resize(levels, 1);
    let bytes = depth.to_sbe().unwrap();
    assert_order_book_depth_matches_wire(&depth, &OrderBookDepth::from_sbe(&bytes).unwrap());
    assert_data_any_roundtrip_matches_wire(DataAny::from(depth));
}

#[rstest]
fn test_depth_rejects_mismatched_counts() {
    let mut depth = stub_depth10();
    depth.bid_counts.pop();
    assert_eq!(
        depth.to_sbe().unwrap_err(),
        SbeEncodeError::InvalidGroupSize {
            group: "bid_counts",
            count: 9,
            expected: 10
        }
    );
}

#[rstest]
fn test_depth_rejects_oversized_group() {
    let mut depth = stub_depth10();
    let count = usize::from(u16::MAX) + 1;
    depth.bids.resize(count, depth.bids[0]);
    depth.bid_counts.resize(count, 9);
    assert_eq!(
        depth.to_sbe().unwrap_err(),
        SbeEncodeError::GroupSizeTooLarge {
            group: "OrderBookDepth.bids",
            count: 65_536,
            max: 65_535
        }
    );
}

#[rstest]
fn test_depth_full_rejects_every_truncation() {
    let bytes = stub_depth10().to_sbe().unwrap();
    for length in 0..bytes.len() {
        assert!(
            OrderBookDepth::from_sbe(&bytes[..length]).is_err(),
            "accepted length {length}"
        );
    }
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_depth_full_rejects_invalid_numeric_sentinel(#[case] quantity: bool) {
    let depth = stub_depth10();
    let mut bytes = depth.to_sbe().unwrap();
    let level = 8
        + 25
        + 4
        + depth.instrument_id.symbol.as_str().len()
        + depth.instrument_id.venue.as_str().len()
        + 4;

    #[allow(
        clippy::unnecessary_cast,
        reason = "model raw aliases can be 64-bit while SBE wire integers are always 128-bit"
    )]
    let (offset, raw) = if quantity {
        (level + 17, (QUANTITY_UNDEF as u128).to_le_bytes())
    } else {
        (level, (PRICE_UNDEF as i128).to_le_bytes())
    };

    bytes[offset..offset + 16].copy_from_slice(&raw);
    bytes[offset + 16] = 1;
    assert_eq!(
        OrderBookDepth::from_sbe(&bytes).unwrap_err(),
        SbeDecodeError::InvalidValue {
            field: if quantity { "Quantity" } else { "Price" }
        }
    );
}

#[rstest]
#[case(true)]
#[case(false)]
fn test_depth_full_rejects_wrong_side(#[case] bid: bool) {
    let mut depth = stub_depth10();
    if bid {
        depth.bids[0].side = Some(OrderSide::Sell);
    } else {
        depth.asks[0].side = Some(OrderSide::Buy);
    }

    let bytes = depth.to_sbe().unwrap();
    assert_eq!(
        OrderBookDepth::from_sbe(&bytes).unwrap_err(),
        SbeDecodeError::InvalidValue {
            field: "OrderBookDepth"
        }
    );
    assert!(DataAny::from_sbe(&DataAny::from(depth).to_sbe().unwrap()).is_err());
}

#[rstest]
#[case(false)]
#[case(true)]
fn test_depth_full_omits_absent_levels_with_counts(#[case] zero_size: bool) {
    let mut depth = stub_depth10();
    if zero_size {
        depth.bids[0].size = Quantity::from("0");
        depth.asks[1].size = Quantity::from("0");
    } else {
        depth.bids[0].side = None;
        depth.asks[1].side = None;
    }

    let decoded = OrderBookDepth::from_sbe(&depth.to_sbe().unwrap()).unwrap();
    let decoded_any = DataAny::from_sbe(&DataAny::from(depth.clone()).to_sbe().unwrap()).unwrap();
    depth.bids.remove(0);
    depth.bid_counts.remove(0);
    depth.asks.remove(1);
    depth.ask_counts.remove(1);
    assert_order_book_depth_matches_wire(&depth, &decoded);

    let DataAny::BookDepth(decoded_any) = decoded_any else {
        panic!("expected depth");
    };

    assert_order_book_depth_matches_wire(&depth, &decoded_any);
}

#[rstest]
fn test_funding_rate_update_roundtrip() {
    let value = sample_funding_rate_update();

    let bytes = value.to_sbe().unwrap();
    let decoded = FundingRateUpdate::from_sbe(&bytes).unwrap();

    assert_funding_rate_update_fields(&value, &decoded);
}

#[rstest]
fn test_funding_rate_update_roundtrip_without_optional_fields() {
    let value = FundingRateUpdate::new(
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        dec!(-0.00025),
        None,
        None,
        9876543210.into(),
        9876543211.into(),
    );

    let bytes = value.to_sbe().unwrap();
    let decoded = FundingRateUpdate::from_sbe(&bytes).unwrap();

    assert_funding_rate_update_fields(&value, &decoded);
}

#[rstest]
fn test_funding_rate_update_zero_values_roundtrip() {
    let value = FundingRateUpdate::new(
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        dec!(0.0001),
        Some(0),
        Some(0.into()),
        9876543210.into(),
        9876543211.into(),
    );

    let bytes = value.to_sbe().unwrap();
    let decoded = FundingRateUpdate::from_sbe(&bytes).unwrap();

    assert_eq!(decoded.interval, Some(0));
    assert_eq!(decoded.next_funding_ns, Some(0.into()));
}

#[rstest]
fn test_funding_rate_update_reserved_interval_returns_encode_error() {
    let value = FundingRateUpdate::new(
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        dec!(0.0001),
        Some(u16::MAX),
        None,
        9876543210.into(),
        9876543211.into(),
    );

    let result = value.to_sbe();

    assert_eq!(
        result,
        Err(SbeEncodeError::ReservedValue {
            field: "FundingRateUpdate.interval",
        })
    );
}

#[rstest]
fn test_funding_rate_update_reserved_next_funding_returns_encode_error() {
    let value = FundingRateUpdate::new(
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        dec!(0.0001),
        None,
        Some(u64::MAX.into()),
        9876543210.into(),
        9876543211.into(),
    );

    let result = value.to_sbe();

    assert_eq!(
        result,
        Err(SbeEncodeError::ReservedValue {
            field: "FundingRateUpdate.next_funding_ns",
        })
    );
}

#[rstest]
fn test_option_greeks_roundtrip_without_optional_fields() {
    let value = OptionGreeks {
        instrument_id: InstrumentId::from("ETH-30JUN23-2000-C.DERIBIT"),
        convention: GreeksConvention::BlackScholes,
        greeks: OptionGreekValues {
            delta: 0.12,
            gamma: 0.002,
            vega: 8.0,
            theta: -0.45,
            rho: 0.06,
        },
        mark_iv: None,
        bid_iv: None,
        ask_iv: None,
        underlying_price: None,
        open_interest: None,
        ts_event: 2234567890.into(),
        ts_init: 2234567891.into(),
    };

    let bytes = value.to_sbe().unwrap();
    let decoded = OptionGreeks::from_sbe(&bytes).unwrap();

    assert_eq!(value, decoded);
}

#[rstest]
fn test_option_greeks_roundtrip_with_zero_optional_fields() {
    let value = OptionGreeks {
        instrument_id: InstrumentId::from("ETH-30JUN23-2000-C.DERIBIT"),
        convention: GreeksConvention::BlackScholes,
        greeks: OptionGreekValues {
            delta: 0.12,
            gamma: 0.002,
            vega: 8.0,
            theta: -0.45,
            rho: 0.06,
        },
        mark_iv: Some(0.0),
        bid_iv: Some(0.0),
        ask_iv: Some(0.0),
        underlying_price: Some(0.0),
        open_interest: Some(0.0),
        ts_event: 2234567890.into(),
        ts_init: 2234567891.into(),
    };

    let bytes = value.to_sbe().unwrap();
    let decoded = OptionGreeks::from_sbe(&bytes).unwrap();

    assert_eq!(value, decoded);
}

#[rstest]
fn test_option_greeks_rejects_unknown_optional_mask_bits() {
    const OPTION_GREEKS_OPTIONAL_MASK_OFFSET: usize = 9;

    let mut bytes = sample_option_greeks().to_sbe().unwrap();
    bytes[OPTION_GREEKS_OPTIONAL_MASK_OFFSET] |= 0b1000_0000;

    let err = OptionGreeks::from_sbe(&bytes).unwrap_err();

    assert_eq!(
        err,
        SbeDecodeError::InvalidValue {
            field: "OptionGreeks.optional_mask",
        }
    );
}

#[rstest]
fn test_instrument_status_roundtrip() {
    let value = stub_instrument_status();

    let bytes = value.to_sbe().unwrap();
    let decoded = InstrumentStatus::from_sbe(&bytes).unwrap();

    assert_instrument_status_matches_wire(&value, &decoded);
}

#[rstest]
fn test_instrument_status_with_no_optional_fields() {
    let value = InstrumentStatus {
        instrument_id: InstrumentId::from("TSLA.NASDAQ"),
        action: MarketStatusAction::Trading,
        ts_event: 1234567890.into(),
        ts_init: 1234567891.into(),
        reason: None,
        trading_event: None,
        is_trading: None,
        is_quoting: None,
        is_short_sell_restricted: None,
    };

    let bytes = value.to_sbe().unwrap();
    let decoded = InstrumentStatus::from_sbe(&bytes).unwrap();

    assert_instrument_status_matches_wire(&value, &decoded);
}

#[rstest]
fn test_instrument_status_with_empty_strings() {
    let value = InstrumentStatus {
        instrument_id: InstrumentId::from("MSFT.NASDAQ"),
        action: MarketStatusAction::PreOpen,
        ts_event: 5555555555.into(),
        ts_init: 5555555556.into(),
        reason: Some(Ustr::from("")),
        trading_event: Some(Ustr::from("")),
        is_trading: Some(true),
        is_quoting: Some(false),
        is_short_sell_restricted: Some(false),
    };

    let bytes = value.to_sbe().unwrap();
    let decoded = InstrumentStatus::from_sbe(&bytes).unwrap();

    assert_instrument_status_matches_wire(&value, &decoded);
}

#[rstest]
#[case(None, None, None)]
#[case(Some(true), Some(true), Some(true))]
#[case(Some(false), Some(false), Some(false))]
#[case(Some(true), None, Some(false))]
#[case(None, Some(false), None)]
fn test_instrument_status_optional_bool_roundtrip(
    #[case] is_trading: Option<bool>,
    #[case] is_quoting: Option<bool>,
    #[case] is_short_sell_restricted: Option<bool>,
) {
    let value = InstrumentStatus {
        instrument_id: InstrumentId::from("AAPL.NASDAQ"),
        action: MarketStatusAction::Trading,
        ts_event: 1234567890.into(),
        ts_init: 1234567891.into(),
        reason: None,
        trading_event: None,
        is_trading,
        is_quoting,
        is_short_sell_restricted,
    };

    let bytes = value.to_sbe().unwrap();
    let decoded = InstrumentStatus::from_sbe(&bytes).unwrap();

    assert_eq!(value, decoded);
}

#[rstest]
fn test_bar_type_composite_roundtrip_matches_wire() {
    let value = BarType::new_composite(
        InstrumentId::from("AAPL.XNAS"),
        BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
        AggregationSource::Internal,
        5,
        BarAggregation::Minute,
        AggregationSource::External,
    );

    let bytes = value.to_sbe().unwrap();
    let decoded = BarType::from_sbe(&bytes).unwrap();

    assert_eq!(normalize_bar_type_wire(value), decoded);
}

#[rstest]
fn test_bar_with_composite_type_roundtrip_matches_wire() {
    let value = Bar::new(
        BarType::new_composite(
            InstrumentId::from("AAPL.XNAS"),
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
            AggregationSource::Internal,
            5,
            BarAggregation::Minute,
            AggregationSource::External,
        ),
        Price::from("150.00"),
        Price::from("151.00"),
        Price::from("149.00"),
        Price::from("150.50"),
        Quantity::from("1000"),
        123.into(),
        124.into(),
    );

    let bytes = value.to_sbe().unwrap();
    let decoded = Bar::from_sbe(&bytes).unwrap();

    assert_bar_matches_wire(&value, &decoded);
}

#[cfg(target_pointer_width = "64")]
#[rstest]
fn test_bar_type_step_overflow_returns_encode_error() {
    let value = BarType::new(
        InstrumentId::from("AAPL.XNAS"),
        BarSpecification::new(
            (u32::MAX as usize) + 1,
            BarAggregation::Tick,
            PriceType::Last,
        ),
        AggregationSource::Internal,
    );

    let err = value.to_sbe().unwrap_err();

    assert_eq!(
        err,
        SbeEncodeError::NumericOverflow {
            field: "BarSpecification.step",
        }
    );
}

#[rstest]
fn test_order_book_depth_header_block_length_matches_fixed_body() {
    let value = normalize_depth_wire(stub_depth10());

    let bytes = value.to_sbe().unwrap();
    let block_length = u16::from_le_bytes([bytes[0], bytes[1]]);

    assert_eq!(block_length, 785);
    assert_eq!(u16::from_le_bytes([bytes[2], bytes[3]]), 30_004);
    assert_order_book_depth_matches_wire(&value, &OrderBookDepth::from_sbe(&bytes).unwrap());
}

#[rstest]
fn test_data_any_quote_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(sample_quote_tick()));
}

#[rstest]
fn test_data_any_trade_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(stub_trade_ethusdt_buy()));
}

#[rstest]
fn test_data_any_bar_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(stub_bar()));
}

#[rstest]
fn test_data_any_mark_price_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(sample_mark_price_update()));
}

#[rstest]
fn test_data_any_index_price_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(sample_index_price_update()));
}

#[rstest]
fn test_data_any_funding_rate_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(sample_funding_rate_update()));
}

#[rstest]
fn test_data_any_option_greeks_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(sample_option_greeks()));
}

#[rstest]
fn test_data_any_instrument_status_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(stub_instrument_status()));
}

#[rstest]
fn test_data_any_instrument_close_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(stub_instrument_close()));
}

#[rstest]
fn test_data_any_order_book_delta_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(stub_delta()));
}

#[rstest]
fn test_data_any_order_book_deltas_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(stub_deltas()));
}

#[rstest]
fn test_data_any_order_book_depth_roundtrip() {
    assert_data_any_roundtrip_matches_wire(DataAny::from(stub_depth10()));
}

#[rstest]
fn test_data_any_rejects_unknown_variant() {
    const VARIANT_OFFSET: usize = 8;

    let mut bytes = DataAny::from(sample_quote_tick()).to_sbe().unwrap();
    bytes[VARIANT_OFFSET..VARIANT_OFFSET + 2].copy_from_slice(&u16::MAX.to_le_bytes());

    let result = DataAny::from_sbe(&bytes);

    assert_eq!(
        result,
        Err(SbeDecodeError::InvalidEnumValue {
            type_name: "DataAny",
            value: u16::MAX,
        })
    );
}

#[rstest]
fn test_to_sbe_into_reuses_buffer_and_clears_previous_bytes() {
    let larger = DataAny::from(stub_deltas());
    let smaller = DataAny::from(QuoteTick::default());
    let mut buf = Vec::new();

    larger.to_sbe_into(&mut buf).unwrap();
    let reused_capacity = buf.capacity();

    smaller.to_sbe_into(&mut buf).unwrap();

    assert_eq!(buf, smaller.to_sbe().unwrap());
    assert_eq!(buf.capacity(), reused_capacity);
}

fn sample_quote_tick() -> QuoteTick {
    let mut quote = quote_ethusdt_binance();
    quote.bid_size = Quantity::from("1.25000000");
    quote.ask_size = Quantity::from("2.50000000");
    quote
}

fn sample_mark_price_update() -> MarkPriceUpdate {
    MarkPriceUpdate::new(
        InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        Price::from("50000.50"),
        1234567890.into(),
        1234567891.into(),
    )
}

fn sample_index_price_update() -> IndexPriceUpdate {
    IndexPriceUpdate::new(
        InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        Price::from("50125.75"),
        1234567890.into(),
        1234567891.into(),
    )
}

fn sample_funding_rate_update() -> FundingRateUpdate {
    FundingRateUpdate::new(
        InstrumentId::from("BTCUSDT-PERP.BINANCE"),
        dec!(0.0001),
        Some(60),
        Some(1234567890.into()),
        1234567890.into(),
        1234567891.into(),
    )
}

fn sample_option_greeks() -> OptionGreeks {
    OptionGreeks {
        instrument_id: InstrumentId::from("BTC-30JUN23-40000-C.DERIBIT"),
        convention: GreeksConvention::PriceAdjusted,
        greeks: OptionGreekValues {
            delta: 0.525,
            gamma: 0.00032,
            vega: 12.25,
            theta: -0.72,
            rho: 0.18,
        },
        mark_iv: Some(0.52),
        bid_iv: None,
        ask_iv: Some(0.54),
        underlying_price: Some(41_500.25),
        open_interest: None,
        ts_event: 1234567892.into(),
        ts_init: 1234567893.into(),
    }
}

fn deltas_group_header_offset(deltas: &OrderBookDeltas) -> usize {
    8 + 25
        + 2
        + deltas.instrument_id.symbol.as_str().len()
        + 2
        + deltas.instrument_id.venue.as_str().len()
}

fn assert_book_order_fields(expected: &BookOrder, actual: &BookOrder) {
    assert_eq!(expected.side, actual.side);
    assert_eq!(expected.price, actual.price);
    assert_eq!(expected.size, actual.size);
    assert_eq!(expected.order_id, actual.order_id);
}

fn assert_order_book_delta_fields(expected: &OrderBookDelta, actual: &OrderBookDelta) {
    assert_eq!(expected.instrument_id, actual.instrument_id);
    assert_eq!(expected.action, actual.action);
    assert_book_order_fields(&expected.order, &actual.order);
    assert_eq!(expected.flags, actual.flags);
    assert_eq!(expected.sequence, actual.sequence);
    assert_eq!(expected.ts_event, actual.ts_event);
    assert_eq!(expected.ts_init, actual.ts_init);
}

fn assert_order_book_deltas_fields(expected: &OrderBookDeltas, actual: &OrderBookDeltas) {
    assert_eq!(expected.instrument_id, actual.instrument_id);
    assert_eq!(expected.flags, actual.flags);
    assert_eq!(expected.sequence, actual.sequence);
    assert_eq!(expected.ts_event, actual.ts_event);
    assert_eq!(expected.ts_init, actual.ts_init);
    assert_eq!(expected.deltas.len(), actual.deltas.len());

    for (expected_delta, actual_delta) in expected.deltas.iter().zip(&actual.deltas) {
        assert_order_book_delta_fields(expected_delta, actual_delta);
    }
}

fn assert_order_book_depth_matches_wire(expected: &OrderBookDepth, actual: &OrderBookDepth) {
    assert_eq!(expected.bids.len(), actual.bids.len());
    assert_eq!(expected.asks.len(), actual.asks.len());

    assert_eq!(expected.instrument_id, actual.instrument_id);
    assert_eq!(expected.bid_counts, actual.bid_counts);
    assert_eq!(expected.ask_counts, actual.ask_counts);
    assert_eq!(expected.flags, actual.flags);
    assert_eq!(expected.sequence, actual.sequence);
    assert_eq!(expected.ts_event, actual.ts_event);
    assert_eq!(expected.ts_init, actual.ts_init);

    for (expected_bid, actual_bid) in expected.bids.iter().zip(&actual.bids) {
        assert_book_order_fields(expected_bid, actual_bid);
    }

    for (expected_ask, actual_ask) in expected.asks.iter().zip(&actual.asks) {
        assert_book_order_fields(expected_ask, actual_ask);
    }
}

fn assert_funding_rate_update_fields(expected: &FundingRateUpdate, actual: &FundingRateUpdate) {
    assert_eq!(expected.instrument_id, actual.instrument_id);
    assert_eq!(expected.rate, actual.rate);
    assert_eq!(expected.interval, actual.interval);
    assert_eq!(expected.next_funding_ns, actual.next_funding_ns);
    assert_eq!(expected.ts_event, actual.ts_event);
    assert_eq!(expected.ts_init, actual.ts_init);
}

fn assert_instrument_status_matches_wire(expected: &InstrumentStatus, actual: &InstrumentStatus) {
    assert_eq!(normalize_instrument_status_wire(*expected), *actual);
}

fn assert_bar_matches_wire(expected: &Bar, actual: &Bar) {
    let expected = normalize_bar_wire(*expected);

    assert_eq!(expected.bar_type, actual.bar_type);
    assert_eq!(expected.open, actual.open);
    assert_eq!(expected.high, actual.high);
    assert_eq!(expected.low, actual.low);
    assert_eq!(expected.close, actual.close);
    assert_eq!(expected.volume, actual.volume);
    assert_eq!(expected.ts_event, actual.ts_event);
    assert_eq!(expected.ts_init, actual.ts_init);
}

fn assert_data_any_roundtrip_matches_wire(value: DataAny) {
    let bytes = value.to_sbe().unwrap();
    let decoded = DataAny::from_sbe(&bytes).unwrap();

    match (value, decoded) {
        (DataAny::Quote(expected), DataAny::Quote(actual)) => assert_eq!(expected, actual),
        (DataAny::Trade(expected), DataAny::Trade(actual)) => assert_eq!(expected, actual),
        (DataAny::Bar(expected), DataAny::Bar(actual)) => {
            assert_bar_matches_wire(&expected, &actual);
        }
        (DataAny::MarkPrice(expected), DataAny::MarkPrice(actual)) => {
            assert_eq!(expected, actual);
        }
        (DataAny::IndexPrice(expected), DataAny::IndexPrice(actual)) => {
            assert_eq!(expected, actual);
        }
        (DataAny::FundingRate(expected), DataAny::FundingRate(actual)) => {
            assert_funding_rate_update_fields(&expected, &actual);
        }
        (DataAny::OptionGreeks(expected), DataAny::OptionGreeks(actual)) => {
            assert_eq!(expected, actual);
        }
        (DataAny::InstrumentStatus(expected), DataAny::InstrumentStatus(actual)) => {
            assert_instrument_status_matches_wire(&expected, &actual);
        }
        (DataAny::InstrumentClose(expected), DataAny::InstrumentClose(actual)) => {
            assert_eq!(expected, actual);
        }
        (DataAny::BookDelta(expected), DataAny::BookDelta(actual)) => {
            assert_order_book_delta_fields(&expected, &actual);
        }
        (DataAny::BookDeltas(expected), DataAny::BookDeltas(actual)) => {
            assert_order_book_deltas_fields(&expected, &actual);
        }
        (DataAny::BookDepth(expected), DataAny::BookDepth(actual)) => {
            assert_order_book_depth_matches_wire(&expected, &actual);
        }
        (expected, actual) => {
            panic!("DataAny variant mismatch: expected {expected:?}, was {actual:?}");
        }
    }
}

fn normalize_instrument_status_wire(status: InstrumentStatus) -> InstrumentStatus {
    status
}

fn normalize_bar_type_wire(bar_type: BarType) -> BarType {
    BarType::new(
        bar_type.instrument_id(),
        bar_type.spec(),
        bar_type.aggregation_source(),
    )
}

fn normalize_bar_wire(mut bar: Bar) -> Bar {
    bar.bar_type = normalize_bar_type_wire(bar.bar_type);
    bar
}

fn normalize_depth_wire(mut depth: OrderBookDepth) -> OrderBookDepth {
    for bid in &mut depth.bids {
        bid.order_id = 0;
    }

    for ask in &mut depth.asks {
        ask.order_id = 0;
    }

    depth
}
