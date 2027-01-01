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

//! Retains book timestamp ordering, the asset's sequence position, and snapshot verification.
//!
//! Verified snapshots and sequenced books require strict incremental validation.
//! Incremental messages omit mutable hash inputs, so their hashes cannot gate publication.
//! Recovery retains positions of accepted and withheld updates to reject older snapshots in the same epoch.

use ahash::AHashSet;
use nautilus_core::UnixNanos;
use rust_decimal::Decimal;
use uuid::Uuid;

use crate::{
    common::parse::parse_decimal_exact,
    websocket::messages::{PolymarketBookSnapshot, PolymarketQuote},
};

pub(crate) type BookPosition = (Uuid, u64);

#[derive(Debug, Default)]
pub(crate) struct BookIntegrity {
    latest_timestamp: UnixNanos,
    published_timestamp: Option<UnixNanos>,
    withheld: Withheld,
    snapshot_verified: bool,
    snapshot_unsequenced_timestamp: Option<UnixNanos>,
    expected_tick: Option<ExpectedTick>,
    pub(crate) position: Option<BookPosition>,
    pub(crate) sequence_recovering: bool,
    publisher_epoch: Option<Uuid>,
    retired_epochs: AHashSet<Uuid>,
    confirmed_tick_timestamp: Option<UnixNanos>,
}

#[derive(Debug, Default)]
struct Withheld {
    position: Option<BookPosition>,
    unpositioned_timestamp: Option<UnixNanos>,
    unknown_epoch_timestamp: Option<UnixNanos>,
    hash: Option<String>,
}

#[derive(Clone, Copy, Debug)]
struct ExpectedTick {
    tick: Decimal,
    ts_event: UnixNanos,
    phase: TickCheckPhase,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TickCheckPhase {
    AwaitingSnapshot,
    Reseeded,
    Established,
}

pub(crate) enum SnapshotRejection {
    Stale,
    Recover(&'static str),
}

impl BookIntegrity {
    pub(crate) fn uses_sequence(&self) -> bool {
        self.position.is_some() || self.sequence_recovering
    }

    pub(crate) fn is_retired_epoch(&self, epoch: Option<Uuid>) -> bool {
        epoch.is_some_and(|epoch| self.retired_epochs.contains(&epoch))
    }

    pub(crate) fn has_publisher(&self) -> bool {
        self.publisher_epoch.is_some()
    }

    pub(crate) fn discard_retired_changes(&self, changes: &mut Vec<&PolymarketQuote>) {
        if !self.retired_epochs.is_empty() {
            changes.retain(|change| !self.is_retired_epoch(change.epoch));
        }
    }

    pub(crate) fn observe_epoch(&mut self, epoch: Uuid) -> bool {
        let Some(previous) = self
            .publisher_epoch
            .replace(epoch)
            .filter(|old| *old != epoch)
        else {
            return false;
        };

        self.retired_epochs.insert(previous);

        self.withheld = Withheld {
            unknown_epoch_timestamp: self.withheld.unknown_epoch_timestamp,
            ..Withheld::default()
        };

        self.latest_timestamp = self
            .snapshot_timestamp_floor()
            .max(self.withheld.unknown_epoch_timestamp)
            .unwrap_or_default();
        true
    }

    pub(crate) fn is_stale_position(&self, position: Option<BookPosition>) -> bool {
        let Some((epoch, seq)) = position else {
            return false;
        };

        [self.position, self.withheld.position]
            .into_iter()
            .flatten()
            .any(|(floor_epoch, floor_seq)| floor_epoch == epoch && seq < floor_seq)
    }

    pub(crate) fn observe_sequence_loss(
        &mut self,
        timestamp: UnixNanos,
        withheld: &[&PolymarketQuote],
    ) {
        self.sequence_recovering = true;

        let Some(last) = withheld.last() else {
            return;
        };

        let last_position = last.epoch.zip(last.seq);
        let unpositioned = withheld
            .iter()
            .any(|change| change.epoch.is_none() || change.seq.is_none());

        if !unpositioned
            && (last_position == self.withheld.position || self.is_stale_position(last_position))
        {
            return;
        }

        if let Some(position) = withheld
            .iter()
            .rev()
            .find_map(|change| change.epoch.zip(change.seq))
            .filter(|position| !self.is_stale_position(Some(*position)))
        {
            self.withheld.position = Some(position);
        }

        if self.published_timestamp.is_none() {
            return;
        }

        self.latest_timestamp = self.latest_timestamp.max(timestamp);

        if unpositioned {
            self.withheld.unpositioned_timestamp = Some(self.latest_timestamp);

            if withheld.iter().any(|change| change.epoch.is_none()) {
                self.withheld.unknown_epoch_timestamp =
                    self.withheld.unknown_epoch_timestamp.max(Some(timestamp));
            }
        }

        self.withhold(if unpositioned { "" } else { &last.hash });
    }

    pub(crate) fn observe(&mut self, timestamp: UnixNanos) -> bool {
        if self.is_stale(timestamp) {
            return false;
        }

        self.latest_timestamp = timestamp;
        self.withheld.hash = None;
        true
    }

    pub(crate) fn is_stale(&self, timestamp: UnixNanos) -> bool {
        timestamp < self.latest_timestamp
    }

    pub(crate) fn is_covered_by_unsequenced_snapshot(&self, timestamp: UnixNanos) -> bool {
        self.position.is_none()
            && self
                .snapshot_unsequenced_timestamp
                .is_some_and(|snapshot| timestamp < snapshot)
    }

    pub(crate) fn is_stale_snapshot(
        &self,
        timestamp: UnixNanos,
        position: Option<BookPosition>,
        matching_hash: impl FnOnce() -> bool,
    ) -> bool {
        let publisher_changed = self.is_publisher_change(position.map(|(epoch, _)| epoch));
        let unpositioned = self
            .withheld
            .unpositioned_timestamp
            .filter(|_| !publisher_changed)
            .max(self.withheld.unknown_epoch_timestamp);

        // Keep the reseeded sequence floor for same-timestamp snapshots without blocking post-reconnect resets
        if self
            .snapshot_timestamp_floor()
            .is_some_and(|published| timestamp < published)
            || unpositioned.is_some_and(|withheld| timestamp <= withheld)
            || (self.reseeded_at(timestamp) && self.is_stale_position(position))
        {
            return true;
        }

        if publisher_changed {
            return false;
        }

        let needs_coverage = self.is_stale(timestamp)
            || self.published_timestamp.is_some()
                && self.withheld.position.is_some()
                && timestamp == self.latest_timestamp;
        let covering_position = matches!(
            (self.withheld.position, position),
            (Some((epoch, seq)), Some((snapshot_epoch, snapshot_seq)))
                if epoch == snapshot_epoch && snapshot_seq >= seq
        );
        needs_coverage && !covering_position && !matching_hash()
    }

    fn is_publisher_change(&self, epoch: Option<Uuid>) -> bool {
        self.publisher_epoch
            .is_some_and(|publisher| epoch.is_some_and(|incoming| incoming != publisher))
    }

    fn snapshot_timestamp_floor(&self) -> Option<UnixNanos> {
        self.published_timestamp.max(self.confirmed_tick_timestamp)
    }

    pub(crate) fn matches_withheld_hash(&self, hash: Option<&str>) -> bool {
        hash.is_some() && hash == self.withheld.hash.as_deref()
    }

    pub(crate) fn withhold(&mut self, hash: &str) {
        self.withheld.hash = (!hash.is_empty()).then(|| hash.to_string());
    }

    pub(crate) fn record_publication(&mut self, timestamp: UnixNanos) {
        self.published_timestamp = Some(
            self.published_timestamp
                .map_or(timestamp, |published| published.max(timestamp)),
        );
        self.latest_timestamp = self.latest_timestamp.max(timestamp);
    }

    pub(crate) fn release_tick_check(&mut self, timestamp: UnixNanos) {
        if let Some(expected) = &mut self.expected_tick
            && expected.phase == TickCheckPhase::Reseeded
            && timestamp > expected.ts_event
        {
            expected.phase = TickCheckPhase::Established;
        }
    }

    /// Requires the next accepted snapshot to be on `tick`. A snapshot without a tick field
    /// qualifies only when it is no older than `since` and its prices fit the expected grid.
    pub(crate) fn expect_tick(tick: Decimal, since: UnixNanos) -> Self {
        Self {
            expected_tick: Some(ExpectedTick {
                tick,
                ts_event: since,
                phase: TickCheckPhase::AwaitingSnapshot,
            }),
            ..Self::default()
        }
    }

    pub(crate) fn expect_confirmed_tick(tick: Decimal, since: UnixNanos) -> Self {
        let mut expected = Self::expect_tick(tick, since);
        expected.confirmed_tick_timestamp = Some(since);
        expected.latest_timestamp = since;
        expected
    }

    pub(crate) fn snapshot_rejection(
        &self,
        snapshot: &PolymarketBookSnapshot,
        timestamp: UnixNanos,
        position: Option<BookPosition>,
        verify_hash: impl FnOnce() -> bool,
        book_gated: impl FnOnce() -> bool,
    ) -> Option<SnapshotRejection> {
        if self.is_stale_snapshot(timestamp, position, || {
            self.matches_withheld_hash(snapshot.hash.as_deref())
                && (!self.uses_sequence() || verify_hash())
        }) {
            return Some(if self.expected_tick.is_some() && book_gated() {
                SnapshotRejection::Recover("Book snapshot predates an update")
            } else {
                SnapshotRejection::Stale
            });
        }

        let prices = snapshot
            .bids
            .iter()
            .chain(&snapshot.asks)
            .map(|level| level.price.as_str());

        if !self.snapshot_tick_mismatch(snapshot.tick_size.as_deref(), timestamp, prices) {
            return None;
        }

        Some(if self.reseeded_at(timestamp) && !book_gated() {
            SnapshotRejection::Stale
        } else {
            SnapshotRejection::Recover("Book snapshot does not match the expected tick")
        })
    }

    pub(crate) fn snapshot_tick_mismatch<'a>(
        &self,
        tick: Option<&str>,
        timestamp: UnixNanos,
        prices: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        self.tick_check_at(timestamp).is_some_and(|expected| {
            tick.map_or(timestamp < expected.ts_event, |reported| {
                reported.parse::<Decimal>() != Ok(expected.tick)
            }) || prices_off_grid(expected.tick, prices)
        })
    }

    pub(crate) fn reseed_tick(&self, timestamp: UnixNanos) -> Option<Decimal> {
        self.expected_tick
            .filter(|expected| {
                expected.phase == TickCheckPhase::Reseeded && timestamp <= expected.ts_event
            })
            .map(|expected| expected.tick)
    }

    pub(crate) fn quote_tick_mismatch(
        &self,
        timestamp: UnixNanos,
        bid: Option<&str>,
        ask: Option<&str>,
    ) -> bool {
        self.tick_check_at(timestamp).is_some_and(|expected| {
            let tick = expected.tick;

            let off_grid = |value: &str, is_missing: fn(Decimal) -> bool| {
                parse_decimal_exact(value).map_or(true, |price| {
                    !is_missing(price) && invalid_book_price(price, tick)
                })
            };

            bid.is_some_and(|value| off_grid(value, |price| price <= Decimal::ZERO))
                || ask.is_some_and(|value| off_grid(value, |price| price >= Decimal::ONE))
        })
    }

    pub(crate) fn retain_tick_check(&self) -> Option<Self> {
        let mut retained = Self {
            expected_tick: Some(self.expected_tick?),
            published_timestamp: self.published_timestamp,
            confirmed_tick_timestamp: self.confirmed_tick_timestamp,
            latest_timestamp: self.snapshot_timestamp_floor().unwrap_or_default(),
            ..Self::default()
        };

        retained.rearm_tick_check();
        Some(retained)
    }

    pub(crate) fn rearm_tick_check(&mut self) {
        if let Some(expected) = &mut self.expected_tick {
            expected.phase = TickCheckPhase::AwaitingSnapshot;
        }
    }

    pub(crate) fn preserve_publication(&mut self, previous: &Self) {
        if let Some(timestamp) = previous.published_timestamp {
            self.record_publication(timestamp);
        }
    }

    pub(crate) fn preserve_sequence(&mut self, previous: Self) {
        if previous.publisher_epoch.is_none() && !previous.uses_sequence() {
            return;
        }

        self.preserve_publication(&previous);
        self.confirmed_tick_timestamp = self
            .confirmed_tick_timestamp
            .max(previous.confirmed_tick_timestamp);
        self.sequence_recovering = previous.uses_sequence();
        self.publisher_epoch = previous.publisher_epoch;
        self.retired_epochs = previous.retired_epochs;
        self.position = previous.position;
        self.withheld = previous.withheld;
        self.latest_timestamp = self.latest_timestamp.max(previous.latest_timestamp);
    }

    pub(crate) fn accept_snapshot(
        &mut self,
        timestamp: UnixNanos,
        verified: bool,
        position: Option<BookPosition>,
    ) {
        if let Some(expected) = &mut self.expected_tick
            && expected.phase == TickCheckPhase::AwaitingSnapshot
        {
            expected.phase = TickCheckPhase::Reseeded;
            expected.ts_event = timestamp;
        }

        if self.uses_sequence() || position.is_some() || !self.is_stale(timestamp) {
            self.withheld = Withheld::default();
        }

        self.record_publication(timestamp);
        self.snapshot_verified = verified;
        self.snapshot_unsequenced_timestamp = position.is_none().then_some(timestamp);

        if let Some((epoch, _)) = position {
            self.observe_epoch(epoch);
        }

        self.position = position;
        self.sequence_recovering = false;
    }

    pub(crate) fn rejects_snapshot_tick(
        &self,
        tick: Decimal,
        timestamp: UnixNanos,
        epoch: Option<Uuid>,
        position: Option<BookPosition>,
    ) -> bool {
        self.is_retired_epoch(epoch)
            || self.is_stale_snapshot(timestamp, position, || false)
            || (self
                .reseed_tick(timestamp)
                .is_some_and(|expected| expected != tick)
                && !self.is_publisher_change(position.map(|(epoch, _)| epoch))
                && !matches!(
                    (self.position, position),
                    (Some((prev_epoch, prev_seq)), Some((epoch, seq)))
                        if epoch != prev_epoch || seq > prev_seq
                ))
    }

    pub(crate) fn preserve_publishers(&mut self, book: &Self) {
        self.retired_epochs.extend(&book.retired_epochs);

        if let Some(epoch) = book.publisher_epoch {
            self.observe_epoch(epoch);
        }
    }

    pub(crate) fn record_snapshot_tick(
        &mut self,
        tick: Decimal,
        timestamp: UnixNanos,
        position: Option<BookPosition>,
    ) {
        if !self.reseeded_at(timestamp) {
            let publisher_epoch = self.publisher_epoch;
            let retired_epochs = std::mem::take(&mut self.retired_epochs);
            *self = Self::expect_tick(tick, timestamp);
            self.publisher_epoch = publisher_epoch;
            self.retired_epochs = retired_epochs;
            self.accept_snapshot(timestamp, false, position);
            return;
        }

        if let Some(expected) = &mut self.expected_tick {
            expected.tick = tick;
        }

        if let Some(position) = position {
            self.record_snapshot_position(timestamp, position);
        }
    }

    pub(crate) fn record_snapshot_position(
        &mut self,
        timestamp: UnixNanos,
        position: BookPosition,
    ) {
        self.observe_epoch(position.0);

        if self.reseeded_at(timestamp) {
            self.position = Some(position);
        }
    }

    pub(crate) fn snapshot_verified(&self) -> bool {
        self.snapshot_verified
    }

    fn reseeded_at(&self, timestamp: UnixNanos) -> bool {
        self.expected_tick.is_some_and(|expected| {
            expected.phase == TickCheckPhase::Reseeded && timestamp == expected.ts_event
        })
    }

    fn tick_check_at(&self, timestamp: UnixNanos) -> Option<ExpectedTick> {
        self.expected_tick.filter(|expected| match expected.phase {
            TickCheckPhase::AwaitingSnapshot => true,
            TickCheckPhase::Reseeded => timestamp <= expected.ts_event,
            TickCheckPhase::Established => false,
        })
    }
}

pub(crate) fn prices_off_grid<'a>(
    tick: Decimal,
    prices: impl IntoIterator<Item = &'a str>,
) -> bool {
    tick <= Decimal::ZERO
        || tick > Decimal::ONE - tick
        || prices.into_iter().any(|price| {
            parse_decimal_exact(price).map_or(true, |price| invalid_book_price(price, tick))
        })
}

pub(crate) fn invalid_book_price(price: Decimal, tick: Decimal) -> bool {
    price < tick || price > Decimal::ONE - tick || price_off_grid(price, tick)
}

pub(crate) fn price_off_grid(price: Decimal, tick: Decimal) -> bool {
    price.checked_rem(tick) != Some(Decimal::ZERO)
}
