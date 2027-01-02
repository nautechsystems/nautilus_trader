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

//! Conversions a Python strategy pays for: domain objects to and from dictionaries, and Python
//! quote objects to Rust data.

use std::hint::black_box;

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use nautilus_core::{UUID4, UnixNanos};
use nautilus_model::{
    data::QuoteTick,
    enums::{LiquiditySide, OrderSide, OrderType, TimeInForce},
    events::{OrderAccepted, OrderEventAny, OrderFilled, OrderSubmitted},
    identifiers::{
        AccountId, ClientOrderId, InstrumentId, PositionId, StrategyId, TradeId, TraderId,
        VenueOrderId,
    },
    orders::{MarketOrder, Order},
    python::data::pyobjects_to_quotes,
    types::{Currency, Money, Price, Quantity},
};
use pyo3::{IntoPyObjectExt, prelude::*};

const QUOTES: u64 = 1_000;

fn fill() -> OrderFilled {
    OrderFilled::new(
        TraderId::from("TRADER-001"),
        StrategyId::from("S-001"),
        InstrumentId::from("ETHUSDT-PERP.BINANCE"),
        ClientOrderId::from("O-1"),
        VenueOrderId::from("1"),
        AccountId::from("SIM-001"),
        TradeId::from("T-1"),
        OrderSide::Buy,
        OrderType::Market,
        Quantity::from(1),
        Price::from("2500.25"),
        Currency::USDT(),
        LiquiditySide::Taker,
        UUID4::new(),
        UnixNanos::from(1),
        UnixNanos::from(2),
        false,
        Some(PositionId::from("P-1")),
        Some(Money::from("1.25 USDT")),
        None,
        None,
    )
}

fn filled_order(fill: OrderFilled) -> MarketOrder {
    let mut order = MarketOrder::new(
        fill.trader_id,
        fill.strategy_id,
        fill.instrument_id,
        fill.client_order_id,
        OrderSide::Buy,
        Quantity::from(1),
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

    for event in [
        OrderEventAny::Submitted(OrderSubmitted::new(
            fill.trader_id,
            fill.strategy_id,
            fill.instrument_id,
            fill.client_order_id,
            fill.account_id,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            None,
        )),
        OrderEventAny::Accepted(OrderAccepted::new(
            fill.trader_id,
            fill.strategy_id,
            fill.instrument_id,
            fill.client_order_id,
            fill.venue_order_id,
            fill.account_id,
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
            false,
            None,
        )),
        OrderEventAny::Filled(fill),
    ] {
        order.apply(event).unwrap();
    }

    order
}

fn bench_dictionaries(c: &mut Criterion) {
    let fill = fill();
    let order = filled_order(fill.clone());

    Python::initialize();
    Python::attach(|py| {
        let event = fill.clone().into_bound_py_any(py).unwrap();
        let order = order.into_bound_py_any(py).unwrap();
        let values = event.call_method0("to_dict").unwrap();
        let class = event.get_type();
        let restored: OrderFilled = class
            .call_method1("from_dict", (&values,))
            .unwrap()
            .extract()
            .unwrap();
        assert_eq!(restored, fill);

        let order_values = order.call_method0("to_dict").unwrap();
        for (key, expected) in [
            ("status", "FILLED"),
            ("filled_qty", "1"),
            ("avg_px", "2500.25"),
        ] {
            let value: String = order_values.get_item(key).unwrap().extract().unwrap();
            assert_eq!(value, expected);
        }

        c.bench_function("python/order_filled_to_dict", |b| {
            b.iter(|| black_box(&event).call_method0("to_dict").unwrap());
        });

        c.bench_function("python/order_filled_from_dict", |b| {
            b.iter(|| {
                class
                    .call_method1("from_dict", (black_box(&values),))
                    .unwrap()
            });
        });

        c.bench_function("python/market_order_to_dict", |b| {
            b.iter(|| black_box(&order).call_method0("to_dict").unwrap());
        });
    });
}

fn bench_quotes(c: &mut Criterion) {
    let quotes: Vec<QuoteTick> = (0..QUOTES)
        .map(|index| {
            QuoteTick::new(
                InstrumentId::from("ETHUSDT-PERP.BINANCE"),
                Price::from("2500.25"),
                Price::from("2500.50"),
                Quantity::from(1),
                Quantity::from(2),
                index.into(),
                index.into(),
            )
        })
        .collect();

    Python::initialize();
    Python::attach(|py| {
        let objects: Vec<Bound<'_, PyAny>> = quotes
            .iter()
            .map(|quote| quote.into_bound_py_any(py).unwrap())
            .collect();
        assert_eq!(pyobjects_to_quotes(objects.clone()).unwrap(), quotes);

        let mut group = c.benchmark_group("python/pyobjects_to_quotes");
        group.throughput(Throughput::Elements(QUOTES));
        group.bench_function(QUOTES.to_string(), |b| {
            b.iter_batched(
                || objects.clone(),
                |objects| pyobjects_to_quotes(objects).unwrap(),
                BatchSize::SmallInput,
            );
        });

        group.finish();
    });
}

criterion_group!(benches, bench_dictionaries, bench_quotes);
criterion_main!(benches);
