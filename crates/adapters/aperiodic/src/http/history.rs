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

//! Aperiodic history listings and signed Parquet downloads.

use bytes::{Bytes, BytesMut};
use jiff::{Timestamp, civil::Date};
use nautilus_common::live::dst::time::{Duration, Instant};
use nautilus_core::{string::secret::SecretString, time::wall_clock_now};
use nautilus_network::{
    http::{
        HttpClient, HttpClientError, HttpRedirectPolicy, RETRY_AFTER,
        create_standard_nautilus_headers, parse_retry_after,
    },
    retry::{RetryConfig, RetryError, RetryManager},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, value::RawValue};
use url::{Origin, Url};

use crate::{
    common::series::AperiodicSeries,
    config::{API_KEY_HEADER, REST_URL, is_loopback},
};

const HTTP_TIMEOUT_SECS: u64 = 10;
const MAX_LISTING_BYTES: usize = 1024 * 1024;
const MAX_OBJECT_BYTES: usize = 16 * 1024 * 1024;

pub(crate) struct HistoryHttp {
    base: Url,
    listing: HttpClient,
    objects: HttpClient,
    object_urls: ObjectUrlPolicy,
    retry: RetryManager<HistoryHttpError>,
}

impl HistoryHttp {
    pub(crate) fn new(base: &str, api_key: &SecretString) -> anyhow::Result<Self> {
        let base = parse_url(base)?;
        anyhow::ensure!(base.query().is_none(), "Invalid Aperiodic REST base URL");
        let secure = base.scheme() == "https";
        let loopback = is_loopback(&base);
        anyhow::ensure!(
            secure || loopback,
            "Aperiodic REST requires HTTPS for remote endpoints",
        );
        let object_urls = ObjectUrlPolicy::for_base(&base);

        let mut headers = create_standard_nautilus_headers();
        headers.push((
            API_KEY_HEADER.to_string(),
            api_key.expose_secret().to_string(),
        ));
        Ok(Self {
            base,
            listing: HttpClient::builder()
                .headers(headers.into_iter().collect())
                .use_system_proxy(!loopback)
                .timeout_secs(HTTP_TIMEOUT_SECS)
                .redirect_policy(HttpRedirectPolicy::Reject)
                .redact_url(true)
                .max_response_bytes(MAX_LISTING_BYTES)
                .build()?,
            objects: HttpClient::builder()
                .headers(create_standard_nautilus_headers().into_iter().collect())
                .use_system_proxy(!loopback)
                .timeout_secs(HTTP_TIMEOUT_SECS)
                .redirect_policy(HttpRedirectPolicy::Reject)
                .redact_url(true)
                .build()?,
            object_urls,
            retry: RetryManager::new(RetryConfig {
                max_retries: 2,
                initial_delay_ms: 250,
                max_delay_ms: 1_000,
                jitter_ms: 0,
                operation_timeout_ms: None,
                ..RetryConfig::default()
            }),
        })
    }

    pub(crate) async fn list_series(
        &self,
        series: &AperiodicSeries,
        (start_date, end_date): (Date, Date),
        describe: bool,
        deadline: Instant,
    ) -> anyhow::Result<Listing> {
        let query = ListingQuery {
            exchange: series.exchange,
            symbol: &series.symbol,
            interval: series.interval.as_str(),
            timestamp: series.clock.as_str(),
            start_date,
            end_date,
            describe: describe.then_some(true),
        };

        self.get_response(&format!("data/{}", series.dataset.name()), &query, deadline)
            .await
    }

    pub(crate) async fn catalog(&self, deadline: Instant) -> anyhow::Result<Value> {
        self.get_response("metadata/catalog", &[("", ""); 0], deadline)
            .await
    }

    pub(crate) async fn symbols(&self, exchange: &str, deadline: Instant) -> anyhow::Result<Value> {
        self.get_response("metadata/symbols", &[("exchange", exchange)], deadline)
            .await
    }

    async fn get_response<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        query: &impl Serialize,
        deadline: Instant,
    ) -> anyhow::Result<T> {
        let url = format!("{}/{endpoint}", self.base.as_str().trim_end_matches('/'));
        let body = self
            .retry
            .invocation(
                "Aperiodic REST request",
                || self.get_once(&url, query, deadline),
                |e: &HistoryHttpError| e.is_retryable(deadline),
                HistoryHttpError::Retry,
            )
            .retry_delay(&HistoryHttpError::retry_delay)
            .execute()
            .await?;

        // Serde errors can echo a signed URL from a malformed listing
        serde_json::from_slice(&body)
            .map_err(|_| anyhow::anyhow!("Invalid Aperiodic REST response"))
    }

    pub(crate) async fn download(
        &self,
        file: &ListedFile,
        expires_at: Timestamp,
        deadline: Instant,
    ) -> Result<Bytes, HistoryHttpError> {
        let url = self.object_urls.parse(file.url.expose_secret())?;
        self.retry
            .invocation(
                "Aperiodic history download",
                || self.download_once(&url, expires_at, deadline),
                |e: &HistoryHttpError| e.is_retryable(deadline),
                HistoryHttpError::Retry,
            )
            .retry_delay(&HistoryHttpError::retry_delay)
            .execute()
            .await
    }

    async fn get_once(
        &self,
        url: &str,
        query: &impl Serialize,
        deadline: Instant,
    ) -> Result<Bytes, HistoryHttpError> {
        check_deadline(deadline)?;
        let mut failure = None;
        let response = self
            .listing
            .get_with_params_on_headers(url, query, None, |status, headers| {
                failure = match status.as_u16() {
                    200 => None,
                    403 => Some(HistoryHttpError::PlanDenied),
                    status => Some(HistoryHttpError::Status {
                        status,
                        retry_after: headers
                            .get(RETRY_AFTER.as_str())
                            .and_then(|v| retry_after(v.to_str().ok()?)),
                    }),
                };
            })
            .await;

        if let Some(failure) = failure {
            return Err(failure);
        }

        Ok(response.map_err(HistoryHttpError::from)?.body)
    }

    async fn download_once(
        &self,
        url: &Url,
        expires_at: Timestamp,
        deadline: Instant,
    ) -> Result<Bytes, HistoryHttpError> {
        check_deadline(deadline)?;

        if listing_expired(expires_at) {
            return Err(HistoryHttpError::Expired);
        }

        let mut response = self
            .objects
            .get_stream(url.to_string())
            .await
            .map_err(HistoryHttpError::from)?;

        let status = response.status().as_u16();
        if status == 403 && listing_expired(expires_at) {
            return Err(HistoryHttpError::Expired);
        }

        if status != 200 {
            return Err(HistoryHttpError::Status {
                status,
                retry_after: response
                    .headers()
                    .get(RETRY_AFTER.as_str())
                    .and_then(|v| retry_after(v.to_str().ok()?)),
            });
        }

        let mut body = BytesMut::new();
        while let Some(chunk) = response.chunk().await.map_err(HistoryHttpError::from)? {
            if chunk.len() > MAX_OBJECT_BYTES - body.len() {
                return Err(HistoryHttpError::TooLarge);
            }

            body.extend_from_slice(&chunk);
        }

        Ok(body.freeze())
    }
}

enum ObjectUrlPolicy {
    Official,
    Origin(Origin),
    Loopback(String),
}

impl ObjectUrlPolicy {
    fn for_base(base: &Url) -> Self {
        if is_loopback(base) {
            return Self::Loopback(
                base.host_str()
                    .expect("loopback URL has a host")
                    .to_string(),
            );
        }

        let production = Url::parse(REST_URL).expect("valid Aperiodic REST URL");
        if base.origin() == production.origin() {
            Self::Official
        } else {
            Self::Origin(base.origin())
        }
    }

    fn parse(&self, value: &str) -> Result<Url, HistoryHttpError> {
        let url = parse_url(value)?;

        let permitted = match self {
            Self::Official => {
                url.scheme() == "https"
                    && url.port_or_known_default() == Some(443)
                    && url.host_str().is_some_and(|host| {
                        host.strip_suffix(".aperiodic.io")
                            .is_some_and(|prefix| !prefix.is_empty())
                    })
            }
            Self::Origin(origin) => url.origin() == *origin,
            Self::Loopback(host) => is_loopback(&url) && url.host_str() == Some(host),
        };

        if !permitted {
            return Err(HistoryHttpError::InvalidUrl);
        }

        Ok(url)
    }
}

#[derive(Serialize)]
struct ListingQuery<'a> {
    exchange: &'a str,
    symbol: &'a str,
    interval: &'static str,
    timestamp: &'static str,
    start_date: Date,
    end_date: Date,
    #[serde(skip_serializing_if = "Option::is_none")]
    describe: Option<bool>,
}

#[derive(Deserialize)]
pub(crate) struct Listing {
    pub files: Vec<ListedFile>,
    pub expires_at: Timestamp,
    pub row_count: Option<u64>,
    pub columns: Option<Box<RawValue>>,
    pub sample_format: Option<String>,
    pub sample: Option<Vec<Vec<Box<RawValue>>>>,
    pub sample_note: Option<String>,
    pub describe_note: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct ListedFile {
    pub year: i16,
    pub month: i8,
    pub day: Option<i8>,
    url: SecretString,
}

pub(crate) fn listing_expired(expires_at: Timestamp) -> bool {
    wall_clock_now() >= std::time::SystemTime::from(expires_at)
}

fn check_deadline(deadline: Instant) -> Result<(), HistoryHttpError> {
    if Instant::now() >= deadline {
        return Err(HistoryHttpError::Deadline);
    }

    Ok(())
}

fn parse_url(value: &str) -> Result<Url, HistoryHttpError> {
    let url = Url::parse(value).map_err(|_| HistoryHttpError::InvalidUrl)?;

    if !matches!(url.scheme(), "http" | "https")
        || !url.has_host()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(HistoryHttpError::InvalidUrl);
    }

    Ok(url)
}

fn retry_after(value: &str) -> Option<Duration> {
    parse_retry_after(value, wall_clock_now().try_into().ok()?)
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum HistoryHttpError {
    #[error("Aperiodic history returned HTTP {status}")]
    Status {
        status: u16,
        retry_after: Option<Duration>,
    },
    #[error(
        "Aperiodic history returned HTTP 403, the API key's plan may not include this dataset, symbol, interval, or date range"
    )]
    PlanDenied,
    #[error("Aperiodic history transport failed")]
    Transport,
    #[error("Aperiodic history HTTP request failed or redirect was rejected")]
    Request,
    #[error("Invalid Aperiodic history URL")]
    InvalidUrl,
    #[error("Aperiodic history response exceeds the byte limit")]
    TooLarge,
    #[error("Aperiodic history listing expired")]
    Expired,
    #[error("Aperiodic history deadline elapsed")]
    Deadline,
    #[error("Aperiodic history retry failed: {0}")]
    Retry(RetryError),
}

impl HistoryHttpError {
    fn is_retryable(&self, deadline: Instant) -> bool {
        match self {
            Self::Transport => true,
            Self::Status {
                status: 429 | 500 | 502 | 503 | 504,
                retry_after,
            } => retry_after
                .is_none_or(|delay| delay < deadline.saturating_duration_since(Instant::now())),
            _ => false,
        }
    }

    fn retry_delay(&self) -> Option<Duration> {
        match self {
            Self::Status { retry_after, .. } => *retry_after,
            _ => None,
        }
    }
}

impl From<HttpClientError> for HistoryHttpError {
    fn from(error: HttpClientError) -> Self {
        // Transport error text can come from the peer or contain signed request material
        match error {
            HttpClientError::TransportError(_) | HttpClientError::TimeoutError(_) => {
                Self::Transport
            }
            _ => Self::Request,
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::https("https://aperiodic.io/api/v1", None)]
    #[case::ipv4("http://127.0.0.1/api/v1", None)]
    #[case::ipv6("http://[::1]/api/v1", None)]
    #[case::localhost(
        "http://localhost/api/v1",
        Some("Aperiodic REST requires HTTPS for remote endpoints")
    )]
    #[case::remote_http(
        "http://example.invalid/private",
        Some("Aperiodic REST requires HTTPS for remote endpoints")
    )]
    #[case::loopback_lookalike(
        "http://localhost.example.invalid",
        Some("Aperiodic REST requires HTTPS for remote endpoints")
    )]
    #[case::query(
        "https://aperiodic.io/api/v1?token=redact",
        Some("Invalid Aperiodic REST base URL")
    )]
    fn test_authenticated_rest_url(#[case] url: &str, #[case] expected: Option<&str>) {
        let key = SecretString::from("synthetic-key");
        let error = HistoryHttp::new(url, &key).err().map(|e| e.to_string());

        assert_eq!(error.as_deref(), expected);
    }

    #[rstest]
    #[case::official_subdomain(
        REST_URL,
        "https://ohlcv.aperiodic.io/file.parquet?X-Amz-Signature=synthetic",
        true
    )]
    #[case::official_nested_subdomain(
        REST_URL,
        "https://archive.ohlcv.aperiodic.io/file.parquet",
        true
    )]
    #[case::official_apex(REST_URL, "https://aperiodic.io/file.parquet", false)]
    #[case::official_lookalike(
        REST_URL,
        "https://ohlcv.aperiodic.io.example.invalid/file.parquet",
        false
    )]
    #[case::official_plaintext(REST_URL, "http://ohlcv.aperiodic.io/file.parquet", false)]
    #[case::official_nonstandard_port(
        REST_URL,
        "https://ohlcv.aperiodic.io:444/file.parquet",
        false
    )]
    #[case::official_userinfo(
        REST_URL,
        "https://user:password@ohlcv.aperiodic.io/file.parquet",
        false
    )]
    #[case::official_fragment(REST_URL, "https://ohlcv.aperiodic.io/file.parquet#fragment", false)]
    #[case::official_loopback(REST_URL, "https://127.0.0.1/file.parquet", false)]
    #[case::official_private(REST_URL, "https://10.0.0.1/file.parquet", false)]
    #[case::official_link_local(REST_URL, "http://169.254.169.254/latest", false)]
    #[case::custom_same_origin(
        "https://history.example.invalid/api/v1",
        "https://history.example.invalid/file.parquet",
        true
    )]
    #[case::custom_same_nonstandard_origin(
        "https://history.example.invalid:8443/api/v1",
        "https://history.example.invalid:8443/file.parquet",
        true
    )]
    #[case::custom_different_port(
        "https://history.example.invalid:8443/api/v1",
        "https://history.example.invalid/file.parquet",
        false
    )]
    #[case::custom_aperiodic_sibling(
        "https://staging.aperiodic.io/api/v1",
        "https://ohlcv.aperiodic.io/file.parquet",
        false
    )]
    #[case::loopback_same_ip(
        "http://127.0.0.1:8000/api/v1",
        "http://127.0.0.1:8001/file.parquet",
        true
    )]
    #[case::loopback_https(
        "http://127.0.0.1:8000/api/v1",
        "https://127.0.0.1:8001/file.parquet",
        true
    )]
    #[case::loopback_different_ip(
        "http://127.0.0.1:8000/api/v1",
        "http://127.0.0.2:8001/file.parquet",
        false
    )]
    #[case::loopback_hostname(
        "http://127.0.0.1:8000/api/v1",
        "http://localhost:8001/file.parquet",
        false
    )]
    fn test_object_url_policy(#[case] base: &str, #[case] object: &str, #[case] expected: bool) {
        let base = parse_url(base).unwrap();
        let result = ObjectUrlPolicy::for_base(&base).parse(object);

        if expected {
            assert_eq!(result.unwrap(), Url::parse(object).unwrap());
        } else {
            assert!(matches!(result, Err(HistoryHttpError::InvalidUrl)));
        }
    }

    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    async fn test_download_rejects_loopback_for_production_base() {
        let key = SecretString::from("synthetic-key");
        let http = HistoryHttp::new(REST_URL, &key).unwrap();

        let file = ListedFile {
            year: 2026,
            month: 7,
            day: None,
            url: SecretString::from("http://127.0.0.1:1/file.parquet"),
        };

        let expiry = "2099-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let deadline = Instant::now() + Duration::from_secs(1);

        let result = http.download(&file, expiry, deadline).await;

        assert!(matches!(result, Err(HistoryHttpError::InvalidUrl)));
    }

    #[cfg_attr(all(feature = "simulation", madsim), madsim::test)]
    #[cfg_attr(not(all(feature = "simulation", madsim)), tokio::test)]
    async fn test_expired_deadline_prevents_listing_and_object_attempts() {
        let origin = "http://127.0.0.1:1";
        let api_key = SecretString::from("synthetic-key");
        let http = HistoryHttp::new(origin, &api_key).unwrap();

        let file = ListedFile {
            year: 2026,
            month: 7,
            day: None,
            url: SecretString::from(origin),
        };

        let date = "2026-07-31".parse::<Date>().unwrap();
        let expiry = "2099-01-01T00:00:00Z".parse::<Timestamp>().unwrap();
        let deadline = Instant::now();

        let series = AperiodicSeries::from_instrument(
            crate::common::data_types::AperiodicDataset::Ohlcv,
            crate::common::symbol::AperiodicInstrument::BinanceBtcUsdt,
        );
        let listing = http
            .list_series(&series, (date, date), false, deadline)
            .await;
        let object = http.download(&file, expiry, deadline).await;

        assert!(matches!(
            listing
                .err()
                .and_then(|e| e.downcast::<HistoryHttpError>().ok()),
            Some(HistoryHttpError::Deadline),
        ));
        assert!(matches!(object, Err(HistoryHttpError::Deadline)));
    }
}
