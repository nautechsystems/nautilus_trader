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

#![expect(clippy::too_many_arguments)]

use super::*;

#[rstest]
#[case::identical_limit_order(
    OrderType::Limit,
    Quantity::from(100),
    Some(Price::from("1.00000")),
    None,
    Quantity::from(100),
    Some(Price::from("1.00000")),
    None,
    false
)]
#[case::quantity_changed(
    OrderType::Limit,
    Quantity::from(100),
    Some(Price::from("1.00000")),
    None,
    Quantity::from(150),
    Some(Price::from("1.00000")),
    None,
    true
)]
#[case::limit_price_changed(
    OrderType::Limit,
    Quantity::from(100),
    Some(Price::from("1.00000")),
    None,
    Quantity::from(100),
    Some(Price::from("1.00100")),
    None,
    true
)]
#[case::stop_trigger_changed(
    OrderType::StopMarket,
    Quantity::from(100),
    None,
    Some(Price::from("0.99000")),
    Quantity::from(100),
    None,
    Some(Price::from("0.98000")),
    true
)]
#[case::stop_limit_trigger_changed(
    OrderType::StopLimit,
    Quantity::from(100),
    Some(Price::from("1.00000")),
    Some(Price::from("0.99000")),
    Quantity::from(100),
    Some(Price::from("1.00000")),
    Some(Price::from("0.98000")),
    true
)]
#[case::stop_limit_price_changed(
    OrderType::StopLimit,
    Quantity::from(100),
    Some(Price::from("1.00000")),
    Some(Price::from("0.99000")),
    Quantity::from(100),
    Some(Price::from("1.00100")),
    Some(Price::from("0.99000")),
    true
)]
#[case::market_order_no_update(
    OrderType::Market,
    Quantity::from(100),
    None,
    None,
    Quantity::from(100),
    None,
    None,
    false
)]
#[case::limit_report_price_none_no_drift(
    OrderType::Limit,
    Quantity::from(100),
    Some(Price::from("1.00000")),
    None,
    Quantity::from(100),
    None,
    None,
    false
)]
#[case::stop_limit_report_fields_none_no_drift(
    OrderType::StopLimit,
    Quantity::from(100),
    Some(Price::from("1.00000")),
    Some(Price::from("0.99000")),
    Quantity::from(100),
    None,
    None,
    false
)]
#[case::stop_market_report_trigger_none_no_drift(
    OrderType::StopMarket,
    Quantity::from(100),
    None,
    Some(Price::from("0.99000")),
    Quantity::from(100),
    None,
    None,
    false
)]
fn test_should_reconciliation_update(
    instrument: InstrumentAny,
    #[case] order_type: OrderType,
    #[case] order_qty: Quantity,
    #[case] order_price: Option<Price>,
    #[case] order_trigger: Option<Price>,
    #[case] report_qty: Quantity,
    #[case] report_price: Option<Price>,
    #[case] report_trigger: Option<Price>,
    #[case] expected: bool,
) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = match (order_price, order_trigger) {
        (Some(price), Some(trigger)) => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(order_qty)
            .price(price)
            .trigger_price(trigger)
            .build(),
        (Some(price), None) => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(order_qty)
            .price(price)
            .build(),
        (None, Some(trigger)) => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(order_qty)
            .trigger_price(trigger)
            .build(),
        (None, None) => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .client_order_id(client_order_id)
            .side(OrderSide::Buy)
            .quantity(order_qty)
            .build(),
    };

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let accepted = build_order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        venue_order_id,
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
    );
    order.apply(OrderEventAny::Accepted(accepted)).unwrap();

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        order_type,
        OrderStatus::Accepted,
        report_qty,
        Quantity::from(0),
    );
    report.price = report_price;
    report.trigger_price = report_trigger;

    assert_eq!(should_reconciliation_update(&order, &report), expected);
}

#[rstest]
fn test_reconcile_order_report_already_in_sync(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let accepted = build_order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        venue_order_id,
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
    );
    order.apply(OrderEventAny::Accepted(accepted)).unwrap();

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

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(result.is_none());
}

#[rstest]
#[case::partially_filled(OrderStatus::PartiallyFilled, 50)]
#[case::filled(OrderStatus::Filled, 100)]
fn test_reconcile_order_report_ignores_accepted_after_fill(
    instrument: InstrumentAny,
    #[case] status: OrderStatus,
    #[case] filled_qty: u64,
) {
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-001")),
        None,
        None,
        Some(Quantity::from(filled_qty)),
        None,
        None,
        None,
        Some(account_id),
    );
    order.apply(fill).unwrap();

    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        Quantity::from(100),
        Quantity::from(filled_qty),
    );

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());

    assert_eq!(order.status(), status);
    assert!(result.is_none());
}

#[rstest]
fn test_reconcile_order_report_ignores_accepted_after_fill_during_pending_command(
    instrument: InstrumentAny,
    #[values(OrderStatus::PendingUpdate, OrderStatus::PendingCancel)] status: OrderStatus,
) {
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    let fill = TestOrderEventStubs::filled(
        &order,
        &instrument,
        Some(TradeId::from("T-001")),
        None,
        None,
        Some(Quantity::from(50)),
        None,
        None,
        None,
        Some(account_id),
    );
    order.apply(fill).unwrap();

    let pending = match status {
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
        other => panic!("unsupported pending status {other:?}"),
    };

    order.apply(pending).unwrap();

    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        Quantity::from(100),
        Quantity::from(0),
    );
    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());

    assert!(result.is_none());
    assert_eq!(order.status(), status);
    assert_eq!(order.filled_qty(), Quantity::from(50));
}

#[rstest]
fn test_reconcile_order_report_ignores_accepted_after_terminal(
    instrument: InstrumentAny,
    #[values(OrderStatus::Rejected, OrderStatus::Canceled)] terminal_status: OrderStatus,
) {
    let account_id = AccountId::from("SIM-001");
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    let terminal_event = match terminal_status {
        OrderStatus::Rejected => OrderEventAny::Rejected(
            OrderRejectedSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .account_id(account_id)
                .reason(Ustr::from("INFLIGHT_TIMEOUT"))
                .ts_event(UnixNanos::from(1_000_000))
                .ts_init(UnixNanos::from(1_000_000))
                .reconciliation(true)
                .build(),
        ),
        OrderStatus::Canceled => OrderEventAny::Canceled(
            OrderCanceledSpec::builder()
                .trader_id(order.trader_id())
                .strategy_id(order.strategy_id())
                .instrument_id(order.instrument_id())
                .client_order_id(order.client_order_id())
                .ts_event(UnixNanos::from(1_000_000))
                .ts_init(UnixNanos::from(1_000_000))
                .reconciliation(true)
                .maybe_venue_order_id(Some(venue_order_id))
                .maybe_account_id(Some(account_id))
                .reason(Ustr::from("INFLIGHT_TIMEOUT"))
                .build(),
        ),
        other => panic!("unsupported terminal status {other:?}"),
    };

    order.apply(terminal_event).unwrap();

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Accepted,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.ts_last = UnixNanos::from(2_000_000);
    report.ts_init = UnixNanos::from(2_000_000);

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());

    assert!(result.is_none());
    assert_eq!(order.status(), terminal_status);
    assert_eq!(order.ts_closed(), Some(UnixNanos::from(1_000_000)));
}

#[rstest]
fn test_reconcile_order_report_generates_canceled(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let accepted = build_order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        venue_order_id,
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
    );
    order.apply(OrderEventAny::Accepted(accepted)).unwrap();

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Canceled,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.cancel_reason = Some("not-enough-liquidity".to_string());

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());

    let OrderEventAny::Canceled(canceled) = result.unwrap() else {
        panic!("Expected Canceled event");
    };

    assert_eq!(canceled.reason(), Some("not-enough-liquidity".into()));
}

#[rstest]
#[case(OrderStatus::PendingUpdate)]
#[case(OrderStatus::PendingCancel)]
fn test_reconcile_canceled_forwarded_while_mid_command(
    instrument: InstrumentAny,
    #[case] pending_status: OrderStatus,
) {
    // A Canceled for the order's current venue_order_id is authoritative and applies even
    // while locally PendingUpdate/PendingCancel. The cancel-half of a cancel-replace is
    // caught by venue_order_id provenance, not by deferring on local pending state.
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

    match pending_status {
        OrderStatus::PendingUpdate => {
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
        }
        OrderStatus::PendingCancel => {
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
        }
        other => panic!("unexpected pending status {other:?}"),
    }

    assert_eq!(order.status(), pending_status);

    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Canceled,
        Quantity::from(100),
        Quantity::from(0),
    );

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(matches!(result, Some(OrderEventAny::Canceled(_))));
}

#[rstest]
fn test_reconcile_canceled_suppressed_for_previously_promoted_venue_order_id(
    instrument: InstrumentAny,
) {
    // Cancel-replace modify promoted the cache from V-001 to V-002. A late
    // Canceled report on the old V-001 leg must be suppressed, since the
    // successor V-002 is still live.
    let client_order_id = ClientOrderId::from("O-001");
    let old_venue_order_id = VenueOrderId::from("V-001");
    let new_venue_order_id = VenueOrderId::from("V-002");
    let account_id = AccountId::from("SIM-001");

    let order = build_order_promoted_to_new_leg(
        &instrument,
        client_order_id,
        old_venue_order_id,
        new_venue_order_id,
        account_id,
    );
    assert_eq!(order.venue_order_id(), Some(new_venue_order_id));
    assert_eq!(order.status(), OrderStatus::Accepted);

    let report = create_test_order_report(
        client_order_id,
        old_venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Canceled,
        Quantity::from(100),
        Quantity::from(0),
    );

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(result.is_none());
}

#[rstest]
fn test_reconcile_terminal_replaced_leg_ignores_price_drift(
    instrument: InstrumentAny,
    #[values(OrderStatus::Canceled, OrderStatus::Expired, OrderStatus::Filled)] status: OrderStatus,
) {
    let client_order_id = ClientOrderId::from("O-001");
    let old_venue_order_id = VenueOrderId::from("V-001");
    let new_venue_order_id = VenueOrderId::from("V-002");
    let account_id = AccountId::from("SIM-001");
    let mut order = build_order_promoted_to_new_leg(
        &instrument,
        client_order_id,
        old_venue_order_id,
        new_venue_order_id,
        account_id,
    );
    let canceled = TestOrderEventStubs::canceled(&order, account_id, Some(new_venue_order_id));
    order.apply(canceled).unwrap();
    let mut report = create_test_order_report(
        client_order_id,
        old_venue_order_id,
        instrument.id(),
        OrderType::Limit,
        status,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.50000"));

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());

    assert_eq!(order.status(), OrderStatus::Canceled);
    assert_eq!(order.venue_order_id(), Some(new_venue_order_id));
    assert_eq!(order.price(), Some(Price::from("1.00000")));
    assert!(result.is_none());
}

#[rstest]
fn test_reconcile_canceled_forwarded_for_current_venue_order_id(instrument: InstrumentAny) {
    // After the same V-001 -> V-002 promotion, a genuine cancel of the live
    // successor (V-002, the current cached leg) must still be forwarded.
    let client_order_id = ClientOrderId::from("O-001");
    let old_venue_order_id = VenueOrderId::from("V-001");
    let new_venue_order_id = VenueOrderId::from("V-002");
    let account_id = AccountId::from("SIM-001");

    let order = build_order_promoted_to_new_leg(
        &instrument,
        client_order_id,
        old_venue_order_id,
        new_venue_order_id,
        account_id,
    );

    let report = create_test_order_report(
        client_order_id,
        new_venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Canceled,
        Quantity::from(100),
        Quantity::from(0),
    );

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(matches!(result, Some(OrderEventAny::Canceled(_))));
}

#[rstest]
fn test_reconcile_canceled_forwarded_for_untracked_venue_order_id(instrument: InstrumentAny) {
    // A Canceled report on a venue_order_id the order never tracked is a real
    // external cancel, not a stale cancel-replace leg, so it is forwarded. This
    // pins the history check that keeps the suppression from over-firing.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let untracked_venue_order_id = VenueOrderId::from("V-999");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    let report = create_test_order_report(
        client_order_id,
        untracked_venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Canceled,
        Quantity::from(100),
        Quantity::from(0),
    );

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(matches!(result, Some(OrderEventAny::Canceled(_))));
}

#[rstest]
fn test_generate_reconciliation_order_events_accepts_before_cancel(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Canceled,
        Quantity::from(100),
        Quantity::from(0),
    );

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    assert_eq!(events.len(), 2);
    assert!(matches!(events[0], OrderEventAny::Accepted(_)));
    assert!(matches!(events[1], OrderEventAny::Canceled(_)));
}

#[rstest]
#[case(OrderStatus::Canceled)]
#[case(OrderStatus::Expired)]
fn test_generate_reconciliation_order_events_fills_before_partial_terminal(
    instrument: InstrumentAny,
    #[case] terminal_status: OrderStatus,
    #[values(
        OrderStatus::Accepted,
        OrderStatus::PendingUpdate,
        OrderStatus::PendingCancel
    )]
    local_status: OrderStatus,
) {
    let client_order_id = ClientOrderId::from("O-PARTIAL-CANCEL");
    let venue_order_id = VenueOrderId::from("V-PARTIAL-CANCEL");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    match local_status {
        OrderStatus::PendingUpdate => {
            let event = build_order_pending_update(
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
            order.apply(OrderEventAny::PendingUpdate(event)).unwrap();
        }
        OrderStatus::PendingCancel => {
            let event = build_order_pending_cancel(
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
            order.apply(OrderEventAny::PendingCancel(event)).unwrap();
        }
        OrderStatus::Accepted => {}
        _ => unreachable!(),
    }

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        terminal_status,
        Quantity::from(150),
        Quantity::from(120),
    );
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    let reconciled = apply_events(&order, &events);

    assert_eq!(events.len(), 3);
    assert!(matches!(events[0], OrderEventAny::Updated(_)));
    assert!(matches!(events[1], OrderEventAny::Filled(_)));
    assert!(matches!(
        (&events[2], terminal_status),
        (OrderEventAny::Canceled(_), OrderStatus::Canceled)
            | (OrderEventAny::Expired(_), OrderStatus::Expired),
    ));
    assert_eq!(reconciled.quantity(), Quantity::from(150));
    assert_eq!(reconciled.filled_qty(), Quantity::from(120));
    assert_eq!(reconciled.status(), terminal_status);
}

#[rstest]
#[case(OrderStatus::Canceled)]
#[case(OrderStatus::Expired)]
fn test_generate_reconciliation_order_events_full_fill_supersedes_terminal_status(
    instrument: InstrumentAny,
    #[case] terminal_status: OrderStatus,
) {
    let client_order_id = ClientOrderId::from("O-FULL-TERMINAL");
    let venue_order_id = VenueOrderId::from("V-FULL-TERMINAL");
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
        terminal_status,
        Quantity::from(100),
        Quantity::from(100),
    );
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    let reconciled = apply_events(&order, &events);

    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], OrderEventAny::Filled(_)));
    assert_eq!(reconciled.filled_qty(), Quantity::from(100));
    assert_eq!(reconciled.status(), OrderStatus::Filled);
}

#[rstest]
fn test_generate_reconciliation_order_events_accepts_before_fill(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        Quantity::from(100),
        Quantity::from(100),
    );
    report.avg_px = Some(dec!(1.0));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    assert_eq!(events.len(), 2);
    assert!(matches!(events[0], OrderEventAny::Accepted(_)));
    assert!(matches!(events[1], OrderEventAny::Filled(_)));
}

#[rstest]
fn test_generate_reconciliation_order_events_does_not_accept_before_reject(
    instrument: InstrumentAny,
) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Rejected,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.cancel_reason = Some("INSUFFICIENT_MARGIN".to_string());

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );

    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], OrderEventAny::Rejected(_)));
}

#[rstest]
fn test_reconcile_order_report_generates_expired(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let accepted = build_order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        venue_order_id,
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
    );
    order.apply(OrderEventAny::Accepted(accepted)).unwrap();

    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Expired,
        Quantity::from(100),
        Quantity::from(0),
    );

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(result.is_some());
    assert!(matches!(result.unwrap(), OrderEventAny::Expired(_)));
}

#[rstest]
fn test_reconcile_order_report_generates_rejected(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Rejected,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.cancel_reason = Some("INSUFFICIENT_MARGIN".to_string());

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(result.is_some());

    if let OrderEventAny::Rejected(rejected) = result.unwrap() {
        assert_eq!(rejected.reason, "INSUFFICIENT_MARGIN");
        assert!(rejected.reconciliation);
    } else {
        panic!("Expected Rejected event");
    }
}

#[rstest]
fn test_reconcile_order_report_generates_updated(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let accepted = build_order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        venue_order_id,
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
    );
    order.apply(OrderEventAny::Accepted(accepted)).unwrap();

    // Report with changed price - same status, same filled_qty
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

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(result.is_some());
    assert!(matches!(result.unwrap(), OrderEventAny::Updated(_)));
}

#[rstest]
fn test_reconcile_order_report_generates_fill_for_qty_mismatch(instrument: InstrumentAny) {
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let accepted = build_order_accepted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        venue_order_id,
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
        false,
    );
    order.apply(OrderEventAny::Accepted(accepted)).unwrap();

    // Report shows 50 filled but order has 0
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

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(result.is_some());
    assert!(matches!(result.unwrap(), OrderEventAny::Filled(_)));
}

#[rstest]
fn test_create_reconciliation_rejected_with_reason() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let result =
        create_reconciliation_rejected(&order, Some("MARGIN_CALL"), UnixNanos::from(1_000));
    assert!(result.is_some());

    if let OrderEventAny::Rejected(rejected) = result.unwrap() {
        assert_eq!(rejected.reason, "MARGIN_CALL");
        assert!(rejected.reconciliation);
        assert!(!rejected.due_post_only);
    } else {
        panic!("Expected Rejected event");
    }
}

#[rstest]
fn test_create_reconciliation_rejected_due_post_only() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let result = create_reconciliation_rejected(&order, Some("post-only"), UnixNanos::from(1_000));
    assert!(result.is_some());

    if let OrderEventAny::Rejected(rejected) = result.unwrap() {
        assert_eq!(rejected.reason, "post-only");
        assert!(rejected.reconciliation);
        assert!(rejected.due_post_only);
    } else {
        panic!("Expected Rejected event");
    }
}

#[rstest]
fn test_create_reconciliation_rejected_without_reason() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let submitted = build_order_submitted(
        order.trader_id(),
        order.strategy_id(),
        order.instrument_id(),
        order.client_order_id(),
        AccountId::from("SIM-001"),
        UUID4::new(),
        UnixNanos::default(),
        UnixNanos::default(),
    );
    order.apply(OrderEventAny::Submitted(submitted)).unwrap();

    let result = create_reconciliation_rejected(&order, None, UnixNanos::from(1_000));
    assert!(result.is_some());

    if let OrderEventAny::Rejected(rejected) = result.unwrap() {
        assert_eq!(rejected.reason, "UNKNOWN");
    } else {
        panic!("Expected Rejected event");
    }
}

#[rstest]
fn test_create_reconciliation_rejected_no_account_id() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-001");

    // Order without account_id (not yet submitted)
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();

    let result = create_reconciliation_rejected(&order, Some("TEST"), UnixNanos::from(1_000));
    assert!(result.is_none());
}

#[rstest]
fn test_reconcile_order_report_accepted_uses_report_account_id_when_missing() {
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

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::from(1_000));

    let Some(OrderEventAny::Accepted(accepted)) = result else {
        panic!("Expected OrderAccepted, was {result:?}");
    };

    assert_eq!(accepted.account_id, report.account_id);
    assert_eq!(accepted.venue_order_id, venue_order_id);
    assert!(accepted.reconciliation);
}

#[rstest]
fn test_create_reconciliation_triggered_uses_report_ids_when_missing() {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-TRIG-001");
    let venue_order_id = VenueOrderId::from("V-TRIG-001");
    let order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .trigger_price(Price::from("0.99900"))
        .build();
    let report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::StopLimit,
        OrderStatus::Triggered,
        Quantity::from(100),
        Quantity::from(0),
    );

    let event = create_reconciliation_triggered(&order, &report, UnixNanos::from(1_000));

    let OrderEventAny::Triggered(triggered) = event else {
        panic!("Expected OrderTriggered, was {event:?}");
    };

    assert_eq!(triggered.venue_order_id, Some(venue_order_id));
    assert_eq!(triggered.account_id, Some(report.account_id));
    assert!(triggered.reconciliation);
}

#[rstest]
#[case::accepted(OrderType::Limit, OrderStatus::Accepted, "0", OrderStatus::Accepted)]
#[case::triggered(
    OrderType::StopLimit,
    OrderStatus::Triggered,
    "0",
    OrderStatus::Triggered
)]
#[case::partially_filled(
    OrderType::Limit,
    OrderStatus::PartiallyFilled,
    "40",
    OrderStatus::PartiallyFilled
)]
#[case::filled(OrderType::Limit, OrderStatus::Filled, "100", OrderStatus::Filled)]
#[case::canceled(OrderType::Limit, OrderStatus::Canceled, "0", OrderStatus::Canceled)]
#[case::expired(OrderType::Limit, OrderStatus::Expired, "0", OrderStatus::Expired)]
#[case::voided(OrderType::Limit, OrderStatus::Voided, "0", OrderStatus::Voided)]
#[case::rejected(OrderType::Limit, OrderStatus::Rejected, "0", OrderStatus::Rejected)]
fn test_generate_reconciliation_order_events_recovers_initialized_order(
    #[case] order_type: OrderType,
    #[case] report_status: OrderStatus,
    #[case] filled_qty: &str,
    #[case] expected_status: OrderStatus,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-INIT-REC");
    let venue_order_id = VenueOrderId::from("V-INIT-REC");
    let mut builder = OrderTestBuilder::new(order_type);
    builder
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"));

    if order_type == OrderType::StopLimit {
        builder.trigger_price(Price::from("0.99900"));
    }

    let mut order = builder.build();
    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        order_type,
        report_status,
        Quantity::from(100),
        Quantity::from(filled_qty),
    );
    report.price = order.price();
    report.trigger_price = order.trigger_price();

    if filled_qty != "0" {
        report.avg_px = Some(dec!(1.00000));
    }

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(2_000),
    );

    assert!(!events.is_empty());

    for event in events {
        order.apply(event).unwrap();
    }

    assert_eq!(order.status(), expected_status);
    assert_eq!(order.filled_qty(), Quantity::from(filled_qty));

    if report_status != OrderStatus::Rejected {
        assert_eq!(order.account_id(), Some(report.account_id));
        assert_eq!(order.venue_order_id(), Some(venue_order_id));
    }
}

#[rstest]
#[case::initialized(OrderStatus::Initialized)]
#[case::submitted(OrderStatus::Submitted)]
fn test_generate_reconciliation_order_events_ignores_pre_acceptance_statuses_for_initialized_order(
    #[case] report_status: OrderStatus,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-INIT-PRE");
    let venue_order_id = VenueOrderId::from("V-INIT-PRE");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        report_status,
        Quantity::from(200),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.05000"));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(2_000),
    );

    assert!(events.is_empty(), "expected no events, was {events:?}");
}

#[rstest]
#[case::canceled(OrderStatus::Canceled, "0")]
#[case::expired(OrderStatus::Expired, "0")]
#[case::partially_filled(OrderStatus::PartiallyFilled, "40")]
#[case::filled(OrderStatus::Filled, "100")]
fn test_generate_reconciliation_order_events_preserves_trigger_history_for_initialized_stop_limit(
    #[case] report_status: OrderStatus,
    #[case] filled_qty: &str,
) {
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-INIT-STOP-HIST");
    let venue_order_id = VenueOrderId::from("V-INIT-STOP-HIST");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .trigger_price(Price::from("0.99900"))
        .build();
    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::StopLimit,
        report_status,
        Quantity::from(100),
        Quantity::from(filled_qty),
    );
    report.price = order.price();
    report.trigger_price = order.trigger_price();
    report.ts_triggered = Some(UnixNanos::from(1_500));

    if filled_qty != "0" {
        report.avg_px = Some(dec!(1.00000));
    }

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(2_000),
    );

    assert_eq!(
        events.len(),
        3,
        "expected Accepted, Triggered, final; was {events:?}"
    );
    assert!(matches!(events[0], OrderEventAny::Accepted(_)));
    assert!(matches!(events[1], OrderEventAny::Triggered(_)));
    assert_eq!(events[1].ts_event(), UnixNanos::from(1_500));

    for event in events {
        order.apply(event).unwrap();
    }

    assert_eq!(order.status(), report_status);
    assert_eq!(order.is_triggered(), Some(true));
    assert_eq!(order.account_id(), Some(report.account_id));
    assert_eq!(order.venue_order_id(), Some(venue_order_id));
    assert_eq!(order.filled_qty(), Quantity::from(filled_qty));
}

#[rstest]
fn test_generate_reconciliation_order_events_preserves_pending_update_when_report_has_ts_triggered()
{
    let instrument = InstrumentAny::CurrencyPair(audusd_sim());
    let client_order_id = ClientOrderId::from("O-STOP-PEND-UPD");
    let venue_order_id = VenueOrderId::from("V-STOP-PEND-UPD");
    let account_id = AccountId::from("SIM-001");
    let mut order = OrderTestBuilder::new(OrderType::StopLimit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .trigger_price(Price::from("0.99900"))
        .build();

    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-STOP-1"),
        Quantity::from(40),
        Price::from("1.00000"),
    );
    let pending_update = OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
        order.trader_id(),
        order.strategy_id(),
        instrument.id(),
        client_order_id,
        Some(account_id),
        UUID4::new(),
        UnixNanos::from(1_800),
        UnixNanos::from(1_800),
        false,
        Some(venue_order_id),
        None,
        None,
    ));
    order.apply(pending_update).unwrap();
    assert_eq!(order.status(), OrderStatus::PendingUpdate);
    assert!(order.has_pending_update_command());

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::StopLimit,
        OrderStatus::PartiallyFilled,
        Quantity::from(100),
        Quantity::from(40),
    );
    report.price = Some(Price::from("1.00000"));
    report.trigger_price = Some(Price::from("0.99900"));
    report.ts_triggered = Some(UnixNanos::from(1_000));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::from(2_000),
    );

    assert!(events.is_empty(), "expected no events, was {events:?}");
    assert_eq!(order.status(), OrderStatus::PendingUpdate);
    assert!(order.has_pending_update_command());
}

#[rstest]
#[case::limit(OrderType::Limit, "20", "10")]
#[case::market_1(OrderType::Market, "0.00296487", "0.00296475")]
#[case::market_2(OrderType::Market, "0.00312500", "0.00312458")]
#[case::market_3(OrderType::Market, "0.00312353", "0.00312344")]
#[case::market_4(OrderType::Market, "0.00312426", "0.00312422")]
fn test_status_vs_qty_mismatch_emits_updated(
    #[case] order_type: OrderType,
    #[case] requested: &str,
    #[case] filled: &str,
) {
    let mut pair = currency_pair_btcusdt();
    pair.size_precision = 8;
    pair.size_increment = Quantity::from("0.00000001");
    let instrument = InstrumentAny::CurrencyPair(pair);

    // Matching fills require only a quantity correction, never another fill
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(order_type)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(requested))
        .price(Price::from("1.00000"))
        .build();

    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-001"),
        Quantity::from(filled),
        Price::from("1.00000"),
    );
    assert_eq!(order.status(), OrderStatus::PartiallyFilled);

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        order_type,
        OrderStatus::Filled,
        Quantity::from(filled),
        Quantity::from(filled),
    );
    report.price = order.price();

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());

    let event = result.expect("expected OrderUpdated for reduced-qty Filled report");
    let updated = match event.clone() {
        OrderEventAny::Updated(u) => u,
        other => panic!("expected OrderUpdated, was {other:?}"),
    };

    assert_eq!(updated.quantity, Quantity::from(filled));
    assert!(updated.reconciliation);

    order.apply(event).unwrap();
    assert_eq!(order.quantity(), Quantity::from(filled));
    assert_eq!(order.filled_qty(), Quantity::from(filled));
    assert_eq!(order.status(), OrderStatus::Filled);
    assert_eq!(order.leaves_qty(), Quantity::zero(8));
    assert_eq!(order.ts_closed(), Some(report.ts_last));
    assert_eq!(
        reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default()),
        None
    );
    let replayed = OrderAny::from_events(order.events().into_iter().cloned().collect()).unwrap();
    assert_eq!(replayed.status(), OrderStatus::Filled);
    assert_eq!(replayed.quantity(), Quantity::from(filled));
    assert_eq!(replayed.filled_qty(), Quantity::from(filled));
    assert_eq!(replayed.leaves_qty(), Quantity::zero(8));
}

#[rstest]
fn test_status_vs_qty_mismatch_no_qty_change_returns_none(instrument: InstrumentAny) {
    // Status differs between local PartiallyFilled and venue Filled with
    // matching filled_qty AND matching total quantity; without a quantity
    // change there is nothing safe to emit, so reconciliation must return
    // None (state is logged but no spurious events are produced).
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(20))
        .price(Price::from("1.00000"))
        .build();

    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-001"),
        Quantity::from(10),
        Price::from("1.00000"),
    );

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        Quantity::from(20),
        Quantity::from(10),
    );
    report.price = Some(Price::from("1.00000"));

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(result.is_none());
}

#[rstest]
fn test_reconcile_fill_report_overfill_after_partial_rejected(instrument: InstrumentAny) {
    // Previously unfilled order absorbs a partial fill and must then reject
    // a second fill that together with the partial would exceed its total
    // quantity; guards against reconciliation stacking fills past the
    // order's size when the venue redelivers stale events.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .build();

    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-001"),
        Quantity::from("60"),
        Price::from("1.00000"),
    );

    let fill_report = create_test_fill_report(
        instrument.id(),
        venue_order_id,
        TradeId::from("T-002"),
        Quantity::from("50"),
        Price::from("1.00000"),
    );

    let result = reconcile_fill_report(
        &order,
        &fill_report,
        &instrument,
        UnixNanos::from(3_000_000),
        false,
    );
    assert!(result.is_none(), "expected overfill rejection");
}

#[rstest]
fn test_should_reconciliation_update_rejects_shrink_below_filled(instrument: InstrumentAny) {
    // Venue must never downsize an order below what the engine has already
    // filled; should_reconciliation_update returns false to prevent emitting
    // an OrderUpdated that would violate filled_qty <= quantity.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(20))
        .price(Price::from("1.00000"))
        .build();

    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-001"),
        Quantity::from(15),
        Price::from("1.00000"),
    );

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Limit,
        OrderStatus::PartiallyFilled,
        Quantity::from(10),
        Quantity::from(15),
    );
    report.price = Some(Price::from("1.00000"));

    assert!(!should_reconciliation_update(&order, &report));
}

#[rstest]
fn test_reconcile_closed_order_within_tolerance_is_noop(instrument: InstrumentAny) {
    // Venue can redeliver a filled order with sub-precision jitter on
    // filled_qty after it closed locally; the mismatch is within single-unit
    // tolerance so reconciliation must not synthesize an inferred fill that
    // would overfill the already closed order.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("SIM-001");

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
        Quantity::from("10"),
        Price::from("1.00000"),
    );
    assert!(order.is_closed());

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        Quantity::from("10"),
        Quantity::from("10.000001"),
    );
    report.avg_px = Some(dec!(1.0));

    let result = reconcile_order_report(&order, &report, Some(&instrument), UnixNanos::default());
    assert!(
        result.is_none(),
        "closed order with sub-tolerance jitter must not emit a new fill",
    );
}

fn build_order_submitted(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    event_id: UUID4,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
) -> OrderSubmitted {
    OrderSubmittedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .event_id(event_id)
        .ts_event(ts_event)
        .ts_init(ts_init)
        .build()
}

fn build_order_accepted(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    account_id: AccountId,
    event_id: UUID4,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    reconciliation: bool,
) -> OrderAccepted {
    OrderAcceptedSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .venue_order_id(venue_order_id)
        .account_id(account_id)
        .event_id(event_id)
        .ts_event(ts_event)
        .ts_init(ts_init)
        .reconciliation(reconciliation)
        .build()
}
