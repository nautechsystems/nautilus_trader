// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Merges interleaved book frames, one batch per frame as in streaming replay.
//! The static case merges the same timestamps without polling sources.

use std::{collections::VecDeque, hint::black_box};

use criterion::{BatchSize, Criterion, Throughput, criterion_group, criterion_main};
use nautilus_data::replay::{DataIterator, ReplayBatch, ReplayPoll, ReplaySource};
use nautilus_model::{
    data::{Data, OrderBookDelta, OrderBookDeltas},
    identifiers::InstrumentId,
};

const FRAMES: u64 = 2_048;

struct BookSource(VecDeque<ReplayBatch>);

impl ReplaySource for BookSource {
    fn poll_batch(&mut self) -> anyhow::Result<ReplayPoll<ReplayBatch>> {
        Ok(self
            .0
            .pop_front()
            .map_or(ReplayPoll::Complete, ReplayPoll::Ready))
    }
}

fn book_replay(streams: usize, streaming: bool) -> DataIterator {
    let mut it = DataIterator::new();

    for i in 0..streams {
        let name = format!("BOOK{i}.SIM");
        let id = InstrumentId::from(name.as_str());
        let frames = (i as u64..FRAMES).step_by(streams).map(|ts| {
            let delta = OrderBookDelta::clear(id, ts, ts.into(), ts.into());
            Box::new(OrderBookDeltas::new(id, vec![delta]))
        });

        if streaming {
            let source = BookSource(frames.map(ReplayBatch::from_book_deltas).collect());
            it.add_source(&name, Box::new(source), true).unwrap();
        } else {
            let data = frames.map(Data::BookDeltas).collect();
            it.add_data(&name, data, true);
        }
    }
    it
}

fn bench_book_replay(c: &mut Criterion) {
    let mut group = c.benchmark_group("replay/book_frames");
    group.throughput(Throughput::Elements(FRAMES));

    for (name, streams, streaming) in [
        ("single", 1, true),
        ("multi", 32, true),
        ("static", 32, false),
    ] {
        let mut it = book_replay(streams, streaming);
        for ts in 0..FRAMES {
            let ReplayPoll::Ready((Data::BookDeltas(frame), _)) = it.next_stream_item().unwrap()
            else {
                panic!("expected a book frame");
            };
            assert_eq!(frame.ts_init.as_u64(), ts);
        }
        assert_eq!(it.next_stream_item().unwrap(), ReplayPoll::Complete);

        group.bench_function(name, |b| {
            b.iter_batched_ref(
                || book_replay(streams, streaming),
                |it| {
                    while let ReplayPoll::Ready(item) = it.next_stream_item().unwrap() {
                        black_box(item);
                    }
                },
                BatchSize::PerIteration,
            );
        });
    }
    group.finish();
}

criterion_group!(benches, bench_book_replay);
criterion_main!(benches);
