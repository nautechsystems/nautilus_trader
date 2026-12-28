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

#[path = "../../common/replay.rs"]
mod fixtures;
mod ordering;
mod pending;
mod refill;
mod reset;
mod sources;

use nautilus_core::UnixNanos;
use nautilus_data::replay::{DataIterator, ReplayBatch, ReplayKey, ReplayPoll, ReplaySource};
use nautilus_model::{
    data::{
        Bar, Data, HasTsInit, OrderBookDeltas,
        stubs::{stub_bar, stub_trade_ethusdt_buy},
    },
    identifiers::InstrumentId,
};

use self::fixtures::Step;

fn pending_ts(ts: u64) -> Step {
    Step::Pending(Some(ReplayKey::lowest(ts.into())))
}

fn trade(id: &str, ts: u64) -> Data {
    let mut trade = stub_trade_ethusdt_buy();
    trade.instrument_id = InstrumentId::from(id);
    trade.ts_event = UnixNanos::from(ts);
    trade.ts_init = UnixNanos::from(ts);
    Data::Trade(trade)
}

fn bar_at(ts: u64) -> Bar {
    let mut bar = stub_bar();
    bar.ts_event = UnixNanos::from(ts);
    bar.ts_init = UnixNanos::from(ts);
    bar
}

fn collect_sequence(it: &mut DataIterator) -> Vec<(InstrumentId, UnixNanos)> {
    let mut sequence = Vec::new();
    while let ReplayPoll::Ready(data) = it.peek().unwrap() {
        sequence.push((data.instrument_id(), data.ts_init()));
        it.advance();
    }

    sequence
}

fn collect_ts(it: &mut DataIterator) -> Vec<u64> {
    let mut ts = Vec::new();
    while let ReplayPoll::Ready(data) = it.next().unwrap() {
        ts.push(data.ts_init().as_u64());
    }

    ts
}

fn assert_book_deltas_eq(actual: &OrderBookDeltas, expected: &OrderBookDeltas) {
    assert_eq!(actual.instrument_id, expected.instrument_id);
    assert_eq!(actual.deltas, expected.deltas);
    assert_eq!(actual.flags, expected.flags);
    assert_eq!(actual.sequence, expected.sequence);
    assert_eq!(actual.ts_event, expected.ts_event);
    assert_eq!(actual.ts_init, expected.ts_init);
}
