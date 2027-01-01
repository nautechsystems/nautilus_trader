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

use nautilus_core::correctness::CorrectnessError;
use nautilus_execution::protection::{ProtectionPriceError, protection_price_calculate};
use nautilus_model::{
    enums::{OrderSide, OrderType, TriggerType},
    orders::{OrderAny, builder::OrderTestBuilder},
    types::{Price, Quantity, fixed::FIXED_PRECISION, price::PriceRaw},
};
use rstest::rstest;

fn build_stop_order(order_type: OrderType, side: OrderSide) -> OrderAny {
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id("BTCUSDT-PERP.BINANCE".into())
        .side(side)
        .quantity(Quantity::from(1))
        .trigger_price(Price::new(100.0, 2))
        .trigger_type(TriggerType::LastPrice);

    if order_type == OrderType::StopLimit {
        builder.price(Price::new(99.5, 2));
    }

    builder.build()
}

#[rstest]
#[case(OrderSide::Buy, "123.456821")]
#[case(OrderSide::Sell, "123.456761")]
fn test_protection_rejects_sub_increment_units(
    #[case] side: OrderSide,
    #[case] expected: &str,
    #[values(5, 6)] quote_precision: u8,
) {
    let order = build_stop_order(OrderType::Market, side);
    let mut quote = Price::from("123.456791");
    quote.precision = quote_precision;
    let increment = Price::from("0.00001");
    let precision = increment.precision;
    let raw = Price::from(expected).raw();
    let scale = PriceRaw::pow(10, u32::from(FIXED_PRECISION - precision));
    let remainder = raw % scale;

    let error =
        protection_price_calculate(increment, &order, 3, Some(quote), Some(quote)).unwrap_err();
    let source = Price::from_raw_checked(raw, precision).unwrap_err();

    assert_eq!(
        error,
        ProtectionPriceError::InvalidPrice(Box::new(source.clone()))
    );
    assert_eq!(
        std::error::Error::source(&error)
            .unwrap()
            .downcast_ref::<Box<CorrectnessError>>()
            .map(Box::as_ref),
        Some(&source)
    );
    assert_eq!(
        error.to_string(),
        format!(
            "Invalid fixed-point raw value {raw} for precision {precision}: \
             remainder {remainder} when divided by scale {scale}. \
             Raw value should be a multiple of {scale}. \
             This indicates data corruption or incorrect precision/scaling upstream"
        )
    );
}

#[rstest]
#[case(OrderSide::Buy, "123.456821")]
#[case(OrderSide::Sell, "123.456761")]
fn test_protection_preserves_sub_increment_units(#[case] side: OrderSide, #[case] expected: &str) {
    let order = build_stop_order(OrderType::Market, side);
    let quote = Price::from("123.456791");

    let price =
        protection_price_calculate(Price::from("0.000010"), &order, 3, Some(quote), Some(quote))
            .unwrap();

    assert_eq!(price, Price::from(expected));
    assert_eq!(price.precision, 6);
}

#[rstest]
fn test_calculate_with_invalid_order_type() {
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id("BTCUSDT-PERP.BINANCE".into())
        .side(OrderSide::Buy)
        .price(Price::new(100.0, 2))
        .quantity(Quantity::from(1))
        .build();

    let result = protection_price_calculate(Price::new(0.01, 2), &order, 600, None, None);

    let error = result.unwrap_err();

    assert_eq!(
        error,
        ProtectionPriceError::InvalidOrderType(OrderType::Limit)
    );
    assert_eq!(
        error.to_string(),
        "Invalid `OrderType` LIMIT for protection price calculation"
    );
}

#[rstest]
#[case(OrderSide::Buy, ProtectionPriceError::MissingAsk, "Ask required")]
#[case(OrderSide::Sell, ProtectionPriceError::MissingBid, "Bid required")]
fn test_calculate_requires_opposite_quote(
    #[case] side: OrderSide,
    #[case] expected_error: ProtectionPriceError,
    #[case] expected: &str,
) {
    let order = build_stop_order(OrderType::StopMarket, side);
    let price_increment = Price::new(0.01, 2);

    let (bid, ask) = match side {
        OrderSide::Buy => (Some(Price::new(99.5, 2)), None),
        OrderSide::Sell => (None, Some(Price::new(100.5, 2))),
    };

    let error = protection_price_calculate(price_increment, &order, 25, bid, ask).unwrap_err();

    assert_eq!(error, expected_error);
    assert_eq!(error.to_string(), expected);
}

#[rstest]
fn test_protection_offset_overflow_precedes_missing_quote() {
    let order = build_stop_order(OrderType::Market, OrderSide::Buy);

    let error =
        protection_price_calculate(Price::max(0), &order, u32::MAX, None, None).unwrap_err();

    assert_eq!(error, ProtectionPriceError::OffsetOverflow);
    assert_eq!(
        error.to_string(),
        "Protection offset exceeds raw price bounds"
    );
}

#[rstest]
#[case(OrderSide::Buy)]
#[case(OrderSide::Sell)]
fn test_protection_price_overflow(#[case] side: OrderSide) {
    let order = build_stop_order(OrderType::Market, side);
    let increment = Price::max(0);
    let points = u32::try_from(PriceRaw::MAX / increment.raw()).unwrap();

    let error = protection_price_calculate(
        increment,
        &order,
        points,
        Some(Price::min(0)),
        Some(Price::max(0)),
    )
    .unwrap_err();

    assert_eq!(error, ProtectionPriceError::PriceOverflow);
    assert_eq!(
        error.to_string(),
        "Protection price exceeds raw price bounds"
    );
}

#[rstest]
fn test_protection_price_outside_domain_bounds() {
    let order = build_stop_order(OrderType::Market, OrderSide::Buy);
    let increment = Price::from_raw(1, FIXED_PRECISION);
    let quote = Price::max(FIXED_PRECISION);
    let source = Price::from_raw_checked(quote.raw() + 1, FIXED_PRECISION).unwrap_err();

    let error = protection_price_calculate(increment, &order, 1, None, Some(quote)).unwrap_err();

    assert_eq!(error, ProtectionPriceError::InvalidPrice(Box::new(source)));
}

#[rstest]
#[case(OrderType::StopMarket)]
#[case(OrderType::Market)]
fn test_protection_price_buy(#[case] order_type: OrderType) {
    let order = build_stop_order(order_type, OrderSide::Buy);

    let protection_price = protection_price_calculate(
        Price::new(0.01, 2),
        &order,
        50,
        Some(Price::new(99.0, 2)),
        Some(Price::new(101.0, 2)),
    )
    .unwrap();

    assert_eq!(protection_price.as_f64(), 101.5);
}

#[rstest]
#[case(OrderType::StopMarket)]
#[case(OrderType::Market)]
fn test_protection_price_sell(#[case] order_type: OrderType) {
    let order = build_stop_order(order_type, OrderSide::Sell);

    let protection_price = protection_price_calculate(
        Price::new(0.01, 2),
        &order,
        50,
        Some(Price::new(99.0, 2)),
        Some(Price::new(101.0, 2)),
    )
    .unwrap();

    assert_eq!(protection_price.as_f64(), 98.5);
}

#[rstest]
fn test_protection_price_zero_points() {
    let order = build_stop_order(OrderType::Market, OrderSide::Buy);

    let protection_price = protection_price_calculate(
        Price::new(0.01, 2),
        &order,
        0,
        Some(Price::new(99.0, 2)),
        Some(Price::new(101.0, 2)),
    )
    .unwrap();

    // With 0 points, protection_price = ask + 0 = 101.0
    assert_eq!(protection_price.as_f64(), 101.0);
}

#[rstest]
fn test_protection_price_sell_negative_result() {
    let order = build_stop_order(OrderType::Market, OrderSide::Sell);

    let protection_price = protection_price_calculate(
        Price::new(0.01, 2),
        &order,
        1000,
        Some(Price::new(5.0, 2)),
        Some(Price::new(6.0, 2)),
    )
    .unwrap();

    // protection_price = 5.0 - (1000 * 0.01) = 5.0 - 10.0 = -5.0
    assert_eq!(protection_price.as_f64(), -5.0);
}

#[rstest]
fn test_protection_price_large_points() {
    let order = build_stop_order(OrderType::Market, OrderSide::Buy);

    let protection_price = protection_price_calculate(
        Price::new(0.01, 2),
        &order,
        100_000,
        Some(Price::new(50_000.0, 2)),
        Some(Price::new(50_001.0, 2)),
    )
    .unwrap();

    // protection_price = 50001.0 + (100_000 * 0.01) = 50001.0 + 1000.0 = 51001.0
    assert_eq!(protection_price.as_f64(), 51001.0);
}

#[rstest]
#[case(OrderSide::Buy, "123.45682")]
#[case(OrderSide::Sell, "123.45667")]
fn test_protection_price_preserves_increment_precision(
    #[case] side: OrderSide,
    #[case] expected: &str,
) {
    let order = build_stop_order(OrderType::Market, side);

    let (bid, ask) = match side {
        OrderSide::Buy => (None, Some(Price::from("123.456790"))),
        OrderSide::Sell => (Some(Price::from("123.456700")), None),
    };

    let price = protection_price_calculate(Price::from("0.00001"), &order, 3, bid, ask).unwrap();

    assert_eq!(price, Price::from(expected));
    assert_eq!(price.precision, 5);
}
