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
    collections::{HashMap, VecDeque},
    future::{Future, poll_fn},
    pin::pin,
    sync::{Arc, LazyLock},
    task::{Context, Poll, ready},
    time::Duration,
};

use ahash::AHashMap;
use aws_lc_rs::digest;
use futures_util::FutureExt;
use jiff::Timestamp;
use nautilus_core::{datetime::SECONDS_IN_MINUTE, time::duration_since_unix_epoch};
use nautilus_network::{
    dst::{self, time::Instant},
    http::{HttpClient, HttpClientError, parse_retry_after},
    retry::RetryConfig,
};
use parking_lot::Mutex;
use ustr::Ustr;

use crate::common::{
    consts::{
        BINANCE_FAPI_RATE_LIMITS, BINANCE_PAPI_RATE_LIMITS, BINANCE_RETRY_AFTER_HEADER,
        BINANCE_SPOT_RATE_LIMITS,
    },
    credential::SigningCredential,
    enums::{
        BinanceEnvironment, BinanceProductType, BinanceRateLimitInterval, BinanceRateLimitType,
    },
    error::{BINANCE_IP_BAN_STATUS, BINANCE_ORDER_RATE_LIMIT_CODE, BINANCE_RATE_LIMIT_STATUS},
    urls::get_http_base_url,
};

const FUNDING_QUOTA_PERIOD: Duration = Duration::from_mins(5);

type SharedScope = Arc<Mutex<HttpScopeState>>;

static HTTP_SCOPES: LazyLock<Mutex<AHashMap<HttpScope, SharedScope>>> =
    LazyLock::new(|| Mutex::new(AHashMap::new()));

#[derive(Clone, Debug)]
pub(crate) struct BinanceHttpBackoff {
    ip: SharedScope,
    orders: Option<SharedScope>,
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
        let ip = Self::shared(
            product.minute_limit(BinanceRateLimitType::RequestWeight),
            HttpScope {
                product,
                endpoint: endpoint.clone(),
                proxy: proxy_url.map(sha256),
                account: None,
            },
        );

        let orders = credential.map(|credential| {
            Self::shared(
                product.minute_limit(BinanceRateLimitType::Orders),
                HttpScope {
                    product,
                    endpoint,
                    proxy: None,
                    account: Some(sha256(credential.api_key())),
                },
            )
        });

        Self { ip, orders }
    }

    fn shared(limit: Option<u32>, scope: HttpScope) -> SharedScope {
        let mut registry = HTTP_SCOPES.lock();
        let now = Instant::now();
        let minute = duration_since_unix_epoch().as_secs() / SECONDS_IN_MINUTE;
        registry
            .retain(|_, state| Arc::strong_count(state) > 1 || state.lock().is_active(now, minute));

        registry
            .entry(scope)
            .or_insert_with(|| {
                Arc::new(Mutex::new(HttpScopeState {
                    quota: limit.map(MinuteQuota::new),
                    ..Default::default()
                }))
            })
            .clone()
    }

    pub(crate) async fn admit(
        &self,
        client: &HttpClient,
        keys: BinanceHttpRateLimitKeys,
        check_orders: bool,
        wait: bool,
    ) -> Result<bool, HttpClientError> {
        let mut pacing = pin!(client.await_rate_limits(Some(&keys.pacing)));

        await_admission(
            |cx| {
                self.poll_admission(
                    (keys.weight, keys.orders),
                    check_orders,
                    keys.funding,
                    duration_since_unix_epoch,
                    || pacing.as_mut().poll(cx),
                )
            },
            wait,
        )
        .await
    }

    fn poll_admission(
        &self,
        (weight, orders): (u32, u32),
        use_orders: bool,
        funding: Option<BinanceFundingQuota>,
        wall_clock: impl FnMut() -> Duration,
        poll_pacing: impl FnOnce() -> Poll<Result<(), HttpClientError>>,
    ) -> Poll<Result<Admission, HttpClientError>> {
        let mut ip = self.ip.lock();
        let mut order_scope = self
            .orders
            .as_ref()
            .filter(|_| use_orders)
            .map(|orders| orders.lock());
        let now = Instant::now();
        let funding_delay = funding.map_or(Duration::ZERO, |quota| ip.funding_delay(quota, now));

        let admission = poll_scopes(
            [
                Some((&mut *ip, weight)),
                order_scope.as_deref_mut().map(|state| (state, orders)),
            ],
            now,
            funding_delay,
            wall_clock,
            poll_pacing,
        );

        if matches!(admission, Poll::Ready(Ok(Admission::Admitted)))
            && let Some(quota) = funding
        {
            ip.funding_expiries
                .entry(quota)
                .or_default()
                .push_back(Instant::now() + FUNDING_QUOTA_PERIOD);
        }

        admission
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

        let mut state = block.lock();
        let current = &mut state.block;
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

pub(crate) struct BinanceHttpRateLimitKeys {
    pub(crate) pacing: Vec<Ustr>,
    pub(crate) funding: Option<BinanceFundingQuota>,
    weight: u32,
    orders: u32,
}

impl BinanceHttpRateLimitKeys {
    pub(crate) fn new(weight_key: &str, weight: u32, order_keys: &[String], orders: u32) -> Self {
        let mut pacing = vec![Ustr::from(weight_key); weight as usize];
        if orders > 0 {
            pacing.extend(
                order_keys
                    .iter()
                    .flat_map(|key| std::iter::repeat_n(Ustr::from(key), orders as usize)),
            );
        }

        Self {
            pacing,
            funding: None,
            weight,
            orders,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) enum BinanceFundingQuota {
    Shared,
    LargeHistory,
}

impl BinanceFundingQuota {
    const fn limit(self) -> usize {
        match self {
            Self::Shared => 500,
            Self::LargeHistory => 100,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum HttpScopeProduct {
    Standard(BinanceProductType),
    Papi,
}

impl HttpScopeProduct {
    fn minute_limit(&self, kind: BinanceRateLimitType) -> Option<u32> {
        let quotas = match self {
            Self::Standard(BinanceProductType::Spot) => BINANCE_SPOT_RATE_LIMITS,
            Self::Standard(_) => BINANCE_FAPI_RATE_LIMITS,
            Self::Papi => BINANCE_PAPI_RATE_LIMITS,
        };

        quotas
            .iter()
            .find(|quota| {
                quota.rate_limit_type == kind
                    && quota.interval == BinanceRateLimitInterval::Minute
                    && quota.interval_num == 1
            })
            .map(|quota| quota.limit)
    }
}

#[derive(Debug, Default)]
struct HttpScopeState {
    block: Option<HttpBlock>,
    quota: Option<MinuteQuota>,
    funding_expiries: AHashMap<BinanceFundingQuota, VecDeque<Instant>>,
}

impl HttpScopeState {
    fn is_active(&self, now: Instant, minute: u64) -> bool {
        // Retain the previous minute across a small backward clock correction
        self.cooldown(now) != Some(Duration::ZERO)
            || self
                .quota
                .as_ref()
                .is_some_and(|quota| quota.used > 0 && quota.minute + 1 >= minute)
            || self
                .funding_expiries
                .values()
                .any(|expiries| expiries.back().is_some_and(|expiry| *expiry > now))
    }

    fn cooldown(&self, now: Instant) -> Option<Duration> {
        match self.block {
            Some(HttpBlock::Until(deadline)) => Some(deadline.saturating_duration_since(now)),
            Some(HttpBlock::Unknown) => None,
            None => Some(Duration::ZERO),
        }
    }

    fn funding_delay(&mut self, quota: BinanceFundingQuota, now: Instant) -> Duration {
        let Some(expiries) = self.funding_expiries.get_mut(&quota) else {
            return Duration::ZERO;
        };

        while expiries.front().is_some_and(|expiry| *expiry <= now) {
            expiries.pop_front();
        }

        if expiries.len() == quota.limit() {
            expiries[0].saturating_duration_since(now)
        } else {
            Duration::ZERO
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum HttpBlock {
    Until(Instant),
    Unknown,
}

#[derive(Debug)]
struct MinuteQuota {
    limit: u32,
    minute: u64,
    used: u32,
}

impl MinuteQuota {
    const fn new(limit: u32) -> Self {
        Self {
            limit,
            minute: 0,
            used: 0,
        }
    }

    fn delay(&self, wall: Duration, cost: u32) -> Result<Duration, HttpClientError> {
        if cost == 0 {
            return Ok(Duration::ZERO);
        }

        if cost > self.limit {
            return Err(HttpClientError::Error(format!(
                "Rate limit reservation weight {cost} exceeds burst capacity {}",
                self.limit
            )));
        }

        let minute = wall.as_secs() / SECONDS_IN_MINUTE;
        let boundary = match minute.cmp(&self.minute) {
            std::cmp::Ordering::Less => self.minute,
            std::cmp::Ordering::Equal if cost > self.limit - self.used => minute + 1,
            _ => return Ok(Duration::ZERO),
        };

        let remaining = Duration::from_secs(boundary * SECONDS_IN_MINUTE).saturating_sub(wall);
        Ok(remaining.clamp(Duration::from_millis(1), Duration::from_mins(1)))
    }

    fn charge(&mut self, minute: u64, cost: u32) {
        if cost == 0 {
            return;
        }

        if self.minute < minute {
            self.minute = minute;
            self.used = 0;
        }

        self.used += cost;
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Admission {
    Admitted,
    Blocked,
    Delay(Duration),
}

async fn await_admission(
    mut poll_admission: impl FnMut(&mut Context<'_>) -> Poll<Result<Admission, HttpClientError>>,
    wait: bool,
) -> Result<bool, HttpClientError> {
    loop {
        let attempt = poll_fn(&mut poll_admission);
        let admission = if wait {
            attempt.await?
        } else {
            attempt.now_or_never().unwrap_or(Ok(Admission::Blocked))?
        };

        match admission {
            Admission::Admitted => return Ok(true),
            Admission::Delay(delay) if wait => dst::time::sleep(delay).await,
            _ => return Ok(false),
        }
    }
}

fn poll_scopes(
    mut scopes: [Option<(&mut HttpScopeState, u32)>; 2],
    now: Instant,
    mut delay: Duration,
    mut wall_clock: impl FnMut() -> Duration,
    poll_pacing: impl FnOnce() -> Poll<Result<(), HttpClientError>>,
) -> Poll<Result<Admission, HttpClientError>> {
    let wall = wall_clock();

    for (state, cost) in scopes.iter().flatten() {
        let Some(cooldown) = state.cooldown(now) else {
            return Poll::Ready(Ok(Admission::Blocked));
        };

        delay = delay.max(cooldown);
        if let Some(quota) = &state.quota {
            delay = delay.max(quota.delay(wall, *cost)?);
        }
    }

    if !delay.is_zero() {
        return Poll::Ready(Ok(Admission::Delay(delay)));
    }

    // Charge the minute after pacing while still holding the scope locks,
    // since a pacing poll that crosses into a later minute only gains capacity.
    ready!(poll_pacing())?;
    let minute = wall_clock().as_secs() / SECONDS_IN_MINUTE;
    if minute < wall.as_secs() / SECONDS_IN_MINUTE
        && scopes
            .iter()
            .flatten()
            .any(|(scope, cost)| *cost > 0 && scope.quota.is_some())
    {
        return Poll::Ready(Ok(Admission::Blocked));
    }

    for (state, cost) in scopes.iter_mut().flatten() {
        if let Some(quota) = &mut state.quota {
            quota.charge(minute, *cost);
        }
    }

    Poll::Ready(Ok(Admission::Admitted))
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
    use std::num::NonZeroU32;

    use axum::{Router, http::StatusCode, response::IntoResponse, routing::get};
    use nautilus_core::time::get_atomic_clock_realtime;
    use nautilus_network::ratelimiter::quota::Quota;
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::{
        book::pacing::SnapshotPacer,
        futures::http::{
            client::{BinanceFuturesHttpClient, BinanceRawFuturesHttpClient},
            error::BinanceFuturesHttpError,
            query::BinanceDepthParams,
        },
        papi::http::{client::BinanceRawPapiHttpClient, error::BinancePapiHttpError},
        spot::http::{
            client::{BinanceRawSpotHttpClient, BinanceSpotHttpClient},
            error::BinanceSpotHttpError,
            query::DepthParams,
        },
    };

    fn check_cooldown(backoff: &BinanceHttpBackoff, use_orders: bool) -> Option<Duration> {
        match backoff.poll_admission(
            (0, 0),
            use_orders,
            None,
            || Duration::ZERO,
            || Poll::Ready(Ok(())),
        ) {
            Poll::Ready(Ok(Admission::Delay(delay))) => Some(delay),
            Poll::Ready(Ok(Admission::Admitted)) => Some(Duration::ZERO),
            Poll::Ready(Ok(Admission::Blocked)) => None,
            result => panic!("Unexpected cooldown decision: {result:?}"),
        }
    }

    fn admit_at(
        backoff: &BinanceHttpBackoff,
        keys: &BinanceHttpRateLimitKeys,
        client: &HttpClient,
        wall: Duration,
    ) -> Option<Result<Admission, HttpClientError>> {
        let mut pacing = pin!(client.await_rate_limits(Some(&keys.pacing)));
        poll_fn(|cx| {
            backoff.poll_admission(
                (keys.weight, keys.orders),
                true,
                keys.funding,
                || wall,
                || pacing.as_mut().poll(cx),
            )
        })
        .now_or_never()
    }

    fn new_minute_scope(
        product: HttpScopeProduct,
        url: &str,
        proxy: Option<&str>,
        credential: Option<&SigningCredential>,
    ) -> BinanceHttpBackoff {
        match product {
            HttpScopeProduct::Standard(product) => BinanceHttpBackoff::new(
                product,
                BinanceEnvironment::Live,
                Some(url),
                proxy,
                credential,
            ),
            HttpScopeProduct::Papi => {
                BinanceHttpBackoff::new_papi(BinanceEnvironment::Live, url, proxy, credential)
            }
        }
    }

    #[rstest]
    #[case::shared(BinanceFundingQuota::Shared, BinanceFundingQuota::LargeHistory, 500)]
    #[case::large(BinanceFundingQuota::LargeHistory, BinanceFundingQuota::Shared, 100)]
    #[tokio::test(start_paused = true)]
    async fn test_funding_quota_renews_per_attempt_after_client_recreation(
        #[case] quota: BinanceFundingQuota,
        #[case] other_quota: BinanceFundingQuota,
        #[case] limit: usize,
    ) {
        let url = format!("http://funding-{quota:?}.invalid");

        let scope = |proxy| {
            new_minute_scope(
                HttpScopeProduct::Standard(BinanceProductType::UsdM),
                &url,
                proxy,
                None,
            )
        };

        let client = HttpClient::builder().build().unwrap();
        let mut keys = BinanceHttpRateLimitKeys::new("request", 0, &[], 0);
        keys.funding = Some(quota);
        let mut other_keys = BinanceHttpRateLimitKeys::new("request", 0, &[], 0);
        other_keys.funding = Some(other_quota);

        let admit = |backoff: &BinanceHttpBackoff, keys: &BinanceHttpRateLimitKeys| {
            admit_at(backoff, keys, &client, Duration::ZERO)
                .unwrap()
                .unwrap()
        };

        let first = scope(None);
        let pending = first.poll_admission(
            (1, 0),
            false,
            keys.funding,
            || Duration::ZERO,
            || Poll::Pending,
        );
        assert!(pending.is_pending());
        assert_eq!(admit(&first, &keys), Admission::Admitted);

        tokio::time::advance(Duration::from_secs(1)).await;

        let second = scope(None);

        for _ in 1..limit {
            assert_eq!(admit(&second, &keys), Admission::Admitted);
        }

        assert_eq!(
            admit(&first, &keys),
            Admission::Delay(Duration::from_secs(299))
        );
        drop(first);
        drop(second);

        let recreated = scope(None);
        let other_proxy = scope(Some("http://127.0.0.1:1"));
        assert_eq!(admit(&recreated, &other_keys), Admission::Admitted);
        assert_eq!(admit(&other_proxy, &keys), Admission::Admitted);

        tokio::time::advance(Duration::from_millis(298_999)).await;
        assert_eq!(
            admit(&recreated, &keys),
            Admission::Delay(Duration::from_millis(1))
        );

        tokio::time::advance(Duration::from_millis(1)).await;
        assert_eq!(admit(&recreated, &keys), Admission::Admitted);
        assert_eq!(
            admit(&recreated, &keys),
            Admission::Delay(Duration::from_secs(1))
        );

        tokio::time::advance(Duration::from_secs(1)).await;

        for _ in 1..limit {
            assert_eq!(admit(&recreated, &keys), Admission::Admitted);
        }

        assert_eq!(
            admit(&recreated, &keys),
            Admission::Delay(Duration::from_secs(299))
        );

        let unrelated = BinanceHttpRateLimitKeys::new("request", 1, &[], 0);
        assert_eq!(admit(&recreated, &unrelated), Admission::Admitted);

        recreated.observe(
            BINANCE_RATE_LIMIT_STATUS,
            None,
            Some(Duration::from_secs(301)),
        );
        assert_eq!(
            admit(&recreated, &keys),
            Admission::Delay(Duration::from_secs(301))
        );
        assert_eq!(
            admit(&recreated, &other_keys),
            Admission::Delay(Duration::from_secs(301))
        );
    }

    #[rstest]
    #[case::spot(HttpScopeProduct::Standard(BinanceProductType::Spot), 1_200, 20)]
    #[case::usd_m(HttpScopeProduct::Standard(BinanceProductType::UsdM), 2_400, 40)]
    #[case::coin_m(HttpScopeProduct::Standard(BinanceProductType::CoinM), 2_400, 40)]
    #[case::papi(HttpScopeProduct::Papi, 6_000, 3_000)]
    #[tokio::test(start_paused = true)]
    async fn test_minute_weight_cap(
        #[case] product: HttpScopeProduct,
        #[case] limit: u32,
        #[case] cost: u32,
    ) {
        let url = format!("http://minute-weight-{product:?}.invalid");
        let backoff = new_minute_scope(product, &url, None, None);
        let client = HttpClient::builder()
            .default_quota(Quota::per_minute(NonZeroU32::new(limit).unwrap()))
            .build()
            .unwrap();
        let keys = BinanceHttpRateLimitKeys::new("request", cost, &[], 0);
        let start = Duration::from_secs(60);
        let attempt = |wall| admit_at(&backoff, &keys, &client, wall).unwrap().unwrap();
        assert_eq!(backoff.ip.lock().quota.as_ref().unwrap().limit, limit);

        for _ in 0..limit / cost {
            assert_eq!(attempt(start), Admission::Admitted);
        }

        tokio::time::advance(Duration::from_secs(30)).await;

        assert_eq!(
            attempt(start + Duration::from_secs(30)),
            Admission::Delay(Duration::from_secs(30))
        );
        tokio::time::advance(Duration::from_millis(29_999)).await;

        assert_eq!(
            attempt(start + Duration::from_millis(59_999)),
            Admission::Delay(Duration::from_millis(1))
        );
        tokio::time::advance(Duration::from_millis(1)).await;

        assert_eq!(attempt(start + Duration::from_mins(1)), Admission::Admitted);
    }

    #[rstest]
    #[case::futures(HttpScopeProduct::Standard(BinanceProductType::UsdM), 1)]
    #[case::papi(HttpScopeProduct::Papi, 2)]
    #[tokio::test(start_paused = true)]
    async fn test_minute_order_cap_shared_across_proxies(
        #[case] product: HttpScopeProduct,
        #[case] cost: u32,
    ) {
        let url = format!("http://minute-orders-{product:?}.invalid");
        let credential = SigningCredential::new("order-account".to_string(), "secret".to_string());
        let first = new_minute_scope(product, &url, Some("proxy-a"), Some(&credential));

        let other_product = match product {
            HttpScopeProduct::Standard(_) => HttpScopeProduct::Standard(BinanceProductType::CoinM),
            HttpScopeProduct::Papi => HttpScopeProduct::Papi,
        };

        let second = new_minute_scope(other_product, &url, Some("proxy-b"), Some(&credential));
        let client = HttpClient::builder()
            .keyed_quotas(vec![(
                "orders".to_string(),
                Quota::per_minute(NonZeroU32::new(1_200).unwrap()),
            )])
            .build()
            .unwrap();
        let keys = BinanceHttpRateLimitKeys::new("request", 1, &["orders".to_string()], cost);
        let attempt = |scope, seconds| {
            admit_at(scope, &keys, &client, Duration::from_secs(seconds))
                .unwrap()
                .unwrap()
        };

        for _ in 0..1_200 / cost {
            assert_eq!(attempt(&first, 60), Admission::Admitted);
        }

        tokio::time::advance(Duration::from_secs(30)).await;

        assert_eq!(
            attempt(&second, 90),
            Admission::Delay(Duration::from_secs(30))
        );
        assert_eq!(second.ip.lock().quota.as_ref().unwrap().used, 0);
        let request = BinanceHttpRateLimitKeys::new("request", 1, &[], 0);
        assert_eq!(
            admit_at(&second, &request, &client, Duration::from_secs(90))
                .unwrap()
                .unwrap(),
            Admission::Admitted
        );
        tokio::time::advance(Duration::from_secs(30)).await;
        assert_eq!(attempt(&second, 120), Admission::Admitted);
    }

    #[rstest]
    fn test_minute_scope_survives_client_recreation() {
        let url = "http://minute-recreate.invalid";
        // Keep the retained test minute ahead of the wall clock used by registry cleanup
        let minute = duration_since_unix_epoch().as_secs() / SECONDS_IN_MINUTE + 2;
        let wall = Duration::from_secs(minute * SECONDS_IN_MINUTE + 15);
        let client = HttpClient::builder().build().unwrap();
        let keys = BinanceHttpRateLimitKeys::new("request", 6_000, &["orders".to_string()], 1_200);
        let credential = SigningCredential::new("scope-account".to_string(), "secret".to_string());
        let before = new_minute_scope(HttpScopeProduct::Papi, url, None, Some(&credential));
        assert_eq!(
            admit_at(&before, &keys, &client, wall).unwrap().unwrap(),
            Admission::Admitted
        );
        drop(before);

        let after = new_minute_scope(HttpScopeProduct::Papi, url, None, Some(&credential));
        assert_eq!(after.ip.lock().quota.as_ref().unwrap().used, 6_000);
        assert_eq!(
            after
                .orders
                .as_ref()
                .unwrap()
                .lock()
                .quota
                .as_ref()
                .unwrap()
                .used,
            1_200
        );
        assert_eq!(
            admit_at(&after, &keys, &client, wall).unwrap().unwrap(),
            Admission::Delay(Duration::from_secs(45))
        );
    }

    #[rstest]
    fn test_minute_admission_does_not_charge_pending_pacing() {
        let backoff = new_minute_scope(
            HttpScopeProduct::Papi,
            "http://minute-pending.invalid",
            None,
            None,
        );
        let wall = Duration::from_secs(60);
        let pending = backoff.poll_admission((3_000, 0), false, None, || wall, || Poll::Pending);
        let client = HttpClient::builder().build().unwrap();
        let keys = BinanceHttpRateLimitKeys::new("request", 6_000, &[], 0);

        assert!(pending.is_pending());
        assert_eq!(
            admit_at(&backoff, &keys, &client, wall).unwrap().unwrap(),
            Admission::Admitted
        );
    }

    #[rstest]
    fn test_minute_admission_rejects_cost_above_capacity() {
        let backoff = new_minute_scope(
            HttpScopeProduct::Standard(BinanceProductType::Spot),
            "http://minute-over-cap.invalid",
            None,
            None,
        );
        let wall = Duration::from_secs(60);
        let result = backoff.poll_admission(
            (1_201, 0),
            false,
            None,
            || wall,
            || panic!("Pacing should not consume impossible minute cost"),
        );

        assert!(
            matches!(result, Poll::Ready(Err(HttpClientError::Error(message)))
            if message == "Rate limit reservation weight 1201 exceeds burst capacity 1200")
        );
    }

    #[rstest]
    #[case::spot_weight(HttpScopeProduct::Standard(BinanceProductType::Spot), 1_200, 0, None)]
    #[case::futures_weight(HttpScopeProduct::Standard(BinanceProductType::UsdM), 2_400, 0, None)]
    #[case::futures_orders(HttpScopeProduct::Standard(BinanceProductType::CoinM), 0, 1_200, None)]
    #[case::futures_fallback(
        HttpScopeProduct::Standard(BinanceProductType::UsdM),
        0,
        1_200,
        Some(BinanceProductType::Spot)
    )]
    #[case::papi_weight(HttpScopeProduct::Papi, 6_000, 0, None)]
    #[case::papi_orders(HttpScopeProduct::Papi, 0, 1_200, None)]
    #[tokio::test]
    async fn test_rest_command_checks_minute_quota(
        #[case] product: HttpScopeProduct,
        #[case] weight: u32,
        #[case] orders: u32,
        #[case] product_override: Option<BinanceProductType>,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/minute-command", listener.local_addr().unwrap());
        let credential =
            SigningCredential::new("local-key".to_string(), "local-secret".to_string());
        let backoff = new_minute_scope(product, &url, None, Some(&credential));
        // Seed usage ahead of the live wall clock to make the scope wiring check deterministic
        let minute = duration_since_unix_epoch().as_secs() / SECONDS_IN_MINUTE + 2;
        let wall = Duration::from_secs(minute * SECONDS_IN_MINUTE);
        let seed = backoff.poll_admission(
            (weight, orders),
            true,
            None,
            || wall,
            || Poll::Ready(Ok(())),
        );

        assert!(matches!(seed, Poll::Ready(Ok(Admission::Admitted))));

        let key = Some("local-key".to_string());
        let secret = Some("local-secret".to_string());
        let environment = BinanceEnvironment::Live;

        let command = async {
            match product {
                HttpScopeProduct::Standard(BinanceProductType::Spot) => {
                    let client = BinanceRawSpotHttpClient::new(
                        environment,
                        key,
                        secret,
                        Some(url),
                        None,
                        None,
                        None,
                    )
                    .unwrap();
                    matches!(
                        client.delete_signed("order", None::<&()>).await,
                        Err(BinanceSpotHttpError::RateLimitBlocked)
                    )
                }
                HttpScopeProduct::Standard(product) => {
                    let client = BinanceRawFuturesHttpClient::new(
                        product_override.unwrap_or(product),
                        environment,
                        key,
                        secret,
                        Some(url),
                        None,
                        None,
                        None,
                    )
                    .unwrap();

                    let result: Result<serde_json::Value, _> = if orders > 0 {
                        client.post("order", None::<&()>, None, true, true).await
                    } else {
                        client
                            .request_delete("order", None::<&()>, true, false)
                            .await
                    };

                    matches!(result, Err(BinanceFuturesHttpError::RateLimitBlocked))
                }
                HttpScopeProduct::Papi => {
                    let client = BinanceRawPapiHttpClient::new(
                        environment,
                        key,
                        secret,
                        Some(url),
                        None,
                        None,
                        None,
                    )
                    .unwrap();

                    let (path, check_orders) = if orders > 0 {
                        ("margin/order/oco", true)
                    } else {
                        ("margin/repay-debt", false)
                    };

                    let result: Result<serde_json::Value, _> =
                        client.post(path, None::<&()>, true, check_orders).await;
                    matches!(result, Err(BinancePapiHttpError::RateLimitBlocked))
                }
            }
        };

        let blocked = tokio::select! {
            result = command => result,
            _ = listener.accept() => panic!("Minute quota allowed a connection"),
            () = tokio::time::sleep(Duration::from_secs(5)) => panic!("Command admission timed out"),
        };
        assert!(blocked);
    }

    #[tokio::test(start_paused = true)]
    async fn test_minute_read_waits_until_rollover() {
        let backoff = new_minute_scope(
            HttpScopeProduct::Papi,
            "http://minute-read-wait.invalid",
            None,
            None,
        );
        let client = HttpClient::builder()
            .default_quota(Quota::per_minute(NonZeroU32::new(6_000).unwrap()))
            .build()
            .unwrap();
        let keys = BinanceHttpRateLimitKeys::new("request", 3_000, &[], 0);
        let wall = Duration::from_secs(60);

        for _ in 0..2 {
            assert_eq!(
                admit_at(&backoff, &keys, &client, wall).unwrap().unwrap(),
                Admission::Admitted
            );
        }

        tokio::time::advance(Duration::from_secs(59)).await;
        let start = Instant::now();
        let clock = || Duration::from_secs(119) + start.elapsed();
        let mut pacing = pin!(client.await_rate_limits(Some(&keys.pacing)));
        let mut read = pin!(await_admission(
            |cx| backoff.poll_admission((keys.weight, 0), false, None, clock, || pacing
                .as_mut()
                .poll(cx)),
            true,
        ));

        assert!(read.as_mut().now_or_never().is_none());
        tokio::time::advance(Duration::from_millis(999)).await;
        assert!(read.as_mut().now_or_never().is_none());
        tokio::time::advance(Duration::from_millis(1)).await;

        assert!(
            tokio::time::timeout(Duration::from_millis(1), read)
                .await
                .unwrap()
                .unwrap()
        );
        let state = backoff.ip.lock();
        let quota = state.quota.as_ref().unwrap();
        assert_eq!(quota.minute, 2);
        assert_eq!(quota.used, 3_000);
    }

    #[tokio::test(start_paused = true)]
    async fn test_rest_get_waits_for_minute_quota_before_dispatch() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/minute-read", listener.local_addr().unwrap());
        let backoff = new_minute_scope(
            HttpScopeProduct::Standard(BinanceProductType::Spot),
            &url,
            None,
            None,
        );

        let client = BinanceSpotHttpClient::new(
            BinanceEnvironment::Live,
            get_atomic_clock_realtime(),
            None,
            None,
            Some(url),
            None,
            None,
            None,
        )
        .unwrap()
        .with_retry_config(RetryConfig {
            max_retries: 0,
            operation_timeout_ms: Some(65_000),
            ..Default::default()
        });

        let start = duration_since_unix_epoch().as_secs() / SECONDS_IN_MINUTE;
        let wall = Duration::from_secs((start + 2) * SECONDS_IN_MINUTE);
        let seed = backoff.poll_admission((1_200, 0), false, None, || wall, || Poll::Ready(Ok(())));
        assert!(matches!(seed, Poll::Ready(Ok(Admission::Admitted))));

        let mut request = pin!(client.inner().get("ping", None::<&()>));
        tokio::select! {
            result = &mut request => panic!("Read completed before rollover: {result:?}"),
            _ = listener.accept() => panic!("Read dispatched before rollover"),
            () = tokio::time::sleep(Duration::from_secs(1)) => {}
        }

        // Expire the test's charged window before releasing the request's paused timer
        let current = duration_since_unix_epoch().as_secs() / SECONDS_IN_MINUTE;
        backoff.ip.lock().quota.as_mut().unwrap().minute = current - 1;
        let app = Router::new().route("/minute-read/api/v3/ping", get(|| async { "ok" }));
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        tokio::time::advance(Duration::from_secs(59)).await;
        tokio::time::resume();

        let response = tokio::time::timeout(Duration::from_secs(5), request).await;
        server.abort();

        assert_eq!(response.unwrap().unwrap(), b"ok");
        assert_eq!(backoff.ip.lock().quota.as_ref().unwrap().used, 1);
    }

    #[rstest]
    fn test_minute_charge_uses_the_window_after_pacing() {
        let backoff = new_minute_scope(
            HttpScopeProduct::Papi,
            "http://minute-pacing-rollover.invalid",
            None,
            None,
        );
        let mut clock = [Duration::from_millis(119_999), Duration::from_secs(120)].into_iter();
        let admitted = backoff.poll_admission(
            (3_000, 0),
            false,
            None,
            || clock.next().unwrap(),
            || Poll::Ready(Ok(())),
        );

        assert!(matches!(admitted, Poll::Ready(Ok(Admission::Admitted))));
        let state = backoff.ip.lock();
        let quota = state.quota.as_ref().unwrap();
        assert_eq!(quota.minute, 2);
        assert_eq!(quota.used, 3_000);
    }

    #[rstest]
    fn test_minute_quota_pruning_retains_the_previous_window() {
        let mut quota = MinuteQuota::new(6_000);
        quota.charge(2, 6_000);

        let state = HttpScopeState {
            quota: Some(quota),
            ..Default::default()
        };

        let now = Instant::now();

        assert!(state.is_active(now, 3));
        assert!(!state.is_active(now, 4));
    }

    #[rstest]
    fn test_minute_quota_blocks_clock_rollback_into_prior_window() {
        let mut quota = MinuteQuota::new(6_000);
        quota.charge(2, 3_000);

        assert_eq!(
            quota.delay(Duration::from_secs(117), 3_000).unwrap(),
            Duration::from_secs(3)
        );
        assert_eq!(
            quota.delay(Duration::from_secs(120), 3_000).unwrap(),
            Duration::ZERO
        );
    }

    #[rstest]
    fn test_minute_ip_exhaustion_allows_zero_weight_order() {
        let credential = SigningCredential::new("orders-key".to_string(), "secret".to_string());
        let backoff = new_minute_scope(
            HttpScopeProduct::Standard(BinanceProductType::UsdM),
            "http://zero-weight-order.invalid",
            None,
            Some(&credential),
        );
        let client = HttpClient::builder().build().unwrap();
        let wall = Duration::from_secs(60);
        let weight = BinanceHttpRateLimitKeys::new("request", 2_400, &[], 0);
        let order = BinanceHttpRateLimitKeys::new("request", 0, &["orders".to_string()], 1);
        assert_eq!(
            admit_at(&backoff, &weight, &client, wall).unwrap().unwrap(),
            Admission::Admitted
        );

        let order_admission = admit_at(&backoff, &order, &client, wall).unwrap().unwrap();

        assert_eq!(order_admission, Admission::Admitted);
        assert_eq!(backoff.ip.lock().quota.as_ref().unwrap().used, 2_400);
        assert_eq!(
            backoff
                .orders
                .as_ref()
                .unwrap()
                .lock()
                .quota
                .as_ref()
                .unwrap()
                .used,
            1
        );
    }

    #[rstest]
    #[case::spot(BinanceProductType::Spot, 5000, 250, 1)]
    #[case::spot_deep(BinanceProductType::Spot, 7500, 500, 1)]
    #[case::spot_deep_retry(BinanceProductType::Spot, 7500, 500, 2)]
    #[case::usd_m(BinanceProductType::UsdM, 1000, 250, 1)]
    #[case::coin_m(BinanceProductType::CoinM, 1000, 250, 1)]
    #[tokio::test]
    async fn test_depth_retry_reacquires_snapshot_weight(
        #[case] product: BinanceProductType,
        #[case] limit: u32,
        #[case] reservation: u32,
        #[case] expected_requests: u32,
    ) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let backoff =
            BinanceHttpBackoff::new(product, BinanceEnvironment::Live, Some(&url), None, None);
        let charges = Arc::new(Mutex::new(Vec::new()));
        let captured = charges.clone();
        let ip = backoff.ip.clone();

        let app = Router::new().fallback(get(move || {
            let captured = captured.clone();
            let ip = ip.clone();
            async move {
                let quota = ip.lock();
                let quota = quota.quota.as_ref().unwrap();
                let mut charges = captured.lock();
                let used_before = charges
                    .last()
                    .filter(|(minute, _, _)| *minute == quota.minute)
                    .map_or(0, |(_, used, _)| *used);
                charges.push((quota.minute, quota.used, quota.used - used_before));

                if charges.len() == 1 {
                    (StatusCode::SERVICE_UNAVAILABLE, "retry").into_response()
                } else {
                    (StatusCode::OK, r#"{"lastUpdateId":42,"bids":[],"asks":[]}"#).into_response()
                }
            }
        }));

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let config = RetryConfig {
            max_retries: 1,
            initial_delay_ms: 1,
            max_delay_ms: 1,
            jitter_ms: 0,
            operation_timeout_ms: Some(if expected_requests == 2 { 5000 } else { 250 }),
            ..retry_config()
        };

        let pacer = Arc::new(SnapshotPacer::new(
            NonZeroU32::new(reservation * 2 * expected_requests).unwrap(),
        ));

        let permit = pacer.acquire(reservation).await;
        let clock = get_atomic_clock_realtime();

        if product == BinanceProductType::Spot {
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
                        limit: Some(limit),
                    },
                    permit,
                )
                .await;

            if expected_requests == 2 {
                assert_eq!(result.unwrap().last_update_id, 42);
            } else {
                assert!(
                    matches!(result, Err(BinanceSpotHttpError::Timeout(message)) if message == "Request exceeded 250ms")
                );
            }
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
                        limit: Some(limit),
                    },
                    permit,
                )
                .await;

            assert!(
                matches!(result, Err(BinanceFuturesHttpError::Timeout(message)) if message == "Request exceeded 250ms")
            );
        }

        server.abort();

        let weights: Vec<_> = charges
            .lock()
            .iter()
            .map(|(_, _, weight)| *weight)
            .collect();
        assert_eq!(weights.len(), expected_requests as usize);

        if product == BinanceProductType::Spot {
            assert_eq!(weights, vec![reservation; expected_requests as usize]);
        }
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

        assert_eq!(
            check_cooldown(&backoff, false),
            Some(Duration::from_secs(8))
        );
        assert_eq!(check_cooldown(&backoff, true), Some(Duration::from_secs(8)));

        tokio::time::advance(Duration::from_secs(8)).await;

        assert_eq!(check_cooldown(&backoff, false), Some(Duration::ZERO));
        assert_eq!(check_cooldown(&backoff, true), Some(Duration::ZERO));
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
            .admit(
                &client,
                BinanceHttpRateLimitKeys::new("request", 1, &[], 0),
                false,
                false,
            )
            .await;
        let elapsed = start.elapsed();
        tokio::time::advance(Duration::from_secs(1)).await;
        let admitted = backoff
            .admit(
                &client,
                BinanceHttpRateLimitKeys::new("request", 1, &[], 0),
                false,
                false,
            )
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
        let result = backoff
            .admit(
                &client,
                BinanceHttpRateLimitKeys::new("request", 2, &[], 0),
                false,
                wait,
            )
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
                .admit(
                    &client,
                    BinanceHttpRateLimitKeys::new("request", 1, &[], 0),
                    false,
                    true,
                )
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

        let waiter = tokio::spawn(async move {
            other
                .admit(
                    &client,
                    BinanceHttpRateLimitKeys::new("request", 0, &[], 0),
                    false,
                    true,
                )
                .await
        });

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
    #[case::missing_throttle(429, None, Some(Duration::ZERO))]
    #[case::zero_throttle(429, Some(Duration::ZERO), Some(Duration::ZERO))]
    #[case::missing_ban(418, None, None)]
    #[case::unrepresentable_ban(418, Some(Duration::MAX), None)]
    #[case::unrepresentable_throttle(429, Some(Duration::MAX), None)]
    #[tokio::test(start_paused = true)]
    async fn test_backoff_missing_or_unrepresentable_expiry(
        #[case] status: u16,
        #[case] delay: Option<Duration>,
        #[case] expected: Option<Duration>,
    ) {
        let backoff = BinanceHttpBackoff {
            ip: Arc::default(),
            orders: None,
        };

        backoff.observe(status, None, delay);
        let before = check_cooldown(&backoff, false);
        backoff.observe(200, None, None);
        backoff.observe(429, None, Some(Duration::ZERO));

        assert_eq!(before, expected);
        assert_eq!(check_cooldown(&backoff, false), expected);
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

        assert_eq!(
            check_cooldown(&backoff, false),
            Some(Duration::from_secs(2))
        );
        assert_eq!(check_cooldown(&backoff, true), Some(Duration::from_secs(7)));
    }
}
