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

//! Query API transport and page validation.

use std::{
    collections::HashSet,
    num::{NonZeroU32, NonZeroUsize},
    time::Duration,
};

use jiff::{RoundMode, SignedDuration, Timestamp, TimestampRound, Unit};
use nautilus_core::{
    UnixNanos,
    string::secret::SecretString,
    time::{get_atomic_clock_realtime, wall_clock_now},
};
use nautilus_model::data::CustomData;
use nautilus_network::{
    http::{
        HttpClient, HttpClientError, HttpRedirectPolicy, RETRY_AFTER, StatusCode,
        create_standard_nautilus_headers, parse_retry_after,
    },
    ratelimiter::quota::Quota,
    retry::{RetryConfig, RetryError, RetryManager},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::Value;
use url::Url;

use crate::{
    API_KEY_HEADER,
    config::parse_origin,
    news::{GridNewsEvent, GridNewsItem},
};

const MAX_PAGE_SIZE: usize = 100;
const MAX_PAGE: u16 = 10_000;
const MAX_CATALOG_PAGES: usize = 5;
const RATE_LIMIT_KEY: &str = "query";

pub(crate) struct GridNewsHttpClient {
    client: HttpClient,
    endpoint: Url,
    catalog_endpoint: Url,
    retry: RetryManager<PageError>,
}

impl GridNewsHttpClient {
    pub(crate) fn new(
        api_key: &SecretString,
        base_url: &str,
        max_requests_per_second: Option<u32>,
    ) -> anyhow::Result<Self> {
        let endpoint = search_endpoint(base_url)?;

        let quota = max_requests_per_second
            .map(|rate| {
                // One request per interval, with no burst, keeps every second within the rate
                NonZeroU32::new(rate)
                    .and_then(|rate| Quota::with_period(Duration::from_secs(1) / rate.get()))
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "GridNews max_requests_per_second must be in [1, 1000000000]"
                        )
                    })
            })
            .transpose()?;

        let mut catalog_endpoint = endpoint.clone();
        catalog_endpoint.set_path("/api/query/cataloged");
        let mut headers = create_standard_nautilus_headers();
        headers.push(("Accept".into(), "application/json".into()));
        headers.push((API_KEY_HEADER.into(), api_key.expose_secret().into()));
        let client = HttpClient::builder()
            .headers(headers.into_iter().collect())
            .maybe_default_quota(quota)
            .timeout_secs(10)
            .redirect_policy(HttpRedirectPolicy::Reject)
            .use_system_proxy(false)
            .redact_url(true)
            .build()
            .map_err(|_| anyhow::anyhow!("Failed to construct GridNews HTTP transport"))?;

        let retry = RetryManager::new(RetryConfig {
            max_retries: 2,
            initial_delay_ms: 250,
            max_delay_ms: 1_000,
            // Use the HTTP deadline so a body timeout preserves the response headers
            operation_timeout_ms: None,
            max_elapsed_ms: Some(20_000),
            ..RetryConfig::default()
        });

        Ok(Self {
            client,
            endpoint,
            catalog_endpoint,
            retry,
        })
    }

    pub(crate) async fn search(&self, mut query: SearchQuery) -> anyhow::Result<SearchResult> {
        // GridNews applies `from` at millisecond resolution, which admits items published earlier
        // in the same millisecond. Its publication times carry at most millisecond precision.
        query.from = query.from.round(
            TimestampRound::new()
                .smallest(Unit::Millisecond)
                .mode(RoundMode::Ceil),
        )?;

        if query.from > query.to {
            return Ok(SearchResult {
                events: Vec::new(),
                observed_at: get_atomic_clock_realtime().get_time_ns(),
            });
        }

        let bounds = query.from..=query.to;
        let limit = query.limit;
        query.limit = limit.min(NonZeroUsize::new(MAX_PAGE_SIZE).expect("positive page size"));
        let mut page_size = None;
        let mut ids = HashSet::new();
        let mut events = Vec::new();

        for page_number in 1..=MAX_PAGE {
            query.page = page_number;
            let (page, observed_at) = self
                .get_page::<SearchPage>(&self.endpoint, &query, true)
                .await
                .map_err(PageError::into_search_error)?;
            let has_more = page
                .coverage
                .verify(&query, page.articles.len(), &mut page_size)
                .map_err(PageError::into_search_error)?;
            let remaining = limit.get() - events.len();
            for item in page.articles.into_iter().take(remaining) {
                let event = item.into_event(observed_at)?;
                anyhow::ensure!(
                    event
                        .published_at
                        .is_none_or(|time| bounds.contains(&time.to_datetime_utc())),
                    "GridNews search item is outside the requested publication window",
                );
                anyhow::ensure!(
                    ids.insert(event.id.clone()),
                    "GridNews search pagination returned a duplicate item ID",
                );
                events.push(CustomData::from(event));
            }

            if !has_more || events.len() == limit.get() {
                return Ok(SearchResult {
                    events,
                    observed_at,
                });
            }
        }

        anyhow::bail!("GridNews search exceeded the provider pagination boundary")
    }

    pub(crate) async fn cataloged(
        &self,
        symbol: &str,
        from: Timestamp,
        to: Timestamp,
    ) -> anyhow::Result<Vec<GridNewsEvent>> {
        let mut query = CatalogQuery {
            symbols: symbol,
            from: Some(from),
            to,
            cursor: None,
            limit: MAX_PAGE_SIZE,
            include_press_releases: true,
        };

        let mut events = Vec::new();
        let mut last = from;

        for _ in 0..MAX_CATALOG_PAGES {
            // Skipping the quota keeps queued history requests from outlasting the backfill deadline
            let (page, observed_at) = self
                .get_page::<CatalogPage>(&self.catalog_endpoint, &query, false)
                .await?;
            let CatalogPage { pagination, window } = page.coverage;
            let has_more = pagination.has_more.ok_or(PageError::Incomplete)?;
            anyhow::ensure!(
                window.to == to
                    && (query.cursor.is_some() || window.from == Some(from))
                    && pagination.limit.get() <= query.limit
                    && page.articles.len() <= pagination.limit.get()
                    && (!has_more || !page.articles.is_empty()),
                PageError::Incomplete,
            );

            for item in page.articles {
                let timestamp = item
                    .cataloged_at()
                    .ok_or(PageError::Incomplete)?
                    .to_datetime_utc();
                anyhow::ensure!(timestamp >= last && timestamp < to, PageError::Incomplete);
                last = timestamp;

                if item.is_withheld() {
                    continue;
                }

                let event = match item.into_event(observed_at) {
                    Ok(event) => event,
                    Err(e) => {
                        log::warn!("Skipping invalid GridNews catalog row: {e}");
                        continue;
                    }
                };

                anyhow::ensure!(event.matches_symbol(symbol), PageError::Incomplete);
                events.push(event);
            }

            if !has_more {
                return Ok(events);
            }

            anyhow::ensure!(
                !pagination.cursor.trim().is_empty()
                    && query.cursor.as_ref() != Some(&pagination.cursor),
                PageError::InvalidPagination,
            );
            query.from = None;
            query.cursor = Some(pagination.cursor);
        }

        Err(PageError::Incomplete.into())
    }

    async fn get_page<T: DeserializeOwned>(
        &self,
        endpoint: &Url,
        query: &impl Serialize,
        paced: bool,
    ) -> Result<(QueryPage<T>, UnixNanos), PageError> {
        // The retry budget starts after the first wait, so a long queue for quota cannot exhaust it
        if paced {
            self.acquire_quota().await?;
        }

        let mut first_attempt = true;
        self.retry
            .invocation(
                "GridNews query page",
                || {
                    let first = std::mem::take(&mut first_attempt);
                    async move {
                        if paced && !first {
                            self.acquire_quota().await?;
                        }

                        self.fetch_page(endpoint, query).await
                    }
                },
                PageError::is_retryable,
                PageError::Retry,
            )
            .retry_delay(&PageError::retry_after)
            .execute()
            .await
    }

    async fn acquire_quota(&self) -> Result<(), PageError> {
        // Without a configured rate the limiter has no quota for this key and returns at once
        self.client
            .await_rate_limits(Some(&[RATE_LIMIT_KEY.into()]))
            .await?;
        Ok(())
    }

    async fn fetch_page<T: DeserializeOwned>(
        &self,
        endpoint: &Url,
        query: &impl Serialize,
    ) -> Result<(QueryPage<T>, UnixNanos), PageError> {
        let mut status = None;
        let mut retry_after = None;

        let response = self
            .client
            .get_with_params_on_headers(endpoint.as_str(), query, None, |code, headers| {
                status = Some(code.as_u16());
                let delay = headers
                    .get(RETRY_AFTER)
                    .and_then(|value| value.to_str().ok());

                let quota_reset = if code == StatusCode::TOO_MANY_REQUESTS
                    && headers
                        .get("x-ratelimit-remaining")
                        .is_some_and(|value| value.as_bytes() == b"0")
                {
                    headers
                        .get("x-ratelimit-reset")
                        .and_then(|value| value.to_str().ok())
                } else {
                    None
                };

                retry_after = retry_after_delay(delay, quota_reset);
            })
            .await;

        if let Some(status) = status
            && !(200..300).contains(&status)
        {
            return Err(PageError::Http {
                status,
                retry_after,
            });
        }

        let response = response?;
        let observed_at = get_atomic_clock_realtime().get_time_ns();
        let payload: QueryResponse<T> =
            serde_json::from_slice(&response.body).map_err(|_| PageError::InvalidResponse)?;
        let page = payload.data;
        match page.retrieval.completion {
            Completion::Complete => Ok((page, observed_at)),
            Completion::Partial if page.retrieval.retryable => {
                Err(PageError::RetryablePartial { retry_after })
            }
            Completion::Partial | Completion::Unknown => Err(PageError::Incomplete),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct SearchQuery {
    #[serde(rename = "q", skip_serializing_if = "Option::is_none")]
    pub(crate) keyword: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) symbols: Option<String>,
    pub(crate) from: Timestamp,
    pub(crate) to: Timestamp,
    pub(crate) limit: NonZeroUsize,
    pub(crate) page: u16,
}

pub(crate) struct SearchResult {
    pub(crate) events: Vec<CustomData>,
    pub(crate) observed_at: UnixNanos,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CatalogQuery<'a> {
    symbols: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    from: Option<Timestamp>,
    to: Timestamp,
    #[serde(skip_serializing_if = "Option::is_none")]
    cursor: Option<String>,
    limit: usize,
    include_press_releases: bool,
}

#[derive(Deserialize)]
struct QueryResponse<T> {
    #[serde(rename = "status")]
    _status: Status,
    data: QueryPage<T>,
}

#[derive(Deserialize)]
struct QueryPage<T> {
    articles: Vec<GridNewsItem>,
    retrieval: Retrieval,
    #[serde(flatten)]
    coverage: T,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Success,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SearchPage {
    pagination: Pagination,
    query: Option<SearchBounds>,
    history_limits: Option<HistoryLimits>,
}

impl SearchPage {
    fn verify(
        &self,
        query: &SearchQuery,
        articles: usize,
        page_size: &mut Option<NonZeroUsize>,
    ) -> Result<bool, PageError> {
        if self.pagination.page != query.page
            || self.pagination.limit > query.limit
            || self.pagination.limit != *page_size.get_or_insert(self.pagination.limit)
            || articles > self.pagination.limit.get()
        {
            return Err(PageError::InvalidPagination);
        }

        let has_more = self.pagination.has_more.ok_or(PageError::Incomplete)?;
        if has_more && articles != self.pagination.limit.get() {
            return Err(PageError::InvalidPagination);
        }

        if !self
            .query
            .as_ref()
            .is_some_and(|bounds| bounds.from == Some(query.from) && bounds.to == Some(query.to))
            || self
                .history_limits
                .as_ref()
                .is_some_and(|limits| limits.applied_date_filter.is_some())
        {
            return Err(PageError::Incomplete);
        }

        Ok(has_more)
    }
}

#[derive(Deserialize)]
struct CatalogPage {
    pagination: CatalogPagination,
    window: CatalogWindow,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CatalogPagination {
    limit: NonZeroUsize,
    has_more: Option<bool>,
    cursor: String,
}

#[derive(Deserialize)]
struct CatalogWindow {
    from: Option<Timestamp>,
    to: Timestamp,
}

#[derive(Deserialize)]
struct Retrieval {
    completion: Completion,
    retryable: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Completion {
    Complete,
    Partial,
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Pagination {
    page: u16,
    limit: NonZeroUsize,
    has_more: Option<bool>,
}

#[derive(Deserialize)]
struct SearchBounds {
    from: Option<Timestamp>,
    to: Option<Timestamp>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HistoryLimits {
    applied_date_filter: Option<Value>,
}

// Messages omit the operation, which each caller names when it reports the error
#[derive(Debug, thiserror::Error)]
enum PageError {
    #[error("HTTP {status}")]
    Http {
        status: u16,
        retry_after: Option<Duration>,
    },
    #[error("transport failed")]
    Transport,
    #[error("request failed")]
    Request,
    #[error("response has invalid fields")]
    InvalidResponse,
    #[error("response has inconsistent pagination")]
    InvalidPagination,
    #[error("coverage is incomplete")]
    Incomplete,
    #[error("coverage is incomplete after retryable partial responses")]
    RetryablePartial { retry_after: Option<Duration> },
    #[error("retry failed: {0}")]
    Retry(RetryError),
}

impl PageError {
    fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Http {
                status: 408 | 429 | 500 | 502 | 503 | 504,
                ..
            } | Self::Transport
                | Self::RetryablePartial { .. }
        )
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Http { retry_after, .. } | Self::RetryablePartial { retry_after } => *retry_after,
            _ => None,
        }
    }

    fn into_search_error(self) -> anyhow::Error {
        if matches!(self, Self::Incomplete) {
            anyhow::anyhow!("GridNews search {self}. Narrow the requested time window")
        } else {
            anyhow::anyhow!("GridNews search {self}")
        }
    }
}

impl From<HttpClientError> for PageError {
    fn from(e: HttpClientError) -> Self {
        match e {
            HttpClientError::TransportError(_) | HttpClientError::TimeoutError(_) => {
                Self::Transport
            }
            _ => Self::Request,
        }
    }
}

fn search_endpoint(base_url: &str) -> anyhow::Result<Url> {
    let mut url = parse_origin(base_url, "https", "http").ok_or_else(|| {
        anyhow::anyhow!("GridNews base URL must be an HTTPS or numeric loopback HTTP origin")
    })?;

    url.set_path("/api/query/search");
    Ok(url)
}

fn retry_after_delay(value: Option<&str>, quota_reset: Option<&str>) -> Option<Duration> {
    if value.is_none() && quota_reset.is_none() {
        return None;
    }

    let now = Timestamp::try_from(wall_clock_now()).ok()?;
    let retry_after = value.and_then(|value| parse_retry_after(value, now));
    let until_reset = quota_reset
        .and_then(|value| value.parse().ok())
        .and_then(|seconds| Timestamp::from_second(seconds).ok())
        .map(|reset| reset.duration_since(now))
        .filter(|delay| !delay.is_negative())
        .map(SignedDuration::unsigned_abs);
    retry_after.max(until_reset)
}
