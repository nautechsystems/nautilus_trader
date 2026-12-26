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

//! Provider replay and bounded reconnect recovery for a series.

use std::{collections::BTreeMap, fmt::Display, num::NonZeroUsize, time::Duration};

use nautilus_common::live::dst::time::Instant;
use nautilus_core::{
    UnixNanos,
    datetime::{
        NANOSECONDS_IN_DAY, NANOSECONDS_IN_MILLISECOND, NANOSECONDS_IN_MINUTE, nanos_to_millis,
    },
    time::get_atomic_clock_realtime,
};
use nautilus_model::data::CustomData;

use super::messages::{MAX_CLOCK_SKEW, ReplayCoverage};
use crate::{
    common::{
        data_types::{AperiodicRowSource, interval_close, recovered_row},
        series::{AperiodicChannel, AperiodicInterval, AperiodicSeries},
    },
    loaders::{AperiodicDataLoader, HistoryRange},
};

pub(super) const MAX_PENDING_REPLAYS: usize = 4;

const REPLAY_TIMEOUT: Duration = Duration::from_secs(30);
const MAX_REPLAY_PAGES: usize = 16;
const RECOVERY_TIMEOUT: Duration = Duration::from_secs(8);
const MAX_RECOVERY_AGE: u64 = NANOSECONDS_IN_DAY;
const MAX_RECOVERY_INTERVALS: usize = 120;
pub(super) const MAX_BUFFERED_ROWS: usize = 20_000 + 1_024;

pub(super) struct Replay {
    pub series: AperiodicSeries,
    pub revision: u64,
    pub remote: Option<RemoteReplay>,
    pub gap_start: Option<UnixNanos>,
    pub acknowledged_at: UnixNanos,
    pub retired: bool,
    pub rows: BTreeMap<UnixNanos, BufferedRow>,
    reported_end: u64,
}

impl Replay {
    pub(super) fn new(
        series: AperiodicSeries,
        revision: u64,
        id: &str,
        since: Option<UnixNanos>,
        gap_start: Option<UnixNanos>,
        acknowledged_at: UnixNanos,
    ) -> Self {
        Self {
            series,
            revision,
            remote: since.map(|since| RemoteReplay::new(id, since)),
            gap_start,
            acknowledged_at,
            retired: false,
            rows: BTreeMap::new(),
            reported_end: 0,
        }
    }

    pub(super) fn retire(&mut self) {
        self.retired = true;
        self.rows.clear();
    }

    pub(super) fn buffer(
        &mut self,
        open: UnixNanos,
        data: CustomData,
        source: AperiodicRowSource,
    ) -> bool {
        buffer_row(&mut self.rows, open, data, source).is_none()
    }

    pub(super) fn record_missing(&mut self, reported: &[u64], receipt: UnixNanos) {
        let interval = self.series.interval.nanoseconds();

        let reported_end = reported
            .iter()
            .filter_map(|open| open.checked_mul(NANOSECONDS_IN_MILLISECOND))
            .filter(|open| open.is_multiple_of(interval))
            .filter(|open| {
                open.saturating_add(interval) <= receipt.saturating_add(MAX_CLOCK_SKEW).as_u64()
            })
            .max()
            .unwrap_or_default();

        self.reported_end = self.reported_end.max(reported_end);
    }

    pub(super) fn missing(&self, receipt: UnixNanos) -> Option<MissingIntervals> {
        let interval = self.series.interval.nanoseconds();
        let mut start = self.gap_start?.as_u64().div_ceil(interval) * interval;
        let last_closed_open =
            |at: UnixNanos| (at.as_u64() / interval).saturating_sub(1) * interval;
        let confirmed_open = last_closed_open(self.acknowledged_at);
        let mut end = self
            .rows
            .last_key_value()
            .map_or(confirmed_open, |(open, _)| {
                confirmed_open.max(open.as_u64())
            })
            .max(self.reported_end);

        let possible_end = if interval < NANOSECONDS_IN_MINUTE {
            end.max(last_closed_open(
                self.acknowledged_at.saturating_add(MAX_CLOCK_SKEW),
            ))
        } else {
            end
        };

        while start <= possible_end && self.rows.contains_key(&UnixNanos::from(start)) {
            start += interval;
        }

        if start > possible_end {
            return None;
        }

        if (possible_end - start) / interval < MAX_RECOVERY_INTERVALS as u64 {
            end = possible_end;
        }

        while self.rows.contains_key(&UnixNanos::from(end)) {
            end -= interval;
        }

        let count = (end - start) / interval + 1;
        if count > MAX_RECOVERY_INTERVALS as u64
            || receipt.as_u64().saturating_sub(start) > MAX_RECOVERY_AGE
        {
            return Some(MissingIntervals::OutsideBudget {
                start: start.into(),
                end: end.into(),
            });
        }

        let missing = (0..count)
            .map(|index| UnixNanos::from(start + index * interval))
            .filter(|open| !self.rows.contains_key(open))
            .collect();

        Some(MissingIntervals::WithinBudget(missing))
    }

    pub(super) fn merge_recovered(&mut self, rows: Vec<CustomData>, missing: &[UnixNanos]) {
        for data in rows {
            let Some(open) = data
                .data
                .ts_event()
                .as_u64()
                .checked_sub(self.series.interval.nanoseconds())
            else {
                continue;
            };

            let open = UnixNanos::from(open);
            if missing.binary_search(&open).is_ok() {
                self.rows.entry(open).or_insert(BufferedRow {
                    data,
                    source: AperiodicRowSource::RestRecovery,
                });
            }
        }
    }
}

pub(super) struct RemoteReplay {
    pub id: Option<String>,
    pub since: UnixNanos,
    pub deadline: Instant,
    pages: usize,
}

impl RemoteReplay {
    fn new(id: &str, since: UnixNanos) -> Self {
        Self {
            id: Some(id.to_owned()),
            since,
            deadline: Instant::now() + REPLAY_TIMEOUT,
            pages: 1,
        }
    }

    pub(super) fn matches_row_open(&self, open: UnixNanos, frame_open_ms: u64) -> bool {
        self.id.is_some() && open >= self.since && nanos_to_millis(open.as_u64()) == frame_open_ms
    }

    pub(super) fn is_continuation(&self) -> bool {
        self.pages > 1
    }

    pub(super) fn advance(
        &mut self,
        channel: impl Display,
        interval: AperiodicInterval,
        coverage: &ReplayCoverage,
        receipt: UnixNanos,
    ) -> bool {
        let since = nanos_to_millis(self.since.as_u64());

        if let Some(from) = coverage.from.filter(|from| *from > since) {
            log::warn!(
                "Aperiodic replay uncovered bar opens for {channel} in [{since}, {from}) ms"
            );
        }

        if !coverage.missing.is_empty() {
            log::warn!(
                "Aperiodic replay missing bar opens for {channel} (ms): {:?}",
                coverage.missing
            );
        }

        let reason = if coverage.unavailable {
            "provider replay unavailable"
        } else if coverage.truncated {
            match self.next_cursor(interval, coverage.to, receipt) {
                Some(next) => {
                    self.since = next;

                    if self.pages < MAX_REPLAY_PAGES && Instant::now() < self.deadline {
                        self.pages += 1;
                        self.id = None;
                        return true;
                    }

                    "replay page or time limit reached"
                }
                None => "missing or non-advancing replay cursor",
            }
        } else {
            return false;
        };

        self.warn_unresolved(channel, interval, receipt, reason);
        false
    }

    pub(super) fn warn_unresolved(
        &self,
        channel: impl Display,
        interval: AperiodicInterval,
        receipt: UnixNanos,
        reason: &str,
    ) {
        let since = nanos_to_millis(self.since.as_u64());
        let end = receipt.as_u64() / interval.nanoseconds() * interval.nanoseconds();
        let end = nanos_to_millis(end).max(since);
        log::warn!(
            "Aperiodic unresolved replay for {channel} at bar opens in [{since}, {end}) ms: {reason}"
        );
    }

    fn next_cursor(
        &self,
        interval: AperiodicInterval,
        to: Option<u64>,
        receipt: UnixNanos,
    ) -> Option<UnixNanos> {
        let end = to?.checked_mul(NANOSECONDS_IN_MILLISECOND)?;
        let step = interval.nanoseconds();
        let next = end.checked_add(step)?;
        (end >= self.since.as_u64()
            && end.is_multiple_of(step)
            && next <= receipt.saturating_add(MAX_CLOCK_SKEW).as_u64())
        .then(|| next.into())
    }
}

pub(super) struct ChannelReplay {
    pub channel: AperiodicChannel,
    pub revision: u64,
    pub remote: RemoteReplay,
    pub rows: ChannelRows,
    pub retired: bool,
}

pub(super) type ChannelRows = BTreeMap<(UnixNanos, AperiodicSeries), BufferedRow>;

impl ChannelReplay {
    pub(super) fn new(
        channel: AperiodicChannel,
        revision: u64,
        id: &str,
        since: UnixNanos,
        rows: ChannelRows,
    ) -> Self {
        Self {
            channel,
            revision,
            remote: RemoteReplay::new(id, since),
            rows,
            retired: false,
        }
    }

    pub(super) fn retire(&mut self) {
        self.retired = true;
        self.rows.clear();
    }

    pub(super) fn buffer(
        &mut self,
        series: &AperiodicSeries,
        open: UnixNanos,
        data: CustomData,
        source: AperiodicRowSource,
    ) -> Option<CustomData> {
        buffer_row(&mut self.rows, (open, series.clone()), data, source)
    }
}

fn buffer_row<K: Ord>(
    rows: &mut BTreeMap<K, BufferedRow>,
    key: K,
    data: CustomData,
    source: AperiodicRowSource,
) -> Option<CustomData> {
    if let Some(previous) = rows.get_mut(&key) {
        if source == AperiodicRowSource::Replay && previous.source != AperiodicRowSource::Replay
            || previous.source == AperiodicRowSource::Snapshot && source == AperiodicRowSource::Live
        {
            *previous = BufferedRow { data, source };
        }
    } else if rows.len() < MAX_BUFFERED_ROWS {
        rows.insert(key, BufferedRow { data, source });
    } else {
        return Some(data);
    }

    None
}

#[derive(Clone)]
pub(super) struct BufferedRow {
    pub data: CustomData,
    source: AperiodicRowSource,
}

pub(super) enum MissingIntervals {
    WithinBudget(Vec<UnixNanos>),
    OutsideBudget { start: UnixNanos, end: UnixNanos },
}

pub(super) async fn recover(
    history: &AperiodicDataLoader,
    series: &AperiodicSeries,
    missing: &[UnixNanos],
) -> anyhow::Result<Vec<CustomData>> {
    let (Some(&first), Some(&last)) = (missing.first(), missing.last()) else {
        return Ok(Vec::new());
    };

    let first_close = interval_close(first, series.interval)?;
    let last_close = interval_close(last, series.interval)?;
    let range = HistoryRange::new(first_close, last_close)?;
    let mut rows = history
        .request_series_range(
            series,
            range,
            NonZeroUsize::new(MAX_RECOVERY_INTERVALS),
            RECOVERY_TIMEOUT,
        )
        .await?;

    let receipt = get_atomic_clock_realtime().get_time_ns();
    for row in &mut rows {
        row.data = recovered_row(row.data.as_ref(), receipt)?;
    }

    Ok(rows)
}

#[cfg(test)]
mod tests {
    use nautilus_core::datetime::{NANOSECONDS_IN_SECOND, nanos_to_millis};
    use rstest::rstest;

    use super::*;
    use crate::common::{
        data_types::AperiodicDataset,
        series::{AperiodicClock, AperiodicInterval},
        symbol::AperiodicInstrument,
    };

    #[rstest]
    fn test_replay_page_limit_keeps_cursor_at_first_uncovered_open() {
        let interval = AperiodicInterval::Minute1;
        let mut replay = RemoteReplay::new("first", UnixNanos::default());
        let receipt = UnixNanos::from(100 * interval.nanoseconds());
        for i in 0..MAX_REPLAY_PAGES {
            let open = i as u64 * interval.nanoseconds();

            let coverage = ReplayCoverage {
                to: Some(nanos_to_millis(open)),
                truncated: true,
                ..ReplayCoverage::default()
            };

            assert_eq!(
                replay.advance("ohlcv.binance-futures.1m", interval, &coverage, receipt),
                i + 1 < MAX_REPLAY_PAGES,
            );
            assert_eq!(replay.since.as_u64(), open + interval.nanoseconds());
        }
    }

    #[cfg(not(all(feature = "simulation", madsim)))]
    #[tokio::test(start_paused = true)]
    async fn test_replay_continuation_keeps_original_deadline() {
        let interval = AperiodicInterval::Minute1;

        let coverage = ReplayCoverage {
            to: Some(0),
            truncated: true,
            ..ReplayCoverage::default()
        };

        let mut replay = RemoteReplay::new("first", UnixNanos::default());
        let deadline = replay.deadline;
        let receipt = UnixNanos::from(3 * interval.nanoseconds());
        let tick = Duration::from_secs(1);
        tokio::time::advance(REPLAY_TIMEOUT.checked_sub(tick).unwrap()).await;
        assert!(replay.advance("ohlcv.binance-futures.1m", interval, &coverage, receipt));
        assert_eq!(replay.deadline, deadline);

        tokio::time::advance(tick).await;

        let coverage = ReplayCoverage {
            to: Some(nanos_to_millis(interval.nanoseconds())),
            ..coverage
        };

        assert!(!replay.advance("ohlcv.binance-futures.1m", interval, &coverage, receipt));
    }

    #[rstest]
    #[case::absent(&[], None)]
    #[case::closed_after_ack(&[180_000], Some(180_000))]
    #[case::unaligned(&[180_001], None)]
    #[case::future(&[240_000], None)]
    fn test_recovery_includes_reported_hole_after_ack(
        #[case] reported: &[u64],
        #[case] expected: Option<u64>,
    ) {
        let interval = NANOSECONDS_IN_MINUTE;
        let series = AperiodicSeries::from_instrument(
            AperiodicDataset::Ohlcv,
            AperiodicInstrument::BinanceBtcUsdt,
        );

        let mut replay = Replay::new(
            series,
            1,
            "request",
            None,
            Some((3 * interval).into()),
            (4 * interval - 1).into(),
        );

        let receipt = (4 * interval).into();
        replay.record_missing(reported, receipt);
        let missing = match replay.missing(receipt) {
            Some(MissingIntervals::WithinBudget(missing)) => missing,
            Some(MissingIntervals::OutsideBudget { .. }) => {
                panic!("expected an in-budget test window")
            }
            None => Vec::new(),
        };

        assert_eq!(
            missing
                .into_iter()
                .map(|open| nanos_to_millis(open.as_u64()))
                .collect::<Vec<_>>(),
            expected.into_iter().collect::<Vec<_>>(),
        );
    }

    #[rstest]
    #[case::count_at_limit(120, 0, true)]
    #[case::count_over_limit(121, 0, false)]
    #[case::age_over_limit(1, 1, false)]
    fn test_recovery_bounds_missing_interval_span(
        #[case] intervals: u64,
        #[case] delay_days: u64,
        #[case] within_budget: bool,
    ) {
        let interval = NANOSECONDS_IN_MINUTE;
        let series = AperiodicSeries::from_instrument(
            AperiodicDataset::Ohlcv,
            AperiodicInstrument::BinanceBtcUsdt,
        );
        let start = UnixNanos::from(interval);
        let last_open = UnixNanos::from(intervals * interval);
        let ack = (intervals + 1) * interval;
        let replay = Replay::new(series, 1, "request", None, Some(start), ack.into());
        match replay
            .missing((ack + delay_days * NANOSECONDS_IN_DAY).into())
            .unwrap()
        {
            MissingIntervals::WithinBudget(missing) => {
                assert!(within_budget);
                let expected: Vec<_> = (1..=intervals)
                    .map(|open| UnixNanos::from(open * interval))
                    .collect();
                assert_eq!(missing, expected);
            }
            MissingIntervals::OutsideBudget {
                start: first,
                end: last,
            } => {
                assert!(!within_budget);
                assert_eq!((first, last), (start, last_open));
            }
        }
    }

    #[rstest]
    #[case::fifteen_seconds_at_limit(AperiodicInterval::Seconds15, 5, 0, 1)]
    #[case::fifteen_seconds_beyond_limit(AperiodicInterval::Seconds15, 6, 0, 0)]
    #[case::thirty_seconds_at_limit(AperiodicInterval::Seconds30, 5, 0, 1)]
    #[case::thirty_seconds_beyond_limit(AperiodicInterval::Seconds30, 6, 0, 0)]
    #[case::spare_budget(AperiodicInterval::Seconds15, 2, 119, 120)]
    #[case::full_budget(AperiodicInterval::Seconds15, 2, 120, 120)]
    fn test_subminute_recovery_accounts_for_clock_skew(
        #[case] interval: AperiodicInterval,
        #[case] lag_secs: u64,
        #[case] confirmed: u64,
        #[case] expected: u64,
    ) {
        let series = AperiodicSeries::new(
            AperiodicDataset::Ohlcv,
            "binance-futures",
            "perpetual-BTC-USDT:USDT",
            interval,
            AperiodicClock::Arrival,
        )
        .unwrap();
        let receipt = UnixNanos::from(
            (confirmed + 2) * interval.nanoseconds() - lag_secs * NANOSECONDS_IN_SECOND,
        );

        let replay = Replay::new(
            series,
            1,
            "request",
            None,
            Some(interval.nanoseconds().into()),
            receipt,
        );

        let missing = match replay.missing(receipt) {
            Some(MissingIntervals::WithinBudget(missing)) => missing,
            Some(MissingIntervals::OutsideBudget { .. }) => {
                panic!("expected an in-budget test window")
            }
            None => Vec::new(),
        };

        let expected: Vec<_> = (1..=expected)
            .map(|open| UnixNanos::from(open * interval.nanoseconds()))
            .collect();

        assert_eq!(missing, expected);
    }
}
