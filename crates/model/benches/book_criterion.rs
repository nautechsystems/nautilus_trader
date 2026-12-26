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

use std::hint::black_box;

use criterion::{BatchSize, BenchmarkId, Criterion, Throughput, criterion_group, criterion_main};
use nautilus_model::{
    data::{BookOrder, OrderBookDelta},
    enums::{BookAction, BookType, OrderSide, RecordFlag},
    identifiers::InstrumentId,
    orderbook::OrderBook,
    types::{Price, Quantity},
};
use rust_decimal::Decimal;
use rust_decimal_macros::dec;

const DEPTH: u64 = 64;

fn bench_book(c: &mut Criterion) {
    let l2 = populated_book(BookType::L2_MBP, 1);
    let l3 = populated_book(BookType::L3_MBO, 4);
    let mut snapshots = c.benchmark_group("book/to_deltas");

    for (name, book) in [("l2", &l2), ("l3", &l3)] {
        let ts_event = book.ts_last;
        let ts_init = (book.sequence + 1).into();
        let deltas = book.to_deltas(ts_event, ts_init);
        let expected = book
            .bids(None)
            .chain(book.asks(None))
            .flat_map(|level| level.iter());
        let clear = OrderBookDelta::clear(book.instrument_id, book.sequence, ts_event, ts_init);
        assert_eq!(deltas.deltas[0], clear);
        assert_eq!(deltas.sequence, book.sequence);
        assert_eq!(deltas.ts_event, ts_event);
        assert_eq!(deltas.ts_init, ts_init);
        assert_eq!(
            deltas.flags,
            RecordFlag::F_SNAPSHOT as u8 | RecordFlag::F_LAST as u8
        );

        let emitted = deltas.deltas[1..].iter().map(|delta| {
            assert_eq!(delta.action, BookAction::Add);
            order_fields(&delta.order)
        });

        assert!(emitted.eq(expected.map(order_fields)));

        snapshots.throughput(Throughput::Elements(deltas.deltas.len() as u64));
        snapshots.bench_function(BenchmarkId::new(name, DEPTH), |b| {
            b.iter_batched(
                || (),
                |()| black_box(book).to_deltas(black_box(ts_event), black_box(ts_init)),
                BatchSize::PerIteration,
            );
        });
    }

    snapshots.finish();

    // Delete the head and re-add at the tail without removing the level.
    let price = l3.best_bid_price().expect("populated bid ladder");
    let orders: [BookOrder; 4] = l3
        .get_orders_at_level(price, OrderSide::Sell)
        .try_into()
        .expect("four orders share the best bid");

    let delete_reinsert = |book: &mut OrderBook, order| {
        let sequence = book.sequence + 1;
        book.delete(order, 0, sequence, sequence.into());
        let sequence = sequence + 1;
        book.add(order, 0, sequence, sequence.into());
    };

    let mut verified = l3.clone();
    delete_reinsert(&mut verified, orders[0]);
    let rotated = verified.get_orders_at_level(price, OrderSide::Sell);
    let mut expected = orders;
    expected.rotate_left(1);
    assert!(
        rotated
            .iter()
            .map(order_fields)
            .eq(expected.iter().map(order_fields))
    );
    assert_eq!(
        (verified.sequence, verified.update_count),
        (l3.sequence + 2, l3.update_count + 2)
    );
    assert_eq!(verified.ts_last.as_u64(), l3.sequence + 2);

    c.bench_function("book/delete_reinsert_l3", |b| {
        let mut book = l3.clone();
        let mut index = 0;
        b.iter(|| {
            let order = black_box(orders[index]);
            index = (index + 1) % orders.len();
            delete_reinsert(black_box(&mut book), order);
        });
    });

    let mut grouping = c.benchmark_group("book/group");
    let fine_counts = [1; DEPTH as usize];
    let wide_counts = [11, 20, 20, 13];

    for (name, width, first_ask, depth, counts) in [
        (
            "fine",
            dec!(0.01),
            dec!(100.50),
            None,
            fine_counts.as_slice(),
        ),
        (
            "wide",
            dec!(0.20),
            dec!(100.60),
            None,
            wide_counts.as_slice(),
        ),
        (
            "wide_depth_one",
            dec!(0.20),
            dec!(100.60),
            Some(1),
            &wide_counts[..1],
        ),
    ] {
        let bids = l3.group_bids(width, depth);
        let asks = l3.group_asks(width, depth);
        assert_eq!((bids.len(), asks.len()), (counts.len(), counts.len()));

        for (i, count) in counts.iter().enumerate() {
            let ask = first_ask + width * Decimal::from(i);
            let bid = dec!(200) - ask;
            let size = Decimal::from(14 * count);
            assert_eq!(bids.get_index(i), Some((&bid, &size)));
            assert_eq!(asks.get_index(i), Some((&ask, &size)));
        }

        grouping.bench_function(name, |b| {
            b.iter_batched(
                || (),
                |()| {
                    let width = black_box(width);
                    let book = black_box(&l3);
                    (book.group_bids(width, depth), book.group_asks(width, depth))
                },
                BatchSize::NumIterations(16),
            );
        });
    }

    grouping.finish();
}

fn populated_book(book_type: BookType, orders_per_level: u64) -> OrderBook {
    let instrument_id = InstrumentId::from("AAPL.XNAS");
    let mut book = OrderBook::new(instrument_id, book_type);

    for (side, start, step) in [(OrderSide::Buy, 9_950, -1), (OrderSide::Sell, 10_050, 1)] {
        for level in 0..DEPTH {
            let price = Price::from_mantissa_exponent(start + step * level as i64, -2, 2);

            for index in 0..orders_per_level {
                let sequence = book.sequence + 1;
                let size = Quantity::from(2 + index);
                let order = BookOrder::new(side, price, size, sequence);
                book.add(order, 0, sequence, sequence.into());
            }
        }
    }

    book
}

fn order_fields(order: &BookOrder) -> (Option<OrderSide>, Price, Quantity, u64) {
    (order.side, order.price, order.size, order.order_id)
}

criterion_group!(benches, bench_book);
criterion_main!(benches);
