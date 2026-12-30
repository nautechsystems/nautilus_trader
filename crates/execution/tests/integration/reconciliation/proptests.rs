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

use proptest::{prelude::*, test_runner::FileFailurePersistence};

use super::*;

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

fn build_limit_order(instrument: &InstrumentAny, qty: u64, price_units: u64) -> OrderAny {
    OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from(qty))
        .price(Price::from_decimal_dp(Decimal::new(price_units as i64, 5), 5).unwrap())
        .build()
}

proptest! {
    #![proptest_config(ProptestConfig {
        failure_persistence: Some(Box::new(FileFailurePersistence::Direct(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/proptest-regressions/reconciliation/proptests.txt",
        )))),
        ..ProptestConfig::default()
    })]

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
