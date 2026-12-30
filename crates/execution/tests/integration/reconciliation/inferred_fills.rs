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

use super::*;

#[rstest]
fn test_incremental_inferred_fill_clamps_out_of_range_price() {
    // A tiny qty difference between the cached order and the venue report, with
    // rounded average prices, makes backing the incremental price out of the
    // notional difference blow up well outside the instrument's price band; the
    // inferred fill must be capped at the instrument's max price.
    let instrument = bounded_binary_option();

    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.00"))
        .price(Price::from("0.500"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("5.00"),
        Price::from("0.500"),
    );

    // Report: 5.01 filled @ avg 0.510 -> incremental qty 0.01, notional back-out
    // 0.0551 / 0.01 = 5.51 (out of [0.001, 0.999]); clamped to max_price.
    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        None,
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("100.00"),
        Quantity::from("5.01"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(0.510));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };

    assert_eq!(filled.last_px, instrument.max_price().unwrap());
}

#[rstest]
fn test_incremental_fill_price_negative_back_solve_uses_venue_average() {
    // Back-solve ((110 * 40) - (100 * 50)) / 10 = -60
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    assert!(!instrument.allows_negative_price());

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("110.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(40.00));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };

    assert_eq!(filled.last_px.as_decimal(), dec!(40.00));
    assert_eq!(filled.last_qty, Quantity::from("10.0"));
}

#[rstest]
fn test_incremental_fill_price_negative_venue_average_with_negative_back_solve_returns_none() {
    // Back-solve ((110 * -1) - (100 * 5)) / 10 = -61, with a negative venue average too
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    assert!(!instrument.allows_negative_price());

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("5.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("5.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("110.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(-1.00));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    assert!(fill.is_none());
}

#[rstest]
fn test_incremental_fill_price_falls_through_unusable_venue_average() {
    // The order has fills, so pricing runs the back-solve rather than the ladder. An unusable
    // avg_px must still reach the ladder instead of abandoning the fill
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("110.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(99999999999999999999))
    .with_price(Price::from("47.00"));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };

    assert_eq!(filled.last_px.as_decimal(), dec!(47.00));
    assert_eq!(filled.last_qty, Quantity::from("10.0"));
}

#[rstest]
fn test_incremental_fill_price_falls_through_unrepresentable_back_solve() {
    // Back-solve ((1e9 * 100.001) - (50 * 100)) / 0.001 is unrepresentable on a dust quantity,
    // while the venue average 1e9 is not
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("100.001"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(1000000000));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    // The venue average stands in, then the existing clamp caps it at the instrument maximum.
    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };

    assert_eq!(filled.last_px, instrument.max_price().unwrap());
    assert_eq!(filled.last_qty, Quantity::from("0.001"));
}

#[rstest]
fn test_incremental_fill_price_books_an_exactly_zero_back_solve() {
    // Back-solve ((40 * 125) - (50 * 100)) / 25 = 0 exactly, against a positive venue average.
    // Zero is a real price, so it must be booked rather than corrected to the average: the guard
    // covers negative results only.
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("125.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(40.00));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };

    assert_eq!(filled.last_px.as_decimal(), dec!(0.00));
    assert_eq!(filled.last_qty, Quantity::from("25.0"));
}

#[rstest]
#[case(Some(Price::from("47.00")), dec!(47.00))]
#[case(None, dec!(50.00))]
fn test_incremental_fill_price_without_venue_average_uses_the_ladder(
    #[case] report_price: Option<Price>,
    #[case] expected: Decimal,
) {
    // A venue that reports no average on a partially filled order skips the back-solve entirely,
    // so the incremental path depends on the same rung order as every other site.
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let mut report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("110.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    report.price = report_price;

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };

    assert_eq!(filled.last_px.as_decimal(), expected);
    assert_eq!(filled.last_qty, Quantity::from("10.0"));
}

#[rstest]
fn test_incremental_fill_price_keeps_negative_back_solve_when_instrument_allows_it() {
    // Back-solve ((110 * 1) - (100 * 5)) / 10 = -39
    let instrument = InstrumentAny::FuturesSpread(futures_spread_es());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    assert!(instrument.allows_negative_price());

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200"))
        .price(Price::from("5.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100"),
        Price::from("5.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200"),
        Quantity::from("110"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(1.00));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };

    assert_eq!(filled.last_px.as_decimal(), dec!(-39.00));
    assert_eq!(filled.last_qty, Quantity::from("10"));
}

#[rstest]
fn test_inferred_fill_for_qty_clamps_out_of_range_avg_px() {
    // The third inferred-fill chokepoint must also cap an out-of-range report
    // avg_px at the instrument's max price.
    let instrument = bounded_binary_option();
    let account_id = AccountId::from("TEST-001");

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.05"))
        .build();

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Market,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("0.05"),
        Quantity::from("0.05"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(43.642));

    let fill = create_inferred_fill_for_qty(
        &order,
        &report,
        &account_id,
        &instrument,
        Quantity::from("0.05"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };

    assert_eq!(filled.last_px, instrument.max_price().unwrap());
}

#[rstest]
fn test_create_inferred_fill_for_qty_zero_quantity_returns_none() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::zero(0),
        UnixNanos::from(1_000_000),
        None,
    );

    assert!(result.is_none());
}

#[rstest]
fn test_create_inferred_fill_for_qty_uses_report_avg_px() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    // Report with avg_px different from order price
    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(105.50));

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    // Should use avg_px from report (105.50), not order price (100.00)
    assert_eq!(filled.last_px, Price::from("105.50"));
    assert_eq!(filled.last_qty, Quantity::from("5.0"));
}

#[rstest]
fn test_create_inferred_fill_for_qty_uses_report_price_when_no_avg_px() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    // Report with price but no avg_px
    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_price(Price::from("102.00"));

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    // Should use price from report (102.00)
    assert_eq!(filled.last_px, Price::from("102.00"));
}

#[rstest]
fn test_create_inferred_fill_for_qty_uses_order_price_as_fallback() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    // Report with no price information
    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    // Should fall back to order price (100.00)
    assert_eq!(filled.last_px, Price::from("100.00"));
}

#[rstest]
fn test_create_inferred_fill_for_qty_no_price_returns_none() {
    let instrument = crypto_perpetual_ethusdt();

    // Market order has no price
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .build();

    // Report with no price information
    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Market,
        TimeInForce::Ioc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    assert!(result.is_none());
}

#[rstest]
#[case::market_order(OrderType::Market, false, LiquiditySide::Taker)]
#[case::stop_market(OrderType::StopMarket, false, LiquiditySide::Taker)]
#[case::trailing_stop_market(OrderType::TrailingStopMarket, false, LiquiditySide::Taker)]
#[case::limit_post_only(OrderType::Limit, true, LiquiditySide::Maker)]
#[case::limit_default(OrderType::Limit, false, LiquiditySide::NoLiquiditySide)]
fn test_create_inferred_fill_for_qty_liquidity_side(
    #[case] order_type: OrderType,
    #[case] post_only: bool,
    #[case] expected: LiquiditySide,
) {
    let instrument = crypto_perpetual_ethusdt();

    let order = match order_type {
        OrderType::Limit => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.00"))
            .post_only(post_only)
            .build(),
        OrderType::StopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .trigger_price(Price::from("100.00"))
            .build(),
        OrderType::TrailingStopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .trigger_price(Price::from("100.00"))
            .trailing_offset(Decimal::from(1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build(),
        _ => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .build(),
    };

    let report = make_test_report(
        instrument.id(),
        order_type,
        OrderStatus::Filled,
        "10.0",
        post_only,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(
        filled.liquidity_side, expected,
        "order_type={order_type}, post_only={post_only}"
    );
}

#[rstest]
fn test_create_inferred_fill_for_qty_trade_id_format() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );

    let ts_now = UnixNanos::from(2_000_000);
    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        ts_now,
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    // Trade ID should be a valid UUID (36 characters with dashes)
    assert_eq!(filled.trade_id.as_str().len(), 36);
    assert!(filled.trade_id.as_str().contains('-'));
}

#[rstest]
fn test_create_inferred_fill_for_qty_reconciliation_flag() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert!(filled.reconciliation, "reconciliation flag should be true");
}

#[rstest]
fn test_create_incremental_inferred_fill_with_commission() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let instrument_any = InstrumentAny::CryptoPerpetual(instrument.clone());
    let mut accepted_order = TestOrderStubs::make_accepted_order(&order);
    let partial_fill = TestOrderEventStubs::filled(
        &accepted_order,
        &instrument_any,
        None,
        None,
        None,
        Some(Quantity::from("3.0")),
        None,
        None,
        None,
        None,
    );
    accepted_order.apply(partial_fill).unwrap();

    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(accepted_order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(100.0));

    let commission = Some(Money::new(2.50, Currency::USDT()));

    let result = create_incremental_inferred_fill(
        &accepted_order,
        &report,
        &AccountId::from("TEST-001"),
        &instrument_any,
        UnixNanos::from(2_000_000),
        commission,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.last_qty, Quantity::from("7.0"));
    assert_eq!(filled.commission, Some(Money::new(2.50, Currency::USDT())));
}

#[rstest]
fn test_create_incremental_inferred_fill_preserves_venue_position_id() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_position_id = PositionId::from("ETHUSDT-HEDGE-LONG");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();
    let accepted_order = TestOrderStubs::make_accepted_order(&order);
    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(accepted_order.client_order_id()),
        VenueOrderId::from("V-HEDGE-INCREMENTAL"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(100.0))
    .with_venue_position_id(venue_position_id);

    let event = create_incremental_inferred_fill(
        &accepted_order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("incremental fill is emitted");

    let OrderEventAny::Filled(filled) = event else {
        panic!("expected Filled event");
    };

    assert_eq!(filled.position_id, Some(venue_position_id));
}

#[rstest]
fn test_create_inferred_fill_for_qty_with_commission() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );

    let commission = Some(Money::new(1.23, Currency::USDT()));

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        commission,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.commission, Some(Money::new(1.23, Currency::USDT())));
}

#[rstest]
#[case::initialized("TEST-001", None, "V-001")]
#[case::accepted("TEST-002", Some("V-CACHED"), "V-CACHED")]
fn test_create_inferred_fill_for_qty_preserves_venue_position_id(
    #[case] account_id: &str,
    #[case] cached_id: Option<&str>,
    #[case] expected_id: &str,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let venue_position_id = PositionId::from("ETHUSDT-HEDGE-SHORT");
    let account_id = AccountId::from(account_id);
    let venue_order_id = VenueOrderId::from(expected_id);
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    if let Some(id) = cached_id {
        submit_accept(&mut order, account_id, VenueOrderId::from(id));
    }

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    )
    .with_venue_position_id(venue_position_id);

    let event = create_inferred_fill_for_qty(
        &order,
        &report,
        &account_id,
        &instrument,
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("fill is emitted");

    let OrderEventAny::Filled(filled) = event else {
        panic!("expected Filled event");
    };

    let expected_trade_id = create_inferred_reconciliation_trade_id(
        account_id,
        instrument.id(),
        order.client_order_id(),
        Some(venue_order_id),
        OrderSide::Sell,
        OrderType::Limit,
        Quantity::from("10.0"),
        Quantity::from("5.0"),
        Price::from("100.00"),
        venue_position_id,
        report.ts_last,
    );

    assert_eq!(filled.venue_order_id, venue_order_id);
    assert_eq!(filled.account_id, account_id);
    assert_eq!(filled.order_side, OrderSide::Sell);
    assert_eq!(filled.last_qty, Quantity::from("5.0"));
    assert_eq!(filled.trade_id, expected_trade_id);
    assert_eq!(filled.position_id, Some(venue_position_id));
}

#[rstest]
fn test_incremental_fill_zero_cost_first_fill_no_panic() {
    // Airdrop-style execution where venue reports a first fill with avg_px = 0;
    // ensures create_incremental_inferred_fill handles a zero price without
    // panicking and produces a zero-price fill rather than rejecting it.
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .build();

    let mut report = make_test_report(
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = Some(dec!(0));
    report.price = None;

    let result = create_incremental_inferred_fill(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.last_qty, Quantity::from("10.0"));
    assert_eq!(filled.last_px.as_decimal(), dec!(0));
}

#[rstest]
fn test_incremental_fill_zero_cost_incremental_no_panic(instrument: InstrumentAny) {
    // Airdrop-style execution where the order already has a prior zero-price
    // fill; exercises the weighted-average branch of
    // calculate_incremental_fill_price with avg_px = 0 and confirms it does
    // not panic or emit a negative price.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("TEST-001");

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10"))
        .build();

    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-001"),
        Quantity::from("3"),
        Price::from("0.00000"),
    );

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        Quantity::from("10"),
        Quantity::from("10"),
    );
    report.avg_px = Some(dec!(0));

    let result = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.last_qty, Quantity::from("7"));
    assert!(
        filled.last_px.as_decimal() >= dec!(0),
        "incremental zero-cost fill must not emit a negative price, was {}",
        filled.last_px,
    );
}

#[rstest]
#[case(OrderType::Market, false, LiquiditySide::Taker)]
#[case(OrderType::StopMarket, false, LiquiditySide::Taker)]
#[case(OrderType::TrailingStopMarket, false, LiquiditySide::Taker)]
#[case(OrderType::Limit, true, LiquiditySide::Maker)]
#[case(OrderType::Limit, false, LiquiditySide::NoLiquiditySide)]
fn test_inferred_fill_price_and_liquidity_maps_side(
    #[case] order_type: OrderType,
    #[case] post_only: bool,
    #[case] expected: LiquiditySide,
) {
    let instrument = crypto_perpetual_ethusdt();

    let order = match order_type {
        OrderType::Limit => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.00"))
            .post_only(post_only)
            .build(),
        OrderType::StopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .trigger_price(Price::from("100.00"))
            .build(),
        OrderType::TrailingStopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .trigger_price(Price::from("100.00"))
            .trailing_offset(Decimal::from(1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build(),
        _ => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .build(),
    };

    let report = make_test_report(
        instrument.id(),
        order_type,
        OrderStatus::Filled,
        "10.0",
        post_only,
    );

    let (_, liquidity_side) = inferred_fill_price_and_liquidity(
        &order,
        &report,
        &InstrumentAny::CryptoPerpetual(instrument),
    )
    .expect("price resolves from the report avg_px");

    assert_eq!(
        liquidity_side, expected,
        "order_type={order_type}, post_only={post_only}"
    );
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_prefers_report_avg_px() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = Some(dec!(123.45));
    report.price = Some(Price::from("111.11"));

    let (last_px, _) = inferred_fill_price_and_liquidity(
        &order,
        &report,
        &InstrumentAny::CryptoPerpetual(instrument),
    )
    .expect("avg_px resolves");

    assert_eq!(last_px, Price::from("123.45"));
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_falls_back_to_report_price() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = None;
    report.price = Some(Price::from("111.11"));

    let (last_px, _) = inferred_fill_price_and_liquidity(
        &order,
        &report,
        &InstrumentAny::CryptoPerpetual(instrument),
    )
    .expect("report price resolves");

    assert_eq!(last_px, Price::from("111.11"));
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_falls_back_to_order_price() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = None;
    report.price = None;

    let (last_px, _) = inferred_fill_price_and_liquidity(
        &order,
        &report,
        &InstrumentAny::CryptoPerpetual(instrument),
    )
    .expect("order price resolves");

    assert_eq!(last_px, Price::from("100.00"));
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_none_without_any_price() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = None;
    report.price = None;

    assert!(
        inferred_fill_price_and_liquidity(
            &order,
            &report,
            &InstrumentAny::CryptoPerpetual(instrument),
        )
        .is_none()
    );
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_matches_emitted_fill() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .post_only(true)
        .build();
    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        true,
    );
    let instrument_any = InstrumentAny::CryptoPerpetual(instrument);

    let (last_px, liquidity_side) =
        inferred_fill_price_and_liquidity(&order, &report, &instrument_any)
            .expect("price resolves");
    let event = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &instrument_any,
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("fill is emitted");

    let filled = match event {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.last_px, last_px);
    assert_eq!(filled.liquidity_side, liquidity_side);
}

#[rstest]
fn test_incremental_inferred_fill_price_and_liquidity_matches_emitted_fill() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-INCREMENTAL");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    order
        .apply(OrderEventAny::Filled(
            OrderFilledSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .venue_order_id(venue_order_id)
                .account_id(account_id)
                .trade_id(TradeId::from("T-BOOKED"))
                .order_side(OrderSide::Buy)
                .order_type(OrderType::Limit)
                .last_qty(Quantity::from("4.0"))
                .last_px(Price::from("100.00"))
                .currency(instrument.quote_currency())
                .build(),
        ))
        .expect("booked fill applies");
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.quantity = Quantity::from("10.0");
    report.avg_px = Some(dec!(60.0));

    let (last_px, liquidity_side) =
        incremental_inferred_fill_price_and_liquidity(&order, &report, &instrument)
            .expect("incremental price resolves");
    let event = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("incremental fill is emitted");

    let OrderEventAny::Filled(filled) = event else {
        panic!("expected Filled event");
    };

    assert_eq!(
        last_px,
        Price::from_decimal_dp(dec!(33.3333333333333333), FIXED_PRECISION).unwrap()
    );
    assert_eq!(filled.last_px, last_px);
    assert_eq!(filled.liquidity_side, liquidity_side);
}
