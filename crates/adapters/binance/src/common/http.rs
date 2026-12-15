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

//! HTTP admission and retry timing for the Binance adapter.

use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
    time::Duration,
};

use ahash::AHashMap;
use aws_lc_rs::digest;
use futures_util::FutureExt;
use jiff::Timestamp;
use nautilus_network::{
    dst::{self, time::Instant},
    http::{HttpClient, HttpClientError, parse_retry_after},
    retry::RetryConfig,
};
use parking_lot::Mutex;
use ustr::Ustr;

use crate::common::{
    consts::BINANCE_RETRY_AFTER_HEADER,
    credential::SigningCredential,
    enums::{BinanceEnvironment, BinanceProductType},
    error::{BINANCE_IP_BAN_STATUS, BINANCE_ORDER_RATE_LIMIT_CODE, BINANCE_RATE_LIMIT_STATUS},
    urls::get_http_base_url,
};

type SharedBlock = Arc<Mutex<Option<HttpBlock>>>;

static HTTP_BACKOFF: LazyLock<Mutex<AHashMap<HttpScope, SharedBlock>>> =
    LazyLock::new(|| Mutex::new(AHashMap::new()));

#[derive(Clone, Debug)]
pub(crate) struct BinanceHttpBackoff {
    ip: SharedBlock,
    orders: Option<SharedBlock>,
}

impl BinanceHttpBackoff {
    pub(crate) fn new(
        product: BinanceProductType,
        environment: BinanceEnvironment,
        base_url: Option<&str>,
        proxy_url: Option<&str>,
        credential: Option<&SigningCredential>,
    ) -> Self {
        let product = match product {
            BinanceProductType::CoinM => BinanceProductType::UsdM,
            product => product,
        };

        Self::new_scoped(
            HttpScopeProduct::Standard(product),
            BinanceHttpEndpointScope::new(product, environment, base_url),
            proxy_url,
            credential,
        )
    }

    /// Creates the backoff for the Portfolio Margin service, whose IP quota is shared by every
    /// PAPI request and must not merge with a standard product pool.
    ///
    /// `base_url` is the resolved PAPI host, so an omitted override and an override equal to the
    /// official host share one scope.
    pub(crate) fn new_papi(
        environment: BinanceEnvironment,
        base_url: &str,
        proxy_url: Option<&str>,
        credential: Option<&SigningCredential>,
    ) -> Self {
        Self::new_scoped(
            HttpScopeProduct::Papi,
            BinanceHttpEndpointScope::Custom {
                environment,
                base_url: base_url.trim_end_matches('/').to_string(),
            },
            proxy_url,
            credential,
        )
    }

    fn new_scoped(
        product: HttpScopeProduct,
        endpoint: BinanceHttpEndpointScope,
        proxy_url: Option<&str>,
        credential: Option<&SigningCredential>,
    ) -> Self {
        let ip = Self::shared(HttpScope {
            product: product.clone(),
            endpoint: endpoint.clone(),
            proxy: proxy_url.map(sha256),
            account: None,
        });

        let orders = credential.map(|credential| {
            Self::shared(HttpScope {
                product,
                endpoint,
                proxy: None,
                account: Some(sha256(credential.api_key())),
            })
        });

        Self { ip, orders }
    }

    fn shared(scope: HttpScope) -> SharedBlock {
        let mut registry = HTTP_BACKOFF.lock();
        registry.retain(|_, block| {
            Arc::strong_count(block) > 1
                || match *block.lock() {
                    Some(HttpBlock::Until(deadline)) => deadline > Instant::now(),
                    Some(HttpBlock::Unknown) => true,
                    None => false,
                }
        });

        registry.entry(scope).or_default().clone()
    }

    pub(crate) async fn admit(
        &self,
        client: &HttpClient,
        keys: Vec<Ustr>,
        use_orders: bool,
        wait: bool,
    ) -> Result<bool, HttpClientError> {
        loop {
            let Ok(remaining) = self.remaining(use_orders) else {
                return Ok(false);
            };

            if !remaining.is_zero() {
                if !wait {
                    return Ok(false);
                }

                dst::time::sleep(remaining).await;
                continue;
            }

            let quota = client.await_rate_limits(Some(&keys));
            if wait {
                quota.await?;
            } else {
                let Some(result) = quota.now_or_never() else {
                    return Ok(false);
                };

                result?;
            }

            match self.remaining(use_orders) {
                Ok(remaining) if remaining.is_zero() => return Ok(true),
                Ok(_) if wait => {}
                _ => return Ok(false),
            }
        }
    }

    fn remaining(&self, use_orders: bool) -> Result<Duration, ()> {
        let ip = self.ip.lock();
        let orders = self
            .orders
            .as_ref()
            .filter(|_| use_orders)
            .map(|orders| orders.lock());
        let now = Instant::now();
        let mut remaining = Duration::ZERO;

        for block in [
            ip.as_ref(),
            orders.as_ref().and_then(|orders| orders.as_ref()),
        ] {
            match block {
                Some(HttpBlock::Until(deadline)) => {
                    remaining = remaining.max(deadline.saturating_duration_since(now));
                }
                Some(HttpBlock::Unknown) => return Err(()),
                None => {}
            }
        }

        Ok(remaining)
    }

    pub(crate) fn observe(&self, status: u16, code: Option<i64>, delay: Option<Duration>) {
        if status != BINANCE_RATE_LIMIT_STATUS && status != BINANCE_IP_BAN_STATUS {
            return;
        }

        let block =
            if status == BINANCE_RATE_LIMIT_STATUS && code == Some(BINANCE_ORDER_RATE_LIMIT_CODE) {
                let Some(orders) = &self.orders else {
                    return;
                };

                orders
            } else {
                &self.ip
            };

        let next = match delay {
            Some(delay) => Instant::now().checked_add(delay).map(HttpBlock::Until),
            None if status == BINANCE_RATE_LIMIT_STATUS => return,
            None => None,
        }
        .unwrap_or(HttpBlock::Unknown);

        let mut current = block.lock();

        match (*current, next) {
            (Some(HttpBlock::Unknown), _) => {}
            (_, HttpBlock::Unknown) => {
                *current = Some(HttpBlock::Unknown);
                log::error!(
                    "Binance HTTP rate-limit expiry is unavailable, requests in this quota scope are blocked until process restart"
                );
            }
            (Some(HttpBlock::Until(deadline)), HttpBlock::Until(next)) => {
                *current = Some(HttpBlock::Until(deadline.max(next)));
            }
            (None, next) => *current = Some(next),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BinanceHttpEndpointScope {
    Environment(BinanceEnvironment),
    Custom {
        environment: BinanceEnvironment,
        base_url: String,
    },
}

impl BinanceHttpEndpointScope {
    pub(crate) fn new(
        product: BinanceProductType,
        environment: BinanceEnvironment,
        base_url: Option<&str>,
    ) -> Self {
        let Some(base_url) = base_url else {
            return Self::Environment(environment);
        };

        let normalized = base_url.trim_end_matches('/');
        let official = normalized == get_http_base_url(product, environment)
            || (product.is_futures()
                && normalized == get_http_base_url(BinanceProductType::CoinM, environment));
        if official {
            Self::Environment(environment)
        } else {
            Self::Custom {
                environment,
                base_url: normalized.to_string(),
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct HttpScope {
    product: HttpScopeProduct,
    endpoint: BinanceHttpEndpointScope,
    proxy: Option<[u8; 32]>,
    account: Option<[u8; 32]>,
}

/// Distinguishes standard-product quota pools from the Portfolio Margin pool, whose IP weight
/// budget is shared by every PAPI request and separate from each standard product host.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HttpScopeProduct {
    Standard(BinanceProductType),
    Papi,
}

#[derive(Clone, Copy, Debug)]
enum HttpBlock {
    Until(Instant),
    Unknown,
}

pub(crate) fn sha256(value: &str) -> [u8; 32] {
    digest::digest(&digest::SHA256, value.as_bytes())
        .as_ref()
        .try_into()
        .expect("SHA-256 digest must contain 32 bytes")
}

pub(crate) fn retry_after(headers: &HashMap<String, String>, now: Timestamp) -> Option<Duration> {
    let value = headers.get(BINANCE_RETRY_AFTER_HEADER)?;
    let delay = parse_retry_after(value, now);
    if delay.is_none() {
        log::warn!("Invalid Binance response header {BINANCE_RETRY_AFTER_HEADER}={value:?}");
    }
    delay
}

pub(crate) fn retry_config() -> RetryConfig {
    RetryConfig {
        max_elapsed_ms: Some(180_000),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use std::{
        num::NonZeroU32,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use axum::{Router, http::StatusCode, response::IntoResponse, routing::get};
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_network::ratelimiter::quota::Quota;
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::{
        book::pacing::SnapshotPacer,
        futures::http::{
            client::BinanceFuturesHttpClient, error::BinanceFuturesHttpError,
            query::BinanceDepthParams,
        },
        spot::http::{
            client::BinanceSpotHttpClient, error::BinanceSpotHttpError, query::DepthParams,
        },
    };

    #[rstest]
    #[case::spot(BinanceProductType::Spot)]
    #[case::usd_m(BinanceProductType::UsdM)]
    #[case::coin_m(BinanceProductType::CoinM)]
    #[tokio::test]
    async fn test_depth_retry_reacquires_snapshot_weight(#[case] product: BinanceProductType) {
        let requests = Arc::new(AtomicUsize::new(0));
        let captured = requests.clone();
        let app = Router::new().fallback(get(move || {
            let captured = captured.clone();
            async move {
                if captured.fetch_add(1, Ordering::Relaxed) == 0 {
                    (StatusCode::SERVICE_UNAVAILABLE, "retry").into_response()
                } else {
                    (StatusCode::OK, r#"{"lastUpdateId":42,"bids":[],"asks":[]}"#).into_response()
                }
            }
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let config = RetryConfig {
            max_retries: 1,
            initial_delay_ms: 1,
            max_delay_ms: 1,
            jitter_ms: 0,
            operation_timeout_ms: Some(250),
            ..retry_config()
        };

        let pacer = Arc::new(SnapshotPacer::new(NonZeroU32::new(500).unwrap()));
        let permit = pacer.acquire(250).await;
        let clock = get_atomic_clock_realtime();

        let timed_out = if product == BinanceProductType::Spot {
            let client = BinanceSpotHttpClient::new_with_json_responses(
                BinanceEnvironment::Live,
                clock,
                None,
                None,
                Some(url),
                None,
                None,
                None,
                true,
            )
            .unwrap()
            .with_retry_config(config);

            let result = client
                .inner()
                .depth_paced(
                    &DepthParams {
                        symbol: "BTCUSDT".into(),
                        limit: Some(5000),
                    },
                    permit,
                )
                .await;

            matches!(result, Err(BinanceSpotHttpError::Timeout(message)) if message == "Request exceeded 250ms")
        } else {
            let client = BinanceFuturesHttpClient::new(
                product,
                BinanceEnvironment::Live,
                clock,
                None,
                None,
                Some(url),
                None,
                None,
                None,
                false,
            )
            .unwrap()
            .with_retry_config(config);

            let result = client
                .inner()
                .depth_paced(
                    &BinanceDepthParams {
                        symbol: "BTCUSDT".into(),
                        limit: Some(1000),
                    },
                    permit,
                )
                .await;

            matches!(result, Err(BinanceFuturesHttpError::Timeout(message)) if message == "Request exceeded 250ms")
        };

        server.abort();

        assert_eq!(requests.load(Ordering::Relaxed), 1);
        assert!(timed_out);
    }

    #[rstest]
    #[case("0", 0)]
    #[case("1", 1)]
    #[case("120", 120)]
    fn test_parse_retry_after_delay_seconds(#[case] value: &str, #[case] expected_secs: u64) {
        let now = Timestamp::now();
        assert_eq!(
            parse_retry_after(value, now),
            Some(Duration::from_secs(expected_secs))
        );
    }

    #[rstest]
    fn test_parse_retry_after_http_date() {
        let now: Timestamp = "1994-11-06T08:49:36Z".parse().unwrap();
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:37 GMT", now),
            Some(Duration::from_secs(1))
        );
    }

    #[rstest]
    fn test_parse_retry_after_http_date_in_past_is_zero() {
        let now: Timestamp = "1994-11-06T08:49:36Z".parse().unwrap();
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:49:35 GMT", now),
            Some(Duration::ZERO)
        );
    }

    #[rstest]
    fn test_parse_retry_after_invalid() {
        let now = Timestamp::now();
        assert_eq!(parse_retry_after("not-a-delay", now), None);
    }

    #[rstest]
    fn test_retry_after_missing_header() {
        let headers = HashMap::new();
        assert_eq!(retry_after(&headers, Timestamp::now()), None);
    }

    #[rstest]
    #[case(429)]
    #[case(418)]
    #[tokio::test(start_paused = true)]
    async fn test_backoff_only_extends(#[case] status: u16) {
        let backoff = BinanceHttpBackoff {
            ip: Arc::default(),
            orders: Some(Arc::default()),
        };

        backoff.observe(status, None, Some(Duration::from_secs(10)));
        tokio::time::advance(Duration::from_secs(2)).await;
        backoff.observe(status, None, Some(Duration::from_secs(1)));
        backoff.observe(200, None, Some(Duration::from_secs(20)));
        backoff.observe(503, None, Some(Duration::from_secs(30)));
        backoff.observe(
            429,
            Some(BINANCE_ORDER_RATE_LIMIT_CODE),
            Some(Duration::from_secs(5)),
        );

        assert_eq!(backoff.remaining(false), Ok(Duration::from_secs(8)));
        assert_eq!(backoff.remaining(true), Ok(Duration::from_secs(8)));

        tokio::time::advance(Duration::from_secs(8)).await;

        assert_eq!(backoff.remaining(false), Ok(Duration::ZERO));
        assert_eq!(backoff.remaining(true), Ok(Duration::ZERO));
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn test_command_does_not_wait_for_local_quota() {
        let backoff = BinanceHttpBackoff {
            ip: Arc::default(),
            orders: None,
        };

        let client = HttpClient::builder()
            .keyed_quotas(vec![(
                "request".to_string(),
                Quota::per_second(NonZeroU32::MIN).unwrap(),
            )])
            .build()
            .unwrap();
        client
            .await_rate_limits(Some(&[Ustr::from("request")]))
            .await
            .unwrap();
        let start = Instant::now();
        let blocked = backoff
            .admit(&client, vec![Ustr::from("request")], false, false)
            .await;
        let elapsed = start.elapsed();
        tokio::time::advance(Duration::from_secs(1)).await;
        let admitted = backoff
            .admit(&client, vec![Ustr::from("request")], false, false)
            .await;

        assert!(!blocked.unwrap());
        assert_eq!(elapsed, Duration::ZERO);
        assert!(admitted.unwrap());
    }

    #[rstest]
    #[case::wait(true)]
    #[case::no_wait(false)]
    #[tokio::test(start_paused = true)]
    async fn test_admit_reports_weight_above_burst(#[case] wait: bool) {
        let backoff = BinanceHttpBackoff {
            ip: Arc::default(),
            orders: None,
        };

        let quota = Quota::with_period(Duration::from_secs(1)).unwrap();
        let client = HttpClient::builder().default_quota(quota).build().unwrap();
        let key = Ustr::from("request");

        let result = backoff
            .admit(&client, vec![key; 2], false, wait)
            .now_or_never()
            .expect("admission should complete on the first poll");

        assert!(matches!(result, Err(HttpClientError::Error(message))
            if message == "Rate limit reservation weight 2 exceeds burst capacity 1"));
    }

    #[tokio::test(start_paused = true)]
    async fn test_backoff_rechecks_after_quota_wait() {
        let backoff = BinanceHttpBackoff {
            ip: Arc::default(),
            orders: Some(Arc::default()),
        };

        let client = HttpClient::builder()
            .keyed_quotas(vec![(
                "request".to_string(),
                Quota::per_second(NonZeroU32::MIN).unwrap(),
            )])
            .build()
            .unwrap();
        client
            .await_rate_limits(Some(&[Ustr::from("request")]))
            .await
            .unwrap();
        let other = backoff.clone();
        let start = Instant::now();

        let waiter = tokio::spawn(async move {
            other
                .admit(&client, vec![Ustr::from("request")], false, true)
                .await
        });

        tokio::task::yield_now().await;
        backoff.observe(429, None, Some(Duration::from_secs(3)));
        tokio::time::advance(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;

        assert!(!waiter.is_finished());
        tokio::time::advance(Duration::from_secs(2)).await;
        assert!(waiter.await.unwrap().unwrap());
        assert_eq!(start.elapsed(), Duration::from_secs(3));
    }

    #[tokio::test(start_paused = true)]
    async fn test_backoff_rechecks_extended_deadline() {
        let backoff = BinanceHttpBackoff {
            ip: Arc::default(),
            orders: None,
        };

        backoff.observe(418, None, Some(Duration::from_secs(3)));
        let other = backoff.clone();
        let client = HttpClient::builder().build().unwrap();
        let start = Instant::now();

        let waiter = tokio::spawn(async move { other.admit(&client, vec![], false, true).await });
        tokio::task::yield_now().await;
        tokio::time::advance(Duration::from_secs(1)).await;
        backoff.observe(418, None, Some(Duration::from_secs(10)));
        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::task::yield_now().await;

        assert!(!waiter.is_finished());

        tokio::time::advance(Duration::from_secs(8)).await;

        assert!(waiter.await.unwrap().unwrap());
        assert_eq!(start.elapsed(), Duration::from_secs(11));
    }

    #[rstest]
    #[case::missing_throttle(429, None, Ok(Duration::ZERO))]
    #[case::zero_throttle(429, Some(Duration::ZERO), Ok(Duration::ZERO))]
    #[case::missing_ban(418, None, Err(()))]
    #[case::unrepresentable_ban(418, Some(Duration::MAX), Err(()))]
    #[case::unrepresentable_throttle(429, Some(Duration::MAX), Err(()))]
    #[tokio::test(start_paused = true)]
    async fn test_backoff_missing_or_unrepresentable_expiry(
        #[case] status: u16,
        #[case] delay: Option<Duration>,
        #[case] expected: Result<Duration, ()>,
    ) {
        let backoff = BinanceHttpBackoff {
            ip: Arc::default(),
            orders: None,
        };

        backoff.observe(status, None, delay);
        let before = backoff.remaining(false);
        backoff.observe(200, None, None);
        backoff.observe(429, None, Some(Duration::ZERO));

        assert_eq!(before, expected);
        assert_eq!(backoff.remaining(false), expected);
    }

    #[rstest]
    #[case::same_futures(BinanceProductType::UsdM, BinanceEnvironment::Live, "http://backoff-scope.invalid", Some("proxy-a"), Some("key-a"), (true, true))]
    #[case::coin_m(BinanceProductType::CoinM, BinanceEnvironment::Live, "http://backoff-scope.invalid/", Some("proxy-a"), Some("key-a"), (true, true))]
    #[case::spot(BinanceProductType::Spot, BinanceEnvironment::Live, "http://backoff-scope.invalid", Some("proxy-a"), Some("key-a"), (false, false))]
    #[case::testnet(BinanceProductType::UsdM, BinanceEnvironment::Testnet, "http://backoff-scope.invalid", Some("proxy-a"), Some("key-a"), (false, false))]
    #[case::demo(BinanceProductType::UsdM, BinanceEnvironment::Demo, "http://backoff-scope.invalid", Some("proxy-a"), Some("key-a"), (false, false))]
    #[case::endpoint(BinanceProductType::UsdM, BinanceEnvironment::Live, "http://other-backoff-scope.invalid", Some("proxy-a"), Some("key-a"), (false, false))]
    #[case::proxy(BinanceProductType::UsdM, BinanceEnvironment::Live, "http://backoff-scope.invalid", Some("proxy-b"), Some("key-a"), (false, true))]
    #[case::account(BinanceProductType::UsdM, BinanceEnvironment::Live, "http://backoff-scope.invalid", Some("proxy-a"), Some("key-b"), (true, false))]
    #[case::unsigned(BinanceProductType::UsdM, BinanceEnvironment::Live, "http://backoff-scope.invalid", Some("proxy-a"), None, (true, false))]
    fn test_backoff_scope_isolation(
        #[case] product: BinanceProductType,
        #[case] environment: BinanceEnvironment,
        #[case] url: &str,
        #[case] proxy: Option<&str>,
        #[case] key: Option<&str>,
        #[case] expected: (bool, bool),
    ) {
        let credential = SigningCredential::new("key-a".to_string(), "secret-a".to_string());

        let baseline = BinanceHttpBackoff::new(
            BinanceProductType::UsdM,
            BinanceEnvironment::Live,
            Some("http://backoff-scope.invalid"),
            Some("proxy-a"),
            Some(&credential),
        );
        let credential =
            key.map(|key| SigningCredential::new(key.to_string(), "secret-b".to_string()));
        let other =
            BinanceHttpBackoff::new(product, environment, Some(url), proxy, credential.as_ref());

        assert_eq!(Arc::ptr_eq(&baseline.ip, &other.ip), expected.0);
        assert_eq!(
            other
                .orders
                .as_ref()
                .is_some_and(|orders| Arc::ptr_eq(baseline.orders.as_ref().unwrap(), orders)),
            expected.1
        );
    }

    #[rstest]
    #[case::same_host("https://papi.binance.com", "https://papi.binance.com", (true, true))]
    #[case::trailing_slash("https://papi.binance.com", "https://papi.binance.com/", (true, true))]
    #[case::other_host("https://papi.binance.com", "https://papi-mirror.example", (false, false))]
    fn test_backoff_papi_scope_sharing(
        #[case] first_url: &str,
        #[case] second_url: &str,
        #[case] expected: (bool, bool),
    ) {
        let credential = SigningCredential::new("key-a".to_string(), "secret-a".to_string());
        let baseline = BinanceHttpBackoff::new_papi(
            BinanceEnvironment::Live,
            first_url,
            Some("proxy-a"),
            Some(&credential),
        );
        let other = BinanceHttpBackoff::new_papi(
            BinanceEnvironment::Live,
            second_url,
            Some("proxy-a"),
            Some(&credential),
        );

        assert_eq!(Arc::ptr_eq(&baseline.ip, &other.ip), expected.0);
        assert_eq!(
            other
                .orders
                .as_ref()
                .is_some_and(|orders| Arc::ptr_eq(baseline.orders.as_ref().unwrap(), orders)),
            expected.1
        );
    }

    #[rstest]
    fn test_backoff_papi_scope_is_isolated_from_standard_products() {
        // A standard client overridden to the PAPI host must still keep its own quota pool:
        // the PAPI service budget is separate from every standard product budget.
        let credential = SigningCredential::new("key-a".to_string(), "secret-a".to_string());
        let papi = BinanceHttpBackoff::new_papi(
            BinanceEnvironment::Live,
            "https://papi.binance.com",
            None,
            Some(&credential),
        );

        let usdm_on_papi_host = BinanceHttpBackoff::new(
            BinanceProductType::UsdM,
            BinanceEnvironment::Live,
            Some("https://papi.binance.com"),
            None,
            Some(&credential),
        );

        assert!(!Arc::ptr_eq(&papi.ip, &usdm_on_papi_host.ip));
        assert!(
            papi.orders
                .as_ref()
                .zip(usdm_on_papi_host.orders.as_ref())
                .is_some_and(|(papi_orders, usdm_orders)| !Arc::ptr_eq(papi_orders, usdm_orders))
        );
    }

    #[tokio::test(start_paused = true)]
    async fn test_backoff_account_limit_preserves_ip_traffic() {
        let backoff = BinanceHttpBackoff {
            ip: Arc::default(),
            orders: Some(Arc::default()),
        };

        backoff.observe(
            429,
            Some(BINANCE_ORDER_RATE_LIMIT_CODE),
            Some(Duration::from_secs(7)),
        );
        backoff.observe(429, None, Some(Duration::from_secs(2)));

        assert_eq!(backoff.remaining(false), Ok(Duration::from_secs(2)));
        assert_eq!(backoff.remaining(true), Ok(Duration::from_secs(7)));
    }
}
