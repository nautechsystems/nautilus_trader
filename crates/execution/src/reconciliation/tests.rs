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

#![cfg(test)]

use std::cmp::Ordering;

use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::{
        AvgPxReconciliation, LiquiditySide, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce, TrailingOffsetType,
    },
    events::{OrderEventAny, order::spec::OrderFilledSpec},
    identifiers::{AccountId, ClientOrderId, InstrumentId, PositionId, TradeId, VenueOrderId},
    instruments::{
        Instrument, InstrumentAny,
        stubs::{audusd_sim, binary_option, btcusd_bybit, crypto_perpetual_ethusdt},
    },
    orders::{Order, OrderTestBuilder},
    position::Position,
    reports::OrderStatusReport,
    types::{Currency, Money, Price, Quantity, fixed::FIXED_PRECISION},
};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use super::{fixtures::*, ids::*, orders::*, positions::*, types::*};

fn create_test_venue_order_id(value: &str) -> VenueOrderId {
    VenueOrderId::new(value)
}

pub(super) fn zero_crossing_timestamps(fills: &[FillSnapshot]) -> Vec<u64> {
    detect_zero_crossings(fills)
        .map(|(index, _)| fills[index].ts_event)
        .collect()
}

pub(super) fn venue_position_snapshot(
    signed_qty: Decimal,
    avg_px: Decimal,
) -> VenuePositionSnapshot {
    let side = match signed_qty.cmp(&Decimal::ZERO) {
        Ordering::Greater => PositionSide::Long,
        Ordering::Less => PositionSide::Short,
        Ordering::Equal => PositionSide::Flat,
    };

    VenuePositionSnapshot {
        side,
        qty: signed_qty.abs(),
        avg_px,
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    }
}

#[rstest]
#[case::off_tick(dec!(2.4564), "2.4564")]
#[case::instrument_precision(dec!(2), "2.00")]
#[case::trailing_zeros(dec!(2.4564000000000000000000000000), "2.4564")]
fn test_reconciliation_price_keeps_average_precision(
    #[case] value: Decimal,
    #[case] expected: Price,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

    let price = super::reconciliation_price(value, &instrument).unwrap();

    assert_eq!(price, expected);
    assert_eq!(price.precision, expected.precision);
}

#[rstest]
fn test_reconciliation_price_rounds_at_fixed_precision() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

    let price =
        super::reconciliation_price(dec!(0.1234567890123456789012345678), &instrument).unwrap();

    let expected = if FIXED_PRECISION == 16 {
        dec!(0.1234567890123457)
    } else {
        dec!(0.123456789)
    };

    assert_eq!(price.as_decimal(), expected);
    assert_eq!(price.precision, FIXED_PRECISION);
}

#[rstest]
fn test_fill_snapshot_direction() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let buy_fill = FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000);
    assert_eq!(buy_fill.direction(), 1);

    let sell_fill = FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 2000);
    assert_eq!(sell_fill.direction(), -1);
}

#[rstest]
fn test_simulate_position_accumulate_long() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), dec!(102), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(15));
    assert_eq!(value, dec!(1510)); // 10*100 + 5*102
}

#[rstest]
#[case::long(OrderSide::Buy, dec!(2))]
#[case::short(OrderSide::Sell, dec!(-2))]
fn test_simulate_position_inverse_averages_by_base_value(
    #[case] side: OrderSide,
    #[case] expected_qty: Decimal,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, side, dec!(1), dec!(15000), 1000),
        FillSnapshot::new(venue_order_id, side, dec!(1), dec!(10000), 2000),
    ];

    let (qty, value) = simulate_position(&fills, true);
    assert_eq!(qty, expected_qty);
    assert_eq!(value, dec!(24000)); // 2 at the harmonic mean 12000
}

#[rstest]
fn test_simulate_position_close_and_flip() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(102), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(-5)); // Flipped from +10 to -5
    assert_eq!(value, dec!(510)); // Remaining 5 @ 102
}

#[rstest]
fn test_simulate_position_partial_close() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(102), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(5));
    assert_eq!(value, dec!(500)); // Reduced proportionally: 1000 * (1 - 5/10) = 500

    // Verify average price is maintained
    let avg_px = value / qty;
    assert_eq!(avg_px, dec!(100));
}

#[rstest]
fn test_simulate_position_multiple_partial_closes() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(10.0), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(25), dec!(11.0), 2000), // Close 25%
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(25), dec!(12.0), 3000), // Close another 25%
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(50));
    // After first close: value = 1000 * (1 - 25/100) = 1000 * 0.75 = 750
    // After second close: value = 750 * (1 - 25/75) = 750 * (50/75) = 500
    // Due to decimal precision, we check it's close to 500
    assert!((value - dec!(500)).abs() < dec!(0.01));

    // Verify average price is maintained at 10.0
    let avg_px = value / qty;
    assert!((avg_px - dec!(10.0)).abs() < dec!(0.01));
}

#[rstest]
fn test_simulate_position_short_partial_close() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), dec!(98), 2000), // Partial close
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(-5));
    assert_eq!(value, dec!(500)); // Reduced proportionally: 1000 * (1 - 5/10) = 500

    // Verify average price is maintained
    let avg_px = value / qty.abs();
    assert_eq!(avg_px, dec!(100));
}

#[rstest]
fn test_detect_zero_crossings() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(102), 2000), // Close to zero
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), dec!(103), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(104), 4000), // Close to zero again
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 2);
    assert_eq!(crossings[0], 2000);
    assert_eq!(crossings[1], 4000);
}

#[rstest]
fn test_check_position_match_exact() {
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(100)),
        dec!(0.0001),
    );
    assert!(result);
}

#[rstest]
fn test_check_position_match_within_tolerance() {
    // Simulated avg px = 1000/10 = 100, venue = 100.005
    // Relative diff = 0.005 / 100.005 = 0.00004999 < 0.0001
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(100.005)),
        dec!(0.0001),
    );
    assert!(result);
}

#[rstest]
fn test_check_position_match_qty_mismatch() {
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(11), dec!(100)),
        dec!(0.0001),
    );
    assert!(!result);
}

#[rstest]
fn test_check_position_match_negative_venue_avg_px() {
    // Simulated avg px = -1000/10 = -100, venue = -100.005: within tolerance
    assert!(check_position_match(
        dec!(10),
        dec!(-1000),
        &venue_position_snapshot(dec!(10), dec!(-100.005)),
        dec!(0.0001)
    ));
    // Simulated avg px = -100, venue = -110: ~9% divergence must not match
    // without an absolute denominator, since the negative ratio always passes the tolerance.
    assert!(!check_position_match(
        dec!(10),
        dec!(-1000),
        &venue_position_snapshot(dec!(10), dec!(-110)),
        dec!(0.0001)
    ));
}

#[rstest]
fn test_check_position_match_both_flat() {
    let result = check_position_match(
        dec!(0),
        dec!(0),
        &venue_position_snapshot(dec!(0), dec!(0)),
        dec!(0.0001),
    );
    assert!(result);
}

#[rstest]
#[case::match_compares_price(AvgPxReconciliation::Match, dec!(1), false)]
#[case::opening_only_ignores_price(AvgPxReconciliation::OpeningOnly, dec!(1), true)]
#[case::opening_only_checks_qty(AvgPxReconciliation::OpeningOnly, dec!(2), false)]
fn test_check_position_match_avg_px_reconciliation(
    #[case] avg_px_reconciliation: AvgPxReconciliation,
    #[case] venue_qty: Decimal,
    #[case] expected: bool,
) {
    let venue_position = VenuePositionSnapshot {
        avg_px_reconciliation,
        ..venue_position_snapshot(venue_qty, dec!(60000))
    };

    assert_eq!(
        check_position_match(dec!(1), dec!(55000), &venue_position, dec!(0.0001)),
        expected
    );
}

#[rstest]
#[case::match_replaces_lifecycle(AvgPxReconciliation::Match)]
#[case::opening_only_keeps_fills(AvgPxReconciliation::OpeningOnly)]
fn test_adjust_fills_price_only_mismatch_after_flat_crossing(
    #[case] avg_px_reconciliation: AvgPxReconciliation,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(1), dec!(40000), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(1), dec!(45000), 2000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(1), dec!(50000), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(1), dec!(60000), 4000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(1), dec!(65000), 5000),
    ];

    let venue_position = VenuePositionSnapshot {
        avg_px_reconciliation,
        ..venue_position_snapshot(dec!(1), dec!(60000))
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    let expected = match avg_px_reconciliation {
        AvgPxReconciliation::Match => FillAdjustmentResult::ReplaceCurrentLifecycle {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(1),
                dec!(60000),
                2999,
            ),
        },
        AvgPxReconciliation::OpeningOnly => FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts: 2000,
            current_lifecycle_fills: fills[2..].to_vec(),
        },
    };

    assert_eq!(result, expected);
}

#[rstest]
#[case::marked_keeps_window_average(Some(4), dec!(0.56))]
#[case::unmarked_solves_weighted_average(None, dec!(0.0599))]
fn test_adjust_fills_partial_window_synthetic_opening_with_venue_precision(
    #[case] avg_px_precision: Option<u8>,
    #[case] expected_px: Decimal,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(100),
        dec!(0.56),
        2000,
    )];

    let venue_position = VenuePositionSnapshot {
        avg_px_precision,
        ..venue_position_snapshot(dec!(100.02), dec!(0.5599))
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    assert_eq!(
        result,
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(0.02),
                expected_px,
                1999,
            ),
            existing_fills: fills,
        }
    );
}

#[rstest]
#[case::match_solves_weighted_average(AvgPxReconciliation::Match, dec!(60000))]
#[case::opening_only_uses_reported_average(AvgPxReconciliation::OpeningOnly, dec!(70000))]
fn test_adjust_fills_partial_window_synthetic_opening_price(
    #[case] avg_px_reconciliation: AvgPxReconciliation,
    #[case] expected_px: Decimal,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(1),
        dec!(80000),
        2000,
    )];

    let venue_position = VenuePositionSnapshot {
        avg_px_reconciliation,
        ..venue_position_snapshot(dec!(2), dec!(70000))
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    assert_eq!(
        result,
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(1),
                expected_px,
                1999,
            ),
            existing_fills: fills,
        }
    );
}

#[rstest]
fn test_adjust_fills_partial_window_inverse_synthetic_opening_price() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(1),
        dec!(15000),
        2000,
    )];
    let venue_position = venue_position_snapshot(dec!(2), dec!(12000));

    let result = adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), true, None);

    assert_eq!(
        result,
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(1),
                dec!(10000),
                1999,
            ),
            existing_fills: fills,
        }
    );
}

#[rstest]
fn test_adjust_inverse_partial_window_keeps_precision_marked_average() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(100),
        dec!(50000.50),
        2000,
    )];

    let venue = VenuePositionSnapshot {
        avg_px_precision: Some(0),
        ..venue_position_snapshot(dec!(101), dec!(50001))
    };

    let result = adjust_fills_for_partial_window(&fills, &venue, dec!(0.0001), true, None);

    assert_eq!(
        result,
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(1),
                dec!(50000.50),
                1999,
            ),
            existing_fills: fills,
        }
    );
}

#[rstest]
fn test_adjust_inverse_partial_window_reprices_when_window_average_misses() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    let fills = [
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(50000), 2000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(50), dec!(55000), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(50), dec!(60000), 4000),
    ];

    let venue = VenuePositionSnapshot {
        avg_px_precision: Some(0),
        ..venue_position_snapshot(dec!(150), dec!(54545))
    };

    let result = adjust_fills_for_partial_window(&fills, &venue, dec!(0.0001), true, None);

    let FillAdjustmentResult::AddSyntheticOpening {
        synthetic_fill,
        existing_fills,
    } = result
    else {
        panic!("expected a synthetic opening, was {result:?}");
    };

    assert_eq!(synthetic_fill.qty, dec!(50));
    assert_eq!(synthetic_fill.px.round_dp(2), dec!(57140.61));
    assert_eq!(existing_fills, fills);
    let replay = std::iter::once(&synthetic_fill).chain(&fills);
    let (qty, value) = simulate_position(replay, true);
    assert!(check_position_match(qty, value, &venue, dec!(0.0001)));
}

#[rstest]
#[case::reachable(dec!(12000), Some(dec!(20000)))]
#[case::unreachable(dec!(18000), None)]
fn test_adjust_fills_partial_window_inverse_opening_before_reduction(
    #[case] venue_avg_px: Decimal,
    #[case] expected_px: Option<Decimal>,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    let fills = [
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(10000), 2000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(15000), 3000),
    ];

    let venue_position = venue_position_snapshot(dec!(10), venue_avg_px);

    let result = adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), true, None);

    if let Some(expected_px) = expected_px {
        let FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill,
            existing_fills,
        } = result
        else {
            panic!("expected a synthetic opening, was {result:?}");
        };

        assert_eq!(
            synthetic_fill,
            FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), expected_px, 1999)
        );
        assert_eq!(existing_fills, fills);
        let replay = [synthetic_fill, fills[0].clone(), fills[1].clone()];
        let (qty, value) = simulate_position(&replay, true);
        assert_eq!(qty, dec!(10));
        assert!(check_position_match(
            qty,
            value,
            &venue_position,
            dec!(0.0001)
        ));
    } else {
        assert_eq!(result, FillAdjustmentResult::NoAdjustment);
    }
}

#[rstest]
fn test_adjust_fills_unpriceable_synthetic_opening_keeps_fills() {
    let fills = vec![FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1),
        dec!(80000),
        2000,
    )];
    let venue_position = venue_position_snapshot(dec!(2), dec!(10000));

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    assert_eq!(result, FillAdjustmentResult::NoAdjustment);
}

#[rstest]
fn test_reconciliation_price_flip_simulation_compatibility() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Start with long position: 100 @ 1.20
    // Target: -100 @ 1.25
    // Calculate reconciliation price
    let recon_px = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(1.20)),
        dec!(-100),
        Some(dec!(1.25)),
        AvgPxReconciliation::Match,
        None,
        false,
    )
    .expect("reconciliation price");

    assert_eq!(recon_px, dec!(1.25));

    // Simulate the flip with reconciliation fill (sell 200 to go from +100 to -100)
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(1.20), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(200), recon_px, 2000),
    ];

    let (final_qty, final_value) = simulate_position(&fills, false);
    assert_eq!(final_qty, dec!(-100));
    let final_avg = final_value / final_qty.abs();
    assert_eq!(final_avg, dec!(1.25), "Final average should match target");
}

#[rstest]
fn test_reconciliation_price_accumulation_simulation_compatibility() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Start with long position: 100 @ 1.20
    // Target: 200 @ 1.22
    let recon_px = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(1.20)),
        dec!(200),
        Some(dec!(1.22)),
        AvgPxReconciliation::Match,
        None,
        false,
    )
    .expect("reconciliation price");

    // Simulate accumulation with reconciliation fill
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(1.20), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), recon_px, 2000),
    ];

    let (final_qty, final_value) = simulate_position(&fills, false);
    assert_eq!(final_qty, dec!(200));
    let final_avg = final_value / final_qty.abs();
    assert_eq!(final_avg, dec!(1.22), "Final average should match target");
}

#[rstest]
#[case::long(OrderSide::Buy, dec!(1), dec!(2))]
#[case::short(OrderSide::Sell, dec!(-1), dec!(-2))]
fn test_reconciliation_price_inverse_accumulation_matches_position(
    #[case] side: OrderSide,
    #[case] current_qty: Decimal,
    #[case] target_qty: Decimal,
) {
    let instrument = InstrumentAny::CryptoPerpetual(btcusd_bybit());
    let recon_px = calculate_reconciliation_price(
        current_qty,
        Some(dec!(15000)),
        target_qty,
        Some(dec!(12000)),
        AvgPxReconciliation::Match,
        None,
        true,
    )
    .expect("reconciliation price");

    let fill = |trade_id: &str, px: Decimal| {
        OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .position_id(PositionId::from("P-1"))
            .trade_id(TradeId::from(trade_id))
            .event_id(UUID4::new())
            .order_side(side)
            .last_qty(Quantity::from(1))
            .last_px(Price::from_decimal_dp(px, instrument.price_precision()).unwrap())
            .build()
    };

    let mut position = Position::new(&instrument, fill("T-1", dec!(15000)));
    position.apply(&fill("T-2", recon_px));
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, side, dec!(1), dec!(15000), 1000),
        FillSnapshot::new(venue_order_id, side, dec!(1), recon_px, 2000),
    ];
    let (qty, value) = simulate_position(&fills, true);

    assert_eq!(recon_px, dec!(10000));
    assert_eq!(position.avg_px_open, dec!(12000));
    assert_eq!(qty, target_qty);
    assert_eq!(value / qty.abs(), dec!(12000));
}

#[rstest]
fn test_simulate_position_accumulate_short() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(98), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(-15));
    assert_eq!(value, dec!(1490)); // 10*100 + 5*98
}

#[rstest]
fn test_simulate_position_short_to_long_flip() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(15), dec!(102), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(5)); // Flipped from -10 to +5
    assert_eq!(value, dec!(510)); // Remaining 5 @ 102
}

#[rstest]
fn test_simulate_position_multiple_flips() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(105), 2000), // Flip to -5
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(110), 3000),  // Flip to +5
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(5)); // Final position: +5
    assert_eq!(value, dec!(550)); // 5 @ 110
}

#[rstest]
fn test_simulate_position_empty_fills() {
    let fills: Vec<FillSnapshot> = vec![];
    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(0));
    assert_eq!(value, dec!(0));
}

#[rstest]
fn test_detect_zero_crossings_no_crossings() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), dec!(102), 2000),
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 0);
}

#[rstest]
fn test_detect_zero_crossings_single_crossing() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(102), 2000), // Close to zero
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 1);
    assert_eq!(crossings[0], 2000);
}

#[rstest]
fn test_detect_zero_crossings_empty_fills() {
    let fills: Vec<FillSnapshot> = vec![];
    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 0);
}

#[rstest]
fn test_detect_zero_crossings_long_to_short_flip() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Buy 10, then Sell 15 -> flip from +10 to -5
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(102), 2000), // Flip
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 1);
    assert_eq!(crossings[0], 2000); // Detected the flip
}

#[rstest]
fn test_detect_zero_crossings_short_to_long_flip() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Sell 10, then Buy 20 -> flip from -10 to +10
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(102), 2000), // Flip
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 1);
    assert_eq!(crossings[0], 2000);
}

#[rstest]
fn test_detect_zero_crossings_multiple_flips() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(102), 2000), // Land on zero
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(103), 3000),  // Go short
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(15), dec!(104), 4000), // Flip to long
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 2);
    assert_eq!(crossings[0], 2000); // First zero-crossing (land on zero)
    assert_eq!(crossings[1], 4000); // Second zero-crossing (flip)
}

#[rstest]
fn test_check_position_match_outside_tolerance() {
    // Simulated avg px = 1000/10 = 100, venue = 101
    // Relative diff = 1 / 101 = 0.0099 > 0.0001
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(101)),
        dec!(0.0001),
    );
    assert!(!result);
}

#[rstest]
fn test_check_position_match_edge_of_tolerance() {
    // Simulated avg px = 1000/10 = 100, venue = 100.01
    // Relative diff = 0.01 / 100.01 = 0.00009999 < 0.0001
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(100.01)),
        dec!(0.0001),
    );
    assert!(result);
}

#[rstest]
fn test_check_position_match_zero_venue_avg_px() {
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(0)),
        dec!(0.0001),
    );
    assert!(!result); // Should fail because relative diff calculation with zero denominator
}

#[rstest]
fn test_adjust_fills_no_fills() {
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.02),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result = adjust_fills_for_partial_window(&[], &venue_position, dec!(0.0001), false, None);
    assert!(matches!(result, FillAdjustmentResult::NoAdjustment));
}

#[rstest]
fn test_adjust_fills_flat_position() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(0.01),
        dec!(4100.00),
        1000,
    )];
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0),
        avg_px: dec!(0),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);
    assert!(matches!(result, FillAdjustmentResult::NoAdjustment));
}

#[rstest]
fn test_adjust_fills_complete_lifecycle_no_adjustment() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");
    let fills = vec![
        FillSnapshot::new(
            venue_order_id,
            OrderSide::Buy,
            dec!(0.01),
            dec!(4100.00),
            1000,
        ),
        FillSnapshot::new(
            venue_order_id2,
            OrderSide::Buy,
            dec!(0.01),
            dec!(4100.00),
            2000,
        ),
    ];
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.02),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);
    assert!(matches!(result, FillAdjustmentResult::NoAdjustment));
}

#[rstest]
fn test_adjust_fills_incomplete_lifecycle_adds_synthetic() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Window only sees +0.02 @ 4200, but venue has 0.04 @ 4100
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(0.02),
        dec!(4200.00),
        2000,
    )];
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.04),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    match result {
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill,
            existing_fills,
        } => {
            assert_eq!(synthetic_fill.side, OrderSide::Buy);
            assert_eq!(synthetic_fill.qty, dec!(0.02)); // Missing 0.02
            assert_eq!(existing_fills.len(), 1);
        }
        _ => panic!("Expected AddSyntheticOpening"),
    }
}

#[rstest]
fn test_adjust_fills_with_zero_crossings() {
    let venue_order_id1 = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");
    let venue_order_id3 = create_test_venue_order_id("ORDER3");

    // Lifecycle 1: LONG 0.02 -> FLAT (zero-crossing at 2000)
    // Lifecycle 2: LONG 0.03 (current)
    let fills = vec![
        FillSnapshot::new(
            venue_order_id1,
            OrderSide::Buy,
            dec!(0.02),
            dec!(4100.00),
            1000,
        ),
        FillSnapshot::new(
            venue_order_id2,
            OrderSide::Sell,
            dec!(0.02),
            dec!(4150.00),
            2000,
        ), // Zero-crossing
        FillSnapshot::new(
            venue_order_id3,
            OrderSide::Buy,
            dec!(0.03),
            dec!(4200.00),
            3000,
        ), // Current lifecycle
    ];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.03),
        avg_px: dec!(4200.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should filter to current lifecycle only
    match result {
        FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts,
            current_lifecycle_fills,
        } => {
            assert_eq!(last_zero_crossing_ts, 2000);
            assert_eq!(current_lifecycle_fills.len(), 1);
            assert_eq!(current_lifecycle_fills[0].venue_order_id, venue_order_id3);
        }
        _ => panic!("Expected FilterToCurrentLifecycle, was {result:?}"),
    }
}

#[rstest]
fn test_adjust_fills_multiple_zero_crossings_mismatch() {
    let venue_order_id1 = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");
    let _venue_order_id3 = create_test_venue_order_id("ORDER3");
    let venue_order_id4 = create_test_venue_order_id("ORDER4");
    let venue_order_id5 = create_test_venue_order_id("ORDER5");

    // Lifecycle 1: LONG 0.05 -> FLAT
    // Lifecycle 2: Current fills produce 0.10 @ 4050, but venue has 0.05 @ 4142.04
    let fills = vec![
        FillSnapshot::new(
            venue_order_id1,
            OrderSide::Buy,
            dec!(0.05),
            dec!(4000.00),
            1000,
        ),
        FillSnapshot::new(
            venue_order_id2,
            OrderSide::Sell,
            dec!(0.05),
            dec!(4050.00),
            2000,
        ), // Zero-crossing
        FillSnapshot::new(
            venue_order_id4,
            OrderSide::Buy,
            dec!(0.05),
            dec!(4000.00),
            3000,
        ), // Current lifecycle
        FillSnapshot::new(
            venue_order_id5,
            OrderSide::Buy,
            dec!(0.05),
            dec!(4100.00),
            4000,
        ), // Current lifecycle
    ];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.05),
        avg_px: dec!(4142.04),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should replace current lifecycle with synthetic
    match result {
        FillAdjustmentResult::ReplaceCurrentLifecycle { synthetic_fill } => {
            assert_eq!(synthetic_fill.qty, dec!(0.05));
            assert_eq!(synthetic_fill.px, dec!(4142.04));
            assert_eq!(synthetic_fill.side, OrderSide::Buy);
            assert_eq!(synthetic_fill.venue_order_id, venue_order_id4);
        }
        _ => panic!("Expected ReplaceCurrentLifecycle, was {result:?}"),
    }
}

#[rstest]
fn test_adjust_fills_short_position() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Window only sees SELL 0.02 @ 4120, but venue has -0.05 @ 4100
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Sell,
        dec!(0.02),
        dec!(4120.00),
        1000,
    )];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Short,
        qty: dec!(0.05),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should add synthetic opening SHORT fill
    match result {
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill,
            existing_fills,
        } => {
            assert_eq!(synthetic_fill.side, OrderSide::Sell);
            assert_eq!(synthetic_fill.qty, dec!(0.03)); // Missing 0.03
            assert_eq!(existing_fills.len(), 1);
        }
        _ => panic!("Expected AddSyntheticOpening, was {result:?}"),
    }
}

#[rstest]
fn test_adjust_fills_timestamp_underflow_protection() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // First fill at timestamp 0 - saturating_sub should prevent underflow
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(0.01),
        dec!(4100.00),
        0,
    )];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.02),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should add synthetic fill with timestamp 0 (not u64::MAX)
    match result {
        FillAdjustmentResult::AddSyntheticOpening { synthetic_fill, .. } => {
            assert_eq!(synthetic_fill.ts_event, 0); // saturating_sub(1) from 0 = 0
        }
        _ => panic!("Expected AddSyntheticOpening, was {result:?}"),
    }
}

#[rstest]
fn test_adjust_fills_with_flip_scenario() {
    let venue_order_id1 = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");

    // Long 10 @ 100, then Sell 20 @ 105 -> flip to Short 10 @ 105
    let fills = vec![
        FillSnapshot::new(venue_order_id1, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id2, OrderSide::Sell, dec!(20), dec!(105), 2000), // Flip
    ];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Short,
        qty: dec!(10),
        avg_px: dec!(105),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should recognize the flip and match correctly
    match result {
        FillAdjustmentResult::NoAdjustment => {
            // Verify simulation matches
            let (qty, value) = simulate_position(&fills, false);
            assert_eq!(qty, dec!(-10));
            let avg = value / qty.abs();
            assert_eq!(avg, dec!(105));
        }
        _ => panic!("Expected NoAdjustment for matching flip, was {result:?}"),
    }
}

#[rstest]
fn test_detect_zero_crossings_complex_lifecycle() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Complex scenario with multiple lifecycles
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(1.20), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(50), dec!(1.25), 2000), // Reduce
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(100), dec!(1.30), 3000), // Flip to -50
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(50), dec!(1.28), 4000), // Close to zero
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(75), dec!(1.22), 5000), // Open long
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(150), dec!(1.24), 6000), // Flip to -75
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 3);
    assert_eq!(crossings[0], 3000); // First flip
    assert_eq!(crossings[1], 4000); // Close to zero
    assert_eq!(crossings[2], 6000); // Second flip
}

#[rstest]
fn test_reconciliation_price_partial_close() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Partial close scenario: 100 @ 1.20 to 50 @ 1.20
    let recon_px = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(1.20)),
        dec!(50),
        Some(dec!(1.20)),
        AvgPxReconciliation::Match,
        None,
        false,
    )
    .expect("reconciliation price");

    // Simulate partial close
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(1.20), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(50), recon_px, 2000),
    ];

    let (final_qty, final_value) = simulate_position(&fills, false);
    assert_eq!(final_qty, dec!(50));
    let final_avg = final_value / final_qty.abs();
    assert_eq!(final_avg, dec!(1.20), "Average should be maintained");
}

#[rstest]
fn test_detect_zero_crossings_identical_timestamps() {
    let venue_order_id1 = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");

    // Two fills with identical timestamps - should process deterministically
    let fills = vec![
        FillSnapshot::new(venue_order_id1, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id1, OrderSide::Sell, dec!(5), dec!(102), 2000),
        FillSnapshot::new(venue_order_id2, OrderSide::Sell, dec!(5), dec!(103), 2000), // Same ts
    ];

    let crossings = zero_crossing_timestamps(&fills);

    // Position: +10 -> +5 -> 0 (zero crossing at last fill)
    assert_eq!(crossings.len(), 1);
    assert_eq!(crossings[0], 2000);

    // Verify final position is flat
    let (qty, _) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(0));
}

#[rstest]
fn test_detect_zero_crossings_five_lifecycles() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Five complete position lifecycles: open->close repeated 5 times
    let fills = vec![
        // Lifecycle 1: Long
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(101), 2000),
        // Lifecycle 2: Short
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(20), dec!(102), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(101), 4000),
        // Lifecycle 3: Long
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(15), dec!(103), 5000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(104), 6000),
        // Lifecycle 4: Short
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(25), dec!(105), 7000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(25), dec!(104), 8000),
        // Lifecycle 5: Long (still open)
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(30), dec!(106), 9000),
    ];

    let crossings = zero_crossing_timestamps(&fills);

    // Should detect 4 zero-crossings (positions closing to flat)
    assert_eq!(crossings.len(), 4);
    assert_eq!(crossings[0], 2000);
    assert_eq!(crossings[1], 4000);
    assert_eq!(crossings[2], 6000);
    assert_eq!(crossings[3], 8000);

    // Final position should be +30
    let (qty, _) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(30));
}

#[rstest]
fn test_adjust_fills_five_zero_crossings() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Complex scenario: 4 complete lifecycles + current open position
    let fills = vec![
        // Old lifecycles (should be filtered out)
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(101), 2000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(20), dec!(102), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(101), 4000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(15), dec!(103), 5000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(104), 6000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(25), dec!(105), 7000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(25), dec!(104), 8000),
        // Current lifecycle (should be kept)
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(30), dec!(106), 9000),
    ];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(30),
        avg_px: dec!(106),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should filter to current lifecycle only (after last zero-crossing at 8000)
    match result {
        FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts,
            current_lifecycle_fills,
        } => {
            assert_eq!(last_zero_crossing_ts, 8000);
            assert_eq!(current_lifecycle_fills.len(), 1);
            assert_eq!(current_lifecycle_fills[0].ts_event, 9000);
            assert_eq!(current_lifecycle_fills[0].qty, dec!(30));
        }
        _ => panic!("Expected FilterToCurrentLifecycle, was {result:?}"),
    }
}

#[rstest]
fn test_adjust_fills_alternating_long_short_positions() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Alternating: Long -> Short -> Long -> Short -> Long
    // These are flips (sign changes) but never go to exactly zero
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(20), dec!(102), 2000), // Flip to -10
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(101), 3000), // Flip to +10
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(20), dec!(103), 4000), // Flip to -10
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(102), 5000), // Flip to +10
    ];

    // Current position: +10 @ 102
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(10),
        avg_px: dec!(102),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Position never went flat (0), just flipped sides. This is treated as one
    // continuous lifecycle since no explicit close occurred. The final position
    // matches so no adjustment needed.
    assert!(
        matches!(result, FillAdjustmentResult::NoAdjustment),
        "Expected NoAdjustment (continuous lifecycle with matching position), was {result:?}"
    );
}

#[rstest]
fn test_adjust_fills_keeps_flip_after_last_flat_close() {
    let id = create_test_venue_order_id("ORDER1");

    let fills = [
        FillSnapshot::new(id, OrderSide::Buy, dec!(2), dec!(100), 1000),
        FillSnapshot::new(id, OrderSide::Sell, dec!(2), dec!(101), 2000),
        FillSnapshot::new(id, OrderSide::Buy, dec!(3), dec!(102), 3000),
        FillSnapshot::new(id, OrderSide::Sell, dec!(5), dec!(103), 4000),
    ];

    let position = venue_position_snapshot(dec!(-2), dec!(103));

    let result = adjust_fills_for_partial_window(&fills, &position, dec!(0.0001), false, None);

    assert_eq!(
        result,
        FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts: 2000,
            current_lifecycle_fills: fills[2..].to_vec(),
        }
    );
}

#[rstest]
fn test_adjust_fills_with_flat_crossings() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Proper lifecycle boundaries with flat crossings (position goes to exactly 0)
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(102), 2000), // Close to 0
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(101), 3000), // New short
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(99), 4000),   // Close to 0
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(98), 5000),   // New long
    ];

    // Current position: +10 @ 98
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(10),
        avg_px: dec!(98),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Position went flat at ts=2000 and ts=4000
    // Current lifecycle starts after last flat (4000)
    match result {
        FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts,
            current_lifecycle_fills,
        } => {
            assert_eq!(last_zero_crossing_ts, 4000);
            assert_eq!(current_lifecycle_fills.len(), 1);
            assert_eq!(current_lifecycle_fills[0].ts_event, 5000);
            assert_eq!(current_lifecycle_fills[0].qty, dec!(10));
        }
        _ => panic!("Expected FilterToCurrentLifecycle, was {result:?}"),
    }
}

#[rstest]
fn test_replace_current_lifecycle_seeds_synthetic_id_from_first_fill() {
    let order_id_1 = create_test_venue_order_id("ORDER1");
    let order_id_2 = create_test_venue_order_id("ORDER2");
    let order_id_3 = create_test_venue_order_id("ORDER3");

    // Previous lifecycle closes, then current lifecycle has fills from multiple orders
    let fills = vec![
        FillSnapshot::new(order_id_1, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(order_id_1, OrderSide::Sell, dec!(10), dec!(102), 2000), // Close to 0
        // Current lifecycle: fills from different venue order IDs
        FillSnapshot::new(order_id_2, OrderSide::Buy, dec!(5), dec!(103), 3000),
        FillSnapshot::new(order_id_3, OrderSide::Buy, dec!(5), dec!(104), 4000),
    ];

    // Venue position differs from simulated (+10 @ 103.5) to trigger replacement
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(15),
        avg_px: dec!(105),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should replace with synthetic fill using first fill's venue_order_id (order_id_2)
    match result {
        FillAdjustmentResult::ReplaceCurrentLifecycle { synthetic_fill } => {
            assert_eq!(synthetic_fill.venue_order_id, order_id_2);
            assert_eq!(synthetic_fill.qty, dec!(15));
            assert_eq!(synthetic_fill.px, dec!(105));
        }
        _ => panic!("Expected ReplaceCurrentLifecycle, was {result:?}"),
    }
}

#[rstest]
#[case::market(OrderType::Market, false, LiquiditySide::Taker)]
#[case::stop_market(OrderType::StopMarket, false, LiquiditySide::Taker)]
#[case::trailing_stop_market(OrderType::TrailingStopMarket, false, LiquiditySide::Taker)]
#[case::market_to_limit(OrderType::MarketToLimit, false, LiquiditySide::Taker)]
#[case::limit_post_only(OrderType::Limit, true, LiquiditySide::Maker)]
#[case::limit_default(OrderType::Limit, false, LiquiditySide::NoLiquiditySide)]
fn test_inferred_fill_liquidity_side(
    #[case] order_type: OrderType,
    #[case] post_only: bool,
    #[case] expected: LiquiditySide,
) {
    let instrument = crypto_perpetual_ethusdt();
    let order = match order_type {
        OrderType::Limit => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("100.00"))
            .post_only(post_only)
            .build(),
        OrderType::StopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .trigger_price(Price::from("100.00"))
            .build(),
        OrderType::TrailingStopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .trigger_price(Price::from("100.00"))
            .trailing_offset(dec!(1.0))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build(),
        _ => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build(),
    };
    let report = make_test_report(
        instrument.id(),
        order_type,
        OrderStatus::Filled,
        "1.0",
        post_only,
    );

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };
    assert_eq!(
        filled.liquidity_side, expected,
        "order_type={order_type}, post_only={post_only}"
    );
}

#[rstest]
#[case::specified(Some(OrderSide::Sell), OrderSide::Sell)]
#[case::missing(None, OrderSide::Buy)]
fn test_inferred_fill_resolves_order_side(
    #[case] report_side: Option<OrderSide>,
    #[case] expected_side: OrderSide,
) {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "1.0",
        false,
    );
    report.order_side = report_side;

    let event = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("expected an inferred fill");
    let OrderEventAny::Filled(fill) = event else {
        panic!("Expected Filled event, was {event:?}");
    };

    assert_eq!(fill.order_side, expected_side);
}

#[rstest]
fn test_inferred_fill_no_price_returns_none() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .build();

    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Market,
        TimeInForce::Ioc,
        OrderStatus::Filled,
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    assert!(fill.is_none());
}

#[rstest]
fn test_inferred_fill_falls_back_to_order_price() {
    // The venue reports a fill but carries no price of its own, so the resting price on the
    // order is the last remaining evidence of what it executed at.
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();

    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px, Price::from("100.00"));
}

#[rstest]
fn test_inferred_fill_falls_through_unusable_venue_average() {
    // An avg_px outside the representable `Price` range cannot build a price, so resolution
    // continues to the next source rather than abandoning the fill.
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();

    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(99999999999999999999))
    .with_price(Price::from("102.00"));

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px, Price::from("102.00"));
}

#[rstest]
fn test_inferred_fill_clamps_out_of_range_avg_px() {
    // A synthetic order recovered during partial-window position reconciliation
    // can carry an avg_px derived from value/dust-qty that lies far outside the
    // instrument's band. The inferred fill must be clamped to the price band.
    let instrument = bounded_binary_option();

    let account_id = AccountId::from("TEST-001");

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.01"))
        .build();

    // Out-of-range avg_px (e.g. 43.642 observed live from value/dust-qty).
    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Sell.into(),
        OrderType::Market,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("0.01"),
        Quantity::from("0.01"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(43.642));

    let fill = create_inferred_fill(
        &order,
        &report,
        account_id,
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
fn test_synthetic_partial_window_reports_clamp_out_of_range_price() {
    // Partial-window reconciliation can synthesize an opening fill whose price is
    // value/dust-qty (30.41 observed live). The synthetic order and fill reports
    // must be capped at the instrument's max price.
    let instrument = bounded_binary_option();

    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("S-1");

    let synthetic = FillSnapshot::new(
        venue_order_id,
        OrderSide::Sell,
        dec!(0.000089), // dust qty
        dec!(30.41),    // blown-up price
        1_000_000,
    );

    let (order, fill) = create_synthetic_reports(&synthetic, account_id, &instrument).unwrap();
    assert_eq!(fill.last_px, instrument.max_price().unwrap());
    assert_eq!(
        order.venue_order_id,
        create_synthetic_venue_order_id(&synthetic, instrument.id())
    );
    assert_eq!(fill.venue_order_id, order.venue_order_id);
    assert_eq!(fill.trade_id, create_synthetic_trade_id(&synthetic));
    assert_eq!(fill.last_qty, order.filled_qty);
    assert_eq!(
        order.avg_px,
        Some(instrument.max_price().unwrap().as_decimal())
    );
}

#[rstest]
#[case(dec!(30.41), "0.99")] // blow-up well above max -> floored cap
#[case(dec!(0.999), "0.99")] // equals 3dp max on a 2dp instrument -> floored cap
#[case(dec!(0.995), "0.99")] // below max but would round up to 1.00 -> floored cap
#[case(dec!(0.50), "0.50")] // genuinely in-band -> unchanged
#[case(dec!(-0.05), "-0.05")] // negative price -> untouched (lower bound preserved)
fn test_cap_price_floors_to_precision_so_it_cannot_round_above_max(
    #[case] px: Decimal,
    #[case] expected: &str,
) {
    // A 2dp instrument whose max_price is 0.999 (3dp): the cap is the max floored
    // to 2dp (0.99), so rebuilding a Price at 2dp cannot round back above max.
    let mut bo = binary_option();
    bo.price_precision = 2;
    bo.price_increment = Price::from("0.01");
    bo.max_price = Some(Price::from("0.999"));
    let instrument = InstrumentAny::BinaryOption(bo);

    let capped = cap_price_at_instrument_max(px, &instrument);
    let rebuilt = Price::from_decimal_dp(capped, instrument.price_precision()).unwrap();
    assert!(
        rebuilt <= instrument.max_price().unwrap(),
        "{rebuilt} exceeds max"
    );
    assert_eq!(rebuilt, Price::from(expected));
}

#[rstest]
fn test_is_within_single_unit_tolerance_exact_match() {
    assert!(is_within_single_unit_tolerance(dec!(100), dec!(100), 0));
    assert!(is_within_single_unit_tolerance(
        dec!(100.12345),
        dec!(100.12345),
        5
    ));
}

#[rstest]
fn test_is_within_single_unit_tolerance_integer_precision() {
    // Integer precision requires exact match
    assert!(is_within_single_unit_tolerance(dec!(100), dec!(100), 0));
    assert!(!is_within_single_unit_tolerance(dec!(100), dec!(101), 0));
}

#[rstest]
fn test_is_within_single_unit_tolerance_fractional_precision() {
    // With precision 2, tolerance is 0.01
    assert!(is_within_single_unit_tolerance(dec!(100), dec!(100.01), 2));
    assert!(is_within_single_unit_tolerance(dec!(100), dec!(99.99), 2));
    assert!(!is_within_single_unit_tolerance(dec!(100), dec!(100.02), 2));
}

#[rstest]
fn test_is_within_single_unit_tolerance_high_precision() {
    // With precision 5, tolerance is 0.00001
    assert!(is_within_single_unit_tolerance(
        dec!(100),
        dec!(100.00001),
        5
    ));
    assert!(is_within_single_unit_tolerance(
        dec!(100),
        dec!(99.99999),
        5
    ));
    assert!(!is_within_single_unit_tolerance(
        dec!(100),
        dec!(100.00002),
        5
    ));
}

#[rstest]
fn test_create_reconciliation_accepted_uses_report_account_id_when_missing() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        Quantity::from(100),
        Quantity::from(0),
    );

    let event = create_reconciliation_accepted(&order, &report, UnixNanos::from(1_000));

    let OrderEventAny::Accepted(accepted) = event else {
        panic!("Expected OrderAccepted, was {event:?}");
    };

    assert_eq!(accepted.account_id, report.account_id);
    assert_eq!(accepted.venue_order_id, venue_order_id);
    assert!(accepted.reconciliation);
}

#[rstest]
fn test_create_synthetic_venue_order_id_format() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let id = create_synthetic_venue_order_id(&fill, InstrumentId::from("AUD/USD.SIM"));

    assert_eq!(id.as_str(), "S-f4240-e4b58780");

    // Format: S-{hex_timestamp}-{hash_suffix}
    assert!(id.as_str().starts_with("S-"));
    let parts: Vec<&str> = id.as_str().split('-').collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0], "S");
    assert!(!parts[1].is_empty());
}

#[rstest]
fn test_create_synthetic_trade_id_format() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let id = create_synthetic_trade_id(&fill);

    assert_eq!(id.as_str(), "S-f4240-4a2000b3");

    // Format: S-{hex_timestamp}-{hash_suffix}
    assert!(id.as_str().starts_with("S-"));
    let parts: Vec<&str> = id.as_str().split('-').collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0], "S");
    assert!(!parts[1].is_empty());
}

#[rstest]
fn test_create_synthetic_venue_order_id_is_deterministic() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let instrument_id = InstrumentId::from("AUD/USD.SIM");

    let first = create_synthetic_venue_order_id(&fill, instrument_id);
    let second = create_synthetic_venue_order_id(&fill, instrument_id);

    assert_eq!(first, second);
}

#[rstest]
fn test_create_synthetic_venue_order_id_differs_across_instruments() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let first = create_synthetic_venue_order_id(&fill, InstrumentId::from("AUD/USD.SIM"));
    let second = create_synthetic_venue_order_id(&fill, InstrumentId::from("EUR/USD.SIM"));

    assert_ne!(first, second);
}

#[rstest]
fn test_create_synthetic_trade_id_is_deterministic() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let first = create_synthetic_trade_id(&fill);
    let second = create_synthetic_trade_id(&fill);

    assert_eq!(first, second);
}

// Without avg_px, create_inferred_fill cannot price a synthetic market order
#[rstest]
fn test_create_synthetic_reports_populates_avg_px() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let venue_order_id = create_test_venue_order_id("ORDER1");

    let fill = FillSnapshot::new(
        venue_order_id,
        OrderSide::Sell,
        dec!(0.042),
        dec!(2355.8),
        1_000_000,
    );

    let (report, _) =
        create_synthetic_reports(&fill, AccountId::from("ETHUSDT-PERP-001"), &instrument)
            .expect("synthetic report creation should succeed");

    assert_eq!(report.avg_px, Some(dec!(2355.8)));
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty.as_decimal(), dec!(0.042));
}

#[rstest]
fn test_create_synthetic_venue_order_id_varies_with_each_field() {
    let instrument_id = InstrumentId::from("AUD/USD.SIM");

    let baseline_fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let baseline = create_synthetic_venue_order_id(&baseline_fill, instrument_id);

    let ts_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        2_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&ts_changed, instrument_id),
        "ts_event must discriminate",
    );

    let side_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Sell,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&side_changed, instrument_id),
        "side must discriminate",
    );

    let qty_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(2.50),
        dec!(100.50),
        1_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&qty_changed, instrument_id),
        "qty must discriminate",
    );

    let px_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(200.00),
        1_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&px_changed, instrument_id),
        "px must discriminate",
    );

    let venue_order_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER2"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&venue_order_changed, instrument_id),
        "source venue_order_id must discriminate",
    );
}

#[rstest]
fn test_create_synthetic_trade_id_varies_with_each_field() {
    let baseline_fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let baseline = create_synthetic_trade_id(&baseline_fill);

    let ts_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        2_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_trade_id(&ts_changed),
        "ts_event must discriminate",
    );

    let side_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Sell,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_trade_id(&side_changed),
        "side must discriminate",
    );

    let qty_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(2.50),
        dec!(100.50),
        1_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_trade_id(&qty_changed),
        "qty must discriminate",
    );

    let px_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(200.00),
        1_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_trade_id(&px_changed),
        "px must discriminate",
    );

    let venue_order_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER2"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    assert_ne!(
        baseline,
        create_synthetic_trade_id(&venue_order_changed),
        "source venue_order_id must discriminate",
    );
}

#[rstest]
fn test_create_inferred_fill_with_commission() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        "1.0",
        false,
    );

    let commission = Some(Money::new(5.0, Currency::USDT()));

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        commission,
    );

    let filled = match fill.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.commission, Some(Money::new(5.0, Currency::USDT())));
}

#[rstest]
fn test_create_inferred_fill_none_commission() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        "1.0",
        false,
    );

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.commission, None);
}

#[rstest]
#[case::one_ulp_above(dec!(1.000000001), dec!(1.0), 9, true)]
#[case::one_ulp_below(dec!(0.999999999), dec!(1.0), 9, true)]
#[case::float_bleed_within(dec!(1.0000000000000000001), dec!(1.0), 9, true)]
#[case::just_outside(dec!(1.000000011), dec!(1.0), 9, false)]
fn test_is_within_single_unit_tolerance_float_bleed(
    #[case] value1: Decimal,
    #[case] value2: Decimal,
    #[case] precision: u8,
    #[case] expected: bool,
) {
    // Guards against WebSocket-level float bleed generating a ghost fill:
    // a venue-reported quantity with sub-ulp noise must still read as equal
    // to the locally cached quantity at the instrument's precision.
    assert_eq!(
        is_within_single_unit_tolerance(value1, value2, precision),
        expected,
        "value1={value1}, value2={value2}, precision={precision}",
    );
}

#[rstest]
fn test_reconciliation_updated_strips_trigger_price_for_limit(instrument: InstrumentAny) {
    // Guards against venues that report trigger_price on non-triggerable
    // orders (e.g. Bybit sends "0.00" for Limit orders); a naive
    // pass-through panics inside LimitOrder::update, so
    // create_reconciliation_updated must force trigger_price to None and
    // the resulting event must apply cleanly.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    submit_accept(&mut order, account_id, venue_order_id);

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.00100"));
    report.trigger_price = Some(Price::from("0.00000"));

    let event = create_reconciliation_updated(&order, &report, UnixNanos::default());
    let updated = match event.clone() {
        OrderEventAny::Updated(u) => u,
        other => panic!("expected OrderUpdated, was {other:?}"),
    };

    assert_eq!(updated.trigger_price, None);
    assert_eq!(updated.price, Some(Price::from("1.00100")));

    order.apply(event).unwrap();
}
