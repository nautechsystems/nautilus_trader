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

use std::{hint::black_box, sync::Arc};

use criterion::{Criterion, Throughput};
use nautilus_common::{live::dst::time::Instant, messages::DataEvent};
use nautilus_core::UnixNanos;
use nautilus_live::book::snapshot::SnapshotGate;
use nautilus_model::{
    data::{Data, OrderBookDelta, OrderBookDeltas},
    enums::{
        BookAction::{self, Delete, Update},
        OrderSide::{self, Buy, Sell},
        RecordFlag,
    },
    identifiers::InstrumentId,
    types::{Price, Quantity},
};
use rust_decimal::Decimal;

use super::{super::linear_instrument, MarketDataStream, TS_INIT};
use crate::{
    common::enums::BybitProductType,
    websocket::{
        client::BookSubscription,
        messages::{BybitWsFrame, BybitWsMessage},
        parse_bybit_ws_frame,
    },
};

const DEPTH: usize = 50;
const SNAPSHOT: &str = include_str!("../common/orderbook_snapshot.json");
const DELTA: &str = include_str!("../common/orderbook_delta.json");
const F_SNAPSHOT: u8 = RecordFlag::F_SNAPSHOT as u8;
const F_MBP: u8 = RecordFlag::F_MBP as u8;
const F_LAST: u8 = RecordFlag::F_LAST as u8;

pub(crate) fn bench_book_deltas(c: &mut Criterion) {
    let instrument_id = InstrumentId::from("BTCUSDT-LINEAR.BYBIT");
    let mut stream = MarketDataStream::new(linear_instrument(), BybitProductType::Linear);
    stream
        .client
        .book_subscriptions
        .insert(instrument_id, Arc::new(BookSubscription::new(DEPTH as u32)));
    stream.client.book_sync.record_subscription(
        instrument_id,
        Instant::now(),
        SnapshotGate::default(),
    );

    let frames = [SNAPSHOT, DELTA];

    // Each replacement snapshot resets the update ID before replaying its delta
    for _ in 0..2 {
        let snapshot = receive_book_deltas(&mut stream, SNAPSHOT);
        assert_snapshot(&snapshot, instrument_id);
        assert_eq!(
            stream.receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );

        let delta = receive_book_deltas(&mut stream, DELTA);
        assert_delta(&delta, instrument_id);
        assert_eq!(
            stream.receiver.try_recv().unwrap_err(),
            tokio::sync::mpsc::error::TryRecvError::Empty
        );
    }

    let mut group = c.benchmark_group("bybit/book_deltas");
    group.throughput(Throughput::Elements(frames.len() as u64));
    group.bench_function("snapshot_and_delta", |b| {
        b.iter(|| {
            for frame in black_box(frames) {
                black_box(receive_book_deltas(&mut stream, frame));
            }
        });
    });

    group.finish();
}

#[expect(
    clippy::unnecessary_box_returns,
    reason = "the benchmark consumes the boxed payload delivered by the data handler"
)]
fn receive_book_deltas(stream: &mut MarketDataStream, frame: &str) -> Box<OrderBookDeltas> {
    let value = serde_json::from_str(frame).unwrap();

    let BybitWsFrame::Orderbook(message) = parse_bybit_ws_frame(value) else {
        panic!("Expected an order book frame");
    };

    stream.handle(&BybitWsMessage::Orderbook(message));

    let DataEvent::Data(Data::BookDeltas(deltas)) = stream.receiver.try_recv().unwrap() else {
        panic!("Expected book deltas");
    };

    deltas
}

fn assert_snapshot(snapshot: &OrderBookDeltas, instrument_id: InstrumentId) {
    assert_batch(
        snapshot,
        instrument_id,
        385_103_428_705,
        UnixNanos::new(1_765_626_417_017_000_000),
        true,
        2 * DEPTH + 1,
    );

    assert_level(
        &snapshot.deltas[0],
        BookAction::Clear,
        None,
        Price::from("0"),
        Quantity::from("0"),
        0,
    );

    for index in 0..DEPTH {
        let offset = index as i64;
        assert_level(
            &snapshot.deltas[1 + index],
            BookAction::Add,
            Some(OrderSide::Buy),
            Price::from_decimal_dp(Decimal::from(90_250 - offset), 1).unwrap(),
            Quantity::from_decimal_dp(Decimal::new(1275 + 17 * offset, 3), 3).unwrap(),
            94_762_035,
        );
        assert_level(
            &snapshot.deltas[1 + DEPTH + index],
            BookAction::Add,
            Some(OrderSide::Sell),
            Price::from_decimal_dp(Decimal::from(90_251 + offset), 1).unwrap(),
            Quantity::from_decimal_dp(Decimal::new(851 + 31 * offset, 3), 3).unwrap(),
            94_762_035,
        );
    }
}

fn assert_delta(deltas: &OrderBookDeltas, instrument_id: InstrumentId) {
    let expected = [
        (Delete, Buy, "90250.0", "0.000"),
        (Update, Buy, "90249.0", "0.582"),
        (Update, Buy, "90200.0", "1.087"),
        (Update, Sell, "90250.5", "0.437"),
        (Update, Sell, "90251.0", "2.615"),
        (Delete, Sell, "90300.0", "0.000"),
    ];

    assert_batch(
        deltas,
        instrument_id,
        385_103_428_731,
        UnixNanos::new(1_765_626_417_035_000_000),
        false,
        expected.len(),
    );

    for (delta, (action, side, price, size)) in deltas.deltas.iter().zip(expected) {
        assert_level(
            delta,
            action,
            Some(side),
            Price::from(price),
            Quantity::from(size),
            94_762_036,
        );
    }
}

fn assert_batch(
    batch: &OrderBookDeltas,
    instrument_id: InstrumentId,
    sequence: u64,
    ts_event: UnixNanos,
    is_snapshot: bool,
    count: usize,
) {
    let snapshot_flag = if is_snapshot { F_SNAPSHOT } else { 0 };

    assert_eq!(batch.instrument_id, instrument_id);
    assert_eq!(batch.sequence, sequence);
    assert_eq!(batch.ts_event, ts_event);
    assert_eq!(batch.ts_init, TS_INIT);
    assert_eq!(batch.flags, F_MBP | snapshot_flag | F_LAST);
    assert_eq!(batch.deltas.len(), count);

    for (index, delta) in batch.deltas.iter().enumerate() {
        let flags = if is_snapshot && index == 0 {
            F_SNAPSHOT
        } else if index + 1 == count {
            F_MBP | snapshot_flag | F_LAST
        } else {
            F_MBP | snapshot_flag
        };

        assert_eq!(delta.instrument_id, instrument_id);
        assert_eq!(delta.sequence, sequence);
        assert_eq!(delta.ts_event, ts_event);
        assert_eq!(delta.ts_init, TS_INIT);
        assert_eq!(delta.flags, flags);
    }
}

fn assert_level(
    delta: &OrderBookDelta,
    action: BookAction,
    side: Option<OrderSide>,
    price: Price,
    qty: Quantity,
    update_id: u64,
) {
    assert_eq!(delta.action, action);
    assert_eq!(delta.order.side, side);
    assert_eq!(delta.order.price, price);
    assert_eq!(delta.order.price.precision, price.precision);
    assert_eq!(delta.order.size, qty);
    assert_eq!(delta.order.size.precision, qty.precision);
    assert_eq!(delta.order.order_id, update_id);
}
