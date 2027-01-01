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

//! Order book maintenance and matching queries on a populated book, plus the own book audit that
//! runs against the open orders in the cache.

use std::hint::black_box;

use ahash::AHashSet;
use criterion::{BatchSize, BenchmarkId, Criterion, criterion_group, criterion_main};
use nautilus_core::UnixNanos;
use nautilus_model::{
    data::BookOrder,
    enums::{BookType, OrderSide, OrderStatus, OrderType, TimeInForce},
    identifiers::{ClientOrderId, InstrumentId, TraderId},
    orderbook::{OrderBook, OwnBookOrder, analysis::book_check_integrity, own::OwnOrderBook},
    types::{Price, Quantity},
};

const DEPTH: i64 = 64;
const CROSSED_LEVELS: usize = 8;

fn price(cents: i64) -> Price {
    Price::from_mantissa_exponent(cents, -2, 2)
}

fn populated_book(best_bid: i64, best_ask: i64) -> OrderBook {
    let mut book = OrderBook::new(InstrumentId::from("AAPL.XNAS"), BookType::L2_MBP);

    for (side, start, step) in [
        (OrderSide::Buy, best_bid, -1),
        (OrderSide::Sell, best_ask, 1),
    ] {
        for level in 0..DEPTH {
            let sequence = book.sequence + 1;
            let order = BookOrder::new(side, price(start + step * level), Quantity::from(5), 0);
            book.add(order, 0, sequence, sequence.into());
        }
    }

    book
}

fn bench_queries(c: &mut Criterion) {
    let book = populated_book(9_999, 10_001);
    let limit = price(10_000 + CROSSED_LEVELS as i64);
    let quantity = Quantity::from(5 * CROSSED_LEVELS as u64);
    let order = BookOrder::new(OrderSide::Buy, limit, quantity, 1);

    let fills = book.simulate_fills(&order);
    assert_eq!(fills.len(), CROSSED_LEVELS);
    assert_eq!(book.get_all_crossed_levels(OrderSide::Buy, limit, 0), fills);
    assert_eq!(
        book.get_quantity_at_level(limit, OrderSide::Buy, 0),
        Quantity::from(5)
    );
    book_check_integrity(&book).unwrap();

    c.bench_function("book_queries/simulate_fills", |b| {
        b.iter(|| black_box(&book).simulate_fills(black_box(&order)));
    });

    c.bench_function("book_queries/crossed_levels", |b| {
        b.iter(|| black_box(&book).get_all_crossed_levels(OrderSide::Buy, black_box(limit), 0));
    });

    c.bench_function("book_queries/quantity_at_level", |b| {
        b.iter(|| black_box(&book).get_quantity_at_level(black_box(limit), OrderSide::Buy, 0));
    });

    c.bench_function("book_queries/check_integrity", |b| {
        b.iter(|| book_check_integrity(black_box(&book)));
    });
}

fn bench_clear_stale_levels(c: &mut Criterion) {
    let clean = populated_book(9_999, 10_001);
    let crossed = populated_book(10_000 + CROSSED_LEVELS as i64 - 1, 10_000);
    let removed = crossed.clone().clear_stale_levels(None).unwrap();
    assert_eq!(removed.len(), 2 * CROSSED_LEVELS);
    assert!(clean.clone().clear_stale_levels(None).is_none());

    let mut group = c.benchmark_group("book_queries/clear_stale_levels");
    for (name, book) in [("clean", &clean), ("crossed", &crossed)] {
        group.bench_function(name, |b| {
            b.iter_batched_ref(
                || book.clone(),
                |book| book.clear_stale_levels(black_box(None)),
                BatchSize::SmallInput,
            );
        });
    }

    group.finish();
}

fn bench_own_book_audit(c: &mut Criterion) {
    let trader_id = TraderId::from("TRADER-001");
    let mut group = c.benchmark_group("own_book/audit_open_orders");

    for count in [16_u64, 256] {
        let mut book = OwnOrderBook::new(InstrumentId::from("AAPL.XNAS"));
        let mut open_ids = AHashSet::new();

        for index in 0..count {
            let id = ClientOrderId::from(format!("O-{index}").as_str());

            let (side, cents) = if index % 2 == 0 {
                (OrderSide::Buy, 9_999 - (index % 32) as i64)
            } else {
                (OrderSide::Sell, 10_001 + (index % 32) as i64)
            };

            book.add(OwnBookOrder::new(
                trader_id,
                id,
                None,
                side,
                price(cents),
                Quantity::from(5),
                OrderType::Limit,
                TimeInForce::Gtc,
                OrderStatus::Accepted,
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
                UnixNanos::default(),
            ));
            open_ids.insert(id);
        }

        let mut verified = book.clone();
        verified.audit_open_orders(&open_ids);
        assert!(open_ids.iter().all(|id| verified.is_order_in_book(id)));

        // The usual audit finds nothing to remove, so the book can be reused
        group.bench_function(BenchmarkId::from_parameter(count), |b| {
            b.iter(|| book.audit_open_orders(black_box(&open_ids)));
        });
    }

    group.finish();
}

criterion_group!(
    benches,
    bench_queries,
    bench_clear_stale_levels,
    bench_own_book_audit
);
criterion_main!(benches);
