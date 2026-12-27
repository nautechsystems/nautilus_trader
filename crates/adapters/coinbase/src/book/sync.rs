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

//! Adapter-local order book synchronization state for Coinbase.
//!
//! [`BookSyncTracker`] applies Coinbase connection gaps to the shared per-book [`BookSync`]
//! lifecycle and decides whether to accept a book event, suppress it, or request recovery. Books
//! carry no venue position: `level2` events have no per-book sequence, and connection continuity
//! is checked once per envelope by the feed handler.
//!
//! A snapshot replaces the whole book, so any snapshot that passes the write gates is accepted.
//! Claiming, accepting, and resetting recovery stay under the tracker's state lock so competing
//! events cannot independently change ownership. This module performs state transitions;
//! [`super::recovery`] runs the asynchronous subscription and retry work.
//!
//! Every update for an unsynced book goes through [`BookSync::gap`] once the initial subscription
//! write completes, so a book that no running recovery or armed deadline owns keeps requesting
//! recovery. The data client claims only after it has a product and socket to recover with; an
//! early return leaves the book unowned for the next update.

use std::sync::Arc;

use ahash::AHashMap;
use nautilus_common::live::dst::time::{Duration, Instant};
use nautilus_core::AtomicMap;
use nautilus_live::book::{
    snapshot::SnapshotGate,
    sync::{BookPhase, BookSync},
};
use nautilus_model::identifiers::InstrumentId;
use parking_lot::Mutex;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{BookSequenceOutcome, recovery::BookRecovery};
use crate::websocket::error::CoinbaseWsError;

type Book = BookSync<CoinbaseWsError>;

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

    pub(crate) fn remove(&self, instrument_id: InstrumentId) {
        self.books.lock().remove(&instrument_id);
    }

    pub(crate) fn clear(&self) {
        self.books.lock().clear();
    }

    pub(crate) fn record_snapshot_if(
        &self,
        instrument_id: InstrumentId,
        now: Instant,
        is_current: impl FnOnce() -> bool,
    ) -> bool {
        self.books
            .lock()
            .get_mut(&instrument_id)
            .is_some_and(|book| is_current() && book.accept_snapshot((), now))
    }

    pub(crate) fn validate_update_if(
        &self,
        instrument_id: InstrumentId,
        now: Instant,
        is_current: impl FnOnce() -> bool,
    ) -> BookSequenceOutcome {
        let mut books = self.books.lock();

        let Some(book) = books.get_mut(&instrument_id) else {
            return BookSequenceOutcome::Suppress;
        };

        // Updates before the initial write completes belong to an earlier subscription
        if !is_current() || book.is_send_pending() {
            return BookSequenceOutcome::Suppress;
        }

        if book.advance((), now) {
            return BookSequenceOutcome::Accept;
        }

        book.gap()
    }

    pub(crate) fn claim_lost_snapshot_recovery(
        &self,
        instrument_id: InstrumentId,
        is_current: impl FnOnce() -> bool,
    ) -> Option<Arc<BookRecovery>> {
        let mut books = self.books.lock();
        let book = books.get_mut(&instrument_id).filter(|_| is_current())?;
        let error = CoinbaseWsError::ChannelSend(
            "book snapshot could not be retained before write confirmation".to_string(),
        );

        if book.is_send_pending()
            || book.reject(error)
            || book.gap() != BookSequenceOutcome::Recover
        {
            return None;
        }

        book.claim()
    }

    /// Marks every subscribed book out of sync after a connection gap, returning the books that
    /// need a recovery started, sorted by instrument.
    ///
    /// A book whose initial subscription write is still in flight is skipped: its snapshot
    /// follows the write, after the lost envelope.
    pub(crate) fn mark_connection_gap(&self) -> Vec<InstrumentId> {
        let mut recover = self
            .books
            .lock()
            .iter_mut()
            .filter_map(|(&instrument_id, book)| {
                (!book.is_send_pending() && book.gap() == BookSequenceOutcome::Recover)
                    .then_some(instrument_id)
            })
            .collect::<Vec<_>>();

        recover.sort();
        recover
    }

    pub(crate) fn resync(
        &self,
        book_products: &AtomicMap<InstrumentId, Ustr>,
        timeout: Duration,
        now: Instant,
    ) -> usize {
        let deadline = now + timeout;
        let mut books = self.books.lock();
        let products = book_products.load();

        products
            .keys()
            .filter(|instrument_id| {
                let book = books
                    .entry(**instrument_id)
                    .or_insert_with(|| Book::new(now));
                book.reset_on_reconnect();
                !timeout.is_zero()
                    && book.gap() == BookSequenceOutcome::Recover
                    && book.arm_deadline(deadline)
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

    pub(crate) fn claim_recovery(&self, instrument_id: InstrumentId) -> Option<Arc<BookRecovery>> {
        self.claim_recovery_if(instrument_id, || true)
    }

    pub(crate) fn claim_recovery_if(
        &self,
        instrument_id: InstrumentId,
        is_current: impl FnOnce() -> bool,
    ) -> Option<Arc<BookRecovery>> {
        let mut books = self.books.lock();
        let book = books.get_mut(&instrument_id).filter(|_| is_current())?;

        // A snapshot or a later subscription can supersede the original request
        if !matches!(book.phase(), BookPhase::Recovering)
            || book.is_send_pending()
            || book.gap() != BookSequenceOutcome::Recover
        {
            return None;
        }

        book.claim()
    }

    pub(crate) fn claim_expired_snapshots(
        &self,
        book_products: &AtomicMap<InstrumentId, Ustr>,
        now: Instant,
    ) -> Vec<(InstrumentId, Ustr, Arc<BookRecovery>)> {
        let mut books = self.books.lock();
        let products = book_products.load();

        let mut expired = products
            .iter()
            .filter_map(|(&instrument_id, &product_id)| {
                let book = books.get_mut(&instrument_id)?;
                if book.take_expired(now)
                    && book.position().is_none()
                    && book.gap() == BookSequenceOutcome::Recover
                {
                    return book
                        .claim()
                        .map(|recovery| (instrument_id, product_id, recovery));
                }

                None
            })
            .collect::<Vec<_>>();

        drop(books);
        // Sort by instrument; the product map iterates in per-process hash order
        expired.sort_by_key(|(instrument_id, _, _)| *instrument_id);
        expired
    }
}

#[cfg(test)]
mod tests {
    use std::{
        future::Future,
        pin::pin,
        sync::{Arc, mpsc},
        task::{Context, Wake, Waker},
        thread,
    };

    use nautilus_common::live::dst::time::{Duration, Instant};
    use nautilus_core::AtomicMap;
    use nautilus_live::book::{
        recovery::BookRecoveryOutcome, snapshot::SnapshotGate, sync::BookPhase,
    };
    use nautilus_model::identifiers::InstrumentId;
    use parking_lot::Mutex;
    use rstest::rstest;
    use ustr::Ustr;

    use super::{BookSequenceOutcome, BookSyncTracker};
    use crate::websocket::error::CoinbaseWsError;

    impl BookSyncTracker {
        pub(crate) fn record_snapshot(&self, id: InstrumentId, now: Instant) -> bool {
            self.record_snapshot_if(id, now, || true)
        }

        pub(crate) fn validate_update(
            &self,
            id: InstrumentId,
            now: Instant,
        ) -> BookSequenceOutcome {
            self.validate_update_if(id, now, || true)
        }
    }

    fn btc() -> InstrumentId {
        InstrumentId::from("BTC-USD.COINBASE")
    }

    fn eth() -> InstrumentId {
        InstrumentId::from("ETH-USD.COINBASE")
    }

    fn products(ids: &[InstrumentId]) -> AtomicMap<InstrumentId, Ustr> {
        let products = AtomicMap::new();
        for id in ids {
            products.insert(*id, id.symbol.inner());
        }
        products
    }

    fn synced(ids: &[InstrumentId], now: Instant) -> BookSyncTracker {
        let tracker = BookSyncTracker::default();
        for id in ids {
            tracker.record_subscription(*id, now, SnapshotGate::default());
            assert!(tracker.record_snapshot(*id, now));
        }
        tracker
    }

    #[rstest]
    fn connection_gap_requests_one_recovery_per_book() {
        let now = Instant::now();
        let tracker = synced(&[btc(), eth()], now);

        let first = tracker.mark_connection_gap();
        let btc_recovery = tracker.claim_recovery(btc()).unwrap();
        let eth_recovery = tracker.claim_recovery(eth()).unwrap();
        let second = tracker.mark_connection_gap();

        assert_eq!(first, [btc(), eth()]);
        assert!(second.is_empty());
        assert!(btc_recovery.is_running());
        assert!(eth_recovery.is_running());
        assert!(tracker.claim_recovery(btc()).is_none());
    }

    #[rstest]
    fn gap_suppresses_each_book_until_its_own_snapshot() {
        let now = Instant::now();
        let tracker = synced(&[btc(), eth()], now);
        tracker.mark_connection_gap();
        let btc_recovery = tracker.claim_recovery(btc()).unwrap();
        let eth_recovery = tracker.claim_recovery(eth()).unwrap();
        assert!(btc_recovery.begin_replacement());
        assert!(eth_recovery.begin_replacement());

        // Updates and replayed snapshots during the replacement write stay suppressed
        assert_eq!(
            tracker.validate_update(btc(), now),
            BookSequenceOutcome::Suppress
        );
        assert!(!tracker.record_snapshot(btc(), now));

        btc_recovery.gate.open();
        assert!(tracker.record_snapshot(btc(), now));

        // BTC-USD resumes on its snapshot while ETH-USD still waits for its own
        assert_eq!(
            tracker.validate_update(btc(), now),
            BookSequenceOutcome::Accept
        );
        assert_eq!(
            tracker.validate_update(eth(), now),
            BookSequenceOutcome::Suppress
        );
        assert!(btc_recovery.is_accepted());
        assert!(eth_recovery.is_running());

        eth_recovery.gate.open();
        assert!(tracker.record_snapshot(eth(), now));
        assert_eq!(
            tracker.validate_update(eth(), now),
            BookSequenceOutcome::Accept
        );
    }

    #[rstest]
    fn lost_early_snapshot_recovers_only_the_current_book_without_a_deadline() {
        let now = Instant::now();
        let tracker = synced(&[eth()], now);
        let products = products(&[btc(), eth()]);
        let initial = tracker.record_subscription(btc(), now, SnapshotGate::default());
        assert!(
            tracker
                .claim_lost_snapshot_recovery(btc(), || false)
                .is_none()
        );
        assert!(!initial.is_cancelled());
        assert_eq!(tracker.resync(&products, Duration::ZERO, now), 0);
        assert!(tracker.record_snapshot(eth(), now));

        let recovery = tracker
            .claim_lost_snapshot_recovery(btc(), || true)
            .unwrap();
        assert!(recovery.begin_replacement());
        recovery.gate.open();

        assert!(
            tracker
                .claim_lost_snapshot_recovery(btc(), || true)
                .is_none()
        );
        assert!(matches!(
            &*recovery.outcome.borrow(),
            BookRecoveryOutcome::Rejected(CoinbaseWsError::ChannelSend(message))
                if message == "book snapshot could not be retained before write confirmation"
        ));
        assert!(tracker.claim_recovery(btc()).is_none());
        assert_eq!(
            tracker.validate_update(eth(), now),
            BookSequenceOutcome::Accept
        );
    }

    #[rstest]
    fn update_for_unowned_unsynced_book_requests_recovery_again() {
        let now = Instant::now();
        let tracker = synced(&[btc()], now);
        tracker.mark_connection_gap();

        // Recovery could not start, so the next update asks again
        assert_eq!(
            tracker.validate_update(btc(), now),
            BookSequenceOutcome::Recover
        );
        let recovery = tracker.claim_recovery(btc()).unwrap();
        assert_eq!(
            tracker.validate_update(btc(), now),
            BookSequenceOutcome::Suppress
        );
        recovery.cancellation.cancel();
        assert_eq!(
            tracker.validate_update(btc(), now),
            BookSequenceOutcome::Recover
        );
    }

    #[rstest]
    fn initial_send_gate_suppresses_frames_and_skips_gap() {
        let now = Instant::now();
        let tracker = BookSyncTracker::default();
        let gate = SnapshotGate::default();
        gate.lock().close();
        let cancel = tracker.record_subscription(btc(), now, gate.clone());

        assert!(!tracker.record_snapshot(btc(), now));
        assert_eq!(
            tracker.validate_update(btc(), now),
            BookSequenceOutcome::Suppress
        );
        assert!(tracker.mark_connection_gap().is_empty());
        assert!(tracker.claim_recovery(btc()).is_none());
        assert!(!cancel.is_cancelled());

        gate.open();
        assert!(tracker.record_snapshot(btc(), now));
        assert!(cancel.is_cancelled());
        assert!(
            tracker
                .claim_subscription_recovery(btc(), &cancel)
                .is_none()
        );
    }

    #[rstest]
    fn gap_after_initial_write_retires_initial_wait() {
        let now = Instant::now();
        let tracker = BookSyncTracker::default();
        let cancel = tracker.record_subscription(btc(), now, SnapshotGate::default());

        // The lost envelope may have been this book's initial snapshot
        assert_eq!(tracker.mark_connection_gap(), [btc()]);
        let recovery = tracker.claim_recovery(btc()).unwrap();

        assert!(cancel.is_cancelled());
        assert!(recovery.is_running());
        assert!(
            tracker
                .claim_subscription_recovery(btc(), &cancel)
                .is_none()
        );
    }

    #[rstest]
    fn reconnect_arms_deadlines_and_reports_missing_snapshots() {
        let now = Instant::now();
        let books = products(&[btc(), eth()]);
        let tracker = synced(&[btc(), eth()], now);

        let armed = tracker.resync(&books, Duration::from_secs(10), now);

        // Armed deadlines own the books, so updates and gaps start nothing
        assert_eq!(armed, 2);
        assert_eq!(
            tracker.validate_update(btc(), now),
            BookSequenceOutcome::Suppress
        );
        assert!(tracker.mark_connection_gap().is_empty());

        assert!(tracker.record_snapshot(btc(), now));
        let early = tracker.claim_expired_snapshots(&books, now + Duration::from_secs(9));
        let expired = tracker.claim_expired_snapshots(&books, now + Duration::from_secs(10));

        assert!(early.is_empty());
        assert_eq!(
            expired
                .iter()
                .map(|(id, product, _)| (*id, *product))
                .collect::<Vec<_>>(),
            [(eth(), eth().symbol.inner())]
        );
        assert!(expired[0].2.is_running());
        assert!(tracker.claim_recovery(eth()).is_none());
    }

    #[rstest]
    fn reconnect_deadline_claims_recovery_for_book_without_prior_tracker_entry() {
        let now = Instant::now();
        let books = products(&[btc()]);
        let tracker = BookSyncTracker::default();
        let timeout = Duration::from_secs(10);

        assert_eq!(tracker.resync(&books, timeout, now), 1);
        let expired = tracker.claim_expired_snapshots(&books, now + timeout);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, btc());
        let recovery = &expired[0].2;

        assert!(recovery.is_running());
    }

    #[rstest]
    fn expired_snapshot_cannot_replace_a_new_initial_wait_after_reconnect() {
        let now = Instant::now();
        let products = products(&[btc()]);
        let tracker = synced(&[btc()], now);
        let timeout = Duration::from_secs(10);
        let expiry = now + timeout;

        assert_eq!(tracker.resync(&products, timeout, now), 1);
        let expired = tracker.claim_expired_snapshots(&products, expiry);
        assert_eq!(expired.len(), 1);

        tracker.remove(btc());
        let initial = tracker.record_subscription(btc(), expiry, SnapshotGate::default());
        let armed = tracker.resync(&products, timeout, expiry);

        assert_eq!(armed, 0);
        assert_eq!(expired[0].0, btc());
        assert!(expired[0].2.cancellation.is_cancelled());
        assert!(!expired[0].2.begin_replacement());
        assert!(!initial.is_cancelled());
        assert!(tracker.books.lock()[&btc()].has_pending_snapshot());
        assert!(tracker.record_snapshot(btc(), expiry));
        assert!(initial.is_cancelled());
    }

    #[rstest]
    fn expired_snapshot_cannot_claim_during_reconnect_deadline_replacement() {
        struct ExpiryWake {
            reset: mpsc::Sender<()>,
            contending: Mutex<mpsc::Receiver<()>>,
        }

        impl Wake for ExpiryWake {
            fn wake(self: Arc<Self>) {
                self.reset.send(()).unwrap();
                self.contending
                    .lock()
                    .recv_timeout(Duration::from_secs(5))
                    .unwrap();
            }
        }

        let now = Instant::now();
        let products = products(&[btc()]);
        let tracker = synced(&[btc()], now);
        let timeout = Duration::from_secs(10);
        let expiry = now + timeout;

        assert_eq!(tracker.resync(&products, timeout, now), 1);
        let expired = tracker.claim_expired_snapshots(&products, expiry);
        assert_eq!(expired.len(), 1);
        assert!(tracker.record_snapshot(btc(), expiry));

        // Reconnect cancels the accepted episode as it resets the book, before it seeds the deadline
        let (reset, resetting) = mpsc::channel();
        let (entered, contending) = mpsc::channel();

        let wake = Waker::from(Arc::new(ExpiryWake {
            reset,
            contending: Mutex::new(contending),
        }));

        let mut cancelled = pin!(expired[0].2.cancellation.cancelled());
        assert!(
            cancelled
                .as_mut()
                .poll(&mut Context::from_waker(&wake))
                .is_pending()
        );

        let (armed, (lock_held, obsolete_claim)) = thread::scope(|scope| {
            let sync = &tracker;

            let claimant = scope.spawn(move || {
                resetting.recv_timeout(Duration::from_secs(5)).unwrap();
                let lock_held = sync.books.try_lock().is_none();
                entered.send(()).unwrap();
                (lock_held, sync.claim_recovery(btc()))
            });

            let armed = tracker.resync(&products, timeout, expiry);
            (armed, claimant.join().unwrap())
        });

        let stale_claims = tracker.claim_expired_snapshots(&products, expiry);

        assert_eq!(armed, 1);
        assert!(lock_held);
        assert!(obsolete_claim.is_none());
        assert!(stale_claims.is_empty());
        assert!(!expired[0].2.begin_replacement());
        assert!(tracker.claim_recovery(btc()).is_none());
        let fresh = tracker.claim_expired_snapshots(&products, expiry + timeout);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].0, btc());
        assert!(fresh[0].2.is_running());
    }

    #[rstest]
    fn reconnect_keeps_running_recovery() {
        let now = Instant::now();
        let books = products(&[btc()]);
        let tracker = synced(&[btc()], now);
        tracker.mark_connection_gap();
        let recovery = tracker.claim_recovery(btc()).unwrap();

        let armed = tracker.resync(&books, Duration::from_secs(10), now);

        assert_eq!(armed, 0);
        assert!(recovery.is_running());
        assert!(tracker.claim_recovery(btc()).is_none());
        assert_eq!(*tracker.books.lock()[&btc()].phase(), BookPhase::Recovering);
    }

    #[rstest]
    #[case::unsubscribe(false)]
    #[case::shutdown(true)]
    fn removing_book_cancels_recovery(#[case] clear: bool) {
        let now = Instant::now();
        let tracker = synced(&[btc()], now);
        tracker.mark_connection_gap();
        let recovery = tracker.claim_recovery(btc()).unwrap();

        if clear {
            tracker.clear();
        } else {
            tracker.remove(btc());
        }

        assert!(recovery.cancellation.is_cancelled());
        assert!(tracker.claim_recovery(btc()).is_none());
    }
}
