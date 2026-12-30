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
#[case::coarse_without_precision(dec!(0.56), dec!(0.5599), None, false)]
#[case::one_unit(dec!(0.56), dec!(0.5599), Some(4), true)]
#[case::one_unit_plus_relative(dec!(0.56005), dec!(0.5599), Some(4), true)]
#[case::beyond_allowance(dec!(0.56006), dec!(0.5599), Some(4), false)]
#[case::whole_unit(dec!(2), dec!(1), Some(0), true)]
#[case::above_decimal_scale(dec!(0.56), dec!(0.5599), Some(29), false)]
#[case::zero_venue_price(dec!(0.0001), dec!(0), Some(4), false)]
fn test_position_prices_match_with_venue_precision(
    #[case] cached_avg_px: Decimal,
    #[case] venue_avg_px: Decimal,
    #[case] venue_precision: Option<u8>,
    #[case] expected: bool,
) {
    assert_eq!(
        position_prices_match(cached_avg_px, venue_avg_px, None, venue_precision),
        expected
    );
}

#[rstest]
#[case::increase(dec!(1), Some(dec!(55000)), dec!(2), Some(dec!(65000)), Some(dec!(55000)))]
#[case::reduction(dec!(2), Some(dec!(55000)), dec!(1), Some(dec!(60000)), Some(dec!(55000)))]
#[case::short_increase(dec!(-1), Some(dec!(55000)), dec!(-2), Some(dec!(65000)), Some(dec!(55000)))]
#[case::open_from_flat(dec!(0), None, dec!(1), Some(dec!(60000)), Some(dec!(60000)))]
#[case::reversal(dec!(1), Some(dec!(55000)), dec!(-1), Some(dec!(70000)), Some(dec!(70000)))]
#[case::close_to_flat(dec!(1), Some(dec!(55000)), dec!(0), None, Some(dec!(55000)))]
#[case::unknown_current_average(dec!(1), None, dec!(2), Some(dec!(65000)), Some(dec!(65000)))]
fn test_reconciliation_price_opening_only_average(
    #[case] current_qty: Decimal,
    #[case] current_avg_px: Option<Decimal>,
    #[case] target_qty: Decimal,
    #[case] target_avg_px: Option<Decimal>,
    #[case] expected: Option<Decimal>,
) {
    let result = calculate_reconciliation_price(
        current_qty,
        current_avg_px,
        target_qty,
        target_avg_px,
        AvgPxReconciliation::OpeningOnly,
        None,
        false,
    );

    assert_eq!(result, expected);
}

#[rstest]
#[case::matching_coarse_average(dec!(0.5599), Some(4), dec!(0.56))]
#[case::exact_average_solves(dec!(0.5599), None, dec!(0.0599))]
#[case::exact_matching_average_solves(dec!(0.56003), None, dec!(0.71003))]
#[case::mismatched_coarse_average_solves(dec!(0.5602), Some(4), dec!(1.5602))]
fn test_reconciliation_price_increase_with_venue_precision(
    #[case] target_avg_px: Decimal,
    #[case] target_avg_px_precision: Option<u8>,
    #[case] expected: Decimal,
) {
    let result = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(0.56)),
        dec!(100.02),
        Some(target_avg_px),
        AvgPxReconciliation::Match,
        target_avg_px_precision,
        false,
    );

    assert_eq!(result, Some(expected));
}

#[rstest]
fn test_reconciliation_price_flat_to_long(_instrument: InstrumentAny) {
    let result = calculate_reconciliation_price(
        dec!(0),
        None,
        dec!(10),
        Some(dec!(100)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    assert_eq!(result.unwrap(), dec!(100));
}

#[rstest]
fn test_reconciliation_price_no_target_avg_px(_instrument: InstrumentAny) {
    let result = calculate_reconciliation_price(
        dec!(5),
        Some(dec!(100)),
        dec!(10),
        None,
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_none());
}

#[rstest]
fn test_reconciliation_price_no_quantity_change(_instrument: InstrumentAny) {
    let result = calculate_reconciliation_price(
        dec!(10),
        Some(dec!(100)),
        dec!(10),
        Some(dec!(105)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_none());
}

#[rstest]
fn test_reconciliation_price_long_position_increase(_instrument: InstrumentAny) {
    let result = calculate_reconciliation_price(
        dec!(10),
        Some(dec!(100)),
        dec!(15),
        Some(dec!(102)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    // Expected: (15 * 102 - 10 * 100) / 5 = (1530 - 1000) / 5 = 106
    assert_eq!(result.unwrap(), dec!(106));
}

#[rstest]
fn test_reconciliation_price_flat_to_short(_instrument: InstrumentAny) {
    let result = calculate_reconciliation_price(
        dec!(0),
        None,
        dec!(-10),
        Some(dec!(100)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    assert_eq!(result.unwrap(), dec!(100));
}

#[rstest]
fn test_reconciliation_price_long_to_flat(_instrument: InstrumentAny) {
    // Close long position to flat: 100 @ 1.20 to 0
    // When closing to flat, reconciliation price equals current average price
    let result = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(1.20)),
        dec!(0),
        Some(dec!(0)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    assert_eq!(result.unwrap(), dec!(1.20));
}

#[rstest]
fn test_reconciliation_price_short_to_flat(_instrument: InstrumentAny) {
    // Close short position to flat: -50 @ 2.50 to 0
    // When closing to flat, reconciliation price equals current average price
    let result = calculate_reconciliation_price(
        dec!(-50),
        Some(dec!(2.50)),
        dec!(0),
        None,
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    assert_eq!(result.unwrap(), dec!(2.50));
}

#[rstest]
fn test_reconciliation_price_short_position_increase(_instrument: InstrumentAny) {
    // Short position increase: -100 @ 1.30 to -200 @ 1.28
    // (−200 × 1.28) = (−100 × 1.30) + (−100 × reconciliation_px)
    // −256 = −130 + (−100 × reconciliation_px)
    // reconciliation_px = 1.26
    let result = calculate_reconciliation_price(
        dec!(-100),
        Some(dec!(1.30)),
        dec!(-200),
        Some(dec!(1.28)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    assert_eq!(result.unwrap(), dec!(1.26));
}

#[rstest]
fn test_reconciliation_price_long_position_decrease(_instrument: InstrumentAny) {
    // Long position decrease: 200 @ 1.20 to 100 @ 1.20
    let result = calculate_reconciliation_price(
        dec!(200),
        Some(dec!(1.20)),
        dec!(100),
        Some(dec!(1.20)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    assert_eq!(result.unwrap(), dec!(1.20));
}

#[rstest]
fn test_reconciliation_price_long_to_short_flip(_instrument: InstrumentAny) {
    // Long to short flip: 100 @ 1.20 to -100 @ 1.25
    // Due to netting simulation resetting value on flip, reconciliation_px = target_avg_px
    let result = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(1.20)),
        dec!(-100),
        Some(dec!(1.25)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    assert_eq!(result.unwrap(), dec!(1.25));
}

#[rstest]
fn test_reconciliation_price_short_to_long_flip(_instrument: InstrumentAny) {
    // Short to long flip: -100 @ 1.30 to 100 @ 1.25
    // Due to netting simulation resetting value on flip, reconciliation_px = target_avg_px
    let result = calculate_reconciliation_price(
        dec!(-100),
        Some(dec!(1.30)),
        dec!(100),
        Some(dec!(1.25)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    assert_eq!(result.unwrap(), dec!(1.25));
}

#[rstest]
fn test_reconciliation_price_complex_scenario(_instrument: InstrumentAny) {
    // Complex: 150 @ 1.23456 to 250 @ 1.24567
    // (250 × 1.24567) = (150 × 1.23456) + (100 × reconciliation_px)
    // 311.4175 = 185.184 + (100 × reconciliation_px)
    // reconciliation_px = 1.262335
    let result = calculate_reconciliation_price(
        dec!(150),
        Some(dec!(1.23456)),
        dec!(250),
        Some(dec!(1.24567)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_some());
    assert_eq!(result.unwrap(), dec!(1.262335));
}

#[rstest]
fn test_reconciliation_price_zero_target_avg_px(_instrument: InstrumentAny) {
    let result = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(1.20)),
        dec!(200),
        Some(dec!(0)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_none());
}

#[rstest]
fn test_reconciliation_price_negative_price(_instrument: InstrumentAny) {
    // Negative price calculation: 100 @ 2.00 to 200 @ 1.00
    // (200 × 1.00) = (100 × 2.00) + (100 × reconciliation_px)
    // 200 = 200 + (100 × reconciliation_px)
    // reconciliation_px = 0 (should return None as price must be positive)
    let result = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(2.00)),
        dec!(200),
        Some(dec!(1.00)),
        AvgPxReconciliation::Match,
        None,
        false,
    );
    assert!(result.is_none());
}

#[rstest]
fn test_reconciliation_price_inverse_accumulation_without_positive_price() {
    let calculate = |divides_notional_by_price| {
        calculate_reconciliation_price(
            dec!(1),
            Some(dec!(10000)),
            dec!(2),
            Some(dec!(25000)),
            AvgPxReconciliation::Match,
            None,
            divides_notional_by_price,
        )
    };

    assert_eq!(calculate(false), Some(dec!(40000)));
    assert_eq!(calculate(true), None);
}

#[rstest]
fn test_check_position_reconciliation_both_flat() {
    let report = PositionStatusReport::new(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUDUSD.SIM"),
        PositionSide::Flat,
        Quantity::from("0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
        None,
        None,
    );

    let result = check_position_reconciliation(&report, dec!(0), Some(5));
    assert!(result);
}

#[rstest]
fn test_check_position_reconciliation_exact_match_long() {
    let report = PositionStatusReport::new(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUDUSD.SIM"),
        PositionSide::Long,
        Quantity::from("100"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
        None,
        None,
    );

    let result = check_position_reconciliation(&report, dec!(100), Some(0));
    assert!(result);
}

#[rstest]
fn test_check_position_reconciliation_exact_match_short() {
    let report = PositionStatusReport::new(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUDUSD.SIM"),
        PositionSide::Short,
        Quantity::from("50"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
        None,
        None,
    );

    let result = check_position_reconciliation(&report, dec!(-50), Some(0));
    assert!(result);
}

#[rstest]
fn test_check_position_reconciliation_within_tolerance() {
    let report = PositionStatusReport::new(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUDUSD.SIM"),
        PositionSide::Long,
        Quantity::from("100.00001"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
        None,
        None,
    );

    // Cached qty is slightly different but within tolerance
    let result = check_position_reconciliation(&report, dec!(100.00000), Some(5));
    assert!(result);
}

#[rstest]
fn test_check_position_reconciliation_discrepancy() {
    let report = PositionStatusReport::new(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUDUSD.SIM"),
        PositionSide::Long,
        Quantity::from("100"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
        None,
        None,
    );

    // Cached qty is significantly different
    let result = check_position_reconciliation(&report, dec!(50), Some(0));
    assert!(!result);
}
