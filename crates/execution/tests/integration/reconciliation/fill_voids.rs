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
#[case::one_unit("0.99", None)]
#[case::two_units("0.98", Some(Quantity::from("0.02")))]
fn test_snapshot_fill_decrease_uses_finer_precision(
    instrument: InstrumentAny,
    #[case] reported: &str,
    #[case] expected_void: Option<Quantity>,
) {
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("2.0"))
        .build();
    let venue_order_id = VenueOrderId::from("V-001");
    submit_accept(&mut order, AccountId::from("SIM-001"), venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-001"),
        Quantity::from("1.0"),
        Price::from("1.00000"),
    );
    let report = create_test_order_report(
        order.client_order_id(),
        venue_order_id,
        instrument.id(),
        OrderType::Market,
        OrderStatus::PartiallyFilled,
        order.quantity(),
        Quantity::from(reported),
    );

    let events = generate_reconciliation_order_snapshot_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(2_000_000),
    );

    let voided = match events.as_slice() {
        [] => None,
        [OrderEventAny::FillVoided(event)] => Some(event.voided_qty),
        _ => panic!("Unexpected reconciliation events: {events:?}"),
    };

    assert_eq!(voided, expected_void);
}

#[rstest]
fn test_reconciliation_fill_decrease_voids_restatement_at_original_price(
    instrument: InstrumentAny,
) {
    let client_order_id = ClientOrderId::from("O-RESTATE-VOID");
    let venue_order_id = VenueOrderId::from("V-RESTATE-VOID");
    let account_id = AccountId::from("SIM-001");
    let trade_id = TradeId::from("T-RESTATED");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(2))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    for last_px in [Price::from("1.00000"), Price::from("0.90000")] {
        order
            .apply(OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .trade_id(trade_id)
                    .order_side(OrderSide::Buy)
                    .order_type(OrderType::Limit)
                    .last_qty(Quantity::from(2))
                    .last_px(last_px)
                    .currency(instrument.quote_currency())
                    .event_id(UUID4::new())
                    .build(),
            ))
            .unwrap();
    }

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Voided,
        Quantity::from(2),
        Quantity::from(1),
    );
    report.avg_px = Some(dec!(0.9));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(10),
    );

    let corrected = match &events[0] {
        OrderEventAny::FillVoided(event) => event,
        other => panic!("expected fill correction, was {other:?}"),
    };

    let after = apply_events(&order, &events);

    assert_eq!(events.len(), 1);
    assert_eq!(corrected.trade_id, trade_id);
    assert_eq!(corrected.voided_qty, Quantity::from(1));
    assert_eq!(corrected.last_px, Price::from("1.00000"));
    assert_eq!(after.filled_qty(), Quantity::from(1));
    assert_eq!(after.status(), OrderStatus::Voided);
}

#[rstest]
#[case(OrderStatus::Voided, false)]
#[case(OrderStatus::PartiallyFilled, true)]
fn test_reconciliation_fill_decrease_carries_terminal_disposition(
    instrument: InstrumentAny,
    #[case] report_status: OrderStatus,
    #[case] expects_reopen: bool,
) {
    let client_order_id = ClientOrderId::from("O-FILL-VOID");
    let venue_order_id = VenueOrderId::from("V-FILL-VOID");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    for (trade_id, quantity) in [("T-FIRST", 40), ("T-LAST", 60)] {
        order
            .apply(OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .trade_id(TradeId::from(trade_id))
                    .order_side(OrderSide::Buy)
                    .order_type(OrderType::Limit)
                    .last_qty(Quantity::from(quantity))
                    .last_px(Price::from("1.00000"))
                    .currency(instrument.quote_currency())
                    .build(),
            ))
            .unwrap();
    }

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        report_status,
        Quantity::from(100),
        Quantity::from(50),
    );
    report.avg_px = Some(dec!(1.0));

    let generate = if report_status == OrderStatus::Voided {
        generate_reconciliation_order_events
    } else {
        generate_reconciliation_order_snapshot_events
    };

    let events = generate(&order, &report, Some(&instrument), UnixNanos::from(10));
    let corrected = match &events[0] {
        OrderEventAny::FillVoided(event) => event,
        other => panic!("expected fill correction, was {other:?}"),
    };

    let after = apply_events(&order, &events);
    let second_pass = generate(&after, &report, Some(&instrument), UnixNanos::from(11));

    assert_eq!(corrected.trade_id, TradeId::from("T-LAST"));
    assert_eq!(corrected.voided_qty, Quantity::from(50));
    assert_eq!(events.len(), 1);
    assert_eq!(corrected.is_reopened, expects_reopen);
    assert_eq!(after.filled_qty(), Quantity::from(50));
    assert_eq!(after.voided_qty(), Quantity::from(50));
    assert_eq!(after.status(), report_status);
    assert!(second_pass.is_empty());
}

#[rstest]
fn test_reconciliation_fill_decrease_voids_multiple_fills_in_reverse_order(
    instrument: InstrumentAny,
) {
    let client_order_id = ClientOrderId::from("O-MULTI-FILL-VOID");
    let venue_order_id = VenueOrderId::from("V-MULTI-FILL-VOID");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    for (trade_id, last_qty) in [("T-FIRST", 40), ("T-LAST", 60)] {
        order
            .apply(OrderEventAny::Filled(
                OrderFilledSpec::builder()
                    .trader_id(order.trader_id())
                    .strategy_id(order.strategy_id())
                    .instrument_id(order.instrument_id())
                    .client_order_id(order.client_order_id())
                    .venue_order_id(venue_order_id)
                    .account_id(account_id)
                    .trade_id(TradeId::from(trade_id))
                    .order_side(OrderSide::Buy)
                    .order_type(OrderType::Limit)
                    .last_qty(Quantity::from(last_qty))
                    .last_px(Price::from("1.00000"))
                    .currency(instrument.quote_currency())
                    .build(),
            ))
            .unwrap();
    }

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PartiallyFilled,
        Quantity::from(100),
        Quantity::from(10),
    );
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_snapshot_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(10),
    );
    let after = apply_events(&order, &events);
    let second_pass = generate_reconciliation_order_snapshot_events(
        &after,
        &report,
        Some(&instrument),
        UnixNanos::from(11),
    );

    let voids = events
        .iter()
        .map(|event| match event {
            OrderEventAny::FillVoided(event) => (event.trade_id, event.voided_qty),
            other => panic!("expected fill correction, was {other:?}"),
        })
        .collect::<Vec<_>>();

    assert_eq!(
        voids,
        vec![
            (TradeId::from("T-LAST"), Quantity::from(60)),
            (TradeId::from("T-FIRST"), Quantity::from(30)),
        ]
    );
    assert_eq!(after.filled_qty(), Quantity::from(10));
    assert_eq!(after.voided_qty(), Quantity::from(90));
    assert!(second_pass.is_empty());
}

#[rstest]
fn test_reconciliation_fill_void_carries_proportional_commission(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-FILL-VOID-COMMISSION");
    let venue_order_id = VenueOrderId::from("V-FILL-VOID-COMMISSION");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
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
                .trade_id(TradeId::from("T-COMMISSION"))
                .order_side(OrderSide::Buy)
                .order_type(OrderType::Limit)
                .last_qty(Quantity::from(100))
                .last_px(Price::from("1.00000"))
                .currency(instrument.quote_currency())
                .maybe_commission(Some(Money::new(2.0, instrument.quote_currency())))
                .build(),
        ))
        .unwrap();
    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PartiallyFilled,
        Quantity::from(100),
        Quantity::from(40),
    );
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_snapshot_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(10),
    );

    let voided = match &events[0] {
        OrderEventAny::FillVoided(event) => event,
        other => panic!("expected fill correction, was {other:?}"),
    };

    assert_eq!(voided.voided_qty, Quantity::from(60));
    assert_eq!(
        voided.commission_voided,
        Some(Money::new(1.20, instrument.quote_currency())),
        "voided commission must be proportional to the voided quantity",
    );
}

#[rstest]
fn test_terminal_fill_void_uses_remaining_leaves_after_fill_correction(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-FILL-VOID-TERMINAL");
    let venue_order_id = VenueOrderId::from("V-FILL-VOID-TERMINAL");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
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
                .trade_id(TradeId::from("T-FILL-VOID-TERMINAL"))
                .order_side(OrderSide::Buy)
                .order_type(OrderType::Limit)
                .last_qty(Quantity::from(60))
                .last_px(Price::from("1.00000"))
                .currency(instrument.quote_currency())
                .build(),
        ))
        .unwrap();
    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Voided,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_snapshot_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(10),
    );
    let after = apply_events(&order, &events);

    assert_eq!(events.len(), 2);
    assert_eq!(
        events
            .iter()
            .map(|event| match event {
                OrderEventAny::FillVoided(event) => event.voided_qty,
                other => panic!("expected fill correction, was {other:?}"),
            })
            .collect::<Vec<_>>(),
        vec![Quantity::from(60), Quantity::from(40)],
    );
    assert_eq!(after.status(), OrderStatus::Voided);
    assert_eq!(after.filled_qty(), Quantity::from(0));
    assert_eq!(after.voided_qty(), Quantity::from(100));
}

#[rstest]
fn test_terminal_fill_void_survives_unusable_venue_average(instrument: InstrumentAny) {
    // Same trace as the terminal-void test above, but with an unusable venue average. A void
    // reverses quantity, so it must not be suppressed by a price it does not depend on
    let client_order_id = ClientOrderId::from("O-FILL-VOID-UNUSABLE-PX");
    let venue_order_id = VenueOrderId::from("V-FILL-VOID-UNUSABLE-PX");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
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
                .trade_id(TradeId::from("T-FILL-VOID-UNUSABLE-PX"))
                .order_side(OrderSide::Buy)
                .order_type(OrderType::Limit)
                .last_qty(Quantity::from(60))
                .last_px(Price::from("1.00000"))
                .currency(instrument.quote_currency())
                .build(),
        ))
        .unwrap();
    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Voided,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.avg_px = Some(dec!(99999999999999999999));

    let events = generate_reconciliation_order_snapshot_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(10),
    );
    let after = apply_events(&order, &events);

    assert_eq!(
        events
            .iter()
            .map(|event| match event {
                OrderEventAny::FillVoided(event) => event.voided_qty,
                other => panic!("expected fill correction, was {other:?}"),
            })
            .collect::<Vec<_>>(),
        vec![Quantity::from(60), Quantity::from(40)],
    );
    assert_eq!(after.status(), OrderStatus::Voided);
    assert_eq!(after.voided_qty(), Quantity::from(100));
}

#[rstest]
fn test_standalone_working_report_does_not_void_fill_without_explicit_evidence(
    instrument: InstrumentAny,
) {
    let client_order_id = ClientOrderId::from("O-STALE-FILL-QTY");
    let venue_order_id = VenueOrderId::from("V-STALE-FILL-QTY");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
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
                .trade_id(TradeId::from("T-STALE-FILL-QTY"))
                .order_side(OrderSide::Buy)
                .order_type(OrderType::Limit)
                .last_qty(Quantity::from(60))
                .last_px(Price::from("1.00000"))
                .currency(instrument.quote_currency())
                .build(),
        ))
        .unwrap();
    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PartiallyFilled,
        Quantity::from(100),
        Quantity::from(50),
    );
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(10),
    );

    assert!(events.is_empty());
    assert_eq!(order.filled_qty(), Quantity::from(60));
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);
}
