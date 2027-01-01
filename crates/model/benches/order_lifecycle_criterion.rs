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

//! Order state changes outside the plain fill path: venue command cycles, fill voids, and
//! corrected fill prices.

use std::hint::black_box;

use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    enums::{LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce},
    events::{
        OrderAccepted, OrderCancelRejected, OrderEventAny, OrderFillVoided, OrderFilled,
        OrderModifyRejected, OrderPendingCancel, OrderPendingUpdate, OrderSubmitted,
    },
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, StrategyId, TradeId, TraderId, VenueOrderId,
    },
    orders::{MarketOrder, Order},
    types::{Currency, Price, Quantity},
};
use ustr::Ustr;

// Below and above the history length at which the order indexes its trade IDs
const FILL_COUNTS: [u64; 2] = [8, 1024];

struct Ids {
    trader: TraderId,
    strategy: StrategyId,
    instrument: InstrumentId,
    order: ClientOrderId,
    venue_order: VenueOrderId,
    account: AccountId,
}

impl Ids {
    fn new() -> Self {
        Self {
            trader: TraderId::from("TRADER-001"),
            strategy: StrategyId::from("S-001"),
            instrument: InstrumentId::from("ETHUSDT-PERP.BINANCE"),
            order: ClientOrderId::from("O-19700101-000000-001-001-1"),
            venue_order: VenueOrderId::from("1"),
            account: AccountId::from("SIM-001"),
        }
    }

    fn submitted(&self) -> OrderEventAny {
        OrderEventAny::Submitted(OrderSubmitted::new(
            self.trader,
            self.strategy,
            self.instrument,
            self.order,
            self.account,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        ))
    }

    fn accepted(&self) -> OrderEventAny {
        OrderEventAny::Accepted(OrderAccepted::new(
            self.trader,
            self.strategy,
            self.instrument,
            self.order,
            self.venue_order,
            self.account,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
        ))
    }

    fn command_cycle(&self) -> [OrderEventAny; 4] {
        let update_id = Some(UUID4::new());
        let cancel_id = Some(UUID4::new());
        let ts = UnixNanos::from(1);
        let reason = Ustr::from("REJECTED");

        [
            OrderEventAny::PendingUpdate(OrderPendingUpdate::new(
                self.trader,
                self.strategy,
                self.instrument,
                self.order,
                Some(self.account),
                UUID4::new(),
                ts,
                ts,
                false,
                Some(self.venue_order),
                None,
                update_id,
            )),
            OrderEventAny::ModifyRejected(OrderModifyRejected::new(
                self.trader,
                self.strategy,
                self.instrument,
                self.order,
                reason,
                UUID4::new(),
                ts,
                ts,
                false,
                Some(self.venue_order),
                Some(self.account),
                update_id,
            )),
            OrderEventAny::PendingCancel(OrderPendingCancel::new(
                self.trader,
                self.strategy,
                self.instrument,
                self.order,
                Some(self.account),
                UUID4::new(),
                ts,
                ts,
                false,
                Some(self.venue_order),
                cancel_id,
            )),
            OrderEventAny::CancelRejected(OrderCancelRejected::new(
                self.trader,
                self.strategy,
                self.instrument,
                self.order,
                reason,
                UUID4::new(),
                ts,
                ts,
                false,
                Some(self.venue_order),
                Some(self.account),
                cancel_id,
            )),
        ]
    }

    fn filled(&self, index: u64, price: Price) -> OrderEventAny {
        OrderEventAny::Filled(OrderFilled::new(
            self.trader,
            self.strategy,
            self.instrument,
            self.order,
            self.venue_order,
            self.account,
            trade_id(index),
            OrderSide::Buy,
            OrderType::Market,
            Quantity::from(1),
            price,
            Currency::USDT(),
            LiquiditySide::Taker,
            UUID4::new(),
            index.into(),
            index.into(),
            false,
            None,
            None,
            None,
            None,
        ))
    }

    fn fill_voided(&self, index: u64) -> OrderEventAny {
        OrderEventAny::FillVoided(OrderFillVoided::new(
            self.trader,
            self.strategy,
            self.instrument,
            self.order,
            self.venue_order,
            self.account,
            Ustr::from("C-1"),
            trade_id(index),
            Quantity::from(1),
            None,
            OrderSide::Buy,
            OrderType::Market,
            fill_price(index),
            Currency::USDT(),
            LiquiditySide::Taker,
            None,
            None,
            None,
            UUID4::new(),
            UnixNanos::from(1_000),
            UnixNanos::from(1_000),
            false,
            true,
            None,
        ))
    }

    fn order(&self, quantity: u64, fills: u64) -> MarketOrder {
        let mut order = MarketOrder::new(
            self.trader,
            self.strategy,
            self.instrument,
            self.order,
            OrderSide::Buy,
            Quantity::from(quantity),
            TimeInForce::Gtc,
            UUID4::new(),
            UnixNanos::default(),
            false,
            false,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
            None,
        );

        order.apply(self.submitted()).unwrap();
        order.apply(self.accepted()).unwrap();
        for index in 0..fills {
            order.apply(self.filled(index, fill_price(index))).unwrap();
        }

        order
    }
}

fn trade_id(index: u64) -> TradeId {
    TradeId::from(format!("TRADE-{index}").as_str())
}

fn fill_price(index: u64) -> Price {
    Price::from_mantissa_exponent(100_001 + (index % 6) as i64, -5, 5)
}

fn apply_all(order: &mut MarketOrder, events: &[OrderEventAny]) {
    for event in events {
        order.apply(black_box(event.clone())).unwrap();
    }
}

fn bench_command_cycle(c: &mut Criterion) {
    let ids = Ids::new();
    let order = ids.order(10, 0);
    let events = ids.command_cycle();

    let mut verified = order.clone();
    apply_all(&mut verified, &events);
    assert_eq!(verified.status(), OrderStatus::Accepted);
    assert_eq!(verified.event_count(), order.event_count() + events.len());

    c.bench_function("order_lifecycle/rejected_commands", |b| {
        b.iter_batched_ref(
            || order.clone(),
            |order| apply_all(order, &events),
            BatchSize::SmallInput,
        );
    });
}

fn bench_fill_corrections(c: &mut Criterion) {
    let ids = Ids::new();
    let mut group = c.benchmark_group("order_lifecycle");

    for count in FILL_COUNTS {
        let order = ids.order(count + 1, count);
        let voided = [ids.fill_voided(0)];
        let restated = [ids.filled(0, Price::from("1.50000"))];

        let mut verified = order.clone();
        apply_all(&mut verified, &voided);
        assert_eq!(verified.filled_qty(), Quantity::from(count - 1));
        let mut verified = order.clone();
        apply_all(&mut verified, &restated);
        assert_eq!(verified.filled_qty(), Quantity::from(count));
        assert!(verified.avg_px() > order.avg_px());

        for (name, events) in [("fill_void", &voided), ("fill_price_restated", &restated)] {
            group.bench_with_input(BenchmarkId::new(name, count), events, |b, events| {
                b.iter_batched_ref(
                    || order.clone(),
                    |order| apply_all(order, events),
                    BatchSize::SmallInput,
                );
            });
        }
    }

    group.finish();
}

criterion_group!(benches, bench_command_cycle, bench_fill_corrections);
criterion_main!(benches);
