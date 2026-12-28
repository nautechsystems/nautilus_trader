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

#![cfg(test)]
#![expect(clippy::too_many_arguments)]

use std::cmp::Ordering;

use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::{
        AvgPxReconciliation, LiquiditySide, OrderSide, OrderStatus, OrderType, PositionSide,
        TimeInForce, TrailingOffsetType,
    },
    events::{
        OrderAccepted, OrderEvent, OrderEventAny, OrderPendingCancel, OrderPendingUpdate,
        OrderSubmitted, OrderUpdated,
        order::spec::{
            OrderAcceptedSpec, OrderCanceledSpec, OrderFilledSpec, OrderInitializedSpec,
            OrderModifyRejectedSpec, OrderPendingCancelSpec, OrderPendingUpdateSpec,
            OrderRejectedSpec, OrderSubmittedSpec, OrderUpdatedSpec,
        },
    },
    identifiers::{
        AccountId, ClientId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId,
        TraderId, Venue, VenueOrderId,
    },
    instruments::{
        CryptoPerpetual, Instrument, InstrumentAny,
        stubs::{
            audusd_sim, binary_option, btcusd_bybit, crypto_perpetual_ethusdt,
            currency_pair_btcusdt, futures_spread_es,
        },
    },
    orders::{
        Order, OrderAny, OrderTestBuilder, RECONCILIATION_PRICE_UNKNOWN_TAG,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs, TestOrderStubs},
    },
    position::Position,
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{Currency, Money, Price, Quantity, fixed::FIXED_PRECISION},
};
use rstest::{fixture, rstest};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use ustr::Ustr;
use uuid::Uuid;

use super::{ids::*, orders::*, positions::*, types::*};

#[fixture]
pub(super) fn instrument() -> InstrumentAny {
    InstrumentAny::CurrencyPair(audusd_sim())
}

#[rstest]
#[case::off_tick(dec!(2.4564), "2.4564")]
#[case::instrument_precision(dec!(2), "2.00")]
#[case::trailing_zeros(dec!(2.4564000000000000000000000000), "2.4564")]
fn test_reconciliation_price_keeps_average_precision(
    #[case] value: Decimal,
    #[case] expected: Price,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

    let price = super::reconciliation_price(value, &instrument).unwrap();

    assert_eq!(price, expected);
    assert_eq!(price.precision, expected.precision);
}

#[rstest]
fn test_reconciliation_price_rounds_at_fixed_precision() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());

    let price =
        super::reconciliation_price(dec!(0.1234567890123456789012345678), &instrument).unwrap();

    let expected = if FIXED_PRECISION == 16 {
        dec!(0.1234567890123457)
    } else {
        dec!(0.123456789)
    };

    assert_eq!(price.as_decimal(), expected);
    assert_eq!(price.precision, FIXED_PRECISION);
}

#[rstest]
#[case(OrderType::Limit, OrderStatus::Canceled, "0", false, true)]
#[case(OrderType::Limit, OrderStatus::Rejected, "0", false, true)]
#[case(OrderType::Limit, OrderStatus::Expired, "0", false, true)]
#[case(OrderType::Limit, OrderStatus::Accepted, "0", false, false)]
#[case(OrderType::Limit, OrderStatus::Filled, "0", false, false)]
#[case(OrderType::Limit, OrderStatus::Denied, "0", false, false)]
#[case(OrderType::Limit, OrderStatus::Voided, "0", false, false)]
#[case(OrderType::Limit, OrderStatus::Canceled, "1", false, false)]
#[case(OrderType::Limit, OrderStatus::Canceled, "0", true, false)]
#[case(OrderType::Market, OrderStatus::Canceled, "0", false, false)]
#[case(OrderType::StopLimit, OrderStatus::Canceled, "0", false, false)]
fn test_initialize_external_order_price(
    #[case] order_type: OrderType,
    #[case] status: OrderStatus,
    #[case] filled_qty: &str,
    #[case] has_fills: bool,
    #[case] expected_fallback: bool,
) {
    let mut initialized = OrderInitializedSpec::builder()
        .order_type(order_type)
        .reconciliation(true)
        .tags(vec![Ustr::from("EXTERNAL")])
        .build();
    let mut report = make_test_report(initialized.instrument_id, order_type, status, "10", false);
    report.price = None;
    report.filled_qty = Quantity::from(filled_qty);

    initialize_external_order_price(&mut initialized, &report, has_fills);

    let expected_price = expected_fallback.then(|| Price::zero(0));
    let mut expected_tags = vec![Ustr::from("EXTERNAL")];
    if expected_fallback {
        expected_tags.push(Ustr::from(RECONCILIATION_PRICE_UNKNOWN_TAG));
    }

    assert_eq!(initialized.price, expected_price);
    assert_eq!(initialized.tags, Some(expected_tags));
    assert_eq!(report.price, None);
}

#[rstest]
fn test_initialize_external_order_price_preserves_supplied_price() {
    let mut initialized = OrderInitializedSpec::builder()
        .order_type(OrderType::Limit)
        .price(Price::from("1.3"))
        .reconciliation(true)
        .build();
    let mut report = make_test_report(
        initialized.instrument_id,
        OrderType::Limit,
        OrderStatus::Canceled,
        "10",
        false,
    );
    report.price = None;
    report.filled_qty = Quantity::zero(0);

    initialize_external_order_price(&mut initialized, &report, false);

    assert_eq!(initialized.price, Some(Price::from("1.3")));
    assert_eq!(initialized.tags, None);
}

#[rstest]
#[case(None, None, None)]
#[case(None, Some(Price::zero(0)), None)]
#[case(Some(dec!(0)), None, Some(Price::zero(2)))]
#[case(Some(dec!(123.45)), None, Some(Price::from("123.45")))]
#[case(None, Some(Price::from("111.11")), Some(Price::from("111.11")))]
fn test_inferred_fill_price_excludes_placeholder(
    #[case] avg_px: Option<Decimal>,
    #[case] price: Option<Price>,
    #[case] expected: Option<Price>,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .quantity(Quantity::from("10"))
        .price(Price::zero(0))
        .tags(vec![Ustr::from(RECONCILIATION_PRICE_UNKNOWN_TAG)])
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10",
        false,
    );
    report.avg_px = avg_px;
    report.price = price;

    let actual = inferred_fill_price_and_liquidity(&order, &report, &instrument);
    let incremental = incremental_inferred_fill_price_and_liquidity(&order, &report, &instrument);

    assert_eq!(actual.map(|(price, _)| price), expected);
    assert_eq!(incremental.map(|(price, _)| price), expected);
}

#[rstest]
fn test_missing_terminal_report_price_preserves_cached_limit() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .quantity(Quantity::from(10))
        .price(Price::from("1.3"))
        .build();
    let order = TestOrderStubs::make_accepted_order(&order);
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Canceled,
        "0",
        false,
    );
    report.client_order_id = Some(order.client_order_id());
    report.venue_order_id = order.venue_order_id().unwrap();
    report.quantity = order.quantity();
    report.price = None;
    report.avg_px = None;

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    let after = apply_events(&order, &events);

    assert_eq!(after.status(), OrderStatus::Canceled);
    assert_eq!(after.price(), Some(Price::from("1.3")));
    assert_eq!(after.tags(), None);
    assert_eq!(after.filled_qty(), Quantity::zero(0));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, OrderEventAny::Updated(_)))
    );
}

#[rstest]
#[case(OrderStatus::Canceled)]
#[case(OrderStatus::Rejected)]
#[case(OrderStatus::Expired)]
fn test_unknown_terminal_limit_ignores_reported_price(#[case] status: OrderStatus) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .quantity(Quantity::from(10))
        .price(Price::zero(0))
        .tags(vec![Ustr::from(RECONCILIATION_PRICE_UNKNOWN_TAG)])
        .build();
    let mut report = make_test_report(instrument.id(), OrderType::Limit, status, "0", false);
    report.client_order_id = Some(order.client_order_id());
    report.quantity = order.quantity();
    report.price = None;
    let events = generate_external_order_status_events(
        &order,
        &report,
        &report.account_id,
        &instrument,
        UnixNanos::default(),
    );
    let order = apply_events(&order, &events);
    report.price = Some(Price::from("1.3"));

    let events = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    assert!(events.is_empty());
}

#[rstest]
#[case(Price::zero(0))]
#[case(Price::from("1.3"))]
fn test_quantity_update_preserves_unknown_price_evidence(#[case] reported_price: Price) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .quantity(Quantity::from(10))
        .price(Price::zero(0))
        .tags(vec![Ustr::from(RECONCILIATION_PRICE_UNKNOWN_TAG)])
        .build();
    let mut order = TestOrderStubs::make_accepted_order(&order);
    let canceled =
        TestOrderEventStubs::canceled(&order, order.account_id().unwrap(), order.venue_order_id());
    order.apply(canceled).unwrap();
    let mut report = order.to_order_status_report(None).unwrap();
    report.quantity = Quantity::from(20);
    report.price = Some(reported_price);

    let updated = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    let mut order = apply_events(&order, &updated);
    let tags_after_update = order.tags().map(<[Ustr]>::to_vec);
    report.price = None;
    report.filled_qty = Quantity::from(1);
    let inferred = generate_reconciliation_order_events(
        &order,
        &report,
        Some(&instrument),
        UnixNanos::default(),
    );
    let fill = OrderFilledTestBuilder::new(&order, &instrument)
        .last_qty(Quantity::from(1))
        .last_px(Price::from("1.5"))
        .build();
    order.apply(fill).unwrap();
    let replayed = OrderAny::from_events(order.events().into_iter().cloned().collect()).unwrap();

    assert_eq!(updated.len(), 1);

    let OrderEventAny::Updated(event) = &updated[0] else {
        panic!("expected quantity update")
    };

    assert_eq!(event.price, None);
    assert_eq!(
        tags_after_update,
        Some(vec![Ustr::from(RECONCILIATION_PRICE_UNKNOWN_TAG)])
    );
    assert_eq!(
        inferred
            .iter()
            .filter(|event| matches!(event, OrderEventAny::Filled(_)))
            .count(),
        0
    );
    assert_eq!(order.quantity(), Quantity::from(20));
    assert_eq!(order.price(), Some(Price::zero(0)));
    assert_eq!(order.filled_qty(), Quantity::from(1));
    assert_eq!(order.avg_px(), Some(dec!(1.5)));
    assert_eq!(order.slippage(), None);
    assert_eq!(replayed.tags(), order.tags());
    assert_eq!(replayed.avg_px(), order.avg_px());
    assert_eq!(replayed.slippage(), None);
}

fn create_test_venue_order_id(value: &str) -> VenueOrderId {
    VenueOrderId::new(value)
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

fn build_order_pending_cancel(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    event_id: UUID4,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    reconciliation: bool,
    venue_order_id: Option<VenueOrderId>,
) -> OrderPendingCancel {
    OrderPendingCancelSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .event_id(event_id)
        .ts_event(ts_event)
        .ts_init(ts_init)
        .reconciliation(reconciliation)
        .maybe_venue_order_id(venue_order_id)
        .build()
}

fn build_order_pending_update(
    trader_id: TraderId,
    strategy_id: StrategyId,
    instrument_id: InstrumentId,
    client_order_id: ClientOrderId,
    account_id: AccountId,
    event_id: UUID4,
    ts_event: UnixNanos,
    ts_init: UnixNanos,
    reconciliation: bool,
    venue_order_id: Option<VenueOrderId>,
) -> OrderPendingUpdate {
    OrderPendingUpdateSpec::builder()
        .trader_id(trader_id)
        .strategy_id(strategy_id)
        .instrument_id(instrument_id)
        .client_order_id(client_order_id)
        .account_id(account_id)
        .event_id(event_id)
        .ts_event(ts_event)
        .ts_init(ts_init)
        .reconciliation(reconciliation)
        .maybe_venue_order_id(venue_order_id)
        .build()
}

pub(super) fn submit_accept(
    order: &mut OrderAny,
    account_id: AccountId,
    venue_order_id: VenueOrderId,
) {
    let submitted = TestOrderEventStubs::submitted(order, account_id);
    order.apply(submitted).unwrap();
    let accepted = TestOrderEventStubs::accepted(order, account_id, venue_order_id);
    order.apply(accepted).unwrap();
}

pub(super) fn apply_fill(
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

fn build_order_with_pending_command(
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    account_id: AccountId,
    pending_status: OrderStatus,
) -> OrderAny {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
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
        _ => panic!("unsupported pending command status {pending_status}"),
    };
    order.apply(pending).unwrap();
    order
}

// Builds an accepted order whose cache has been promoted from old_venue_order_id
// to new_venue_order_id through a confirmed cancel-replace modify, so its
// venue_order_ids history holds both legs and the current leg is the new one.
fn build_order_promoted_to_new_leg(
    instrument: &InstrumentAny,
    client_order_id: ClientOrderId,
    old_venue_order_id: VenueOrderId,
    new_venue_order_id: VenueOrderId,
    account_id: AccountId,
) -> OrderAny {
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(client_order_id)
        .side(OrderSide::Buy)
        .quantity(Quantity::from(100))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, old_venue_order_id);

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
        Some(old_venue_order_id),
    );
    order
        .apply(OrderEventAny::PendingUpdate(pending_update))
        .unwrap();

    let updated = OrderUpdatedSpec::builder()
        .trader_id(order.trader_id())
        .strategy_id(order.strategy_id())
        .instrument_id(order.instrument_id())
        .client_order_id(order.client_order_id())
        .quantity(Quantity::from(100))
        .maybe_venue_order_id(Some(new_venue_order_id))
        .maybe_account_id(Some(account_id))
        .build();
    order.apply(OrderEventAny::Updated(updated)).unwrap();

    order
}

#[rstest]
fn test_fill_snapshot_direction() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let buy_fill = FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000);
    assert_eq!(buy_fill.direction(), 1);

    let sell_fill = FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 2000);
    assert_eq!(sell_fill.direction(), -1);
}

#[rstest]
fn test_simulate_position_accumulate_long() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), dec!(102), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(15));
    assert_eq!(value, dec!(1510)); // 10*100 + 5*102
}

#[rstest]
#[case::long(OrderSide::Buy, dec!(2))]
#[case::short(OrderSide::Sell, dec!(-2))]
fn test_simulate_position_inverse_averages_by_base_value(
    #[case] side: OrderSide,
    #[case] expected_qty: Decimal,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, side, dec!(1), dec!(15000), 1000),
        FillSnapshot::new(venue_order_id, side, dec!(1), dec!(10000), 2000),
    ];

    let (qty, value) = simulate_position(&fills, true);
    assert_eq!(qty, expected_qty);
    assert_eq!(value, dec!(24000)); // 2 at the harmonic mean 12000
}

#[rstest]
fn test_simulate_position_close_and_flip() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(102), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(-5)); // Flipped from +10 to -5
    assert_eq!(value, dec!(510)); // Remaining 5 @ 102
}

#[rstest]
fn test_simulate_position_partial_close() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(102), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(5));
    assert_eq!(value, dec!(500)); // Reduced proportionally: 1000 * (1 - 5/10) = 500

    // Verify average price is maintained
    let avg_px = value / qty;
    assert_eq!(avg_px, dec!(100));
}

#[rstest]
fn test_simulate_position_multiple_partial_closes() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(10.0), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(25), dec!(11.0), 2000), // Close 25%
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(25), dec!(12.0), 3000), // Close another 25%
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(50));
    // After first close: value = 1000 * (1 - 25/100) = 1000 * 0.75 = 750
    // After second close: value = 750 * (1 - 25/75) = 750 * (50/75) = 500
    // Due to decimal precision, we check it's close to 500
    assert!((value - dec!(500)).abs() < dec!(0.01));

    // Verify average price is maintained at 10.0
    let avg_px = value / qty;
    assert!((avg_px - dec!(10.0)).abs() < dec!(0.01));
}

#[rstest]
fn test_simulate_position_short_partial_close() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), dec!(98), 2000), // Partial close
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(-5));
    assert_eq!(value, dec!(500)); // Reduced proportionally: 1000 * (1 - 5/10) = 500

    // Verify average price is maintained
    let avg_px = value / qty.abs();
    assert_eq!(avg_px, dec!(100));
}

pub(super) fn zero_crossing_timestamps(fills: &[FillSnapshot]) -> Vec<u64> {
    detect_zero_crossings(fills)
        .map(|(index, _)| fills[index].ts_event)
        .collect()
}

#[rstest]
fn test_detect_zero_crossings() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(102), 2000), // Close to zero
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), dec!(103), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(104), 4000), // Close to zero again
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 2);
    assert_eq!(crossings[0], 2000);
    assert_eq!(crossings[1], 4000);
}

pub(super) fn venue_position_snapshot(
    signed_qty: Decimal,
    avg_px: Decimal,
) -> VenuePositionSnapshot {
    let side = match signed_qty.cmp(&Decimal::ZERO) {
        Ordering::Greater => PositionSide::Long,
        Ordering::Less => PositionSide::Short,
        Ordering::Equal => PositionSide::Flat,
    };

    VenuePositionSnapshot {
        side,
        qty: signed_qty.abs(),
        avg_px,
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    }
}

#[rstest]
fn test_check_position_match_exact() {
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(100)),
        dec!(0.0001),
    );
    assert!(result);
}

#[rstest]
fn test_check_position_match_within_tolerance() {
    // Simulated avg px = 1000/10 = 100, venue = 100.005
    // Relative diff = 0.005 / 100.005 = 0.00004999 < 0.0001
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(100.005)),
        dec!(0.0001),
    );
    assert!(result);
}

#[rstest]
fn test_check_position_match_qty_mismatch() {
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(11), dec!(100)),
        dec!(0.0001),
    );
    assert!(!result);
}

#[rstest]
fn test_check_position_match_negative_venue_avg_px() {
    // Simulated avg px = -1000/10 = -100, venue = -100.005: within tolerance
    assert!(check_position_match(
        dec!(10),
        dec!(-1000),
        &venue_position_snapshot(dec!(10), dec!(-100.005)),
        dec!(0.0001)
    ));
    // Simulated avg px = -100, venue = -110: ~9% divergence must not match
    // without an absolute denominator, since the negative ratio always passes the tolerance.
    assert!(!check_position_match(
        dec!(10),
        dec!(-1000),
        &venue_position_snapshot(dec!(10), dec!(-110)),
        dec!(0.0001)
    ));
}

#[rstest]
fn test_check_position_match_both_flat() {
    let result = check_position_match(
        dec!(0),
        dec!(0),
        &venue_position_snapshot(dec!(0), dec!(0)),
        dec!(0.0001),
    );
    assert!(result);
}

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
#[case::match_compares_price(AvgPxReconciliation::Match, dec!(1), false)]
#[case::opening_only_ignores_price(AvgPxReconciliation::OpeningOnly, dec!(1), true)]
#[case::opening_only_checks_qty(AvgPxReconciliation::OpeningOnly, dec!(2), false)]
fn test_check_position_match_avg_px_reconciliation(
    #[case] avg_px_reconciliation: AvgPxReconciliation,
    #[case] venue_qty: Decimal,
    #[case] expected: bool,
) {
    let venue_position = VenuePositionSnapshot {
        avg_px_reconciliation,
        ..venue_position_snapshot(venue_qty, dec!(60000))
    };

    assert_eq!(
        check_position_match(dec!(1), dec!(55000), &venue_position, dec!(0.0001)),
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
#[case::match_replaces_lifecycle(AvgPxReconciliation::Match)]
#[case::opening_only_keeps_fills(AvgPxReconciliation::OpeningOnly)]
fn test_adjust_fills_price_only_mismatch_after_flat_crossing(
    #[case] avg_px_reconciliation: AvgPxReconciliation,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(1), dec!(40000), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(1), dec!(45000), 2000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(1), dec!(50000), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(1), dec!(60000), 4000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(1), dec!(65000), 5000),
    ];

    let venue_position = VenuePositionSnapshot {
        avg_px_reconciliation,
        ..venue_position_snapshot(dec!(1), dec!(60000))
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    let expected = match avg_px_reconciliation {
        AvgPxReconciliation::Match => FillAdjustmentResult::ReplaceCurrentLifecycle {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(1),
                dec!(60000),
                2999,
            ),
        },
        AvgPxReconciliation::OpeningOnly => FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts: 2000,
            current_lifecycle_fills: fills[2..].to_vec(),
        },
    };

    assert_eq!(result, expected);
}

#[rstest]
#[case::marked_keeps_window_average(Some(4), dec!(0.56))]
#[case::unmarked_solves_weighted_average(None, dec!(0.0599))]
fn test_adjust_fills_partial_window_synthetic_opening_with_venue_precision(
    #[case] avg_px_precision: Option<u8>,
    #[case] expected_px: Decimal,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(100),
        dec!(0.56),
        2000,
    )];

    let venue_position = VenuePositionSnapshot {
        avg_px_precision,
        ..venue_position_snapshot(dec!(100.02), dec!(0.5599))
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    assert_eq!(
        result,
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(0.02),
                expected_px,
                1999,
            ),
            existing_fills: fills,
        }
    );
}

#[rstest]
#[case::match_solves_weighted_average(AvgPxReconciliation::Match, dec!(60000))]
#[case::opening_only_uses_reported_average(AvgPxReconciliation::OpeningOnly, dec!(70000))]
fn test_adjust_fills_partial_window_synthetic_opening_price(
    #[case] avg_px_reconciliation: AvgPxReconciliation,
    #[case] expected_px: Decimal,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(1),
        dec!(80000),
        2000,
    )];

    let venue_position = VenuePositionSnapshot {
        avg_px_reconciliation,
        ..venue_position_snapshot(dec!(2), dec!(70000))
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    assert_eq!(
        result,
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(1),
                expected_px,
                1999,
            ),
            existing_fills: fills,
        }
    );
}

#[rstest]
fn test_adjust_fills_partial_window_inverse_synthetic_opening_price() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(1),
        dec!(15000),
        2000,
    )];
    let venue_position = venue_position_snapshot(dec!(2), dec!(12000));

    let result = adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), true, None);

    assert_eq!(
        result,
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(1),
                dec!(10000),
                1999,
            ),
            existing_fills: fills,
        }
    );
}

#[rstest]
fn test_adjust_inverse_partial_window_keeps_precision_marked_average() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(100),
        dec!(50000.50),
        2000,
    )];

    let venue = VenuePositionSnapshot {
        avg_px_precision: Some(0),
        ..venue_position_snapshot(dec!(101), dec!(50001))
    };

    let result = adjust_fills_for_partial_window(&fills, &venue, dec!(0.0001), true, None);

    assert_eq!(
        result,
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill: FillSnapshot::new(
                venue_order_id,
                OrderSide::Buy,
                dec!(1),
                dec!(50000.50),
                1999,
            ),
            existing_fills: fills,
        }
    );
}

#[rstest]
fn test_adjust_inverse_partial_window_reprices_when_window_average_misses() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    let fills = [
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(50000), 2000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(50), dec!(55000), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(50), dec!(60000), 4000),
    ];

    let venue = VenuePositionSnapshot {
        avg_px_precision: Some(0),
        ..venue_position_snapshot(dec!(150), dec!(54545))
    };

    let result = adjust_fills_for_partial_window(&fills, &venue, dec!(0.0001), true, None);

    let FillAdjustmentResult::AddSyntheticOpening {
        synthetic_fill,
        existing_fills,
    } = result
    else {
        panic!("expected a synthetic opening, was {result:?}");
    };

    assert_eq!(synthetic_fill.qty, dec!(50));
    assert_eq!(synthetic_fill.px.round_dp(2), dec!(57140.61));
    assert_eq!(existing_fills, fills);
    let replay = std::iter::once(&synthetic_fill).chain(&fills);
    let (qty, value) = simulate_position(replay, true);
    assert!(check_position_match(qty, value, &venue, dec!(0.0001)));
}

#[rstest]
#[case::reachable(dec!(12000), Some(dec!(20000)))]
#[case::unreachable(dec!(18000), None)]
fn test_adjust_fills_partial_window_inverse_opening_before_reduction(
    #[case] venue_avg_px: Decimal,
    #[case] expected_px: Option<Decimal>,
) {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    let fills = [
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(10000), 2000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(15000), 3000),
    ];

    let venue_position = venue_position_snapshot(dec!(10), venue_avg_px);

    let result = adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), true, None);

    if let Some(expected_px) = expected_px {
        let FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill,
            existing_fills,
        } = result
        else {
            panic!("expected a synthetic opening, was {result:?}");
        };

        assert_eq!(
            synthetic_fill,
            FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), expected_px, 1999)
        );
        assert_eq!(existing_fills, fills);
        let replay = [synthetic_fill, fills[0].clone(), fills[1].clone()];
        let (qty, value) = simulate_position(&replay, true);
        assert_eq!(qty, dec!(10));
        assert!(check_position_match(
            qty,
            value,
            &venue_position,
            dec!(0.0001)
        ));
    } else {
        assert_eq!(result, FillAdjustmentResult::NoAdjustment);
    }
}

#[rstest]
fn test_adjust_fills_unpriceable_synthetic_opening_keeps_fills() {
    let fills = vec![FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1),
        dec!(80000),
        2000,
    )];
    let venue_position = venue_position_snapshot(dec!(2), dec!(10000));

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    assert_eq!(result, FillAdjustmentResult::NoAdjustment);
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
fn test_reconciliation_price_flip_simulation_compatibility() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Start with long position: 100 @ 1.20
    // Target: -100 @ 1.25
    // Calculate reconciliation price
    let recon_px = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(1.20)),
        dec!(-100),
        Some(dec!(1.25)),
        AvgPxReconciliation::Match,
        None,
        false,
    )
    .expect("reconciliation price");

    assert_eq!(recon_px, dec!(1.25));

    // Simulate the flip with reconciliation fill (sell 200 to go from +100 to -100)
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(1.20), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(200), recon_px, 2000),
    ];

    let (final_qty, final_value) = simulate_position(&fills, false);
    assert_eq!(final_qty, dec!(-100));
    let final_avg = final_value / final_qty.abs();
    assert_eq!(final_avg, dec!(1.25), "Final average should match target");
}

#[rstest]
fn test_reconciliation_price_accumulation_simulation_compatibility() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Start with long position: 100 @ 1.20
    // Target: 200 @ 1.22
    let recon_px = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(1.20)),
        dec!(200),
        Some(dec!(1.22)),
        AvgPxReconciliation::Match,
        None,
        false,
    )
    .expect("reconciliation price");

    // Simulate accumulation with reconciliation fill
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(1.20), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), recon_px, 2000),
    ];

    let (final_qty, final_value) = simulate_position(&fills, false);
    assert_eq!(final_qty, dec!(200));
    let final_avg = final_value / final_qty.abs();
    assert_eq!(final_avg, dec!(1.22), "Final average should match target");
}

#[rstest]
#[case::long(OrderSide::Buy, dec!(1), dec!(2))]
#[case::short(OrderSide::Sell, dec!(-1), dec!(-2))]
fn test_reconciliation_price_inverse_accumulation_matches_position(
    #[case] side: OrderSide,
    #[case] current_qty: Decimal,
    #[case] target_qty: Decimal,
) {
    let instrument = InstrumentAny::CryptoPerpetual(btcusd_bybit());
    let recon_px = calculate_reconciliation_price(
        current_qty,
        Some(dec!(15000)),
        target_qty,
        Some(dec!(12000)),
        AvgPxReconciliation::Match,
        None,
        true,
    )
    .expect("reconciliation price");

    let fill = |trade_id: &str, px: Decimal| {
        OrderFilledSpec::builder()
            .instrument_id(instrument.id())
            .position_id(PositionId::from("P-1"))
            .trade_id(TradeId::from(trade_id))
            .event_id(UUID4::new())
            .order_side(side)
            .last_qty(Quantity::from(1))
            .last_px(Price::from_decimal_dp(px, instrument.price_precision()).unwrap())
            .build()
    };

    let mut position = Position::new(&instrument, fill("T-1", dec!(15000)));
    position.apply(&fill("T-2", recon_px));
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, side, dec!(1), dec!(15000), 1000),
        FillSnapshot::new(venue_order_id, side, dec!(1), recon_px, 2000),
    ];
    let (qty, value) = simulate_position(&fills, true);

    assert_eq!(recon_px, dec!(10000));
    assert_eq!(position.avg_px_open, dec!(12000));
    assert_eq!(qty, target_qty);
    assert_eq!(value / qty.abs(), dec!(12000));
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
fn test_simulate_position_accumulate_short() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(98), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(-15));
    assert_eq!(value, dec!(1490)); // 10*100 + 5*98
}

#[rstest]
fn test_simulate_position_short_to_long_flip() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(15), dec!(102), 2000),
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(5)); // Flipped from -10 to +5
    assert_eq!(value, dec!(510)); // Remaining 5 @ 102
}

#[rstest]
fn test_simulate_position_multiple_flips() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(105), 2000), // Flip to -5
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(110), 3000),  // Flip to +5
    ];

    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(5)); // Final position: +5
    assert_eq!(value, dec!(550)); // 5 @ 110
}

#[rstest]
fn test_simulate_position_empty_fills() {
    let fills: Vec<FillSnapshot> = vec![];
    let (qty, value) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(0));
    assert_eq!(value, dec!(0));
}

#[rstest]
fn test_detect_zero_crossings_no_crossings() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(5), dec!(102), 2000),
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 0);
}

#[rstest]
fn test_detect_zero_crossings_single_crossing() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(102), 2000), // Close to zero
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 1);
    assert_eq!(crossings[0], 2000);
}

#[rstest]
fn test_detect_zero_crossings_empty_fills() {
    let fills: Vec<FillSnapshot> = vec![];
    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 0);
}

#[rstest]
fn test_detect_zero_crossings_long_to_short_flip() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Buy 10, then Sell 15 -> flip from +10 to -5
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(102), 2000), // Flip
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 1);
    assert_eq!(crossings[0], 2000); // Detected the flip
}

#[rstest]
fn test_detect_zero_crossings_short_to_long_flip() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Sell 10, then Buy 20 -> flip from -10 to +10
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(102), 2000), // Flip
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 1);
    assert_eq!(crossings[0], 2000);
}

#[rstest]
fn test_detect_zero_crossings_multiple_flips() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(102), 2000), // Land on zero
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(5), dec!(103), 3000),  // Go short
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(15), dec!(104), 4000), // Flip to long
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 2);
    assert_eq!(crossings[0], 2000); // First zero-crossing (land on zero)
    assert_eq!(crossings[1], 4000); // Second zero-crossing (flip)
}

#[rstest]
fn test_check_position_match_outside_tolerance() {
    // Simulated avg px = 1000/10 = 100, venue = 101
    // Relative diff = 1 / 101 = 0.0099 > 0.0001
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(101)),
        dec!(0.0001),
    );
    assert!(!result);
}

#[rstest]
fn test_check_position_match_edge_of_tolerance() {
    // Simulated avg px = 1000/10 = 100, venue = 100.01
    // Relative diff = 0.01 / 100.01 = 0.00009999 < 0.0001
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(100.01)),
        dec!(0.0001),
    );
    assert!(result);
}

#[rstest]
fn test_check_position_match_zero_venue_avg_px() {
    let result = check_position_match(
        dec!(10),
        dec!(1000),
        &venue_position_snapshot(dec!(10), dec!(0)),
        dec!(0.0001),
    );
    assert!(!result); // Should fail because relative diff calculation with zero denominator
}

#[rstest]
fn test_adjust_fills_no_fills() {
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.02),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result = adjust_fills_for_partial_window(&[], &venue_position, dec!(0.0001), false, None);
    assert!(matches!(result, FillAdjustmentResult::NoAdjustment));
}

#[rstest]
fn test_adjust_fills_flat_position() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(0.01),
        dec!(4100.00),
        1000,
    )];
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0),
        avg_px: dec!(0),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);
    assert!(matches!(result, FillAdjustmentResult::NoAdjustment));
}

#[rstest]
fn test_adjust_fills_complete_lifecycle_no_adjustment() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");
    let fills = vec![
        FillSnapshot::new(
            venue_order_id,
            OrderSide::Buy,
            dec!(0.01),
            dec!(4100.00),
            1000,
        ),
        FillSnapshot::new(
            venue_order_id2,
            OrderSide::Buy,
            dec!(0.01),
            dec!(4100.00),
            2000,
        ),
    ];
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.02),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);
    assert!(matches!(result, FillAdjustmentResult::NoAdjustment));
}

#[rstest]
fn test_adjust_fills_incomplete_lifecycle_adds_synthetic() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Window only sees +0.02 @ 4200, but venue has 0.04 @ 4100
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(0.02),
        dec!(4200.00),
        2000,
    )];
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.04),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    match result {
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill,
            existing_fills,
        } => {
            assert_eq!(synthetic_fill.side, OrderSide::Buy);
            assert_eq!(synthetic_fill.qty, dec!(0.02)); // Missing 0.02
            assert_eq!(existing_fills.len(), 1);
        }
        _ => panic!("Expected AddSyntheticOpening"),
    }
}

#[rstest]
fn test_adjust_fills_with_zero_crossings() {
    let venue_order_id1 = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");
    let venue_order_id3 = create_test_venue_order_id("ORDER3");

    // Lifecycle 1: LONG 0.02 -> FLAT (zero-crossing at 2000)
    // Lifecycle 2: LONG 0.03 (current)
    let fills = vec![
        FillSnapshot::new(
            venue_order_id1,
            OrderSide::Buy,
            dec!(0.02),
            dec!(4100.00),
            1000,
        ),
        FillSnapshot::new(
            venue_order_id2,
            OrderSide::Sell,
            dec!(0.02),
            dec!(4150.00),
            2000,
        ), // Zero-crossing
        FillSnapshot::new(
            venue_order_id3,
            OrderSide::Buy,
            dec!(0.03),
            dec!(4200.00),
            3000,
        ), // Current lifecycle
    ];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.03),
        avg_px: dec!(4200.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should filter to current lifecycle only
    match result {
        FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts,
            current_lifecycle_fills,
        } => {
            assert_eq!(last_zero_crossing_ts, 2000);
            assert_eq!(current_lifecycle_fills.len(), 1);
            assert_eq!(current_lifecycle_fills[0].venue_order_id, venue_order_id3);
        }
        _ => panic!("Expected FilterToCurrentLifecycle, was {result:?}"),
    }
}

#[rstest]
fn test_adjust_fills_multiple_zero_crossings_mismatch() {
    let venue_order_id1 = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");
    let _venue_order_id3 = create_test_venue_order_id("ORDER3");
    let venue_order_id4 = create_test_venue_order_id("ORDER4");
    let venue_order_id5 = create_test_venue_order_id("ORDER5");

    // Lifecycle 1: LONG 0.05 -> FLAT
    // Lifecycle 2: Current fills produce 0.10 @ 4050, but venue has 0.05 @ 4142.04
    let fills = vec![
        FillSnapshot::new(
            venue_order_id1,
            OrderSide::Buy,
            dec!(0.05),
            dec!(4000.00),
            1000,
        ),
        FillSnapshot::new(
            venue_order_id2,
            OrderSide::Sell,
            dec!(0.05),
            dec!(4050.00),
            2000,
        ), // Zero-crossing
        FillSnapshot::new(
            venue_order_id4,
            OrderSide::Buy,
            dec!(0.05),
            dec!(4000.00),
            3000,
        ), // Current lifecycle
        FillSnapshot::new(
            venue_order_id5,
            OrderSide::Buy,
            dec!(0.05),
            dec!(4100.00),
            4000,
        ), // Current lifecycle
    ];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.05),
        avg_px: dec!(4142.04),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should replace current lifecycle with synthetic
    match result {
        FillAdjustmentResult::ReplaceCurrentLifecycle { synthetic_fill } => {
            assert_eq!(synthetic_fill.qty, dec!(0.05));
            assert_eq!(synthetic_fill.px, dec!(4142.04));
            assert_eq!(synthetic_fill.side, OrderSide::Buy);
            assert_eq!(synthetic_fill.venue_order_id, venue_order_id4);
        }
        _ => panic!("Expected ReplaceCurrentLifecycle, was {result:?}"),
    }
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
fn test_adjust_fills_short_position() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Window only sees SELL 0.02 @ 4120, but venue has -0.05 @ 4100
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Sell,
        dec!(0.02),
        dec!(4120.00),
        1000,
    )];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Short,
        qty: dec!(0.05),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should add synthetic opening SHORT fill
    match result {
        FillAdjustmentResult::AddSyntheticOpening {
            synthetic_fill,
            existing_fills,
        } => {
            assert_eq!(synthetic_fill.side, OrderSide::Sell);
            assert_eq!(synthetic_fill.qty, dec!(0.03)); // Missing 0.03
            assert_eq!(existing_fills.len(), 1);
        }
        _ => panic!("Expected AddSyntheticOpening, was {result:?}"),
    }
}

#[rstest]
fn test_adjust_fills_timestamp_underflow_protection() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // First fill at timestamp 0 - saturating_sub should prevent underflow
    let fills = vec![FillSnapshot::new(
        venue_order_id,
        OrderSide::Buy,
        dec!(0.01),
        dec!(4100.00),
        0,
    )];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(0.02),
        avg_px: dec!(4100.00),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should add synthetic fill with timestamp 0 (not u64::MAX)
    match result {
        FillAdjustmentResult::AddSyntheticOpening { synthetic_fill, .. } => {
            assert_eq!(synthetic_fill.ts_event, 0); // saturating_sub(1) from 0 = 0
        }
        _ => panic!("Expected AddSyntheticOpening, was {result:?}"),
    }
}

#[rstest]
fn test_adjust_fills_with_flip_scenario() {
    let venue_order_id1 = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");

    // Long 10 @ 100, then Sell 20 @ 105 -> flip to Short 10 @ 105
    let fills = vec![
        FillSnapshot::new(venue_order_id1, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id2, OrderSide::Sell, dec!(20), dec!(105), 2000), // Flip
    ];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Short,
        qty: dec!(10),
        avg_px: dec!(105),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should recognize the flip and match correctly
    match result {
        FillAdjustmentResult::NoAdjustment => {
            // Verify simulation matches
            let (qty, value) = simulate_position(&fills, false);
            assert_eq!(qty, dec!(-10));
            let avg = value / qty.abs();
            assert_eq!(avg, dec!(105));
        }
        _ => panic!("Expected NoAdjustment for matching flip, was {result:?}"),
    }
}

#[rstest]
fn test_detect_zero_crossings_complex_lifecycle() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Complex scenario with multiple lifecycles
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(1.20), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(50), dec!(1.25), 2000), // Reduce
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(100), dec!(1.30), 3000), // Flip to -50
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(50), dec!(1.28), 4000), // Close to zero
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(75), dec!(1.22), 5000), // Open long
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(150), dec!(1.24), 6000), // Flip to -75
    ];

    let crossings = zero_crossing_timestamps(&fills);
    assert_eq!(crossings.len(), 3);
    assert_eq!(crossings[0], 3000); // First flip
    assert_eq!(crossings[1], 4000); // Close to zero
    assert_eq!(crossings[2], 6000); // Second flip
}

#[rstest]
fn test_reconciliation_price_partial_close() {
    let venue_order_id = create_test_venue_order_id("ORDER1");
    // Partial close scenario: 100 @ 1.20 to 50 @ 1.20
    let recon_px = calculate_reconciliation_price(
        dec!(100),
        Some(dec!(1.20)),
        dec!(50),
        Some(dec!(1.20)),
        AvgPxReconciliation::Match,
        None,
        false,
    )
    .expect("reconciliation price");

    // Simulate partial close
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(100), dec!(1.20), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(50), recon_px, 2000),
    ];

    let (final_qty, final_value) = simulate_position(&fills, false);
    assert_eq!(final_qty, dec!(50));
    let final_avg = final_value / final_qty.abs();
    assert_eq!(final_avg, dec!(1.20), "Average should be maintained");
}

#[rstest]
fn test_detect_zero_crossings_identical_timestamps() {
    let venue_order_id1 = create_test_venue_order_id("ORDER1");
    let venue_order_id2 = create_test_venue_order_id("ORDER2");

    // Two fills with identical timestamps - should process deterministically
    let fills = vec![
        FillSnapshot::new(venue_order_id1, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id1, OrderSide::Sell, dec!(5), dec!(102), 2000),
        FillSnapshot::new(venue_order_id2, OrderSide::Sell, dec!(5), dec!(103), 2000), // Same ts
    ];

    let crossings = zero_crossing_timestamps(&fills);

    // Position: +10 -> +5 -> 0 (zero crossing at last fill)
    assert_eq!(crossings.len(), 1);
    assert_eq!(crossings[0], 2000);

    // Verify final position is flat
    let (qty, _) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(0));
}

#[rstest]
fn test_detect_zero_crossings_five_lifecycles() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Five complete position lifecycles: open->close repeated 5 times
    let fills = vec![
        // Lifecycle 1: Long
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(101), 2000),
        // Lifecycle 2: Short
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(20), dec!(102), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(101), 4000),
        // Lifecycle 3: Long
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(15), dec!(103), 5000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(104), 6000),
        // Lifecycle 4: Short
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(25), dec!(105), 7000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(25), dec!(104), 8000),
        // Lifecycle 5: Long (still open)
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(30), dec!(106), 9000),
    ];

    let crossings = zero_crossing_timestamps(&fills);

    // Should detect 4 zero-crossings (positions closing to flat)
    assert_eq!(crossings.len(), 4);
    assert_eq!(crossings[0], 2000);
    assert_eq!(crossings[1], 4000);
    assert_eq!(crossings[2], 6000);
    assert_eq!(crossings[3], 8000);

    // Final position should be +30
    let (qty, _) = simulate_position(&fills, false);
    assert_eq!(qty, dec!(30));
}

#[rstest]
fn test_adjust_fills_five_zero_crossings() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Complex scenario: 4 complete lifecycles + current open position
    let fills = vec![
        // Old lifecycles (should be filtered out)
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(101), 2000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(20), dec!(102), 3000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(101), 4000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(15), dec!(103), 5000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(15), dec!(104), 6000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(25), dec!(105), 7000),
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(25), dec!(104), 8000),
        // Current lifecycle (should be kept)
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(30), dec!(106), 9000),
    ];

    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(30),
        avg_px: dec!(106),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should filter to current lifecycle only (after last zero-crossing at 8000)
    match result {
        FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts,
            current_lifecycle_fills,
        } => {
            assert_eq!(last_zero_crossing_ts, 8000);
            assert_eq!(current_lifecycle_fills.len(), 1);
            assert_eq!(current_lifecycle_fills[0].ts_event, 9000);
            assert_eq!(current_lifecycle_fills[0].qty, dec!(30));
        }
        _ => panic!("Expected FilterToCurrentLifecycle, was {result:?}"),
    }
}

#[rstest]
fn test_adjust_fills_alternating_long_short_positions() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Alternating: Long -> Short -> Long -> Short -> Long
    // These are flips (sign changes) but never go to exactly zero
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(20), dec!(102), 2000), // Flip to -10
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(101), 3000), // Flip to +10
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(20), dec!(103), 4000), // Flip to -10
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(20), dec!(102), 5000), // Flip to +10
    ];

    // Current position: +10 @ 102
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(10),
        avg_px: dec!(102),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Position never went flat (0), just flipped sides. This is treated as one
    // continuous lifecycle since no explicit close occurred. The final position
    // matches so no adjustment needed.
    assert!(
        matches!(result, FillAdjustmentResult::NoAdjustment),
        "Expected NoAdjustment (continuous lifecycle with matching position), was {result:?}"
    );
}

#[rstest]
fn test_adjust_fills_keeps_flip_after_last_flat_close() {
    let id = create_test_venue_order_id("ORDER1");

    let fills = [
        FillSnapshot::new(id, OrderSide::Buy, dec!(2), dec!(100), 1000),
        FillSnapshot::new(id, OrderSide::Sell, dec!(2), dec!(101), 2000),
        FillSnapshot::new(id, OrderSide::Buy, dec!(3), dec!(102), 3000),
        FillSnapshot::new(id, OrderSide::Sell, dec!(5), dec!(103), 4000),
    ];

    let position = venue_position_snapshot(dec!(-2), dec!(103));

    let result = adjust_fills_for_partial_window(&fills, &position, dec!(0.0001), false, None);

    assert_eq!(
        result,
        FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts: 2000,
            current_lifecycle_fills: fills[2..].to_vec(),
        }
    );
}

#[rstest]
fn test_adjust_fills_with_flat_crossings() {
    let venue_order_id = create_test_venue_order_id("ORDER1");

    // Proper lifecycle boundaries with flat crossings (position goes to exactly 0)
    let fills = vec![
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(102), 2000), // Close to 0
        FillSnapshot::new(venue_order_id, OrderSide::Sell, dec!(10), dec!(101), 3000), // New short
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(99), 4000),   // Close to 0
        FillSnapshot::new(venue_order_id, OrderSide::Buy, dec!(10), dec!(98), 5000),   // New long
    ];

    // Current position: +10 @ 98
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(10),
        avg_px: dec!(98),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Position went flat at ts=2000 and ts=4000
    // Current lifecycle starts after last flat (4000)
    match result {
        FillAdjustmentResult::FilterToCurrentLifecycle {
            last_zero_crossing_ts,
            current_lifecycle_fills,
        } => {
            assert_eq!(last_zero_crossing_ts, 4000);
            assert_eq!(current_lifecycle_fills.len(), 1);
            assert_eq!(current_lifecycle_fills[0].ts_event, 5000);
            assert_eq!(current_lifecycle_fills[0].qty, dec!(10));
        }
        _ => panic!("Expected FilterToCurrentLifecycle, was {result:?}"),
    }
}

#[rstest]
fn test_replace_current_lifecycle_seeds_synthetic_id_from_first_fill() {
    let order_id_1 = create_test_venue_order_id("ORDER1");
    let order_id_2 = create_test_venue_order_id("ORDER2");
    let order_id_3 = create_test_venue_order_id("ORDER3");

    // Previous lifecycle closes, then current lifecycle has fills from multiple orders
    let fills = vec![
        FillSnapshot::new(order_id_1, OrderSide::Buy, dec!(10), dec!(100), 1000),
        FillSnapshot::new(order_id_1, OrderSide::Sell, dec!(10), dec!(102), 2000), // Close to 0
        // Current lifecycle: fills from different venue order IDs
        FillSnapshot::new(order_id_2, OrderSide::Buy, dec!(5), dec!(103), 3000),
        FillSnapshot::new(order_id_3, OrderSide::Buy, dec!(5), dec!(104), 4000),
    ];

    // Venue position differs from simulated (+10 @ 103.5) to trigger replacement
    let venue_position = VenuePositionSnapshot {
        side: PositionSide::Long,
        qty: dec!(15),
        avg_px: dec!(105),
        avg_px_reconciliation: AvgPxReconciliation::Match,
        avg_px_precision: None,
    };

    let result =
        adjust_fills_for_partial_window(&fills, &venue_position, dec!(0.0001), false, None);

    // Should replace with synthetic fill using first fill's venue_order_id (order_id_2)
    match result {
        FillAdjustmentResult::ReplaceCurrentLifecycle { synthetic_fill } => {
            assert_eq!(synthetic_fill.venue_order_id, order_id_2);
            assert_eq!(synthetic_fill.qty, dec!(15));
            assert_eq!(synthetic_fill.px, dec!(105));
        }
        _ => panic!("Expected ReplaceCurrentLifecycle, was {result:?}"),
    }
}

fn make_test_report(
    instrument_id: InstrumentId,
    order_type: OrderType,
    status: OrderStatus,
    filled_qty: &str,
    post_only: bool,
) -> OrderStatusReport {
    let account_id = AccountId::from("TEST-001");
    let mut report = OrderStatusReport::new(
        account_id,
        instrument_id,
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        order_type,
        TimeInForce::Gtc,
        status,
        Quantity::from("1.0"),
        Quantity::from(filled_qty),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_price(Price::from("100.00"))
    .with_avg_px(dec!(100.0));
    report.post_only = post_only;
    report
}

#[rstest]
#[case::accepted(OrderStatus::Accepted, "0", 1, "Accepted")]
#[case::triggered(OrderStatus::Triggered, "0", 1, "Accepted")]
#[case::canceled(OrderStatus::Canceled, "0", 2, "Canceled")]
#[case::partially_canceled(OrderStatus::Canceled, "0.5", 3, "Canceled")]
#[case::fully_matched_canceled(OrderStatus::Canceled, "1.0", 2, "Filled")]
#[case::expired(OrderStatus::Expired, "0", 2, "Expired")]
#[case::partially_expired(OrderStatus::Expired, "0.5", 3, "Expired")]
#[case::fully_matched_expired(OrderStatus::Expired, "1.0", 2, "Filled")]
#[case::filled(OrderStatus::Filled, "1.0", 2, "Filled")]
#[case::partially_filled(OrderStatus::PartiallyFilled, "0.5", 2, "Filled")]
#[case::rejected(OrderStatus::Rejected, "0", 1, "Rejected")]
fn test_external_order_status_event_generation(
    #[case] status: OrderStatus,
    #[case] filled_qty: &str,
    #[case] expected_events: usize,
    #[case] last_event_type: &str,
) {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();
    let report = make_test_report(instrument.id(), OrderType::Limit, status, filled_qty, false);

    let events = generate_external_order_status_events(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
    );

    assert_eq!(events.len(), expected_events, "status={status}");
    let last = events.last().unwrap();
    let actual_type = match last {
        OrderEventAny::Accepted(_) => "Accepted",
        OrderEventAny::Canceled(_) => "Canceled",
        OrderEventAny::Expired(_) => "Expired",
        OrderEventAny::Filled(_) => "Filled",
        OrderEventAny::Rejected(_) => "Rejected",
        _ => "Other",
    };
    assert_eq!(actual_type, last_event_type, "status={status}");
}

#[rstest]
fn test_external_canceled_order_preserves_cancel_reason() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Canceled,
        "0",
        false,
    );
    report.cancel_reason = Some("not-enough-liquidity".to_string());

    let events = generate_external_order_status_events(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
    );

    let OrderEventAny::Canceled(canceled) = events.last().unwrap() else {
        panic!("Expected Canceled event");
    };
    assert_eq!(canceled.reason(), Some("not-enough-liquidity".into()));
}

#[rstest]
fn test_external_voided_order_projects_fill_before_terminal_remainder() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();
    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Voided,
        "0.6",
        false,
    );

    let events = generate_external_order_status_events(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
    );
    let after = apply_events(&order, &events);

    assert_eq!(events.len(), 3);
    let OrderEventAny::FillVoided(voided) = &events[2] else {
        panic!("expected terminal fill void");
    };
    assert_eq!(voided.voided_qty, Quantity::from("0.4"));
    assert_eq!(after.status(), OrderStatus::Voided);
    assert_eq!(after.filled_qty(), Quantity::from("0.6"));
    assert_eq!(after.voided_qty(), Quantity::from("0.4"));
}

#[rstest]
fn test_external_order_rejected_due_post_only() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Rejected,
        "0",
        false,
    );
    report.cancel_reason = Some("post would execute".to_string());

    report.ts_last = UnixNanos::from(1_500_000);
    let account_id = AccountId::from("TEST-002");
    let ts_now = UnixNanos::from(2_000_000);

    let events = generate_external_order_status_events(
        &order,
        &report,
        &account_id,
        &InstrumentAny::CryptoPerpetual(instrument),
        ts_now,
    );

    assert_eq!(events.len(), 1);

    match events.last().unwrap() {
        OrderEventAny::Rejected(rejected) => {
            assert_eq!(rejected.account_id, account_id);
            assert_eq!(rejected.reason, "post would execute");
            assert_eq!(rejected.ts_event, report.ts_last);
            assert_eq!(rejected.ts_init, ts_now);
            assert!(rejected.reconciliation);
            assert!(rejected.due_post_only);
        }
        other => panic!("Expected Rejected event, was {other:?}"),
    }
}

#[rstest]
#[case::market(OrderType::Market, false, LiquiditySide::Taker)]
#[case::stop_market(OrderType::StopMarket, false, LiquiditySide::Taker)]
#[case::trailing_stop_market(OrderType::TrailingStopMarket, false, LiquiditySide::Taker)]
#[case::market_to_limit(OrderType::MarketToLimit, false, LiquiditySide::Taker)]
#[case::limit_post_only(OrderType::Limit, true, LiquiditySide::Maker)]
#[case::limit_default(OrderType::Limit, false, LiquiditySide::NoLiquiditySide)]
fn test_inferred_fill_liquidity_side(
    #[case] order_type: OrderType,
    #[case] post_only: bool,
    #[case] expected: LiquiditySide,
) {
    let instrument = crypto_perpetual_ethusdt();
    let order = match order_type {
        OrderType::Limit => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .price(Price::from("100.00"))
            .post_only(post_only)
            .build(),
        OrderType::StopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .trigger_price(Price::from("100.00"))
            .build(),
        OrderType::TrailingStopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .trigger_price(Price::from("100.00"))
            .trailing_offset(dec!(1.0))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build(),
        _ => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("1.0"))
            .build(),
    };
    let report = make_test_report(
        instrument.id(),
        order_type,
        OrderStatus::Filled,
        "1.0",
        post_only,
    );

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };
    assert_eq!(
        filled.liquidity_side, expected,
        "order_type={order_type}, post_only={post_only}"
    );
}

#[rstest]
#[case::specified(Some(OrderSide::Sell), OrderSide::Sell)]
#[case::missing(None, OrderSide::Buy)]
fn test_inferred_fill_resolves_order_side(
    #[case] report_side: Option<OrderSide>,
    #[case] expected_side: OrderSide,
) {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "1.0",
        false,
    );
    report.order_side = report_side;

    let event = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("expected an inferred fill");
    let OrderEventAny::Filled(fill) = event else {
        panic!("Expected Filled event, was {event:?}");
    };

    assert_eq!(fill.order_side, expected_side);
}

#[rstest]
fn test_inferred_fill_no_price_returns_none() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .build();

    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Market,
        TimeInForce::Ioc,
        OrderStatus::Filled,
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    assert!(fill.is_none());
}

#[rstest]
fn test_inferred_fill_falls_back_to_order_price() {
    // The venue reports a fill but carries no price of its own, so the resting price on the
    // order is the last remaining evidence of what it executed at.
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();

    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px, Price::from("100.00"));
}

#[rstest]
fn test_inferred_fill_falls_through_unusable_venue_average() {
    // An avg_px outside the representable `Price` range cannot build a price, so resolution
    // continues to the next source rather than abandoning the fill.
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .price(Price::from("100.00"))
        .build();

    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("1.0"),
        Quantity::from("1.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(99999999999999999999))
    .with_price(Price::from("102.00"));

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px, Price::from("102.00"));
}

/// A binary option with an explicit `[0.001, 0.999]` price band, as the
/// Polymarket adapter sets, so the inferred-fill price clamp has bounds to apply.
fn bounded_binary_option() -> InstrumentAny {
    let mut bo = binary_option();
    bo.max_price = Some(Price::from("0.999"));
    bo.min_price = Some(Price::from("0.001"));
    InstrumentAny::BinaryOption(bo)
}

#[rstest]
fn test_incremental_inferred_fill_clamps_out_of_range_price() {
    // A tiny qty difference between the cached order and the venue report, with
    // rounded average prices, makes backing the incremental price out of the
    // notional difference blow up well outside the instrument's price band; the
    // inferred fill must be capped at the instrument's max price.
    let instrument = bounded_binary_option();

    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("100.00"))
        .price(Price::from("0.500"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("5.00"),
        Price::from("0.500"),
    );

    // Report: 5.01 filled @ avg 0.510 -> incremental qty 0.01, notional back-out
    // 0.0551 / 0.01 = 5.51 (out of [0.001, 0.999]); clamped to max_price.
    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        None,
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("100.00"),
        Quantity::from("5.01"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(0.510));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px, instrument.max_price().unwrap());
}

#[rstest]
fn test_inferred_fill_clamps_out_of_range_avg_px() {
    // A synthetic order recovered during partial-window position reconciliation
    // can carry an avg_px derived from value/dust-qty that lies far outside the
    // instrument's band. The inferred fill must be clamped to the price band.
    let instrument = bounded_binary_option();

    let account_id = AccountId::from("TEST-001");

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("0.01"))
        .build();

    // Out-of-range avg_px (e.g. 43.642 observed live from value/dust-qty).
    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Sell.into(),
        OrderType::Market,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("0.01"),
        Quantity::from("0.01"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(43.642));

    let fill = create_inferred_fill(
        &order,
        &report,
        account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px, instrument.max_price().unwrap());
}

#[rstest]
fn test_incremental_fill_price_negative_back_solve_uses_venue_average() {
    // Back-solve ((110 * 40) - (100 * 50)) / 10 = -60
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    assert!(!instrument.allows_negative_price());

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("110.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(40.00));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px.as_decimal(), dec!(40.00));
    assert_eq!(filled.last_qty, Quantity::from("10.0"));
}

#[rstest]
fn test_incremental_fill_price_negative_venue_average_with_negative_back_solve_returns_none() {
    // Back-solve ((110 * -1) - (100 * 5)) / 10 = -61, with a negative venue average too
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    assert!(!instrument.allows_negative_price());

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("5.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("5.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("110.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(-1.00));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    assert!(fill.is_none());
}

#[rstest]
fn test_incremental_fill_price_falls_through_unusable_venue_average() {
    // The order has fills, so pricing runs the back-solve rather than the ladder. An unusable
    // avg_px must still reach the ladder instead of abandoning the fill
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("110.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(99999999999999999999))
    .with_price(Price::from("47.00"));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px.as_decimal(), dec!(47.00));
    assert_eq!(filled.last_qty, Quantity::from("10.0"));
}

#[rstest]
fn test_incremental_fill_price_falls_through_unrepresentable_back_solve() {
    // Back-solve ((1e9 * 100.001) - (50 * 100)) / 0.001 is unrepresentable on a dust quantity,
    // while the venue average 1e9 is not
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("100.001"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(1000000000));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    // The venue average stands in, then the existing clamp caps it at the instrument maximum.
    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px, instrument.max_price().unwrap());
    assert_eq!(filled.last_qty, Quantity::from("0.001"));
}

#[rstest]
fn test_incremental_fill_price_books_an_exactly_zero_back_solve() {
    // Back-solve ((40 * 125) - (50 * 100)) / 25 = 0 exactly, against a positive venue average.
    // Zero is a real price, so it must be booked rather than corrected to the average: the guard
    // covers negative results only.
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("125.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(40.00));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px.as_decimal(), dec!(0.00));
    assert_eq!(filled.last_qty, Quantity::from("25.0"));
}

#[rstest]
#[case(Some(Price::from("47.00")), dec!(47.00))]
#[case(None, dec!(50.00))]
fn test_incremental_fill_price_without_venue_average_uses_the_ladder(
    #[case] report_price: Option<Price>,
    #[case] expected: Decimal,
) {
    // A venue that reports no average on a partially filled order skips the back-solve entirely,
    // so the incremental path depends on the same rung order as every other site.
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200.0"))
        .price(Price::from("50.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100.0"),
        Price::from("50.00"),
    );

    let mut report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200.0"),
        Quantity::from("110.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );
    report.price = report_price;

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px.as_decimal(), expected);
    assert_eq!(filled.last_qty, Quantity::from("10.0"));
}

#[rstest]
fn test_incremental_fill_price_keeps_negative_back_solve_when_instrument_allows_it() {
    // Back-solve ((110 * 1) - (100 * 5)) / 10 = -39
    let instrument = InstrumentAny::FuturesSpread(futures_spread_es());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-001");

    assert!(instrument.allows_negative_price());

    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("200"))
        .price(Price::from("5.00"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);
    apply_fill(
        &mut order,
        &instrument,
        TradeId::from("T-1"),
        Quantity::from("100"),
        Price::from("5.00"),
    );

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(order.client_order_id()),
        venue_order_id,
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::PartiallyFilled,
        Quantity::from("200"),
        Quantity::from("110"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(1.00));

    let fill = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px.as_decimal(), dec!(-39.00));
    assert_eq!(filled.last_qty, Quantity::from("10"));
}

#[rstest]
fn test_synthetic_partial_window_reports_clamp_out_of_range_price() {
    // Partial-window reconciliation can synthesize an opening fill whose price is
    // value/dust-qty (30.41 observed live). The synthetic order and fill reports
    // must be capped at the instrument's max price.
    let instrument = bounded_binary_option();

    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("S-1");

    let synthetic = FillSnapshot::new(
        venue_order_id,
        OrderSide::Sell,
        dec!(0.000089), // dust qty
        dec!(30.41),    // blown-up price
        1_000_000,
    );

    let (order, fill) = create_synthetic_reports(&synthetic, account_id, &instrument).unwrap();
    assert_eq!(fill.last_px, instrument.max_price().unwrap());
    assert_eq!(
        order.venue_order_id,
        create_synthetic_venue_order_id(&synthetic, instrument.id())
    );
    assert_eq!(fill.venue_order_id, order.venue_order_id);
    assert_eq!(fill.trade_id, create_synthetic_trade_id(&synthetic));
    assert_eq!(fill.last_qty, order.filled_qty);
    assert_eq!(
        order.avg_px,
        Some(instrument.max_price().unwrap().as_decimal())
    );
}

#[rstest]
fn test_inferred_fill_for_qty_clamps_out_of_range_avg_px() {
    // The third inferred-fill chokepoint must also cap an out-of-range report
    // avg_px at the instrument's max price.
    let instrument = bounded_binary_option();
    let account_id = AccountId::from("TEST-001");

    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("0.05"))
        .build();

    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        None,
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Market,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("0.05"),
        Quantity::from("0.05"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(43.642));

    let fill = create_inferred_fill_for_qty(
        &order,
        &report,
        &account_id,
        &instrument,
        Quantity::from("0.05"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.expect("expected an inferred fill") {
        OrderEventAny::Filled(f) => f,
        other => panic!("Expected Filled event, was {other:?}"),
    };
    assert_eq!(filled.last_px, instrument.max_price().unwrap());
}

#[rstest]
#[case(dec!(30.41), "0.99")] // blow-up well above max -> floored cap
#[case(dec!(0.999), "0.99")] // equals 3dp max on a 2dp instrument -> floored cap
#[case(dec!(0.995), "0.99")] // below max but would round up to 1.00 -> floored cap
#[case(dec!(0.50), "0.50")] // genuinely in-band -> unchanged
#[case(dec!(-0.05), "-0.05")] // negative price -> untouched (lower bound preserved)
fn test_cap_price_floors_to_precision_so_it_cannot_round_above_max(
    #[case] px: Decimal,
    #[case] expected: &str,
) {
    // A 2dp instrument whose max_price is 0.999 (3dp): the cap is the max floored
    // to 2dp (0.99), so rebuilding a Price at 2dp cannot round back above max.
    let mut bo = binary_option();
    bo.price_precision = 2;
    bo.price_increment = Price::from("0.01");
    bo.max_price = Some(Price::from("0.999"));
    let instrument = InstrumentAny::BinaryOption(bo);

    let capped = cap_price_at_instrument_max(px, &instrument);
    let rebuilt = Price::from_decimal_dp(capped, instrument.price_precision()).unwrap();
    assert!(
        rebuilt <= instrument.max_price().unwrap(),
        "{rebuilt} exceeds max"
    );
    assert_eq!(rebuilt, Price::from(expected));
}

// Tests for reconcile_fill_report

fn create_test_fill_report(
    instrument_id: InstrumentId,
    venue_order_id: VenueOrderId,
    trade_id: TradeId,
    last_qty: Quantity,
    last_px: Price,
) -> FillReport {
    FillReport::new(
        AccountId::from("TEST-001"),
        instrument_id,
        venue_order_id,
        trade_id,
        OrderSide::Buy,
        last_qty,
        last_px,
        Money::new(0.10, Currency::USD()),
        LiquiditySide::Taker,
        None,
        None,
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
}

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

// Tests for check_position_reconciliation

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

// Tests for is_within_single_unit_tolerance

#[rstest]
fn test_is_within_single_unit_tolerance_exact_match() {
    assert!(is_within_single_unit_tolerance(dec!(100), dec!(100), 0));
    assert!(is_within_single_unit_tolerance(
        dec!(100.12345),
        dec!(100.12345),
        5
    ));
}

#[rstest]
fn test_is_within_single_unit_tolerance_integer_precision() {
    // Integer precision requires exact match
    assert!(is_within_single_unit_tolerance(dec!(100), dec!(100), 0));
    assert!(!is_within_single_unit_tolerance(dec!(100), dec!(101), 0));
}

#[rstest]
fn test_is_within_single_unit_tolerance_fractional_precision() {
    // With precision 2, tolerance is 0.01
    assert!(is_within_single_unit_tolerance(dec!(100), dec!(100.01), 2));
    assert!(is_within_single_unit_tolerance(dec!(100), dec!(99.99), 2));
    assert!(!is_within_single_unit_tolerance(dec!(100), dec!(100.02), 2));
}

#[rstest]
fn test_is_within_single_unit_tolerance_high_precision() {
    // With precision 5, tolerance is 0.00001
    assert!(is_within_single_unit_tolerance(
        dec!(100),
        dec!(100.00001),
        5
    ));
    assert!(is_within_single_unit_tolerance(
        dec!(100),
        dec!(99.99999),
        5
    ));
    assert!(!is_within_single_unit_tolerance(
        dec!(100),
        dec!(100.00002),
        5
    ));
}

fn create_test_order_report(
    client_order_id: ClientOrderId,
    venue_order_id: VenueOrderId,
    instrument_id: InstrumentId,
    order_type: OrderType,
    order_status: OrderStatus,
    quantity: Quantity,
    filled_qty: Quantity,
) -> OrderStatusReport {
    OrderStatusReport::new(
        AccountId::from("SIM-001"),
        instrument_id,
        Some(client_order_id),
        venue_order_id,
        OrderSide::Buy.into(),
        order_type,
        TimeInForce::Gtc,
        order_status,
        quantity,
        filled_qty,
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
}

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
fn test_create_reconciliation_accepted_no_account_id() {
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

    let result = create_reconciliation_accepted(&order, &report, UnixNanos::from(1_000));

    assert!(result.is_none());
}

#[rstest]
fn test_reconcile_order_report_accepted_no_account_id_returns_none() {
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

    assert!(result.is_none());
}

#[rstest]
fn test_create_synthetic_venue_order_id_format() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );
    let id = create_synthetic_venue_order_id(&fill, InstrumentId::from("AUD/USD.SIM"));

    assert_eq!(id.as_str(), "S-f4240-e4b58780");

    // Format: S-{hex_timestamp}-{hash_suffix}
    assert!(id.as_str().starts_with("S-"));
    let parts: Vec<&str> = id.as_str().split('-').collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0], "S");
    assert!(!parts[1].is_empty());
}

#[rstest]
fn test_create_synthetic_trade_id_format() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let id = create_synthetic_trade_id(&fill);

    assert_eq!(id.as_str(), "S-f4240-4a2000b3");

    // Format: S-{hex_timestamp}-{hash_suffix}
    assert!(id.as_str().starts_with("S-"));
    let parts: Vec<&str> = id.as_str().split('-').collect();
    assert_eq!(parts.len(), 3);
    assert_eq!(parts[0], "S");
    assert!(!parts[1].is_empty());
}

#[rstest]
fn test_create_synthetic_venue_order_id_is_deterministic() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );
    let instrument_id = InstrumentId::from("AUD/USD.SIM");

    let first = create_synthetic_venue_order_id(&fill, instrument_id);
    let second = create_synthetic_venue_order_id(&fill, instrument_id);

    assert_eq!(first, second);
}

#[rstest]
fn test_create_synthetic_venue_order_id_differs_across_instruments() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let first = create_synthetic_venue_order_id(&fill, InstrumentId::from("AUD/USD.SIM"));
    let second = create_synthetic_venue_order_id(&fill, InstrumentId::from("EUR/USD.SIM"));

    assert_ne!(first, second);
}

#[rstest]
fn test_create_synthetic_trade_id_is_deterministic() {
    let fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let first = create_synthetic_trade_id(&fill);
    let second = create_synthetic_trade_id(&fill);

    assert_eq!(first, second);
}

// Without avg_px, create_inferred_fill cannot price a synthetic market order
#[rstest]
fn test_create_synthetic_reports_populates_avg_px() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let venue_order_id = create_test_venue_order_id("ORDER1");
    let fill = FillSnapshot::new(
        venue_order_id,
        OrderSide::Sell,
        dec!(0.042),
        dec!(2355.8),
        1_000_000,
    );

    let (report, _) =
        create_synthetic_reports(&fill, AccountId::from("ETHUSDT-PERP-001"), &instrument)
            .expect("synthetic report creation should succeed");

    assert_eq!(report.avg_px, Some(dec!(2355.8)));
    assert_eq!(report.order_status, OrderStatus::Filled);
    assert_eq!(report.filled_qty.as_decimal(), dec!(0.042));
}

#[rstest]
fn test_create_inferred_reconciliation_trade_id_differs_across_instruments() {
    let first = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );
    let second = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("EUR/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_inferred_reconciliation_trade_ids_returns_only_verified_reconciliation_fills(
    instrument: InstrumentAny,
) {
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-INFERRED-FILLS");
    let position_id = PositionId::new(format!("{}-EXTERNAL", instrument.id()));
    let first_qty = Quantity::from(40);
    let second_qty = Quantity::from(60);
    let cumulative_qty = Quantity::from(100);
    let first_id = create_inferred_reconciliation_trade_id(
        account_id,
        instrument.id(),
        ClientOrderId::from("O-INFERRED-FILLS"),
        Some(venue_order_id),
        OrderSide::Buy,
        OrderType::Limit,
        first_qty,
        first_qty,
        Price::from("1.00000"),
        position_id,
        UnixNanos::from(1_000),
    );
    let second_id = create_inferred_reconciliation_trade_id(
        account_id,
        instrument.id(),
        ClientOrderId::from("O-INFERRED-FILLS"),
        Some(venue_order_id),
        OrderSide::Buy,
        OrderType::Limit,
        cumulative_qty,
        second_qty,
        Price::from("1.00000"),
        position_id,
        UnixNanos::from(2_000),
    );
    let decoy_id = TradeId::from("2d89666b-1a1e-5a75-b193-4eb3b454c757");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .client_order_id(ClientOrderId::from("O-INFERRED-FILLS"))
        .side(OrderSide::Buy)
        .quantity(Quantity::from(200))
        .price(Price::from("1.00000"))
        .build();
    submit_accept(&mut order, account_id, venue_order_id);

    for (trade_id, last_qty, ts_event, reconciliation) in [
        (first_id, first_qty, 1_000, true),
        (second_id, second_qty, 2_000, true),
        (decoy_id, Quantity::from(20), 3_000, false),
    ] {
        let fill = OrderFilledSpec::builder()
            .trader_id(order.trader_id())
            .strategy_id(order.strategy_id())
            .instrument_id(order.instrument_id())
            .client_order_id(order.client_order_id())
            .venue_order_id(venue_order_id)
            .account_id(account_id)
            .trade_id(trade_id)
            .order_side(OrderSide::Buy)
            .order_type(OrderType::Limit)
            .last_qty(last_qty)
            .last_px(Price::from("1.00000"))
            .currency(instrument.quote_currency())
            .position_id(position_id)
            .ts_event(UnixNanos::from(ts_event))
            .ts_init(UnixNanos::from(ts_event))
            .reconciliation(reconciliation)
            .build();
        order
            .apply(OrderEventAny::Filled(fill))
            .expect("test fill must apply");
    }

    let events = order.events().into_iter().cloned().collect();

    let replayed = OrderAny::from_events(events).expect("order replay must succeed");
    let inferred_ids = inferred_reconciliation_trade_ids(&replayed).unwrap();

    assert!(is_inferred_reconciliation_trade_id_format(&decoy_id));
    assert_eq!(replayed.filled_qty(), Quantity::from(120));
    assert_eq!(inferred_ids, vec![first_id, second_id]);
}

#[rstest]
#[case::venue_trade_id("T-000001")]
#[case::uuid_v4("2d89666b-1a1e-4a75-b193-4eb3b454c757")]
fn test_is_inferred_reconciliation_trade_id_format_rejects_other_formats(#[case] value: &str) {
    let trade_id = TradeId::from(value);

    assert!(!is_inferred_reconciliation_trade_id_format(&trade_id));
}

#[rstest]
fn test_create_inferred_reconciliation_trade_id_is_deterministic() {
    let first = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );
    let second = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );

    assert_eq!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_is_deterministic() {
    let first = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );
    let second = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );

    assert_eq!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_differs_across_instruments() {
    let first = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );
    let second = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("EUR/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_differs_across_accounts() {
    let first = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );
    let second = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-002"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_differs_across_ts_last() {
    let first = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1_000_000),
    );
    let second = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(2_000_000),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_inferred_reconciliation_trade_id_differs_across_accounts() {
    let first = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );
    let second = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-002"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_inferred_reconciliation_trade_id_differs_across_ts_last() {
    let first = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1_000_000),
    );
    let second = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(2_000_000),
    );

    assert_ne!(first, second);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_differs_across_tags() {
    let close = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Sell,
        OrderType::Market,
        Quantity::from("100000"),
        Some(Price::from("1.00000")),
        None,
        Some("CLOSE"),
        UnixNanos::from(1),
    );
    let open = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Sell,
        OrderType::Market,
        Quantity::from("100000"),
        Some(Price::from("1.00000")),
        None,
        Some("OPEN"),
        UnixNanos::from(1),
    );

    assert_ne!(close, open);
}

#[rstest]
fn test_create_position_reconciliation_venue_order_id_varies_with_each_field() {
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let position_id = PositionId::from("P-1");
    let price = Price::from("1.00010");

    let baseline = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        instrument_id,
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(price),
        Some(position_id),
        Some("CLOSE"),
        UnixNanos::from(1),
    );

    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Sell,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(price),
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "side must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Market,
            Quantity::from("100000"),
            Some(price),
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "order type must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("50000"),
            Some(price),
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "quantity must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(Price::from("1.00020")),
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "price must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            None,
            Some(position_id),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "Some(price) vs None must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(price),
            Some(PositionId::from("P-2")),
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "venue position id must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(price),
            None,
            Some("CLOSE"),
            UnixNanos::from(1),
        ),
        "Some(position) vs None must discriminate",
    );
    assert_ne!(
        baseline,
        create_position_reconciliation_venue_order_id(
            AccountId::from("TEST-001"),
            instrument_id,
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("100000"),
            Some(price),
            Some(position_id),
            None,
            UnixNanos::from(1),
        ),
        "Some(tag) vs None must discriminate",
    );
}

#[rstest]
fn test_create_inferred_reconciliation_trade_id_varies_with_each_field() {
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let client_order_id = ClientOrderId::from("O-1");
    let venue_order_id = VenueOrderId::from("V-1");
    let position_id = PositionId::from("AUD/USD.SIM-EXTERNAL");
    let qty = Quantity::from("100000");
    let px = Price::from("1.00000");

    let baseline = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        instrument_id,
        client_order_id,
        Some(venue_order_id),
        OrderSide::Buy,
        OrderType::Limit,
        qty,
        qty,
        px,
        position_id,
        UnixNanos::from(1),
    );

    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            ClientOrderId::from("O-2"),
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "client order id must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(VenueOrderId::from("V-2")),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "venue order id must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            None,
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "Some(venue order id) vs None must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Sell,
            OrderType::Limit,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "order side must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Market,
            qty,
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "order type must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            Quantity::from("50000"),
            qty,
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "filled qty must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            Quantity::from("50000"),
            px,
            position_id,
            UnixNanos::from(1),
        ),
        "last qty must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            Price::from("1.00010"),
            position_id,
            UnixNanos::from(1),
        ),
        "last px must discriminate",
    );
    assert_ne!(
        baseline,
        create_inferred_reconciliation_trade_id(
            AccountId::from("TEST-001"),
            instrument_id,
            client_order_id,
            Some(venue_order_id),
            OrderSide::Buy,
            OrderType::Limit,
            qty,
            qty,
            px,
            PositionId::from("P-OTHER"),
            UnixNanos::from(1),
        ),
        "position id must discriminate",
    );
}

#[rstest]
fn test_create_synthetic_venue_order_id_varies_with_each_field() {
    let instrument_id = InstrumentId::from("AUD/USD.SIM");
    let baseline_fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );

    let baseline = create_synthetic_venue_order_id(&baseline_fill, instrument_id);

    let ts_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        2_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&ts_changed, instrument_id),
        "ts_event must discriminate",
    );

    let side_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Sell,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&side_changed, instrument_id),
        "side must discriminate",
    );

    let qty_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(2.50),
        dec!(100.50),
        1_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&qty_changed, instrument_id),
        "qty must discriminate",
    );

    let px_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(200.00),
        1_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&px_changed, instrument_id),
        "px must discriminate",
    );

    let venue_order_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER2"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_venue_order_id(&venue_order_changed, instrument_id),
        "source venue_order_id must discriminate",
    );
}

#[rstest]
fn test_create_synthetic_trade_id_varies_with_each_field() {
    let baseline_fill = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );
    let baseline = create_synthetic_trade_id(&baseline_fill);

    let ts_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        2_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_trade_id(&ts_changed),
        "ts_event must discriminate",
    );

    let side_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Sell,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_trade_id(&side_changed),
        "side must discriminate",
    );

    let qty_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(2.50),
        dec!(100.50),
        1_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_trade_id(&qty_changed),
        "qty must discriminate",
    );

    let px_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER1"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(200.00),
        1_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_trade_id(&px_changed),
        "px must discriminate",
    );

    let venue_order_changed = FillSnapshot::new(
        create_test_venue_order_id("ORDER2"),
        OrderSide::Buy,
        dec!(1.25),
        dec!(100.50),
        1_000_000,
    );
    assert_ne!(
        baseline,
        create_synthetic_trade_id(&venue_order_changed),
        "source venue_order_id must discriminate",
    );
}

#[rstest]
fn test_position_reconciliation_venue_order_id_parses_as_uuid_v5() {
    let id = create_position_reconciliation_venue_order_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Some(Price::from("1.00010")),
        None,
        None,
        UnixNanos::from(1),
    );

    let uuid = Uuid::parse_str(id.as_str()).expect("id must be a valid uuid");
    assert_eq!(uuid.get_version_num(), 5, "uuid version nibble must be 5");
}

#[rstest]
fn test_inferred_reconciliation_trade_id_parses_as_uuid_v5() {
    let id = create_inferred_reconciliation_trade_id(
        AccountId::from("TEST-001"),
        InstrumentId::from("AUD/USD.SIM"),
        ClientOrderId::from("O-1"),
        Some(VenueOrderId::from("V-1")),
        OrderSide::Buy,
        OrderType::Limit,
        Quantity::from("100000"),
        Quantity::from("100000"),
        Price::from("1.00000"),
        PositionId::from("AUD/USD.SIM-EXTERNAL"),
        UnixNanos::from(1),
    );

    let uuid = Uuid::parse_str(id.as_str()).expect("id must be a valid uuid");
    assert_eq!(uuid.get_version_num(), 5, "uuid version nibble must be 5");
}

#[rstest]
fn test_create_inferred_fill_for_qty_zero_quantity_returns_none() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::zero(0),
        UnixNanos::from(1_000_000),
        None,
    );

    assert!(result.is_none());
}

#[rstest]
fn test_create_inferred_fill_for_qty_uses_report_avg_px() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    // Report with avg_px different from order price
    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(105.50));

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    // Should use avg_px from report (105.50), not order price (100.00)
    assert_eq!(filled.last_px, Price::from("105.50"));
    assert_eq!(filled.last_qty, Quantity::from("5.0"));
}

#[rstest]
fn test_create_inferred_fill_for_qty_uses_report_price_when_no_avg_px() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    // Report with price but no avg_px
    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_price(Price::from("102.00"));

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    // Should use price from report (102.00)
    assert_eq!(filled.last_px, Price::from("102.00"));
}

#[rstest]
fn test_create_inferred_fill_for_qty_uses_order_price_as_fallback() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    // Report with no price information
    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    // Should fall back to order price (100.00)
    assert_eq!(filled.last_px, Price::from("100.00"));
}

#[rstest]
fn test_create_inferred_fill_for_qty_no_price_returns_none() {
    let instrument = crypto_perpetual_ethusdt();

    // Market order has no price
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .build();

    // Report with no price information
    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Market,
        TimeInForce::Ioc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    assert!(result.is_none());
}

#[rstest]
#[case::market_order(OrderType::Market, false, LiquiditySide::Taker)]
#[case::stop_market(OrderType::StopMarket, false, LiquiditySide::Taker)]
#[case::trailing_stop_market(OrderType::TrailingStopMarket, false, LiquiditySide::Taker)]
#[case::limit_post_only(OrderType::Limit, true, LiquiditySide::Maker)]
#[case::limit_default(OrderType::Limit, false, LiquiditySide::NoLiquiditySide)]
fn test_create_inferred_fill_for_qty_liquidity_side(
    #[case] order_type: OrderType,
    #[case] post_only: bool,
    #[case] expected: LiquiditySide,
) {
    let instrument = crypto_perpetual_ethusdt();
    let order = match order_type {
        OrderType::Limit => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.00"))
            .post_only(post_only)
            .build(),
        OrderType::StopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .trigger_price(Price::from("100.00"))
            .build(),
        OrderType::TrailingStopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .trigger_price(Price::from("100.00"))
            .trailing_offset(Decimal::from(1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build(),
        _ => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .build(),
    };

    let report = make_test_report(
        instrument.id(),
        order_type,
        OrderStatus::Filled,
        "10.0",
        post_only,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(
        filled.liquidity_side, expected,
        "order_type={order_type}, post_only={post_only}"
    );
}

#[rstest]
fn test_create_inferred_fill_for_qty_trade_id_format() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );

    let ts_now = UnixNanos::from(2_000_000);
    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        ts_now,
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    // Trade ID should be a valid UUID (36 characters with dashes)
    assert_eq!(filled.trade_id.as_str().len(), 36);
    assert!(filled.trade_id.as_str().contains('-'));
}

#[rstest]
fn test_create_inferred_fill_for_qty_reconciliation_flag() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert!(filled.reconciliation, "reconciliation flag should be true");
}

#[rstest]
fn test_create_incremental_inferred_fill_with_commission() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let instrument_any = InstrumentAny::CryptoPerpetual(instrument.clone());
    let mut accepted_order = TestOrderStubs::make_accepted_order(&order);
    let partial_fill = TestOrderEventStubs::filled(
        &accepted_order,
        &instrument_any,
        None,
        None,
        None,
        Some(Quantity::from("3.0")),
        None,
        None,
        None,
        None,
    );
    accepted_order.apply(partial_fill).unwrap();

    let report = OrderStatusReport::new(
        AccountId::from("TEST-001"),
        instrument.id(),
        Some(accepted_order.client_order_id()),
        VenueOrderId::from("V-001"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(100.0));

    let commission = Some(Money::new(2.50, Currency::USDT()));

    let result = create_incremental_inferred_fill(
        &accepted_order,
        &report,
        &AccountId::from("TEST-001"),
        &instrument_any,
        UnixNanos::from(2_000_000),
        commission,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.last_qty, Quantity::from("7.0"));
    assert_eq!(filled.commission, Some(Money::new(2.50, Currency::USDT())));
}

#[rstest]
fn test_create_incremental_inferred_fill_preserves_venue_position_id() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_position_id = PositionId::from("ETHUSDT-HEDGE-LONG");
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();
    let accepted_order = TestOrderStubs::make_accepted_order(&order);
    let report = OrderStatusReport::new(
        account_id,
        instrument.id(),
        Some(accepted_order.client_order_id()),
        VenueOrderId::from("V-HEDGE-INCREMENTAL"),
        OrderSide::Buy.into(),
        OrderType::Limit,
        TimeInForce::Gtc,
        OrderStatus::Filled,
        Quantity::from("10.0"),
        Quantity::from("10.0"),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        UnixNanos::from(1_000_000),
        None,
    )
    .with_avg_px(dec!(100.0))
    .with_venue_position_id(venue_position_id);

    let event = create_incremental_inferred_fill(
        &accepted_order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("incremental fill is emitted");
    let OrderEventAny::Filled(filled) = event else {
        panic!("expected Filled event");
    };

    assert_eq!(filled.position_id, Some(venue_position_id));
}

#[rstest]
fn test_create_inferred_fill_with_commission() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        "1.0",
        false,
    );

    let commission = Some(Money::new(5.0, Currency::USDT()));

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        commission,
    );

    let filled = match fill.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.commission, Some(Money::new(5.0, Currency::USDT())));
}

#[rstest]
fn test_create_inferred_fill_none_commission() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("1.0"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        "1.0",
        false,
    );

    let fill = create_inferred_fill(
        &order,
        &report,
        AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match fill.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.commission, None);
}

#[rstest]
fn test_create_inferred_fill_for_qty_with_commission() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );

    let commission = Some(Money::new(1.23, Currency::USDT()));

    let result = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        commission,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.commission, Some(Money::new(1.23, Currency::USDT())));
}

#[rstest]
#[case::initialized("TEST-001", None, "V-001")]
#[case::accepted("TEST-002", Some("V-CACHED"), "V-CACHED")]
fn test_create_inferred_fill_for_qty_preserves_venue_position_id(
    #[case] account_id: &str,
    #[case] cached_id: Option<&str>,
    #[case] expected_id: &str,
) {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let venue_position_id = PositionId::from("ETHUSDT-HEDGE-SHORT");
    let account_id = AccountId::from(account_id);
    let venue_order_id = VenueOrderId::from(expected_id);
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Sell)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();

    if let Some(id) = cached_id {
        submit_accept(&mut order, account_id, VenueOrderId::from(id));
    }

    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    )
    .with_venue_position_id(venue_position_id);

    let event = create_inferred_fill_for_qty(
        &order,
        &report,
        &account_id,
        &instrument,
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("fill is emitted");
    let OrderEventAny::Filled(filled) = event else {
        panic!("expected Filled event");
    };

    let expected_trade_id = create_inferred_reconciliation_trade_id(
        account_id,
        instrument.id(),
        order.client_order_id(),
        Some(venue_order_id),
        OrderSide::Sell,
        OrderType::Limit,
        Quantity::from("10.0"),
        Quantity::from("5.0"),
        Price::from("100.00"),
        venue_position_id,
        report.ts_last,
    );

    assert_eq!(filled.venue_order_id, venue_order_id);
    assert_eq!(filled.account_id, account_id);
    assert_eq!(filled.order_side, OrderSide::Sell);
    assert_eq!(filled.last_qty, Quantity::from("5.0"));
    assert_eq!(filled.trade_id, expected_trade_id);
    assert_eq!(filled.position_id, Some(venue_position_id));
}

// Phase 1 edge-case tests (reconciliation_testing_strategy.md)

#[rstest]
fn test_incremental_fill_zero_cost_first_fill_no_panic() {
    // Airdrop-style execution where venue reports a first fill with avg_px = 0;
    // ensures create_incremental_inferred_fill handles a zero price without
    // panicking and produces a zero-price fill rather than rejecting it.
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .build();

    let mut report = make_test_report(
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = Some(dec!(0));
    report.price = None;

    let result = create_incremental_inferred_fill(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &InstrumentAny::CryptoPerpetual(instrument),
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };
    assert_eq!(filled.last_qty, Quantity::from("10.0"));
    assert_eq!(filled.last_px.as_decimal(), dec!(0));
}

#[rstest]
fn test_incremental_fill_zero_cost_incremental_no_panic(instrument: InstrumentAny) {
    // Airdrop-style execution where the order already has a prior zero-price
    // fill; exercises the weighted-average branch of
    // calculate_incremental_fill_price with avg_px = 0 and confirms it does
    // not panic or emit a negative price.
    let client_order_id = ClientOrderId::from("O-001");
    let venue_order_id = VenueOrderId::from("V-001");
    let account_id = AccountId::from("TEST-001");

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
        Quantity::from("3"),
        Price::from("0.00000"),
    );

    let mut report = create_test_order_report(
        client_order_id,
        venue_order_id,
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        Quantity::from("10"),
        Quantity::from("10"),
    );
    report.avg_px = Some(dec!(0));

    let result = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    );

    let filled = match result.unwrap() {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };
    assert_eq!(filled.last_qty, Quantity::from("7"));
    assert!(
        filled.last_px.as_decimal() >= dec!(0),
        "incremental zero-cost fill must not emit a negative price, was {}",
        filled.last_px,
    );
}

#[rstest]
#[case::one_ulp_above(dec!(1.000000001), dec!(1.0), 9, true)]
#[case::one_ulp_below(dec!(0.999999999), dec!(1.0), 9, true)]
#[case::float_bleed_within(dec!(1.0000000000000000001), dec!(1.0), 9, true)]
#[case::just_outside(dec!(1.000000011), dec!(1.0), 9, false)]
fn test_is_within_single_unit_tolerance_float_bleed(
    #[case] value1: Decimal,
    #[case] value2: Decimal,
    #[case] precision: u8,
    #[case] expected: bool,
) {
    // Guards against WebSocket-level float bleed generating a ghost fill:
    // a venue-reported quantity with sub-ulp noise must still read as equal
    // to the locally cached quantity at the instrument's precision.
    assert_eq!(
        is_within_single_unit_tolerance(value1, value2, precision),
        expected,
        "value1={value1}, value2={value2}, precision={precision}",
    );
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
fn test_reconciliation_updated_strips_trigger_price_for_limit(instrument: InstrumentAny) {
    // Guards against venues that report trigger_price on non-triggerable
    // orders (e.g. Bybit sends "0.00" for Limit orders); a naive
    // pass-through panics inside LimitOrder::update, so
    // create_reconciliation_updated must force trigger_price to None and
    // the resulting event must apply cleanly.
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
        OrderStatus::Accepted,
        Quantity::from(100),
        Quantity::from(0),
    );
    report.price = Some(Price::from("1.00100"));
    report.trigger_price = Some(Price::from("0.00000"));

    let event = create_reconciliation_updated(&order, &report, UnixNanos::default());
    let updated = match event.clone() {
        OrderEventAny::Updated(u) => u,
        other => panic!("expected OrderUpdated, was {other:?}"),
    };
    assert_eq!(updated.trigger_price, None);
    assert_eq!(updated.price, Some(Price::from("1.00100")));

    order.apply(event).unwrap();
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

fn apply_events(order: &OrderAny, events: &[OrderEventAny]) -> OrderAny {
    let mut working = order.clone();
    for event in events {
        working
            .apply(event.clone())
            .expect("reconciliation event must apply cleanly");
    }
    working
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

#[rstest]
#[case(OrderType::Market, false, LiquiditySide::Taker)]
#[case(OrderType::StopMarket, false, LiquiditySide::Taker)]
#[case(OrderType::TrailingStopMarket, false, LiquiditySide::Taker)]
#[case(OrderType::Limit, true, LiquiditySide::Maker)]
#[case(OrderType::Limit, false, LiquiditySide::NoLiquiditySide)]
fn test_inferred_fill_price_and_liquidity_maps_side(
    #[case] order_type: OrderType,
    #[case] post_only: bool,
    #[case] expected: LiquiditySide,
) {
    let instrument = crypto_perpetual_ethusdt();
    let order = match order_type {
        OrderType::Limit => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .price(Price::from("100.00"))
            .post_only(post_only)
            .build(),
        OrderType::StopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .trigger_price(Price::from("100.00"))
            .build(),
        OrderType::TrailingStopMarket => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .trigger_price(Price::from("100.00"))
            .trailing_offset(Decimal::from(1))
            .trailing_offset_type(TrailingOffsetType::Price)
            .build(),
        _ => OrderTestBuilder::new(order_type)
            .instrument_id(instrument.id())
            .side(OrderSide::Buy)
            .quantity(Quantity::from("10.0"))
            .build(),
    };
    let report = make_test_report(
        instrument.id(),
        order_type,
        OrderStatus::Filled,
        "10.0",
        post_only,
    );

    let (_, liquidity_side) = inferred_fill_price_and_liquidity(
        &order,
        &report,
        &InstrumentAny::CryptoPerpetual(instrument),
    )
    .expect("price resolves from the report avg_px");

    assert_eq!(
        liquidity_side, expected,
        "order_type={order_type}, post_only={post_only}"
    );
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_prefers_report_avg_px() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = Some(dec!(123.45));
    report.price = Some(Price::from("111.11"));

    let (last_px, _) = inferred_fill_price_and_liquidity(
        &order,
        &report,
        &InstrumentAny::CryptoPerpetual(instrument),
    )
    .expect("avg_px resolves");

    assert_eq!(last_px, Price::from("123.45"));
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_falls_back_to_report_price() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = None;
    report.price = Some(Price::from("111.11"));

    let (last_px, _) = inferred_fill_price_and_liquidity(
        &order,
        &report,
        &InstrumentAny::CryptoPerpetual(instrument),
    )
    .expect("report price resolves");

    assert_eq!(last_px, Price::from("111.11"));
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_falls_back_to_order_price() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = None;
    report.price = None;

    let (last_px, _) = inferred_fill_price_and_liquidity(
        &order,
        &report,
        &InstrumentAny::CryptoPerpetual(instrument),
    )
    .expect("order price resolves");

    assert_eq!(last_px, Price::from("100.00"));
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_none_without_any_price() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Market)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .build();
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Market,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.avg_px = None;
    report.price = None;

    assert!(
        inferred_fill_price_and_liquidity(
            &order,
            &report,
            &InstrumentAny::CryptoPerpetual(instrument),
        )
        .is_none()
    );
}

#[rstest]
fn test_inferred_fill_price_and_liquidity_matches_emitted_fill() {
    let instrument = crypto_perpetual_ethusdt();
    let order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
        .post_only(true)
        .build();
    let report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        true,
    );
    let instrument_any = InstrumentAny::CryptoPerpetual(instrument);

    let (last_px, liquidity_side) =
        inferred_fill_price_and_liquidity(&order, &report, &instrument_any)
            .expect("price resolves");
    let event = create_inferred_fill_for_qty(
        &order,
        &report,
        &AccountId::from("TEST-001"),
        &instrument_any,
        Quantity::from("5.0"),
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("fill is emitted");

    let filled = match event {
        OrderEventAny::Filled(f) => f,
        _ => panic!("Expected Filled event"),
    };

    assert_eq!(filled.last_px, last_px);
    assert_eq!(filled.liquidity_side, liquidity_side);
}

#[rstest]
fn test_incremental_inferred_fill_price_and_liquidity_matches_emitted_fill() {
    let instrument = InstrumentAny::CryptoPerpetual(crypto_perpetual_ethusdt());
    let account_id = AccountId::from("TEST-001");
    let venue_order_id = VenueOrderId::from("V-INCREMENTAL");
    let mut order = OrderTestBuilder::new(OrderType::Limit)
        .instrument_id(instrument.id())
        .side(OrderSide::Buy)
        .quantity(Quantity::from("10.0"))
        .price(Price::from("100.00"))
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
                .trade_id(TradeId::from("T-BOOKED"))
                .order_side(OrderSide::Buy)
                .order_type(OrderType::Limit)
                .last_qty(Quantity::from("4.0"))
                .last_px(Price::from("100.00"))
                .currency(instrument.quote_currency())
                .build(),
        ))
        .expect("booked fill applies");
    let mut report = make_test_report(
        instrument.id(),
        OrderType::Limit,
        OrderStatus::Filled,
        "10.0",
        false,
    );
    report.quantity = Quantity::from("10.0");
    report.avg_px = Some(dec!(60.0));

    let (last_px, liquidity_side) =
        incremental_inferred_fill_price_and_liquidity(&order, &report, &instrument)
            .expect("incremental price resolves");
    let event = create_incremental_inferred_fill(
        &order,
        &report,
        &account_id,
        &instrument,
        UnixNanos::from(2_000_000),
        None,
    )
    .expect("incremental fill is emitted");
    let OrderEventAny::Filled(filled) = event else {
        panic!("expected Filled event");
    };

    assert_eq!(
        last_px,
        Price::from_decimal_dp(dec!(33.3333333333333333), FIXED_PRECISION).unwrap()
    );
    assert_eq!(filled.last_px, last_px);
    assert_eq!(filled.liquidity_side, liquidity_side);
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
