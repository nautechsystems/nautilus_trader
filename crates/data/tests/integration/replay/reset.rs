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

use std::rc::Rc;

use nautilus_core::UnixNanos;
use nautilus_data::replay::{DataIterator, ReplayBatch, ReplayKey, ReplayPoll, ReplaySource};
use nautilus_model::{
    data::{Data, OrderBookDeltas, stubs::stub_deltas},
    identifiers::InstrumentId,
};
use rstest::rstest;

use super::{
    assert_book_deltas_eq, collect_sequence, collect_ts,
    fixtures::{ScriptSource, Step, quote, ready},
    pending_ts,
};

struct ResettableBookSource {
    template: Box<OrderBookDeltas>,
    pending: Option<Box<OrderBookDeltas>>,
}

impl ResettableBookSource {
    fn new(frame: Box<OrderBookDeltas>) -> Self {
        Self {
            pending: Some(frame.clone()),
            template: frame,
        }
    }
}

impl ReplaySource for ResettableBookSource {
    fn poll_batch(&mut self) -> anyhow::Result<ReplayPoll<ReplayBatch>> {
        Ok(self.pending.take().map_or(ReplayPoll::Complete, |frame| {
            ReplayPoll::Ready(ReplayBatch::from_book_deltas(frame))
        }))
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.pending = Some(self.template.clone());
        Ok(())
    }
}

#[rstest]
fn test_reset_all_cursors_rewinds_static_streams_and_preserves_priorities() {
    let mut it = DataIterator::new();
    it.add_data("append", vec![quote("A.B", 1), quote("A.B", 3)], true);
    it.add_data("prepend", vec![quote("C.D", 1), quote("C.D", 2)], false);

    let expected = vec![
        (InstrumentId::from("C.D"), UnixNanos::from(1)),
        (InstrumentId::from("A.B"), UnixNanos::from(1)),
        (InstrumentId::from("C.D"), UnixNanos::from(2)),
        (InstrumentId::from("A.B"), UnixNanos::from(3)),
    ];

    assert_eq!(collect_sequence(&mut it), expected);
    assert!(it.is_done());

    it.reset_all_cursors().unwrap();
    assert!(!it.is_done());
    assert_eq!(collect_sequence(&mut it), expected);
    assert!(it.is_done());
}

#[rstest]
fn test_reset_all_cursors_rewinds_completed_sources_and_excludes_removed_sources() {
    let mut it = DataIterator::new();
    it.add_source(
        "kept",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![3, 5]),
            Step::Complete,
        ])),
        true,
    )
    .unwrap();
    it.add_source(
        "removed",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![1]),
            Step::Complete,
        ])),
        true,
    )
    .unwrap();

    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 1));
    it.remove_data("removed", true);
    assert_eq!(collect_ts(&mut it), vec![3, 5]);
    assert!(it.is_done());

    it.reset_all_cursors().unwrap();
    assert!(!it.is_done());
    assert_eq!(collect_ts(&mut it), vec![3, 5]);
    assert!(it.is_done());
}

#[rstest]
fn test_reset_all_cursors_defers_source_loading_until_selection() {
    let source = ScriptSource::new(vec![Step::Batch(vec![10]), Step::Complete]);
    let polls = Rc::clone(&source.polls);
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 5)], true);
    it.add_source("source", Box::new(source), true).unwrap();

    assert_eq!(collect_ts(&mut it), vec![5, 10]);
    assert_eq!(polls.get(), 2);

    it.reset_all_cursors().unwrap();
    assert_eq!(polls.get(), 2);
    assert!(!it.is_done());

    it.advance();
    assert_eq!(polls.get(), 2);

    assert_eq!(ready(it.peek()).to_owned_data(), quote("STATIC.SIM", 5));
    assert_eq!(polls.get(), 3);
    assert_eq!(collect_ts(&mut it), vec![5, 10]);
    assert_eq!(polls.get(), 4);
}

#[rstest]
fn test_reset_all_cursors_clears_pending_bounds_and_latched_faults() {
    let mut it = DataIterator::new();
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            pending_ts(100),
            Step::Batch(vec![120]),
            Step::Fail,
        ])),
        true,
    )
    .unwrap();
    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 120));
    let failure = it.next().unwrap_err();
    assert_eq!(failure.to_string(), "scripted source failure");

    it.reset_all_cursors().unwrap();
    assert_eq!(
        it.next().unwrap(),
        ReplayPoll::Pending {
            frontier: Some(ReplayKey::lowest(100.into())),
        }
    );
    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 120));

    let mut bounded = DataIterator::new();
    bounded
        .add_source(
            "bounded",
            Box::new(ScriptSource::new(vec![
                pending_ts(50),
                pending_ts(100),
                Step::Batch(vec![100]),
                Step::Complete,
            ])),
            true,
        )
        .unwrap();
    assert_eq!(
        bounded.next().unwrap(),
        ReplayPoll::Pending {
            frontier: Some(ReplayKey::lowest(100.into())),
        }
    );

    // Reset clears the 100 frontier so the lower 50 frontier is accepted without error
    bounded.reset_all_cursors().unwrap();
    assert_eq!(
        bounded.next().unwrap(),
        ReplayPoll::Pending {
            frontier: Some(ReplayKey::lowest(50.into())),
        }
    );
    assert_eq!(
        bounded.next().unwrap(),
        ReplayPoll::Pending {
            frontier: Some(ReplayKey::lowest(100.into())),
        }
    );
    assert_eq!(ready(bounded.next()), quote("SOURCE.SIM", 100));
    assert_eq!(bounded.next().unwrap(), ReplayPoll::Complete);
}

#[rstest]
fn test_source_reset_failure_blocks_consumption() {
    let source = ScriptSource::new(vec![Step::Batch(vec![10]), Step::Complete]);
    source.reset_fails.set(true);
    let polls = Rc::clone(&source.polls);
    let mut it = DataIterator::new();
    it.add_source("source", Box::new(source), true).unwrap();
    let failure = it.reset_all_cursors().unwrap_err();
    let selection = it.next().unwrap_err();

    assert_eq!(failure.to_string(), "scripted reset failure");
    assert!(selection.to_string().contains("scripted reset failure"));
    assert_eq!(polls.get(), 1);
    assert!(!it.is_done());
}

#[rstest]
fn test_source_reset_retry_recovers_after_partial_reset() {
    let first = ScriptSource::new(vec![Step::Batch(vec![1]), Step::Complete]);
    let second = ScriptSource::new(vec![Step::Batch(vec![2]), Step::Complete]);
    let first_polls = Rc::clone(&first.polls);
    let second_polls = Rc::clone(&second.polls);
    let reset_fails = Rc::clone(&second.reset_fails);
    let mut it = DataIterator::new();
    it.add_source("first", Box::new(first), true).unwrap();
    it.add_source("second", Box::new(second), true).unwrap();
    let initial = collect_ts(&mut it);
    reset_fails.set(true);
    let failure = it.reset_all_cursors().unwrap_err();
    let selection = it.next().unwrap_err();

    assert_eq!(initial, vec![1, 2]);
    assert_eq!(failure.to_string(), "scripted reset failure");
    assert_eq!(
        selection.to_string(),
        "Replay requires a successful reset after failure: scripted reset failure"
    );
    assert_eq!(first_polls.get(), 2);
    assert_eq!(second_polls.get(), 2);
    assert!(!it.is_done());

    reset_fails.set(false);
    it.reset_all_cursors().unwrap();
    let replayed = collect_ts(&mut it);

    assert_eq!(replayed, vec![1, 2]);
    assert_eq!(first_polls.get(), 4);
    assert_eq!(second_polls.get(), 4);
    assert!(it.is_done());
}

#[rstest]
fn test_static_book_frame_consumed_via_next_can_be_reset() {
    let frame = Box::new(stub_deltas());
    let expected = frame.clone();
    let mut it = DataIterator::new();
    it.add_batch("book", ReplayBatch::from_book_deltas(frame), true);

    let Data::BookDeltas(first) = ready(it.next()) else {
        panic!("expected book frame");
    };

    assert_book_deltas_eq(&first, &expected);
    assert!(it.is_done());

    it.reset_all_cursors().unwrap();
    assert!(!it.is_done());

    let Data::BookDeltas(replayed) = ready(it.next()) else {
        panic!("expected book frame");
    };

    assert_book_deltas_eq(&replayed, &expected);
    assert!(it.is_done());
}

#[rstest]
fn test_static_moved_frame_reset_error_preserves_sources_and_static_cursors() {
    let source = ScriptSource::new(vec![Step::Batch(vec![10]), Step::Complete]);
    source.reset_fails.set(true);
    let mut it = DataIterator::new();
    let mut frame = Box::new(stub_deltas());
    frame.ts_init = 2.into();
    it.add_data(
        "static",
        vec![quote("STATIC.SIM", 1), quote("STATIC.SIM", 5)],
        true,
    );
    it.add_batch("book", ReplayBatch::from_book_deltas(frame), true);
    it.add_source("source", Box::new(source), true).unwrap();

    assert_eq!(ready(it.next()), quote("STATIC.SIM", 1));
    let _ = ready(it.next_stream_item());

    let failure = it.reset_all_cursors().unwrap_err();
    assert_eq!(
        failure.to_string(),
        "Cannot reset a consumed static book frame"
    );
    assert_eq!(ready(it.next()), quote("STATIC.SIM", 5));
    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 10));
    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
}

#[rstest]
fn test_source_owned_moved_book_frame_can_be_reset() {
    let frame = Box::new(stub_deltas());
    let expected = frame.clone();
    let mut it = DataIterator::new();
    it.add_source("book", Box::new(ResettableBookSource::new(frame)), true)
        .unwrap();

    let (Data::BookDeltas(first), refill) = ready(it.next_stream_item()) else {
        panic!("expected book frame");
    };

    assert_book_deltas_eq(&first, &expected);
    assert_eq!(refill, None);
    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);

    it.reset_all_cursors().unwrap();

    let (Data::BookDeltas(replayed), refill) = ready(it.next_stream_item()) else {
        panic!("expected book frame");
    };

    assert_book_deltas_eq(&replayed, &expected);
    assert_eq!(refill, None);
    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
    assert!(it.is_done());
}
