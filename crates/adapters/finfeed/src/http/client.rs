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

//! Authenticated GET transport with bounded local admission.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use jiff::Timestamp;
use nautilus_core::{string::secret::SecretString, time::wall_clock_now};
use nautilus_network::{
    ConnectionUrl,
    backoff::ExponentialBackoff,
    dst::time,
    http::{
        HttpClient, HttpRedirectPolicy, RETRY_AFTER, StatusCode, create_standard_nautilus_headers,
        parse_retry_after,
    },
    retry::{RetryConfig, RetryError, RetryManager},
};
use parking_lot::Mutex;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, Error as SerdeError},
};
use serde_json::{Map, Value};
use tokio_util::sync::CancellationToken;
use url::{Host, Url};
use ustr::Ustr;

use super::{
    error::Error,
    kalshi::{Event as KalshiEvent, EventResponse, Market as KalshiMarket, MarketResponse},
    models::{
        ActivityBatch, ActivityCurrent, Book, BookEvent, Exchange, Market, MarketsPage, Ohlcv,
        OhlcvPeriod, Quote, Trade,
    },
    query::{
        ActiveQuery, ActivityQuery, FlatFileOhlcvQuery, HOUR_SECONDS, HistoryQuery, ListingsQuery,
        OhlcvQuery, Pagination,
    },
};
use crate::common::credential::resolve_api_key;

const DURATION_MAX_MS: u64 = 86_400_000;

/// Versioned prediction-market endpoint.
pub const REST_URL: &str = "https://api.prediction-markets.finfeedapi.com/v1/";

/// Transport and local request limits for one client shared by its callers.
///
/// # Local Attempt Allowance
///
/// The allowance counts managed FinFeed `HttpClient` invocations, including retries, with no refunds.
/// The native transport can resend twice after remote HTTP/2 `REFUSED_STREAM` or
/// `GOAWAY(NO_ERROR)` errors without consuming allowance or pacing. These limits do not
/// establish billing, account-wide quota, or continuity guarantees.
/// Public Kalshi metadata requests share transport controls but do not consume the allowance.
///
/// # Timeouts and Retries
///
/// Request timeouts, pacing, retry deadlines, and maximum backoff are positive and limited
/// locally to one day. Both retry deadlines are required.
#[derive(Clone, Debug, Serialize, Deserialize, bon::Builder)]
#[builder(on(SecretString, into))]
#[serde(default, deny_unknown_fields)]
pub struct FinFeedHttpConfig {
    /// HTTPS endpoint including the version prefix, or HTTP for a direct canonical loopback IP.
    /// Debug output redacts the complete endpoint.
    #[builder(default = FinFeedHttpConfig::default().base_url)]
    pub base_url: SecretString,
    /// Explicit HTTP(S) proxy, with ambient proxies disabled.
    pub proxy_url: Option<SecretString>,
    /// Transport timeout for one request, in seconds.
    #[builder(default = FinFeedHttpConfig::default().timeout_secs)]
    pub timeout_secs: u64,
    /// Maximum managed requests in flight on this instance.
    #[builder(default = FinFeedHttpConfig::default().max_concurrent_requests)]
    pub max_concurrent_requests: usize,
    /// Lifetime FinFeed attempt allowance, including failed and canceled attempts after admission.
    #[builder(default = FinFeedHttpConfig::default().attempt_budget)]
    pub attempt_budget: u64,
    /// Minimum spacing between managed attempt starts, in milliseconds.
    #[builder(default = FinFeedHttpConfig::default().min_request_interval_ms)]
    pub min_request_interval_ms: u64,
    /// Retry policy with required per-operation and total elapsed deadlines, in milliseconds.
    /// Both include local admission waits; the total deadline also covers retries and backoff.
    /// Deadlines must be positive and at most one day. Python `None` retains defaults;
    /// a Rust `None` deadline fails client validation.
    /// Unspecified retry fields retain FinFeed defaults during deserialization.
    #[serde(deserialize_with = "deserialize_retry")]
    #[builder(default = FinFeedHttpConfig::default().retry)]
    pub retry: RetryConfig,
    /// Public Kalshi metadata endpoint override, including the API version prefix.
    /// Accepts HTTPS or loopback HTTP; `None` uses production. FinFeed credentials are never sent there.
    pub kalshi_metadata_url: Option<SecretString>,
}

impl Default for FinFeedHttpConfig {
    fn default() -> Self {
        Self {
            base_url: REST_URL.into(),
            proxy_url: None,
            timeout_secs: 300,
            max_concurrent_requests: 1,
            attempt_budget: 100,
            min_request_interval_ms: 10_000,
            retry: RetryConfig {
                jitter_ms: 0,
                operation_timeout_ms: Some(330_000),
                max_elapsed_ms: Some(600_000),
                ..RetryConfig::default()
            },
            kalshi_metadata_url: None,
        }
    }
}

/// Authenticated read-only client returning provider models with exact decimal values.
///
/// Construction resolves credentials without sending requests. Callers share pacing,
/// concurrency, retries, and a finite attempt allowance. Requests preserve provider response
/// order and values without native instrument mapping or automatic historical continuation.
#[derive(Debug)]
pub struct FinFeedHttpClient {
    client: HttpClient,
    base_url: ConnectionUrl,
    api_key: SecretString,
    concurrency: tokio::sync::Semaphore,
    schedule: Arc<Mutex<RequestSchedule>>,
    interval: Duration,
    attempts_remaining: AtomicU64,
    retry: RetryManager<Error>,
    cancellation: CancellationToken,
    kalshi_base_url: ConnectionUrl,
}

impl FinFeedHttpClient {
    /// Constructs transport and resolves credentials once.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials, endpoint, proxy, or bounded controls are invalid,
    /// or transport construction fails.
    pub fn new(api_key: Option<SecretString>, config: FinFeedHttpConfig) -> Result<Self, Error> {
        let api_key = resolve_api_key(api_key)?;
        let base_url = endpoint_url(&config.base_url, &api_key)?;
        if base_url.scheme() == "http"
            && (config.proxy_url.is_some()
                || !is_canonical_loopback(config.base_url.expose_secret(), &base_url))
        {
            return Err(Error::Validation(
                "base URL must use HTTPS unless connecting directly to a canonical loopback IP"
                    .into(),
            ));
        }

        if let Some(proxy) = &config.proxy_url {
            let proxy = Url::parse(proxy.expose_secret())
                .map_err(|_| Error::Validation("invalid proxy URL".into()))?;

            if !matches!(proxy.scheme(), "http" | "https")
                || proxy.host_str().is_none()
                || proxy.query().is_some()
                || proxy.fragment().is_some()
                || proxy.path() != "/"
            {
                return Err(Error::Validation(
                    "proxy must be HTTP(S) without path, query, or fragment".into(),
                ));
            }
        }

        validate_controls(&config)?;

        let kalshi_endpoint = config.kalshi_metadata_url.as_ref().map_or(
            "https://external-api.kalshi.com/trade-api/v2/",
            SecretString::expose_secret,
        );
        let kalshi_endpoint = SecretString::from(kalshi_endpoint);

        let kalshi_base_url = endpoint_url(&kalshi_endpoint, &api_key).map_err(|_| {
            Error::Validation("invalid public Kalshi metadata configuration".into())
        })?;

        let client = HttpClient::builder()
            .headers(create_standard_nautilus_headers().into_iter().collect())
            .timeout_secs(config.timeout_secs)
            .redact_url(true)
            .redirect_policy(HttpRedirectPolicy::Reject)
            .use_system_proxy(false)
            .maybe_proxy_url(
                config
                    .proxy_url
                    .as_ref()
                    .map(|url| url.expose_secret().to_owned()),
            )
            .build()?;
        Ok(Self {
            client,
            base_url: base_url.as_str().into(),
            api_key,
            concurrency: tokio::sync::Semaphore::new(config.max_concurrent_requests),
            schedule: Arc::default(),
            interval: Duration::from_millis(config.min_request_interval_ms),
            attempts_remaining: AtomicU64::new(config.attempt_budget),
            retry: RetryManager::new(config.retry),
            cancellation: CancellationToken::new(),
            kalshi_base_url: kalshi_base_url.as_str().into(),
        })
    }

    pub(crate) fn new_generation(&self, config: FinFeedHttpConfig) -> Result<Self, Error> {
        let mut client = Self::new(Some(self.api_key.clone()), config)?;
        client.schedule = Arc::clone(&self.schedule);
        Ok(client)
    }

    /// Permanently cancels pending and future requests, including local admission and retry waits.
    ///
    /// Construct a new client to make further requests.
    pub fn cancel(&self) {
        let _schedule = self.schedule.lock();
        self.cancellation.cancel();
    }

    pub(crate) fn api_key(&self) -> SecretString {
        self.api_key.clone()
    }

    /// Returns the remaining local managed attempt allowance.
    #[must_use]
    pub fn attempts_remaining(&self) -> u64 {
        self.attempts_remaining.load(Ordering::Relaxed)
    }

    /// Retrieves supported exchanges.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Admission, transport, HTTP status, or response decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    pub async fn get_exchanges(&self) -> Result<Vec<Exchange>, Error> {
        self.get(&["exchanges"], &()).await
    }

    /// Retrieves one exchange.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    pub async fn get_exchange(&self, exchange_id: &str) -> Result<Exchange, Error> {
        self.get(&["exchanges", exchange_id], &()).await
    }

    /// Retrieves one cursor listing page.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - A response exceeds the requested record limit.
    pub async fn get_listings(
        &self,
        exchange_id: &str,
        query: &ListingsQuery,
    ) -> Result<MarketsPage, Error> {
        query.validate()?;
        let page: MarketsPage = self
            .get(&["markets", exchange_id, "history"], query)
            .await?;
        check_page(page.data.as_ref().map_or(0, Vec::len), query.limit)?;
        Ok(page)
    }

    /// Retrieves one page of active IDs; absence alone does not establish resolution.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - A response exceeds the requested record limit.
    pub async fn get_active(
        &self,
        exchange_id: &str,
        query: &ActiveQuery,
    ) -> Result<Vec<Ustr>, Error> {
        query.validate()?;
        let ids: Vec<Ustr> = self.get(&["markets", exchange_id, "active"], query).await?;
        check_page(ids.len(), query.limit)?;
        Ok(ids)
    }

    /// Retrieves an outcome definition without native instrument mapping.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    pub async fn get_market(&self, exchange_id: &str, market_id: &str) -> Result<Market, Error> {
        self.get(&["markets", exchange_id, market_id], &()).await
    }

    /// Retrieves the latest trade and quote independently.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    pub async fn get_current(
        &self,
        exchange_id: &str,
        market_id: &str,
    ) -> Result<ActivityCurrent, Error> {
        self.get(&["activity", exchange_id, market_id, "current"], &())
            .await
    }

    /// Retrieves bounded activity with no continuation or continuity guarantee.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - A response exceeds the requested record limit.
    pub async fn get_latest(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &ActivityQuery,
    ) -> Result<ActivityBatch, Error> {
        query.validate()?;
        let batch: ActivityBatch = self
            .get(&["activity", exchange_id, market_id, "latest"], query)
            .await?;
        check_page(batch.trades.as_ref().map_or(0, Vec::len), query.limit)?;
        check_page(batch.quotes.as_ref().map_or(0, Vec::len), query.limit)?;
        Ok(batch)
    }

    /// Retrieves one page of raw trade history in storage order.
    ///
    /// The final UTC hour in the page can take the row count above the query threshold.
    /// The data loader follows continuation headers. The raw result contains only rows.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - The response has an invalid continuation header.
    pub async fn get_trades_history(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &HistoryQuery,
    ) -> Result<Vec<Trade>, Error> {
        self.get_trades_history_page(exchange_id, market_id, query)
            .await
            .map(|page| page.records)
    }

    pub(crate) async fn get_trades_history_page(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &HistoryQuery,
    ) -> Result<HistoryPage<Trade>, Error> {
        self.get_history_page(
            &["activity", exchange_id, market_id, "history", "trades"],
            query,
        )
        .await
    }

    /// Retrieves one page of raw quote history in storage order.
    ///
    /// The final UTC hour in the page can take the row count above the query threshold.
    /// The data loader follows continuation headers. The raw result contains only rows.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - The response has an invalid continuation header.
    pub async fn get_quotes_history(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &HistoryQuery,
    ) -> Result<Vec<Quote>, Error> {
        self.get_quotes_history_page(exchange_id, market_id, query)
            .await
            .map(|page| page.records)
    }

    pub(crate) async fn get_quotes_history_page(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &HistoryQuery,
    ) -> Result<HistoryPage<Quote>, Error> {
        self.get_history_page(
            &["activity", exchange_id, market_id, "history", "quotes"],
            query,
        )
        .await
    }

    /// Retrieves a current book snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    pub async fn get_book(&self, exchange_id: &str, market_id: &str) -> Result<Book, Error> {
        self.get(&["orderbook", exchange_id, market_id, "current"], &())
            .await
    }

    /// Retrieves one page of raw book history in storage order.
    ///
    /// The final UTC hour in the page can take the row count above the query threshold.
    /// The raw result preserves numeric actions and contains only rows. The data loader follows
    /// continuation headers and replays events.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - The response has an invalid continuation header.
    pub async fn get_book_history(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &HistoryQuery,
    ) -> Result<Vec<BookEvent>, Error> {
        self.get_book_history_page(exchange_id, market_id, query)
            .await
            .map(|page| page.records)
    }

    pub(crate) async fn get_book_history_page(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &HistoryQuery,
    ) -> Result<HistoryPage<BookEvent>, Error> {
        self.get_history_page(&["orderbook", exchange_id, market_id, "history"], query)
            .await
    }

    /// Retrieves supported OHLCV periods.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    pub async fn get_periods(&self) -> Result<Vec<OhlcvPeriod>, Error> {
        self.get(&["ohlcv", "periods"], &()).await
    }

    /// Retrieves one historical market OHLCV response without completeness or short-window
    /// guarantees.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - A response exceeds the requested record limit.
    pub async fn get_ohlcv_history(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &OhlcvQuery,
    ) -> Result<Vec<Ohlcv>, Error> {
        query.validate(false)?;
        let records: Vec<Ohlcv> = self
            .get(&["ohlcv", exchange_id, market_id, "history"], query)
            .await?;
        check_page(records.len(), query.limit)?;
        Ok(records)
    }

    /// Retrieves OHLCV from the provider's flat-file activity source.
    ///
    /// The provider describes this source as trade-generated. Returns one response without filtering,
    /// pagination, or fallback to DB-backed OHLCV. A saturated response may be truncated; no
    /// continuation or bound inclusion is inferred. Short or empty responses do not establish
    /// source coverage or completeness.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - A response exceeds the requested record limit.
    pub async fn get_ohlcv_flat_file_history(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &FlatFileOhlcvQuery,
    ) -> Result<Vec<Ohlcv>, Error> {
        query.validate()?;
        let records: Vec<Ohlcv> = self
            .get(
                &["activity", exchange_id, market_id, "history", "ohlcv"],
                query,
            )
            .await?;
        check_page(records.len(), query.history.limit)?;
        Ok(records)
    }

    /// Retrieves one exchange-wide OHLCV response with market identifiers retained.
    ///
    /// Both time bounds are required, at most 24 hours apart, with a limit in `[1, 10000]`.
    /// Returns every response row in provider order, without time filtering or native mapping.
    /// Callers partition longer windows explicitly; saturation may truncate markets at the
    /// same timestamp, so advancing by the last timestamp cannot establish completeness.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - A response exceeds the requested row limit.
    pub async fn get_ohlcv_exchange_history(
        &self,
        exchange_id: &str,
        query: &OhlcvQuery,
    ) -> Result<Vec<Ohlcv>, Error> {
        query.validate_exchange()?;
        let records: Vec<Ohlcv> = self.get(&["ohlcv", exchange_id, "history"], query).await?;
        check_page(records.len(), query.limit)?;
        Ok(records)
    }

    /// Retrieves the newest market OHLCV bars without time bounds.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Request validation, transport, HTTP status, or decoding fails.
    /// - The local allowance is exhausted, a deadline expires, or the request is canceled.
    /// - A response exceeds the requested record limit.
    pub async fn get_ohlcv_latest(
        &self,
        exchange_id: &str,
        market_id: &str,
        query: &OhlcvQuery,
    ) -> Result<Vec<Ohlcv>, Error> {
        query.validate(true)?;
        let records: Vec<Ohlcv> = self
            .get(&["ohlcv", exchange_id, market_id, "latest"], query)
            .await?;
        check_page(records.len(), query.limit)?;
        Ok(records)
    }

    /// Collects listings until a null or omitted cursor, rejecting cycles and exceeded traversal
    /// bounds.
    ///
    /// # Errors
    ///
    /// Returns an error if a page fails, a cursor is empty or repeats, or a pagination bound
    /// is exceeded.
    pub async fn get_listings_all(
        &self,
        exchange_id: &str,
        query: &ListingsQuery,
        bounds: Pagination,
    ) -> Result<Vec<Market>, Error> {
        query.validate()?;
        bounds.validate()?;
        let mut query = query.clone();
        let mut cursors = HashSet::new();
        if let Some(cursor) = &query.cursor {
            cursors.insert(cursor.clone());
        }

        let mut records = Vec::new();

        for _ in 0..bounds.max_pages {
            let page = self.get_listings(exchange_id, &query).await?;
            let data = page.data.unwrap_or_default();
            if data.len() > bounds.max_records.saturating_sub(records.len()) {
                return Err(Error::Response("listing record bound exceeded"));
            }

            records.extend(data);
            match page.next_cursor {
                None => return Ok(records),
                Some(cursor) if cursor.is_empty() || !cursors.insert(cursor.clone()) => {
                    return Err(Error::Response("listing cursor is empty or repeated"));
                }
                Some(cursor) => query.cursor = Some(cursor),
            }
        }

        Err(Error::Response("listing page bound exceeded"))
    }

    /// Collects active IDs until an empty page, rejecting duplicate IDs and exceeded bounds.
    ///
    /// A short page alone does not establish exhaustion. Results are observations of a changing
    /// catalog, not a consistent snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if a page fails, an ID is empty or repeats, or a pagination bound
    /// is exceeded.
    pub async fn get_active_all(
        &self,
        exchange_id: &str,
        query: &ActiveQuery,
        bounds: Pagination,
    ) -> Result<Vec<Ustr>, Error> {
        query.validate()?;
        bounds.validate()?;
        let mut query = query.clone();
        let mut seen = HashSet::new();
        let mut ids = Vec::new();

        for _ in 0..bounds.max_pages {
            let page = self.get_active(exchange_id, &query).await?;
            if page.is_empty() {
                return Ok(ids);
            }

            if page.len() > bounds.max_records.saturating_sub(ids.len()) {
                return Err(Error::Response("active ID record bound exceeded"));
            }

            for id in page {
                if id.is_empty() || !seen.insert(id) {
                    return Err(Error::Response("active ID is empty or repeated"));
                }

                ids.push(id);
            }

            query.page = query
                .page
                .checked_add(1)
                .filter(|page| i32::try_from(*page).is_ok())
                .ok_or(Error::Response("active page overflow"))?;
        }

        Err(Error::Response("active page bound exceeded"))
    }

    pub(crate) async fn kalshi_metadata(
        &self,
        ticker: &str,
        event_ticker: &str,
    ) -> Result<(KalshiMarket, KalshiEvent), Error> {
        let market = match self
            .get_from::<MarketResponse, _>(&["markets", ticker], &(), false)
            .await
        {
            Err(Error::Http { status: 404, .. }) => {
                self.get_from(&["historical", "markets", ticker], &(), false)
                    .await
            }
            result => result,
        }
        .map_err(|_| Error::KalshiMetadata)?;

        let event: EventResponse = self
            .get_from(&["events", event_ticker], &(), false)
            .await
            .map_err(|_| Error::KalshiMetadata)?;
        Ok((market.market, event.event))
    }

    async fn get_history_page<T: DeserializeOwned>(
        &self,
        path: &[&str],
        query: &HistoryQuery,
    ) -> Result<HistoryPage<T>, Error> {
        query.validate()?;
        let (records, next) = self.get_with_cursor(path, query, true).await?;
        Ok(HistoryPage {
            records,
            next: next?,
        })
    }

    async fn get<T: DeserializeOwned, Q: Serialize>(
        &self,
        path: &[&str],
        query: &Q,
    ) -> Result<T, Error> {
        self.get_from(path, query, true).await
    }

    async fn get_from<T: DeserializeOwned, Q: Serialize>(
        &self,
        path: &[&str],
        query: &Q,
        finfeed: bool,
    ) -> Result<T, Error> {
        self.get_with_cursor(path, query, finfeed)
            .await
            .map(|(records, _)| records)
    }

    async fn get_with_cursor<T: DeserializeOwned, Q: Serialize>(
        &self,
        path: &[&str],
        query: &Q,
        finfeed: bool,
    ) -> Result<(T, Result<Option<Timestamp>, Error>), Error> {
        if path
            .iter()
            .any(|part| part.trim().is_empty() || matches!(*part, "." | ".."))
        {
            return Err(Error::Validation(
                "path identifiers must not be empty or dot segments".into(),
            ));
        }

        let base_url = if finfeed {
            &self.base_url
        } else {
            &self.kalshi_base_url
        };

        let mut url = Url::parse(base_url.expose())
            .map_err(|_| Error::Validation("invalid base URL".into()))?;
        url.path_segments_mut()
            .map_err(|()| Error::Validation("invalid base URL path".into()))?
            .pop_if_empty()
            .extend(path);
        let attempt_retry_after = Mutex::new(None);
        self.retry
            .invocation(
                if finfeed {
                    "FinFeed GET"
                } else {
                    "Public Kalshi metadata GET"
                },
                || async {
                    *attempt_retry_after.lock() = None;
                    let queued = log::log_enabled!(log::Level::Debug).then(time::Instant::now);
                    let _permit = self.admit(finfeed).await?;
                    let mut headers = HashMap::from([("Accept".into(), "application/json".into())]);
                    if finfeed {
                        headers.insert(
                            "Authorization".into(),
                            self.api_key.expose_secret().to_owned(),
                        );
                        headers.insert("X-Referrer".into(), "nautilus".into());
                    }

                    let started = queued.map(|_| time::Instant::now());
                    let mut status = None;
                    let mut retry_after = None;
                    let mut cursor = Ok(None);

                    let request = self.client.get_with_params_on_headers(url.as_str(), query, Some(headers), |code, headers| {
                        status = Some(code.as_u16());
                        cursor = parse_history_cursor(
                            headers.get_all("x-next-time-start").iter().map(|value| value.to_str().ok()),
                        );
                        retry_after = headers
                            .get(RETRY_AFTER)
                            .and_then(|value| value.to_str().ok())
                            .and_then(parse_rest_retry_after);
                        *attempt_retry_after.lock() = self.observe_retry_after(finfeed, code, retry_after);
                    });

                    let response = request.await;
                    let elapsed = started.map(|started| started.elapsed());
                    if let (Some(queued), Some(started), Some(elapsed)) = (queued, started, elapsed) {
                        log::debug!(
                            "GET provider={} endpoint={} admission_wait_ms={} http_elapsed_ms={} status={status:?} attempts_remaining={}",
                            if finfeed { "FinFeed" } else { "Kalshi" },
                            endpoint_name(path),
                            started.duration_since(queued).as_millis(),
                            elapsed.as_millis(),
                            self.attempts_remaining(),
                        );
                    }

                    let response = response?;
                    if !response.status.is_success() {
                        return Err(Error::Http {
                            status: response.status.as_u16(),
                            retry_after_secs: retry_after.map(retry_after_seconds),
                        });
                    }

                    let records = serde_json::from_slice(&response.body)?;
                    Ok((records, cursor))
                },
                Error::is_retryable,
                Error::Retry,
            )
            .retry_delay(&|_| {
                attempt_retry_after
                    .lock()
                    .map(|(observed, delay)| delay.saturating_sub(observed.elapsed()))
            })
            .cancellation_token(&self.cancellation)
            .execute()
            .await
    }

    async fn admit(&self, finfeed: bool) -> Result<tokio::sync::SemaphorePermit<'_>, Error> {
        loop {
            if finfeed && self.attempts_remaining() == 0 {
                return Err(Error::AttemptBudget);
            }

            let deadline = self.schedule.lock().not_before(finfeed);
            let now = time::Instant::now();

            if let Some(deadline) = deadline.filter(|deadline| *deadline > now) {
                // Keep distant provider deadlines out of the timer's registration arithmetic
                time::sleep_until(deadline.min(now + Duration::from_secs(60))).await;
                continue;
            }

            let permit = self
                .concurrency
                .acquire()
                .await
                .map_err(|_| Error::Response("admission closed"))?;
            let mut schedule = self.schedule.lock();
            let now = time::Instant::now();

            if schedule
                .not_before(finfeed)
                .is_some_and(|deadline| deadline > now)
            {
                continue;
            }

            if self.cancellation.is_cancelled() {
                return Err(Error::Retry(RetryError::Canceled));
            }

            if finfeed {
                self.attempts_remaining
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |remaining| {
                        remaining.checked_sub(1)
                    })
                    .map_err(|_| Error::AttemptBudget)?;
            }

            schedule.next_request = Some(now + self.interval);
            return Ok(permit);
        }
    }

    fn observe_retry_after(
        &self,
        finfeed: bool,
        status: StatusCode,
        retry_after: Option<Duration>,
    ) -> Option<(time::Instant, Duration)> {
        if !Error::is_retryable_status(status.as_u16()) {
            return None;
        }

        let observed = time::Instant::now();
        if finfeed {
            if let Some(deadline) = retry_after.and_then(|delay| observed.checked_add(delay)) {
                let mut schedule = self.schedule.lock();
                schedule.cooldown = schedule.cooldown.max(Some(deadline));
            }

            if status == StatusCode::TOO_MANY_REQUESTS || retry_after.is_some() {
                let retry_after_secs = retry_after.map(retry_after_seconds);
                log::warn!(
                    "FinFeed received HTTP {status}, retry_after_secs={retry_after_secs:?}",
                    status = status.as_u16()
                );
            }
        }

        retry_after.map(|delay| (observed, delay))
    }
}

#[derive(Debug)]
pub(crate) struct HistoryPage<T> {
    pub(crate) records: Vec<T>,
    pub(crate) next: Option<Timestamp>,
}

fn parse_history_cursor<'a>(
    mut values: impl Iterator<Item = Option<&'a str>>,
) -> Result<Option<Timestamp>, Error> {
    let Some(value) = values.next() else {
        return Ok(None);
    };

    let next = value
        .and_then(|value| value.parse().ok())
        .filter(|next: &Timestamp| {
            values.next().is_none()
                && next.as_second() % HOUR_SECONDS == 0
                && next.subsec_nanosecond() == 0
        })
        .ok_or(Error::Response("invalid X-Next-Time-Start header"))?;

    Ok(Some(next))
}

#[derive(Debug, Default)]
struct RequestSchedule {
    next_request: Option<time::Instant>,
    cooldown: Option<time::Instant>,
}

impl RequestSchedule {
    fn not_before(&self, finfeed: bool) -> Option<time::Instant> {
        if finfeed {
            self.next_request.max(self.cooldown)
        } else {
            self.next_request
        }
    }
}

fn parse_rest_retry_after(value: &str) -> Option<Duration> {
    let now = Timestamp::try_from(wall_clock_now()).ok()?;
    parse_retry_after(value, now)
}

fn retry_after_seconds(delay: Duration) -> u64 {
    delay
        .as_secs()
        .saturating_add(u64::from(delay.subsec_nanos() != 0))
}

fn endpoint_name(path: &[&str]) -> &'static str {
    match path {
        ["exchanges", ..] => "exchanges",
        ["markets", _, "active"] => "active",
        ["markets", _, "history"] => "listings",
        ["markets", ..] => "market",
        ["events", ..] => "event",
        ["historical", "markets", _] => "historical-market",
        ["activity", _, _, "history", "quotes"] => "quote-history",
        ["activity", _, _, "history", "trades"] => "trade-history",
        ["activity", _, _, "history", "ohlcv"] => "flat-file-ohlcv",
        ["activity", _, _, "current"] => "current-activity",
        ["activity", ..] => "latest-activity",
        ["orderbook", _, _, "history"] => "book-history",
        ["orderbook", ..] => "current-book",
        ["ohlcv", "periods"] => "ohlcv-periods",
        ["ohlcv", _, "history"] => "exchange-ohlcv",
        ["ohlcv", _, _, "history"] => "market-ohlcv",
        ["ohlcv", ..] => "latest-ohlcv",
        _ => "unknown",
    }
}

fn endpoint_url(endpoint: &SecretString, api_key: &SecretString) -> Result<Url, Error> {
    let mut base_url = Url::parse(endpoint.expose_secret())
        .map_err(|_| Error::Validation("invalid base URL".into()))?;

    let loopback = base_url.host_str().is_some_and(|host| {
        host == "localhost"
            || host
                .trim_matches(['[', ']'])
                .parse::<std::net::IpAddr>()
                .is_ok_and(|ip| ip.is_loopback())
    });

    if !(base_url.scheme() == "https" || (base_url.scheme() == "http" && loopback))
        || base_url.host_str().is_none()
        || !base_url.username().is_empty()
        || base_url.password().is_some()
        || base_url.query().is_some()
        || base_url.fragment().is_some()
        || endpoint.expose_secret().contains(api_key.expose_secret())
    {
        return Err(Error::Validation(
            "base URL must be HTTPS or loopback HTTP without credentials, query, or fragment"
                .into(),
        ));
    }

    if !base_url.path().ends_with('/') {
        base_url.set_path(&format!("{}/", base_url.path()));
    }

    Ok(base_url)
}

pub(crate) fn is_canonical_loopback(endpoint: &str, url: &Url) -> bool {
    let loopback = match url.host() {
        Some(Host::Ipv4(ip)) => ip.is_loopback(),
        Some(Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };

    let Some((scheme, rest)) = endpoint.split_once("://") else {
        return false;
    };

    let authority = rest.split('/').next().unwrap_or_default();
    loopback
        && scheme.eq_ignore_ascii_case(url.scheme())
        && url.host_str().is_some_and(|host| {
            authority == host
                || authority
                    .rsplit_once(':')
                    .is_some_and(|(raw_host, port)| raw_host == host && port.parse::<u16>().is_ok())
        })
}

fn deserialize_retry<'de, D>(deserializer: D) -> Result<RetryConfig, D::Error>
where
    D: Deserializer<'de>,
{
    let overrides = Map::<String, Value>::deserialize(deserializer)?;
    let value =
        serde_json::to_value(FinFeedHttpConfig::default().retry).map_err(SerdeError::custom)?;
    let mut defaults = Map::deserialize(value).map_err(SerdeError::custom)?;
    defaults.extend(overrides);
    RetryConfig::deserialize(Value::Object(defaults)).map_err(SerdeError::custom)
}

fn validate_controls(config: &FinFeedHttpConfig) -> Result<(), Error> {
    let invalid_control = [
        (
            "http_timeout_secs (http.timeout_secs)",
            config.timeout_secs == 0 || config.timeout_secs > DURATION_MAX_MS / 1_000,
        ),
        (
            "max_concurrent_requests",
            config.max_concurrent_requests == 0
                || config.max_concurrent_requests > tokio::sync::Semaphore::MAX_PERMITS,
        ),
        ("attempt_budget", config.attempt_budget == 0),
        (
            "min_request_interval_ms",
            config.min_request_interval_ms == 0 || config.min_request_interval_ms > DURATION_MAX_MS,
        ),
        (
            "retry_max_elapsed_ms (http.retry.max_elapsed_ms)",
            config
                .retry
                .max_elapsed_ms
                .is_none_or(|ms| ms == 0 || ms > DURATION_MAX_MS),
        ),
        (
            "retry_operation_timeout_ms (http.retry.operation_timeout_ms)",
            config
                .retry
                .operation_timeout_ms
                .is_none_or(|ms| ms == 0 || ms > DURATION_MAX_MS),
        ),
        ("max_retries", config.retry.max_retries == u32::MAX),
        (
            "retry_delay_max_ms (http.retry.max_delay_ms)",
            config.retry.max_delay_ms > DURATION_MAX_MS,
        ),
    ]
    .into_iter()
    .find_map(|(field, invalid)| invalid.then_some(field));

    if let Some(field) = invalid_control {
        return Err(Error::Validation(format!(
            "request controls must be positive and bounded within one day: {field}"
        )));
    }

    ExponentialBackoff::new(
        Duration::from_millis(config.retry.initial_delay_ms),
        Duration::from_millis(config.retry.max_delay_ms),
        config.retry.backoff_factor,
        config.retry.jitter_ms,
        config.retry.immediate_first,
    )
    .map_err(|e| Error::Validation(format!("invalid retry backoff: {e}")))?;
    Ok(())
}

fn check_page(records: usize, limit: u32) -> Result<(), Error> {
    if records > limit as usize {
        return Err(Error::Response("response exceeds requested record limit"));
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use std::{future::poll_fn, task::Poll};

    use super::*;

    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    async fn waiting_for_finfeed_cooldown_leaves_transport_free_for_kalshi() {
        let client = FinFeedHttpClient::new(
            Some("test-api-key".into()),
            FinFeedHttpConfig {
                attempt_budget: 1,
                ..Default::default()
            },
        )
        .unwrap();

        client.observe_retry_after(
            true,
            StatusCode::TOO_MANY_REQUESTS,
            Some(Duration::from_secs(10)),
        );

        let finfeed = client.admit(true);
        tokio::pin!(finfeed);
        poll_fn(|cx| {
            assert!(finfeed.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        let kalshi = time::timeout(Duration::from_millis(100), client.admit(false))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(client.attempts_remaining(), 1);
        drop(kalshi);

        let _finfeed = finfeed.await.unwrap();
        assert_eq!(client.attempts_remaining(), 0);
    }

    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    async fn kalshi_retry_after_leaves_finfeed_admission_open() {
        let client =
            FinFeedHttpClient::new(Some("test-api-key".into()), FinFeedHttpConfig::default())
                .unwrap();
        let hint = Duration::from_secs(1);
        let retry = client.observe_retry_after(false, StatusCode::SERVICE_UNAVAILABLE, Some(hint));
        assert_eq!(retry.map(|(_, delay)| delay), Some(hint));

        let _finfeed = time::timeout(Duration::from_millis(100), client.admit(true))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(client.attempts_remaining(), 99);
    }

    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(
        not(all(feature = "simulation", madsim)),
        tokio::test(start_paused = true)
    )]
    async fn waiting_for_request_spacing_leaves_the_permit_and_budget_free() {
        let client = FinFeedHttpClient::new(
            Some("test-api-key".into()),
            FinFeedHttpConfig {
                attempt_budget: 2,
                ..Default::default()
            },
        )
        .unwrap();

        drop(client.admit(true).await.unwrap());

        let next = client.admit(true);
        tokio::pin!(next);
        poll_fn(|cx| {
            assert!(next.as_mut().poll(cx).is_pending());
            Poll::Ready(())
        })
        .await;

        assert_eq!(client.concurrency.available_permits(), 1);
        assert_eq!(client.attempts_remaining(), 1);
        let permit = next.await.unwrap();
        assert_eq!(client.concurrency.available_permits(), 0);
        assert_eq!(client.attempts_remaining(), 0);
        drop(permit);
    }
}
