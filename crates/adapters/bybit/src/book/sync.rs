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

//! Adapter-local order book synchronization state for Bybit.
//!
//! [`BookSyncTracker`] applies Bybit update ID linkage to the shared per-book [`BookSync`]
//! lifecycle and decides whether to accept a book frame, suppress it, or request recovery. A
//! book's position is the update ID `u` of its last accepted frame.
//!
//! Every snapshot replaces the book, as the venue requires: Bybit sends one after each subscribe,
//! resends one after a service restart, and sends only snapshots at depth 1. A snapshot can carry
//! an update ID below the book's position, since the venue serves it from an earlier state. A
//! delta must carry the update ID that follows the book's position; any other delta is a gap.
//!
//! Claiming, accepting, and resetting recovery stay under the tracker's state lock so competing
//! events cannot independently change ownership. Snapshot gates coordinate acceptance with
//! transport sends. This module performs state transitions; [`super::recovery`] runs the
//! asynchronous subscription and retry work.
//!
//! Every delta for an unsynced book goes through [`BookSync::gap`] once the initial subscription
//! write completes, so a book that no running recovery or armed deadline owns keeps requesting
//! recovery. The data client claims only after it has a depth and socket to recover with; an early
//! return leaves the book unowned for the next delta.

use std::sync::{Arc, Weak};

use ahash::AHashMap;
use nautilus_common::live::dst::time::{Duration, Instant};
use nautilus_live::book::{snapshot::SnapshotGate, sync::BookSync};
use nautilus_model::identifiers::InstrumentId;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;

use super::{BookSequenceOutcome, BookSyncSignal, BookSyncSignalKind, recovery::BookRecovery};
use crate::{common::enums::BybitProductType, websocket::error::BybitWsError};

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
        let mut sync = BookSync::new(now);
        let cancel = sync.expect_snapshot(gate);

        let book = Book {
            sync,
            recovery: Weak::new(),
        };

        self.books.lock().insert(instrument_id, book);
        cancel
    }

    pub(crate) fn remove(&self, instrument_id: InstrumentId) {
        self.books.lock().remove(&instrument_id);
    }

    pub(crate) fn clear(&self) {
        self.books.lock().clear();
    }

    /// Removes a book whose initial subscription failed, returning `false` when a later
    /// unsubscribe or resubscribe already replaced it.
    pub(crate) fn remove_subscription(
        &self,
        instrument_id: InstrumentId,
        cancel: &CancellationToken,
    ) -> bool {
        let mut books = self.books.lock();

        if cancel.is_cancelled() {
            return false;
        }

        books.remove(&instrument_id).is_some()
    }

    pub(crate) fn accept_snapshot<T>(
        &self,
        instrument_id: InstrumentId,
        parse: impl FnOnce() -> Result<(u64, T), BybitWsError>,
    ) -> Result<T, BookSequenceOutcome> {
        let mut books = self.books.lock();

        let Some(book) = books.get_mut(&instrument_id) else {
            return Err(BookSequenceOutcome::Suppress);
        };

        if book.sync.is_send_pending() {
            return Err(BookSequenceOutcome::Suppress);
        }

        let recovery = book.recovery.upgrade();

        let gate = recovery.as_ref().and_then(|recovery| {
            let gate = recovery.gate.lock();
            recovery.is_running().then_some(gate)
        });

        if gate.as_ref().is_some_and(|gate| gate.is_closed()) {
            return Err(BookSequenceOutcome::Suppress);
        }

        let (update_id, snapshot) = match parse() {
            Ok(parsed) => parsed,
            Err(e) => {
                // Keep the replacement gate locked so a later attempt cannot receive this error
                if gate.is_some() && book.sync.reject(e) {
                    return Err(BookSequenceOutcome::Suppress);
                }

                return Err(book.sync.gap());
            }
        };

        // Shared acceptance takes the replacement gate again to check the current write
        drop(gate);

        if !book.sync.accept_snapshot(update_id, Instant::now()) {
            return Err(BookSequenceOutcome::Suppress);
        }

        book.recovery = Weak::new();
        Ok(snapshot)
    }

    pub(crate) fn validate_delta(
        &self,
        instrument_id: InstrumentId,
        update_id: u64,
        now: Instant,
    ) -> BookSequenceOutcome {
        let mut books = self.books.lock();

        let Some(book) = books.get_mut(&instrument_id).map(|book| &mut book.sync) else {
            return BookSequenceOutcome::Suppress;
        };

        if book.is_send_pending() {
            return BookSequenceOutcome::Suppress;
        }

        let last_update_id = book.position().copied();
        if last_update_id.and_then(|last| last.checked_add(1)) == Some(update_id) {
            book.advance(update_id, now);
            return BookSequenceOutcome::Accept;
        }

        let outcome = book.gap();

        if outcome == BookSequenceOutcome::Recover {
            log::warn!(
                "Book update gap for {instrument_id}: last_update_id={last_update_id:?}, \
                 update_id={update_id}; requesting a fresh snapshot"
            );
        }

        outcome
    }

    pub(crate) fn reset_on_reconnect(&self, product_type: BybitProductType) {
        let mut books = self.books.lock();
        for (_, book) in scoped(&mut books, product_type) {
            book.sync.reset_on_reconnect();
        }
    }

    pub(crate) fn seed_pending_snapshots(
        &self,
        product_type: BybitProductType,
        timeout: Duration,
        now: Instant,
    ) -> usize {
        let deadline = now + timeout;
        let mut books = self.books.lock();

        scoped(&mut books, product_type)
            .map(|(_, book)| book.sync.arm_deadline(deadline))
            .filter(|armed| *armed)
            .count()
    }

    pub(crate) fn take_expired_snapshots(
        &self,
        product_type: BybitProductType,
        now: Instant,
    ) -> Vec<BookSyncSignal> {
        let mut books = self.books.lock();

        let mut expired = scoped(&mut books, product_type)
            .filter_map(|(instrument_id, book)| {
                book.sync.take_expired(now).then_some(BookSyncSignal {
                    instrument_id: *instrument_id,
                    kind: BookSyncSignalKind::SnapshotMissing,
                })
            })
            .collect::<Vec<_>>();

        // Sort by instrument; the book map iterates in per-process hash order
        expired.sort_by_key(|signal| signal.instrument_id);
        expired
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

    pub(crate) fn claim_recovery(&self, instrument_id: InstrumentId) -> Option<Arc<BookRecovery>> {
        self.books
            .lock()
            .get_mut(&instrument_id)
            .filter(|book| !book.sync.is_send_pending())?
            .claim()
    }
}

#[derive(Debug)]
struct Book {
    sync: BookSync<BybitWsError, u64>,
    recovery: Weak<BookRecovery>,
}

impl Book {
    fn claim(&mut self) -> Option<Arc<BookRecovery>> {
        let recovery = self.sync.claim()?;
        self.recovery = Arc::downgrade(&recovery);
        Some(recovery)
    }
}

// Each product type has its own socket, and an instrument's symbol suffix names its product type
fn scoped(
    books: &mut AHashMap<InstrumentId, Book>,
    product_type: BybitProductType,
) -> impl Iterator<Item = (&InstrumentId, &mut Book)> {
    books.iter_mut().filter(move |(instrument_id, _)| {
        BybitProductType::from_suffix(instrument_id.symbol.as_str()) == Some(product_type)
    })
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, thread};

    use nautilus_common::live::dst::time::{Duration, Instant};
    use nautilus_live::book::{
        recovery::BookRecoveryOutcome, snapshot::SnapshotGate, sync::BookPhase,
    };
    use nautilus_model::identifiers::InstrumentId;
    use rstest::rstest;

    use super::{BookSequenceOutcome, BookSyncSignalKind, BookSyncTracker};
    use crate::{common::enums::BybitProductType, websocket::error::BybitWsError};

    const LINEAR: &str = "BTCUSDT-LINEAR.BYBIT";
    const SPOT: &str = "BTCUSDT-SPOT.BYBIT";

    fn synced(tracker: &BookSyncTracker, instrument_id: InstrumentId, update_id: u64) {
        let now = Instant::now();
        tracker.record_subscription(instrument_id, now, SnapshotGate::default());
        let snapshot = tracker.accept_snapshot(instrument_id, || Ok((update_id, ())));
        assert_eq!(snapshot, Ok(()));
    }

    fn phase(tracker: &BookSyncTracker, instrument_id: InstrumentId) -> BookPhase<u64> {
        *tracker.books.lock()[&instrument_id].sync.phase()
    }

    #[rstest]
    fn delta_following_position_advances_book() {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 100);

        let first = tracker.validate_delta(id, 101, Instant::now());
        let second = tracker.validate_delta(id, 102, Instant::now());

        assert_eq!(first, BookSequenceOutcome::Accept);
        assert_eq!(second, BookSequenceOutcome::Accept);
        assert_eq!(phase(&tracker, id), BookPhase::Synced(102));
    }

    #[rstest]
    #[case::skipped(102)]
    #[case::repeated(100)]
    #[case::behind(99)]
    fn unlinked_delta_requests_recovery_until_claimed(#[case] update_id: u64) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 100);

        let first = tracker.validate_delta(id, update_id, Instant::now());
        let again = tracker.validate_delta(id, 101, Instant::now());
        let recovery = tracker.claim_recovery(id).unwrap();
        let owned = tracker.validate_delta(id, 102, Instant::now());

        assert_eq!(first, BookSequenceOutcome::Recover);
        assert_eq!(again, BookSequenceOutcome::Recover);
        assert_eq!(owned, BookSequenceOutcome::Suppress);
        assert!(recovery.is_running());
        assert_eq!(phase(&tracker, id), BookPhase::Recovering);
    }

    // The venue serves a replacement snapshot from an earlier state, so its update ID can go back
    #[rstest]
    #[case::behind(90)]
    #[case::ahead(500)]
    #[case::restart(1)]
    fn snapshot_replaces_synced_book_at_any_update_id(#[case] update_id: u64) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 100);

        let snapshot = tracker.accept_snapshot(id, || Ok((update_id, ())));
        let delta = tracker.validate_delta(id, update_id + 1, Instant::now());

        assert_eq!(snapshot, Ok(()));
        assert_eq!(delta, BookSequenceOutcome::Accept);
        assert_eq!(phase(&tracker, id), BookPhase::Synced(update_id + 1));
    }

    #[rstest]
    fn snapshot_completes_running_recovery_once_write_confirmed() {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 100);
        assert_eq!(
            tracker.validate_delta(id, 102, Instant::now()),
            BookSequenceOutcome::Recover
        );
        let recovery = tracker.claim_recovery(id).unwrap();
        assert!(recovery.begin_replacement());

        let during_write = tracker.accept_snapshot::<()>(id, || {
            panic!("Parsed a snapshot during the replacement write")
        });

        recovery.gate.open();
        let after_write = tracker.accept_snapshot(id, || Ok((200, ())));

        assert_eq!(during_write, Err(BookSequenceOutcome::Suppress));
        assert_eq!(after_write, Ok(()));
        assert!(recovery.is_accepted());
        assert_eq!(phase(&tracker, id), BookPhase::Synced(200));
    }

    #[rstest]
    fn rejected_snapshot_reaches_recovery_after_replacement_write() {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 100);
        let recovery = tracker.claim_recovery(id).unwrap();
        let rejection = BybitWsError::Json("Invalid level".to_string());
        assert!(recovery.begin_replacement());

        let during_write = tracker.accept_snapshot::<()>(id, || Err(rejection.clone()));
        assert_eq!(during_write, Err(BookSequenceOutcome::Suppress));
        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Pending
        ));

        recovery.gate.open();
        let after_write = tracker.accept_snapshot::<()>(id, || Err(rejection));

        assert_eq!(after_write, Err(BookSequenceOutcome::Suppress));
        assert!(matches!(
            &*recovery.outcome.borrow(),
            BookRecoveryOutcome::Rejected(BybitWsError::Json(message)) if message == "Invalid level"
        ));
        assert!(recovery.is_running());
        assert_eq!(phase(&tracker, id), BookPhase::Recovering);
    }

    #[rstest]
    fn rejected_snapshot_finishes_before_replacement_reopens_gate() {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 100);
        let recovery = tracker.claim_recovery(id).unwrap();
        assert!(recovery.begin_replacement());
        recovery.gate.open();

        let (parsing, start_replacement) = mpsc::sync_channel(0);
        let (replacement_requested, request_started) = mpsc::channel();
        let (replacement_finished, previous_outcome) = mpsc::channel();
        let limit = Duration::from_secs(5);

        let (result, outcome) = thread::scope(|scope| {
            let recovery = &recovery;

            scope.spawn(move || {
                start_replacement.recv_timeout(limit).unwrap();
                replacement_requested.send(()).unwrap();
                assert!(recovery.begin_replacement());
                assert!(recovery.gate.lock().is_closed());
                let outcome = recovery.outcome.send_replace(BookRecoveryOutcome::Pending);
                recovery.gate.open();
                replacement_finished.send(outcome).unwrap();
            });

            let result = tracker.accept_snapshot::<()>(id, || {
                parsing.send(()).unwrap();
                request_started.recv_timeout(limit).unwrap();
                Err(BybitWsError::Json("Invalid preceding image".to_string()))
            });

            let outcome = previous_outcome.recv_timeout(limit).unwrap();
            (result, outcome)
        });

        assert_eq!(result, Err(BookSequenceOutcome::Suppress));
        assert!(matches!(
            outcome,
            BookRecoveryOutcome::Rejected(BybitWsError::Json(message))
                if message == "Invalid preceding image"
        ));
        assert!(matches!(
            *recovery.outcome.borrow(),
            BookRecoveryOutcome::Pending
        ));
        assert!(!recovery.gate.lock().is_closed());
        assert!(recovery.is_running());
    }

    #[rstest]
    fn snapshot_acceptance_finishes_before_subscription_replacement() {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 100);
        let (parsing, replace_book) = mpsc::sync_channel(0);

        let (accepted, previous_phase) = thread::scope(|scope| {
            let tracker = &tracker;

            let replacement = scope.spawn(move || {
                replace_book.recv_timeout(Duration::from_secs(5)).unwrap();
                let previous_phase = phase(tracker, id);
                tracker.remove(id);
                tracker.record_subscription(id, Instant::now(), SnapshotGate::default());
                previous_phase
            });

            let accepted = tracker.accept_snapshot(id, || {
                let owns_book = tracker.books.try_lock().is_none();
                parsing.send(()).unwrap();
                assert!(owns_book);
                Ok((200, ()))
            });

            (accepted, replacement.join().unwrap())
        });

        assert_eq!(accepted, Ok(()));
        assert_eq!(previous_phase, BookPhase::Synced(200));
        assert_eq!(phase(&tracker, id), BookPhase::Waiting);
    }

    #[rstest]
    #[case::snapshot(true)]
    #[case::delta(false)]
    fn initial_send_gate_suppresses_frames_until_write_completes(#[case] is_snapshot: bool) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        let now = Instant::now();
        let gate = SnapshotGate::default();
        gate.lock().close();
        let cancel = tracker.record_subscription(id, now, gate.clone());

        let while_sending = if is_snapshot {
            tracker
                .accept_snapshot::<()>(id, || panic!("Parsed a snapshot during the initial write"))
                .unwrap_err()
        } else {
            tracker.validate_delta(id, 100, now)
        };

        let claimed_while_sending = tracker.claim_recovery(id).is_some();
        gate.open();
        let snapshot = tracker.accept_snapshot(id, || Ok((100, ())));

        assert_eq!(while_sending, BookSequenceOutcome::Suppress);
        assert!(!claimed_while_sending);
        assert_eq!(snapshot, Ok(()));
        assert!(cancel.is_cancelled());
        assert!(tracker.claim_subscription_recovery(id, &cancel).is_none());
    }

    #[rstest]
    #[case::write_pending(true, BookSequenceOutcome::Suppress, BookPhase::Waiting)]
    #[case::write_complete(false, BookSequenceOutcome::Recover, BookPhase::Recovering)]
    fn rejected_snapshot_respects_initial_write(
        #[case] write_pending: bool,
        #[case] expected: BookSequenceOutcome,
        #[case] expected_phase: BookPhase<u64>,
    ) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        let gate = SnapshotGate::default();
        if write_pending {
            gate.lock().close();
        }

        let cancel = tracker.record_subscription(id, Instant::now(), gate);
        let rejected = tracker
            .accept_snapshot::<()>(id, || Err(BybitWsError::Json("Invalid level".to_string())));

        assert_eq!(rejected, Err(expected));
        assert_eq!(phase(&tracker, id), expected_phase);
        assert!(!cancel.is_cancelled());
    }

    #[rstest]
    fn untracked_book_suppresses_frames() {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 99);
        tracker.remove(id);

        let snapshot =
            tracker.accept_snapshot::<()>(id, || panic!("Parsed a snapshot after removal"));
        let delta = tracker.validate_delta(id, 101, Instant::now());

        assert_eq!(snapshot, Err(BookSequenceOutcome::Suppress));
        assert_eq!(delta, BookSequenceOutcome::Suppress);
        assert!(tracker.books.lock().is_empty());
    }

    #[rstest]
    #[case::removed(false, true)]
    #[case::replaced(true, false)]
    fn remove_subscription_removes_only_current_book(
        #[case] resubscribed: bool,
        #[case] expected: bool,
    ) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        let cancel = tracker.record_subscription(id, Instant::now(), SnapshotGate::default());

        if resubscribed {
            tracker.record_subscription(id, Instant::now(), SnapshotGate::default());
        }

        let removed = tracker.remove_subscription(id, &cancel);

        assert_eq!(removed, expected);
        assert_eq!(tracker.books.lock().contains_key(&id), !expected);
    }

    #[rstest]
    fn reconnect_resyncs_only_books_of_its_product_type() {
        let tracker = BookSyncTracker::default();
        let linear = InstrumentId::from(LINEAR);
        let spot = InstrumentId::from(SPOT);
        synced(&tracker, linear, 100);
        synced(&tracker, spot, 200);
        let now = Instant::now();

        tracker.reset_on_reconnect(BybitProductType::Linear);
        let armed =
            tracker.seed_pending_snapshots(BybitProductType::Linear, Duration::from_secs(10), now);

        let rejected = tracker.accept_snapshot::<()>(linear, || {
            Err(BybitWsError::Json("Invalid level".to_string()))
        });

        let linear_delta = tracker.validate_delta(linear, 101, now);
        let spot_delta = tracker.validate_delta(spot, 201, now);
        let spot_expired =
            tracker.take_expired_snapshots(BybitProductType::Spot, now + Duration::from_secs(10));
        let linear_expired =
            tracker.take_expired_snapshots(BybitProductType::Linear, now + Duration::from_secs(10));

        assert_eq!(armed, 1);
        assert_eq!(rejected, Err(BookSequenceOutcome::Suppress));
        assert_eq!(linear_delta, BookSequenceOutcome::Suppress);
        assert_eq!(spot_delta, BookSequenceOutcome::Accept);
        assert!(spot_expired.is_empty());
        assert_eq!(linear_expired.len(), 1);
        assert_eq!(linear_expired[0].instrument_id, linear);
        assert_eq!(linear_expired[0].kind, BookSyncSignalKind::SnapshotMissing);
        assert_eq!(phase(&tracker, spot), BookPhase::Synced(201));
    }

    #[rstest]
    fn reconnect_keeps_running_recovery() {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 100);
        let recovery = tracker.claim_recovery(id).unwrap();

        tracker.reset_on_reconnect(BybitProductType::Linear);

        assert!(recovery.is_running());
        assert!(tracker.claim_recovery(id).is_none());
    }

    #[rstest]
    fn take_expired_snapshots_returns_instruments_in_sorted_order() {
        let tracker = BookSyncTracker::default();
        let now = Instant::now();
        let ids = [
            "SOLUSDT-LINEAR.BYBIT",
            "BTCUSDT-LINEAR.BYBIT",
            "XRPUSDT-LINEAR.BYBIT",
            "ETHUSDT-LINEAR.BYBIT",
        ]
        .map(InstrumentId::from);

        for id in ids {
            synced(&tracker, id, 100);
        }

        tracker.reset_on_reconnect(BybitProductType::Linear);
        tracker.seed_pending_snapshots(BybitProductType::Linear, Duration::from_secs(1), now);
        let expired =
            tracker.take_expired_snapshots(BybitProductType::Linear, now + Duration::from_secs(1));

        let mut sorted = ids.to_vec();
        sorted.sort();
        assert_eq!(
            expired
                .iter()
                .map(|signal| signal.instrument_id)
                .collect::<Vec<_>>(),
            sorted
        );
    }

    #[rstest]
    #[case::removed(false)]
    #[case::cleared(true)]
    fn removing_book_cancels_its_recovery(#[case] clear: bool) {
        let tracker = BookSyncTracker::default();
        let id = InstrumentId::from(LINEAR);
        synced(&tracker, id, 100);
        let recovery = tracker.claim_recovery(id).unwrap();

        if clear {
            tracker.clear();
        } else {
            tracker.remove(id);
        }

        assert!(recovery.cancellation.is_cancelled());
        assert!(tracker.books.lock().is_empty());
    }
}
