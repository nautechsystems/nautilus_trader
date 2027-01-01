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

use nautilus_core::UnixNanos;
use nautilus_model::{
    enums::{OrderSide, OrderStatus, OrderType, TimeInForce},
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{
        InstrumentAny,
        stubs::{audusd_sim, binary_option},
    },
    orders::{Order, OrderAny, stubs::TestOrderEventStubs},
    reports::OrderStatusReport,
    types::{Price, Quantity},
};
use proptest::prelude::*;
use rstest::fixture;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

#[fixture]
pub(super) fn instrument() -> InstrumentAny {
    InstrumentAny::CurrencyPair(audusd_sim())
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

pub(super) fn make_test_report(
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

/// A binary option with an explicit `[0.001, 0.999]` price band, as the
/// Polymarket adapter sets, so the inferred-fill price clamp has bounds to apply.
pub(super) fn bounded_binary_option() -> InstrumentAny {
    let mut bo = binary_option();
    bo.max_price = Some(Price::from("0.999"));
    bo.min_price = Some(Price::from("0.001"));
    InstrumentAny::BinaryOption(bo)
}

pub(super) fn create_test_order_report(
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

pub(super) fn order_side_strategy() -> impl Strategy<Value = OrderSide> {
    prop_oneof![Just(OrderSide::Buy), Just(OrderSide::Sell)]
}

pub(super) fn px_decimal() -> impl Strategy<Value = Decimal> {
    (1_i64..=100_000_i64).prop_map(|v| Decimal::new(v, 2))
}
