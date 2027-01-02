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

use std::rc::Rc;

#[cfg(feature = "defi")]
use nautilus_core::UnixNanos;
use nautilus_data::replay::{DataIterator, ReplayKey, ReplayPoll};
#[cfg(feature = "defi")]
use nautilus_model::data::DataRef;
use rstest::rstest;

#[cfg(feature = "defi")]
use super::fixtures::defi_snapshot;
use super::{
    fixtures::{ScriptSource, Step, quote, ready},
    pending_ts,
};

#[rstest]
#[case::unknown(None, false)]
#[case::equal_bound(Some(10), false)]
#[case::strictly_above(Some(11), true)]
fn test_source_pending_gates_ready_rows(#[case] bound: Option<u64>, #[case] emits: bool) {
    let key = bound.map(|ts| ReplayKey::lowest(ts.into()));
    let source = ScriptSource::new(vec![Step::Pending(key), Step::Pending(key)]);
    let polls = Rc::clone(&source.polls);
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 10)], true);
    it.add_source("source", Box::new(source), false).unwrap();
    let result = it.next().unwrap();

    if emits {
        assert_eq!(result, ReplayPoll::Ready(quote("STATIC.SIM", 10)));
        assert_eq!(polls.get(), 1);
    } else {
        assert_eq!(result, ReplayPoll::Pending { frontier: key });
        assert_eq!(polls.get(), 2);
    }

    assert!(!it.is_done());
}

#[rstest]
#[case::static_prepended(false, true)]
#[case::source_prepended(true, false)]
fn test_equal_key_waits_for_pending_source_regardless_of_priority(
    #[case] static_append: bool,
    #[case] source_append: bool,
) {
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 10)], static_append);
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![pending_ts(10), pending_ts(10)])),
        source_append,
    )
    .unwrap();

    assert_eq!(
        it.next().unwrap(),
        ReplayPoll::Pending {
            frontier: Some(ReplayKey::lowest(10.into())),
        }
    );
    assert!(!it.is_done());
}

#[rstest]
fn test_repeated_ready_peek_and_advance_do_not_poll_pending_source() {
    let source = ScriptSource::new(vec![pending_ts(11)]);
    let polls = Rc::clone(&source.polls);
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 10)], true);
    it.add_source("source", Box::new(source), true).unwrap();
    let first = ready(it.peek()).to_owned_data();
    let second = ready(it.peek()).to_owned_data();
    it.advance();

    assert_eq!(first, quote("STATIC.SIM", 10));
    assert_eq!(second, quote("STATIC.SIM", 10));
    assert_eq!(polls.get(), 1);
    assert!(!it.is_done());
}

#[rstest]
fn test_pending_blocks_peek_advance_and_next_stream_item() {
    let expected_frontier = Some(ReplayKey::lowest(10.into()));

    let source = ScriptSource::new(vec![
        pending_ts(10),
        pending_ts(10),
        pending_ts(10),
        Step::Complete,
    ]);

    let polls = Rc::clone(&source.polls);
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 10)], true);
    it.add_source("source", Box::new(source), true).unwrap();

    assert!(matches!(
        it.peek().unwrap(),
        ReplayPoll::Pending { frontier } if frontier == expected_frontier
    ));
    assert_eq!(polls.get(), 2);

    it.advance();
    assert_eq!(polls.get(), 2);

    assert_eq!(
        it.next_stream_item().unwrap(),
        ReplayPoll::Pending {
            frontier: expected_frontier,
        }
    );
    assert_eq!(polls.get(), 3);

    assert_eq!(ready(it.next()), quote("STATIC.SIM", 10));
    assert_eq!(polls.get(), 4);
    assert!(it.is_done());
}

#[rstest]
#[case::unknown(None)]
#[case::known(Some(11))]
fn test_pending_source_without_buffered_rows_returns_pending(#[case] bound: Option<u64>) {
    let key = bound.map(|ts| ReplayKey::lowest(ts.into()));
    let mut it = DataIterator::new();
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            Step::Pending(key),
            Step::Pending(key),
        ])),
        true,
    )
    .unwrap();

    assert_eq!(it.next().unwrap(), ReplayPoll::Pending { frontier: key });
    assert!(!it.is_done());
}

#[rstest]
#[case(Some(11), Some(13), Some(11))]
#[case(Some(13), Some(11), Some(11))]
#[case(Some(11), None, None)]
#[case(None, Some(11), None)]
fn test_sources_combine_pending_frontiers(
    #[case] first: Option<u64>,
    #[case] second: Option<u64>,
    #[case] frontier: Option<u64>,
) {
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 12)], true);

    for (name, bound) in [("first", first), ("second", second)] {
        let key = bound.map(|ts| ReplayKey::lowest(ts.into()));
        it.add_source(
            name,
            Box::new(ScriptSource::new(vec![
                Step::Pending(key),
                Step::Pending(key),
            ])),
            true,
        )
        .unwrap();
    }

    let result = it.next().unwrap();

    assert_eq!(
        result,
        ReplayPoll::Pending {
            frontier: frontier.map(|ts| ReplayKey::lowest(ts.into())),
        }
    );
    assert!(!it.is_done());
}

#[rstest]
fn test_pending_refill_still_gates_equal_keys_after_another_source_drains() {
    let first = ScriptSource::new(vec![
        Step::Batch(vec![1]),
        pending_ts(3),
        Step::Batch(vec![3]),
        Step::Complete,
    ]);
    let second = ScriptSource::new(vec![Step::Batch(vec![2]), Step::Complete]);
    let polls = Rc::clone(&first.polls);
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 3)], true);
    it.add_source("first", Box::new(first), false).unwrap();
    it.add_source("second", Box::new(second), true).unwrap();

    assert_eq!(ready(it.next_stream_item()).0, quote("SOURCE.SIM", 1));
    assert_eq!(polls.get(), 1);
    assert_eq!(ready(it.next_stream_item()).0, quote("SOURCE.SIM", 2));
    it.advance();
    assert_eq!(polls.get(), 2);
    assert_eq!(ready(it.next_stream_item()).0, quote("SOURCE.SIM", 3));
    assert_eq!(ready(it.next_stream_item()).0, quote("STATIC.SIM", 3));
    assert!(it.is_done());
}

#[rstest]
fn test_selective_polling_only_polls_blocking_sources() {
    let far = ScriptSource::new(vec![pending_ts(20)]);
    let blocking = ScriptSource::new(vec![pending_ts(10), pending_ts(15)]);
    let far_polls = Rc::clone(&far.polls);
    let blocking_polls = Rc::clone(&blocking.polls);

    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 10)], true);
    it.add_source("far", Box::new(far), true).unwrap();
    it.add_source("blocking", Box::new(blocking), true).unwrap();

    let row = ready(it.next());

    assert_eq!(row, quote("STATIC.SIM", 10));
    assert_eq!(far_polls.get(), 1);
    assert_eq!(blocking_polls.get(), 2);

    let early = ScriptSource::new(vec![pending_ts(5), Step::Batch(vec![5])]);
    let later = ScriptSource::new(vec![pending_ts(8)]);
    let early_polls = Rc::clone(&early.polls);
    let later_polls = Rc::clone(&later.polls);

    let mut it = DataIterator::new();
    it.add_source("early", Box::new(early), true).unwrap();
    it.add_source("later", Box::new(later), true).unwrap();

    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 5));
    assert_eq!(early_polls.get(), 2);
    assert_eq!(later_polls.get(), 1);
}

#[rstest]
fn test_source_advancing_pending_frontier_unlocks_buffered_rows() {
    let source = ScriptSource::new(vec![pending_ts(10), pending_ts(15), pending_ts(15)]);
    let polls = Rc::clone(&source.polls);
    let mut it = DataIterator::new();
    it.add_data(
        "static",
        vec![
            quote("STATIC.SIM", 10),
            quote("STATIC.SIM", 14),
            quote("STATIC.SIM", 15),
        ],
        true,
    );
    it.add_source("source", Box::new(source), true).unwrap();

    assert_eq!(ready(it.next()), quote("STATIC.SIM", 10));
    assert_eq!(polls.get(), 2);
    assert_eq!(ready(it.next()), quote("STATIC.SIM", 14));
    assert_eq!(polls.get(), 2);
    assert_eq!(
        it.next().unwrap(),
        ReplayPoll::Pending {
            frontier: Some(ReplayKey::lowest(15.into())),
        }
    );
    assert_eq!(polls.get(), 3);
}

#[rstest]
#[case::below_frontier(10, false)]
#[case::at_frontier(11, true)]
#[case::above_frontier(12, true)]
fn test_source_retains_frontier_through_unknown(#[case] resumed: u64, #[case] valid: bool) {
    let mut it = DataIterator::new();
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            pending_ts(11),
            Step::Pending(None),
            Step::Batch(vec![resumed]),
        ])),
        true,
    )
    .unwrap();
    let waiting = it.next().unwrap();
    let result = it.next();

    assert_eq!(
        waiting,
        ReplayPoll::Pending {
            frontier: Some(ReplayKey::lowest(11.into())),
        }
    );

    if valid {
        assert_eq!(
            result.unwrap(),
            ReplayPoll::Ready(quote("SOURCE.SIM", resumed))
        );
    } else {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("below its frontier")
        );
        assert!(!it.is_done());
    }
}

#[rstest]
fn test_source_rejects_backward_frontier_after_pending() {
    let mut it = DataIterator::new();
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![pending_ts(11), pending_ts(10)])),
        true,
    )
    .unwrap();
    let first_error = it.next().unwrap_err();
    let repeated_error = it.next().unwrap_err();

    assert!(first_error.to_string().contains("frontier backward"));
    assert!(repeated_error.to_string().contains("frontier backward"));
    assert!(!it.is_done());
}

#[rstest]
#[case::below_exhausted_key(9, false)]
#[case::equal_exhausted_key(10, true)]
fn test_source_retains_exhausted_batch_key_across_unknown_pending(
    #[case] resumed: u64,
    #[case] valid: bool,
) {
    let mut it = DataIterator::new();
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            Step::Batch(vec![10]),
            Step::Pending(None),
            Step::Batch(vec![resumed]),
            Step::Complete,
        ])),
        true,
    )
    .unwrap();

    assert_eq!(ready(it.next()), quote("SOURCE.SIM", 10));
    assert_eq!(
        it.next().unwrap(),
        ReplayPoll::Pending {
            frontier: Some(ReplayKey::lowest(10.into())),
        }
    );

    let result = it.next();

    if valid {
        assert_eq!(
            result.unwrap(),
            ReplayPoll::Ready(quote("SOURCE.SIM", resumed))
        );
        assert_eq!(it.next().unwrap(), ReplayPoll::Complete);
        assert!(it.is_done());
    } else {
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("below its frontier")
        );
        assert!(!it.is_done());
    }
}

#[rstest]
fn test_source_completion_releases_pending_barrier() {
    let mut it = DataIterator::new();
    it.add_data("static", vec![quote("STATIC.SIM", 10)], true);
    it.add_source(
        "source",
        Box::new(ScriptSource::new(vec![
            Step::Pending(None),
            Step::Pending(None),
            Step::Complete,
        ])),
        false,
    )
    .unwrap();
    let pending = it.next().unwrap();
    it.advance();
    let resumed = ready(it.next());

    assert_eq!(pending, ReplayPoll::Pending { frontier: None });
    assert_eq!(resumed, quote("STATIC.SIM", 10));
    assert!(it.is_done());
}

#[cfg(feature = "defi")]
#[rstest]
fn test_source_frontier_orders_full_width_defi_keys_at_same_timestamp() {
    let before = defi_snapshot(10, 10, u64::MAX - 1, "0xbefore", u32::MAX, u32::MAX);
    let equal = defi_snapshot(10, 10, u64::MAX, "0xequal", u32::MAX, u32::MAX);
    let bound = ReplayKey::of(DataRef::from(&equal));
    let source = ScriptSource::new(vec![Step::Pending(Some(bound)), Step::Pending(Some(bound))]);
    let polls = Rc::clone(&source.polls);
    let mut it = DataIterator::new();
    it.add_data("static", vec![before.clone(), equal], true);
    it.add_source("source", Box::new(source), false).unwrap();
    let first = ready(it.next());
    let pending = it.next().unwrap();

    assert_eq!(first, before);
    assert_eq!(
        pending,
        ReplayPoll::Pending {
            frontier: Some(bound),
        }
    );
    assert_eq!(bound.timestamp(), UnixNanos::from(10));
    assert_eq!(polls.get(), 2);
}
