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

//! Discovery and historical ingestion for Aperiodic aggregate series.
//!
//! [`AperiodicDataLoader`] downloads the Parquet partitions covering the requested UTC window
//! and returns typed custom data on the same topics as the live client. Historical initialization
//! timestamps model availability at each interval close for backtest replay.

use std::{collections::BTreeMap, fmt::Debug, num::NonZeroUsize, sync::Arc};

use anyhow::Context;
use jiff::{Timestamp, civil::Date};
use nautilus_common::live::dst::time::{self, Duration, Instant};
use nautilus_core::{UnixNanos, datetime::NANOSECONDS_IN_DAY, string::secret::SecretString};
use nautilus_model::data::{CustomData, CustomDataTrait};
use serde::Serialize;
use serde_json::{Value, value::RawValue};

use crate::{
    common::{
        data_types::{AperiodicAggregate, AperiodicDataset, AperiodicValue, utc_date},
        series::{AperiodicInterval, AperiodicSeries, exchange_name},
        symbol::AperiodicInstrument,
    },
    config::{AperiodicDataClientConfig, resolve_api_key},
    http::history::{HistoryHttp, HistoryHttpError, ListedFile, listing_expired},
    parquet::{RowFormat, decode},
};

const MAX_RANGE_DAYS: u64 = 31;
const MAX_FILES: usize = 32;
// Up to three monthly files per listing and one refresh
const MAX_DECODE_SECONDS: usize = 2 * 3 * 31 * 24 * 60 * 60;
pub(crate) const REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// Discovers aggregate series and loads typed Aperiodic history.
///
/// The loader reads `APERIODIC_API_KEY` at construction if the config omits the key.
pub struct AperiodicDataLoader {
    http: HistoryHttp,
}

impl AperiodicDataLoader {
    /// Creates a loader using the configured REST URL and API key.
    ///
    /// # Errors
    ///
    /// Returns an error if the API key or REST URL is invalid or the HTTP transport cannot start.
    pub fn new(config: &AperiodicDataClientConfig) -> anyhow::Result<Self> {
        let api_key = resolve_api_key(config.api_key.clone())?;
        Self::with_api_key(config, &api_key)
    }

    pub(crate) fn with_api_key(
        config: &AperiodicDataClientConfig,
        api_key: &SecretString,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            http: HistoryHttp::new(&config.base_url_http, api_key)?,
        })
    }

    /// Returns the provider catalog of datasets, fields, and live intervals.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or exceeds the request deadline.
    pub async fn catalog(&self) -> anyhow::Result<Value> {
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        time::timeout(REQUEST_TIMEOUT, self.http.catalog(deadline)).await?
    }

    /// Returns Atlas symbols and asset classes for the specified provider exchange.
    ///
    /// # Errors
    ///
    /// Returns an error if the exchange is invalid or the request fails.
    pub async fn symbols(&self, exchange: &str) -> anyhow::Result<Value> {
        let exchange = exchange_name(exchange)?;
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        time::timeout(REQUEST_TIMEOUT, self.http.symbols(exchange, deadline)).await?
    }

    /// Inspects the partitions and schema of an aggregate listing by inclusive UTC open dates.
    ///
    /// The response includes description fields when the provider supplies them.
    ///
    /// # Errors
    ///
    /// Returns an error if the dates are reversed or the listing request fails.
    pub async fn describe(
        &self,
        series: &AperiodicSeries,
        start_date: Date,
        end_date: Date,
    ) -> anyhow::Result<AperiodicDescription> {
        anyhow::ensure!(
            start_date <= end_date,
            "Aperiodic start date exceeds end date"
        );
        let deadline = Instant::now() + REQUEST_TIMEOUT;
        let listing = time::timeout(
            REQUEST_TIMEOUT,
            self.http
                .list_series(series, (start_date, end_date), true, deadline),
        )
        .await??;
        let files = listing
            .files
            .iter()
            .map(|file| (file.year, file.month, file.day))
            .collect();

        Ok(AperiodicDescription {
            files,
            expires_at: listing.expires_at,
            row_count: listing.row_count,
            columns: listing.columns,
            sample_format: listing.sample_format,
            sample: listing.sample,
            sample_note: listing.sample_note,
            describe_note: listing.describe_note,
        })
    }

    /// Returns rows ordered by their exclusive interval close, with both timestamps set to that close.
    ///
    /// `start` and `end` are inclusive interval-close bounds in Unix nanoseconds, at most
    /// 31 days apart. The listing uses UTC dates of the corresponding interval opens.
    /// The optional limit keeps the earliest matching rows after downloading and decoding
    /// all matching listed files.
    ///
    /// # Errors
    ///
    /// Returns an error if bounds are invalid, retrieval or conversion fails,
    /// or the 60-second deadline expires.
    pub async fn request_history(
        &self,
        dataset: AperiodicDataset,
        instrument: AperiodicInstrument,
        start: UnixNanos,
        end: UnixNanos,
        limit: Option<NonZeroUsize>,
    ) -> anyhow::Result<Vec<CustomData>> {
        let series = AperiodicSeries::from_instrument(dataset, instrument);
        self.request_series(&series, start, end, limit).await
    }

    /// Loads a series in provider units across inclusive interval-close bounds in Unix nanoseconds.
    ///
    /// Rows become available at the modeled interval close. Fields without verified replay
    /// availability are available through [`request_archive_fields`](Self::request_archive_fields).
    ///
    /// # Errors
    ///
    /// Returns an error if the bounds, listing, or file contents are invalid, or retrieval fails.
    pub async fn request_series(
        &self,
        series: &AperiodicSeries,
        start: UnixNanos,
        end: UnixNanos,
        limit: Option<NonZeroUsize>,
    ) -> anyhow::Result<Vec<CustomData>> {
        let range = HistoryRange::new(start, end)?;
        self.request_series_range(series, range, limit, REQUEST_TIMEOUT)
            .await
    }

    pub(crate) async fn request_series_range(
        &self,
        series: &AperiodicSeries,
        range: HistoryRange,
        limit: Option<NonZeroUsize>,
        timeout: Duration,
    ) -> anyhow::Result<Vec<CustomData>> {
        let format = match (series.legacy_instrument(), series.dataset) {
            (Some(instrument), AperiodicDataset::Ohlcv) => {
                RowFormat::Ohlcv(instrument.instrument_id())
            }
            (Some(instrument), AperiodicDataset::Flow) => {
                RowFormat::Flow(instrument.instrument_id())
            }
            _ => RowFormat::Aggregate {
                series,
                archive_only: false,
            },
        };

        let deadline = Instant::now() + timeout;
        let rows = self.retrieve(series, format, range, deadline).await?;
        let data_type = series.data_type();
        let data = rows
            .into_values()
            .take(limit.map_or(usize::MAX, NonZeroUsize::get))
            .map(|row| CustomData::new(row, data_type.clone()))
            .collect();
        anyhow::ensure!(
            Instant::now() < deadline,
            "Aperiodic history deadline elapsed"
        );
        Ok(data)
    }

    /// Reads fields whose point-in-time availability is unverified.
    ///
    /// Bounds select inclusive interval closes in Unix nanoseconds. These observations support
    /// archive inspection and carry no replay availability timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if the bounds, listing, or file contents are invalid, or retrieval fails.
    pub async fn request_archive_fields(
        &self,
        series: &AperiodicSeries,
        start: UnixNanos,
        end: UnixNanos,
    ) -> anyhow::Result<Vec<AperiodicArchiveRow>> {
        let range = HistoryRange::new(start, end)?;

        if !series
            .dataset
            .fields()
            .iter()
            .any(|field| field.archive_only)
        {
            return Ok(Vec::new());
        }

        let format = RowFormat::Aggregate {
            series,
            archive_only: true,
        };

        let deadline = Instant::now() + REQUEST_TIMEOUT;

        let rows = self
            .retrieve(series, format, range, deadline)
            .await?
            .into_values()
            .map(|value| {
                let row = value
                    .as_any()
                    .downcast_ref::<AperiodicAggregate>()
                    .context("invalid Aperiodic archive row")?;
                Ok(AperiodicArchiveRow {
                    ts_event: row.ts_event,
                    fields: row.fields.clone(),
                })
            })
            .collect::<anyhow::Result<_>>()?;

        anyhow::ensure!(
            Instant::now() < deadline,
            "Aperiodic history deadline elapsed"
        );
        Ok(rows)
    }

    async fn retrieve(
        &self,
        series: &AperiodicSeries,
        format: RowFormat<'_>,
        range: HistoryRange,
        deadline: Instant,
    ) -> anyhow::Result<HistoryRows> {
        let Some(dates) = range.open_dates(series.interval) else {
            return Ok(BTreeMap::new());
        };

        tokio::select! {
            biased;
            () = time::sleep_until(deadline) => anyhow::bail!(HistoryHttpError::Deadline),
            result = self.fetch(series, format, range, dates, deadline) => result,
        }
    }

    async fn fetch(
        &self,
        series: &AperiodicSeries,
        format: RowFormat<'_>,
        range: HistoryRange,
        (first, last): (Date, Date),
        deadline: Instant,
    ) -> anyhow::Result<HistoryRows> {
        let mut previous = None;
        let mut decode_rows_left = MAX_DECODE_SECONDS / series.interval.seconds() as usize;

        loop {
            let listing = self
                .http
                .list_series(series, (first, last), false, deadline)
                .await?;
            let files = select_files(listing.files, first, last)?;
            let partitions: Vec<_> = files.iter().map(|(partition, _)| *partition).collect();

            if let Some(previous) = &previous {
                anyhow::ensure!(
                    *previous == partitions,
                    "Aperiodic history coverage changed after listing expiry",
                );
            }

            let retrieved = self
                .fetch_files(
                    format,
                    range,
                    files,
                    listing.expires_at,
                    deadline,
                    &mut decode_rows_left,
                )
                .await?;

            if let Some(rows) = retrieved {
                return Ok(rows);
            }

            anyhow::ensure!(
                previous.is_none(),
                "Aperiodic history listing expired again"
            );
            previous = Some(partitions);
        }
    }

    async fn fetch_files(
        &self,
        format: RowFormat<'_>,
        range: HistoryRange,
        files: Vec<(Partition, ListedFile)>,
        expires_at: jiff::Timestamp,
        deadline: Instant,
        decode_rows_left: &mut usize,
    ) -> anyhow::Result<Option<HistoryRows>> {
        let mut rows = BTreeMap::new();

        if !files.is_empty() && listing_expired(expires_at) {
            return Ok(None);
        }

        for (partition, file) in files {
            let bytes = match self.http.download(&file, expires_at, deadline).await {
                Ok(bytes) => bytes,
                Err(HistoryHttpError::Expired) => return Ok(None),
                Err(e) => {
                    return Err(e).with_context(|| {
                        format!(
                            "Failed to download Aperiodic history for {}",
                            partition.first
                        )
                    });
                }
            };

            decode(
                bytes,
                format,
                partition,
                range,
                deadline,
                decode_rows_left,
                &mut rows,
            )
            .await
            .with_context(|| format!("Invalid Aperiodic history for {}", partition.first))?;
        }

        Ok(Some(rows))
    }
}

impl Debug for AperiodicDataLoader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(AperiodicDataLoader))
            .finish_non_exhaustive()
    }
}

/// Aggregate listing metadata and the provider's optional Parquet description.
#[derive(Debug, Serialize)]
pub struct AperiodicDescription {
    /// Partition year, month, and day. Monthly partitions omit the day.
    pub files: Vec<(i16, i8, Option<i8>)>,
    /// Provider expiry time for the listing's signed download URLs.
    pub expires_at: Timestamp,
    /// Total rows across the listed partitions, when the provider reports it.
    pub row_count: Option<u64>,
    /// JSON object that retains the Parquet column order used by the sample.
    pub columns: Option<Box<RawValue>>,
    /// Provider description of the sample's layout.
    pub sample_format: Option<String>,
    /// Sample cells retain the provider's original JSON values.
    pub sample: Option<Vec<Vec<Box<RawValue>>>>,
    /// Provider explanation when the sample is omitted.
    pub sample_note: Option<String>,
    /// Provider explanation when the partition description is omitted.
    pub describe_note: Option<String>,
}

/// Fields that lack a verified replay availability time, indexed by their interval close.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct AperiodicArchiveRow {
    /// Exclusive interval close in Unix nanoseconds.
    pub ts_event: UnixNanos,
    /// Fields keyed by provider name. An explicit null has a value of `None`.
    pub fields: BTreeMap<String, Option<AperiodicValue>>,
}

pub(crate) type HistoryRows = BTreeMap<UnixNanos, Arc<dyn CustomDataTrait>>;

#[derive(Clone, Copy, Debug)]
pub(crate) struct HistoryRange {
    pub start: UnixNanos,
    pub end: UnixNanos,
}

impl HistoryRange {
    pub(crate) fn new(start: UnixNanos, end: UnixNanos) -> anyhow::Result<Self> {
        let width = u64::from(end)
            .checked_sub(u64::from(start))
            .context("Aperiodic history start exceeds end")?;
        anyhow::ensure!(
            width <= MAX_RANGE_DAYS * NANOSECONDS_IN_DAY,
            "Aperiodic history range exceeds {MAX_RANGE_DAYS} days",
        );
        Ok(Self { start, end })
    }

    fn open_dates(self, interval: AperiodicInterval) -> Option<(Date, Date)> {
        let interval_nanos = interval.nanoseconds();
        let first_close = u64::from(self.start).div_ceil(interval_nanos).max(1);
        let last_close = u64::from(self.end) / interval_nanos;
        (first_close <= last_close).then(|| {
            let open_date = |close| utc_date(UnixNanos::from((close - 1) * interval_nanos));
            (open_date(first_close), open_date(last_close))
        })
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Partition {
    pub first: Date,
    pub last: Date,
}

fn select_files(
    entries: Vec<ListedFile>,
    first: Date,
    last: Date,
) -> anyhow::Result<Vec<(Partition, ListedFile)>> {
    let mut files = Vec::new();

    for file in entries {
        let partition = file_partition(&file)?;
        if partition.first <= last && partition.last >= first {
            anyhow::ensure!(
                files.len() < MAX_FILES,
                "Aperiodic history listing exceeds {MAX_FILES} selected files",
            );
            files.push((partition, file));
        }
    }

    files.sort_by_key(|(partition, _)| *partition);
    Ok(files)
}

fn file_partition(file: &ListedFile) -> anyhow::Result<Partition> {
    let first = Date::new(file.year, file.month, file.day.unwrap_or(1))
        .map_err(|_| anyhow::anyhow!("Invalid Aperiodic history partition date"))?;

    let last = if file.day.is_some() {
        first
    } else {
        first.last_of_month()
    };

    Ok(Partition { first, last })
}
