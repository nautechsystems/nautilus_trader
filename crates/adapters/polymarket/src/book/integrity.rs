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

//! Retains book timestamp ordering and the accepted snapshot's verification status.
//!
//! The status preserves strict malformed-update handling while the latest accepted snapshot is verified.
//! Incremental messages omit mutable hash inputs, so their hashes cannot gate publication.

use nautilus_core::UnixNanos;
use rust_decimal::Decimal;

use crate::common::parse::parse_decimal_exact;

#[derive(Debug, Default)]
pub(crate) struct BookIntegrity {
    latest_timestamp: UnixNanos,
    published_timestamp: UnixNanos,
    withheld_hash: Option<String>,
    snapshot_verified: bool,
    expected_tick: Option<ExpectedTick>,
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
    pub(crate) fn observe(&mut self, timestamp: UnixNanos) -> bool {
        if self.is_stale(timestamp) {
            return false;
        }

        self.latest_timestamp = timestamp;
        self.withheld_hash = None;
        true
    }

    pub(crate) fn is_stale(&self, timestamp: UnixNanos) -> bool {
        timestamp < self.latest_timestamp
    }

    pub(crate) fn is_stale_snapshot(&self, timestamp: UnixNanos, hash: Option<&str>) -> bool {
        timestamp < self.published_timestamp
            || self.is_stale(timestamp)
                && hash.is_none_or(|hash| self.withheld_hash.as_deref() != Some(hash))
    }

    pub(crate) fn withhold(&mut self, hash: &str) {
        self.withheld_hash = (!hash.is_empty()).then(|| hash.to_string());
    }

    pub(crate) fn record_publication(&mut self, timestamp: UnixNanos) {
        self.published_timestamp = self.published_timestamp.max(timestamp);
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

    pub(crate) fn snapshot_rejection<'a>(
        &self,
        timestamp: UnixNanos,
        hash: Option<&str>,
        tick: Option<&str>,
        prices: impl IntoIterator<Item = &'a str>,
        book_gated: impl FnOnce() -> bool,
    ) -> Option<SnapshotRejection> {
        if self.is_stale_snapshot(timestamp, hash) {
            return Some(if self.expected_tick.is_some() && book_gated() {
                SnapshotRejection::Recover("Book snapshot predates an update")
            } else {
                SnapshotRejection::Stale
            });
        }

        if !self.snapshot_tick_mismatch(tick, timestamp, prices) {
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

    pub(crate) fn reseed_tick_mismatch<'a>(
        &self,
        timestamp: UnixNanos,
        prices: impl IntoIterator<Item = &'a str>,
    ) -> bool {
        self.expected_tick.is_some_and(|expected| {
            expected.phase == TickCheckPhase::Reseeded
                && timestamp == expected.ts_event
                && prices_off_grid(expected.tick, prices)
        })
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
                    !is_missing(price)
                        && (price < tick
                            || price > Decimal::ONE - tick
                            || price_off_grid(price, tick))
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
            latest_timestamp: self.published_timestamp,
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
        self.record_publication(previous.published_timestamp);
    }

    pub(crate) fn accept_snapshot(&mut self, timestamp: UnixNanos, verified: bool) {
        if let Some(expected) = &mut self.expected_tick
            && expected.phase == TickCheckPhase::AwaitingSnapshot
        {
            expected.phase = TickCheckPhase::Reseeded;
            expected.ts_event = timestamp;
        }

        self.snapshot_verified = verified;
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
            TickCheckPhase::Reseeded => timestamp == expected.ts_event,
            TickCheckPhase::Established => false,
        })
    }
}

fn prices_off_grid<'a>(tick: Decimal, prices: impl IntoIterator<Item = &'a str>) -> bool {
    prices
        .into_iter()
        .any(|price| parse_decimal_exact(price).map_or(true, |price| price_off_grid(price, tick)))
}

fn price_off_grid(price: Decimal, tick: Decimal) -> bool {
    price.checked_rem(tick) != Some(Decimal::ZERO)
}
