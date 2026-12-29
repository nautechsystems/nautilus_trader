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

use std::{rc::Rc, sync::Arc};

use nautilus_core::UnixNanos;
use nautilus_data::replay::{DataIterator, ReplayBatch, ReplayPoll};
use nautilus_model::{
    data::{BatchView, Data, DataBatch, HasTsInit, stubs::stub_deltas},
    identifiers::InstrumentId,
};
use rstest::rstest;

#[cfg(feature = "defi")]
use super::fixtures::{defi_pool_snapshot, defi_snapshot};
use super::{
    assert_book_deltas_eq, collect_sequence, collect_ts,
    fixtures::{ScriptSource, Step, quote, quote_tick, ready},
    trade,
};

#[rstest]
fn test_remove_data_on_static_streams() {
    let mut single = DataIterator::new();
    single.add_data("s", vec![quote("A.B", 1), quote("A.B", 2)], true);
    single.remove_data("nonexistent", false);
    assert_eq!(collect_ts(&mut single), vec![1, 2]);
    single.remove_data("s", true);
    assert_eq!(single.next().unwrap(), ReplayPoll::Complete);
    assert!(single.is_done());

    let mut it = DataIterator::new();
    it.add_data("a", vec![quote("A.B", 1)], true);
    it.add_data("b", vec![quote("C.D", 2)], true);

    it.remove_data("nonexistent", false);
    assert_eq!(ready(it.peek()).ts_init(), UnixNanos::from(1));

    it.remove_data("a", false);
    assert_eq!(collect_ts(&mut it), vec![2]);
    assert!(it.is_done());

    it.remove_data("b", true);
    assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
    assert!(it.is_done());

    let mut unread = DataIterator::new();
    unread.add_data("x", vec![quote("A.B", 1)], true);
    unread.add_data("y", vec![quote("C.D", 2)], true);
    unread.remove_data("x", false);
    unread.remove_data("y", false);

    assert_eq!(unread.next().unwrap(), ReplayPoll::Complete);
    assert!(unread.is_done());
}

#[rstest]
fn test_set_index_rewinds_skips_exhausts_and_ignores_unknown() {
    let sample = || vec![quote("A.B", 10), quote("A.B", 20), quote("A.B", 30)];

    let mut rewind = DataIterator::new();
    rewind.add_data("s", sample(), true);
    rewind.set_index("nonexistent", 0);
    assert_eq!(ready(rewind.next()).ts_init(), UnixNanos::from(10));
    rewind.set_index("s", 0);
    assert_eq!(collect_ts(&mut rewind), vec![10, 20, 30]);

    let mut skip = DataIterator::new();
    skip.add_data("s", sample(), true);
    skip.set_index("s", 2);
    assert_eq!(collect_ts(&mut skip), vec![30]);

    let mut past_end = DataIterator::new();
    past_end.add_data("s", sample(), true);
    past_end.set_index("s", 5);
    assert!(past_end.is_done());
    assert_eq!(past_end.next().unwrap(), ReplayPoll::Complete);

    past_end.set_index("s", 1);
    assert!(!past_end.is_done());
    assert_eq!(collect_ts(&mut past_end), vec![20, 30]);
}

#[rstest]
fn test_set_index_uses_logical_mixed_stream_offset() {
    let mut it = DataIterator::new();
    it.add_data(
        "mixed",
        vec![quote("A.B", 10), trade("C.D", 10), quote("E.F", 20)],
        true,
    );

    it.set_index("mixed", 1);

    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("C.D"), UnixNanos::from(10)),
            (InstrumentId::from("E.F"), UnixNanos::from(20)),
        ]
    );
}

#[rstest]
#[case::add_data("add_data")]
#[case::add_data_batch("add_data_batch")]
#[case::add_batch("add_batch")]
#[case::replace_static("replace_static")]
#[case::set_index("set_index")]
fn test_source_mutation_guard_survives_source_removal_and_clears_on_reset(#[case] mutation: &str) {
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 20)], true);
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![Step::Batch(vec![10])])),
        true,
    )
    .unwrap();

    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 10));
    it.remove_data("source", true);

    match mutation {
        "add_data" => it.add_data("late", vec![quote("LATE.SIM", 1)], true),
        "add_data_batch" => {
            it.add_data_batch(
                "late",
                DataBatch::from(vec![quote_tick("LATE.SIM", 1)]),
                true,
            );
        }
        "add_batch" => {
            it.add_batch(
                "late",
                ReplayBatch::Compatibility(vec![quote("LATE.SIM", 1)].into()),
                true,
            );
        }
        "replace_static" => it.add_data("static", vec![quote("STATIC.SIM", 1)], true),
        "set_index" => it.set_index("static", 0),
        _ => unreachable!(),
    }

    let failure = it.next().unwrap_err();
    assert!(failure.to_string().contains("mutation"));
    assert!(!it.is_done());

    it.reset_all_cursors().unwrap();

    let expected = match mutation {
        "replace_static" => vec![1],
        "set_index" => vec![20],
        _ => vec![1, 20],
    };

    assert_eq!(collect_ts(&mut it), expected);

    it.refill_batch(
        "static",
        ReplayBatch::Typed(DataBatch::from(vec![quote_tick("STATIC.SIM", 30)])),
    )
    .unwrap();
    assert_eq!(collect_ts(&mut it), vec![30]);
}

#[rstest]
fn test_static_mutations_and_refill_allowed_before_source_consumption_starts() {
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 5)], true);
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![20]),
            Step::Complete,
        ])),
        true,
    )
    .unwrap();

    it.set_index("static", 1);
    it.refill_batch(
        "static",
        ReplayBatch::Typed(DataBatch::from(vec![quote_tick("STATIC.SIM", 10)])),
    )
    .unwrap();
    it.add_data("extra", vec![quote("EXTRA.SIM", 15)], true);

    assert_eq!(collect_ts(&mut it), vec![10, 15, 20]);
    assert!(it.is_done());
}

#[rstest]
fn test_source_cursor_changes_latch_fault_without_reporting_empty_success() {
    let mut it = DataIterator::new();
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![10]),
            Step::Complete,
        ])),
        true,
    )
    .unwrap();
    it.set_index("source", 1);
    let failure = it.next().unwrap_err();
    let late = ScriptSource::new(vec![Step::Complete]);
    let late_polls = Rc::clone(&late.polls);
    let admission = it.add_source("late", Box::new(late), true).unwrap_err();
    assert_eq!(admission.to_string(), failure.to_string());
    assert_eq!(late_polls.get(), 0);
    assert!(!it.is_done());

    it.reset_all_cursors().unwrap();
    let replayed = ready(it.next());

    assert_eq!(
        failure.to_string(),
        "Replay requires a successful reset after failure: Source-owned cursor changes require a reset"
    );
    assert_eq!(replayed, quote("SOURCE.SIM", 10));
}

#[rstest]
#[case::append(true)]
#[case::prepend(false)]
fn test_refill_preserves_equal_key_stream_priority(#[case] append_data: bool) {
    let mut it = DataIterator::new();
    it.add_data("first", vec![quote("A.B", 10)], append_data);
    it.add_data("second", vec![quote("C.D", 10)], true);
    let (first, exhausted) = ready(it.next_stream_item());
    let exhausted = exhausted.map(str::to_owned);
    it.refill_batch(
        "first",
        ReplayBatch::Typed(DataBatch::Quote(vec![quote_tick("E.F", 10)].into())),
    )
    .unwrap();
    let remaining = collect_sequence(&mut it);

    assert_eq!(first, quote("A.B", 10));
    assert_eq!(exhausted.as_deref(), Some("first"));
    assert_eq!(
        remaining,
        vec![
            (InstrumentId::from("E.F"), UnixNanos::from(10)),
            (InstrumentId::from("C.D"), UnixNanos::from(10)),
        ]
    );
}

#[rstest]
fn test_owned_book_event_moves_backing_and_keeps_refill_ordering() {
    let mut deltas = Box::new(stub_deltas());
    deltas.ts_init = UnixNanos::from(10);
    let expected = deltas.clone();
    let event_ptr = std::ptr::from_ref(deltas.as_ref());
    let rows_ptr = deltas.deltas.as_ptr();
    let mut it = DataIterator::new();
    it.add_batch("source", ReplayBatch::from_book_deltas(deltas), true);
    let (first, exhausted) = ready(it.next_stream_item());
    let exhausted = exhausted.map(str::to_owned);

    let Data::BookDeltas(first) = first else {
        panic!("expected a completed book event");
    };

    let mut backward = expected.clone();
    backward.ts_init = UnixNanos::from(9);
    let failure = it
        .refill_batch("source", ReplayBatch::from_book_deltas(backward))
        .unwrap_err();
    it.refill_batch("source", ReplayBatch::from_book_deltas(expected.clone()))
        .unwrap();
    let (second, second_exhausted) = ready(it.next_stream_item());
    let second_exhausted = second_exhausted.map(str::to_owned);

    assert_eq!(std::ptr::from_ref(first.as_ref()), event_ptr);
    assert_eq!(first.deltas.as_ptr(), rows_ptr);
    assert_book_deltas_eq(&first, &expected);
    assert_eq!(exhausted.as_deref(), Some("source"));
    assert!(
        failure
            .to_string()
            .contains("moved backward across batches")
    );

    let Data::BookDeltas(second) = second else {
        panic!("expected refilled book event");
    };

    assert_book_deltas_eq(&second, &expected);
    assert_eq!(second_exhausted.as_deref(), Some("source"));
    assert!(it.is_done());

    let failure = it.reset_all_cursors().unwrap_err();
    assert_eq!(
        failure.to_string(),
        "Cannot reset a consumed static book frame"
    );
    assert!(matches!(it.peek(), Ok(ReplayPoll::Complete)));
    assert!(it.is_done());
}

#[rstest]
#[case::unknown("missing", false, false, "Unknown replay stream 'missing'")]
#[case::unconsumed(
    "source",
    false,
    false,
    "Replay stream 'source' still has unconsumed data"
)]
#[case::empty("source", true, true, "Replay stream 'source' supplied an empty batch")]
fn test_refill_rejects_invalid_state_without_changing_retained_rows(
    #[case] name: &str,
    #[case] consume: bool,
    #[case] empty: bool,
    #[case] expected_error: &str,
) {
    let mut it = DataIterator::new();
    it.add_data("source", vec![quote("A.B", 10)], true);

    if consume {
        it.advance();
    }

    let rows = if empty {
        Vec::new()
    } else {
        vec![quote_tick("C.D", 11)]
    };

    let failure = it
        .refill_batch(name, ReplayBatch::Typed(DataBatch::Quote(rows.into())))
        .unwrap_err();
    let remaining = collect_sequence(&mut it);
    it.reset_all_cursors().unwrap();
    let reset = collect_sequence(&mut it);
    let original = vec![(InstrumentId::from("A.B"), UnixNanos::from(10))];

    assert_eq!(failure.to_string(), expected_error);
    assert_eq!(
        remaining.as_slice(),
        if consume { &[] } else { original.as_slice() }
    );
    assert_eq!(reset, original);
}

#[rstest]
fn test_refill_rejects_source_owned_and_source_replay_streams() {
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 1)], true);
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![2]),
            Step::Complete,
        ])),
        true,
    )
    .unwrap();

    let source_owned = it
        .refill_batch(
            "source",
            ReplayBatch::Typed(DataBatch::from(vec![quote_tick("LATE.SIM", 12)])),
        )
        .unwrap_err();
    assert_eq!(
        source_owned.to_string(),
        "Replay stream 'source' is source-owned"
    );

    let first = ready(it.next());
    let during_source = it
        .refill_batch(
            "static",
            ReplayBatch::Typed(DataBatch::from(vec![quote_tick("STATIC.SIM", 3)])),
        )
        .unwrap_err();
    let second = ready(it.next());
    let complete = it.next().unwrap();

    assert_eq!(first, quote("STATIC.SIM", 1));
    assert_eq!(
        during_source.to_string(),
        "Caller-managed refill during source replay requires a reset"
    );
    assert_eq!(second, quote("SOURCE.SIM", 2));
    assert_eq!(complete, ReplayPoll::Complete);
    assert!(it.is_done());
}

#[rstest]
fn test_refill_rejects_backward_batch_without_replacing_consumed_batch() {
    let mut it = DataIterator::new();
    it.add_data("source", vec![quote("A.B", 10)], true);
    it.advance();
    let failure = it
        .refill_batch(
            "source",
            ReplayBatch::Typed(DataBatch::Quote(
                vec![quote_tick("A.B", 12), quote_tick("A.B", 9)].into(),
            )),
        )
        .unwrap_err();
    it.reset_all_cursors().unwrap();

    assert!(
        failure
            .to_string()
            .contains("moved backward across batches")
    );
    assert_eq!(collect_ts(&mut it), vec![10]);
}

#[rstest]
fn test_refill_sorts_typed_and_compatibility_batches_stably_without_mutating_shared_backing() {
    let mut it = DataIterator::new();
    it.add_data("source", vec![quote("A.B", 1)], true);
    it.advance();

    let backing = Arc::new(vec![
        quote_tick("C.D", 3),
        quote_tick("E.F", 2),
        quote_tick("G.H", 2),
    ]);

    let batch = DataBatch::Quote(BatchView::from(Arc::clone(&backing)));
    it.refill_batch("source", ReplayBatch::Typed(batch))
        .unwrap();

    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("E.F"), UnixNanos::from(2)),
            (InstrumentId::from("G.H"), UnixNanos::from(2)),
            (InstrumentId::from("C.D"), UnixNanos::from(3)),
        ]
    );
    assert_eq!(
        backing.as_ref(),
        &[
            quote_tick("C.D", 3),
            quote_tick("E.F", 2),
            quote_tick("G.H", 2),
        ]
    );

    let mixed = Arc::new(vec![quote("I.J", 5), trade("K.L", 4), quote("M.N", 4)]);
    it.refill_batch(
        "source",
        ReplayBatch::Compatibility(BatchView::from(Arc::clone(&mixed))),
    )
    .unwrap();
    assert_eq!(Arc::strong_count(&mixed), 1);
    assert_eq!(
        collect_sequence(&mut it),
        vec![
            (InstrumentId::from("K.L"), UnixNanos::from(4)),
            (InstrumentId::from("M.N"), UnixNanos::from(4)),
            (InstrumentId::from("I.J"), UnixNanos::from(5)),
        ]
    );
}

#[cfg(feature = "defi")]
#[rstest]
fn test_refill_rejects_backward_defi_position_at_equal_timestamp() {
    let mut it = DataIterator::new();
    it.add_data(
        "source",
        vec![defi_snapshot(10, 10, u64::MAX, "0x1", 3, 5)],
        true,
    );
    it.advance();
    let failure = it
        .refill_batch(
            "source",
            ReplayBatch::Typed(DataBatch::Defi(
                vec![defi_pool_snapshot(10, 10, u64::MAX, "0x2", 3, 4)].into(),
            )),
        )
        .unwrap_err();

    assert!(
        failure
            .to_string()
            .contains("moved backward across batches")
    );
    assert!(it.is_done());
}
