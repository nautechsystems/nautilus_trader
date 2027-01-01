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

use super::*;

#[rstest]
#[case::outside_tolerance("100", "101", dec!(50499), true, None)]
#[case::within_tolerance("100", "101", dec!(50475), true, Some(Price::from("1000000.0")))]
#[case::within_tolerance_without_exact_price("1000", "1001", dec!(50051), true, Some(Price::from("1000000.0")))]
#[case::without_price_cap("1000000", "1000010", dec!(50001), false, Some(Price::max(1)))]
#[case::unrepresentable_size("1000.4", "1001", dec!(50020), true, None)]
fn test_process_mass_status_checks_capped_inverse_opening_price(
    #[case] window_qty: &str,
    #[case] venue_qty: &str,
    #[case] venue_avg_px: Decimal,
    #[case] has_price_cap: bool,
    #[case] expected_px: Option<Price>,
) {
    let mut instrument = btcusd_bybit();
    instrument.max_price = has_price_cap.then(|| Price::from("1000000.0"));
    let instrument = InstrumentAny::CryptoPerpetual(instrument);
    let instrument_id = instrument.id();
    let venue_order_id = VenueOrderId::from("ORDER1");
    let fill = create_test_fill_report(
        instrument_id,
        venue_order_id,
        TradeId::from("TRADE1"),
        Quantity::from(window_qty),
        Price::from("50000.0"),
    );

    let position = PositionStatusReport::new(
        fill.account_id,
        instrument_id,
        PositionSide::Long,
        Quantity::from(venue_qty),
        UnixNanos::from(2_000_000),
        UnixNanos::from(2_000_000),
        None,
        None,
        Some(venue_avg_px),
    );

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("BYBIT"),
        fill.account_id,
        instrument_id.venue,
        UnixNanos::default(),
        None,
    );

    mass_status.add_fill_reports(vec![fill]);
    mass_status.add_position_reports(vec![position]);

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert_eq!(
        result.fills[&venue_order_id],
        mass_status.fill_reports()[&venue_order_id]
    );
    let synthetic_fills: Vec<_> = result
        .fills
        .iter()
        .filter(|(id, _)| **id != venue_order_id)
        .flat_map(|(_, fills)| fills.iter().map(|fill| (fill.last_qty, fill.last_px)))
        .collect();

    let expected = expected_px.map(|px| {
        let qty = Quantity::from(venue_qty).as_decimal() - Quantity::from(window_qty).as_decimal();

        (
            Quantity::from_decimal_dp(qty, instrument.size_precision()).unwrap(),
            px,
        )
    });

    assert_eq!(result.orders.len(), expected.as_slice().len());
    assert_eq!(synthetic_fills, expected.as_slice());
}

#[rstest]
#[case::accumulating(
    &[
        ("FIRST", OrderSide::Buy, "1000", "50000.0", 1_000_000),
        ("ADD", OrderSide::Buy, "500", "60000.0", 2_000_000),
        ("REDUCE", OrderSide::Sell, "500", "50000.0", 2_000_000),
    ],
    &[0, 2, 1],
    "1001",
    dec!(54540.50),
)]
#[case::reopening(
    &[
        ("FIRST", OrderSide::Buy, "100", "10000.0", 1_000_000),
        ("CLOSE", OrderSide::Sell, "100", "12000.0", 2_000_000),
        ("REOPEN", OrderSide::Buy, "50", "10000.0", 2_000_000),
        ("ADD", OrderSide::Buy, "50", "15000.0", 3_000_000),
    ],
    &[0, 2, 1, 3],
    "100",
    dec!(12000),
)]
fn test_process_mass_status_inverse_fill_ties_follow_order_report_order(
    #[case] fills: &[(&str, OrderSide, &str, &str, u64)],
    #[case] fill_order: &[usize],
    #[case] venue_qty: &str,
    #[case] venue_avg_px: Decimal,
) {
    let instrument = InstrumentAny::CryptoPerpetual(btcusd_bybit());
    let order_order: Vec<_> = (0..fills.len()).collect();
    let mass_status = create_fill_history_mass_status(
        &instrument,
        fills,
        &order_order,
        fill_order,
        PositionSide::Long,
        venue_qty,
        venue_avg_px,
    );

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert_eq!(result.orders, mass_status.order_reports());
    assert_eq!(result.fills, mass_status.fill_reports());
}

#[rstest]
#[case::addition(
    crypto_perpetual_ethusdt(),
    &[
        ("OPEN", OrderSide::Buy, "10", "100.00", 1_000),
        ("FLIP", OrderSide::Sell, "15", "105.00", 2_000),
        ("ADD", OrderSide::Sell, "5", "110.00", 3_000),
    ],
    &[0, 1, 2],
    "10",
    dec!(107.5),
)]
#[case::partial_close(
    crypto_perpetual_ethusdt(),
    &[
        ("OPEN", OrderSide::Buy, "10", "100.00", 1_000),
        ("FLIP", OrderSide::Sell, "15", "105.00", 2_000),
        ("REDUCE", OrderSide::Buy, "2", "110.00", 3_000),
    ],
    &[0, 1, 2],
    "3",
    dec!(105),
)]
#[case::inverse_addition(
    btcusd_bybit(),
    &[
        ("OPEN", OrderSide::Buy, "10", "100.0", 1_000),
        ("FLIP", OrderSide::Sell, "15", "100.0", 2_000),
        ("ADD", OrderSide::Sell, "5", "150.0", 3_000),
    ],
    &[0, 1, 2],
    "10",
    dec!(120),
)]
#[case::tied_fills(
    crypto_perpetual_ethusdt(),
    &[
        ("OPEN", OrderSide::Buy, "10", "3000.00", 1_000),
        ("FLIP", OrderSide::Sell, "15", "3150.00", 2_000),
        ("TIED", OrderSide::Sell, "5", "3300.00", 2_000),
        ("ADD", OrderSide::Sell, "5", "3300.00", 3_000),
    ],
    &[0, 2, 1, 3],
    "15",
    dec!(3250),
)]
#[case::tied_fill_report_order_closes_flat(
    crypto_perpetual_ethusdt(),
    &[
        ("OPEN", OrderSide::Buy, "10", "100.00", 1_000),
        ("REDUCE", OrderSide::Sell, "5", "120.00", 2_000),
        ("FLIP", OrderSide::Sell, "10", "110.00", 2_000),
        ("ADD", OrderSide::Sell, "5", "130.00", 3_000),
    ],
    &[0, 2, 1, 3],
    "10",
    dec!(120),
)]
#[case::tied_order_report_order_closes_flat(
    crypto_perpetual_ethusdt(),
    &[
        ("OPEN", OrderSide::Buy, "10", "100.00", 1_000),
        ("CLOSE", OrderSide::Sell, "10", "110.00", 2_000),
        ("REOPEN", OrderSide::Sell, "5", "120.00", 2_000),
        ("ADD", OrderSide::Sell, "5", "130.00", 3_000),
    ],
    &[0, 2, 1, 3],
    "10",
    dec!(125),
)]
fn test_process_mass_status_preserves_history_that_replays_to_venue_position(
    #[case] instrument: CryptoPerpetual,
    #[case] fills: &[(&str, OrderSide, &str, &str, u64)],
    #[case] fill_order: &[usize],
    #[case] venue_qty: &str,
    #[case] venue_avg_px: Decimal,
) {
    let instrument = InstrumentAny::CryptoPerpetual(instrument);
    let order_order: Vec<_> = (0..fills.len()).collect();
    let mass_status = create_fill_history_mass_status(
        &instrument,
        fills,
        &order_order,
        fill_order,
        PositionSide::Short,
        venue_qty,
        venue_avg_px,
    );

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert_eq!(result.orders, mass_status.order_reports());
    assert_eq!(result.fills, mass_status.fill_reports());
    assert!(result.order_only_ids.is_empty());
    assert!(result.order_only_fill_keys.is_empty());
    assert!(result.lifecycle_replacements.is_empty());
}

#[rstest]
#[case::mismatched_price(
    InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()),
    &[
        ("OPEN", OrderSide::Buy, "10", "100.00", 1_000),
        ("FLIP", OrderSide::Sell, "15", "105.00", 2_000),
        ("ADD", OrderSide::Sell, "5", "110.00", 3_000),
    ],
    &[0, 1, 2],
    PositionSide::Short,
    "10",
    dec!(108),
)]
#[case::tied_flip_replays_to_other_price(
    InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()),
    &[
        ("OPEN", OrderSide::Buy, "10", "3000.00", 1_000),
        ("FLIP", OrderSide::Sell, "15", "3150.00", 2_000),
        ("TIED", OrderSide::Sell, "5", "3300.00", 2_000),
        ("ADD", OrderSide::Sell, "5", "3300.00", 3_000),
    ],
    &[3, 2, 1, 0],
    PositionSide::Short,
    "15",
    dec!(3250),
)]
#[case::tied_reopening_replays_to_other_price(
    InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt()),
    &[
        ("OPEN", OrderSide::Buy, "10", "100.00", 1_000),
        ("CLOSE", OrderSide::Sell, "10", "110.00", 2_000),
        ("REOPEN", OrderSide::Buy, "5", "120.00", 2_000),
        ("ADD", OrderSide::Buy, "5", "130.00", 3_000),
    ],
    &[0, 2, 1, 3],
    PositionSide::Long,
    "10",
    dec!(125),
)]
#[case::negative_price_flip(
    InstrumentAny::FuturesSpread(futures_spread_es()),
    &[
        ("OPEN", OrderSide::Buy, "10", "1.00", 1_000),
        ("FLIP", OrderSide::Sell, "15", "-3.00", 2_000),
        ("ADD", OrderSide::Sell, "5", "1.00", 3_000),
    ],
    &[0, 1, 2],
    PositionSide::Short,
    "10",
    dec!(1),
)]
fn test_process_mass_status_replaces_lifecycle_without_matching_replay(
    #[case] instrument: InstrumentAny,
    #[case] fills: &[(&str, OrderSide, &str, &str, u64)],
    #[case] order_order: &[usize],
    #[case] venue_side: PositionSide,
    #[case] venue_qty: &str,
    #[case] venue_avg_px: Decimal,
) {
    let fill_order: Vec<_> = (0..fills.len()).collect();
    let mass_status = create_fill_history_mass_status(
        &instrument,
        fills,
        order_order,
        &fill_order,
        venue_side,
        venue_qty,
        venue_avg_px,
    );

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    let expected_side = match venue_side {
        PositionSide::Long => OrderSide::Buy,
        PositionSide::Short => OrderSide::Sell,
        PositionSide::Flat => unreachable!("cases report an open position"),
    };

    let synthetic_id = result.lifecycle_replacements[&instrument.id()];
    let synthetic_fills: Vec<_> = result.fills[&synthetic_id]
        .iter()
        .map(|fill| (fill.order_side, fill.last_qty, fill.last_px.as_decimal()))
        .collect();
    assert_eq!(
        synthetic_fills,
        [(expected_side, Quantity::from(venue_qty), venue_avg_px)]
    );
    assert!(
        result
            .order_only_ids
            .iter()
            .eq(mass_status.order_reports().keys())
    );
}

#[rstest]
fn test_process_mass_status_filters_prior_flat_lifecycle_before_flip() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let mass_status = create_fill_history_mass_status(
        &instrument,
        &[
            ("OPEN", OrderSide::Buy, "10", "100.00", 1_000),
            ("CLOSE", OrderSide::Sell, "10", "102.00", 2_000),
            ("REOPEN", OrderSide::Buy, "10", "100.00", 3_000),
            ("FLIP", OrderSide::Sell, "15", "105.00", 4_000),
            ("ADD", OrderSide::Sell, "5", "110.00", 5_000),
        ],
        &[0, 1, 2, 3, 4],
        &[0, 1, 2, 3, 4],
        PositionSide::Short,
        "10",
        dec!(107.5),
    );

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    let expected_ids = ["REOPEN", "FLIP", "ADD"].map(VenueOrderId::from);
    assert_eq!(
        result.orders.keys().copied().collect::<Vec<_>>(),
        expected_ids
    );
    assert_eq!(
        result.fills.keys().copied().collect::<Vec<_>>(),
        expected_ids
    );
    assert!(result.lifecycle_replacements.is_empty());
}

#[rstest]
#[case::fills_only(false)]
#[case::pending_cancel_with_cross_account_fill(true)]
fn test_process_mass_status_without_entry_price_preserves_real_history(
    #[case] pending_cancel: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let original =
        create_two_lifecycle_mass_status(&instrument, vec![], Quantity::from("0.10"), dec!(4050));
    let mut report = original.position_reports()[&instrument.id()][0].clone();
    report.avg_px_open = None;

    let mut mass_status = ExecutionMassStatus::new(
        original.client_id,
        original.account_id,
        original.venue,
        original.ts_init,
        None,
    );

    mass_status.add_fill_reports(original.fill_reports().into_values().flatten().collect());

    if pending_cancel {
        let pending =
            create_limit_order_report(&instrument, "ORDER1", OrderStatus::PendingCancel, "0.00");
        let mut other = original.fill_reports()[&pending.venue_order_id][0].clone();
        other.account_id = AccountId::from("TEST-002");
        mass_status.add_order_reports(vec![pending]);
        mass_status.add_fill_reports(vec![other]);
    }

    mass_status.add_position_reports(vec![report]);
    mass_status.set_report_window(Some(UnixNanos::from(500)), true);

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert_eq!(result.orders, mass_status.order_reports());
    assert_eq!(result.fills, mass_status.fill_reports());
    assert!(result.order_only_ids.is_empty());
}

#[rstest]
fn test_process_mass_status_without_synthetic_reports_preserves_mismatched_lifecycle(
    instrument: InstrumentAny,
) {
    let mass_status = create_two_lifecycle_mass_status(
        &instrument,
        vec![],
        Quantity::from("0.05"),
        dec!(4142.04),
    );
    let raw_fills = mass_status.fill_reports();

    let generated =
        process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();
    let preserved = process_mass_status_for_reconciliation_without_synthetic_reports(
        &mass_status,
        &instrument,
        None,
    )
    .unwrap();

    assert_eq!(generated.orders.len(), 1);
    let synthetic_id = *generated.orders.first().unwrap().0;
    assert!(synthetic_id.as_str().starts_with("S-"));
    assert_eq!(generated.fills.len(), 1);
    assert_eq!(generated.fills[&synthetic_id].len(), 1);
    assert!(
        generated.fills[&synthetic_id][0]
            .trade_id
            .as_str()
            .starts_with("S-")
    );
    assert!(preserved.orders.is_empty());
    assert_eq!(preserved.fills, raw_fills);
}

#[rstest]
#[case::matches(Quantity::from("0.10"), dec!(4050.00), false)]
#[case::mismatches(Quantity::from("0.05"), dec!(4142.04), true)]
fn test_process_mass_status_keeps_working_order_for_either_lifecycle_outcome(
    #[case] venue_qty: Quantity,
    #[case] venue_avg_px: Decimal,
    #[case] synthetic: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let working_venue_order_id = VenueOrderId::from("ORDER9");
    let report = create_limit_order_report(&instrument, "ORDER9", OrderStatus::Accepted, "0.00");
    let mass_status = create_two_lifecycle_mass_status(
        &instrument,
        vec![report.clone()],
        venue_qty,
        venue_avg_px,
    );

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert_eq!(result.orders.get(&working_venue_order_id), Some(&report));

    if synthetic {
        assert_eq!(result.orders.len(), 2);
        assert_eq!(result.fills.len(), 1);
        let (id, fills) = result.fills.first().unwrap();
        assert!(id.as_str().starts_with("S-"));
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].last_qty, venue_qty);
        assert_eq!(fills[0].last_px.as_decimal(), venue_avg_px);
        assert_eq!(result.orders[id].order_status, OrderStatus::Filled);
    } else {
        assert_eq!(result.orders.len(), 1);
        assert_eq!(
            result.fills.keys().copied().collect::<Vec<_>>(),
            vec![VenueOrderId::from("ORDER4"), VenueOrderId::from("ORDER5")]
        );
    }
}

#[rstest]
#[case::with_synthetic_reports(true)]
#[case::without_synthetic_reports(false)]
fn test_process_mass_status_filters_terminal_orders_by_current_fills(
    instrument: InstrumentAny,
    #[case] generate_synthetic_reports: bool,
) {
    let retained = create_limit_order_report(&instrument, "ORDER4", OrderStatus::Filled, "0.05");
    let previous = create_limit_order_report(&instrument, "ORDER1", OrderStatus::Filled, "0.05");
    let unfilled = create_limit_order_report(&instrument, "ORDER9", OrderStatus::Canceled, "0.00");
    let mass_status = create_two_lifecycle_mass_status(
        &instrument,
        vec![previous, retained.clone(), unfilled],
        Quantity::from("0.10"),
        dec!(4050.00),
    );

    let result = if generate_synthetic_reports {
        process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap()
    } else {
        process_mass_status_for_reconciliation_without_synthetic_reports(
            &mass_status,
            &instrument,
            None,
        )
        .unwrap()
    };

    let without_synthetic = process_mass_status_for_reconciliation_without_synthetic_reports(
        &mass_status,
        &instrument,
        None,
    )
    .unwrap();
    let mut expected_fills = mass_status.fill_reports();
    expected_fills
        .retain(|id, _| *id == VenueOrderId::from("ORDER4") || *id == VenueOrderId::from("ORDER5"));

    assert_eq!(result.orders, without_synthetic.orders);
    assert_eq!(result.fills, without_synthetic.fills);
    assert_eq!(result.order_only_ids, without_synthetic.order_only_ids);
    assert_eq!(
        result.order_only_fill_keys,
        without_synthetic.order_only_fill_keys
    );
    assert_eq!(
        result.orders.into_values().collect::<Vec<_>>(),
        vec![retained]
    );
    assert_eq!(result.fills, expected_fills);
    assert!(result.order_only_ids.is_empty());
    assert!(result.order_only_fill_keys.is_empty());
}

#[rstest]
#[case::working_order_in_snapshot_account("TEST-001")]
#[case::working_order_in_other_account("TEST-002")]
fn test_process_mass_status_defers_prior_lifecycle_fills_for_pending_cancel(
    instrument: InstrumentAny,
    #[case] order_account: &str,
) {
    let mut order =
        create_limit_order_report(&instrument, "ORDER1", OrderStatus::PendingCancel, "0.00");
    order.account_id = AccountId::from(order_account);
    let venue_order_id = order.venue_order_id;
    let mut mass_status = create_two_lifecycle_mass_status(
        &instrument,
        vec![order.clone()],
        Quantity::from("0.10"),
        dec!(4050.00),
    );
    let original = mass_status.fill_reports();
    let mut other_fills = vec![
        original[&venue_order_id][0].clone(),
        original[&VenueOrderId::from("ORDER2")][0].clone(),
    ];

    // Both accounts have a completed lifecycle with the same venue order and trade IDs
    for fill in &mut other_fills {
        fill.account_id = AccountId::from("TEST-002");
    }

    mass_status.add_fill_reports(other_fills);

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert_eq!(result.orders.get(&venue_order_id), Some(&order));
    assert!(!result.fills.contains_key(&venue_order_id));
    assert!(result.order_only_fill_keys.is_empty());
}

#[rstest]
#[case::filled(OrderStatus::Filled, false)]
#[case::pending_cancel_shared_id(OrderStatus::PendingCancel, true)]
fn test_process_mass_status_retains_order_spanning_position_lifecycles(
    #[case] status: OrderStatus,
    #[case] shared_venue_order_id: bool,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let spanning_id = VenueOrderId::from("ORDER4");
    let mut spanning_order = create_limit_order_report(&instrument, "ORDER4", status, "0.05");
    // An absent order side preserves each fill's side for zero-crossing detection
    spanning_order.order_side = None;
    let original = create_two_lifecycle_mass_status(
        &instrument,
        vec![spanning_order.clone()],
        Quantity::from("0.10"),
        dec!(4050.00),
    );

    let fills = original
        .fill_reports()
        .into_values()
        .flatten()
        .map(|mut fill| {
            if fill.ts_event <= UnixNanos::from(3_000) {
                fill.venue_order_id = spanning_id;
            }

            fill
        })
        .collect();

    let mut mass_status = ExecutionMassStatus::new(
        original.client_id,
        original.account_id,
        original.venue,
        original.ts_init,
        None,
    );

    mass_status.add_order_reports(vec![spanning_order.clone()]);
    mass_status.add_fill_reports(fills);
    let expected_fills = mass_status.fill_reports();
    if shared_venue_order_id {
        let mut foreign_fill = expected_fills[&spanning_id][0].clone();
        foreign_fill.account_id = AccountId::from("TEST-002");
        mass_status.add_fill_reports(vec![foreign_fill]);
    }

    mass_status.add_position_reports(
        original
            .position_reports()
            .into_values()
            .flatten()
            .collect(),
    );

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert_eq!(
        result.orders.into_values().collect::<Vec<_>>(),
        vec![spanning_order]
    );
    assert_eq!(result.fills, expected_fills);
    assert_eq!(
        result.fills[&spanning_id]
            .iter()
            .map(|fill| fill.trade_id)
            .collect::<Vec<_>>(),
        vec![
            TradeId::from("TRADE1"),
            TradeId::from("TRADE2"),
            TradeId::from("TRADE4"),
        ]
    );
    assert_eq!(
        result
            .order_only_fill_keys
            .iter()
            .copied()
            .collect::<Vec<_>>(),
        vec![
            (
                original.account_id,
                instrument.id(),
                TradeId::from("TRADE1")
            ),
            (
                original.account_id,
                instrument.id(),
                TradeId::from("TRADE2")
            ),
        ]
    );
    assert!(result.order_only_ids.is_empty());
}

#[rstest]
#[case::accepted(OrderStatus::Accepted, "0.00")]
#[case::submitted(OrderStatus::Submitted, "0.00")]
#[case::triggered(OrderStatus::Triggered, "0.00")]
#[case::pending_update(OrderStatus::PendingUpdate, "0.00")]
#[case::pending_cancel(OrderStatus::PendingCancel, "0.00")]
#[case::partially_filled(OrderStatus::PartiallyFilled, "0.05")]
#[case::accepted_with_filled_qty(OrderStatus::Accepted, "0.05")]
#[case::canceled(OrderStatus::Canceled, "0.00")]
#[case::expired(OrderStatus::Expired, "0.00")]
#[case::rejected(OrderStatus::Rejected, "0.00")]
#[case::filled(OrderStatus::Filled, "0.05")]
#[case::voided(OrderStatus::Voided, "0.00")]
fn test_replace_current_lifecycle_preserves_reported_orders(
    instrument: InstrumentAny,
    #[case] status: OrderStatus,
    #[case] filled_qty: &str,
) {
    let venue_order_id = VenueOrderId::from("ORDER9");
    let report = create_limit_order_report(&instrument, "ORDER9", status, filled_qty);
    let mass_status = create_two_lifecycle_mass_status(
        &instrument,
        vec![report.clone()],
        Quantity::from("0.05"),
        dec!(4142.04),
    );

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert_eq!(result.fills.len(), 1);
    assert!(
        result.fills.first().unwrap().1[0]
            .trade_id
            .as_str()
            .starts_with("S-")
    );
    assert_eq!(
        result.orders.get(&venue_order_id),
        Some(&report),
        "orders: {:?}",
        result.orders.keys().collect::<Vec<_>>()
    );
    assert_eq!(result.orders.len(), 2);
}

#[rstest]
#[case::representable("1", dec!(4050), true)]
#[case::unrepresentable_size("0.10", dec!(4050), false)]
#[case::unreachable_price("1", dec!(5050), false)]
fn test_inverse_lifecycle_replacement_validates_synthetic_opening(
    #[case] qty: &str,
    #[case] avg_px: Decimal,
    #[case] expect_replacement: bool,
) {
    let mut instrument = btcusd_bybit();
    instrument.max_price = Some(Price::from("5000.0"));
    let instrument = InstrumentAny::CryptoPerpetual(instrument);
    let quantity = Quantity::from(qty);
    let mass_status = create_two_lifecycle_mass_status(&instrument, vec![], quantity, avg_px);

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    if expect_replacement {
        assert_eq!(result.orders.len(), 1);
        assert_eq!(result.fills.len(), 1);
        let fills = result.fills.first().unwrap().1;
        assert_eq!(fills.len(), 1);
        assert_eq!(fills[0].last_qty, quantity);
        assert_eq!(fills[0].last_px.as_decimal(), avg_px);
    } else {
        assert_eq!(result.orders, mass_status.order_reports());
        assert_eq!(result.fills, mass_status.fill_reports());
    }
}

#[rstest]
#[case::unfilled(OrderStatus::Accepted, "0.00")]
#[case::partially_filled(OrderStatus::PartiallyFilled, "0.05")]
fn test_replace_current_lifecycle_synthetic_report_preserves_first_fill_order(
    instrument: InstrumentAny,
    #[case] status: OrderStatus,
    #[case] filled_qty: &str,
) {
    let venue_order_id = VenueOrderId::from("ORDER4");
    let mass_status = create_two_lifecycle_mass_status(
        &instrument,
        vec![create_limit_order_report(
            &instrument,
            "ORDER4",
            status,
            filled_qty,
        )],
        Quantity::from("0.05"),
        dec!(4142.04),
    );

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert_eq!(result.orders.len(), 2);
    assert_eq!(
        result.orders[&venue_order_id],
        mass_status.order_reports()[&venue_order_id]
    );
    assert_eq!(
        result.fills[&venue_order_id],
        mass_status.fill_reports()[&venue_order_id]
    );
    assert_eq!(
        result.order_only_ids.iter().copied().collect::<Vec<_>>(),
        vec![venue_order_id]
    );
    let synthetic = result
        .orders
        .values()
        .find(|order| order.venue_order_id != venue_order_id)
        .unwrap();
    assert!(synthetic.venue_order_id.as_str().starts_with("S-"));
    assert_eq!(synthetic.order_type, OrderType::Market);
    assert_eq!(synthetic.order_status, OrderStatus::Filled);
    assert_eq!(synthetic.filled_qty, synthetic.quantity);
    assert_eq!(synthetic.client_order_id, None);
}

#[rstest]
#[case::without_position(false)]
#[case::with_position(true)]
fn test_process_mass_status_rejects_zero_quantity(
    instrument: InstrumentAny,
    #[case] with_position: bool,
) {
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-ZERO");
    let mut valid = create_test_fill_report(
        instrument.id(),
        venue_order_id,
        TradeId::from("T-ZERO"),
        Quantity::from("50"),
        Price::from("1.00000"),
    );
    valid.account_id = account_id;
    let mut zero = valid.clone();
    zero.last_qty = Quantity::zero(0);
    zero.commission = Money::from("123.45 USD");

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("TEST"),
        account_id,
        instrument.id().venue,
        UnixNanos::default(),
        None,
    );

    mass_status.add_fill_reports(vec![zero, valid.clone()]);

    if with_position {
        mass_status.add_position_reports(vec![PositionStatusReport::new(
            account_id,
            instrument.id(),
            PositionSide::Long,
            Quantity::from("50"),
            UnixNanos::from(2_000_000),
            UnixNanos::from(2_000_000),
            None,
            None,
            Some(dec!(1)),
        )]);
    }

    let result = process_mass_status_for_reconciliation(&mass_status, &instrument, None).unwrap();

    assert!(result.orders.is_empty());
    assert_eq!(result.fills.len(), 1);
    assert_eq!(result.fills[&venue_order_id], vec![valid]);
}

fn create_two_lifecycle_mass_status(
    instrument: &InstrumentAny,
    order_reports: Vec<OrderStatusReport>,
    venue_qty: Quantity,
    venue_avg_px: Decimal,
) -> ExecutionMassStatus {
    let account_id = AccountId::from("TEST-001");
    let instrument_id = instrument.id();

    let make_fill =
        |venue_order_id: &str, trade_id: &str, side: OrderSide, px: &str, ts_event: u64| {
            FillReport::new(
                account_id,
                instrument_id,
                VenueOrderId::from(venue_order_id),
                TradeId::from(trade_id),
                side,
                Quantity::from("0.05"),
                Price::from(px),
                Money::from("0.00 USD"),
                LiquiditySide::Taker,
                None,
                None,
                UnixNanos::from(ts_event),
                UnixNanos::from(ts_event),
                None,
            )
        };

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("TEST"),
        account_id,
        Venue::from("SIM"),
        UnixNanos::default(),
        Some(UUID4::new()),
    );

    mass_status.add_fill_reports(vec![
        make_fill("ORDER1", "TRADE1", OrderSide::Buy, "4000.00", 1_000),
        make_fill("ORDER2", "TRADE2", OrderSide::Sell, "4050.00", 2_000),
        make_fill("ORDER4", "TRADE4", OrderSide::Buy, "4000.00", 3_000),
        make_fill("ORDER5", "TRADE5", OrderSide::Buy, "4100.00", 4_000),
    ]);
    mass_status.add_order_reports(order_reports);
    mass_status.add_position_reports(vec![PositionStatusReport::new(
        account_id,
        instrument_id,
        PositionSide::Long,
        venue_qty,
        UnixNanos::from(5_000),
        UnixNanos::from(5_000),
        None,
        None,
        Some(venue_avg_px),
    )]);
    mass_status
}

fn create_limit_order_report(
    instrument: &InstrumentAny,
    venue_order_id: &str,
    status: OrderStatus,
    filled_qty: &str,
) -> OrderStatusReport {
    OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(ClientOrderId::from(format!("O-{venue_order_id}").as_str())),
        VenueOrderId::from(venue_order_id),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        status,
        Quantity::from("0.05"),
        Quantity::from(filled_qty),
        UnixNanos::from(4_500),
        UnixNanos::from(4_500),
        UnixNanos::from(4_500),
        None,
    )
}

fn create_fill_history_mass_status(
    instrument: &InstrumentAny,
    fills: &[(&str, OrderSide, &str, &str, u64)],
    order_order: &[usize],
    fill_order: &[usize],
    venue_side: PositionSide,
    venue_qty: &str,
    venue_avg_px: Decimal,
) -> ExecutionMassStatus {
    let instrument_id = instrument.id();
    let account_id = AccountId::from("TEST-001");

    let reports: Vec<_> = fills
        .iter()
        .copied()
        .map(|(id, side, qty, px, ts)| {
            let mut fill = create_test_fill_report(
                instrument_id,
                VenueOrderId::from(id),
                TradeId::from(id),
                Quantity::from(qty),
                Price::from(px),
            );
            fill.order_side = side;
            fill.ts_event = UnixNanos::from(ts);
            let mut order = create_limit_order_report(instrument, id, OrderStatus::Filled, qty);
            order.order_side = Some(side);
            order.quantity = fill.last_qty;
            (order, fill)
        })
        .collect();

    let mut mass_status = ExecutionMassStatus::new(
        ClientId::from("TEST"),
        account_id,
        instrument_id.venue,
        UnixNanos::default(),
        None,
    );

    mass_status.add_order_reports(
        order_order
            .iter()
            .map(|&index| reports[index].0.clone())
            .collect(),
    );
    mass_status.add_fill_reports(
        fill_order
            .iter()
            .map(|&index| reports[index].1.clone())
            .collect(),
    );
    mass_status.add_position_reports(vec![PositionStatusReport::new(
        account_id,
        instrument_id,
        venue_side,
        Quantity::from(venue_qty),
        UnixNanos::from(5_000_000),
        UnixNanos::from(5_000_000),
        None,
        None,
        Some(venue_avg_px),
    )]);
    mass_status
}
