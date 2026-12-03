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

//! Bounded historical pagination without a source-completeness guarantee.

use std::{collections::HashSet, future::Future, num::NonZeroUsize};

use anyhow::Context;
use jiff::Timestamp;
use nautilus_model::{
    data::{Bar, BarType, HasTsInit, OrderBookDeltas, QuoteTick, TradeTick},
    enums::{AggregationSource, BarAggregation, PriceType},
    instruments::BinaryOption,
};

use super::{book, parse};
use crate::http::{
    client::{FinFeedHttpClient, HistoryPage},
    error::Error,
    models::{Ohlcv, OhlcvPeriod},
    query::{HOUR_SECONDS, HistoryQuery, OHLCV_LIMIT_MAX, OhlcvQuery, PAGE_LIMIT_MAX},
};

const DAY_SECONDS: i64 = 86_400;

#[derive(Debug)]
pub(crate) struct Window {
    start: Timestamp,
    end: Timestamp,
    limit: Option<NonZeroUsize>,
}

impl Window {
    pub(crate) fn new(
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        now: Timestamp,
    ) -> anyhow::Result<Self> {
        let start = start.context("FinFeed history requires a start time")?;
        let end = end.unwrap_or(now);
        anyhow::ensure!(start <= end, "FinFeed history start exceeds end");
        parse::timestamp(start)?;
        parse::timestamp(end)?;
        Ok(Self { start, end, limit })
    }

    fn finish<T: HasTsInit>(&self, mut records: Vec<T>) -> anyhow::Result<Vec<T>> {
        let start = parse::timestamp(self.start)?;
        let end = parse::timestamp(self.end)?;
        records.retain(|record| record.ts_init() >= start && record.ts_init() <= end);
        records.sort_by_key(HasTsInit::ts_init);
        if let Some(limit) = self.limit {
            records.truncate(limit.get());
        }

        Ok(records)
    }
}

pub(crate) async fn books(
    http: &FinFeedHttpClient,
    instrument: &BinaryOption,
    window: &Window,
) -> anyhow::Result<Vec<OrderBookDeltas>> {
    let (exchange, id) = crate::common::symbol::from_instrument_id(instrument.id)?;

    let records = collect_hours(window, |query| {
        let exchange = &exchange;
        let id = &id;
        async move { http.get_book_history_page(exchange, id, &query).await }
    })
    .await?;

    book::replay(
        &records,
        instrument,
        parse::timestamp(window.start)?,
        parse::timestamp(window.end)?,
    )
    .with_context(|| {
        format!(
            "FinFeed book replay failed for {} in [{}, {}]; retrieval starts at the containing UTC hour and does not look back for an earlier snapshot",
            instrument.id, window.start, window.end
        )
    })
}

pub(crate) async fn quotes(
    http: &FinFeedHttpClient,
    instrument: &BinaryOption,
    window: &Window,
) -> anyhow::Result<Vec<QuoteTick>> {
    let (exchange, id) = crate::common::symbol::from_instrument_id(instrument.id)?;

    let records = collect_hours(window, |query| {
        let exchange = &exchange;
        let id = &id;
        async move { http.get_quotes_history_page(exchange, id, &query).await }
    })
    .await?;

    let parsed = records
        .into_iter()
        .map(|record| parse::quote(&record, instrument))
        .collect::<anyhow::Result<Vec<_>>>()?;
    window.finish(parsed)
}

pub(crate) async fn trades(
    http: &FinFeedHttpClient,
    instrument: &BinaryOption,
    window: &Window,
) -> anyhow::Result<Vec<TradeTick>> {
    let (exchange, id) = crate::common::symbol::from_instrument_id(instrument.id)?;

    let records = collect_hours(window, |query| {
        let exchange = &exchange;
        let id = &id;
        async move { http.get_trades_history_page(exchange, id, &query).await }
    })
    .await?;

    let parsed = records
        .into_iter()
        .map(|record| parse::trade(&record, instrument))
        .collect::<anyhow::Result<Vec<_>>>()?;
    window.finish(parsed)
}

pub(crate) async fn bars(
    http: &FinFeedHttpClient,
    instrument: &BinaryOption,
    bar_type: BarType,
    window: &Window,
    now: Timestamp,
    period_length: (i64, i64),
) -> anyhow::Result<Vec<Bar>> {
    if window.start == window.end {
        return Ok(Vec::new());
    }

    let periods = http.get_periods().await?;
    let period = period(&periods, period_length)?;
    let (exchange, id) = crate::common::symbol::from_instrument_id(instrument.id)?;
    let records = collect_bars(window, period, |query| {
        let exchange = &exchange;
        let id = &id;
        async move { http.get_ohlcv_history(exchange, id, &query).await }
    })
    .await?;

    let mut bars = Vec::new();

    for record in records {
        if record.time_period_start < window.start || record.time_period_end > window.end.min(now) {
            continue;
        }

        if let Some(bar) = parse::bar(&record, bar_type, instrument, period)? {
            bars.push(bar);
        }
    }

    window.finish(bars)
}

pub(crate) fn period_length(bar_type: BarType) -> anyhow::Result<(i64, i64)> {
    anyhow::ensure!(
        bar_type.spec().price_type == PriceType::Last,
        "FinFeed OHLCV uses last prices"
    );
    anyhow::ensure!(
        bar_type.aggregation_source() == AggregationSource::External,
        "FinFeed provides external OHLCV bars only"
    );
    let spec = bar_type.spec();
    let step = i64::try_from(spec.step.get())?;
    let length = match spec.aggregation {
        BarAggregation::Second => (step, 0),
        BarAggregation::Minute => (step.checked_mul(60).context("bar duration overflow")?, 0),
        BarAggregation::Hour => (step.checked_mul(3600).context("bar duration overflow")?, 0),
        BarAggregation::Day => (
            step.checked_mul(DAY_SECONDS)
                .context("bar duration overflow")?,
            0,
        ),
        BarAggregation::Week => (
            step.checked_mul(7 * DAY_SECONDS)
                .context("bar duration overflow")?,
            0,
        ),
        BarAggregation::Month => (0, step),
        BarAggregation::Year => (0, step.checked_mul(12).context("bar duration overflow")?),
        _ => anyhow::bail!("unsupported FinFeed bar aggregation"),
    };

    Ok(length)
}

pub(crate) fn period(
    periods: &[OhlcvPeriod],
    (seconds, months): (i64, i64),
) -> anyhow::Result<&OhlcvPeriod> {
    periods
        .iter()
        .find(|period| {
            i64::from(period.length_seconds) == seconds && i64::from(period.length_months) == months
        })
        .filter(|period| {
            period
                .period_id
                .as_ref()
                .is_some_and(|id| !id.as_ref().trim().is_empty())
        })
        .context("FinFeed has no matching OHLCV period")
}

async fn collect_hours<T, F, Fut>(window: &Window, mut fetch: F) -> anyhow::Result<Vec<T>>
where
    F: FnMut(HistoryQuery) -> Fut,
    Fut: Future<Output = Result<HistoryPage<T>, Error>>,
{
    let mut start =
        Timestamp::from_second(window.start.as_second().div_euclid(HOUR_SECONDS) * HOUR_SECONDS)?;
    // Include the last touched file so the public end remains inclusive
    let end = Timestamp::from_second(
        (window.end.as_second().div_euclid(HOUR_SECONDS) + 1) * HOUR_SECONDS,
    )?;
    let mut records = Vec::new();

    loop {
        let query = HistoryQuery {
            date: None,
            time_start: Some(start),
            time_end: Some(end),
            limit: PAGE_LIMIT_MAX,
        };

        let page = fetch(query).await?;
        records.extend(page.records);

        let Some(next) = page.next else {
            return Ok(records);
        };

        anyhow::ensure!(
            next > start && next < end,
            "FinFeed X-Next-Time-Start must advance within [{start}, {end}), was {next}"
        );
        start = next;
    }
}

async fn collect_bars<F, Fut>(
    window: &Window,
    period: &OhlcvPeriod,
    mut fetch: F,
) -> anyhow::Result<Vec<Ohlcv>>
where
    F: FnMut(OhlcvQuery) -> Fut,
    Fut: Future<Output = Result<Vec<Ohlcv>, Error>>,
{
    let mut start = Timestamp::from_nanosecond(window.start.as_nanosecond().div_euclid(100) * 100)?;
    let end = Timestamp::from_nanosecond((window.end.as_nanosecond() + 99).div_euclid(100) * 100)?;
    let period_id = period.period_id.context("FinFeed period ID is missing")?;
    let mut records = Vec::new();

    loop {
        let query = OhlcvQuery {
            period_id,
            time_start: Some(start),
            time_end: Some(end),
            limit: OHLCV_LIMIT_MAX,
        };

        let page = fetch(query).await?;
        if page.is_empty() {
            return Ok(records);
        }

        let mut next = start;
        let mut periods = HashSet::new();

        for row in &page {
            let period_end = parse::bar_end(row, period)?;
            anyhow::ensure!(
                periods.insert(row.time_period_start)
                    && (records.is_empty() || row.time_period_start >= start),
                "FinFeed OHLCV history contains repeated or overlapping periods; no result is published"
            );
            next = next.max(period_end);
        }

        anyhow::ensure!(
            next > start,
            "FinFeed OHLCV history cannot advance past {start}; no result is published"
        );
        records.extend(page);
        if next >= end {
            return Ok(records);
        }

        start = next;
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        data::BarSpecification, enums::AggregationSource, identifiers::InstrumentId,
    };
    use nautilus_network::dst::{net::TcpListener, task};
    use rstest::rstest;
    use rust_decimal::Decimal;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::{
        common::enums::OhlcvUnit,
        http::{client::FinFeedHttpConfig, parse::parse_instrument},
    };

    #[tokio::test]
    async fn history_appends_whole_pages_and_keeps_the_exclusive_wire_end() {
        let start = "2026-10-11T00:10:00Z".parse().unwrap();
        let first_hour = "2026-10-11T00:00:00Z".parse().unwrap();
        let second_hour = "2026-10-11T01:00:00Z".parse().unwrap();
        let last_hour = "2026-10-11T03:00:00Z".parse().unwrap();
        let end = "2026-10-11T04:00:00Z".parse().unwrap();
        let window = Window::new(Some(start), Some(last_hour), None, last_hour).unwrap();

        let mut pages = [
            HistoryPage {
                records: vec![3, 1, 1],
                next: Some(second_hour),
            },
            HistoryPage {
                records: vec![],
                next: Some(last_hour),
            },
            HistoryPage {
                records: vec![1, 2],
                next: None,
            },
        ]
        .into_iter();

        let mut selectors = Vec::new();
        let records = collect_hours(&window, |query| {
            selectors.push((query.time_start, query.time_end));
            std::future::ready(Ok(pages.next().unwrap()))
        })
        .await
        .unwrap();

        assert_eq!(records, [3, 1, 1, 1, 2]);
        assert_eq!(
            selectors,
            [
                (Some(first_hour), Some(end)),
                (Some(second_hour), Some(end)),
                (Some(last_hour), Some(end)),
            ]
        );
    }

    #[tokio::test]
    async fn bars_continue_short_pages_until_the_period_bound_or_an_empty_page() {
        let source: Vec<Ohlcv> =
            serde_json::from_str(include_str!("../test_data/client-bars.json")).unwrap();
        let periods: Vec<OhlcvPeriod> =
            serde_json::from_str(include_str!("../test_data/periods.json")).unwrap();
        let period = super::period(&periods, (60, 0)).unwrap();
        let start = "2020-10-11T00:00:00Z".parse().unwrap();
        let end = "2020-10-11T00:05:00Z".parse().unwrap();
        let window = Window::new(Some(start), Some(end), NonZeroUsize::new(1), end).unwrap();
        let mut pages = vec![source[..2].to_vec(), source[2..].to_vec(), Vec::new()].into_iter();
        let mut queries = Vec::new();
        let actual = collect_bars(&window, period, |query| {
            queries.push(query);
            std::future::ready(Ok(pages.next().unwrap()))
        })
        .await
        .unwrap();

        assert_eq!(actual, source);
        assert_eq!(queries.len(), 3);
        assert_eq!(queries[0].time_start, Some(start));
        assert_eq!(
            queries[1].time_start,
            Some("2020-10-11T00:02:00Z".parse().unwrap())
        );
        assert_eq!(
            queries[2].time_start,
            Some("2020-10-11T00:03:00Z".parse().unwrap())
        );

        for query in queries {
            assert_eq!(query.period_id, period.period_id.unwrap());
            assert_eq!(query.time_end, Some(end));
            assert_eq!(query.limit, OHLCV_LIMIT_MAX);
        }
    }

    #[tokio::test]
    async fn bars_continue_a_valid_full_page_and_finish_at_the_exact_end() {
        let template: Vec<Ohlcv> =
            serde_json::from_str(include_str!("../test_data/client-bars.json")).unwrap();
        let periods: Vec<OhlcvPeriod> =
            serde_json::from_str(include_str!("../test_data/periods.json")).unwrap();
        let period = super::period(&periods, (1, 0)).unwrap();
        let start: Timestamp = "2020-10-11T00:00:00Z".parse().unwrap();
        let end =
            Timestamp::from_second(start.as_second() + i64::from(OHLCV_LIMIT_MAX) + 1).unwrap();
        let window = Window::new(Some(start), Some(end), None, end).unwrap();

        let source = (0..=OHLCV_LIMIT_MAX)
            .map(|offset| {
                let mut row = template[0].clone();
                row.time_period_start =
                    Timestamp::from_second(start.as_second() + i64::from(offset)).unwrap();
                row.time_period_end =
                    Timestamp::from_second(row.time_period_start.as_second() + 1).unwrap();
                row.time_open = Some(row.time_period_start);
                row.time_close = Some(row.time_period_end);
                row.volume_traded = (offset + 1).into();
                row.trades_count = i64::from(offset) + 1;
                row
            })
            .collect::<Vec<_>>();

        let mut pages = vec![
            source[..OHLCV_LIMIT_MAX as usize].to_vec(),
            source[OHLCV_LIMIT_MAX as usize..].to_vec(),
        ]
        .into_iter();
        let mut queries = Vec::new();
        let actual = collect_bars(&window, period, |query| {
            queries.push(query);
            std::future::ready(Ok(pages.next().unwrap()))
        })
        .await
        .unwrap();

        assert_eq!(actual, source);
        assert_eq!(queries.len(), 2);
        assert_eq!(queries[0].time_start, Some(start));
        assert_eq!(
            queries[1].time_start,
            Some(Timestamp::from_second(start.as_second() + i64::from(OHLCV_LIMIT_MAX)).unwrap())
        );

        for query in queries {
            assert_eq!(query.period_id, period.period_id.unwrap());
            assert_eq!(query.time_end, Some(end));
            assert_eq!(query.limit, OHLCV_LIMIT_MAX);
        }
    }

    #[tokio::test]
    async fn bars_reject_a_page_that_cannot_advance_the_lower_selector() {
        let source: Vec<Ohlcv> =
            serde_json::from_str(include_str!("../test_data/client-bars.json")).unwrap();
        let periods: Vec<OhlcvPeriod> =
            serde_json::from_str(include_str!("../test_data/periods.json")).unwrap();
        let period = super::period(&periods, (60, 0)).unwrap();
        let start = "2020-10-11T00:05:00Z".parse().unwrap();
        let end = "2020-10-11T00:10:00Z".parse().unwrap();
        let window = Window::new(Some(start), Some(end), None, end).unwrap();
        let mut pages = vec![source, Vec::new()].into_iter();
        let mut calls = 0;
        let error = collect_bars(&window, period, |_| {
            calls += 1;
            std::future::ready(Ok(pages.next().unwrap()))
        })
        .await
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "FinFeed OHLCV history cannot advance past 2020-10-11T00:05:00Z; no result is published"
        );
        assert_eq!(calls, 1);
    }

    #[rstest]
    #[case(
        "overlap",
        "FinFeed OHLCV history contains repeated or overlapping periods; no result is published"
    )]
    #[case(
        "period",
        "FinFeed OHLCV period does not match requested bar specification"
    )]
    #[case("budget", "FinFeed local attempt budget exhausted")]
    #[tokio::test]
    async fn bar_continuation_failures_discard_the_complete_request(
        #[case] failure: &str,
        #[case] expected: &str,
    ) {
        let source: Vec<Ohlcv> =
            serde_json::from_str(include_str!("../test_data/client-bars.json")).unwrap();
        let periods: Vec<OhlcvPeriod> =
            serde_json::from_str(include_str!("../test_data/periods.json")).unwrap();
        let period = super::period(&periods, (60, 0)).unwrap();
        let start = "2020-10-11T00:00:00Z".parse().unwrap();
        let end = "2020-10-11T00:05:00Z".parse().unwrap();
        let window = Window::new(Some(start), Some(end), None, end).unwrap();
        let mut calls = 0;
        let result = collect_bars(&window, period, |_| {
            calls += 1;

            let page = if calls == 1 {
                Ok(source[..2].to_vec())
            } else if failure == "budget" {
                Err(Error::AttemptBudget)
            } else {
                let mut row = source[if failure == "overlap" { 0 } else { 2 }].clone();
                if failure == "period" {
                    row.time_period_end = end;
                    row.trades_count = 0;
                    row.volume_traded = Decimal::ZERO;
                    row.price_open = None;
                    row.price_high = None;
                    row.price_low = None;
                    row.price_close = None;
                }

                Ok(vec![row])
            };

            std::future::ready(page)
        })
        .await;

        assert_eq!(result.unwrap_err().to_string(), expected);
        assert_eq!(calls, 2);
    }

    #[rstest]
    #[case("book-seed")]
    #[case("bar-cap")]
    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    async fn history_failures_identify_partition_and_replay_context(#[case] failure: &str) {
        let address = if cfg!(all(feature = "simulation", madsim)) {
            "127.0.0.1:18165"
        } else {
            "127.0.0.1:0"
        };

        let listener = TcpListener::bind(address).await.unwrap();
        #[cfg(not(all(feature = "simulation", madsim)))]
        let address = listener.local_addr().unwrap();

        let body = match failure {
            "book-seed" => include_str!("../test_data/empty.json").to_owned(),
            "bar-cap" => {
                let rows: serde_json::Value =
                    serde_json::from_str(include_str!("../test_data/client-bars.json")).unwrap();
                serde_json::to_string(&vec![rows[0].clone(); OHLCV_LIMIT_MAX as usize]).unwrap()
            }
            _ => unreachable!(),
        };

        let mut bodies = Vec::new();
        if failure == "bar-cap" {
            bodies.push(include_str!("../test_data/periods.json").to_owned());
        }

        bodies.push(body);
        let peer = task::spawn(async move {
            for body in bodies {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut request = Vec::new();
                while !request.ends_with(b"\r\n\r\n") {
                    request.push(stream.read_u8().await.unwrap());
                }

                stream.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await.unwrap();
                stream.flush().await.unwrap();
            }
        });

        let http = FinFeedHttpClient::new(
            Some("test-api-key".into()),
            FinFeedHttpConfig {
                base_url: format!("http://{address}/v1/").into(),
                min_request_interval_ms: 1,
                ..Default::default()
            },
        )
        .unwrap();

        let market =
            serde_json::from_str(include_str!("../test_data/polymarket-market.json")).unwrap();
        let instrument = parse_instrument(&market, 0.into()).unwrap();
        let start = "2026-10-11T00:00:00Z".parse().unwrap();
        let end = "2026-10-11T00:30:00Z".parse().unwrap();
        let window = Window::new(Some(start), Some(end), NonZeroUsize::new(1), end).unwrap();

        let error = if failure == "bar-cap" {
            let bar_type =
                BarType::from(format!("{}-1-MINUTE-LAST-EXTERNAL", instrument.id).as_str());
            bars(&http, &instrument, bar_type, &window, end, (60, 0))
                .await
                .unwrap_err()
        } else {
            books(&http, &instrument, &window).await.unwrap_err()
        };

        peer.await.unwrap();

        let expected = match failure {
            "bar-cap" => "FinFeed OHLCV history contains repeated or overlapping periods; no result is published".to_owned(),
            "book-seed" => format!("FinFeed book replay failed for {} in [2026-10-11T00:00:00Z, 2026-10-11T00:30:00Z]; retrieval starts at the containing UTC hour and does not look back for an earlier snapshot: FinFeed book has no snapshot seed at or before start", instrument.id),
            _ => unreachable!(),
        };

        assert_eq!(format!("{error:#}"), expected);
        assert_eq!(
            http.attempts_remaining(),
            if failure == "bar-cap" { 98 } else { 99 }
        );
    }

    #[rstest]
    fn every_claimed_catalog_period_maps_to_a_valid_specification() {
        let periods: Vec<OhlcvPeriod> =
            serde_json::from_str(include_str!("../test_data/periods.json")).unwrap();
        let mut claimed = Vec::new();

        for period in &periods {
            let aggregation = match period.unit_name.unwrap() {
                OhlcvUnit::Second => BarAggregation::Second,
                OhlcvUnit::Minute => BarAggregation::Minute,
                OhlcvUnit::Hour => BarAggregation::Hour,
                OhlcvUnit::Day => BarAggregation::Day,
                OhlcvUnit::Month => BarAggregation::Month,
                OhlcvUnit::Year => BarAggregation::Year,
                OhlcvUnit::Other(_) => panic!("unexpected catalog unit"),
            };

            let step = period.unit_count.unwrap() as usize;
            let spec = BarSpecification::new_checked(step, aggregation, PriceType::Last).unwrap();

            let bar_type = BarType::new(
                InstrumentId::from("market_NO.FINFEED_POLYMARKET"),
                spec,
                AggregationSource::External,
            );

            let length = period_length(bar_type).unwrap();
            let actual = super::period(&periods, length).unwrap();
            assert_eq!(actual, period);
            claimed.push(period.period_id.as_ref().map(AsRef::as_ref).unwrap());
        }

        assert_eq!(
            claimed,
            vec![
                "1SEC", "2SEC", "3SEC", "4SEC", "5SEC", "6SEC", "10SEC", "15SEC", "20SEC", "30SEC",
                "1MIN", "2MIN", "3MIN", "4MIN", "5MIN", "6MIN", "10MIN", "15MIN", "20MIN", "30MIN",
                "1HRS", "2HRS", "3HRS", "4HRS", "6HRS", "8HRS", "12HRS", "1DAY", "2DAY", "3DAY",
                "5DAY", "7DAY", "10DAY", "1MTH", "2MTH", "3MTH", "4MTH", "6MTH", "1YRS", "2YRS",
                "3YRS", "4YRS", "5YRS"
            ]
        );
    }

    #[rstest]
    #[case("1-MINUTE-BID-EXTERNAL", "FinFeed OHLCV uses last prices")]
    #[case("1-MINUTE-ASK-EXTERNAL", "FinFeed OHLCV uses last prices")]
    #[case("1-MINUTE-MID-EXTERNAL", "FinFeed OHLCV uses last prices")]
    #[case("1-MINUTE-LAST-INTERNAL", "FinFeed provides external OHLCV bars only")]
    #[case("1-TICK-LAST-EXTERNAL", "unsupported FinFeed bar aggregation")]
    #[case("1-MILLISECOND-LAST-EXTERNAL", "unsupported FinFeed bar aggregation")]
    fn unsupported_bar_specifications_fail_before_retrieval(
        #[case] suffix: &str,
        #[case] expected: &str,
    ) {
        let bar_type = BarType::from(format!("market_NO.FINFEED_POLYMARKET-{suffix}").as_str());
        assert_eq!(period_length(bar_type).unwrap_err().to_string(), expected);
    }

    #[rstest]
    #[case("12-SECOND-LAST-EXTERNAL")]
    #[case("4-DAY-LAST-EXTERNAL")]
    #[case("2-WEEK-LAST-EXTERNAL")]
    fn unlisted_durations_are_rejected_by_the_provider_catalog(#[case] suffix: &str) {
        let periods: Vec<OhlcvPeriod> =
            serde_json::from_str(include_str!("../test_data/periods.json")).unwrap();
        let bar_type = BarType::from(format!("market_NO.FINFEED_POLYMARKET-{suffix}").as_str());
        assert_eq!(
            period(&periods, period_length(bar_type).unwrap())
                .unwrap_err()
                .to_string(),
            "FinFeed has no matching OHLCV period"
        );
    }

    #[rstest]
    #[case("1-WEEK-LAST-EXTERNAL", "7DAY")]
    #[case("12-MONTH-LAST-EXTERNAL", "1YRS")]
    fn existing_duration_aliases_keep_their_catalog_mapping(
        #[case] suffix: &str,
        #[case] expected: &str,
    ) {
        let periods: Vec<OhlcvPeriod> =
            serde_json::from_str(include_str!("../test_data/periods.json")).unwrap();
        let bar_type = BarType::from(format!("market_NO.FINFEED_POLYMARKET-{suffix}").as_str());
        assert_eq!(
            period(&periods, period_length(bar_type).unwrap())
                .unwrap()
                .period_id
                .as_ref()
                .map(AsRef::as_ref),
            Some(expected)
        );
    }
}
