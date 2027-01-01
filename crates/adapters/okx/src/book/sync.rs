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

//! Adapter-local order book synchronization state for OKX.
//!
//! [`BookSyncTracker`] applies OKX sequence linkage to the shared per-book [`BookSync`] lifecycle
//! and decides whether to accept a book batch, suppress it, or request recovery. A book's position
//! is the `seqId` of its last accepted batch, or `None` for unsequenced snapshot channels.
//!
//! Claiming, accepting, and resetting recovery stay under the tracker's state lock so competing
//! events cannot independently change ownership. Snapshot gates coordinate acceptance with
//! transport sends. This module performs state transitions; [`super::recovery`] runs the
//! asynchronous subscription and retry work.
//!
//! Every incremental batch for an unsynced book goes through [`BookSync::gap`] once the initial
//! subscription write completes, so a book that no running recovery or armed deadline owns keeps
//! requesting recovery. The data client claims only after it has a channel and socket to recover
//! with; an early return leaves the book unowned for the next batch.

use std::sync::Arc;

use ahash::AHashMap;
use nautilus_common::live::dst::time::{Duration, Instant};
use nautilus_core::AtomicMap;
use nautilus_live::book::sync::BookSync;
use nautilus_model::{data::Data, identifiers::InstrumentId};
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use super::{
    BookChannelScope, BookSequenceOutcome, BookSyncSignal, BookSyncSignalKind,
    recovery::BookRecovery,
};
use crate::{
    common::enums::OKXBookChannel,
    websocket::{
        client::ws_channel_for_book, enums::OKXWsChannel, error::OKXWsError, handler::SnapshotGate,
    },
};

type Book = BookSync<OKXWsError, Option<u64>>;

#[derive(Clone, Debug, Default)]
pub(crate) struct BookSyncTracker {
    books: Arc<Mutex<AHashMap<InstrumentId, Book>>>,
}

impl BookSyncTracker {
    pub(crate) fn record_subscription(
        &self,
        instrument_id: InstrumentId,
        now: Instant,
        gate: SnapshotGate,
    ) -> CancellationToken {
        let mut book = Book::new(now);
        let cancel = book.expect_snapshot(gate);
        self.books.lock().insert(instrument_id, book);
        cancel
    }

    pub(crate) fn remove(&self, instrument_id: InstrumentId) -> bool {
        self.books
            .lock()
            .remove(&instrument_id)
            .is_some_and(|book| book.is_send_pending())
    }

    pub(crate) fn clear(&self) {
        self.books.lock().clear();
    }

    pub(crate) fn apply_frame(
        &self,
        book_channels: &AtomicMap<InstrumentId, OKXBookChannel>,
        instrument_id: InstrumentId,
        channel: &OKXWsChannel,
        frame: BookFrame<'_>,
        can_recover: bool,
        publish: impl FnOnce(Vec<Data>),
    ) -> Option<(OKXBookChannel, Arc<BookRecovery>)> {
        let mut books = self.books.lock();
        let book = books.get_mut(&instrument_id)?;
        let selected = book_channels.get_cloned(&instrument_id)?;

        let now = Instant::now();
        let outcome = frame.apply(book, instrument_id, selected, channel, now, publish);
        if outcome != BookSequenceOutcome::Recover {
            return None;
        }

        if !can_recover {
            log::error!("No websocket available to recover book for {instrument_id}");
            return None;
        }

        let recovery = book.claim()?;
        Some((selected, recovery))
    }

    pub(crate) fn reset_sequences(
        &self,
        book_channels: &AtomicMap<InstrumentId, OKXBookChannel>,
        scope: BookChannelScope,
    ) {
        let instrument_ids = scoped_instrument_ids(book_channels, scope);
        let mut books = self.books.lock();
        for instrument_id in instrument_ids {
            if let Some(book) = books.get_mut(&instrument_id) {
                book.reset_on_reconnect();
            }
        }
    }

    pub(crate) fn seed_pending_snapshots(
        &self,
        book_channels: &AtomicMap<InstrumentId, OKXBookChannel>,
        scope: BookChannelScope,
        timeout: Duration,
        now: Instant,
    ) -> usize {
        let Some(deadline) = now.checked_add(timeout) else {
            // An armed deadline that can never fire would own the book forever
            return 0;
        };

        let instrument_ids = scoped_instrument_ids(book_channels, scope);
        let mut books = self.books.lock();
        instrument_ids
            .into_iter()
            .filter(|instrument_id| {
                books
                    .get_mut(instrument_id)
                    .is_some_and(|book| book.arm_deadline(deadline))
            })
            .count()
    }

    pub(crate) fn claim_subscription_recovery(
        &self,
        instrument_id: InstrumentId,
        cancel: &CancellationToken,
    ) -> Option<Arc<BookRecovery>> {
        let mut books = self.books.lock();

        if cancel.is_cancelled() {
            return None;
        }

        books.get_mut(&instrument_id)?.claim()
    }

    /// Reports books without a running recovery whose feed has exceeded `threshold` since the
    /// last update, re-arming each reported window so a still-dead feed keeps being reported at
    /// most once per threshold window.
    pub(crate) fn stale_books(&self, threshold: Duration, now: Instant) -> Vec<BookSyncSignal> {
        let mut stale = self
            .books
            .lock()
            .iter_mut()
            .filter_map(|(instrument_id, book)| {
                book.stale(threshold, now).map(|elapsed| BookSyncSignal {
                    instrument_id: *instrument_id,
                    kind: BookSyncSignalKind::Stale { elapsed },
                })
            })
            .collect::<Vec<_>>();

        // Sort by instrument; the book map iterates in per-process hash order
        stale.sort_by_key(|signal| signal.instrument_id);
        stale
    }

    /// Reports each book whose snapshot deadline expired, with the recovery claimed for it unless
    /// a running recovery already owns the book.
    pub(crate) fn claim_expired_snapshot_recoveries(
        &self,
        book_channels: &AtomicMap<InstrumentId, OKXBookChannel>,
        scope: BookChannelScope,
        now: Instant,
    ) -> Vec<(BookSyncSignal, OKXBookChannel, Option<Arc<BookRecovery>>)> {
        let mut books = self.books.lock();
        let channels = book_channels.load();

        let mut expired = channels
            .iter()
            .filter(|(_, channel)| channel_matches_scope(**channel, scope))
            .filter_map(|(instrument_id, channel)| {
                let book = books.get_mut(instrument_id)?;
                if !book.take_expired(now) {
                    return None;
                }

                let signal = BookSyncSignal {
                    instrument_id: *instrument_id,
                    kind: BookSyncSignalKind::SnapshotMissing,
                };

                Some((signal, *channel, book.claim()))
            })
            .collect::<Vec<_>>();

        drop(books);

        // Sort by instrument; the channel map iterates in per-process hash order
        expired.sort_by_key(|(signal, ..)| signal.instrument_id);
        expired
    }
}

pub(crate) enum BookFrame<'a> {
    Snapshot(anyhow::Result<Vec<Data>>),
    Deltas {
        is_snapshot: bool,
        sequences: &'a [(Option<i64>, u64)],
        parsed: anyhow::Result<Vec<Data>>,
    },
    Rejected(OKXWsError),
}

impl BookFrame<'_> {
    fn apply(
        self,
        book: &mut Book,
        instrument_id: InstrumentId,
        selected: OKXBookChannel,
        channel: &OKXWsChannel,
        now: Instant,
        publish: impl FnOnce(Vec<Data>),
    ) -> BookSequenceOutcome {
        if ws_channel_for_book(selected) != *channel || book.is_send_pending() {
            return BookSequenceOutcome::Suppress;
        }

        let data = match self {
            Self::Rejected(error) => {
                log::warn!(
                    "OKX rejected {channel:?} subscription for {instrument_id}: {error}; recovering the book"
                );

                return if book.reject(error) {
                    BookSequenceOutcome::Suppress
                } else {
                    BookSequenceOutcome::Recover
                };
            }
            Self::Snapshot(Err(e)) | Self::Deltas { parsed: Err(e), .. } => {
                log::error!("Failed to parse {channel:?} data for {instrument_id}: {e}");
                return BookSequenceOutcome::Recover;
            }
            Self::Snapshot(Ok(data)) => {
                if !book.accept_snapshot(None, now) {
                    return BookSequenceOutcome::Suppress;
                }

                data
            }
            Self::Deltas {
                is_snapshot,
                sequences,
                parsed: Ok(data),
            } => {
                let outcome = validate_sequence(book, instrument_id, is_snapshot, sequences, now);
                if outcome != BookSequenceOutcome::Accept {
                    return outcome;
                }

                data
            }
        };

        publish(data);
        BookSequenceOutcome::Accept
    }
}

fn validate_sequence(
    book: &mut Book,
    instrument_id: InstrumentId,
    is_snapshot: bool,
    sequences: &[(Option<i64>, u64)],
    now: Instant,
) -> BookSequenceOutcome {
    let Some(&(_, final_seq_id)) = sequences.last() else {
        return BookSequenceOutcome::Suppress;
    };

    if is_snapshot {
        // A sequenced book accepts one snapshot per subscription
        if matches!(book.position(), Some(Some(_))) {
            return BookSequenceOutcome::Suppress;
        }

        let invalid = sequences
            .iter()
            .find(|(prev_seq_id, _)| prev_seq_id.is_some_and(|value| value != -1));

        if let Some(&(prev_seq_id, seq_id)) = invalid {
            return handle_sequence_gap(book, instrument_id, prev_seq_id, seq_id);
        }

        return if book.accept_snapshot(Some(final_seq_id), now) {
            BookSequenceOutcome::Accept
        } else {
            BookSequenceOutcome::Suppress
        };
    }

    let mut expected = book.position().copied().flatten();
    for &(prev_seq_id, seq_id) in sequences {
        let linked = match (expected, prev_seq_id) {
            (Some(expected), Some(previous)) => previous >= 0 && previous as u64 == expected,
            _ => false,
        };

        if !linked {
            return handle_sequence_gap(book, instrument_id, prev_seq_id, seq_id);
        }

        expected = Some(seq_id);
    }

    book.advance(Some(final_seq_id), now);
    BookSequenceOutcome::Accept
}

fn scoped_instrument_ids(
    book_channels: &AtomicMap<InstrumentId, OKXBookChannel>,
    scope: BookChannelScope,
) -> Vec<InstrumentId> {
    book_channels
        .load()
        .iter()
        .filter_map(|(instrument_id, channel)| {
            channel_matches_scope(*channel, scope).then_some(*instrument_id)
        })
        .collect()
}

fn handle_sequence_gap(
    book: &mut Book,
    instrument_id: InstrumentId,
    prev_seq_id: Option<i64>,
    seq_id: u64,
) -> BookSequenceOutcome {
    let last_seq_id = book.position().copied().flatten();
    let outcome = book.gap();
    if outcome == BookSequenceOutcome::Recover {
        log::warn!(
            "Book sequence gap for {instrument_id}: last_seq_id={last_seq_id:?}, \
             prev_seq_id={prev_seq_id:?}, seq_id={seq_id}; requesting a fresh snapshot"
        );
    }

    outcome
}

fn channel_matches_scope(channel: OKXBookChannel, scope: BookChannelScope) -> bool {
    match scope {
        BookChannelScope::Public => matches!(
            channel,
            OKXBookChannel::Book
                | OKXBookChannel::BookL2Tbt
                | OKXBookChannel::Books50L2Tbt
                | OKXBookChannel::BooksRpi
        ),
        BookChannelScope::Business => matches!(channel, OKXBookChannel::SprdBooks5),
    }
}

#[cfg(test)]
mod tests {
    use std::{sync::Arc, thread};

    use nautilus_common::live::dst::time::{Duration, Instant};
    use nautilus_core::AtomicMap;
    use nautilus_live::book::{recovery::BookRecoveryOutcome, sync::BookPhase};
    use nautilus_model::identifiers::InstrumentId;
    use rstest::rstest;

    use super::{
        Book, BookChannelScope, BookFrame, BookRecovery, BookSequenceOutcome, BookSyncSignal,
        BookSyncSignalKind, BookSyncTracker,
    };
    use crate::{
        common::enums::OKXBookChannel,
        websocket::{
            client::ws_channel_for_book, enums::OKXWsChannel, error::OKXWsError,
            handler::SnapshotGate,
        },
    };

    impl BookSyncTracker {
        fn record_snapshot(&self, id: InstrumentId, now: Instant) -> bool {
            let channels = AtomicMap::new();
            channels.insert(id, OKXBookChannel::SprdBooks5);
            self.record_snapshot_if_subscribed(&channels, id, now)
        }

        fn record_snapshot_if_subscribed(
            &self,
            channels: &AtomicMap<InstrumentId, OKXBookChannel>,
            id: InstrumentId,
            now: Instant,
        ) -> bool {
            self.apply_frame_at(
                channels,
                id,
                &OKXWsChannel::SprdBooks5,
                BookFrame::Snapshot(Ok(Vec::new())),
                now,
            ) == BookSequenceOutcome::Accept
        }

        pub(crate) fn validate_sequence(
            &self,
            id: InstrumentId,
            is_snapshot: bool,
            sequences: &[(Option<i64>, u64)],
            now: Instant,
        ) -> BookSequenceOutcome {
            let channels = AtomicMap::new();
            channels.insert(id, OKXBookChannel::Book);
            self.validate_sequence_if_subscribed(
                &channels,
                id,
                &OKXWsChannel::Books,
                is_snapshot,
                sequences,
                now,
            )
        }

        fn validate_sequence_if_subscribed(
            &self,
            channels: &AtomicMap<InstrumentId, OKXBookChannel>,
            id: InstrumentId,
            channel: &OKXWsChannel,
            is_snapshot: bool,
            sequences: &[(Option<i64>, u64)],
            now: Instant,
        ) -> BookSequenceOutcome {
            let frame = BookFrame::Deltas {
                is_snapshot,
                sequences,
                parsed: Ok(Vec::new()),
            };

            self.apply_frame_at(channels, id, channel, frame, now)
        }

        fn apply_frame_at(
            &self,
            channels: &AtomicMap<InstrumentId, OKXBookChannel>,
            id: InstrumentId,
            channel: &OKXWsChannel,
            frame: BookFrame<'_>,
            now: Instant,
        ) -> BookSequenceOutcome {
            let mut books = self.books.lock();

            let Some(book) = books.get_mut(&id) else {
                return BookSequenceOutcome::Suppress;
            };

            let Some(selected) = channels.get_cloned(&id) else {
                return BookSequenceOutcome::Suppress;
            };

            frame.apply(book, id, selected, channel, now, |_| {})
        }

        pub(crate) fn claim_recovery(&self, id: InstrumentId) -> Option<Arc<BookRecovery>> {
            self.books
                .lock()
                .get_mut(&id)
                .filter(|book| !book.is_send_pending())?
                .claim()
        }

        fn reject_recovery(&self, id: InstrumentId, error: OKXWsError) -> bool {
            let mut books = self.books.lock();
            let book = books.get_mut(&id).unwrap();
            let frame = BookFrame::Rejected(error);
            frame.apply(
                book,
                id,
                OKXBookChannel::Book,
                &OKXWsChannel::Books,
                Instant::now(),
                |_| unreachable!(),
            ) == BookSequenceOutcome::Suppress
        }
    }

    #[rstest]
    fn stale_rejection_fallback_cannot_claim_new_initial_send() {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let old = tracker.record_subscription(id, Instant::now(), SnapshotGate::default());
        assert!(!tracker.reject_recovery(
            id,
            OKXWsError::OkxError {
                error_code: "60014".to_string(),
                message: "Temporary subscription failure".to_string(),
            }
        ));
        let gate = SnapshotGate::default();
        gate.lock().close();
        let current = tracker.record_subscription(id, Instant::now(), gate);
        assert!(old.is_cancelled());
        assert!(tracker.claim_recovery(id).is_none());
        assert!(!current.is_cancelled());
        let recovery = tracker.claim_subscription_recovery(id, &current).unwrap();
        assert!(current.is_cancelled());
        assert!(!recovery.cancellation.is_cancelled());
    }

    #[rstest]
    #[case::incremental(false)]
    #[case::full_snapshot(true)]
    fn initial_send_gate_suppresses_old_frames_without_canceling_subscription(
        #[case] full_snapshot: bool,
    ) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        let gate = SnapshotGate::default();
        gate.lock().close();
        let cancel = tracker.record_subscription(id, now, gate.clone());

        if full_snapshot {
            assert!(!tracker.record_snapshot(id, now));
        } else {
            assert_eq!(
                tracker.validate_sequence(id, true, &[(Some(-1), 10)], now),
                BookSequenceOutcome::Suppress
            );
            assert_eq!(
                tracker.validate_sequence(id, false, &[(Some(10), 11)], now),
                BookSequenceOutcome::Suppress
            );
        }

        assert!(!cancel.is_cancelled());

        // Rejection reaches only a running recovery, so no gap started one
        assert!(
            !tracker.books.lock()[&id].reject(OKXWsError::OperationTimeout { timeout_ms: 3_000 })
        );
        gate.open();

        if full_snapshot {
            assert!(tracker.record_snapshot(id, now));
        } else {
            assert_eq!(
                tracker.validate_sequence(id, true, &[(Some(-1), 20)], now),
                BookSequenceOutcome::Accept
            );
        }

        assert!(cancel.is_cancelled());
        assert!(tracker.claim_subscription_recovery(id, &cancel).is_none());
    }

    #[rstest]
    #[case::public(OKXBookChannel::Book, BookChannelScope::Public)]
    #[case::business(OKXBookChannel::SprdBooks5, BookChannelScope::Business)]
    fn reconnect_preserves_initial_send_until_snapshot(
        #[case] channel: OKXBookChannel,
        #[case] scope: BookChannelScope,
    ) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        let cancel = tracker.record_subscription(id, now, SnapshotGate::default());
        let channels = AtomicMap::new();
        channels.insert(id, channel);
        tracker.reset_sequences(&channels, scope);
        assert_eq!(
            tracker.seed_pending_snapshots(&channels, scope, Duration::from_secs(3), now),
            0
        );
        assert!(!cancel.is_cancelled());
        assert!(
            tracker
                .claim_expired_snapshot_recoveries(&channels, scope, now + Duration::from_secs(4))
                .is_empty()
        );
        assert!(tracker.record_snapshot(id, now));
        assert!(cancel.is_cancelled());
        assert!(tracker.claim_subscription_recovery(id, &cancel).is_none());
    }

    #[rstest]
    #[case::snapshot(0)]
    #[case::unsubscribe(1)]
    #[case::resubscribe(2)]
    #[case::shutdown(3)]
    #[case::reconnect(4)]
    #[case::recovery(5)]
    fn initial_subscription_completion_cannot_claim_recovery_after_reset(#[case] boundary: u8) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        let cancel = tracker.record_subscription(id, now, SnapshotGate::default());
        let channels = AtomicMap::new();
        channels.insert(id, OKXBookChannel::Book);
        assert!(
            tracker
                .claim_expired_snapshot_recoveries(
                    &channels,
                    BookChannelScope::Public,
                    now + Duration::from_secs(60)
                )
                .is_empty()
        );

        match boundary {
            0 => {
                assert!(tracker.record_snapshot(id, now));
            }
            1 => assert!(!tracker.remove(id)),
            2 => {
                tracker.record_subscription(id, now, SnapshotGate::default());
            }
            3 => tracker.clear(),
            4 => {
                tracker.reset_sequences(&channels, BookChannelScope::Public);
                assert!(tracker.record_snapshot(id, now));
            }
            5 => {
                assert!(tracker.claim_recovery(id).is_some());
            }
            _ => unreachable!(),
        }

        assert!(cancel.is_cancelled());
        assert!(tracker.claim_subscription_recovery(id, &cancel).is_none());
    }

    #[rstest]
    fn initial_subscription_timeout_claims_one_recovery_owner() {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let cancel = tracker.record_subscription(id, Instant::now(), SnapshotGate::default());
        let recovery = tracker.claim_subscription_recovery(id, &cancel).unwrap();
        assert!(cancel.is_cancelled());
        assert!(!recovery.cancellation.is_cancelled());
        assert!(tracker.claim_subscription_recovery(id, &cancel).is_none());
        assert!(tracker.claim_recovery(id).is_none());
    }

    #[rstest]
    fn record_snapshot_if_subscribed_removes_pending_snapshot() {
        let tracker = BookSyncTracker::default();
        let book_channels = AtomicMap::new();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();

        book_channels.insert(instrument_id, OKXBookChannel::SprdBooks5);
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        assert!(tracker.record_snapshot(instrument_id, now));
        tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Business,
            Duration::from_secs(3),
            now,
        );

        assert!(has_pending_snapshot(&tracker, instrument_id));
        assert!(tracker.record_snapshot_if_subscribed(&book_channels, instrument_id, now));

        assert!(is_tracked(&tracker, instrument_id));
        assert!(!has_pending_snapshot(&tracker, instrument_id));
    }

    #[rstest]
    fn record_snapshot_ignores_unsubscribed_instrument() {
        let tracker = BookSyncTracker::default();
        let book_channels = AtomicMap::new();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();

        tracker.record_snapshot_if_subscribed(&book_channels, instrument_id, now);

        assert!(is_empty(&tracker));
    }

    #[rstest]
    fn stale_books_rearms_window_and_keeps_tracking() {
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        let threshold = Duration::from_secs(5);

        tracker.record_subscription(
            instrument_id,
            now.checked_sub(Duration::from_secs(6)).unwrap(),
            SnapshotGate::default(),
        );
        let first = tracker.stale_books(threshold, now);
        let same_window = tracker.stale_books(threshold, now);
        let next_window =
            tracker.stale_books(threshold, now.checked_add(Duration::from_secs(6)).unwrap());

        assert_eq!(first.len(), 1);
        assert_eq!(first[0].instrument_id, instrument_id);
        assert_eq!(
            first[0].kind,
            BookSyncSignalKind::Stale {
                elapsed: Duration::from_secs(6)
            }
        );
        assert!(
            same_window.is_empty(),
            "window must not re-report after firing"
        );
        assert_eq!(next_window.len(), 1, "a still-dead feed must report again");
        assert!(
            is_tracked(&tracker, instrument_id),
            "tracking must persist so staleness stays observable"
        );
    }

    #[rstest]
    fn stale_books_skip_book_owned_by_running_recovery() {
        let tracker = BookSyncTracker::default();
        let owned = InstrumentId::from("BTC-USDT.OKX");
        let unowned = InstrumentId::from("ETH-USDT.OKX");
        let now = Instant::now();
        let earlier = now.checked_sub(Duration::from_secs(6)).unwrap();
        tracker.record_subscription(owned, earlier, SnapshotGate::default());
        tracker.record_subscription(unowned, earlier, SnapshotGate::default());
        let _recovery = tracker.claim_recovery(owned).unwrap();

        let stale = tracker.stale_books(Duration::from_secs(5), now);

        assert_eq!(stale.len(), 1);
        assert_eq!(stale[0].instrument_id, unowned);
    }

    #[rstest]
    fn seed_pending_snapshots_filters_by_socket_scope() {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let public_instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let spread_instrument_id = InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX");
        let now = Instant::now();

        book_channels.insert(public_instrument_id, OKXBookChannel::Book);
        book_channels.insert(spread_instrument_id, OKXBookChannel::SprdBooks5);

        for id in [public_instrument_id, spread_instrument_id] {
            tracker.record_subscription(id, now, SnapshotGate::default());
            assert!(tracker.record_snapshot(id, now));
        }

        let public_count = tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Public,
            Duration::from_secs(3),
            now,
        );
        assert_eq!(public_count, 1);
        assert!(has_pending_snapshot(&tracker, public_instrument_id));
        assert!(!has_pending_snapshot(&tracker, spread_instrument_id));

        let business_count = tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Business,
            Duration::from_secs(3),
            now,
        );
        assert_eq!(business_count, 1);
        assert!(has_pending_snapshot(&tracker, spread_instrument_id));
    }

    #[rstest]
    fn expired_reconnect_deadline_claims_one_recovery_and_keeps_tracking() {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();

        book_channels.insert(instrument_id, OKXBookChannel::Book);
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        assert!(tracker.record_snapshot(instrument_id, now));
        tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Public,
            Duration::from_secs(3),
            now.checked_sub(Duration::from_secs(4)).unwrap(),
        );

        let mut first = tracker.claim_expired_snapshot_recoveries(
            &book_channels,
            BookChannelScope::Public,
            now,
        );
        let second = tracker.claim_expired_snapshot_recoveries(
            &book_channels,
            BookChannelScope::Public,
            now,
        );

        assert_eq!(first.len(), 1);
        let (signal, channel, claimed) = first.remove(0);
        let recovery = claimed.expect("recovery for the missing snapshot");
        assert_eq!(signal, missing_snapshot(instrument_id));
        assert_eq!(channel, OKXBookChannel::Book);
        assert!(recovery.is_running());
        assert!(second.is_empty());
        assert!(tracker.claim_recovery(instrument_id).is_none());
        assert!(
            is_tracked(&tracker, instrument_id),
            "snapshot expiry must keep the stale window armed"
        );
        assert!(!has_pending_snapshot(&tracker, instrument_id));
    }

    #[rstest]
    fn expired_claims_leave_other_scope_armed() {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let public_id = InstrumentId::from("BTC-USDT.OKX");
        let spread_id = InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX");
        let now = Instant::now();

        book_channels.insert(public_id, OKXBookChannel::Book);
        book_channels.insert(spread_id, OKXBookChannel::SprdBooks5);

        for id in [public_id, spread_id] {
            tracker.record_subscription(id, now, SnapshotGate::default());
            assert!(tracker.record_snapshot(id, now));
        }

        tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Public,
            Duration::from_secs(3),
            now.checked_sub(Duration::from_secs(4)).unwrap(),
        );
        tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Business,
            Duration::from_secs(3),
            now.checked_sub(Duration::from_secs(4)).unwrap(),
        );
        let public = tracker.claim_expired_snapshot_recoveries(
            &book_channels,
            BookChannelScope::Public,
            now,
        );

        assert_eq!(public.len(), 1);
        assert_eq!(public[0].0, missing_snapshot(public_id));
        assert!(has_pending_snapshot(&tracker, spread_id));
        assert!(!has_pending_snapshot(&tracker, public_id));
    }

    #[rstest]
    fn expired_claims_return_instruments_in_sorted_order() {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let now = Instant::now();

        // Insert in non-sorted order; expiry must still report sorted by instrument
        for id in [
            "ETH-USDT.OKX",
            "BTC-USDT.OKX",
            "SOL-USDT.OKX",
            "DOGE-USDT.OKX",
            "XRP-USDT.OKX",
        ] {
            let id = InstrumentId::from(id);
            book_channels.insert(id, OKXBookChannel::Book);
            tracker.record_subscription(id, now, SnapshotGate::default());
            assert!(tracker.record_snapshot(id, now));
        }

        tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Public,
            Duration::from_secs(3),
            now.checked_sub(Duration::from_secs(4)).unwrap(),
        );

        let expired = tracker.claim_expired_snapshot_recoveries(
            &book_channels,
            BookChannelScope::Public,
            now,
        );

        let instrument_ids: Vec<InstrumentId> = expired
            .iter()
            .map(|(signal, ..)| signal.instrument_id)
            .collect();
        assert_eq!(
            instrument_ids,
            [
                InstrumentId::from("BTC-USDT.OKX"),
                InstrumentId::from("DOGE-USDT.OKX"),
                InstrumentId::from("ETH-USDT.OKX"),
                InstrumentId::from("SOL-USDT.OKX"),
                InstrumentId::from("XRP-USDT.OKX"),
            ]
        );
    }

    #[rstest]
    #[case::public(OKXBookChannel::Book, BookChannelScope::Public)]
    #[case::business(OKXBookChannel::SprdBooks5, BookChannelScope::Business)]
    fn reconnect_deadline_cannot_displace_snapshot_or_successor(
        #[case] channel: OKXBookChannel,
        #[case] scope: BookChannelScope,
        #[values(false, true)] resubscribed: bool,
        #[values(false, true)] claim_first: bool,
    ) {
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        let timeout = Duration::from_secs(10);
        let deadline = now + timeout;
        arm_reconnected_books(&tracker, &channels, &[id], channel, scope, timeout, now);
        let claim = || tracker.claim_expired_snapshot_recoveries(&channels, scope, deadline);
        let early = tracker.claim_expired_snapshot_recoveries(
            &channels,
            scope,
            deadline.checked_sub(Duration::from_millis(1)).unwrap(),
        );

        let claimed = claim_first.then(claim);

        let successor = if resubscribed {
            tracker.remove(id);
            Some(tracker.record_subscription(id, deadline, SnapshotGate::default()))
        } else {
            assert_eq!(
                tracker.validate_sequence(id, true, &[(Some(-1), 200)], deadline),
                BookSequenceOutcome::Accept
            );
            None
        };

        let late = claim();

        if let Some(cancel) = successor {
            assert!(!cancel.is_cancelled());
            assert_eq!(
                tracker.validate_sequence(id, true, &[(Some(-1), 200)], deadline),
                BookSequenceOutcome::Accept
            );
        }

        assert!(early.is_empty());
        assert!(late.is_empty());

        if let Some(mut expired) = claimed {
            assert_eq!(expired.len(), 1);
            let (signal, claimed_channel, claimed) = expired.remove(0);
            let recovery = claimed.expect("recovery for the missing snapshot");
            assert_eq!(signal, missing_snapshot(id));
            assert_eq!(claimed_channel, channel);
            assert_eq!(recovery.is_accepted(), !resubscribed);
            assert_eq!(recovery.cancellation.is_cancelled(), resubscribed);
            assert!(!recovery.begin_replacement());
        }

        assert_eq!(
            tracker.validate_sequence(id, false, &[(Some(200), 201)], deadline),
            BookSequenceOutcome::Accept
        );
    }

    #[rstest]
    #[case::public(OKXBookChannel::Book, BookChannelScope::Public)]
    #[case::business(OKXBookChannel::SprdBooks5, BookChannelScope::Business)]
    fn expired_claims_exclude_concurrent_snapshot_or_successor(
        #[case] channel: OKXBookChannel,
        #[case] scope: BookChannelScope,
        #[values(false, true)] resubscribed: bool,
    ) {
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let now = Instant::now();
        let timeout = Duration::from_secs(10);

        // Many books keep the claiming thread busy after the last deadline is consumed
        let ids = (0..1_000)
            .map(|index| InstrumentId::from(format!("T{index:03}-USDT.OKX")))
            .collect::<Vec<_>>();
        let last = *ids.last().unwrap();
        arm_reconnected_books(&tracker, &channels, &ids, channel, scope, timeout, now);

        let (expired, successor) = thread::scope(|threads| {
            let claims = threads.spawn(|| {
                tracker.claim_expired_snapshot_recoveries(&channels, scope, now + timeout)
            });

            while has_pending_snapshot(&tracker, last) && !claims.is_finished() {
                thread::yield_now();
            }

            let successor = if resubscribed {
                Some(tracker.record_subscription(last, now, SnapshotGate::default()))
            } else {
                assert_eq!(
                    tracker.validate_sequence(last, true, &[(Some(-1), 200)], now),
                    BookSequenceOutcome::Accept
                );
                None
            };

            (claims.join().unwrap(), successor)
        });

        assert_eq!(expired.len(), ids.len());

        if let Some(cancel) = successor {
            assert!(!cancel.is_cancelled());
        } else {
            assert_eq!(last_sequence(&tracker, last), Some(200));
        }
    }

    #[rstest]
    #[case::public(OKXBookChannel::Book, BookChannelScope::Public)]
    #[case::business(OKXBookChannel::SprdBooks5, BookChannelScope::Business)]
    fn expired_reconnect_deadline_keeps_running_recovery(
        #[case] channel: OKXBookChannel,
        #[case] scope: BookChannelScope,
    ) {
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        let timeout = Duration::from_secs(10);
        channels.insert(id, channel);
        tracker.record_subscription(id, now, SnapshotGate::default());
        let recovery = tracker.claim_recovery(id).unwrap();
        tracker.reset_sequences(&channels, scope);
        assert_eq!(
            tracker.seed_pending_snapshots(&channels, scope, timeout, now),
            1
        );

        let expired = tracker.claim_expired_snapshot_recoveries(&channels, scope, now + timeout);

        assert_eq!(expired.len(), 1);
        let (signal, claimed_channel, claimed) = &expired[0];
        assert_eq!(*signal, missing_snapshot(id));
        assert_eq!(*claimed_channel, channel);
        assert!(claimed.is_none());
        assert!(recovery.is_running());
        assert!(!has_pending_snapshot(&tracker, id));
    }

    #[rstest]
    #[case::public(OKXBookChannel::Book, BookChannelScope::Public)]
    #[case::business(OKXBookChannel::SprdBooks5, BookChannelScope::Business)]
    fn unrepresentable_reconnect_deadline_leaves_book_unowned(
        #[case] channel: OKXBookChannel,
        #[case] scope: BookChannelScope,
    ) {
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        channels.insert(id, channel);
        tracker.record_subscription(id, now, SnapshotGate::default());
        assert_eq!(
            tracker.validate_sequence(id, true, &[(Some(-1), 100)], now),
            BookSequenceOutcome::Accept
        );
        tracker.reset_sequences(&channels, scope);

        let armed =
            tracker.seed_pending_snapshots(&channels, scope, Duration::from_secs(u64::MAX), now);
        let update = tracker.validate_sequence(id, false, &[(Some(100), 101)], now);
        let snapshot = tracker.validate_sequence(id, true, &[(Some(-1), 200)], now);
        let next = tracker.validate_sequence(id, false, &[(Some(200), 201)], now);

        assert_eq!(armed, 0);
        assert_eq!(update, BookSequenceOutcome::Recover);
        assert_eq!(snapshot, BookSequenceOutcome::Accept);
        assert_eq!(next, BookSequenceOutcome::Accept);
    }

    #[rstest]
    fn recovery_has_one_owner_and_requires_snapshot() {
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        let recovery = tracker.claim_recovery(instrument_id).unwrap();
        assert!(tracker.claim_recovery(instrument_id).is_none());
        assert_eq!(
            tracker.validate_sequence(instrument_id, false, &[(Some(1), 2)], now),
            BookSequenceOutcome::Suppress
        );
        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Pending
        ));
        assert_eq!(
            tracker.validate_sequence(instrument_id, true, &[(Some(-1), 10)], now),
            BookSequenceOutcome::Accept
        );
        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Accepted
        ));
        assert_eq!(
            tracker.validate_sequence(instrument_id, false, &[(Some(10), 11)], now),
            BookSequenceOutcome::Accept
        );
    }

    #[rstest]
    fn rejection_after_completed_recovery_starts_new_episode() {
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        let recovery = tracker.claim_recovery(instrument_id).unwrap();
        assert_eq!(
            tracker.validate_sequence(instrument_id, true, &[(Some(-1), 10)], now),
            BookSequenceOutcome::Accept
        );

        let error = OKXWsError::OkxError {
            error_code: "50011".into(),
            message: "Rate limited".into(),
        };

        assert!(!tracker.reject_recovery(instrument_id, error));
        let replacement = tracker
            .claim_recovery(instrument_id)
            .expect("new recovery owner");
        assert!(recovery.cancellation.is_cancelled());
        assert!(!replacement.cancellation.is_cancelled());
    }

    #[rstest]
    #[case::unsubscribe(0)]
    #[case::completed_reconnect(1)]
    #[case::shutdown(2)]
    #[case::resubscribe(3)]
    fn obsolete_recovery_cannot_affect_replacement(#[case] boundary: u8) {
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        channels.insert(instrument_id, OKXBookChannel::Book);
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        let obsolete = tracker.claim_recovery(instrument_id).unwrap();

        match boundary {
            0 => assert!(!tracker.remove(instrument_id)),
            1 => {
                obsolete.outcome.send_replace(BookRecoveryOutcome::Accepted);
                tracker.reset_sequences(&channels, BookChannelScope::Public);
            }
            2 => tracker.clear(),
            3 => {
                tracker.record_subscription(instrument_id, now, SnapshotGate::default());
            }
            _ => unreachable!(),
        }

        assert!(obsolete.cancellation.is_cancelled());
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        let current = tracker.claim_recovery(instrument_id).unwrap();
        assert!(!obsolete.begin_replacement());
        assert!(!current.cancellation.is_cancelled());
        assert_eq!(
            tracker.validate_sequence(instrument_id, true, &[(Some(-1), 20)], now),
            BookSequenceOutcome::Accept
        );
        assert!(current.is_accepted());
    }

    #[rstest]
    #[case::public(OKXBookChannel::Book, BookChannelScope::Public)]
    #[case::rpi(OKXBookChannel::BooksRpi, BookChannelScope::Public)]
    #[case::business(OKXBookChannel::SprdBooks5, BookChannelScope::Business)]
    fn reconnect_preserves_active_recovery(
        #[case] channel: OKXBookChannel,
        #[case] scope: BookChannelScope,
        #[values(0, 1, 2, 3)] phase: u8,
        #[values(Duration::ZERO, Duration::from_secs(3))] timeout: Duration,
    ) {
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        channels.insert(id, channel);
        tracker.record_subscription(id, now, SnapshotGate::default());
        let recovery = tracker.claim_recovery(id).unwrap();

        if phase > 0 {
            assert!(recovery.begin_replacement());
        }

        if phase > 1 {
            recovery.gate.open();
        }

        if phase == 3 {
            assert!(
                tracker.reject_recovery(id, OKXWsError::OperationTimeout { timeout_ms: 3_000 })
            );
        }

        tracker.reset_sequences(&channels, scope);

        if !timeout.is_zero() {
            assert_eq!(
                tracker.seed_pending_snapshots(&channels, scope, timeout, now),
                1
            );
        }

        assert!(!recovery.cancellation.is_cancelled());
        assert!(tracker.claim_recovery(id).is_none());
        assert_eq!(recovery.gate.lock().is_closed(), phase == 1);
        assert_eq!(
            tracker.validate_sequence(id, true, &[(Some(-1), 100)], now),
            if phase == 1 {
                BookSequenceOutcome::Suppress
            } else {
                BookSequenceOutcome::Accept
            },
        );

        if phase == 1 {
            recovery.gate.open();
            assert_eq!(
                tracker.validate_sequence(id, true, &[(Some(-1), 100)], now),
                BookSequenceOutcome::Accept,
            );
        }

        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Accepted
        ));
        assert_eq!(
            tracker.validate_sequence(id, false, &[(Some(100), 101)], now),
            BookSequenceOutcome::Accept,
        );
    }

    #[rstest]
    #[case::accepted(0)]
    #[case::cancelled(1)]
    fn reconnect_retires_inactive_recovery(#[case] phase: u8) {
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        channels.insert(id, OKXBookChannel::Book);
        tracker.record_subscription(id, now, SnapshotGate::default());
        let recovery = tracker.claim_recovery(id).unwrap();

        match phase {
            0 => assert_eq!(
                tracker.validate_sequence(id, true, &[(Some(-1), 100)], now),
                BookSequenceOutcome::Accept,
            ),
            1 => recovery.cancellation.cancel(),
            _ => unreachable!(),
        }

        tracker.reset_sequences(&channels, BookChannelScope::Public);
        let replacement = tracker.claim_recovery(id).expect("fresh recovery owner");

        assert!(recovery.cancellation.is_cancelled());
        assert!(!replacement.cancellation.is_cancelled());
        assert_eq!(
            tracker.validate_sequence(id, true, &[(Some(-1), 200)], now),
            BookSequenceOutcome::Accept,
        );
    }

    #[rstest]
    #[case::disabled_deadline(Duration::ZERO, BookSequenceOutcome::Recover)]
    #[case::armed_deadline(Duration::from_secs(3), BookSequenceOutcome::Suppress)]
    fn invalid_snapshot_after_reconnect_requests_owner_only_without_deadline(
        #[case] timeout: Duration,
        #[case] expected: BookSequenceOutcome,
    ) {
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        channels.insert(id, OKXBookChannel::Book);
        tracker.record_subscription(id, now, SnapshotGate::default());
        assert_eq!(
            tracker.validate_sequence(id, true, &[(Some(-1), 100)], now),
            BookSequenceOutcome::Accept,
        );
        tracker.reset_sequences(&channels, BookChannelScope::Public);
        if !timeout.is_zero() {
            tracker.seed_pending_snapshots(&channels, BookChannelScope::Public, timeout, now);
        }

        let outcome = tracker.validate_sequence(id, true, &[(Some(150), 160)], now);

        assert_eq!(outcome, expected);
    }

    #[rstest]
    fn remove_clears_tracking_state() {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();

        book_channels.insert(instrument_id, OKXBookChannel::Book);
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Public,
            Duration::from_secs(3),
            now,
        );

        tracker.remove(instrument_id);

        assert!(is_empty(&tracker));
    }

    #[rstest]
    #[case::public(OKXBookChannel::Book, BookChannelScope::Public)]
    #[case::spread(OKXBookChannel::SprdBooks5, BookChannelScope::Business)]
    fn stale_channel_intent_cannot_restore_removed_tracker(
        #[case] channel: OKXBookChannel,
        #[case] scope: BookChannelScope,
    ) {
        let id = InstrumentId::from("BTC-USDT.OKX");
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let now = Instant::now();
        channels.insert(id, channel);
        let wait = tracker.record_subscription(id, now, SnapshotGate::default());
        tracker.remove(id);

        let frame = if channel == OKXBookChannel::SprdBooks5 {
            BookFrame::Snapshot(Ok(Vec::new()))
        } else {
            BookFrame::Deltas {
                is_snapshot: true,
                sequences: &[(Some(-1), 10)],
                parsed: Ok(Vec::new()),
            }
        };

        let result = tracker.apply_frame(
            &channels,
            id,
            &ws_channel_for_book(channel),
            frame,
            true,
            |_| panic!("Retired book published"),
        );
        tracker.reset_sequences(&channels, scope);
        let seeded = tracker.seed_pending_snapshots(&channels, scope, Duration::from_secs(3), now);

        assert!(wait.is_cancelled());
        assert!(result.is_none());
        assert_eq!(seeded, 0);
        assert!(is_empty(&tracker));
    }

    #[rstest]
    fn clear_removes_all_tracking_state() {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let public_instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let spread_instrument_id = InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX");
        let now = Instant::now();

        book_channels.insert(public_instrument_id, OKXBookChannel::Book);
        book_channels.insert(spread_instrument_id, OKXBookChannel::SprdBooks5);
        tracker.record_subscription(public_instrument_id, now, SnapshotGate::default());
        tracker.record_subscription(spread_instrument_id, now, SnapshotGate::default());
        tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Public,
            Duration::from_secs(3),
            now,
        );
        tracker.seed_pending_snapshots(
            &book_channels,
            BookChannelScope::Business,
            Duration::from_secs(3),
            now,
        );

        tracker.clear();

        assert!(is_empty(&tracker));
    }

    #[rstest]
    #[case::before_tracker_removal(true)]
    #[case::after_tracker_removal(false)]
    fn sequence_suppresses_frames_without_channel_intent(#[case] tracked: bool) {
        let channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let wait = tracker.record_subscription(id, Instant::now(), SnapshotGate::default());
        if !tracked {
            tracker.remove(id);
        }

        let frame = BookFrame::Deltas {
            is_snapshot: true,
            sequences: &[(Some(-1), 100)],
            parsed: Ok(Vec::new()),
        };
        let result = tracker.apply_frame(&channels, id, &OKXWsChannel::Books, frame, true, |_| {
            panic!("Unsubscribed book published");
        });

        assert!(result.is_none());
        assert_eq!(wait.is_cancelled(), !tracked);
        assert_eq!(is_tracked(&tracker, id), tracked);
    }

    #[rstest]
    fn sequence_accepts_snapshot_and_linked_update_with_skipped_sequence_ids() {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();

        book_channels.insert(instrument_id, OKXBookChannel::BooksRpi);
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());

        let snapshot = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::BooksRpi,
            true,
            &[(Some(-1), 1_226)],
            now,
        );
        let update = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::BooksRpi,
            false,
            &[(Some(1_226), 1_230)],
            now,
        );

        assert_eq!(snapshot, BookSequenceOutcome::Accept);
        assert_eq!(update, BookSequenceOutcome::Accept);
        assert_eq!(last_sequence(&tracker, instrument_id), Some(1_230));
    }

    #[rstest]
    #[case::stale(Some(-1), 90)]
    #[case::duplicate(Some(-1), 105)]
    #[case::newer(Some(-1), 110)]
    #[case::malformed(Some(105), 110)]
    fn sequence_suppresses_unsolicited_snapshot_without_mutating_state(
        #[case] previous: Option<i64>,
        #[case] sequence: u64,
        #[values(false, true)] recovered: bool,
    ) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        tracker.record_subscription(id, now, SnapshotGate::default());
        let owner = recovered.then(|| tracker.claim_recovery(id).unwrap());

        assert_eq!(
            tracker.validate_sequence(id, true, &[(Some(-1), 100)], now),
            BookSequenceOutcome::Accept,
        );
        let updated_at = now + Duration::from_secs(1);
        assert_eq!(
            tracker.validate_sequence(id, false, &[(Some(100), 105)], updated_at),
            BookSequenceOutcome::Accept,
        );

        let outcome = tracker.validate_sequence(
            id,
            true,
            &[(previous, sequence)],
            now + Duration::from_secs(2),
        );

        assert_eq!(outcome, BookSequenceOutcome::Suppress);

        {
            let mut books = tracker.books.lock();
            let book = books.get_mut(&id).unwrap();
            assert_eq!(*book.phase(), BookPhase::Synced(Some(105)));
            assert!(!book.has_pending_snapshot());
            // The suppressed snapshot must not refresh the last update time
            assert_eq!(
                book.stale(Duration::ZERO, now + Duration::from_secs(2)),
                Some(Duration::from_secs(1))
            );
        }

        if let Some(owner) = &owner {
            assert!(owner.is_accepted());
            assert!(!owner.cancellation.is_cancelled());
        }

        assert_eq!(
            tracker.validate_sequence(id, false, &[(Some(105), 110)], now + Duration::from_secs(3)),
            BookSequenceOutcome::Accept,
        );
        assert_eq!(last_sequence(&tracker, id), Some(110));
    }

    #[rstest]
    fn recurring_snapshots_remain_accepted() {
        let tracker = BookSyncTracker::default();
        let channels = AtomicMap::new();
        let id = InstrumentId::from("BTC-USDT-SPREAD.OKX");
        let now = Instant::now();
        channels.insert(id, OKXBookChannel::SprdBooks5);
        tracker.record_subscription(id, now, SnapshotGate::default());

        let first = tracker.record_snapshot_if_subscribed(&channels, id, now);
        let updated_at = now + Duration::from_secs(1);
        let next = tracker.record_snapshot_if_subscribed(&channels, id, updated_at);

        assert!(first);
        assert!(next);
        assert_eq!(
            tracker
                .books
                .lock()
                .get_mut(&id)
                .unwrap()
                .stale(Duration::ZERO, updated_at + Duration::from_secs(1)),
            Some(Duration::from_secs(1))
        );
        assert!(!has_pending_snapshot(&tracker, id));
    }

    #[rstest]
    fn sequence_gap_requests_one_recovery_and_waits_for_snapshot() {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();

        book_channels.insert(instrument_id, OKXBookChannel::BooksRpi);
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        assert_eq!(
            tracker.validate_sequence_if_subscribed(
                &book_channels,
                instrument_id,
                &OKXWsChannel::BooksRpi,
                true,
                &[(Some(-1), 1_226)],
                now,
            ),
            BookSequenceOutcome::Accept
        );

        let gap = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::BooksRpi,
            false,
            &[(Some(1_225), 1_230)],
            now,
        );
        let unowned = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::BooksRpi,
            false,
            &[(Some(1_230), 1_231)],
            now,
        );
        let recovery = tracker.claim_recovery(instrument_id).unwrap();
        let owned = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::BooksRpi,
            false,
            &[(Some(1_231), 1_232)],
            now,
        );
        let snapshot = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::BooksRpi,
            true,
            &[(Some(-1), 2_000)],
            now,
        );
        let linked = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::BooksRpi,
            false,
            &[(Some(2_000), 2_004)],
            now,
        );

        assert_eq!(gap, BookSequenceOutcome::Recover);
        assert_eq!(unowned, BookSequenceOutcome::Recover);
        assert_eq!(owned, BookSequenceOutcome::Suppress);
        assert_eq!(snapshot, BookSequenceOutcome::Accept);
        assert_eq!(linked, BookSequenceOutcome::Accept);
        assert!(recovery.is_accepted());
        assert_eq!(last_sequence(&tracker, instrument_id), Some(2_004));
        assert!(!has_pending_snapshot(&tracker, instrument_id));
    }

    // Without a deadline after reconnect, nothing owns the book, so an incremental asks for one
    #[rstest]
    #[case::disabled_deadline(Duration::ZERO, BookSequenceOutcome::Recover)]
    #[case::armed_deadline(Duration::from_secs(3), BookSequenceOutcome::Suppress)]
    fn sequence_reset_suppresses_updates_until_fresh_snapshot(
        #[case] timeout: Duration,
        #[case] expected: BookSequenceOutcome,
    ) {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();

        book_channels.insert(instrument_id, OKXBookChannel::Book);
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        assert_eq!(
            tracker.validate_sequence_if_subscribed(
                &book_channels,
                instrument_id,
                &OKXWsChannel::Books,
                true,
                &[(Some(-1), 100)],
                now,
            ),
            BookSequenceOutcome::Accept
        );

        tracker.reset_sequences(&book_channels, BookChannelScope::Public);
        if !timeout.is_zero() {
            tracker.seed_pending_snapshots(&book_channels, BookChannelScope::Public, timeout, now);
        }

        let update = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::Books,
            false,
            &[(Some(100), 101)],
            now,
        );
        let snapshot = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::Books,
            true,
            &[(Some(-1), 200)],
            now,
        );

        assert_eq!(update, expected);
        assert_eq!(snapshot, BookSequenceOutcome::Accept);
        assert_eq!(last_sequence(&tracker, instrument_id), Some(200));
    }

    #[rstest]
    fn sequence_missing_previous_id_requests_recovery() {
        let book_channels = AtomicMap::new();
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();

        book_channels.insert(instrument_id, OKXBookChannel::Book);
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        assert_eq!(
            tracker.validate_sequence_if_subscribed(
                &book_channels,
                instrument_id,
                &OKXWsChannel::Books,
                true,
                &[(Some(-1), 100)],
                now,
            ),
            BookSequenceOutcome::Accept
        );

        let update = tracker.validate_sequence_if_subscribed(
            &book_channels,
            instrument_id,
            &OKXWsChannel::Books,
            false,
            &[(None, 101)],
            now,
        );

        assert_eq!(update, BookSequenceOutcome::Recover);
    }

    #[rstest]
    #[case::incremental(false)]
    #[case::full_snapshot(true)]
    fn replacement_blocks_snapshot_acceptance_until_sends_complete(#[case] full_snapshot: bool) {
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        let recovery = tracker.claim_recovery(instrument_id).unwrap();

        let snapshot = || {
            if full_snapshot {
                tracker.record_snapshot(instrument_id, now)
            } else {
                tracker.validate_sequence(instrument_id, true, &[(Some(-1), 42)], now)
                    == BookSequenceOutcome::Accept
            }
        };

        assert!(recovery.begin_replacement());
        assert!(!snapshot());
        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Pending
        ));
        recovery.gate.open();
        assert!(snapshot());
        assert!(!recovery.begin_replacement());
        assert!(!recovery.gate.lock().is_closed());
        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Accepted
        ));
    }

    #[rstest]
    fn rejected_replacement_stays_owned_until_next_write_confirms() {
        let tracker = BookSyncTracker::default();
        let instrument_id = InstrumentId::from("BTC-USDT.OKX");
        let now = Instant::now();
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        let recovery = tracker.claim_recovery(instrument_id).unwrap();
        assert!(recovery.begin_replacement());
        assert!(tracker.reject_recovery(
            instrument_id,
            OKXWsError::SendFailed("subscribe stalled".into())
        ));

        let during_write = tracker.validate_sequence(instrument_id, true, &[(Some(-1), 42)], now);
        let second_owner = tracker.claim_recovery(instrument_id);
        recovery.gate.open();
        let after_write = tracker.validate_sequence(instrument_id, true, &[(Some(-1), 43)], now);

        assert_eq!(during_write, BookSequenceOutcome::Suppress);
        assert!(second_owner.is_none());
        assert_eq!(after_write, BookSequenceOutcome::Accept);
        assert!(recovery.is_accepted());
        assert!(!recovery.cancellation.is_cancelled());
    }

    #[rstest]
    fn recovery_event_order_preserves_snapshot_and_owner_guards() {
        // Covers every ordering of five tracker events
        for trace in 0_u32..6_u32.pow(5) {
            let tracker = BookSyncTracker::default();
            let id = InstrumentId::from("BTC-USDT.OKX");
            let now = Instant::now();
            tracker.record_subscription(id, now, SnapshotGate::default());
            let mut owner = tracker.claim_recovery(id).unwrap();
            let mut obsolete = Vec::new();
            let mut pending = false;
            let mut accepted = false;
            let mut steps = trace;
            for step in 0..5 {
                let event = steps % 6;
                steps /= 6;

                match event {
                    0 => {
                        let expected = !accepted;
                        assert_eq!(
                            owner.begin_replacement(),
                            expected,
                            "trace={trace}, step={step}"
                        );
                        pending |= expected;
                    }
                    1 => {
                        owner.gate.open();
                        pending = false;
                    }
                    2 => {
                        let expected = if pending || accepted {
                            BookSequenceOutcome::Suppress
                        } else {
                            BookSequenceOutcome::Accept
                        };

                        assert_eq!(
                            tracker.validate_sequence(id, true, &[(Some(-1), 10)], now),
                            expected,
                            "trace={trace}, step={step}"
                        );
                        accepted |= expected == BookSequenceOutcome::Accept;
                    }
                    3 => {
                        let error = OKXWsError::SendFailed("rejected".into());
                        assert_eq!(
                            tracker.reject_recovery(id, error),
                            !accepted,
                            "trace={trace}, step={step}"
                        );
                    }
                    4 => {
                        tracker.record_subscription(id, now, SnapshotGate::default());
                        assert!(owner.cancellation.is_cancelled());
                        obsolete.push(owner);
                        owner = tracker.claim_recovery(id).unwrap();
                        pending = false;
                        accepted = false;
                    }
                    5 => {
                        for previous in &obsolete {
                            assert!(!previous.begin_replacement(), "trace={trace}, step={step}");
                        }
                    }
                    _ => unreachable!(),
                }

                assert!(
                    !owner.cancellation.is_cancelled(),
                    "trace={trace}, step={step}"
                );
                assert_eq!(
                    matches!(*owner.outcome.borrow(), BookRecoveryOutcome::Accepted),
                    accepted,
                    "trace={trace}, step={step}"
                );
            }
        }
    }

    fn arm_reconnected_books(
        tracker: &BookSyncTracker,
        channels: &AtomicMap<InstrumentId, OKXBookChannel>,
        ids: &[InstrumentId],
        channel: OKXBookChannel,
        scope: BookChannelScope,
        timeout: Duration,
        now: Instant,
    ) {
        channels.store(ids.iter().map(|id| (*id, channel)).collect());

        for id in ids {
            tracker.record_subscription(*id, now, SnapshotGate::default());
            assert_eq!(
                tracker.validate_sequence(*id, true, &[(Some(-1), 100)], now),
                BookSequenceOutcome::Accept
            );
        }

        tracker.reset_sequences(channels, scope);
        assert_eq!(
            tracker.seed_pending_snapshots(channels, scope, timeout, now),
            ids.len()
        );
    }

    fn missing_snapshot(instrument_id: InstrumentId) -> BookSyncSignal {
        BookSyncSignal {
            instrument_id,
            kind: BookSyncSignalKind::SnapshotMissing,
        }
    }

    fn is_tracked(tracker: &BookSyncTracker, instrument_id: InstrumentId) -> bool {
        tracker.books.lock().contains_key(&instrument_id)
    }

    fn has_pending_snapshot(tracker: &BookSyncTracker, instrument_id: InstrumentId) -> bool {
        tracker
            .books
            .lock()
            .get(&instrument_id)
            .is_some_and(Book::has_pending_snapshot)
    }

    fn last_sequence(tracker: &BookSyncTracker, instrument_id: InstrumentId) -> Option<u64> {
        tracker
            .books
            .lock()
            .get(&instrument_id)
            .and_then(|book| book.position().copied().flatten())
    }

    fn is_empty(tracker: &BookSyncTracker) -> bool {
        tracker.books.lock().is_empty()
    }
}
