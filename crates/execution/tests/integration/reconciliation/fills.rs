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
fn test_reconcile_fill_report_success(instrument: InstrumentAny) {
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .build();

    let fill_report = create_test_fill_report(
        instrument.id(),
        VenueOrderId::from("V-001"),
        TradeId::from("T-001"),
        Quantity::from("50"),
        Price::from("1.00000"),
    );

    let result = reconcile_fill_report(
        &order,
        &fill_report,
        &instrument,
        UnixNanos::from(2_000_000),
        false,
    );

    assert!(result.is_some());

    if let Some(OrderEventAny::Filled(filled)) = result {
        assert_eq!(filled.last_qty, Quantity::from("50"));
        assert_eq!(filled.last_px, Price::from("1.00000"));
        assert_eq!(filled.trade_id, TradeId::from("T-001"));
        assert!(filled.reconciliation);
    } else {
        panic!("Expected OrderFilled event");
    }
}

#[rstest]
fn test_reconcile_fill_report_duplicate_detected(instrument: InstrumentAny) {
    let mut order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .build();
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let trade_id = TradeId::from("T-001");
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        trade_id,
        Quantity::from("50"),
        Price::from("1.00000"),
    );
    let fill_report = create_test_fill_report(
        instrument.id(),
        venue_order_id,
        trade_id,
        Quantity::from("50"),
        Price::from("1.00000"),
    );

    let result = reconcile_fill_report(
        &order,
        &fill_report,
        &instrument,
        UnixNanos::from(2_000_000),
        false,
    );

    assert!(result.is_none());
}

#[rstest]
fn test_reconcile_fill_report_overfill_rejected(instrument: InstrumentAny) {
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .build();

    // Fill for 150 would overfill a 100 qty order
    let fill_report = create_test_fill_report(
        instrument.id(),
        VenueOrderId::from("V-001"),
        TradeId::from("T-001"),
        Quantity::from("150"),
        Price::from("1.00000"),
    );

    let result = reconcile_fill_report(
        &order,
        &fill_report,
        &instrument,
        UnixNanos::from(2_000_000),
        false, // Don't allow overfills
    );

    assert!(result.is_none());
}

#[rstest]
fn test_reconcile_fill_report_overfill_allowed(instrument: InstrumentAny) {
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .build();

    let fill_report = create_test_fill_report(
        instrument.id(),
        VenueOrderId::from("V-001"),
        TradeId::from("T-001"),
        Quantity::from("150"),
        Price::from("1.00000"),
    );

    let result = reconcile_fill_report(
        &order,
        &fill_report,
        &instrument,
        UnixNanos::from(2_000_000),
        true, // Allow overfills
    );

    // Should produce a fill event when overfills are allowed
    assert!(result.is_some());
}

#[rstest]
fn test_reconcile_fill_report_rejects_zero_quantity(instrument: InstrumentAny) {
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100"))
        .build();
    let report = create_test_fill_report(
        instrument.id(),
        VenueOrderId::from("V-ZERO"),
        TradeId::from("T-ZERO"),
        Quantity::zero(0),
        Price::from("1.00000"),
    );

    let event = reconcile_fill_report(
        &order,
        &report,
        &instrument,
        UnixNanos::from(2_000_000),
        false,
    );

    assert_eq!(event, None);
}
