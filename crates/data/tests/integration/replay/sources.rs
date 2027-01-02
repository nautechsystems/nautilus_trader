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

use std::{cell::Cell, collections::VecDeque, rc::Rc, sync::Arc};

use nautilus_core::UnixNanos;
use nautilus_data::replay::{DataIterator, ReplayBatch, ReplayKey, ReplayPoll, ReplaySource};
use nautilus_model::{
    data::{BatchView, Data, DataBatch, HasTsInit, QuoteTick, stubs::stub_deltas},
    identifiers::InstrumentId,
};
use rstest::rstest;

use super::{
    assert_book_deltas_eq, collect_sequence, collect_ts,
    fixtures::{ScriptSource, Step, quote, quote_tick, ready},
    pending_ts,
};

struct EventSource(Option<ReplayBatch>);

impl ReplaySource for EventSource {
    fn poll_batch(&mut self) -> anyhow::Result<ReplayPoll<ReplayBatch>> {
        Ok(self
            .0
            .take()
            .map_or(ReplayPoll::Complete, ReplayPoll::Ready))
    }
}

struct BatchQueueSource(VecDeque<ReplayBatch>);

impl ReplaySource for BatchQueueSource {
    fn poll_batch(&mut self) -> anyhow::Result<ReplayPoll<ReplayBatch>> {
        Ok(self
            .0
            .pop_front()
            .map_or(ReplayPoll::Complete, ReplayPoll::Ready))
    }
}

struct DropTrackingSource {
    inner: ScriptSource,
    dropped: Rc<Cell<bool>>,
}

impl DropTrackingSource {
    fn new(steps: Vec<Step>, dropped: Rc<Cell<bool>>) -> Self {
        Self {
            inner: ScriptSource::new(steps),
            dropped,
        }
    }
}

impl ReplaySource for DropTrackingSource {
    fn poll_batch(&mut self) -> anyhow::Result<ReplayPoll<ReplayBatch>> {
        self.inner.poll_batch()
    }

    fn reset(&mut self) -> anyhow::Result<()> {
        self.inner.reset()
    }
}

impl Drop for DropTrackingSource {
    fn drop(&mut self) {
        self.dropped.set(true);
    }
}

#[rstest]
#[case::without_source(false)]
#[case::with_complete_source(true)]
fn test_empty_replay_is_complete(#[case] register_source: bool) {
    let mut it = DataIterator::new();
    if register_source {
        it.add_source(
            "empty",
            Box::new(ScriptSource::new(vec![Step::Complete])),
            true,
        )
        .unwrap();
    }

    assert!(it.is_done());
    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
    assert!(it.is_done());
}

#[rstest]
#[case::poll_error(Step::Fail, "scripted source failure")]
#[case::empty_batch(Step::Batch(vec![]), "empty batch")]
fn test_source_initial_error_preserves_existing_stream_without_faulting(
    #[case] first_step: Step,
    #[case] expected_error: &str,
) {
    let mut it = DataIterator::new();
    it.add_data("source", vec![quote("STATIC.SIM", 7)], false);
    let failure = it
        .add_source(
            "source",
            Box::new(ScriptSource::new(vec![first_step.clone()])),
            true,
        )
        .unwrap_err();
    let retained = ready(it.next());

    assert!(failure.to_string().contains(expected_error));
    assert_eq!(retained, quote("STATIC.SIM", 7));
    assert!(it.is_done());

    let mut empty = DataIterator::new();
    let empty_failure = empty
        .add_source(
            "source",
            Box::new(ScriptSource::new(vec![first_step])),
            true,
        )
        .unwrap_err();
    assert!(empty_failure.to_string().contains(expected_error));
    assert!(empty.is_done());

    empty
        .add_source(
            "source",
            Box::new(ScriptSource::new(vec![
                Step::Batch(vec![9]),
                Step::Complete,
            ])),
            true,
        )
        .unwrap();
    assert_eq!(ready(empty.next()), quote("SOURCE.SIM", 9));
    assert_eq!(empty.next().unwrap(), ReplayPoll::Complete);
    assert!(empty.is_done());
}

#[rstest]
#[case::poll_error(Step::Fail, "scripted source failure")]
#[case::empty_batch(Step::Batch(vec![]), "empty batch")]
#[case::backward_batch(Step::Batch(vec![9]), "moved backward")]
#[case::backward_frontier(pending_ts(9), "frontier backward")]
fn test_source_failures_latch_after_delivering_selected_row(
    #[case] step: Step,
    #[case] message: &str,
) {
    let source = ScriptSource::new(vec![Step::Batch(vec![10]), step]);
    let polls = Rc::clone(&source.polls);
    let mut it = DataIterator::new();
    it.add_source("source", Box::new(source), true).unwrap();
    let first = ready(it.next());
    let before_refill = polls.get();
    let first_failure = it.next().unwrap_err();
    let peek_failure = it.peek().unwrap_err();
    let item_failure = it.next_stream_item().unwrap_err();
    let refill_failure = it
        .refill_batch(
            "source",
            ReplayBatch::Typed(DataBatch::from(vec![quote_tick("SOURCE.SIM", 12)])),
        )
        .unwrap_err();
    let late = ScriptSource::new(vec![Step::Complete]);
    let late_polls = Rc::clone(&late.polls);
    let admission_failure = it.add_source("late", Box::new(late), true).unwrap_err();
    it.advance();

    assert_eq!(first, quote("SOURCE.SIM", 10));
    assert_eq!(before_refill, 1);
    assert!(first_failure.to_string().contains(message));
    assert!(peek_failure.to_string().contains(message));
    assert!(item_failure.to_string().contains(message));
    assert!(refill_failure.to_string().contains(message));
    assert_eq!(
        admission_failure.to_string(),
        "Replay source admission requires a reset"
    );
    assert_eq!(late_polls.get(), 0);
    assert_eq!(polls.get(), 2);
    assert!(!it.is_done());
}

#[rstest]
#[case::empty_typed(ReplayBatch::Typed(DataBatch::from(Vec::<QuoteTick>::new())))]
#[case::empty_book_deltas(ReplayBatch::BookDeltas { data: None, ts_consumed: None })]
fn test_source_rejects_empty_typed_and_book_batches_after_delivery(#[case] empty: ReplayBatch) {
    let mut it = DataIterator::new();
    it.add_source(
        "source",
        Box::new(BatchQueueSource(VecDeque::from([
            ReplayBatch::Typed(DataBatch::from(vec![quote_tick("SOURCE.SIM", 10)])),
            empty,
        ]))),
        true,
    )
    .unwrap();

    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 10));
    let failure = it.next().unwrap_err();
    let repeated = it.next().unwrap_err();

    assert!(failure.to_string().contains("empty batch"));
    assert!(repeated.to_string().contains("empty batch"));
    assert!(!it.is_done());
}

#[rstest]
#[case::source_buffered(true, vec![10, 20])]
#[case::source_drained(true, vec![10])]
#[case::static_buffered(false, vec![10, 20])]
#[case::static_drained(false, vec![10])]
fn test_source_admission_requires_reset_after_consumption(
    #[case] use_source: bool,
    #[case] timestamps: Vec<u64>,
) {
    let mut it = DataIterator::new();
    if use_source {
        it.add_source(
            "first",
            Box::new(ScriptSource::new(vec![
                Step::Batch(timestamps.clone()),
                Step::Complete,
            ])),
            true,
        )
        .unwrap();
    } else {
        let rows = timestamps
            .iter()
            .map(|&ts| quote("STATIC.SIM", ts))
            .collect();
        it.add_data("first", rows, true);
    }

    assert_eq!(ready(it.next()).ts_init(), UnixNanos::from(10));

    let late = ScriptSource::new(vec![Step::Complete]);
    let late_polls = Rc::clone(&late.polls);
    let admission = it.add_source("late", Box::new(late), true).unwrap_err();

    assert_eq!(
        admission.to_string(),
        "Replay source admission requires a reset"
    );
    assert_eq!(late_polls.get(), 0);

    for &ts in &timestamps[1..] {
        assert_eq!(ready(it.next()).ts_init(), UnixNanos::from(ts));
    }

    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
    assert!(it.is_done());
}

#[rstest]
fn test_source_sorts_unsorted_batch_and_validates_sorted_first_key_against_frontier() {
    let mut it = DataIterator::new();
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![20, 10]),
            pending_ts(25),
            Step::Batch(vec![30, 24]),
        ])),
        true,
    )
    .unwrap();

    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 10));
    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 20));
    assert_eq!(
        it.next().unwrap(),
        ReplayPoll::Pending {
            frontier: Some(ReplayKey::lowest(25.into())),
        }
    );

    let failure = it.next().unwrap_err();
    assert!(failure.to_string().contains("below its frontier"));
    assert!(!it.is_done());
}

#[rstest]
fn test_source_replacement_preserves_priority_and_drops_previous_source() {
    let old_dropped = Rc::new(Cell::new(false));
    let mut it = DataIterator::new();
    it.add_source(
        "first",
        Box::new(DropTrackingSource::new(
            vec![Step::Batch(vec![10]), Step::Complete],
            Rc::clone(&old_dropped),
        )),
        true,
    )
    .unwrap();
    it.add_data("second", vec![quote("SECOND.SIM", 10)], true);

    let failure = it
        .add_source("first", Box::new(ScriptSource::new(vec![Step::Fail])), true)
        .unwrap_err();
    assert_eq!(failure.to_string(), "scripted source failure");
    assert!(!old_dropped.get());

    it.add_source(
        "first",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![10]),
            Step::Complete,
        ])),
        true,
    )
    .unwrap();
    assert!(old_dropped.get());
    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("SOURCE.SIM"), UnixNanos::from(10)),
            (InstrumentId::from("SECOND.SIM"), UnixNanos::from(10)),
        ]
    );
}

#[rstest]
fn test_static_replacement_drops_pending_source_and_preserves_priority() {
    let old_dropped = Rc::new(Cell::new(false));
    let mut it = DataIterator::new();
    it.add_source(
        "first",
        Box::new(DropTrackingSource::new(
            vec![Step::Pending(None)],
            Rc::clone(&old_dropped),
        )),
        true,
    )
    .unwrap();
    it.add_data("second", vec![quote("SECOND.SIM", 10)], true);

    it.add_data("first", vec![quote("STATIC.SIM", 10)], true);

    assert!(old_dropped.get());
    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("STATIC.SIM"), UnixNanos::from(10)),
            (InstrumentId::from("SECOND.SIM"), UnixNanos::from(10)),
        ]
    );
    assert!(it.is_done());
}

#[rstest]
#[case::complete(vec![Step::Complete], ReplayPoll::Complete, true)]
#[case::pending(
    vec![Step::Pending(None), Step::Pending(None), Step::Complete],
    ReplayPoll::Pending { frontier: None },
    false,
)]
fn test_unbuffered_source_replacement_evicts_previous_buffered_batch(
    #[case] steps: Vec<Step>,
    #[case] expected: ReplayPoll<Data>,
    #[case] expected_done: bool,
) {
    let mut it = DataIterator::new();
    it.add_data("stream", vec![quote("STATIC.SIM", 10)], true);
    it.add_source("stream", Box::new(ScriptSource::new(steps)), true)
        .unwrap();

    assert_eq!(it.next().unwrap(), expected);
    assert_eq!(it.is_done(), expected_done);
    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
    assert!(it.is_done());
}

#[rstest]
fn test_source_replacement_releases_batch_before_dropping_source() {
    #[expect(
        clippy::rc_buffer,
        reason = "BatchView requires shared Arc<Vec<_>> storage"
    )]
    struct SharedBatchSource {
        backing: Option<Arc<Vec<QuoteTick>>>,
        batch_released_on_drop: Rc<Cell<bool>>,
    }

    impl ReplaySource for SharedBatchSource {
        fn poll_batch(&mut self) -> anyhow::Result<ReplayPoll<ReplayBatch>> {
            let backing = self.backing.as_ref().expect("backing retained until drop");
            let view = BatchView::from(Arc::clone(backing));
            Ok(ReplayPoll::Ready(ReplayBatch::Typed(DataBatch::Quote(
                view,
            ))))
        }
    }

    impl Drop for SharedBatchSource {
        fn drop(&mut self) {
            let backing = self.backing.take().expect("backing present on drop");
            self.batch_released_on_drop
                .set(Arc::try_unwrap(backing).is_ok());
        }
    }

    let batch_released_on_drop = Rc::new(Cell::new(false));
    let mut it = DataIterator::new();
    it.add_source(
        "stream",
        Box::new(SharedBatchSource {
            backing: Some(Arc::new(vec![quote_tick("OLD.SIM", 10)])),
            batch_released_on_drop: Rc::clone(&batch_released_on_drop),
        }),
        true,
    )
    .unwrap();

    it.add_source(
        "stream",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![20]),
            Step::Complete,
        ])),
        true,
    )
    .unwrap();

    assert!(batch_released_on_drop.get());
    assert_eq!(collect_ts(&mut it), vec![20]);
    assert!(it.is_done());
}

#[rstest]
fn test_removing_stream_and_dropping_iterator_drops_sources() {
    let first_dropped = Rc::new(Cell::new(false));
    let second_dropped = Rc::new(Cell::new(false));
    let mut it = DataIterator::new();
    it.add_source(
        "first",
        Box::new(DropTrackingSource::new(
            vec![Step::Batch(vec![10]), Step::Complete],
            Rc::clone(&first_dropped),
        )),
        true,
    )
    .unwrap();
    it.add_source(
        "second",
        Box::new(DropTrackingSource::new(
            vec![Step::Batch(vec![20]), Step::Complete],
            Rc::clone(&second_dropped),
        )),
        true,
    )
    .unwrap();

    assert!(!first_dropped.get());
    assert!(!second_dropped.get());

    it.remove_data("first", true);
    assert!(first_dropped.get());
    assert!(!second_dropped.get());

    drop(it);
    assert!(second_dropped.get());
}

#[rstest]
#[case::pending_with_static(Step::Pending(None), false)]
#[case::complete_with_static(Step::Complete, false)]
#[case::pending_with_source(Step::Pending(None), true)]
#[case::complete_with_source(Step::Complete, true)]
fn test_removing_unbuffered_source_preserves_single_stream(
    #[case] removed: Step,
    #[case] retained_source: bool,
) {
    let mut it = DataIterator::new();
    let expected = if retained_source {
        it.add_source(
            "retained",
            Box::new(ScriptSource::new(vec![
                Step::Batch(vec![10]),
                Step::Complete,
            ])),
            true,
        )
        .unwrap();
        quote("SOURCE.SIM", 10)
    } else {
        let expected = quote("STATIC.SIM", 10);
        it.add_data("retained", vec![expected.clone()], true);
        expected
    };

    it.add_source("removed", Box::new(ScriptSource::new(vec![removed])), false)
        .unwrap();
    it.remove_data("removed", true);
    let done_before_selection = it.is_done();
    let first = ready(it.next());
    let complete = it.next().unwrap();

    assert!(!done_before_selection);
    assert_eq!(first, expected);
    assert_eq!(complete, ReplayPoll::Complete);
    assert!(it.is_done());
}

#[rstest]
fn test_removing_completed_source_after_consumption_preserves_single_stream() {
    let mut it = DataIterator::new();
    it.add_data("retained", vec![quote("STATIC.SIM", 10)], true);
    it.add_source(
        "removed",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![1]),
            Step::Complete,
        ])),
        false,
    )
    .unwrap();
    let consumed = ready(it.next());
    let prepared = ready(it.peek()).to_owned_data();
    it.remove_data("removed", true);
    let retained = ready(it.next());

    assert_eq!(consumed, quote("SOURCE.SIM", 1));
    assert_eq!(prepared, quote("STATIC.SIM", 10));
    assert_eq!(retained, prepared);
    assert!(it.is_done());
}

#[rstest]
fn test_source_exhaustion_reports_no_caller_refill_name() {
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 2)], true);
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![1]),
            Step::Complete,
        ])),
        true,
    )
    .unwrap();

    let (first, first_refill) = ready(it.next_stream_item());
    assert_eq!(first, quote("SOURCE.SIM", 1));
    assert_eq!(first_refill, None);

    let (second, second_refill) = ready(it.next_stream_item());
    assert_eq!(second, quote("STATIC.SIM", 2));
    assert_eq!(second_refill, Some("static"));
    assert_eq!(collect_ts(&mut it), Vec::<u64>::new());
    assert!(it.is_done());
}

#[rstest]
fn test_source_moves_book_frame_and_reports_unsupported_reset() {
    let frame = Box::new(stub_deltas());
    let expected = frame.clone();
    let frame_ptr = std::ptr::from_ref(frame.as_ref());
    let rows_ptr = frame.deltas.as_ptr();
    let mut it = DataIterator::new();
    it.add_source(
        "book",
        Box::new(EventSource(Some(ReplayBatch::from_book_deltas(frame)))),
        true,
    )
    .unwrap();
    let (data, refill) = ready(it.next_stream_item());
    let refill = refill.map(str::to_owned);

    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);

    let failure = it.reset_all_cursors().unwrap_err();
    let repeated = it.next().unwrap_err();

    let Data::BookDeltas(frame) = data else {
        panic!("expected owned book frame");
    };

    assert_book_deltas_eq(&frame, &expected);
    assert_eq!(std::ptr::from_ref(frame.as_ref()), frame_ptr);
    assert_eq!(frame.deltas.as_ptr(), rows_ptr);
    assert_eq!(refill, None);
    assert_eq!(failure.to_string(), "Replay source reset is unsupported");
    assert!(
        repeated
            .to_string()
            .contains("Replay source reset is unsupported")
    );
    assert!(!it.is_done());
}

#[rstest]
fn test_source_refill_preserves_merge_order_across_reset() {
    let first = ScriptSource::new(vec![
        Step::Batch(vec![1]),
        Step::Batch(vec![3]),
        Step::Complete,
    ]);
    let second = ScriptSource::new(vec![Step::Batch(vec![2, 4]), Step::Complete]);

    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 3)], true);
    it.add_source("first", Box::new(first), false).unwrap();
    it.add_source("second", Box::new(second), true).unwrap();

    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 1));
    it.reset_all_cursors().unwrap();

    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 1));
    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 2));
    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 3));
    assert_eq!(ready(it.next()), quote("STATIC.SIM", 3));
    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 4));
    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
    assert!(it.is_done());
}
