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
fn test_continuous_reconciliation_converges_quantity_with_partial_fill(instrument: InstrumentAny) {
    // The venue reports both a new partial fill AND an increased total quantity
    // for the same order. A single reconciliation pass must converge the local
    // projection so quantity matches the venue. Emitting only the inferred fill
    // leaves quantity stale and forces the next cycle to repair it (the
    // `reconcile_left_drift` + `reconcile_not_idempotent` failure observed
    // under DST soak).
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(131))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PartiallyFilled,
        Quantity::from(1021),
        Quantity::from(50),
    );
    report.price = Some(Price::from("1.00000"));
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    let after = apply_events(&order, &events);
    assert_eq!(
        after.quantity(),
        Quantity::from(1021),
        "single reconciliation pass must converge local quantity to venue projection",
    );
    assert_eq!(after.filled_qty(), Quantity::from(50));
    assert_eq!(after.status(), OrderStatus::PartiallyFilled);
}

#[rstest]
fn test_continuous_reconciliation_converges_price_with_partial_fill(instrument: InstrumentAny) {
    // Same convergence requirement as quantity, but for the limit price. Venue
    // amended the price and produced a fill in the same window; one pass must
    // bring the local price into sync.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(684))
        .price(Price::from("0.31970"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PartiallyFilled,
        Quantity::from(684),
        Quantity::from(50),
    );
    report.price = Some(Price::from("2.48460"));
    report.avg_px = Some(dec!(0.31970));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    let after = apply_events(&order, &events);
    assert_eq!(
        after.price(),
        Some(Price::from("2.48460")),
        "single reconciliation pass must converge local price to venue projection",
    );
    assert_eq!(after.filled_qty(), Quantity::from(50));
}

#[rstest]
fn test_continuous_reconciliation_idempotent_after_drift_recovery(instrument: InstrumentAny) {
    // After the first pass converges the local projection a second pass over
    // the same venue snapshot must be a no-op. A trailing OrderUpdated/Filled
    // event here is the `reconcile_not_idempotent` companion symptom.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(131))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PartiallyFilled,
        Quantity::from(1021),
        Quantity::from(50),
    );
    report.price = Some(Price::from("1.00000"));
    report.avg_px = Some(dec!(1.0));

    let pass1 = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    let after = apply_events(&order, &pass1);

    let pass2 = generate_reconciliation_order_events(
        &after,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    assert!(
        pass2.is_empty(),
        "second pass over an unchanged venue snapshot must emit no events, found {pass2:?}",
    );
}

#[rstest]
fn test_continuous_reconciliation_amend_before_closing_fill(instrument: InstrumentAny) {
    // Venue increased total quantity from 100 to 150 and reported a fill of
    // 100 in the same window. Applying the inferred fill against the stale
    // local quantity would close the order at qty=100/Filled and drop the
    // remaining 50 leaves; the amendment must apply first so the fill lands
    // against qty=150 and the order ends PartiallyFilled with 50 leaves.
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
        OrderStatus::PartiallyFilled,
        Quantity::from(150),
        Quantity::from(100),
    );
    report.price = Some(Price::from("1.00000"));
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    let after = apply_events(&order, &events);
    assert_eq!(after.quantity(), Quantity::from(150));
    assert_eq!(after.filled_qty(), Quantity::from(100));
    assert_eq!(after.leaves_qty(), Quantity::from(50));
    assert_eq!(after.status(), OrderStatus::PartiallyFilled);
}

#[rstest]
fn test_continuous_reconciliation_skips_pre_emit_when_local_pending_cancel(
    instrument: InstrumentAny,
) {
    // A pending cancel skips a quantity increase that the filled quantity does not
    // require. OrderUpdated is a valid PendingCancel transition, but it is pre-applied
    // only for a confirmed terminal report that needs it before the fill.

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

    let pending_cancel = build_order_pending_cancel(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(venue_order_id),
    );
    order
        .apply(OrderEventAny::PendingCancel(pending_cancel))
        .unwrap();
    assert_eq!(order.status(), OrderStatus::PendingCancel);

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PartiallyFilled,
        Quantity::from(150),
        Quantity::from(50),
    );
    report.price = Some(Price::from("1.00000"));
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    assert!(
        !events
            .iter()
            .any(|e| matches!(e, OrderEventAny::Updated(_))),
        "pending-cancel local must not receive a pre-emit OrderUpdated, found {events:?}",
    );
}

#[rstest]
fn test_continuous_reconciliation_skips_update_when_local_pending_update(
    instrument: InstrumentAny,
) {
    // Local order is PendingUpdate (cache reflects an outbound amend) and the
    // venue echoes PendingUpdate with the requested values. Until the venue
    // surfaces a confirmed status, reconciliation must not synthesize an
    // OrderUpdated; doing so resolves the local PendingUpdate back to the
    // previous status and mutates qty/price ahead of venue confirmation.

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

    let pending_update = build_order_pending_update(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(venue_order_id),
    );
    order
        .apply(OrderEventAny::PendingUpdate(pending_update))
        .unwrap();
    assert_eq!(order.status(), OrderStatus::PendingUpdate);

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PendingUpdate,
        Quantity::from(150),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.00100"));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    assert!(
        events.is_empty(),
        "matching pending statuses must not drive local mutations, found {events:?}",
    );
}

#[rstest]
#[case(OrderStatus::PendingUpdate)]
#[case(OrderStatus::PendingCancel)]
fn test_continuous_reconciliation_keeps_pending_command_on_stale_accepted_snapshot(
    #[case] pending_status: OrderStatus,
    instrument: InstrumentAny,
) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");
    let order = build_order_with_pending_command(
        &instrument,
        client_order_id,
        venue_order_id,
        account_id,
        pending_status,
    );

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.00000"));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    assert!(
        events.is_empty(),
        "stale accepted snapshot must not resolve {pending_status}, found {events:?}",
    );
    assert_eq!(order.status(), pending_status);
}

#[rstest]
#[case::unknown_trigger(false, Quantity::from(0))]
#[case::known_trigger(true, Quantity::from(0))]
#[case::known_trigger_with_fills(true, Quantity::from(40))]
fn test_continuous_reconciliation_triggered_snapshot_during_pending_cancel(
    #[case] triggered: bool,
    #[case] filled_qty: Quantity,
    instrument: InstrumentAny,
) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .trigger_price(Price::from("1.00100"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    let pending = build_order_pending_cancel(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        client_order_id,
        account_id,
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
        Some(venue_order_id),
    );
    order.apply(OrderEventAny::PendingCancel(pending)).unwrap();

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::StopLimit,
        OrderStatus::Triggered,
        Quantity::from(100),
        filled_qty,
    );
    report.price = order.price();
    report.trigger_price = order.trigger_price();

    if triggered {
        let event = create_reconciliation_triggered(&order, &report, UnixNanos::from(1));
        order.apply(event).unwrap();
    }

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(2),
    );

    if triggered {
        assert!(events.is_empty(), "found {events:?}");
    } else {
        assert!(matches!(
            events.as_slice(),
            [OrderEventAny::Triggered(event)]
                if event.client_order_id == client_order_id
                    && event.venue_order_id == Some(venue_order_id)
                    && event.reconciliation
        ));
    }
}

#[rstest]
#[case::replacement_id(VenueOrderId::from("V-002"), Quantity::from(0), Price::from("1.00000"))]
#[case::fill_progress(
    VenueOrderId::from("V-001"),
    Quantity::from(10),
    Price::from("1.00000")
)]
fn test_continuous_reconciliation_does_not_suppress_changed_accepted_snapshot(
    #[case] report_venue_order_id: VenueOrderId,
    #[case] filled_qty: Quantity,
    #[case] price: Price,
    instrument: InstrumentAny,
) {
    let client_order_id = ClientOrderId::from("O-001");
    let current_venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");
    let order = build_order_with_pending_command(
        &instrument,
        client_order_id,
        current_venue_order_id,
        account_id,
        OrderStatus::PendingUpdate,
    );

    let mut report = create_test_order_report(
        client_order_id,
        report_venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        Quantity::from(100),
        filled_qty,
    );
    report.price = Some(price);
    let ts_now = UnixNanos::from(2);

    let events = generate_reconciliation_order_events(&order, &report, Some(&instrument), ts_now);

    let [OrderEventAny::Accepted(accepted)] = events.as_slice() else {
        panic!("changed accepted snapshot must not be suppressed, found {events:?}");
    };

    assert_eq!(
        *accepted,
        OrderAccepted::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            client_order_id,
            current_venue_order_id,
            account_id,
            accepted.event_id,
            report.ts_accepted,
            ts_now,
            true,
        ),
    );
}

#[rstest]
fn test_continuous_reconciliation_skips_update_for_pending_status(instrument: InstrumentAny) {
    // Venue reports PendingUpdate while echoing the requested qty/price. The
    // amendment is unconfirmed, so reconciliation must not mutate the local
    // projection until the venue surfaces an Accepted/PartiallyFilled state;
    // the rejected-amend case otherwise leaves the cache holding values the
    // venue never actually applied.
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
        OrderStatus::PendingUpdate,
        Quantity::from(150),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.00100"));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    assert!(
        events.is_empty(),
        "pending venue states must not drive local mutations, found {events:?}",
    );
}

#[rstest]
fn test_continuous_reconciliation_detects_drift_on_if_touched_orders(instrument: InstrumentAny) {
    // LimitIfTouched and MarketIfTouched both expose price/trigger amendments
    // through OrderUpdated, so should_reconciliation_update must register
    // drift on them or the projection silently lags the venue snapshot.
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut limit_if_touched = OrderTestBuilder::new(OrderType::LimitIfTouched)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-LIT"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .trigger_price(Price::from("0.99000"))
        .build();
    submit_accept(&mut limit_if_touched, account_id, venue_order_id);
    let mut report = create_test_order_report(
        ClientOrderId::from("O-LIT"),
        venue_order_id,
        instrument.id(),
        OrderType::LimitIfTouched,
        OrderStatus::Accepted,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.00100"));
    report.trigger_price = Some(Price::from("0.99000"));
    assert!(should_reconciliation_update(&limit_if_touched, &report));

    let mut market_if_touched = OrderTestBuilder::new(OrderType::MarketIfTouched)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-MIT"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .trigger_price(Price::from("0.99000"))
        .build();
    submit_accept(&mut market_if_touched, account_id, venue_order_id);
    let mut report = create_test_order_report(
        ClientOrderId::from("O-MIT"),
        venue_order_id,
        instrument.id(),
        OrderType::MarketIfTouched,
        OrderStatus::Accepted,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.trigger_price = Some(Price::from("0.98000"));
    assert!(should_reconciliation_update(&market_if_touched, &report));
}

#[rstest]
fn test_continuous_reconciliation_converges_quantity_on_working_order(instrument: InstrumentAny) {
    // Venue amended quantity on a still-working (Accepted) order without any
    // fill change. Single-event convergence here is already covered by the
    // existing OrderUpdated path, but we lock it in alongside the fill+drift
    // cases so a regression is caught uniformly.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(131))
        .price(Price::from("1.77100"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        Quantity::from(1021),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.77100"));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    let after = apply_events(&order, &events);
    assert_eq!(after.quantity(), Quantity::from(1021));

    let pass2 = generate_reconciliation_order_events(
        &after,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    assert!(pass2.is_empty(), "second pass must be a no-op");
}
