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

use indexmap::IndexMap;
use nautilus_core::UnixNanos;
use nautilus_model::{
    enums::{
        AvgPxReconciliation, LiquiditySide, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce,
    },
    events::OrderEventAny,
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, TradeId, VenueOrderId,
    },
    instruments::{Instrument, InstrumentAny, stubs::audusd_sim},
    orders::{Order, OrderAny, OrderTestBuilder, stubs::TestOrderEventStubs},
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{Currency, Money, Price, Quantity},
};
use proptest::prelude::*;
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

use super::{
    ids::*, orders::*, positions::*, reconciliation_price, tests::venue_position_snapshot, types::*,
};

fn instrument() -> InstrumentAny {
    InstrumentAny::CurrencyPair(audusd_sim())
}

fn submit_accept(order: &mut OrderAny, account_id: AccountId, venue_order_id: VenueOrderId) {
    let submitted = TestOrderEventStubs::submitted(order, account_id);
    order.apply(submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(order, account_id, venue_order_id);
    order.apply(accepted).unwrap();
}

fn apply_fill(
    order: &mut OrderAny,
    instrument: &InstrumentAny,
    trade_id: TradeId,
    last_qty: Quantity,
    last_px: Price,
) {
    let fill = TestOrderEventStubs::filled(
        order,
        instrument,
        Some(trade_id),
        None,
        Some(last_px),
        Some(last_qty),
        Some(LiquiditySide::Taker),
        None,
        None,
        None,
    );
    order.apply(fill).unwrap();
}

fn order_side_strategy() -> impl Strategy<Value = OrderSide> {
    prop_oneof![Just(OrderSide::Buy), Just(OrderSide::Sell)]
}

fn position_side_strategy() -> impl Strategy<Value = PositionSide> {
    prop_oneof![Just(PositionSide::Long), Just(PositionSide::Short),]
}

fn qty_decimal() -> impl Strategy<Value = Decimal> {
    (1_i64..=1_000_i64).prop_map(Decimal::from)
}

fn px_decimal() -> impl Strategy<Value = Decimal> {
    (1_i64..=100_000_i64).prop_map(|v| Decimal::new(v, 2))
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
        let crossings = detect_zero_crossings(&fills);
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
        let crossings = detect_zero_crossings(&fills);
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
    fn prop_calculate_reconciliation_price_no_change(
        qty in (1_i64..=1_000_i64).prop_map(Decimal::from),
        px in px_decimal(),
    ) {
        let result = calculate_reconciliation_price(qty, Some(px), qty, Some(px), AvgPxReconciliation::Match, None, false);
        prop_assert_eq!(result, None);
    }

    #[rstest]
    fn prop_calculate_reconciliation_price_flat_to_target(
        target_qty in (1_i64..=1_000_i64).prop_map(Decimal::from),
        target_px in px_decimal(),
    ) {
        let result = calculate_reconciliation_price(
            Decimal::ZERO,
            None,
            target_qty,
            Some(target_px),
            AvgPxReconciliation::Match,
            None,
            false,
        );
        prop_assert_eq!(result, Some(target_px));
    }

    #[rstest]
    fn prop_calculate_reconciliation_price_close_to_flat_uses_current_px(
        qty in (1_i64..=1_000_i64).prop_map(Decimal::from),
        px in px_decimal(),
    ) {
        let result = calculate_reconciliation_price(qty, Some(px), Decimal::ZERO, None, AvgPxReconciliation::Match, None, false);
        prop_assert_eq!(result, Some(px));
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
        let crossings = detect_zero_crossings(&fills);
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

fn build_market_order(instrument: &InstrumentAny, qty: u64) -> OrderAny {
    OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(qty))
        .build()
}

fn fill_report_for(
    instrument_id: InstrumentId,
    venue_order_id: VenueOrderId,
    trade_id: TradeId,
    last_qty: Quantity,
    last_px: Price,
) -> FillReport {
    FillReport::new(
        AccountId::from("SIM-001"),
        instrument_id,
        venue_order_id,
        trade_id,
        OrderSide::Buy,
        last_qty,
        last_px,
        Money::new(0.0, Currency::USD()),
        LiquiditySide::Taker,
        None,
        None,
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
}

fn status_report_for(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    instrument_id: InstrumentId,
    quantity: Quantity,
    filled_qty: Quantity,
    status: OrderStatus,
) -> OrderStatusReport {
    OrderStatusReport::new(
        AccountId::from("SIM-001"),
        instrument_id,
        Some(client_order_id),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Market,
        TimeInForce::Gtc,
        status,
        quantity,
        filled_qty,
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
}

proptest! {
    #[rstest]
    fn prop_reconcile_fill_report_deterministic(
        order_qty in 10_u64..=1_000_u64,
        fill_qty in 1_u64..=10_u64,
    ) {
        let inst = instrument();
        let order = build_market_order(&inst, order_qty);
        let report = fill_report_for(
            inst.id(),
            VenueOrderId::from("V-001"),
            TradeId::from("T-001"),
            Quantity::from(fill_qty),
            Price::from("1.00000"),
        );

        let a = reconcile_fill_report(&order, &report, &inst, UnixNanos::default(), false);
        let b = reconcile_fill_report(&order, &report, &inst, UnixNanos::default(), false);
        match (a, b) {
            (Some(OrderEventAny::Filled(fa)), Some(OrderEventAny::Filled(fb))) => {
                prop_assert_eq!(fa.trade_id, fb.trade_id);
                prop_assert_eq!(fa.venue_order_id, fb.venue_order_id);
                prop_assert_eq!(fa.last_qty, fb.last_qty);
                prop_assert_eq!(fa.last_px, fb.last_px);
                prop_assert_eq!(fa.liquidity_side, fb.liquidity_side);
                prop_assert_eq!(fa.reconciliation, fb.reconciliation);
            }
            (None, None) => {}
            other => {
                return Err(TestCaseError::fail(format!(
                    "non-deterministic reconcile_fill_report result: {other:?}",
                )));
            }
        }
    }

    #[rstest]
    fn prop_reconcile_fill_report_duplicate_returns_none(
        order_qty in 10_u64..=1_000_u64,
        fill_qty in 1_u64..=10_u64,
    ) {
        let inst = instrument();
        let account_id = AccountId::from("SIM-001");
        let voi = VenueOrderId::from("V-001");
        let trade_id = TradeId::from("T-001");

        let mut order = build_market_order(&inst, order_qty);
        submit_accept(&mut order, account_id, voi);
        apply_fill(
            &mut order,
            &inst,
            trade_id,
            Quantity::from(fill_qty),
            Price::from("1.00000"),
        );

        let report = fill_report_for(
            inst.id(),
            voi,
            trade_id,
            Quantity::from(fill_qty),
            Price::from("1.00000"),
        );
        let result = reconcile_fill_report(&order, &report, &inst, UnixNanos::default(), false);
        prop_assert!(result.is_none());
    }

    #[rstest]
    fn prop_reconcile_fill_report_overfill_blocked_when_disallowed(
        order_qty in 1_u64..=100_u64,
        overfill in 1_u64..=50_u64,
    ) {
        let inst = instrument();
        let order = build_market_order(&inst, order_qty);
        let report_qty = Quantity::from(order_qty + overfill);
        let report_px = Price::from("1.00000");
        let trade_id = TradeId::from("T-001");
        let voi = VenueOrderId::from("V-001");
        let report = fill_report_for(inst.id(), voi, trade_id, report_qty, report_px);
        let result = reconcile_fill_report(&order, &report, &inst, UnixNanos::default(), false);
        prop_assert!(result.is_none());

        let allowed = reconcile_fill_report(&order, &report, &inst, UnixNanos::default(), true);
        if let Some(OrderEventAny::Filled(filled)) = allowed {
            prop_assert_eq!(filled.last_qty, report_qty);
            prop_assert_eq!(filled.last_px, report_px);
            prop_assert_eq!(filled.trade_id, trade_id);
            prop_assert!(filled.reconciliation);
        } else {
            return Err(TestCaseError::fail("expected OrderFilled when overfill allowed"));
        }
    }

    #[rstest]
    fn prop_should_reconciliation_update_same_state_false(
        qty in 1_u64..=1_000_u64,
    ) {
        let inst = instrument();
        let mut order = build_market_order(&inst, qty);
        submit_accept(
            &mut order,
            AccountId::from("SIM-001"),
            VenueOrderId::from("V-001"),
        );
        let report = status_report_for(
            order.client_order_id(),
            VenueOrderId::from("V-001"),
            inst.id(),
            Quantity::from(qty),
            Quantity::from(0),
            OrderStatus::Accepted,
        );
        prop_assert!(!should_reconciliation_update(&order, &report));
    }

    #[rstest]
    fn prop_should_reconciliation_update_quantity_below_filled_false(
        order_qty in 10_u64..=1_000_u64,
        fill_qty in 1_u64..=10_u64,
    ) {
        let inst = instrument();
        let account_id = AccountId::from("SIM-001");
        let voi = VenueOrderId::from("V-001");

        let mut order = build_market_order(&inst, order_qty);
        submit_accept(&mut order, account_id, voi);
        apply_fill(
            &mut order,
            &inst,
            TradeId::from("T-001"),
            Quantity::from(fill_qty),
            Price::from("1.00000"),
        );

        // Venue claims a new quantity strictly less than current filled_qty
        let report_qty = fill_qty.saturating_sub(1);
        let report = status_report_for(
            order.client_order_id(),
            voi,
            inst.id(),
            Quantity::from(report_qty),
            Quantity::from(fill_qty),
            OrderStatus::PartiallyFilled,
        );
        prop_assert!(!should_reconciliation_update(&order, &report));
    }

    #[rstest]
    fn prop_reconcile_order_report_in_sync_returns_none(
        qty in 1_u64..=1_000_u64,
    ) {
        let inst = instrument();
        let account_id = AccountId::from("SIM-001");
        let voi = VenueOrderId::from("V-001");

        let mut order = OrderTestBuilder::new(OrderType::Limit)
            .instrument_id(inst.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from(qty))
            .price(Price::from("1.00000"))
            .build();
        submit_accept(&mut order, account_id, voi);

        let mut report = status_report_for(
            order.client_order_id(),
            voi,
            inst.id(),
            Quantity::from(qty),
            Quantity::from(0),
            OrderStatus::Accepted,
        );
        report.price = Some(Price::from("1.00000"));

        let result = reconcile_order_report(&order, &report, Some(&inst), UnixNanos::default());
        prop_assert!(result.is_none());
    }

    #[rstest]
    fn prop_create_incremental_inferred_fill_equal_qty_none(
        order_qty in 10_u64..=1_000_u64,
        filled in 1_u64..=10_u64,
    ) {
        let inst = instrument();
        let account_id = AccountId::from("SIM-001");
        let voi = VenueOrderId::from("V-001");

        let mut order = build_market_order(&inst, order_qty);
        submit_accept(&mut order, account_id, voi);
        apply_fill(
            &mut order,
            &inst,
            TradeId::from("T-001"),
            Quantity::from(filled),
            Price::from("1.00000"),
        );

        // Report.filled_qty == order.filled_qty: no incremental fill emitted
        let mut report = status_report_for(
            order.client_order_id(),
            voi,
            inst.id(),
            Quantity::from(order_qty),
            Quantity::from(filled),
            OrderStatus::PartiallyFilled,
        );
        report.avg_px = Some(dec!(1.00000));
        let result = create_incremental_inferred_fill(
            &order,
            &report,
            &account_id,
            &inst,
            UnixNanos::default(),
            None,
        );
        prop_assert!(result.is_none());
    }

    #[rstest]
    fn prop_create_incremental_inferred_fill_produces_event_for_positive_diff(
        order_qty in 10_u64..=1_000_u64,
        filled in 1_u64..=5_u64,
        incr in 1_u64..=5_u64,
    ) {
        let inst = instrument();
        let account_id = AccountId::from("SIM-001");
        let voi = VenueOrderId::from("V-001");

        let mut order = build_market_order(&inst, order_qty);
        submit_accept(&mut order, account_id, voi);
        apply_fill(
            &mut order,
            &inst,
            TradeId::from("T-001"),
            Quantity::from(filled),
            Price::from("1.00000"),
        );

        let report_filled = filled + incr;
        prop_assume!(report_filled <= order_qty);
        let mut report = status_report_for(
            order.client_order_id(),
            voi,
            inst.id(),
            Quantity::from(order_qty),
            Quantity::from(report_filled),
            OrderStatus::PartiallyFilled,
        );
        report.avg_px = Some(dec!(1.00000));

        let result = create_incremental_inferred_fill(
            &order,
            &report,
            &account_id,
            &inst,
            UnixNanos::default(),
            None,
        );

        if let Some(OrderEventAny::Filled(f)) = result {
            prop_assert_eq!(f.last_qty, Quantity::from(incr));
            prop_assert_eq!(f.last_px, Price::from("1.00000"));
            prop_assert_eq!(f.account_id, account_id);
            prop_assert!(f.reconciliation);
        } else {
            return Err(TestCaseError::fail(
                "expected OrderFilled event for positive fill diff",
            ));
        }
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
    fn prop_inferred_reconciliation_trade_id_deterministic(
        side in order_side_strategy(),
        qty_units in 1_i64..=1_000_i64,
        px_units in 1_i64..=100_000_i64,
        ts in 1_u64..=10_000_000_u64,
    ) {
        let account_id = AccountId::from("SIM-001");
        let inst_id = InstrumentId::from("AUD/USD.SIM");
        let client_order_id = ClientOrderId::from("O-001");
        let voi = VenueOrderId::from("V-001");
        let position_id = PositionId::new("P-001");
        let filled = Quantity::from(qty_units as u64);
        let last_qty = Quantity::from(qty_units as u64);
        let last_px = Price::from_decimal_dp(Decimal::new(px_units, 5), 5).unwrap();
        let ts_last = UnixNanos::from(ts);

        let a = create_inferred_reconciliation_trade_id(
            account_id,
            inst_id,
            client_order_id,
            Some(voi),
            side,
            OrderType::Market,
            filled,
            last_qty,
            last_px,
            position_id,
            ts_last,
        );
        let b = create_inferred_reconciliation_trade_id(
            account_id,
            inst_id,
            client_order_id,
            Some(voi),
            side,
            OrderType::Market,
            filled,
            last_qty,
            last_px,
            position_id,
            ts_last,
        );
        prop_assert_eq!(a, b);
        prop_assert!(is_inferred_reconciliation_trade_id_format(&a));
    }

    #[rstest]
    fn prop_position_reconciliation_venue_order_id_deterministic(
        side in order_side_strategy(),
        qty_units in 1_i64..=1_000_i64,
        px_units in 1_i64..=100_000_i64,
        ts in 1_u64..=10_000_000_u64,
    ) {
        let account_id = AccountId::from("SIM-001");
        let inst_id = InstrumentId::from("AUD/USD.SIM");
        let qty = Quantity::from(qty_units as u64);
        let px = Price::from_decimal_dp(Decimal::new(px_units, 5), 5).unwrap();
        let ts_last = UnixNanos::from(ts);

        let a = create_position_reconciliation_venue_order_id(
            account_id,
            inst_id,
            side,
            OrderType::Market,
            qty,
            Some(px),
            None,
            Some("recon"),
            ts_last,
        );
        let b = create_position_reconciliation_venue_order_id(
            account_id,
            inst_id,
            side,
            OrderType::Market,
            qty,
            Some(px),
            None,
            Some("recon"),
            ts_last,
        );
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

fn build_limit_order(instrument: &InstrumentAny, qty: u64, price_units: u64) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(qty))
        .price(Price::from_decimal_dp(Decimal::new(price_units as i64, 5), 5).unwrap())
        .build()
}

proptest! {
    // Patch invariant: a single call to generate_reconciliation_order_events
    // must converge the local projection to the venue snapshot for any open
    // order whose venue snapshot reflects a confirmed (non-pending) state,
    // and a second call against the same snapshot must produce no events.
    #[rstest]
    fn prop_continuous_reconciliation_converges_in_one_pass(
        local_qty in 1_u64..=2_000_u64,
        venue_qty in 1_u64..=2_000_u64,
        local_px in 1_u64..=100_000_u64,
        venue_px in 1_u64..=100_000_u64,
        venue_filled in 0_u64..=2_000_u64,
    ) {
        let inst = instrument();
        prop_assume!(venue_filled <= venue_qty);
        prop_assume!(venue_filled <= local_qty);

        let account_id = AccountId::from("SIM-001");
        let voi = VenueOrderId::from("V-001");

        let mut order = build_limit_order(&inst, local_qty, local_px);
        submit_accept(&mut order, account_id, voi);

        let venue_status = if venue_filled == 0 {
            OrderStatus::Accepted
        } else if venue_filled < venue_qty {
            OrderStatus::PartiallyFilled
        } else {
            OrderStatus::Filled
        };
        let mut report = status_report_for(
            order.client_order_id(),
            voi,
            inst.id(),
            Quantity::from(venue_qty),
            Quantity::from(venue_filled),
            venue_status,
        );
        report.order_type = OrderType::Limit;
        report.price = Some(Price::from_decimal_dp(Decimal::new(venue_px as i64, 5), 5).unwrap());
        report.avg_px = Some(dec!(1.00000));

        let pass1 = generate_reconciliation_order_events(
            &order,
            &report,
            Some(&inst),
            UnixNanos::default(),
        );
        let mut after = order.clone();
        for ev in &pass1 {
            after.apply(ev.clone()).expect("event must apply");
        }

        // All confirmed venue states must converge qty/price/filled in one pass.
        // Closed snapshots additionally require the local order to be closed.
        let expected_price =
            Some(Price::from_decimal_dp(Decimal::new(venue_px as i64, 5), 5).unwrap());
        prop_assert_eq!(after.quantity(), Quantity::from(venue_qty));
        prop_assert_eq!(after.filled_qty(), Quantity::from(venue_filled));
        prop_assert_eq!(after.price(), expected_price);
        if matches!(venue_status, OrderStatus::Filled) {
            prop_assert!(after.is_closed());
        } else {
            prop_assert_eq!(after.status(), venue_status);
        }

        let pass2 = generate_reconciliation_order_events(
            &after,
            &report,
            Some(&inst),
            UnixNanos::default(),
        );
        prop_assert!(
            pass2.is_empty(),
            "second pass over an unchanged snapshot must be a no-op, found {:?}",
            pass2,
        );
    }

    #[rstest]
    fn prop_continuous_reconciliation_skips_pending_venue_states(
        local_qty in 1_u64..=2_000_u64,
        venue_qty in 1_u64..=2_000_u64,
        local_px in 1_u64..=100_000_u64,
        venue_px in 1_u64..=100_000_u64,
        pending_kind in 0_u8..2_u8,
    ) {
        let inst = instrument();
        let account_id = AccountId::from("SIM-001");
        let voi = VenueOrderId::from("V-001");

        let mut order = build_limit_order(&inst, local_qty, local_px);
        submit_accept(&mut order, account_id, voi);

        let pending = if pending_kind == 0 {
            OrderStatus::PendingUpdate
        } else {
            OrderStatus::PendingCancel
        };
        let mut report = status_report_for(
            order.client_order_id(),
            voi,
            inst.id(),
            Quantity::from(venue_qty),
            Quantity::from(0),
            pending,
        );
        report.order_type = OrderType::Limit;
        report.price = Some(Price::from_decimal_dp(Decimal::new(venue_px as i64, 5), 5).unwrap());

        let events = generate_reconciliation_order_events(
            &order,
            &report,
            Some(&inst),
            UnixNanos::default(),
        );
        prop_assert!(
            events.is_empty(),
            "pending venue states must not drive local mutations, found {:?}",
            events,
        );
    }

    #[rstest]
    fn prop_inferred_fill_price_and_liquidity_matches_emitted_fill(
        order_qty in 10_u64..=1_000_u64,
        fill_qty in 1_u64..=9_u64,
        avg_px_units in 1_u64..=100_000_u64,
    ) {
        let inst = instrument();
        let account_id = AccountId::from("SIM-001");
        let voi = VenueOrderId::from("V-001");

        let mut order = build_market_order(&inst, order_qty);
        submit_accept(&mut order, account_id, voi);

        let mut report = status_report_for(
            order.client_order_id(),
            voi,
            inst.id(),
            Quantity::from(order_qty),
            Quantity::from(fill_qty),
            OrderStatus::PartiallyFilled,
        );
        report.avg_px = Some(Decimal::from(avg_px_units) / dec!(10000));

        let resolved = inferred_fill_price_and_liquidity(&order, &report, &inst);
        prop_assert!(resolved.is_some());
        let (last_px, liquidity_side) = resolved.unwrap();

        // A market order is always taker liquidity, and the price carries instrument precision
        prop_assert_eq!(liquidity_side, LiquiditySide::Taker);
        prop_assert_eq!(last_px.precision, inst.price_precision());

        let event = create_inferred_fill_for_qty(
            &order,
            &report,
            &account_id,
            &inst,
            Quantity::from(fill_qty),
            UnixNanos::default(),
            None,
        );
        prop_assert!(event.is_some());
        match event.unwrap() {
            OrderEventAny::Filled(filled) => {
                prop_assert_eq!(filled.last_px, last_px);
                prop_assert_eq!(filled.liquidity_side, liquidity_side);
            }
            other => prop_assert!(false, "expected Filled, was {:?}", other),
        }
    }

}

/// Returns the fills as startup replays them: queued per order report, stably sorted by time.
fn startup_replay_snapshots(
    orders: &IndexMap<VenueOrderId, OrderStatusReport>,
    fills: &IndexMap<VenueOrderId, Vec<FillReport>>,
) -> Vec<FillSnapshot> {
    let mut snapshots: Vec<_> = mass_status_replay_fills(orders, fills, None)
        .into_iter()
        .flat_map(|(order, fills)| {
            fills.into_iter().map(move |fill| {
                FillSnapshot::new(
                    fill.venue_order_id,
                    order.order_side.unwrap_or(fill.order_side),
                    fill.last_qty.into(),
                    fill.last_px.into(),
                    fill.ts_event.as_u64(),
                )
            })
        })
        .collect();
    snapshots.sort_by_key(|fill| fill.ts_event);
    snapshots
}

fn replay_restores_report(
    fills: &[FillSnapshot],
    venue: &VenuePositionSnapshot,
    tolerance: Decimal,
) -> bool {
    let (qty, value) = simulate_position(fills, false);
    check_position_match(qty, value, venue, tolerance)
}

proptest! {
    // Contract of the linear synthetic opening, against the window adjustment alone: the opening
    // changes in price only, and only when the adjustment's price misses the report while the new
    // one restores it as startup replays it.
    #[rstest]
    fn prop_linear_synthetic_opening_reprices_only_to_restore_report(
        order_count in 1_usize..=3,
        order_sides in proptest::collection::vec(order_side_strategy(), 3),
        fill_specs in proptest::collection::vec(
            (0_usize..3, 1_i64..=20, 90_000_i64..=110_000, 0_u64..3),
            1..=6,
        ),
        rotation in 0_usize..6,
        opening in (order_side_strategy(), 0_i64..=20, 90_000_i64..=110_000),
    ) {
        let inst = instrument();
        let account_id = AccountId::from("SIM-001");
        let tolerance = dec!(0.0001);

        let mut fills: Vec<FillReport> = fill_specs
            .iter()
            .enumerate()
            .map(|(index, &(order, qty, px_ticks, slot))| {
                let order = order % order_count;
                let mut fill = fill_report_for(
                    inst.id(),
                    VenueOrderId::new(format!("V-{order}")),
                    TradeId::new(format!("T-{index}")),
                    Quantity::from_decimal_dp(Decimal::from(qty), 0).unwrap(),
                    Price::from_decimal_dp(Decimal::new(px_ticks, 5), 5).unwrap(),
                );
                fill.order_side = order_sides[order];
                fill.ts_event = UnixNanos::from(1_000 + slot * 1_000);
                fill
            })
            .collect();
        let rotation = rotation % fills.len();
        fills.rotate_left(rotation);

        let orders: Vec<OrderStatusReport> = (0..order_count)
            .map(|order| {
                let venue_order_id = VenueOrderId::new(format!("V-{order}"));
                let filled = Quantity::from_decimal_dp(
                    fills
                        .iter()
                        .filter(|fill| fill.venue_order_id == venue_order_id)
                        .map(|fill| fill.last_qty.as_decimal())
                        .sum(),
                    0,
                )
                .unwrap();
                let mut report = status_report_for(
                    ClientOrderId::new(format!("C-{order}")),
                    venue_order_id,
                    inst.id(),
                    filled,
                    filled,
                    OrderStatus::Filled,
                );
                report.order_side = Some(order_sides[order]);
                report
            })
            .collect();

        let order_map: IndexMap<_, _> = orders
            .iter()
            .map(|order| (order.venue_order_id, order.clone()))
            .collect();
        let mut fill_map: IndexMap<VenueOrderId, Vec<FillReport>> = IndexMap::new();

        for fill in &fills {
            fill_map.entry(fill.venue_order_id).or_default().push(fill.clone());
        }

        // The venue holds an opening before the window, then the window replayed as startup does
        let (opening_side, opening_qty, opening_px_ticks) = opening;
        let mut venue_fills = Vec::new();

        if opening_qty > 0 {
            venue_fills.push(FillSnapshot::new(
                VenueOrderId::from("OPENING"),
                opening_side,
                Decimal::from(opening_qty),
                Decimal::new(opening_px_ticks, 5),
                1,
            ));
        }
        venue_fills.extend(startup_replay_snapshots(&order_map, &fill_map));
        let (venue_qty, venue_value) = simulate_position(&venue_fills, false);
        prop_assume!(!venue_qty.is_zero());
        let venue_avg_px = (venue_value / venue_qty.abs()).round_dp(5);
        prop_assume!(venue_avg_px > Decimal::ZERO);

        let venue = VenuePositionSnapshot {
            side: if venue_qty > Decimal::ZERO { PositionSide::Long } else { PositionSide::Short },
            qty: venue_qty.abs(),
            avg_px: venue_avg_px,
            avg_px_reconciliation: AvgPxReconciliation::Match,
            avg_px_precision: None,
        };

        let mut mass_status = ExecutionMassStatus::new(
            ClientId::from("SIM"),
            account_id,
            inst.id().venue,
            UnixNanos::default(),
            None,
        );
        mass_status.add_order_reports(orders);
        mass_status.add_fill_reports(fills);
        mass_status.add_position_reports(vec![PositionStatusReport::new(
            account_id,
            inst.id(),
            venue.side,
            Quantity::from_decimal_dp(venue.qty, 0).unwrap(),
            UnixNanos::from(9_000_000),
            UnixNanos::from(9_000_000),
            None,
            None,
            Some(venue_avg_px),
        )]);

        // The window adjustment alone, over the snapshots the processing builds from the reports
        let reported_fills = mass_status.fill_reports();
        let reported_orders = mass_status.order_reports();
        let mut snapshots: Vec<FillSnapshot> = reported_fills
            .iter()
            .flat_map(|(id, fills)| {
                let order_side = reported_orders.get(id).and_then(|order| order.order_side);
                fills.iter().map(move |fill| {
                    FillSnapshot::new(
                        *id,
                        order_side.unwrap_or(fill.order_side),
                        fill.last_qty.into(),
                        fill.last_px.into(),
                        fill.ts_event.as_u64(),
                    )
                })
            })
            .collect();
        snapshots.sort_by_key(|fill| fill.ts_event);
        let adjustment = adjust_fills_for_partial_window(
            &snapshots,
            &venue,
            tolerance,
            false,
            Some(inverse_reconciliation_price_ceiling(&inst)),
        );

        let result = process_mass_status_for_reconciliation_with_venue_order_ids(
            &mass_status,
            &inst,
            None,
            &IndexMap::new(),
        );
        prop_assert!(result.is_ok(), "processing failed: {:?}", result.err());
        let result = result.unwrap();

        // Real fills the processing keeps are never altered
        for (id, fills) in &result.fills {
            if let Some(reported) = reported_fills.get(id) {
                prop_assert_eq!(fills, reported);
            }
        }

        match adjustment {
            FillAdjustmentResult::NoAdjustment => {
                prop_assert_eq!(&result.orders, &reported_orders);
                prop_assert_eq!(&result.fills, &reported_fills);
            }
            FillAdjustmentResult::AddSyntheticOpening { synthetic_fill: window_fill, .. } => {
                // Every real fill and order stays, and exactly one synthetic opening is added
                prop_assert_eq!(&result.fills.len(), &(reported_fills.len() + 1));

                for (id, reported) in &reported_fills {
                    prop_assert_eq!(&result.fills[id], reported);
                    prop_assert_eq!(&result.orders[id], &reported_orders[id]);
                }
                let synthetic: Vec<_> = result
                    .fills
                    .iter()
                    .filter(|(id, _)| !reported_fills.contains_key(*id))
                    .flat_map(|(_, fills)| fills)
                    .collect();
                prop_assert_eq!(synthetic.len(), 1);
                let synthetic = synthetic[0];

                // Only the price may differ from the adjustment's opening
                prop_assert_eq!(synthetic.order_side, window_fill.side);
                prop_assert_eq!(Decimal::from(synthetic.last_qty), window_fill.qty);
                prop_assert_eq!(synthetic.ts_event.as_u64(), window_fill.ts_event);
                let px = synthetic.last_px.as_decimal();
                prop_assert!(px > Decimal::ZERO, "non-positive opening price {px}");

                let window_px = reconciliation_price(
                    cap_price_at_instrument_max(window_fill.px, &inst),
                    &inst,
                )
                .unwrap()
                .as_decimal();
                let window = startup_replay_snapshots(&order_map, &fill_map);
                let restores = |px: Decimal| {
                    let mut opening = window_fill.clone();
                    opening.px = px;
                    let fills: Vec<_> = std::iter::once(opening).chain(window.clone()).collect();
                    replay_restores_report(&fills, &venue, tolerance)
                };

                if restores(window_px) {
                    prop_assert_eq!(px, window_px);
                } else if px != window_px {
                    prop_assert!(restores(px));
                    prop_assert!(replay_restores_report(
                        &startup_replay_snapshots(&result.orders, &result.fills),
                        &venue,
                        tolerance,
                    ));
                }
            }
            _ => {
                // Lifecycle adjustments are untouched: any synthetic opening is priced positively
                for (_, fills) in result
                    .fills
                    .iter()
                    .filter(|(id, _)| !reported_fills.contains_key(*id))
                {
                    for fill in fills {
                        prop_assert!(fill.last_px.as_decimal() > Decimal::ZERO);
                    }
                }
            }
        }
    }
}
