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

mod amendments;
mod continuous;
mod external;
mod fill_voids;
mod fills;
#[path = "../../common/reconciliation.rs"]
mod fixtures;
mod ids;
mod inferred_fills;
mod mass_status;
mod orders;
mod positions;
mod proptests;

use nautilus_core::{UUID4, UnixNanos};
use nautilus_execution::reconciliation::{
    calculate_reconciliation_price, check_position_reconciliation,
    create_incremental_inferred_fill, create_inferred_fill_for_qty,
    create_inferred_reconciliation_trade_id, create_position_reconciliation_venue_order_id,
    create_reconciliation_rejected, create_reconciliation_triggered,
    generate_external_order_status_events, generate_reconciliation_order_events,
    generate_reconciliation_order_pre_fill_events, generate_reconciliation_order_snapshot_events,
    incremental_inferred_fill_price_and_liquidity, inferred_fill_price_and_liquidity,
    inferred_reconciliation_trade_ids, initialize_external_order_price,
    is_inferred_reconciliation_trade_id_format, position_prices_match,
    process_mass_status_for_reconciliation,
    process_mass_status_for_reconciliation_without_synthetic_reports, reconcile_fill_report,
    reconcile_order_report, should_reconciliation_update,
};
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
            audusd_sim, btcusd_bybit, crypto_perpetual_ethusdt, currency_pair_btcusdt,
            futures_spread_es,
        },
    },
    orders::{
        Order, OrderAny, OrderTestBuilder, RECONCILIATION_PRICE_UNKNOWN_TAG,
        stubs::{OrderFilledTestBuilder, TestOrderEventStubs, TestOrderStubs},
    },
    reports::{ExecutionMassStatus, FillReport, OrderStatusReport, PositionStatusReport},
    types::{Currency, Money, Price, Quantity, fixed::FIXED_PRECISION},
};
use rstest::rstest;
use rust_decimal::Decimal;
use rust_decimal_macros::dec;
use ustr::Ustr;
use uuid::Uuid;

use self::fixtures::*;

#[expect(clippy::too_many_arguments)]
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

#[expect(clippy::too_many_arguments)]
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

fn apply_events(order: &OrderAny, events: &[OrderEventAny]) -> OrderAny {
    let mut working = order.clone();
    for event in events {
        working
            .apply(event.clone())
            .expect("reconciliation event must apply cleanly");
    }

    working
}
