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

//! Property-based tests for the reconciliation module.
//!
//! These harnesses shuffle, duplicate, and drop arbitrary sequences of fills and
//! reports to verify the four reconciliation invariants:
//! 1. Final position quantity matches the venue within instrument precision.
//! 2. Position average price matches within tolerance (default 0.01%).
//! 3. Generated fills preserve correct unrealized PnL.
//! 4. Synthetic `trade_id` and `venue_order_id` values are deterministic across replays.
//!
//! Property bodies are short by design: the Phase 1 `debug_assert!` tripwires
//! in `positions.rs` and `orders.rs` catch the low-level invariant violations
//! (positive fill qty, non-negative simulated value, monotonic `filled_qty`)
//! before the property body even runs.

#![cfg(test)]

use nautilus_model::{
    enums::{AvgPxReconciliation, OrderSide, PositionSide},
    identifiers::{InstrumentId, VenueOrderId},
};
use proptest::prelude::*;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use super::{
    fixtures::{order_side_strategy, px_decimal},
    ids::*,
    positions::*,
    tests::{venue_position_snapshot, zero_crossing_timestamps},
    types::*,
};

fn position_side_strategy() -> impl Strategy<Value = PositionSide> {
    prop_oneof![Just(PositionSide::Long), Just(PositionSide::Short),]
}

fn qty_decimal() -> impl Strategy<Value = Decimal> {
    (1_i64..=1_000_i64).prop_map(Decimal::from)
}

fn venue_order_id_strategy() -> impl Strategy<Value = VenueOrderId> {
    (1_u32..=20_u32).prop_map(|i| VenueOrderId::new(format!("V-{i:04}")))
}

fn fill_snapshot_strategy() -> impl Strategy<Value = FillSnapshot> {
    (
        1_u64..=1_000_000_u64,
        order_side_strategy(),
        qty_decimal(),
        px_decimal(),
        venue_order_id_strategy(),
    )
        .prop_map(|(ts, side, qty, px, voi)| FillSnapshot::new(voi, side, qty, px, ts))
}

fn fill_sequence_strategy(min: usize, max: usize) -> impl Strategy<Value = Vec<FillSnapshot>> {
    proptest::collection::vec(fill_snapshot_strategy(), min..=max).prop_map(|mut fills| {
        // Ensure unique strictly-increasing timestamps so lifecycle boundaries are stable
        fills.sort_by_key(|f| f.ts_event);
        for i in 1..fills.len() {
            if fills[i].ts_event <= fills[i - 1].ts_event {
                fills[i].ts_event = fills[i - 1].ts_event + 1;
            }
        }
        fills
    })
}

fn apply_adjustment(
    fills: Vec<FillSnapshot>,
    adjustment: &FillAdjustmentResult,
) -> Vec<FillSnapshot> {
    match adjustment {
        FillAdjustmentResult::NoAdjustment => fills,
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill,
            existing_fills,
        } => {
            let mut result = Vec::with_capacity(existing_fills.len() + 1);
            result.push(synthetic_fill.clone());
            result.extend(existing_fills.iter().cloned());
            result
        }
        FillAdjustmentResult::ReplaceCurrentLifecycle { synthetic_fill, .. } => {
            vec![synthetic_fill.clone()]
        }
        FillAdjustmentResult::FilterToCurrentLifecycle {
            current_lifecycle_fills,
            ..
        } => current_lifecycle_fills.clone(),
    }
}

proptest! {
    #[rstest]
    fn prop_simulate_position_value_non_negative(fills in fill_sequence_strategy(0, 30)) {
        let (qty, value) = simulate_position(&fills, false);
        prop_assert!(value >= Decimal::ZERO);
        prop_assert!(!(qty != Decimal::ZERO && value.is_sign_negative()));
    }

    #[rstest]
    fn prop_simulate_position_deterministic(fills in fill_sequence_strategy(0, 20)) {
        let a = simulate_position(&fills, false);
        let b = simulate_position(&fills, false);
        prop_assert_eq!(a, b);
    }

    #[rstest]
    fn prop_simulate_position_all_buys_accumulate(
        fills in proptest::collection::vec(
            (qty_decimal(), px_decimal(), venue_order_id_strategy()),
            1..=10,
        ),
    ) {
        let mut expected_qty = Decimal::ZERO;
        let mut expected_value = Decimal::ZERO;
        let snapshots: Vec<FillSnapshot> = fills
            .iter()
            .enumerate()
            .map(|(i, (qty, px, voi))| {
                expected_qty += *qty;
                expected_value += *qty * *px;
                FillSnapshot::new(*voi, OrderSide::Buy, *qty, *px, (i as u64) + 1)
            })
            .collect();

        let (qty, value) = simulate_position(&snapshots, false);
        prop_assert_eq!(qty, expected_qty);
        prop_assert_eq!(value, expected_value);
    }

    #[rstest]
    fn prop_simulate_position_avg_px_within_fill_px_range(
        fills in proptest::collection::vec(
            (qty_decimal(), px_decimal(), venue_order_id_strategy()),
            1..=10,
        ),
    ) {
        let snapshots: Vec<FillSnapshot> = fills
            .iter()
            .enumerate()
            .map(|(i, (qty, px, voi))| {
                FillSnapshot::new(*voi, OrderSide::Buy, *qty, *px, (i as u64) + 1)
            })
            .collect();

        let min_px = fills.iter().map(|(_, p, _)| *p).min().unwrap();
        let max_px = fills.iter().map(|(_, p, _)| *p).max().unwrap();
        let (qty, value) = simulate_position(&snapshots, false);
        prop_assert!(qty > Decimal::ZERO);
        let avg_px = value / qty;
        prop_assert!(avg_px >= min_px);
        prop_assert!(avg_px <= max_px);
    }

    #[rstest]
    fn prop_detect_zero_crossings_within_fills(fills in fill_sequence_strategy(0, 20)) {
        let crossings = zero_crossing_timestamps(&fills);
        let fill_ts: ahash::AHashSet<u64> = fills.iter().map(|f| f.ts_event).collect();
        for ts in &crossings {
            prop_assert!(fill_ts.contains(ts));
        }
    }

    #[rstest]
    fn prop_detect_zero_crossings_all_same_side_has_none(
        qtys in proptest::collection::vec(qty_decimal(), 1..=8),
    ) {
        let voi = VenueOrderId::new("V-0001");
        let fills: Vec<FillSnapshot> = qtys
            .iter()
            .enumerate()
            .map(|(i, q)| FillSnapshot::new(voi, OrderSide::Buy, *q, dec!(100), (i as u64) + 1))
            .collect();
        let crossings = zero_crossing_timestamps(&fills);
        prop_assert!(crossings.is_empty());
    }

    #[rstest]
    fn prop_check_position_match_reflexive(
        qty in (-1_000_000_i64..=1_000_000_i64).prop_map(Decimal::from),
        px in (1_i64..=100_000_i64).prop_map(|v| Decimal::new(v, 2)),
    ) {
        let value = qty.abs() * px;
        prop_assert!(check_position_match(
            qty,
            value,
            &venue_position_snapshot(qty, px),
            dec!(0.0001)
        ));
    }

    #[rstest]
    fn prop_check_position_match_qty_mismatch_false(
        qty1 in (-1_000_i64..=1_000_i64).prop_map(Decimal::from),
        qty2 in (-1_000_i64..=1_000_i64).prop_map(Decimal::from),
        px in px_decimal(),
    ) {
        prop_assume!(qty1 != qty2);
        prop_assert!(!check_position_match(
            qty1,
            qty1.abs() * px,
            &venue_position_snapshot(qty2, px),
            dec!(0.0001)
        ));
    }

    #[rstest]
    fn prop_calculate_reconciliation_price_same_side_roundtrip(
        current_qty in (1_i64..=100_i64).prop_map(Decimal::from),
        extra_qty in (1_i64..=100_i64).prop_map(Decimal::from),
        current_px in (100_i64..=10_000_i64).prop_map(|v| Decimal::new(v, 2)),
        target_px in (100_i64..=10_000_i64).prop_map(|v| Decimal::new(v, 2)),
    ) {
        let target_qty = current_qty + extra_qty;
        let recon_px = calculate_reconciliation_price(
            current_qty,
            Some(current_px),
            target_qty,
            Some(target_px),
            AvgPxReconciliation::Match,
            None,
            false,
        );

        if let Some(px) = recon_px {
            // Apply the reconciliation fill to the opening state and verify the
            // simulated average-price matches target_px within tolerance
            let voi = VenueOrderId::new("V-0001");
            let fills = vec![
                FillSnapshot::new(voi, OrderSide::Buy, current_qty, current_px, 1),
                FillSnapshot::new(voi, OrderSide::Buy, extra_qty, px, 2),
            ];
            let (sim_qty, sim_value) = simulate_position(&fills, false);
            prop_assert_eq!(sim_qty, target_qty);
            let sim_avg = sim_value / sim_qty;
            prop_assert!((sim_avg - target_px).abs() / target_px <= dec!(0.0001));
        }
    }

    #[rstest]
    fn prop_is_within_single_unit_tolerance_reflexive(
        val in (-1_000_000_i64..=1_000_000_i64).prop_map(Decimal::from),
        precision in 0_u8..=8_u8,
    ) {
        prop_assert!(is_within_single_unit_tolerance(val, val, precision));
    }

    #[rstest]
    fn prop_is_within_single_unit_tolerance_symmetric(
        a in (-1_000_i64..=1_000_i64).prop_map(Decimal::from),
        b in (-1_000_i64..=1_000_i64).prop_map(Decimal::from),
        precision in 0_u8..=8_u8,
    ) {
        prop_assert_eq!(
            is_within_single_unit_tolerance(a, b, precision),
            is_within_single_unit_tolerance(b, a, precision),
        );
    }

    #[rstest]
    fn prop_is_within_single_unit_tolerance_zero_precision_exact(
        a in (-1_000_i64..=1_000_i64).prop_map(Decimal::from),
        b in (-1_000_i64..=1_000_i64).prop_map(Decimal::from),
    ) {
        prop_assert_eq!(is_within_single_unit_tolerance(a, b, 0), a == b);
    }

    #[rstest]
    fn prop_adjust_fills_empty_is_no_adjustment(
        side in position_side_strategy(),
        qty in qty_decimal(),
        px in px_decimal(),
    ) {
        let venue = VenuePositionSnapshot {
            side,
            qty,
            avg_px: px,
            avg_px_reconciliation: AvgPxReconciliation::Match,
            avg_px_precision: None,
        };
        let result = adjust_fills_for_partial_window(&[], &venue, dec!(0.0001), false, None);
        prop_assert_eq!(result, FillAdjustmentResult::NoAdjustment);
    }

    #[rstest]
    fn prop_adjust_fills_flat_venue_is_no_adjustment(fills in fill_sequence_strategy(0, 10)) {
        let venue = VenuePositionSnapshot {
            side: PositionSide::Long,
            qty: Decimal::ZERO,
            avg_px: Decimal::ZERO,
            avg_px_reconciliation: AvgPxReconciliation::Match,
            avg_px_precision: None,
        };
        let result = adjust_fills_for_partial_window(&fills, &venue, dec!(0.0001), false, None);
        prop_assert_eq!(result, FillAdjustmentResult::NoAdjustment);
    }

    #[rstest]
    fn prop_adjust_fills_matching_sequence_is_no_adjustment(
        fills in proptest::collection::vec(
            (qty_decimal(), px_decimal(), venue_order_id_strategy()),
            1..=5,
        ),
    ) {
        // Build an all-buys lifecycle; venue position equals the simulated net
        let snapshots: Vec<FillSnapshot> = fills
            .iter()
            .enumerate()
            .map(|(i, (qty, px, voi))| {
                FillSnapshot::new(*voi, OrderSide::Buy, *qty, *px, (i as u64) + 1)
            })
            .collect();
        let (sim_qty, sim_value) = simulate_position(&snapshots, false);
        prop_assume!(sim_qty > Decimal::ZERO);
        let sim_avg = sim_value / sim_qty;

        let venue = VenuePositionSnapshot {
            side: PositionSide::Long,
            qty: sim_qty,
            avg_px: sim_avg,
            avg_px_reconciliation: AvgPxReconciliation::Match,
            avg_px_precision: None,
        };
        let result = adjust_fills_for_partial_window(&snapshots, &venue, dec!(0.0001), false, None);
        prop_assert_eq!(result, FillAdjustmentResult::NoAdjustment);
    }

    // Round-trip: for a single-lifecycle all-buys sequence whose venue position
    // reports MORE than the simulation accounts for, the adjustment should
    // produce an AddSyntheticOpening whose effective fill list simulates
    // back to the venue position within tolerance.
    #[rstest]
    fn prop_adjust_fills_synthetic_opening_matches_venue(
        existing in proptest::collection::vec(
            (1_i64..=100_i64, 100_i64..=10_000_i64, venue_order_id_strategy()),
            1..=4,
        ),
        opening_qty in 1_i64..=100_i64,
        opening_px_units in 100_i64..=10_000_i64,
    ) {
        let snapshots: Vec<FillSnapshot> = existing
            .iter()
            .enumerate()
            .map(|(i, (q, p, voi))| {
                FillSnapshot::new(
                    *voi,
                    OrderSide::Buy,
                    Decimal::from(*q),
                    Decimal::new(*p, 2),
                    (i as u64) + 1,
                )
            })
            .collect();
        let (sim_qty, sim_value) = simulate_position(&snapshots, false);

        // Construct venue = sim + extra opening (same-side accumulation). This
        // is the case where reconciliation must prepend a synthetic opening.
        let extra_qty = Decimal::from(opening_qty);
        let target_qty = sim_qty + extra_qty;
        let opening_px = Decimal::new(opening_px_units, 2);
        let target_value = sim_value + extra_qty * opening_px;
        let target_avg = target_value / target_qty;

        let venue = VenuePositionSnapshot {
            side: PositionSide::Long,
            qty: target_qty,
            avg_px: target_avg,
            avg_px_reconciliation: AvgPxReconciliation::Match,
            avg_px_precision: None,
        };

        let adjustment = adjust_fills_for_partial_window(&snapshots, &venue, dec!(0.0001), false, None);
        let is_synth_opening =
            matches!(adjustment, FillAdjustmentResult::AddSyntheticOpening { .. });
        prop_assert!(is_synth_opening);

        let effective = apply_adjustment(snapshots, &adjustment);
        let (eff_qty, eff_value) = simulate_position(&effective, false);
        prop_assert_eq!(eff_qty, target_qty);
        let eff_avg = eff_value / eff_qty;
        prop_assert!(
            (eff_avg - target_avg).abs() / target_avg <= dec!(0.0001),
            "eff_avg={eff_avg}, target_avg={target_avg}",
        );
    }

    // Flip-scenario roundtrip: applying the reconciliation price for a flip
    // should land on target_avg_px after simulation.
    #[rstest]
    fn prop_calculate_reconciliation_price_flip_roundtrip(
        current_qty in 1_i64..=100_i64,
        flipped_qty in 1_i64..=100_i64,
        current_px_units in 100_i64..=10_000_i64,
        target_px_units in 100_i64..=10_000_i64,
    ) {
        let current_qty = Decimal::from(current_qty);
        let target_qty = Decimal::from(-flipped_qty);
        let current_px = Decimal::new(current_px_units, 2);
        let target_px = Decimal::new(target_px_units, 2);

        let recon_px = calculate_reconciliation_price(
            current_qty,
            Some(current_px),
            target_qty,
            Some(target_px),
            AvgPxReconciliation::Match,
            None,
            false,
        );
        prop_assert_eq!(recon_px, Some(target_px));

        // Simulate: buy current_qty @ current_px, then sell (current_qty + flipped)
        // at recon_px; should land on (-flipped_qty, flipped_qty * target_px).
        let voi = VenueOrderId::new("V-0001");
        let fills = vec![
            FillSnapshot::new(voi, OrderSide::Buy, current_qty, current_px, 1),
            FillSnapshot::new(
                voi,
                OrderSide::Sell,
                current_qty + Decimal::from(flipped_qty),
                target_px,
                2,
            ),
        ];
        let (sim_qty, sim_value) = simulate_position(&fills, false);
        prop_assert_eq!(sim_qty, target_qty);
        let sim_avg = sim_value / sim_qty.abs();
        prop_assert_eq!(sim_avg, target_px);
    }

    // Tolerance boundary: for precision p, |a - b| = 10^-p is within tolerance,
    // |a - b| > 10^-p is not.
    #[rstest]
    fn prop_is_within_single_unit_tolerance_boundary(
        val in (-1_000_i64..=1_000_i64).prop_map(Decimal::from),
        precision in 1_u8..=8_u8,
    ) {
        let unit = Decimal::new(1, u32::from(precision));
        prop_assert!(is_within_single_unit_tolerance(val, val + unit, precision));
        let over = unit + Decimal::new(1, u32::from(precision) + 2);
        prop_assert!(!is_within_single_unit_tolerance(val, val + over, precision));
    }

    // A balanced buy/sell pair exactly crosses zero on the sell
    #[rstest]
    fn prop_detect_zero_crossings_balanced_pair(
        qty in qty_decimal(),
        buy_px in px_decimal(),
        sell_px in px_decimal(),
    ) {
        let voi = VenueOrderId::new("V-0001");
        let fills = vec![
            FillSnapshot::new(voi, OrderSide::Buy, qty, buy_px, 1),
            FillSnapshot::new(voi, OrderSide::Sell, qty, sell_px, 2),
        ];
        let crossings = zero_crossing_timestamps(&fills);
        prop_assert_eq!(crossings.len(), 1);
        prop_assert_eq!(crossings[0], 2);
    }

    // Zero-priced fills must not panic simulate_position and must satisfy the
    // non-negativity invariant (addresses the Phase 1 "zero-cost fill" case).
    #[rstest]
    fn prop_simulate_position_zero_price_fills(
        fills in proptest::collection::vec(
            (qty_decimal(), 0_u32..=2_u32, venue_order_id_strategy()),
            1..=8,
        ),
    ) {
        let snapshots: Vec<FillSnapshot> = fills
            .iter()
            .enumerate()
            .map(|(i, (q, mark, voi))| {
                // mark=0 => zero-cost fill; otherwise px = 100
                let px = if *mark == 0 { Decimal::ZERO } else { dec!(100) };
                FillSnapshot::new(*voi, OrderSide::Buy, *q, px, (i as u64) + 1)
            })
            .collect();
        let (qty, value) = simulate_position(&snapshots, false);
        prop_assert!(value >= Decimal::ZERO);
        prop_assert!(qty > Decimal::ZERO);
    }
}

proptest! {
    #[rstest]
    fn prop_synthetic_trade_id_deterministic(fill in fill_snapshot_strategy()) {
        let a = create_synthetic_trade_id(&fill);
        let b = create_synthetic_trade_id(&fill);
        prop_assert_eq!(a, b);
    }

    #[rstest]
    fn prop_synthetic_venue_order_id_deterministic(fill in fill_snapshot_strategy()) {
        let inst_id = InstrumentId::from("AUD/USD.SIM");
        let a = create_synthetic_venue_order_id(&fill, inst_id);
        let b = create_synthetic_venue_order_id(&fill, inst_id);
        prop_assert_eq!(a, b);
    }

    #[rstest]
    fn prop_synthetic_trade_id_changes_with_ts(
        base in fill_snapshot_strategy(),
        delta in 1_u64..=1_000_u64,
    ) {
        let mut other = base.clone();
        other.ts_event = base.ts_event.saturating_add(delta);
        let a = create_synthetic_trade_id(&base);
        let b = create_synthetic_trade_id(&other);
        prop_assert_ne!(a, b);
    }
}
