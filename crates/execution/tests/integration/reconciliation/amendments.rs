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
#[case::pending_cancel_dust(OrderStatus::PendingCancel, "100.000000", "100.004000", "0.56000")]
#[case::pending_update_dust(OrderStatus::PendingUpdate, "100.000000", "100.004000", "0.56000")]
#[case::pending_cancel_price_improvement(
    OrderStatus::PendingCancel,
    "9.000000",
    "9.321429",
    "0.56000"
)]
#[case::pending_update_price_improvement(
    OrderStatus::PendingUpdate,
    "9.000000",
    "9.321429",
    "0.56000"
)]
fn test_pending_filled_overfill_raises_quantity_before_fill(
    instrument: InstrumentAny,
    #[case] pending_status: OrderStatus,
    #[case] signed_qty: &str,
    #[case] filled_qty: &str,
    #[case] fill_px: &str,
) {
    let order = pending_buy_order(&instrument, pending_status, signed_qty);
    let mut report = create_test_order_report(
        order.client_order_id(),
        order.venue_order_id().unwrap(),
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        Quantity::from(filled_qty),
        Quantity::from(filled_qty),
    );
    report.price = Some(Price::from("0.55000"));
    report.avg_px = Some(dec!(0.56));
    report.account_id = order.account_id().unwrap();

    let events =
        generate_reconciliation_order_pre_fill_events(&order, &report, UnixNanos::default());
    assert!(
        matches!(events.first(), Some(OrderEventAny::Updated(_))),
        "expected OrderUpdated first for {pending_status:?}, found {events:?}"
    );

    let OrderEventAny::Updated(updated) = &events[0] else {
        unreachable!()
    };

    assert_eq!(updated.quantity, Quantity::from(filled_qty));
    assert_eq!(updated.price, Some(Price::from("0.55000")));

    let raised = apply_events(&order, &events);
    assert_eq!(raised.quantity(), Quantity::from(filled_qty));

    let mut fill = create_test_fill_report(
        instrument.id(),
        order.venue_order_id().unwrap(),
        TradeId::from("T-OVER"),
        Quantity::from(filled_qty),
        Price::from(fill_px),
    );
    fill.account_id = order.account_id().unwrap();
    fill.client_order_id = Some(order.client_order_id());
    fill.commission = Money::from("0.110000 USD");
    let applied = reconcile_fill_report(&raised, &fill, &instrument, UnixNanos::default(), false)
        .expect("fill applies after the quantity raise");

    let OrderEventAny::Filled(filled) = &applied else {
        panic!("expected OrderFilled, was {applied:?}");
    };

    assert_eq!(filled.last_qty, Quantity::from(filled_qty));
    assert_eq!(filled.trade_id, TradeId::from("T-OVER"));
    assert_eq!(filled.commission, Some(Money::from("0.110000 USD")));

    let replay =
        generate_reconciliation_order_pre_fill_events(&raised, &report, UnixNanos::default());
    assert!(
        replay
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Updated(_))),
        "replay must not raise quantity again, found {replay:?}"
    );
}

#[rstest]
#[case::pending_cancel(OrderStatus::PendingCancel)]
#[case::pending_update(OrderStatus::PendingUpdate)]
fn test_pending_filled_within_quantity_does_not_pre_update(
    instrument: InstrumentAny,
    #[case] pending_status: OrderStatus,
) {
    let order = pending_buy_order(&instrument, pending_status, "100");
    let mut report = create_test_order_report(
        order.client_order_id(),
        order.venue_order_id().unwrap(),
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        Quantity::from(100),
        Quantity::from(40),
    );
    report.price = Some(Price::from("0.58000"));
    report.account_id = order.account_id().unwrap();

    let events =
        generate_reconciliation_order_pre_fill_events(&order, &report, UnixNanos::default());
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Updated(_))),
        "in-quantity fill must not pre-update, found {events:?}"
    );
}

#[rstest]
#[case::pending_cancel(OrderStatus::PendingCancel)]
#[case::pending_update(OrderStatus::PendingUpdate)]
fn test_pending_filled_quantity_decrease_does_not_pre_update(
    instrument: InstrumentAny,
    #[case] pending_status: OrderStatus,
) {
    let order = pending_buy_order(&instrument, pending_status, "100");
    let mut report = create_test_order_report(
        order.client_order_id(),
        order.venue_order_id().unwrap(),
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        Quantity::from(80),
        Quantity::from(80),
    );
    report.price = Some(Price::from("0.58000"));
    report.account_id = order.account_id().unwrap();

    let events =
        generate_reconciliation_order_pre_fill_events(&order, &report, UnixNanos::default());
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Updated(_))),
        "quantity decrease must stay on the current path, found {events:?}"
    );
}

#[rstest]
#[case::pending_cancel(OrderStatus::PendingCancel)]
#[case::pending_update(OrderStatus::PendingUpdate)]
fn test_pending_filled_raised_quantity_without_overfill_does_not_pre_update(
    instrument: InstrumentAny,
    #[case] pending_status: OrderStatus,
) {
    let order = pending_buy_order(&instrument, pending_status, "100");
    let mut report = create_test_order_report(
        order.client_order_id(),
        order.venue_order_id().unwrap(),
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        Quantity::from(150),
        Quantity::from(50),
    );
    report.price = Some(Price::from("0.58000"));
    report.account_id = order.account_id().unwrap();

    let events =
        generate_reconciliation_order_pre_fill_events(&order, &report, UnixNanos::default());
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Updated(_))),
        "raised quantity below an overfill must not pre-update, found {events:?}"
    );
}

#[rstest]
#[case::pending_cancel(OrderStatus::PendingCancel)]
#[case::pending_update(OrderStatus::PendingUpdate)]
fn test_pending_filled_price_drift_without_covering_quantity_does_not_pre_update(
    instrument: InstrumentAny,
    #[case] pending_status: OrderStatus,
) {
    let order = pending_buy_order(&instrument, pending_status, "100");
    let mut report = create_test_order_report(
        order.client_order_id(),
        order.venue_order_id().unwrap(),
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        order.quantity(),
        Quantity::from("100.004000"),
    );
    report.price = Some(Price::from("0.55000"));
    report.account_id = order.account_id().unwrap();

    let events =
        generate_reconciliation_order_pre_fill_events(&order, &report, UnixNanos::default());
    assert!(
        events
            .iter()
            .all(|event| !matches!(event, OrderEventAny::Updated(_))),
        "price drift without a covering quantity must not pre-update, found {events:?}"
    );

    let unchanged = apply_events(&order, &events);
    assert_eq!(unchanged.status(), pending_status);
    assert_eq!(unchanged.quantity(), order.quantity());
    assert_eq!(unchanged.price(), Some(Price::from("0.58000")));
}

#[rstest]
#[case::known_parent("V-001", "V-001")]
#[case::current("V-002", "V-002")]
#[case::unknown("V-UNKNOWN", "V-002")]
fn test_reconcile_fill_preserves_known_native_venue_id(
    instrument: InstrumentAny,
    #[case] report_id: &str,
    #[case] expected_id: &str,
) {
    let order = build_order_promoted_to_new_leg(
        &instrument,
        ClientOrderId::from("O-NATIVE-FILL"),
        VenueOrderId::from("V-001"),
        VenueOrderId::from("V-002"),
        AccountId::from("SIM-001"),
    );
    let report = create_test_fill_report(
        instrument.id(),
        VenueOrderId::from(report_id),
        TradeId::from("T-NATIVE-FILL"),
        Quantity::from(30),
        Price::from("1.00000"),
    );
    let event =
        reconcile_fill_report(&order, &report, &instrument, UnixNanos::default(), false).unwrap();

    let OrderEventAny::Filled(fill) = event else {
        panic!("Expected fill");
    };

    assert_eq!(fill.venue_order_id, VenueOrderId::from(expected_id));
    assert_eq!(fill.client_order_id, order.client_order_id());
    assert_eq!(fill.trade_id, report.trade_id);
    assert_eq!(fill.last_qty, report.last_qty);
    assert_eq!(fill.last_px, report.last_px);
    assert_eq!(fill.commission, Some(report.commission));
    assert_eq!(order.venue_order_id(), Some(VenueOrderId::from("V-002")));
}

#[rstest]
#[case::quantity(Quantity::from(150), Price::from("1.00000"))]
#[case::price(Quantity::from(100), Price::from("1.00100"))]
#[case::both(Quantity::from(150), Price::from("1.00100"))]
fn test_pending_update_changed_accepted_report_confirms_amend(
    #[case] quantity: Quantity,
    #[case] price: Price,
    instrument: InstrumentAny,
) {
    let cid = ClientOrderId::from("O-001");
    let vid = VenueOrderId::from("V-001");
    let order = build_order_with_pending_command(
        &instrument,
        cid,
        vid,
        AccountId::from("SIM-001"),
        OrderStatus::PendingUpdate,
    );
    let mut report = create_test_order_report(
        cid,
        vid,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        quantity,
        Quantity::from(0),
    );
    report.price = Some(price);
    let ts_now = UnixNanos::from(7);

    let direct = reconcile_order_report(&order, &report, Some(&instrument), ts_now).unwrap();
    let events = generate_reconciliation_order_events(&order, &report, Some(&instrument), ts_now);

    let [OrderEventAny::Updated(updated)] = events.as_slice() else {
        panic!("expected one update, was {events:?}");
    };

    let OrderEventAny::Updated(direct) = direct else {
        panic!("expected direct reconciliation update");
    };

    for actual in [updated, &direct] {
        let expected = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            cid,
            quantity,
            actual.event_id,
            report.ts_last,
            ts_now,
            true,
            Some(vid),
            Some(report.account_id),
            Some(price),
            None,
            None,
            false,
        );

        assert_eq!(*actual, expected);
    }

    let after = apply_events(&order, &events);
    assert_eq!(after.status(), OrderStatus::Accepted);
    assert_eq!(after.quantity(), quantity);
    assert_eq!(after.price(), Some(price));
    assert_eq!(after.filled_qty(), Quantity::from(0));
    assert!(
        generate_reconciliation_order_events(&after, &report, Some(&instrument), ts_now).is_empty()
    );
}

#[rstest]
#[case::quantity(Quantity::from(150), Price::from("0.99000"))]
#[case::trigger(Quantity::from(100), Price::from("0.98000"))]
fn test_pending_update_market_stop_report_ignores_execution_cap(
    #[case] quantity: Quantity,
    #[case] trigger_price: Price,
    #[values(
        OrderType::StopMarket,
        OrderType::MarketIfTouched,
        OrderType::TrailingStopMarket
    )]
    order_type: OrderType,
    instrument: InstrumentAny,
) {
    let cid = ClientOrderId::from("O-CAP-AMEND");
    let vid = VenueOrderId::from("V-CAP-AMEND");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument.id())
        .client_order_id(cid)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .trigger_price(Price::from("0.99000"))
        .trailing_offset(dec!(0.01))
        .trailing_offset_type(TrailingOffsetType::Price)
        .build();
    submit_accept(&mut order, account_id, vid);
    let pending = OrderPendingUpdateSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(cid)
        .account_id(account_id)
        .venue_order_id(vid)
        .build();
    order.apply(OrderEventAny::PendingUpdate(pending)).unwrap();
    let mut report = create_test_order_report(
        cid,
        vid,
        instrument.id(),
        order_type,
        OrderStatus::Accepted,
        quantity,
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.00100"));
    report.trigger_price = Some(trigger_price);
    let ts_now = UnixNanos::from(7);
    let direct = reconcile_order_report(&order, &report, Some(&instrument), ts_now).unwrap();
    let events = generate_reconciliation_order_events(&order, &report, Some(&instrument), ts_now);

    let [OrderEventAny::Updated(updated)] = events.as_slice() else {
        panic!("expected one market-stop amendment, was {events:?}");
    };

    let OrderEventAny::Updated(direct) = direct else {
        panic!("expected direct market-stop amendment");
    };

    for actual in [updated, &direct] {
        let expected = OrderUpdated::new(
            order.trader_id(),
            order.strategy_id(),
            order.instrument_id(),
            cid,
            quantity,
            actual.event_id,
            report.ts_last,
            ts_now,
            true,
            Some(vid),
            Some(account_id),
            None,
            Some(trigger_price),
            None,
            false,
        );

        assert_eq!(*actual, expected);
    }

    let after = apply_events(&order, &events);
    assert_eq!(after.status(), OrderStatus::Accepted);
    assert_eq!(after.quantity(), quantity);
    assert_eq!(after.price(), None);
    assert_eq!(after.trigger_price(), Some(trigger_price));
    assert_eq!(after.filled_qty(), Quantity::from(0));
    assert!(
        generate_reconciliation_order_events(&after, &report, Some(&instrument), ts_now).is_empty()
    );
}

#[rstest]
fn test_pre_fill_amendment_preserves_already_triggered_status(instrument: InstrumentAny) {
    let cid = ClientOrderId::from("O-TRIGGERED-AMEND");
    let vid = VenueOrderId::from("V-TRIGGERED-AMEND");
    let account = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument.id())
        .client_order_id(cid)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(3))
        .price(Price::from("1.00000"))
        .trigger_price(Price::from("1.01000"))
        .build();
    submit_accept(&mut order, account, vid);
    let mut report = create_test_order_report(
        cid,
        vid,
        instrument.id(),
        OrderType::StopLimit,
        OrderStatus::Triggered,
        Quantity::from(3),
        Quantity::from(0),
    );
    order
        .apply(create_reconciliation_triggered(
            &order,
            &report,
            UnixNanos::from(1),
        ))
        .unwrap();
    let pending = OrderPendingUpdateSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(cid)
        .account_id(account)
        .venue_order_id(vid)
        .build();
    order.apply(OrderEventAny::PendingUpdate(pending)).unwrap();
    report.quantity = Quantity::from(5);
    report.price = Some(Price::from("1.02000"));
    report.trigger_price = Some(Price::from("1.03000"));
    report.filled_qty = Quantity::from(1);
    let events = generate_reconciliation_order_pre_fill_events(&order, &report, UnixNanos::from(7));

    let [OrderEventAny::Updated(updated)] = events.as_slice() else {
        panic!("expected amendment without duplicate trigger, was {events:?}");
    };

    let expected = OrderUpdated::new(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        cid,
        Quantity::from(5),
        updated.event_id,
        report.ts_last,
        UnixNanos::from(7),
        true,
        Some(vid),
        Some(account),
        Some(Price::from("1.02000")),
        Some(Price::from("1.03000")),
        None,
        false,
    );

    assert_eq!(*updated, expected);
    let after = apply_events(&order, &events);
    assert_eq!(after.status(), OrderStatus::Triggered);
    assert_eq!(after.quantity(), Quantity::from(5));
    assert_eq!(after.filled_qty(), Quantity::from(0));
    assert!(
        generate_reconciliation_order_pre_fill_events(&after, &report, UnixNanos::from(8))
            .is_empty()
    );
}

#[rstest]
fn test_market_report_reconciles_matched_quantity_with_report_price(instrument: InstrumentAny) {
    let cid = ClientOrderId::from("O-MARKET-MATCHED");
    let vid = VenueOrderId::from("V-MARKET-MATCHED");
    let account = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(cid)
        .side(OrderSide::Sell)
        .quantity(Quantity::from(50))
        .build();
    submit_accept(&mut order, account, vid);
    let mut report = create_test_order_report(
        cid,
        vid,
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        Quantity::from(10),
        Quantity::from(10),
    );
    report.order_side = Some(OrderSide::Sell);
    report.price = Some(Price::from("1.25000"));
    report.avg_px = Some(dec!(1.25000));
    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(7),
    );

    let [OrderEventAny::Updated(updated), OrderEventAny::Filled(fill)] = events.as_slice() else {
        panic!("expected matched-quantity update before market fill, was {events:?}");
    };

    let expected = OrderUpdated::new(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        cid,
        Quantity::from(10),
        updated.event_id,
        report.ts_last,
        UnixNanos::from(7),
        true,
        Some(vid),
        Some(account),
        None,
        None,
        None,
        false,
    );

    assert_eq!(*updated, expected);
    assert_eq!(fill.order_side, OrderSide::Sell);
    assert_eq!(fill.liquidity_side, LiquiditySide::Taker);
    assert_eq!(fill.last_qty, Quantity::from(10));
    assert_eq!(fill.last_px, Price::from("1.25000"));
    let after = apply_events(&order, &events);
    assert_eq!(after.status(), OrderStatus::Filled);
    assert_eq!(after.quantity(), Quantity::from(10));
    assert_eq!(after.filled_qty(), Quantity::from(10));
    assert_eq!(after.leaves_qty(), Quantity::from(0));
    assert_eq!(after.price(), None);
}

#[rstest]
#[case::within_pending_upsize(Some(200), 125, true)]
#[case::exceeds_pending_upsize(Some(200), 201, false)]
#[case::price_only_rejects_above_current(None, 101, false)]
fn test_reconcile_fill_report_respects_pending_upsize_limit(
    instrument: InstrumentAny,
    #[case] requested_qty: Option<u64>,
    #[case] fill_qty: u64,
    #[case] expected_accepted: bool,
) {
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-RECON-FILL-LIMIT");
    let venue_order_id = VenueOrderId::from("V-RECON-FILL-LIMIT");
    let mut order = accepted_buy_limit(
        &instrument,
        client_order_id,
        venue_order_id,
        account_id,
        100,
    );
    apply_pending_update(&mut order, account_id, venue_order_id, requested_qty);

    let fill_report = create_test_fill_report(
        instrument.id(),
        venue_order_id,
        TradeId::from("T-RECON-LIMIT"),
        Quantity::from(fill_qty),
        Price::from("1.00000"),
    );

    let result = reconcile_fill_report(
        &order,
        &fill_report,
        &instrument,
        UnixNanos::from(10),
        false,
    );

    if expected_accepted {
        let Some(OrderEventAny::Filled(filled)) = result else {
            panic!("expected fill within pending upsize limit to be accepted, was {result:?}");
        };

        assert_eq!(filled.last_qty, Quantity::from(fill_qty));
    } else {
        assert_eq!(result, None);
    }
}

#[rstest]
fn test_generate_reconciliation_terminal_filled_with_inferred_fill_closes_pending_upsize(
    instrument: InstrumentAny,
) {
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-RECON-INFERRED-CLOSE");
    let venue_order_id = VenueOrderId::from("V-RECON-INFERRED-CLOSE");
    let mut order = accepted_buy_limit(
        &instrument,
        client_order_id,
        venue_order_id,
        account_id,
        100,
    );
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-PARTIAL"),
        Quantity::from(50),
        Price::from("1.00000"),
    );
    apply_pending_update(&mut order, account_id, venue_order_id, Some(200));

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        Quantity::from(100),
        Quantity::from(100),
    );
    report.price = Some(Price::from("1.00000"));
    report.avg_px = Some(dec!(1.00000));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(20),
    );

    let [OrderEventAny::Filled(fill), OrderEventAny::Updated(updated)] = events.as_slice() else {
        panic!("expected inferred fill followed by closing update, was {events:?}");
    };

    assert_eq!(fill.last_qty, Quantity::from(50));
    assert_eq!(updated.quantity, Quantity::from(100));
    assert!(updated.reconciliation);

    let after = apply_events(&order, &events);
    assert_eq!(after.status(), OrderStatus::Filled);
    assert_eq!(after.quantity(), Quantity::from(100));
    assert_eq!(after.filled_qty(), Quantity::from(100));
    assert_eq!(after.leaves_qty(), Quantity::from(0));
}

#[rstest]
#[case::canceled(OrderStatus::Canceled)]
#[case::expired(OrderStatus::Expired)]
fn test_generate_reconciliation_canceled_at_reduced_filled_qty_applies_quantity(
    instrument: InstrumentAny,
    #[case] terminal_status: OrderStatus,
) {
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-RECON-TERM-REDUCED");
    let venue_order_id = VenueOrderId::from("V-RECON-TERM-REDUCED");
    let mut order = accepted_buy_limit(
        &instrument,
        client_order_id,
        venue_order_id,
        account_id,
        100,
    );
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-REDUCED-TERM"),
        Quantity::from(40),
        Price::from("1.00000"),
    );
    apply_pending_update(&mut order, account_id, venue_order_id, Some(40));

    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        terminal_status,
        Quantity::from(40),
        Quantity::from(40),
    );

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(40),
    );

    let after = apply_events(&order, &events);
    assert_eq!(after.status(), OrderStatus::Filled);
    assert_eq!(after.quantity(), Quantity::from(40));
    assert_eq!(after.filled_qty(), Quantity::from(40));
    assert_eq!(after.leaves_qty(), Quantity::from(0));
}

#[rstest]
fn test_reconcile_order_report_filled_corrects_locally_canceled_partial_order(
    instrument: InstrumentAny,
) {
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-RECON-LOCAL-CANCEL-FILLED");
    let venue_order_id = VenueOrderId::from("V-RECON-LOCAL-CANCEL-FILLED");
    let mut order = accepted_buy_limit(
        &instrument,
        client_order_id,
        venue_order_id,
        account_id,
        100,
    );
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-LOCAL-CANCEL"),
        Quantity::from(40),
        Price::from("1.00000"),
    );
    order
        .apply(OrderEventAny::Canceled(
            OrderCanceledSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .maybe_venue_order_id(Some(venue_order_id))
                .maybe_account_id(Some(account_id))
                .reconciliation(true)
                .build(),
        ))
        .unwrap();

    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        Quantity::from(40),
        Quantity::from(40),
    );

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(50),
    );

    let after = apply_events(&order, &events);
    assert_eq!(after.status(), OrderStatus::Filled);
    assert_eq!(after.quantity(), Quantity::from(40));
    assert_eq!(after.filled_qty(), Quantity::from(40));
    assert_eq!(after.leaves_qty(), Quantity::from(0));
}

#[rstest]
#[case::partially_filled(OrderStatus::PartiallyFilled, 120, OrderStatus::PendingCancel)]
#[case::accepted(OrderStatus::Accepted, 0, OrderStatus::PendingCancel)]
fn test_reconcile_working_report_updates_timed_out_upsize_behind_pending_cancel(
    instrument: InstrumentAny,
    #[case] report_status: OrderStatus,
    #[case] report_filled_qty: u64,
    #[case] expected_status: OrderStatus,
) {
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-RECON-TIMED-OUT-CANCEL");
    let venue_order_id = VenueOrderId::from("V-RECON-TIMED-OUT-CANCEL");
    let mut order = accepted_buy_limit(
        &instrument,
        client_order_id,
        venue_order_id,
        account_id,
        100,
    );
    let upsize_id = UUID4::new();
    order
        .apply(OrderEventAny::PendingUpdate(
            OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                client_order_id,
                Some(account_id),
                UUID4::new(),
                UnixNanos::from(20),
                UnixNanos::from(20),
                false,
                Some(venue_order_id),
                Some(Quantity::from(200)),
            )
            .with_causation_id(Some(upsize_id)),
        ))
        .unwrap();
    order
        .apply(OrderEventAny::ModifyRejected(
            OrderModifyRejectedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .account_id(account_id)
                .reason(Ustr::from("INFLIGHT_TIMEOUT"))
                .reconciliation(true)
                .build(),
        ))
        .unwrap();
    order
        .apply(OrderEventAny::PendingCancel(
            OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .maybe_account_id(Some(account_id))
                .maybe_venue_order_id(Some(venue_order_id))
                .build(),
        ))
        .unwrap();

    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        report_status,
        Quantity::from(200),
        Quantity::from(report_filled_qty),
    );

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(50),
    );
    assert!(
        matches!(events.first(), Some(OrderEventAny::Updated(u)) if u.quantity == Quantity::from(200)),
        "expected leading OrderUpdated(200), was {events:?}"
    );

    let after = apply_events(&order, &events);
    assert_eq!(after.status(), expected_status);
    assert_eq!(after.quantity(), Quantity::from(200));
    assert_eq!(after.filled_qty(), Quantity::from(report_filled_qty));
    assert_eq!(after.leaves_qty(), Quantity::from(200 - report_filled_qty));
}

#[rstest]
fn test_reconcile_pre_fill_ignores_stale_working_report_behind_cached_fills(
    instrument: InstrumentAny,
) {
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-RECON-STALE-WORKING");
    let venue_order_id = VenueOrderId::from("V-RECON-STALE-WORKING");
    let mut order = accepted_buy_limit(
        &instrument,
        client_order_id,
        venue_order_id,
        account_id,
        100,
    );
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-STALE-WORKING-1"),
        Quantity::from(40),
        Price::from("1.00000"),
    );
    order
        .apply(OrderEventAny::PendingUpdate(
            OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                client_order_id,
                Some(account_id),
                UUID4::new(),
                UnixNanos::from(20),
                UnixNanos::from(20),
                false,
                Some(venue_order_id),
                Some(Quantity::from(200)),
            )
            .with_causation_id(Some(UUID4::new())),
        ))
        .unwrap();
    order
        .apply(OrderEventAny::PendingCancel(
            OrderPendingCancelSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(client_order_id)
                .maybe_account_id(Some(account_id))
                .maybe_venue_order_id(Some(venue_order_id))
                .build(),
        ))
        .unwrap();

    let stale_report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        Quantity::from(200),
        Quantity::from(0),
    );

    let events =
        generate_reconciliation_order_pre_fill_events(&order, &stale_report, UnixNanos::from(50));
    assert!(
        events.is_empty(),
        "stale working report with filled_qty=0 < cached 40 must not confirm amendment, was {events:?}"
    );
}

#[rstest]
fn test_should_reconciliation_update_allows_sub_unit_fill_tolerance() {
    let instrument = crypto_perpetual_ethusdt();
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-RECON-TOLERANCE");
    let venue_order_id = VenueOrderId::from("V-RECON-TOLERANCE");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.000"))
        .price(Price::from("100.00"))
        .build();
    order
        .apply(TestOrderEventStubs::submitted(&order, account_id))
        .unwrap();
    order
        .apply(TestOrderEventStubs::accepted(
            &order,
            account_id,
            venue_order_id,
        ))
        .unwrap();
    apply_fill(
        &mut order,
        &InstrumentAny::CryptoPerpetual(instrument.clone()),
        TradeId::from("T-TOL-1"),
        Quantity::from("0.501"),
        Price::from("100.00"),
    );
    order
        .apply(OrderEventAny::PendingUpdate(
            OrderPendingUpdate::new(
                order.trader_id(),
                order.strategy_id(),
                order.instrument_id(),
                client_order_id,
                Some(account_id),
                UUID4::new(),
                UnixNanos::from(20),
                UnixNanos::from(20),
                false,
                Some(venue_order_id),
                Some(Quantity::from("2.000")),
            )
            .with_causation_id(Some(UUID4::new())),
        ))
        .unwrap();

    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PartiallyFilled,
        Quantity::from("2.000"),
        Quantity::from("0.500"),
    );

    assert!(should_reconciliation_update(&order, &report));
}

fn pending_buy_order(
    instrument: &InstrumentAny,
    pending_status: OrderStatus,
    quantity: &str,
) -> OrderAny {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(quantity))
        .price(Price::from("0.58000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    let pending = match pending_status {
        OrderStatus::PendingUpdate => OrderEventAny::PendingUpdate(build_order_pending_update(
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
        )),
        OrderStatus::PendingCancel => OrderEventAny::PendingCancel(build_order_pending_cancel(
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
        )),
        _ => panic!("pending status required, was {pending_status:?}"),
    };

    order.apply(pending).unwrap();
    order
}

fn accepted_buy_limit(
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    account_id: AccountId,
    quantity: u64,
) -> OrderAny {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(quantity))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    order
}

fn apply_pending_update(
    order: &mut OrderAny,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
    quantity: Option<u64>,
) {
    order
        .apply(OrderEventAny::PendingUpdate(
            OrderPendingUpdateSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .account_id(account_id)
                .venue_order_id(venue_order_id)
                .causation_id(UUID4::new())
                .maybe_quantity(quantity.map(Quantity::from))
                .build(),
        ))
        .unwrap();
}
