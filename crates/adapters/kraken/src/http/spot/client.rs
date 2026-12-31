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

//! HTTP client for the Kraken Spot REST API.

use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    num::NonZeroU32,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use indexmap::IndexMap;
use jiff::Timestamp;
use nautilus_common::cache::InstrumentLookupError;
use nautilus_core::{
    AtomicMap, AtomicTime, Params, UUID4, datetime::NANOSECONDS_IN_SECOND, nanos::UnixNanos,
    time::get_atomic_clock_realtime,
};
use nautilus_model::{
    data::{Bar, BarType, BookOrder, TradeTick},
    enums::{
        AccountType, AvgPxReconciliation, BookType, CurrencyType, MarketStatusAction, OrderSide,
        OrderType, PositionSide, TimeInForce, TriggerType,
    },
    events::AccountState,
    identifiers::{AccountId, ClientOrderId, InstrumentId, Symbol, TradeId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use nautilus_network::{
    ConnectionUrl,
    http::{
        HttpClient, HttpRedirectPolicy, HttpResponse, Method, create_standard_nautilus_headers,
    },
    ratelimiter::quota::Quota,
    retry::{RetryConfig, RetryError, RetryManager},
};
use parking_lot::RwLock;
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{models::*, query::*};
use crate::{
    common::{
        consts::{
            KRAKEN_ALTNAME_KEY, KRAKEN_LEVERAGE_TIERS_KEY, KRAKEN_OFLAG_POST_ONLY,
            KRAKEN_OFLAG_QUOTE_QUANTITY, KRAKEN_VENUE, NAUTILUS_KRAKEN_BROKER_ID,
        },
        credential::KrakenCredential,
        enums::{
            KrakenAssetClass, KrakenEnvironment, KrakenOrderSide, KrakenOrderType,
            KrakenProductType, product_type_from_symbol,
        },
        parse::{
            bar_type_to_spot_interval, echoed_client_order_id, normalize_currency_code,
            normalize_spot_symbol, parse_bar, parse_fill_report, parse_order_status_report,
            parse_spot_instrument, parse_tokenized_instrument, parse_trade_tick_from_array,
            parse_venue_order_id, truncate_cl_ord_id,
        },
        urls::get_kraken_http_base_url,
    },
    http::{
        apply_count_limit,
        coverage::ReportCoverage,
        error::{
            KrakenBatchOrderError, KrakenHttpError, KrakenSubmitOrderError,
            kraken_http_should_retry,
        },
    },
};

/// Default Kraken Spot REST API rate limit (requests per second).
pub const KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND: u32 = 5;

/// Caps offset pagination for report reads.
///
/// The loops below advance an offset until the venue returns an empty page. A venue that kept
/// returning a non-empty page would otherwise leave a startup reconciliation read spinning, which
/// is worse than failing it. Mirrors the cap OKX applies to its own pagination.
const MAX_REPORT_PAGES: usize = 500;

const KRAKEN_GLOBAL_RATE_KEY: &str = "kraken:spot:global";

/// Maximum orders per batch cancel request for Kraken Spot API.
const BATCH_CANCEL_LIMIT: usize = 50;

/// Maximum orders per batch submit request for Kraken Spot API.
const BATCH_SUBMIT_LIMIT: usize = 15;

/// Maximum trade IDs per `QueryTrades` request for Kraken Spot API.
const QUERY_TRADES_LIMIT: usize = 20;

/// Padding around an order's open/close timestamps when falling back to `TradesHistory`.
const ORDER_FILL_LOOKBACK_PAD_SECS: u64 = 60;

/// Raw HTTP client for low-level Kraken Spot API operations.
///
/// This client handles request/response operations with the Kraken Spot API,
/// returning venue-specific response types. It does not parse to Nautilus domain types.
pub struct KrakenSpotRawHttpClient {
    base_url: ConnectionUrl,
    client: HttpClient,
    credential: Option<KrakenCredential>,
    retry_manager: RetryManager<KrakenHttpError>,
    cancellation_token: RwLock<CancellationToken>,
    clock: &'static AtomicTime,
    /// Mutex to serialize authenticated requests, ensuring nonces arrive at Kraken in order
    auth_mutex: tokio::sync::Mutex<()>,
}

impl Default for KrakenSpotRawHttpClient {
    fn default() -> Self {
        Self::new(
            KrakenEnvironment::Live,
            None,
            60,
            None,
            None,
            None,
            None,
            KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND,
        )
        .expect("Failed to create default KrakenSpotRawHttpClient")
    }
}

impl Debug for KrakenSpotRawHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(KrakenSpotRawHttpClient))
            .field("base_url", &self.base_url)
            .field("has_credentials", &self.credential.is_some())
            .finish()
    }
}

impl KrakenSpotRawHttpClient {
    /// Creates a new [`KrakenSpotRawHttpClient`].
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        environment: KrakenEnvironment,
        base_url_override: Option<String>,
        timeout_secs: u64,
        max_retries: Option<u32>,
        retry_delay_ms: Option<u64>,
        retry_delay_max_ms: Option<u64>,
        proxy_url: Option<String>,
        max_requests_per_second: u32,
    ) -> anyhow::Result<Self> {
        let retry_config = RetryConfig {
            max_retries: max_retries.unwrap_or(3),
            initial_delay_ms: retry_delay_ms.unwrap_or(1000),
            max_delay_ms: retry_delay_max_ms.unwrap_or(10_000),
            backoff_factor: 2.0,
            jitter_ms: 1000,
            operation_timeout_ms: Some(60_000),
            immediate_first: false,
            max_elapsed_ms: Some(180_000),
        };

        let retry_manager = RetryManager::new(retry_config);

        let base_url = base_url_override.unwrap_or_else(|| {
            get_kraken_http_base_url(KrakenProductType::Spot, environment).to_string()
        });

        Ok(Self {
            base_url: base_url.into(),
            client: HttpClient::builder()
                .headers(Self::default_headers())
                .keyed_quotas(Self::rate_limiter_quotas(max_requests_per_second)?)
                .default_quota(Self::default_quota(max_requests_per_second)?)
                .timeout_secs(timeout_secs)
                .maybe_proxy_url(proxy_url)
                .build()
                .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?,
            credential: None,
            retry_manager,
            cancellation_token: RwLock::new(CancellationToken::new()),
            clock: get_atomic_clock_realtime(),
            auth_mutex: tokio::sync::Mutex::new(()),
        })
    }

    /// Creates a new [`KrakenSpotRawHttpClient`] with credentials.
    #[expect(clippy::too_many_arguments)]
    pub fn with_credentials(
        api_key: String,
        api_secret: String,
        environment: KrakenEnvironment,
        base_url_override: Option<String>,
        timeout_secs: u64,
        max_retries: Option<u32>,
        retry_delay_ms: Option<u64>,
        retry_delay_max_ms: Option<u64>,
        proxy_url: Option<String>,
        max_requests_per_second: u32,
    ) -> anyhow::Result<Self> {
        let retry_config = RetryConfig {
            max_retries: max_retries.unwrap_or(3),
            initial_delay_ms: retry_delay_ms.unwrap_or(1000),
            max_delay_ms: retry_delay_max_ms.unwrap_or(10_000),
            backoff_factor: 2.0,
            jitter_ms: 1000,
            operation_timeout_ms: Some(60_000),
            immediate_first: false,
            max_elapsed_ms: Some(180_000),
        };

        let retry_manager = RetryManager::new(retry_config);

        let base_url = base_url_override.unwrap_or_else(|| {
            get_kraken_http_base_url(KrakenProductType::Spot, environment).to_string()
        });

        Ok(Self {
            base_url: base_url.into(),
            client: HttpClient::builder()
                .redirect_policy(HttpRedirectPolicy::Reject)
                .headers(Self::default_headers())
                .keyed_quotas(Self::rate_limiter_quotas(max_requests_per_second)?)
                .default_quota(Self::default_quota(max_requests_per_second)?)
                .timeout_secs(timeout_secs)
                .maybe_proxy_url(proxy_url)
                .build()
                .map_err(|e| anyhow::anyhow!("Failed to create HTTP client: {e}"))?,
            credential: Some(KrakenCredential::new(api_key, api_secret)),
            retry_manager,
            cancellation_token: RwLock::new(CancellationToken::new()),
            clock: get_atomic_clock_realtime(),
            auth_mutex: tokio::sync::Mutex::new(()),
        })
    }

    /// Generates a unique nonce for Kraken Spot API requests.
    ///
    /// Uses `AtomicTime` for strict monotonicity. The nanosecond timestamp
    /// guarantees uniqueness even for rapid consecutive calls.
    fn generate_nonce(&self) -> u64 {
        self.clock.get_time_ns().as_u64()
    }

    /// Returns the base URL for this client.
    pub fn base_url(&self) -> &str {
        self.base_url.expose()
    }

    /// Returns the credential for this client, if set.
    pub fn credential(&self) -> Option<&KrakenCredential> {
        self.credential.as_ref()
    }

    /// Cancels all pending HTTP requests.
    pub fn cancel_all_requests(&self) {
        self.cancellation_token.read().cancel();
    }

    /// Replaces the canceled token so requests can proceed after reconnect.
    pub fn reset_cancellation_token(&self) {
        *self.cancellation_token.write() = CancellationToken::new();
    }

    /// Returns a clone of the current cancellation token.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.read().clone()
    }

    fn default_headers() -> HashMap<String, String> {
        create_standard_nautilus_headers().into_iter().collect()
    }

    fn default_quota(max_requests_per_second: u32) -> anyhow::Result<Quota> {
        let burst = NonZeroU32::new(max_requests_per_second).unwrap_or(
            NonZeroU32::new(KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND).expect("non-zero"),
        );
        Quota::per_second(burst).ok_or_else(|| {
            anyhow::anyhow!(
                "Invalid max_requests_per_second: {max_requests_per_second} exceeds maximum"
            )
        })
    }

    fn rate_limiter_quotas(max_requests_per_second: u32) -> anyhow::Result<Vec<(String, Quota)>> {
        Ok(vec![(
            KRAKEN_GLOBAL_RATE_KEY.to_string(),
            Self::default_quota(max_requests_per_second)?,
        )])
    }

    fn rate_limit_keys(endpoint: &str) -> Vec<String> {
        let normalized = endpoint.split('?').next().unwrap_or(endpoint);
        let route = format!("kraken:spot:{normalized}");
        vec![KRAKEN_GLOBAL_RATE_KEY.to_string(), route]
    }

    fn sign_spot(
        &self,
        path: &str,
        nonce: u64,
        params: &HashMap<String, String>,
    ) -> anyhow::Result<(HashMap<String, String>, String)> {
        let credential = self
            .credential
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("Missing credentials"))?;

        let (signature, post_data) = credential.sign_spot(path, nonce, params)?;

        let mut headers = HashMap::new();
        headers.insert("API-Key".to_string(), credential.api_key().to_string());
        headers.insert("API-Sign".to_string(), signature);

        Ok((headers, post_data))
    }

    async fn send_request<T: DeserializeOwned>(
        &self,
        method: Method,
        endpoint: &str,
        body: Option<Vec<u8>>,
        authenticate: bool,
    ) -> anyhow::Result<KrakenResponse<T>, KrakenHttpError> {
        self.send_request_with_body(method, endpoint, RequestBody::Form(body), authenticate)
            .await
    }

    #[allow(
        dead_code,
        reason = "TradeVolume transport retained for account fee-rate follow-up"
    )]
    async fn send_json_request<T: DeserializeOwned, P: Serialize>(
        &self,
        method: Method,
        endpoint: &str,
        params: &P,
        authenticate: bool,
    ) -> anyhow::Result<KrakenResponse<T>, KrakenHttpError> {
        let body = serde_json::to_value(params).map_err(|e| {
            KrakenHttpError::RequestNotStarted(format!("Failed to encode request params: {e}"))
        })?;

        self.send_request_with_body(method, endpoint, RequestBody::Json(body), authenticate)
            .await
    }

    async fn send_request_with_body<T: DeserializeOwned>(
        &self,
        method: Method,
        endpoint: &str,
        body: RequestBody,
        authenticate: bool,
    ) -> anyhow::Result<KrakenResponse<T>, KrakenHttpError> {
        // Serialize authenticated requests to ensure nonces arrive at Kraken in order.
        // Without this, concurrent requests can race through the network and arrive
        // out-of-order, causing "Invalid nonce" errors.
        let _guard = if authenticate {
            Some(self.auth_mutex.lock().await)
        } else {
            None
        };

        let endpoint = endpoint.to_string();
        let method_clone = method.clone();
        let body_clone = body.clone();

        let operation = || {
            let method = method_clone.clone();
            let body = body_clone.clone();
            let endpoint = endpoint.clone();
            async move {
                self.send_request_attempt(method, &endpoint, body, authenticate, None)
                    .await
            }
        };

        let should_retry = kraken_http_should_retry;
        let create_error = |error: RetryError| KrakenHttpError::NetworkError(error.to_string());

        let cancellation_token = self.cancellation_token();

        self.retry_manager
            .invocation(&endpoint, operation, should_retry, create_error)
            .cancellation_token(&cancellation_token)
            .execute()
            .await
    }

    async fn send_request_once<T: DeserializeOwned>(
        &self,
        method: Method,
        endpoint: &str,
        body: Option<Vec<u8>>,
        authenticate: bool,
    ) -> anyhow::Result<KrakenResponse<T>, KrakenHttpError> {
        let cancellation_token = self.cancellation_token();
        let _guard = if authenticate {
            Some(self.lock_order_request(&cancellation_token).await?)
        } else {
            None
        };

        self.send_request_attempt(
            method,
            endpoint,
            RequestBody::Form(body),
            authenticate,
            Some(&cancellation_token),
        )
        .await
    }

    async fn lock_order_request(
        &self,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<tokio::sync::MutexGuard<'_, ()>, KrakenHttpError> {
        if cancellation_token.is_cancelled() {
            return Err(KrakenHttpError::RequestNotStarted(
                "Request canceled before transport invocation".to_string(),
            ));
        }

        tokio::select! {
            biased;
            () = cancellation_token.cancelled() => Err(KrakenHttpError::RequestNotStarted(
                "Request canceled before transport invocation".to_string(),
            )),
            guard = self.auth_mutex.lock() => Ok(guard),
        }
    }

    async fn send_request_attempt<T: DeserializeOwned>(
        &self,
        method: Method,
        endpoint: &str,
        body: RequestBody,
        authenticate: bool,
        cancellation_token: Option<&CancellationToken>,
    ) -> anyhow::Result<KrakenResponse<T>, KrakenHttpError> {
        let mut headers = Self::default_headers();

        let (final_body, content_type) = match (authenticate, body) {
            (true, RequestBody::Form(body)) => {
                let nonce = self.generate_nonce();
                log::debug!("Generated nonce {nonce} for {endpoint}");

                let params: HashMap<String, String> = if let Some(ref body_bytes) = body {
                    let body_str = std::str::from_utf8(body_bytes).map_err(|e| {
                        KrakenHttpError::RequestNotStarted(format!(
                            "Invalid UTF-8 in request body: {e}"
                        ))
                    })?;

                    serde_urlencoded::from_str(body_str).map_err(|e| {
                        KrakenHttpError::RequestNotStarted(format!(
                            "Failed to parse request params: {e}"
                        ))
                    })?
                } else {
                    HashMap::new()
                };

                let (auth_headers, post_data) =
                    self.sign_spot(endpoint, nonce, &params).map_err(|e| {
                        KrakenHttpError::RequestNotStarted(format!("Failed to sign request: {e}"))
                    })?;

                headers.extend(auth_headers);

                (
                    Some(post_data.into_bytes()),
                    "application/x-www-form-urlencoded",
                )
            }
            (true, RequestBody::Json(mut body)) => {
                let nonce = self.generate_nonce();
                log::debug!("Generated nonce {nonce} for {endpoint}");

                let body = body.as_object_mut().ok_or_else(|| {
                    KrakenHttpError::RequestNotStarted(
                        "Authenticated JSON request body must be an object".to_string(),
                    )
                })?;

                body.insert("nonce".to_string(), serde_json::json!(nonce.to_string()));

                let body = serde_json::to_string(body).map_err(|e| {
                    KrakenHttpError::RequestNotStarted(format!(
                        "Failed to serialize request body: {e}"
                    ))
                })?;

                let credential = self.credential.as_ref().ok_or_else(|| {
                    KrakenHttpError::RequestNotStarted("Missing credentials".to_string())
                })?;

                let signature = credential
                    .sign_spot_json(endpoint, nonce, &body)
                    .map_err(|e| {
                        KrakenHttpError::RequestNotStarted(format!("Failed to sign request: {e}"))
                    })?;

                headers.insert("API-Key".to_string(), credential.api_key().to_string());
                headers.insert("API-Sign".to_string(), signature);
                (Some(body.into_bytes()), "application/json")
            }
            (false, RequestBody::Form(body)) => (body, "application/x-www-form-urlencoded"),
            (false, RequestBody::Json(body)) => {
                let body = serde_json::to_vec(&body).map_err(|e| {
                    KrakenHttpError::RequestNotStarted(format!(
                        "Failed to serialize request body: {e}"
                    ))
                })?;

                (Some(body), "application/json")
            }
        };

        if method == Method::POST {
            headers.insert("Content-Type".to_string(), content_type.to_string());
        }

        let response = if let Some(cancellation_token) = cancellation_token {
            self.send_order_request(method, endpoint, headers, final_body, cancellation_token)
                .await?
        } else {
            let url = format!("{}{endpoint}", self.base_url.expose());
            let rate_limit_keys = Self::rate_limit_keys(endpoint);
            self.client
                .request(
                    method,
                    url,
                    None,
                    Some(headers),
                    final_body,
                    None,
                    Some(rate_limit_keys),
                )
                .await
                .map_err(|e| {
                    KrakenHttpError::NetworkError(format!(
                        "Request to {} failed: {e}",
                        self.base_url.origin()
                    ))
                })?
        };

        let status = response.status.as_u16();
        if status >= 400 {
            let body = String::from_utf8_lossy(&response.body).to_string();

            let http_error = if status == 401 || status == 403 {
                KrakenHttpError::AuthenticationError(format!("HTTP error {status}: {body}"))
            } else {
                KrakenHttpError::NetworkError(format!("HTTP error {status}: {body}"))
            };

            return Err(http_error);
        }

        let response_text = String::from_utf8(response.body.to_vec()).map_err(|e| {
            KrakenHttpError::ParseError(format!("Failed to parse response as UTF-8: {e}"))
        })?;

        let kraken_response: KrakenResponse<T> =
            serde_json::from_str(&response_text).map_err(|e| {
                KrakenHttpError::ParseError(format!("Failed to deserialize response: {e}"))
            })?;

        if !kraken_response.error.is_empty() {
            return Err(KrakenHttpError::ApiError(kraken_response.error));
        }

        Ok(kraken_response)
    }

    async fn send_order_request(
        &self,
        method: Method,
        endpoint: &str,
        headers: HashMap<String, String>,
        body: Option<Vec<u8>>,
        cancellation_token: &CancellationToken,
    ) -> anyhow::Result<HttpResponse, KrakenHttpError> {
        if cancellation_token.is_cancelled() {
            return Err(KrakenHttpError::RequestNotStarted(
                "Request canceled before transport invocation".to_string(),
            ));
        }

        let request_started = AtomicBool::new(false);
        let url = format!("{}{endpoint}", self.base_url.expose());
        let rate_limit_keys = Self::rate_limit_keys(endpoint);

        let request = async {
            request_started.store(true, Ordering::Relaxed);
            self.client
                .request(
                    method,
                    url,
                    None,
                    Some(headers),
                    body,
                    None,
                    Some(rate_limit_keys),
                )
                .await
        };

        tokio::pin!(request);

        tokio::select! {
            biased;
            () = cancellation_token.cancelled() => {
                if request_started.load(Ordering::Relaxed) {
                    Err(KrakenHttpError::NetworkError(
                        "Request canceled after transport invocation".to_string(),
                    ))
                } else {
                    Err(KrakenHttpError::RequestNotStarted(
                        "Request canceled before transport invocation".to_string(),
                    ))
                }
            }
            response = &mut request => response
                .map_err(|e| KrakenHttpError::NetworkError(format!("Request to {} failed: {e}", self.base_url.origin()))),
        }
    }

    /// Requests the server time from Kraken.
    pub async fn get_server_time(&self) -> anyhow::Result<ServerTime, KrakenHttpError> {
        let response: KrakenResponse<ServerTime> = self
            .send_request(Method::GET, "/0/public/Time", None, false)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in server time response".to_string())
        })
    }

    /// Requests the system status from Kraken.
    pub async fn get_system_status(&self) -> anyhow::Result<SystemStatus, KrakenHttpError> {
        let response: KrakenResponse<SystemStatus> = self
            .send_request(Method::GET, "/0/public/SystemStatus", None, false)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in system status response".to_string())
        })
    }

    /// Requests tradable asset pairs from Kraken.
    ///
    /// When `aclass_base` is `None`, the Kraken API defaults to `"currency"` (crypto pairs).
    /// Pass `"tokenized_asset"` to fetch tokenized equities (xStocks).
    pub async fn get_asset_pairs(
        &self,
        pairs: Option<Vec<String>>,
        aclass_base: Option<&str>,
    ) -> anyhow::Result<AssetPairsResponse, KrakenHttpError> {
        let mut params = Vec::new();
        if let Some(pairs) = pairs {
            params.push(format!("pair={}", pairs.join(",")));
        }

        if let Some(aclass) = aclass_base {
            params.push(format!("aclass_base={aclass}"));
        }

        let endpoint = if params.is_empty() {
            "/0/public/AssetPairs".to_string()
        } else {
            format!("/0/public/AssetPairs?{}", params.join("&"))
        };

        let response: KrakenResponse<AssetPairsResponse> = self
            .send_request(Method::GET, &endpoint, None, false)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in asset pairs response".to_string())
        })
    }

    /// Requests ticker information for asset pairs.
    pub async fn get_ticker(
        &self,
        pairs: Vec<String>,
        asset_class: Option<KrakenAssetClass>,
    ) -> anyhow::Result<TickerResponse, KrakenHttpError> {
        let mut endpoint = format!("/0/public/Ticker?pair={}", pairs.join(","));
        if let Some(aclass) = asset_class {
            endpoint.push_str(&format!("&asset_class={aclass}"));
        }

        let response: KrakenResponse<TickerResponse> = self
            .send_request(Method::GET, &endpoint, None, false)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in ticker response".to_string())
        })
    }

    /// Requests OHLC candlestick data for an asset pair.
    pub async fn get_ohlc(
        &self,
        pair: &str,
        interval: Option<u32>,
        since: Option<i64>,
        asset_class: Option<KrakenAssetClass>,
    ) -> anyhow::Result<OhlcResponse, KrakenHttpError> {
        let mut endpoint = format!("/0/public/OHLC?pair={pair}");
        if let Some(aclass) = asset_class {
            endpoint.push_str(&format!("&asset_class={aclass}"));
        }

        if let Some(interval) = interval {
            endpoint.push_str(&format!("&interval={interval}"));
        }

        if let Some(since) = since {
            endpoint.push_str(&format!("&since={since}"));
        }

        let response: KrakenResponse<OhlcResponse> = self
            .send_request(Method::GET, &endpoint, None, false)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in OHLC response".to_string())
        })
    }

    /// Requests order book depth for an asset pair.
    pub async fn get_book_depth(
        &self,
        pair: &str,
        count: Option<u32>,
        asset_class: Option<KrakenAssetClass>,
    ) -> anyhow::Result<OrderBookResponse, KrakenHttpError> {
        let mut endpoint = format!("/0/public/Depth?pair={pair}");
        if let Some(aclass) = asset_class {
            endpoint.push_str(&format!("&asset_class={aclass}"));
        }

        if let Some(count) = count {
            endpoint.push_str(&format!("&count={count}"));
        }

        let response: KrakenResponse<OrderBookResponse> = self
            .send_request(Method::GET, &endpoint, None, false)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in book depth response".to_string())
        })
    }

    /// Requests recent trades for an asset pair.
    pub async fn get_trades(
        &self,
        pair: &str,
        since: Option<String>,
        asset_class: Option<KrakenAssetClass>,
    ) -> anyhow::Result<TradesResponse, KrakenHttpError> {
        let mut endpoint = format!("/0/public/Trades?pair={pair}");
        if let Some(aclass) = asset_class {
            endpoint.push_str(&format!("&asset_class={aclass}"));
        }

        if let Some(since) = since {
            endpoint.push_str(&format!("&since={since}"));
        }

        let response: KrakenResponse<TradesResponse> = self
            .send_request(Method::GET, &endpoint, None, false)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in trades response".to_string())
        })
    }

    /// Requests an authentication token for WebSocket connections.
    pub async fn get_websockets_token(&self) -> anyhow::Result<WebSocketToken, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for GetWebSocketsToken".to_string(),
            ));
        }

        // Kraken documents an empty `result` beside an error, which is no token but must not hide
        // the error from a caller deciding whether to repeat the request
        let response: KrakenResponse<Box<RawValue>> = self
            .send_request(Method::POST, "/0/private/GetWebSocketsToken", None, true)
            .await?;

        let result = response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in websockets token response".to_string())
        })?;

        serde_json::from_str(result.get()).map_err(|e| {
            KrakenHttpError::ParseError(format!("Failed to deserialize websockets token: {e}"))
        })
    }

    /// Requests all open orders (requires authentication).
    pub async fn get_open_orders(
        &self,
        trades: Option<bool>,
        userref: Option<i64>,
    ) -> anyhow::Result<IndexMap<String, SpotOrder>, KrakenHttpError> {
        self.get_open_orders_filtered(SpotOrderParams {
            trades,
            userref,
            ..Default::default()
        })
        .await
    }

    async fn get_open_orders_filtered(
        &self,
        params: SpotOrderParams<'_>,
    ) -> anyhow::Result<IndexMap<String, SpotOrder>, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for OpenOrders".to_string(),
            ));
        }

        let body = params.body()?;

        let response: KrakenResponse<SpotOpenOrdersResult> = self
            .send_request(Method::POST, "/0/private/OpenOrders", body, true)
            .await?;

        let result = response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in open orders response".to_string())
        })?;

        Ok(result.open)
    }

    /// Requests closed orders history (requires authentication).
    pub async fn get_closed_orders(
        &self,
        trades: Option<bool>,
        userref: Option<i64>,
        start: Option<i64>,
        end: Option<i64>,
        ofs: Option<i32>,
        closetime: Option<String>,
    ) -> anyhow::Result<IndexMap<String, SpotOrder>, KrakenHttpError> {
        self.get_closed_orders_filtered(SpotOrderParams {
            trades,
            userref,
            start,
            end,
            ofs,
            closetime: closetime.as_deref(),
            cl_ord_id: None,
        })
        .await
    }

    async fn get_closed_orders_filtered(
        &self,
        params: SpotOrderParams<'_>,
    ) -> anyhow::Result<IndexMap<String, SpotOrder>, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for ClosedOrders".to_string(),
            ));
        }

        let body = params.body()?;

        let response: KrakenResponse<SpotClosedOrdersResult> = self
            .send_request(Method::POST, "/0/private/ClosedOrders", body, true)
            .await?;

        let result = response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in closed orders response".to_string())
        })?;

        Ok(result.closed)
    }

    /// Requests trades history (requires authentication).
    pub async fn get_trades_history(
        &self,
        trade_type: Option<String>,
        trades: Option<bool>,
        start: Option<i64>,
        end: Option<i64>,
        ofs: Option<i32>,
    ) -> anyhow::Result<IndexMap<String, SpotTrade>, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for TradesHistory".to_string(),
            ));
        }

        let mut params = vec![];
        if let Some(type_val) = trade_type {
            params.push(format!("type={type_val}"));
        }

        if let Some(trades_flag) = trades {
            params.push(format!("trades={trades_flag}"));
        }

        if let Some(start_val) = start {
            params.push(format!("start={start_val}"));
        }

        if let Some(end_val) = end {
            params.push(format!("end={end_val}"));
        }

        if let Some(ofs_val) = ofs {
            params.push(format!("ofs={ofs_val}"));
        }

        let body = if params.is_empty() {
            None
        } else {
            Some(params.join("&").into_bytes())
        };

        let response: KrakenResponse<SpotTradesHistoryResult> = self
            .send_request(Method::POST, "/0/private/TradesHistory", body, true)
            .await?;

        let result = response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in trades history response".to_string())
        })?;

        Ok(result.trades)
    }

    /// Requests trade details for up to 20 trade IDs (requires authentication).
    async fn get_query_trades(
        &self,
        txids: &[&str],
    ) -> anyhow::Result<IndexMap<String, SpotTrade>, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for QueryTrades".to_string(),
            ));
        }

        let joined = txids.join(",");
        let params = SpotQueryTradesParams { txid: &joined };
        let encoded = serde_urlencoded::to_string(&params).map_err(|e| {
            KrakenHttpError::RequestNotStarted(format!(
                "Failed to serialize QueryTrades params: {e}"
            ))
        })?;

        let response: KrakenResponse<IndexMap<String, SpotTrade>> = self
            .send_request(
                Method::POST,
                "/0/private/QueryTrades",
                Some(encoded.into_bytes()),
                true,
            )
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in query trades response".to_string())
        })
    }

    /// Submits a new order (requires authentication).
    pub async fn add_order(
        &self,
        params: &KrakenSpotAddOrderParams,
    ) -> anyhow::Result<SpotAddOrderResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::MissingCredentials);
        }

        let param_string = serde_urlencoded::to_string(params).map_err(|e| {
            KrakenHttpError::RequestNotStarted(format!("Failed to encode params: {e}"))
        })?;

        let body = Some(param_string.into_bytes());

        let response: KrakenResponse<SpotAddOrderResponse> = self
            .send_request_once(Method::POST, "/0/private/AddOrder", body, true)
            .await?;

        response
            .result
            .ok_or_else(|| KrakenHttpError::ParseError("Missing result in response".to_string()))
    }

    /// Submits multiple orders in a single batch request (requires authentication).
    pub async fn add_order_batch(
        &self,
        params: &KrakenSpotAddOrderBatchParams,
    ) -> anyhow::Result<SpotAddOrderBatchResponse, KrakenHttpError> {
        let credential = self
            .credential
            .as_ref()
            .ok_or(KrakenHttpError::MissingCredentials)?;

        let cancellation_token = self.cancellation_token();
        let _guard = self.lock_order_request(&cancellation_token).await?;

        let endpoint = "/0/private/AddOrderBatch";
        let nonce = self.generate_nonce();

        let mut json_body = serde_json::json!({
            "nonce": nonce.to_string(),
            "pair": params.pair,
            "orders": params.orders,
        });

        if let Some(aclass) = &params.asset_class {
            json_body["asset_class"] = serde_json::json!(aclass);
        }

        let json_str = serde_json::to_string(&json_body)
            .map_err(|e| KrakenHttpError::RequestNotStarted(format!("Failed to serialize: {e}")))?;

        let signature = credential
            .sign_spot_json(endpoint, nonce, &json_str)
            .map_err(|e| KrakenHttpError::RequestNotStarted(format!("Failed to sign: {e}")))?;

        let mut headers = Self::default_headers();
        headers.insert("API-Key".to_string(), credential.api_key().to_string());
        headers.insert("API-Sign".to_string(), signature);
        headers.insert("Content-Type".to_string(), "application/json".to_string());

        let response = self
            .send_order_request(
                Method::POST,
                endpoint,
                headers,
                Some(json_str.into_bytes()),
                &cancellation_token,
            )
            .await?;

        if !response.status.is_success() {
            return Err(KrakenHttpError::NetworkError(format!(
                "HTTP {:?} for {}",
                response.status, endpoint
            )));
        }

        let parsed: KrakenResponse<SpotAddOrderBatchResponse> =
            serde_json::from_slice(&response.body).map_err(|e| {
                KrakenHttpError::ParseError(format!("Failed to parse JSON response: {e}"))
            })?;

        if !parsed.error.is_empty() {
            return Err(KrakenHttpError::ApiError(parsed.error));
        }

        parsed
            .result
            .ok_or_else(|| KrakenHttpError::ParseError("Missing result in response".to_string()))
    }

    /// Cancels an open order (requires authentication).
    pub async fn cancel_order(
        &self,
        params: &KrakenSpotCancelOrderParams,
    ) -> anyhow::Result<SpotCancelOrderResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::MissingCredentials);
        }

        let param_string = serde_urlencoded::to_string(params)
            .map_err(|e| KrakenHttpError::ParseError(format!("Failed to encode params: {e}")))?;

        let body = Some(param_string.into_bytes());

        let response: KrakenResponse<SpotCancelOrderResponse> = self
            .send_request_once(Method::POST, "/0/private/CancelOrder", body, true)
            .await?;

        response
            .result
            .ok_or_else(|| KrakenHttpError::ParseError("Missing result in response".to_string()))
    }

    /// Cancels multiple orders in a single batch request (max 50 orders).
    pub async fn cancel_order_batch(
        &self,
        params: &KrakenSpotCancelOrderBatchParams,
    ) -> anyhow::Result<SpotCancelOrderBatchResponse, KrakenHttpError> {
        let credential = self
            .credential
            .as_ref()
            .ok_or(KrakenHttpError::MissingCredentials)?;

        // Serialize authenticated requests to ensure nonces arrive at Kraken in order
        let _guard = self.auth_mutex.lock().await;

        let endpoint = "/0/private/CancelOrderBatch";
        let nonce = self.generate_nonce();

        // CancelOrderBatch uses JSON body with nonce included
        let mut json_body = serde_json::json!({ "nonce": nonce.to_string() });

        // Kraken keys transaction IDs and client order IDs separately, and rejects empty arrays.
        if !params.orders.is_empty() {
            json_body["orders"] = serde_json::json!(params.orders);
        }

        if !params.cl_ord_ids.is_empty() {
            json_body["cl_ord_ids"] = serde_json::json!(params.cl_ord_ids);
        }

        let json_str = serde_json::to_string(&json_body)
            .map_err(|e| KrakenHttpError::ParseError(format!("Failed to serialize: {e}")))?;

        let signature = credential
            .sign_spot_json(endpoint, nonce, &json_str)
            .map_err(|e| KrakenHttpError::RequestNotStarted(format!("Failed to sign: {e}")))?;

        let mut headers = Self::default_headers();
        headers.insert("API-Key".to_string(), credential.api_key().to_string());
        headers.insert("API-Sign".to_string(), signature);
        headers.insert("Content-Type".to_string(), "application/json".to_string());

        let url = format!("{}{endpoint}", self.base_url.expose());
        let rate_limit_keys = Self::rate_limit_keys(endpoint);

        let response = self
            .client
            .request(
                Method::POST,
                url,
                None,
                Some(headers),
                Some(json_str.into_bytes()),
                None,
                Some(rate_limit_keys),
            )
            .await
            .map_err(|e| {
                KrakenHttpError::NetworkError(format!(
                    "Request to {} failed: {e}",
                    self.base_url.origin()
                ))
            })?;

        if response.status.as_u16() >= 400 {
            let status = response.status.as_u16();
            let body = String::from_utf8_lossy(&response.body).to_string();

            if status == 401 || status == 403 {
                return Err(KrakenHttpError::AuthenticationError(format!(
                    "HTTP error {status}: {body}"
                )));
            }

            return Err(KrakenHttpError::NetworkError(format!(
                "HTTP error {status}: {body}"
            )));
        }

        let response_text = String::from_utf8(response.body.to_vec())
            .map_err(|e| KrakenHttpError::ParseError(format!("Invalid UTF-8: {e}")))?;

        let kraken_response: KrakenResponse<SpotCancelOrderBatchResponse> =
            serde_json::from_str(&response_text).map_err(|e| {
                KrakenHttpError::ParseError(format!("Failed to parse response: {e}"))
            })?;

        if !kraken_response.error.is_empty() {
            return Err(KrakenHttpError::ApiError(kraken_response.error));
        }

        kraken_response
            .result
            .ok_or_else(|| KrakenHttpError::ParseError("Missing result in response".to_string()))
    }

    /// Cancels all open orders (requires authentication).
    pub async fn cancel_all_orders(
        &self,
    ) -> anyhow::Result<SpotCancelOrderResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::MissingCredentials);
        }

        let response: KrakenResponse<SpotCancelOrderResponse> = self
            .send_request_once(Method::POST, "/0/private/CancelAll", None, true)
            .await?;

        response
            .result
            .ok_or_else(|| KrakenHttpError::ParseError("Missing result in response".to_string()))
    }

    /// Edits an existing order (cancel and replace).
    pub async fn edit_order(
        &self,
        params: &KrakenSpotEditOrderParams,
    ) -> anyhow::Result<SpotEditOrderResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for editing orders".to_string(),
            ));
        }

        let param_string = serde_urlencoded::to_string(params)
            .map_err(|e| KrakenHttpError::ParseError(format!("Failed to encode params: {e}")))?;

        let body = Some(param_string.into_bytes());

        let response: KrakenResponse<SpotEditOrderResponse> = self
            .send_request_once(Method::POST, "/0/private/EditOrder", body, true)
            .await?;

        response
            .result
            .ok_or_else(|| KrakenHttpError::ParseError("Missing result in response".to_string()))
    }

    /// Amends an existing order in-place (no cancel/replace).
    pub async fn amend_order(
        &self,
        params: &KrakenSpotAmendOrderParams,
    ) -> anyhow::Result<SpotAmendOrderResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::MissingCredentials);
        }

        let param_string = serde_urlencoded::to_string(params).map_err(|e| {
            KrakenHttpError::RequestNotStarted(format!("Failed to encode params: {e}"))
        })?;

        let body = Some(param_string.into_bytes());

        let response: KrakenResponse<SpotAmendOrderResponse> = self
            .send_request_once(Method::POST, "/0/private/AmendOrder", body, true)
            .await?;

        response
            .result
            .ok_or_else(|| KrakenHttpError::ParseError("Missing result in response".to_string()))
    }

    /// Requests account balances (requires authentication).
    pub async fn get_balance(&self) -> anyhow::Result<BalanceResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for Balance".to_string(),
            ));
        }

        let response: KrakenResponse<BalanceResponse> = self
            .send_request(Method::POST, "/0/private/Balance", None, true)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in balance response".to_string())
        })
    }

    /// Requests account balances including held amounts (requires authentication).
    ///
    /// Unlike [`Self::get_balance`], which reports only total wallet amounts, this additionally
    /// reports `hold_trade`: the portion of each balance Kraken has reserved against resting
    /// orders. Required to populate `locked` on cash balances.
    pub async fn get_balance_ex(&self) -> anyhow::Result<BalanceExResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for BalanceEx".to_string(),
            ));
        }

        let response: KrakenResponse<BalanceExResponse> = self
            .send_request(Method::POST, "/0/private/BalanceEx", None, true)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in extended balance response".to_string())
        })
    }

    /// Requests margin account summary (requires authentication).
    ///
    /// Unlike `get_balance` which returns per-currency wallet amounts, this returns margin
    /// accounting metrics: used margin, free margin, equity, all denominated in `asset`
    /// (defaults to `"ZUSD"` when `None`). Only meaningful for spot margin accounts.
    pub async fn get_trade_balance(
        &self,
        asset: Option<&str>,
    ) -> anyhow::Result<TradeBalanceResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for TradeBalance".to_string(),
            ));
        }

        let params = asset.map(|a| SpotTradeBalanceParams {
            asset: Some(a.to_string()),
        });

        let body = params
            .as_ref()
            .and_then(|p| serde_urlencoded::to_string(p).ok())
            .map(|s| s.into_bytes());

        let response: KrakenResponse<TradeBalanceResponse> = self
            .send_request(Method::POST, "/0/private/TradeBalance", body, true)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in TradeBalance response".to_string())
        })
    }

    #[allow(
        dead_code,
        reason = "TradeVolume endpoint retained for account fee-rate follow-up"
    )]
    async fn get_trade_volume(
        &self,
        params: &SpotTradeVolumeParams,
    ) -> anyhow::Result<SpotTradeVolumeResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::MissingCredentials);
        }

        let response: KrakenResponse<SpotTradeVolumeResponse> = self
            .send_json_request(Method::POST, "/0/private/TradeVolume", params, true)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in TradeVolume response".to_string())
        })
    }

    /// Requests open spot margin positions (requires authentication).
    pub async fn get_open_positions(
        &self,
        params: &SpotOpenPositionsParams,
    ) -> anyhow::Result<SpotOpenPositionsResponse, KrakenHttpError> {
        if self.credential.is_none() {
            return Err(KrakenHttpError::AuthenticationError(
                "API credentials required for OpenPositions".to_string(),
            ));
        }

        let body = serde_urlencoded::to_string(params)
            .ok()
            .filter(|s| !s.is_empty())
            .map(|s| s.into_bytes());

        let response: KrakenResponse<SpotOpenPositionsResponse> = self
            .send_request(Method::POST, "/0/private/OpenPositions", body, true)
            .await?;

        response.result.ok_or_else(|| {
            KrakenHttpError::ParseError("Missing result in OpenPositions response".to_string())
        })
    }
}

impl SpotOrderParams<'_> {
    fn body(&self) -> Result<Option<Vec<u8>>, KrakenHttpError> {
        let encoded = serde_urlencoded::to_string(self).map_err(|e| {
            KrakenHttpError::RequestNotStarted(format!("Failed to serialize order filters: {e}"))
        })?;
        Ok((!encoded.is_empty()).then(|| encoded.into_bytes()))
    }
}

#[derive(Clone)]
enum RequestBody {
    Form(Option<Vec<u8>>),
    Json(serde_json::Value),
}

#[allow(
    dead_code,
    reason = "TradeVolume request types retained for account fee-rate follow-up"
)]
#[derive(Clone, Serialize)]
struct SpotTradeVolumeParams {
    pair: SpotTradeVolumePairs,
}

#[allow(
    dead_code,
    reason = "TradeVolume request types retained for account fee-rate follow-up"
)]
#[derive(Clone, Serialize)]
#[serde(untagged)]
enum SpotTradeVolumePairs {
    Names(String),
    Classified(Vec<SpotTradeVolumePair>),
}

#[allow(
    dead_code,
    reason = "TradeVolume request types retained for account fee-rate follow-up"
)]
#[derive(Clone, Serialize)]
struct SpotTradeVolumePair {
    asset: String,
    aclass: SpotTradeVolumeAssetClass,
}

#[allow(
    dead_code,
    reason = "TradeVolume request types retained for account fee-rate follow-up"
)]
#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
enum SpotTradeVolumeAssetClass {
    EquityPair,
}

pub(crate) type SpotBatchOrder = (
    InstrumentId,
    ClientOrderId,
    OrderSide,
    OrderType,
    Quantity,
    TimeInForce,
    Option<UnixNanos>,
    Option<Price>,
    Option<Price>,
    Option<TriggerType>,
    Option<Decimal>,
    Option<Decimal>,
    bool,
    bool,
    bool,
    Option<Quantity>,
    Option<u16>,
);

/// How much of `ClosedOrders` a spot order read requested.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum ClosedOrdersScope {
    /// Every closed order was requested without time bounds.
    #[default]
    All,
    /// `ClosedOrders` was bounded by `start` and/or `end`.
    Window {
        /// Earliest `opentm` guaranteed not to be excluded by `start` (`None` when `start` is
        /// omitted or negative).
        start_included_from: Option<UnixNanos>,
        /// Whether an `end` bound was sent (can hide newer closed orders).
        has_end: bool,
    },
    /// `ClosedOrders` was not read (`open_only = true`).
    Skipped,
}

impl ClosedOrdersScope {
    fn from_bounds(start_ts: Option<i64>, end_ts: Option<i64>) -> Self {
        if start_ts.is_none() && end_ts.is_none() {
            return Self::All;
        }

        // Kraken's `start` is an exclusive whole-second Unix timestamp, so orders placed at or
        // before `start_ts` (and up to the end of that second if truncated) can be omitted.
        let start_included_from = start_ts.and_then(|secs| {
            u64::try_from(secs).ok().map(|secs| {
                UnixNanos::from(secs.saturating_add(1).saturating_mul(NANOSECONDS_IN_SECOND))
            })
        });

        Self::Window {
            start_included_from,
            has_end: end_ts.is_some(),
        }
    }

    #[must_use]
    pub(crate) fn could_miss_order_from(self, earliest_match: UnixNanos) -> bool {
        match self {
            Self::All => false,
            Self::Skipped => true,
            Self::Window {
                start_included_from,
                has_end,
            } => has_end || start_included_from.is_some_and(|bound| earliest_match < bound),
        }
    }
}

/// Order status reports from a spot read, with what the read covered.
#[derive(Default)]
pub(crate) struct SpotOrderReports {
    pub(crate) reports: Vec<OrderStatusReport>,
    report_indices: AHashMap<VenueOrderId, usize>,
    /// A `cl_ord_id` is only a hint until the execution client checks the order cache.
    pub(crate) echoes: AHashMap<VenueOrderId, ClientOrderId>,
    /// Trade IDs carried on each order row (`trades=true`), keyed by venue order ID.
    pub(crate) order_trades: AHashMap<VenueOrderId, Vec<String>>,
    /// Venue order IDs whose row carried a positive `closetm` timestamp.
    pub(crate) order_has_close_time: AHashSet<VenueOrderId>,
    pub(crate) coverage: ReportCoverage,
    pub(crate) closed_scope: ClosedOrdersScope,
    /// The Kraken order type of each open order read. A report's order type cannot tell a
    /// trailing stop from a fixed one.
    pub(crate) open_order_types: Vec<(VenueOrderId, KrakenOrderType)>,
}

impl SpotOrderReports {
    fn push(&mut self, report: OrderStatusReport, order: SpotOrder) {
        let txid = report.venue_order_id;

        if let Some(echoed) = echoed_client_order_id(order.cl_ord_id.as_deref()) {
            self.echoes.insert(txid, echoed);
        }

        if let Some(trades) = order.trades
            && !trades.is_empty()
        {
            self.order_trades.insert(txid, trades);
        } else if report.order_status.is_closed() {
            self.order_trades.remove(&txid);
        }

        if order.closetm.is_some_and(|t| t > 0.0) {
            self.order_has_close_time.insert(txid);
        } else if report.order_status.is_closed() {
            self.order_has_close_time.remove(&txid);
        }

        if let Some(&idx) = self.report_indices.get(&txid) {
            self.reports[idx] = report;
        } else {
            self.report_indices.insert(txid, self.reports.len());
            self.reports.push(report);
        }
    }

    fn skip(&mut self, order_id: &str) {
        self.coverage.skip(order_id);

        if let Ok(txid) = VenueOrderId::new_checked(order_id)
            && let Some(idx) = self.report_indices.remove(&txid)
        {
            self.reports.swap_remove(idx);

            if let Some(moved) = self.reports.get(idx) {
                self.report_indices.insert(moved.venue_order_id, idx);
            }

            self.echoes.remove(&txid);
            self.order_trades.remove(&txid);
            self.order_has_close_time.remove(&txid);
            self.open_order_types.retain(|(id, _)| *id != txid);
        }
    }
}

/// High-level HTTP client for the Kraken Spot REST API.
///
/// This client wraps the raw client and provides Nautilus domain types.
/// It maintains an instrument cache and uses it to parse venue responses
/// into Nautilus domain objects.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.kraken", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.kraken")
)]
pub struct KrakenSpotHttpClient {
    pub(crate) inner: Arc<KrakenSpotRawHttpClient>,
    pub(crate) instruments_cache: Arc<AtomicMap<Ustr, InstrumentAny>>,
    /// Maps a Kraken `altname` to the `AssetPairs` key used as the instrument `raw_symbol`.
    ///
    /// Kraken spells the same pair two ways: `OpenPositions` returns the key (`XXBTZUSD`) while
    /// `OpenOrders` and `TradesHistory` return the altname (`XBTUSD`). The altname is not derivable
    /// from a cached instrument, because `normalize_spot_symbol` rewrites Kraken's currency codes,
    /// so it is captured from `AssetPairs` while the definitions are in hand.
    pair_aliases: Arc<AtomicMap<Ustr, Ustr>>,
    leverage_tiers_cache: LeverageTiersCache,
    clock: &'static AtomicTime,
    cache_initialized: Arc<AtomicBool>,
}

pub(crate) struct SpotInstrumentSnapshot {
    pub(crate) instruments: Vec<InstrumentAny>,
    pairs: AssetPairsResponse,
    tokenized_pairs: AssetPairsResponse,
}

impl Clone for KrakenSpotHttpClient {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            instruments_cache: self.instruments_cache.clone(),
            pair_aliases: self.pair_aliases.clone(),
            leverage_tiers_cache: self.leverage_tiers_cache.clone(),
            cache_initialized: self.cache_initialized.clone(),
            clock: self.clock,
        }
    }
}

impl Default for KrakenSpotHttpClient {
    fn default() -> Self {
        Self::new(
            KrakenEnvironment::Live,
            None,
            60,
            None,
            None,
            None,
            None,
            KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND,
        )
        .expect("Failed to create default KrakenSpotHttpClient")
    }
}

impl Debug for KrakenSpotHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(KrakenSpotHttpClient))
            .field("inner", &self.inner)
            .finish()
    }
}

impl KrakenSpotHttpClient {
    /// Creates a new [`KrakenSpotHttpClient`].
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        environment: KrakenEnvironment,
        base_url_override: Option<String>,
        timeout_secs: u64,
        max_retries: Option<u32>,
        retry_delay_ms: Option<u64>,
        retry_delay_max_ms: Option<u64>,
        proxy_url: Option<String>,
        max_requests_per_second: u32,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner: Arc::new(KrakenSpotRawHttpClient::new(
                environment,
                base_url_override,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                proxy_url,
                max_requests_per_second,
            )?),
            instruments_cache: Arc::new(AtomicMap::new()),
            pair_aliases: Arc::new(AtomicMap::new()),
            leverage_tiers_cache: Arc::new(AtomicMap::new()),
            cache_initialized: Arc::new(AtomicBool::new(false)),
            clock: get_atomic_clock_realtime(),
        })
    }

    /// Creates a new [`KrakenSpotHttpClient`] with credentials.
    #[expect(clippy::too_many_arguments)]
    pub fn with_credentials(
        api_key: String,
        api_secret: String,
        environment: KrakenEnvironment,
        base_url_override: Option<String>,
        timeout_secs: u64,
        max_retries: Option<u32>,
        retry_delay_ms: Option<u64>,
        retry_delay_max_ms: Option<u64>,
        proxy_url: Option<String>,
        max_requests_per_second: u32,
    ) -> anyhow::Result<Self> {
        Ok(Self {
            inner: Arc::new(KrakenSpotRawHttpClient::with_credentials(
                api_key,
                api_secret,
                environment,
                base_url_override,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                proxy_url,
                max_requests_per_second,
            )?),
            instruments_cache: Arc::new(AtomicMap::new()),
            pair_aliases: Arc::new(AtomicMap::new()),
            leverage_tiers_cache: Arc::new(AtomicMap::new()),
            cache_initialized: Arc::new(AtomicBool::new(false)),
            clock: get_atomic_clock_realtime(),
        })
    }

    /// Creates a new [`KrakenSpotHttpClient`] loading credentials from environment variables.
    ///
    /// Looks for `KRAKEN_SPOT_API_KEY` and `KRAKEN_SPOT_API_SECRET`.
    ///
    /// Note: Kraken Spot does not have a testnet/demo environment.
    ///
    /// Falls back to unauthenticated client if credentials are not set.
    #[expect(clippy::too_many_arguments)]
    pub fn from_env(
        environment: KrakenEnvironment,
        base_url_override: Option<String>,
        timeout_secs: u64,
        max_retries: Option<u32>,
        retry_delay_ms: Option<u64>,
        retry_delay_max_ms: Option<u64>,
        proxy_url: Option<String>,
        max_requests_per_second: u32,
    ) -> anyhow::Result<Self> {
        if let Some(credential) = KrakenCredential::from_env_spot() {
            let (api_key, api_secret) = credential.into_parts();
            Self::with_credentials(
                api_key,
                api_secret,
                environment,
                base_url_override,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                proxy_url,
                max_requests_per_second,
            )
        } else {
            Self::new(
                environment,
                base_url_override,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                proxy_url,
                max_requests_per_second,
            )
        }
    }

    /// Cancels all pending HTTP requests.
    pub fn cancel_all_requests(&self) {
        self.inner.cancel_all_requests();
    }

    /// Replaces the canceled token so requests can proceed after reconnect.
    pub fn reset_cancellation_token(&self) {
        self.inner.reset_cancellation_token();
    }

    /// Returns a clone of the current cancellation token.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.inner.cancellation_token()
    }

    /// Caches an instrument for symbol lookup.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        let symbol = instrument.symbol().inner();

        if let InstrumentAny::TokenizedAsset(current) = &instrument
            && let Some(InstrumentAny::TokenizedAsset(previous)) =
                self.instruments_cache.get_cloned(&symbol)
            && previous.id == current.id
            && previous.base_currency == current.base_currency
            && previous.quote_currency == current.quote_currency
            && previous.raw_symbol != current.raw_symbol
        {
            self.pair_aliases
                .insert(previous.raw_symbol.inner(), current.raw_symbol.inner());
        }

        self.record_instrument_aliases(std::slice::from_ref(&instrument));

        if let Some(tiers) = instrument
            .info()
            .and_then(|info| info.get(KRAKEN_LEVERAGE_TIERS_KEY))
            .and_then(|value| serde::Deserialize::deserialize(value).ok())
        {
            self.leverage_tiers_cache
                .insert(instrument.raw_symbol().inner(), tiers);
        }

        self.instruments_cache.insert(symbol, instrument);
        self.cache_initialized.store(true, Ordering::Release);
    }

    /// Caches multiple instruments for symbol lookup.
    pub fn cache_instruments(&self, instruments: &[InstrumentAny]) {
        self.record_instrument_aliases(instruments);
        self.instruments_cache.rcu(|m| {
            for instrument in instruments {
                m.insert(instrument.symbol().inner(), instrument.clone());
            }
        });

        self.cache_initialized.store(true, Ordering::Release);
    }

    /// Records the altname each instrument carries, so a client fed through the cache APIs can
    /// resolve altname-spelled rows without the `AssetPairs` response.
    fn record_instrument_aliases(&self, instruments: &[InstrumentAny]) {
        let aliases: Vec<(Ustr, Ustr)> = instruments
            .iter()
            .filter_map(|instrument| {
                let altname = instrument.info()?.get_str(KRAKEN_ALTNAME_KEY)?;
                Some((Ustr::from(altname), instrument.raw_symbol().inner()))
            })
            .collect();

        if aliases.is_empty() {
            return;
        }

        self.pair_aliases.rcu(|m| {
            for (altname, pair_name) in &aliases {
                m.insert(*altname, *pair_name);
            }
        });
    }

    /// Gets an instrument from the cache by symbol.
    pub fn get_cached_instrument(&self, symbol: &Ustr) -> Option<InstrumentAny> {
        self.instruments_cache.get_cloned(symbol)
    }

    /// Records equivalent pair names against the key used by the instrument.
    ///
    /// Only differing spellings are stored, so a key is never shadowed by another pair's altname.
    fn record_pair_aliases(&self, pairs: &AssetPairsResponse, accepts: impl Fn(&str) -> bool) {
        let aliases: Vec<(Ustr, Ustr)> = pairs
            .iter()
            .filter_map(|(pair_name, definition)| {
                let altname = definition.altname;
                if altname.as_str() == pair_name {
                    return None;
                }

                if Self::has_canonical_tokenized_pair(pairs, pair_name, definition) {
                    accepts(altname.as_str()).then(|| (Ustr::from(pair_name), altname))
                } else {
                    accepts(pair_name).then(|| (altname, Ustr::from(pair_name)))
                }
            })
            .collect();

        if aliases.is_empty() {
            return;
        }

        self.pair_aliases.rcu(|m| {
            for (altname, pair_name) in &aliases {
                m.insert(*altname, *pair_name);
            }
        });
    }

    fn has_canonical_tokenized_pair(
        pairs: &AssetPairsResponse,
        pair_name: &str,
        definition: &AssetPairInfo,
    ) -> bool {
        definition.aclass_base == KrakenAssetClass::TokenizedAsset
            && pair_name != definition.altname.as_str()
            && pairs
                .get(definition.altname.as_str())
                .is_some_and(|canonical| {
                    canonical.wsname == definition.wsname
                        && canonical.altname == definition.altname
                        && canonical.base == definition.base
                        && canonical.quote == definition.quote
                })
    }

    /// Resolves a cached instrument from whichever spelling Kraken used for the pair.
    ///
    /// Matches the `AssetPairs` key first so a key always wins, then falls back to the altname
    /// recorded by [`Self::record_pair_aliases`].
    fn get_instrument_by_raw_symbol(&self, raw_symbol: &str) -> Option<InstrumentAny> {
        let instruments = self.instruments_cache.load();
        if let Some(instrument) = instruments
            .values()
            .find(|inst| inst.raw_symbol().as_str() == raw_symbol)
        {
            return Some(instrument.clone());
        }

        let pair_name = self.pair_aliases.get_cloned(&Ustr::from(raw_symbol))?;
        instruments
            .values()
            .find(|inst| inst.raw_symbol().inner() == pair_name)
            .cloned()
    }

    fn generate_ts_init(&self) -> UnixNanos {
        self.clock.get_time_ns()
    }

    // Kraken requires `asset_class=tokenized_asset` on every request that references a tokenized pair.
    fn asset_class_for(instrument: &InstrumentAny) -> Option<KrakenAssetClass> {
        if matches!(instrument, InstrumentAny::TokenizedAsset(_)) {
            Some(KrakenAssetClass::TokenizedAsset)
        } else {
            None
        }
    }

    /// Requests an authentication token for WebSocket connections.
    pub async fn get_websockets_token(&self) -> anyhow::Result<WebSocketToken, KrakenHttpError> {
        self.inner.get_websockets_token().await
    }

    /// Requests tradable instruments from Kraken.
    ///
    /// When `pairs` is `None` (loading all), also fetches tokenized asset pairs
    /// (xStocks) and merges them with the default currency pairs.
    pub async fn request_instruments(
        &self,
        pairs: Option<Vec<String>>,
    ) -> anyhow::Result<Vec<InstrumentAny>, KrakenHttpError> {
        let snapshot = self.fetch_instruments(pairs).await?;
        self.record_pair_aliases(&snapshot.pairs, |_| true);
        self.record_pair_aliases(&snapshot.tokenized_pairs, |_| true);
        self.cache_leverage_tiers(&snapshot.pairs, &snapshot.instruments);
        Ok(snapshot.instruments)
    }

    pub(crate) async fn fetch_instruments(
        &self,
        pairs: Option<Vec<String>>,
    ) -> anyhow::Result<SpotInstrumentSnapshot, KrakenHttpError> {
        let ts_init = self.generate_ts_init();
        let asset_pairs = self.inner.get_asset_pairs(pairs.clone(), None).await?;

        let mut instruments: Vec<InstrumentAny> = asset_pairs
            .iter()
            .filter_map(|(pair_name, definition)| {
                match parse_spot_instrument(pair_name, definition, ts_init, ts_init) {
                    Ok(instrument) => Some(instrument),
                    Err(e) => {
                        log::warn!("Failed to parse instrument {pair_name}: {e}");
                        None
                    }
                }
            })
            .collect();

        // Also fetch tokenized asset pairs (xStocks). When loading all pairs this
        // picks up tokenized equities; when loading specific pairs it covers the
        // case where the requested symbols are tokenized assets.
        let tokenized_pairs = match self
            .inner
            .get_asset_pairs(pairs, Some("tokenized_asset"))
            .await
        {
            Ok(tokenized_pairs) => {
                if !tokenized_pairs.is_empty() {
                    log::debug!("Fetched {} tokenized asset pairs", tokenized_pairs.len());
                }

                let legacy_pairs: AHashMap<_, _> = tokenized_pairs
                    .iter()
                    .filter(|(name, definition)| {
                        Self::has_canonical_tokenized_pair(&tokenized_pairs, name, definition)
                    })
                    .map(|(name, definition)| (definition.altname, name))
                    .collect();

                let tokenized_instruments: Vec<InstrumentAny> = tokenized_pairs
                    .iter()
                    .filter_map(|(pair_name, definition)| {
                        if Self::has_canonical_tokenized_pair(
                            &tokenized_pairs,
                            pair_name,
                            definition,
                        ) {
                            return None;
                        }

                        match parse_tokenized_instrument(pair_name, definition, ts_init, ts_init) {
                            Ok(mut instrument) => {
                                if let InstrumentAny::TokenizedAsset(asset) = &mut instrument
                                    && let Some(name) = legacy_pairs.get(&definition.altname)
                                {
                                    let mut info: IndexMap<_, _> = asset
                                        .info
                                        .iter()
                                        .flat_map(Params::borrowed_entries)
                                        .map(|(key, value)| (key.clone(), value.clone()))
                                        .collect();
                                    info.insert(
                                        KRAKEN_ALTNAME_KEY.to_owned(),
                                        (*name).clone().into(),
                                    );
                                    asset.info = Some(Params::new(info));
                                }

                                Some(instrument)
                            }
                            Err(e) => {
                                log::warn!("Failed to parse tokenized instrument {pair_name}: {e}");
                                None
                            }
                        }
                    })
                    .collect();

                instruments.extend(tokenized_instruments);
                tokenized_pairs
            }
            Err(e) => {
                log::warn!("Failed to fetch tokenized asset pairs: {e}");
                AssetPairsResponse::new()
            }
        };

        Ok(SpotInstrumentSnapshot {
            instruments,
            pairs: asset_pairs,
            tokenized_pairs,
        })
    }

    pub(crate) fn cache_instrument_snapshot(
        &self,
        snapshot: &SpotInstrumentSnapshot,
        accepted: &[InstrumentAny],
    ) {
        let symbols: AHashSet<_> = accepted.iter().map(|i| i.raw_symbol().inner()).collect();
        self.record_pair_aliases(&snapshot.pairs, |symbol| {
            symbols.contains(&Ustr::from(symbol))
        });

        self.record_pair_aliases(&snapshot.tokenized_pairs, |symbol| {
            symbols.contains(&Ustr::from(symbol))
        });

        self.cache_leverage_tiers(&snapshot.pairs, accepted);
        self.cache_instruments(accepted);
    }

    fn cache_leverage_tiers(&self, pairs: &AssetPairsResponse, instruments: &[InstrumentAny]) {
        let tiers: Vec<_> = instruments
            .iter()
            .filter(|instrument| !matches!(instrument, InstrumentAny::TokenizedAsset(_)))
            .filter_map(|instrument| {
                let symbol = instrument.raw_symbol().inner();
                pairs.get(symbol.as_str()).map(|definition| {
                    (
                        symbol,
                        (
                            definition.leverage_buy.clone(),
                            definition.leverage_sell.clone(),
                        ),
                    )
                })
            })
            .collect();

        if !tiers.is_empty() {
            self.leverage_tiers_cache
                .rcu(|cache| cache.extend(tiers.iter().cloned()));
        }
    }

    /// Requests the current market status for Kraken Spot instruments.
    ///
    /// Fetches both regular and tokenized asset pairs. The call returns an error if
    /// either fetch fails so callers can avoid emitting partial snapshots that would
    /// otherwise cause the missing tokenized symbols to be diffed as removed.
    pub async fn request_instrument_statuses(
        &self,
        pairs: Option<Vec<String>>,
    ) -> anyhow::Result<AHashMap<InstrumentId, MarketStatusAction>, KrakenHttpError> {
        let asset_pairs = self.inner.get_asset_pairs(pairs.clone(), None).await?;
        let mut statuses = collect_spot_statuses(&asset_pairs);

        let tokenized_pairs = self
            .inner
            .get_asset_pairs(pairs, Some("tokenized_asset"))
            .await?;
        statuses.extend(collect_spot_statuses(&tokenized_pairs));

        Ok(statuses)
    }

    /// Requests historical trades for an instrument.
    pub async fn request_trades(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u64>,
    ) -> anyhow::Result<Vec<TradeTick>, KrakenHttpError> {
        let instrument = self
            .get_cached_instrument(&instrument_id.symbol.inner())
            .ok_or_else(|| {
                KrakenHttpError::ParseError(
                    InstrumentLookupError::not_found(instrument_id).to_string(),
                )
            })?;

        let raw_symbol = instrument.raw_symbol().to_string();
        let asset_class = Self::asset_class_for(&instrument);
        let ts_init = self.generate_ts_init();

        // Kraken trades API expects nanoseconds since epoch as string
        let since = start.map(|dt| u64::try_from(dt.as_nanosecond()).unwrap_or(0).to_string());
        let response = self
            .inner
            .get_trades(&raw_symbol, since, asset_class)
            .await?;

        let end_ns = end.map(|dt| u64::try_from(dt.as_nanosecond()).unwrap_or(0));
        let mut trades = Vec::new();

        for (_pair_name, trade_arrays) in &response.data {
            for trade_array in trade_arrays {
                match parse_trade_tick_from_array(trade_array, &instrument, ts_init) {
                    Ok(trade_tick) => {
                        if let Some(end_nanos) = end_ns
                            && trade_tick.ts_event.as_u64() > end_nanos
                        {
                            continue;
                        }

                        trades.push(trade_tick);
                    }
                    Err(e) => {
                        log::warn!("Failed to parse trade tick: {e}");
                    }
                }
            }
        }

        // Count-only keeps the most recent `limit` trades, not the oldest
        apply_count_limit(&mut trades, start, limit);

        Ok(trades)
    }

    /// Requests historical bars/OHLC data for an instrument.
    pub async fn request_bars(
        &self,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u64>,
    ) -> anyhow::Result<Vec<Bar>, KrakenHttpError> {
        let instrument_id = bar_type.instrument_id();

        let instrument = self
            .get_cached_instrument(&instrument_id.symbol.inner())
            .ok_or_else(|| {
                KrakenHttpError::ParseError(
                    InstrumentLookupError::not_found(instrument_id).to_string(),
                )
            })?;

        let raw_symbol = instrument.raw_symbol().to_string();
        let asset_class = Self::asset_class_for(&instrument);
        let ts_init = self.generate_ts_init();

        let interval = Some(
            bar_type_to_spot_interval(bar_type)
                .map_err(|e| KrakenHttpError::ParseError(e.to_string()))?,
        );

        // Kraken OHLC API expects Unix timestamp in seconds
        let since = start.map(|dt| dt.as_second());
        let end_ns = end.map(|dt| u64::try_from(dt.as_nanosecond()).unwrap_or(0));
        let response = self
            .inner
            .get_ohlc(&raw_symbol, interval, since, asset_class)
            .await?;

        let mut bars = Vec::new();

        for (_pair_name, ohlc_arrays) in &response.data {
            for ohlc_array in ohlc_arrays {
                if ohlc_array.len() < 8 {
                    let len = ohlc_array.len();
                    log::warn!("OHLC array too short: {len}");
                    continue;
                }

                let ohlc = OhlcData {
                    time: ohlc_array[0].as_i64().unwrap_or(0),
                    open: ohlc_array[1].as_str().unwrap_or("0").to_string(),
                    high: ohlc_array[2].as_str().unwrap_or("0").to_string(),
                    low: ohlc_array[3].as_str().unwrap_or("0").to_string(),
                    close: ohlc_array[4].as_str().unwrap_or("0").to_string(),
                    vwap: ohlc_array[5].as_str().unwrap_or("0").to_string(),
                    volume: ohlc_array[6].as_str().unwrap_or("0").to_string(),
                    count: ohlc_array[7].as_i64().unwrap_or(0),
                };

                match parse_bar(&ohlc, &instrument, bar_type, ts_init) {
                    Ok(bar) => {
                        if let Some(end_nanos) = end_ns
                            && bar.ts_event.as_u64() > end_nanos
                        {
                            continue;
                        }

                        bars.push(bar);
                    }
                    Err(e) => {
                        log::warn!("Failed to parse bar: {e}");
                    }
                }
            }
        }

        // Kraken returns the page oldest-first; keep the most recent `limit`
        // bars for count-only requests rather than the oldest (issue #4254).
        apply_count_limit(&mut bars, start, limit);

        Ok(bars)
    }

    /// Requests an order book snapshot for an instrument.
    pub async fn request_book_snapshot(
        &self,
        instrument_id: InstrumentId,
        depth: Option<u32>,
    ) -> anyhow::Result<OrderBook, KrakenHttpError> {
        let instrument = self
            .get_cached_instrument(&instrument_id.symbol.inner())
            .ok_or_else(|| {
                KrakenHttpError::ParseError(
                    InstrumentLookupError::not_found(instrument_id).to_string(),
                )
            })?;

        let raw_symbol = instrument.raw_symbol().to_string();
        let asset_class = Self::asset_class_for(&instrument);
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();
        let ts_event = self.generate_ts_init();

        let response = self
            .inner
            .get_book_depth(&raw_symbol, depth, asset_class)
            .await?;

        let book_data = response.values().next().ok_or_else(|| {
            KrakenHttpError::ParseError(format!("No book data returned for {instrument_id}"))
        })?;

        let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

        // Pass sequence=0 so the snapshot does not advance the book's high-water sequence,
        // the WS subscription owns sequencing once it starts streaming deltas.
        for (i, level) in book_data.bids.iter().enumerate() {
            let price_str = level.first().and_then(|v| v.as_str()).unwrap_or("0");
            let size_str = level.get(1).and_then(|v| v.as_str()).unwrap_or("0");
            let price = Price::from_decimal_dp(
                Decimal::from_str_exact(price_str).unwrap_or(Decimal::ZERO),
                price_precision,
            )
            .map_err(|e| KrakenHttpError::ParseError(e.to_string()))?;
            let size = Quantity::from_decimal_dp(
                Decimal::from_str_exact(size_str).unwrap_or(Decimal::ZERO),
                size_precision,
            )
            .map_err(|e| KrakenHttpError::ParseError(e.to_string()))?;
            let order = BookOrder::new(OrderSide::Buy, price, size, i as u64);
            book.add(order, 0, 0, ts_event);
        }

        let bids_len = book_data.bids.len();

        for (i, level) in book_data.asks.iter().enumerate() {
            let price_str = level.first().and_then(|v| v.as_str()).unwrap_or("0");
            let size_str = level.get(1).and_then(|v| v.as_str()).unwrap_or("0");
            let price = Price::from_decimal_dp(
                Decimal::from_str_exact(price_str).unwrap_or(Decimal::ZERO),
                price_precision,
            )
            .map_err(|e| KrakenHttpError::ParseError(e.to_string()))?;
            let size = Quantity::from_decimal_dp(
                Decimal::from_str_exact(size_str).unwrap_or(Decimal::ZERO),
                size_precision,
            )
            .map_err(|e| KrakenHttpError::ParseError(e.to_string()))?;
            let order = BookOrder::new(OrderSide::Sell, price, size, (bids_len + i) as u64);
            book.add(order, 0, 0, ts_event);
        }

        Ok(book)
    }

    /// Requests account state (balances) from Kraken.
    ///
    /// In cash mode returns wallet balances only.
    /// In margin mode additionally calls `TradeBalance` to build [`MarginBalance`] entries.
    /// `margin_balance_asset` selects the summary-display denomination for `TradeBalance`
    /// (e.g. `"ZUSD"`, `"ZGBP"`); `None` lets Kraken default to `ZUSD`.
    ///
    /// Callers that also need the `TradeBalance` metrics dictionary should use
    /// [`Self::request_account_state_with_metrics`] to avoid issuing two `TradeBalance`
    /// HTTP requests per account update.
    pub async fn request_account_state(
        &self,
        account_id: AccountId,
        account_type: AccountType,
        margin_balance_asset: Option<&str>,
    ) -> anyhow::Result<AccountState> {
        self.request_account_state_with_metrics(account_id, account_type, margin_balance_asset)
            .await
            .map(|(state, _)| state)
    }

    /// Requests the full margin account snapshot in a single round-trip.
    ///
    /// Returns the [`AccountState`] (including `MarginBalance` entries when
    /// `account_type` is `Margin`) and the `TradeBalance` metrics dictionary that
    /// callers attach to `AccountState.info`. In cash mode the metrics map is empty
    /// and `TradeBalance` is not called.
    ///
    /// In margin mode, replaces the raw `margin_balance_asset` wallet with a
    /// synthetic [`AccountBalance`] using `total = e` and `free = mf` from
    /// `TradeBalance`. Kraken reports these values across all collateral, which
    /// avoids clamping free margin to one wallet bucket in multi-asset accounts.
    ///
    /// Wallet balances come from `BalanceEx`, whose per-asset `hold_trade` gives the amount
    /// Kraken has reserved against resting orders and populates `locked`. Net credit
    /// (`credit - credit_used`, returned only for credit-line accounts) is included in `total`,
    /// so `free` derives to Kraken's available balance of
    /// `balance + credit - credit_used - hold_trade`.
    ///
    /// The single shared fetch keeps Kraken rate-limit usage symmetric with `BalanceEx`
    /// (one request per account update), instead of two as if `request_account_state`
    /// and `request_margin_metrics` were called in sequence.
    pub async fn request_account_state_with_metrics(
        &self,
        account_id: AccountId,
        account_type: AccountType,
        margin_balance_asset: Option<&str>,
    ) -> anyhow::Result<(AccountState, IndexMap<String, String>)> {
        let balances_raw = self.inner.get_balance_ex().await?;
        let ts_init = self.generate_ts_init();

        let (margins, metrics, margin_entry, target_code) = if account_type == AccountType::Margin {
            let snapshot = self
                .fetch_trade_balance_snapshot(margin_balance_asset)
                .await?;
            let target_code = normalize_currency_code(margin_balance_asset.unwrap_or("ZUSD"));
            let currency = Currency::new(target_code, 8, 0, "0", CurrencyType::Crypto);
            let margin_entry = AccountBalance::from_total_and_free(
                snapshot.equity,
                snapshot.free_margin,
                currency,
            )
            .context("Failed to build synthetic margin AccountBalance from TradeBalance")?;

            (
                snapshot.margins,
                snapshot.metrics,
                Some(margin_entry),
                target_code,
            )
        } else {
            (Vec::new(), IndexMap::new(), None, "")
        };

        let skip_margin_wallet = margin_entry.is_some();

        let balances: Vec<AccountBalance> = balances_raw
            .iter()
            .filter_map(|(currency_code, entry)| {
                let balance = Decimal::from_str_exact(&entry.balance).ok()?;
                let credit = optional_credit_amount(entry.credit.as_deref())?;
                let credit_used = optional_credit_amount(entry.credit_used.as_deref())?;

                // Kraken defines available funds as `balance + credit - credit_used -
                // hold_trade`, so net credit belongs in `total` for `free` to derive to it.
                let total = balance + credit - credit_used;

                let normalized_code = normalize_currency_code(currency_code);
                if skip_margin_wallet && normalized_code == target_code {
                    return None;
                }

                let locked = Decimal::from_str_exact(&entry.hold_trade).ok()?;
                let currency =
                    Currency::new(normalized_code, 8, 0, normalized_code, CurrencyType::Crypto);
                AccountBalance::from_total_and_locked(total, locked, currency).ok()
            })
            .chain(margin_entry)
            .collect();

        let state = AccountState::new(
            account_id,
            account_type,
            balances,
            margins,
            true,
            UUID4::new(),
            ts_init,
            ts_init,
            None,
        );

        Ok((state, metrics))
    }

    /// Fetches `TradeBalance` once and returns both the parsed [`MarginBalance`] entries
    /// and the metrics dictionary surfaced through `AccountState.info`.
    ///
    /// # Margin mapping rationale
    ///
    /// Kraken's `TradeBalance` returns a single used-margin value `m` ("margin amount
    /// of open positions") and does not split into separate initial- and maintenance-
    /// margin figures. Kraken's "maintenance margin" is a liquidation-level percentage
    /// threshold (around 80% margin level), not a collateral money figure.
    ///
    /// [`nautilus_model::accounts::MarginAccount::recalculate_balance`] sums
    /// `initial + maintenance` to compute `locked`, so duplicating `m` into both fields
    /// would double-lock equity and diverge from Kraken's reported `mf = e - m`.
    /// `m` is therefore mapped to `initial`, with `maintenance = Money::zero(currency)`.
    async fn fetch_trade_balance_snapshot(
        &self,
        asset: Option<&str>,
    ) -> anyhow::Result<TradeBalanceSnapshot> {
        let tb = self.inner.get_trade_balance(asset).await?;

        let used_margin = Decimal::from_str_exact(&tb.m)
            .with_context(|| format!("Failed to parse TradeBalance 'm' field {:?}", tb.m))?;
        let free_margin = Decimal::from_str_exact(&tb.mf)
            .with_context(|| format!("Failed to parse TradeBalance 'mf' field {:?}", tb.mf))?;
        let equity = Decimal::from_str_exact(&tb.e)
            .with_context(|| format!("Failed to parse TradeBalance 'e' field {:?}", tb.e))?;

        let margins = if used_margin.is_zero() {
            Vec::new()
        } else {
            let currency = trade_balance_currency(asset);
            let initial = Money::from_decimal(used_margin, currency)
                .context("Failed to build initial margin from TradeBalance 'm'")?;
            let maintenance = Money::zero(currency);
            vec![MarginBalance::new(initial, maintenance, None)]
        };

        let mut metrics = IndexMap::new();
        metrics.insert("equivalent_balance".to_string(), tb.eb);
        metrics.insert("trade_balance".to_string(), tb.tb);
        metrics.insert("used_margin".to_string(), tb.m);
        metrics.insert("unexecuted_value".to_string(), tb.uv);
        metrics.insert("unrealized_pnl".to_string(), tb.n);
        metrics.insert("cost_basis".to_string(), tb.c);
        metrics.insert("valuation".to_string(), tb.v);
        metrics.insert("equity".to_string(), tb.e);
        metrics.insert("free_margin".to_string(), tb.mf);
        if let Some(ml) = tb.ml {
            metrics.insert("margin_level".to_string(), ml);
        }

        metrics.insert(
            "asset".to_string(),
            normalize_currency_code(asset.unwrap_or("ZUSD")).to_string(),
        );

        Ok(TradeBalanceSnapshot {
            margins,
            metrics,
            free_margin,
            equity,
        })
    }

    /// Returns a flattened snapshot of Kraken's `TradeBalance` margin metrics.
    ///
    /// Caller is expected to invoke this only when operating in margin mode; consumers
    /// surface the values via `AccountState.info` (Python-side) for strategy access.
    /// Strings preserve venue precision exactly. Keys: `equivalent_balance`,
    /// `trade_balance`, `used_margin`, `unexecuted_value`, `unrealized_pnl`,
    /// `cost_basis`, `valuation`, `equity`, `free_margin`, `margin_level` (omitted
    /// when Kraken returns no value, i.e. no open positions), `asset`.
    ///
    /// When the metrics are needed alongside the [`AccountState`], prefer
    /// [`Self::request_account_state_with_metrics`] to share a single `TradeBalance`
    /// HTTP request between both.
    pub async fn request_margin_metrics(
        &self,
        asset: Option<&str>,
    ) -> anyhow::Result<IndexMap<String, String>> {
        self.fetch_trade_balance_snapshot(asset)
            .await
            .map(|snapshot| snapshot.metrics)
    }

    /// Requests order status reports from Kraken.
    pub async fn request_order_status_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        open_only: bool,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.request_order_status_reports_checked(
            account_id,
            instrument_id,
            start,
            end,
            open_only,
            None,
        )
        .await
        .map(|read| read.reports)
    }

    /// Requests order status reports, also reporting what the read covered and the Kraken order
    /// type of each open order it read.
    ///
    /// When `cl_ord_id` is provided, both `OpenOrders` and `ClosedOrders` are filtered server-side
    /// by that client order ID.
    ///
    /// An in-scope open order whose pair cannot be resolved, or that cannot be parsed, fails the
    /// read, except that a read scoped to one instrument skips an order whose pair it cannot
    /// resolve, since that order may be on another instrument. The coverage records each such
    /// skip, each closed order that cannot be resolved, each in-scope one that cannot be parsed,
    /// and a closed-order read that stops at its page cap, which it cannot place in time. A read
    /// scoped to an unheld spot instrument reads nothing and rules out no order.
    /// `ExecutionMassStatus::set_report_window` records whether it is complete for bounded history,
    /// and the single-order lookup whether it rules out an order it did not return.
    pub(crate) async fn request_order_status_reports_checked(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        open_only: bool,
        cl_ord_id: Option<&str>,
    ) -> anyhow::Result<SpotOrderReports> {
        const PAGE_SIZE: i32 = 50;

        let ts_init = self.generate_ts_init();
        let mut read = SpotOrderReports::default();

        // A scoped read for an instrument this client does not hold can match nothing, so return
        // before the request rather than falling through and reporting every instrument's rows.
        // A futures instrument names none of this client's orders, so that read is complete; a
        // spot one the listing lacks read nothing, so it rules out none of its orders.
        if let Some(ref target_id) = instrument_id
            && self
                .get_cached_instrument(&target_id.symbol.inner())
                .is_none()
        {
            if product_type_from_symbol(target_id.symbol.as_str()) == KrakenProductType::Spot {
                read.coverage.truncate(None);
            }

            return Ok(read);
        }

        let open_orders = self
            .inner
            .get_open_orders_filtered(SpotOrderParams {
                trades: Some(true),
                cl_ord_id,
                ..Default::default()
            })
            .await?;

        for (order_id, order) in open_orders {
            // Kraken spells a pair two ways, so resolve the row and compare instrument ids rather
            // than the row's spelling against the cached `raw_symbol`.
            let resolved = self.get_instrument_by_raw_symbol(order.descr.pair.as_str());

            if let Some(ref target_id) = instrument_id {
                match &resolved {
                    Some(inst) if inst.id() != *target_id => continue,
                    // Unresolved, the row may be the scoped instrument's own
                    None => {
                        read.coverage.skip(&order_id);
                        continue;
                    }
                    Some(_) => {}
                }
            }

            let instrument = resolved.ok_or_else(|| {
                anyhow::anyhow!(
                    "OpenOrders: instrument not in cache for pair {}",
                    order.descr.pair
                )
            })?;

            // An in-scope open order the client cannot parse fails the read: dropped, it reads to
            // reconciliation as an order the venue does not have.
            let report =
                parse_order_status_report(&order_id, &order, &instrument, account_id, ts_init)
                    .map_err(|e| {
                        anyhow::anyhow!("OpenOrders: failed to parse order {order_id}: {e}")
                    })?;

            read.open_order_types
                .push((report.venue_order_id, order.descr.ordertype));
            read.push(report, order);
        }

        if open_only {
            read.closed_scope = ClosedOrdersScope::Skipped;
            return Ok(read);
        }

        // Kraken API expects Unix timestamps in seconds
        let start_ts = start.map(|dt| dt.as_second());
        let end_ts = end.map(|dt| dt.as_second());
        read.closed_scope = ClosedOrdersScope::from_bounds(start_ts, end_ts);

        let mut offset = 0;
        let mut pages = 0;
        loop {
            if pages >= MAX_REPORT_PAGES {
                log::warn!(
                    "ClosedOrders pagination hit the cap of {MAX_REPORT_PAGES} pages; returning a truncated set and marking it incomplete"
                );
                read.coverage.truncate(None);
                break;
            }

            let closed_orders = self
                .inner
                .get_closed_orders_filtered(SpotOrderParams {
                    trades: Some(true),
                    start: start_ts,
                    end: end_ts,
                    ofs: Some(offset),
                    cl_ord_id,
                    ..Default::default()
                })
                .await?;

            if closed_orders.is_empty() {
                break;
            }

            pages += 1;

            for (order_id, order) in closed_orders {
                let resolved = self.get_instrument_by_raw_symbol(order.descr.pair.as_str());

                if let Some(ref target_id) = instrument_id {
                    match &resolved {
                        Some(inst) if inst.id() != *target_id => continue,
                        // Unresolved, the row may be the scoped instrument's own
                        None => {
                            read.skip(&order_id);
                            continue;
                        }
                        Some(_) => {}
                    }
                }

                // A historical record can reference an instrument absent from the current
                // listing, so warn and keep the rest rather than withholding the whole read.
                let Some(instrument) = resolved else {
                    log::warn!(
                        "ClosedOrders: instrument not in cache for pair {}, skipping order {order_id}",
                        order.descr.pair
                    );
                    read.skip(&order_id);
                    continue;
                };

                match parse_order_status_report(&order_id, &order, &instrument, account_id, ts_init)
                {
                    Ok(report) => read.push(report, order),
                    Err(e) => {
                        log::warn!("Failed to parse order {order_id}: {e}");
                        read.skip(&order_id);
                    }
                }
            }

            offset += PAGE_SIZE;
        }

        Ok(read)
    }

    /// Requests fill/trade reports from Kraken.
    pub async fn request_fill_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
    ) -> anyhow::Result<Vec<FillReport>> {
        self.request_fill_reports_checked(account_id, instrument_id, start, end)
            .await
            .map(|(reports, _)| reports)
    }

    /// Requests fill reports, also reporting whether the set is complete.
    ///
    /// The flag is `false` when an in-scope trade cannot be resolved or parsed, or the read stops
    /// at its page cap, which `ExecutionMassStatus::set_report_window` records for bounded history.
    pub(crate) async fn request_fill_reports_checked(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
    ) -> anyhow::Result<(Vec<FillReport>, bool)> {
        const PAGE_SIZE: i32 = 50;

        let ts_init = self.generate_ts_init();
        let mut all_reports = Vec::new();
        let mut complete = true;

        // As above: a scoped read for an instrument this client does not hold matches nothing.
        if let Some(ref target_id) = instrument_id
            && self
                .get_cached_instrument(&target_id.symbol.inner())
                .is_none()
        {
            if product_type_from_symbol(target_id.symbol.as_str()) == KrakenProductType::Spot {
                complete = false;
            }

            return Ok((all_reports, complete));
        }

        // Kraken API expects Unix timestamps in seconds
        let start_ts = start.map(|dt| dt.as_second());
        let end_ts = end.map(|dt| dt.as_second());

        let mut offset = 0;
        let mut pages = 0;
        loop {
            if pages >= MAX_REPORT_PAGES {
                log::warn!(
                    "TradesHistory pagination hit the cap of {MAX_REPORT_PAGES} pages; returning a truncated set and marking it incomplete, which only mass status surfaces"
                );
                complete = false;
                break;
            }

            let trades = self
                .inner
                .get_trades_history(None, Some(true), start_ts, end_ts, Some(offset))
                .await?;

            if trades.is_empty() {
                break;
            }

            pages += 1;

            for (trade_id, trade) in &trades {
                let resolved = self.get_instrument_by_raw_symbol(trade.pair.as_str());

                if let Some(ref target_id) = instrument_id {
                    match &resolved {
                        Some(inst) if inst.id() != *target_id => continue,
                        // Unresolved, the row may belong to the scoped instrument
                        None => {
                            complete = false;
                            continue;
                        }
                        Some(_) => {}
                    }
                }

                // As above: historical fills outlive the listing, so preserve the usable rows.
                let Some(instrument) = resolved else {
                    log::warn!(
                        "TradesHistory: instrument not in cache for pair {}, skipping trade {trade_id}",
                        trade.pair
                    );
                    complete = false;
                    continue;
                };

                match parse_fill_report(trade_id, trade, &instrument, account_id, ts_init) {
                    Ok(report) => all_reports.push(report),
                    Err(e) => {
                        log::warn!("Failed to parse trade {trade_id}: {e}");
                        complete = false;
                    }
                }
            }

            offset += PAGE_SIZE;
        }

        Ok((all_reports, complete))
    }

    /// Requests the real fill reports belonging to a single spot order.
    ///
    /// Uses `QueryTrades` directly when the order row carried its trade IDs (`trades=true`),
    /// chunking to Kraken's 20-ID limit, and falls back to a time-bounded `TradesHistory` read
    /// filtered to the order's venue order ID when the row omitted `trades`.
    pub(crate) async fn request_order_fill_reports(
        &self,
        account_id: AccountId,
        report: &OrderStatusReport,
        trade_ids: Option<&[String]>,
        has_close_time: bool,
    ) -> anyhow::Result<Vec<FillReport>> {
        let ts_init = self.generate_ts_init();

        if let Some(ids) = trade_ids
            && !ids.is_empty()
        {
            let mut seen = AHashSet::with_capacity(ids.len());
            let mut unique_ids = Vec::with_capacity(ids.len());

            for id in ids {
                TradeId::new_checked(id.as_str()).with_context(|| {
                    format!(
                        "invalid trade_id '{id}' on Kraken spot order {}",
                        report.venue_order_id
                    )
                })?;

                if seen.insert(id.as_str()) {
                    unique_ids.push(id.as_str());
                }
            }

            let mut fills = Vec::with_capacity(unique_ids.len());

            for chunk in unique_ids.chunks(QUERY_TRADES_LIMIT) {
                let trades = self.inner.get_query_trades(chunk).await?;

                for &trade_id in chunk {
                    let trade = trades.get(trade_id).ok_or_else(|| {
                        anyhow::anyhow!(
                            "QueryTrades omitted trade {trade_id} for order {}",
                            report.venue_order_id
                        )
                    })?;
                    anyhow::ensure!(
                        trade.ordertxid == report.venue_order_id.as_str(),
                        "QueryTrades returned trade {trade_id} for order {}, expected {}",
                        trade.ordertxid,
                        report.venue_order_id,
                    );
                    let instrument = self
                        .get_instrument_by_raw_symbol(trade.pair.as_str())
                        .ok_or_else(|| {
                            anyhow::anyhow!(
                                "QueryTrades: instrument not in cache for pair {} on trade {trade_id}",
                                trade.pair
                            )
                        })?;
                    anyhow::ensure!(
                        instrument.id() == report.instrument_id,
                        "QueryTrades: trade {trade_id} pair {} resolved to {}, expected {}",
                        trade.pair,
                        instrument.id(),
                        report.instrument_id,
                    );
                    let mut fill =
                        parse_fill_report(trade_id, trade, &instrument, account_id, ts_init)?;

                    if let Some(expected_side) = report.order_side {
                        anyhow::ensure!(
                            fill.order_side == expected_side,
                            "QueryTrades: trade {trade_id} side {} did not match order side {expected_side}",
                            fill.order_side,
                        );
                    }

                    anyhow::ensure!(
                        fill.last_qty.is_positive(),
                        "QueryTrades: trade {trade_id} reported non-positive quantity {}",
                        fill.last_qty,
                    );
                    fill.client_order_id = report.client_order_id;
                    fills.push(fill);
                }
            }

            fills.sort_by_key(|fill| (fill.ts_event, fill.trade_id));
            return Ok(fills);
        }

        let ts_from_secs = |secs: u64| {
            i64::try_from(secs)
                .ok()
                .and_then(|s| Timestamp::from_second(s).ok())
        };
        let start_secs = (report.ts_accepted.as_u64() / NANOSECONDS_IN_SECOND)
            .saturating_sub(ORDER_FILL_LOOKBACK_PAD_SECS);
        let start = (start_secs > 0)
            .then_some(start_secs)
            .and_then(ts_from_secs);
        let end = (has_close_time && report.ts_last.as_u64() > 0)
            .then(|| {
                (report.ts_last.max(report.ts_accepted).as_u64() / NANOSECONDS_IN_SECOND)
                    .saturating_add(ORDER_FILL_LOOKBACK_PAD_SECS)
            })
            .and_then(ts_from_secs);

        let (all_fills, complete) = self
            .request_fill_reports_checked(account_id, Some(report.instrument_id), start, end)
            .await?;

        let mut seen = AHashSet::new();
        let mut fills: Vec<FillReport> = all_fills
            .into_iter()
            .filter(|fill| {
                fill.venue_order_id == report.venue_order_id
                    && fill.last_qty.is_positive()
                    && report
                        .order_side
                        .is_none_or(|expected_side| fill.order_side == expected_side)
                    && seen.insert(fill.trade_id)
            })
            .map(|mut fill| {
                fill.client_order_id = report.client_order_id;
                fill
            })
            .collect();

        fills.sort_by_key(|fill| (fill.ts_event, fill.trade_id));

        let fills_qty: Decimal = fills.iter().map(|fill| fill.last_qty.as_decimal()).sum();
        anyhow::ensure!(
            complete || fills_qty >= report.filled_qty.as_decimal(),
            "Incomplete TradesHistory read for order {}",
            report.venue_order_id,
        );

        Ok(fills)
    }

    /// Requests position status reports for SPOT instruments.
    ///
    /// In margin mode: calls `OpenPositions` and returns reports for each open leveraged position.
    /// When `use_spot_position_reports` is enabled (cash mode): derives reports from wallet balances.
    /// Otherwise returns an empty vector.
    pub async fn request_position_status_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        account_type: AccountType,
        use_spot_position_reports: bool,
        quote_currency: Ustr,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        if account_type == AccountType::Margin {
            self.generate_margin_position_reports(account_id, instrument_id)
                .await
        } else if use_spot_position_reports {
            self.generate_spot_position_reports_from_wallet(
                account_id,
                instrument_id,
                quote_currency,
            )
            .await
        } else {
            Ok(Vec::new())
        }
    }

    /// Requests wallet position reports for the startup mass status, adding a FLAT report for
    /// each of `flat_candidates` whose base asset the `Balance` read establishes as flat.
    ///
    /// Every row that counts toward a candidate's base, suffixed and staked rows included, must
    /// parse and be non-negative. A candidate is flat when the sum of its base's rows rounds to
    /// zero at the instrument's size precision, so an absent, zero or dust balance qualifies. A
    /// nonzero sum with no LONG report withholds the FLAT with a warning. Tokenized assets never
    /// get a FLAT, since their `Balance` key and units are undocumented.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, or if a row that counts toward a candidate's base
    /// cannot be parsed or is negative.
    pub(crate) async fn request_wallet_position_reports_with_flats(
        &self,
        account_id: AccountId,
        quote_currency: Ustr,
        flat_candidates: &[InstrumentId],
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let balances_raw = self.inner.get_balance().await?;
        let ts_init = self.generate_ts_init();

        let mut candidates: Vec<(InstrumentId, Ustr, u8)> = Vec::new();

        for instrument_id in flat_candidates {
            let Some((instrument, base_currency)) = self
                .get_cached_instrument(&instrument_id.symbol.inner())
                .and_then(|instrument| {
                    wallet_report_base_currency(&instrument, quote_currency)
                        .map(|base_currency| (instrument, base_currency))
                })
            else {
                log::warn!(
                    "Withholding flat position report for {instrument_id}: not covered by the wallet read"
                );
                continue;
            };

            if matches!(instrument, InstrumentAny::TokenizedAsset(_)) {
                log::warn!(
                    "Withholding flat position report for {instrument_id}: tokenized asset balances are not read"
                );
                continue;
            }

            candidates.push((
                *instrument_id,
                base_currency.code,
                instrument.size_precision(),
            ));
        }

        let candidate_bases: HashSet<Ustr> = candidates.iter().map(|(_, base, _)| *base).collect();
        let mut rows_by_base: HashMap<Ustr, Vec<(&str, Decimal)>> = HashMap::new();

        for (key, amount) in &balances_raw {
            let Some(base) = covered_balance_base(key, &candidate_bases) else {
                continue;
            };

            let amount = Decimal::from_str_exact(amount)
                .with_context(|| format!("Balance: failed to parse '{amount}' for {key}"))?;
            anyhow::ensure!(
                amount >= Decimal::ZERO,
                "Balance: negative balance '{amount}' for {key}"
            );
            rows_by_base
                .entry(base)
                .or_default()
                .push((key.as_str(), amount));
        }

        let mut reports = self.spot_position_reports_from_balances(
            &balances_raw,
            account_id,
            None,
            quote_currency,
            ts_init,
        )?;

        for (instrument_id, base, size_precision) in candidates {
            let rows = rows_by_base.get(&base).map_or_default(Vec::as_slice);
            let total: Decimal = rows.iter().map(|(_, amount)| *amount).sum();
            let held = Quantity::from_decimal_dp(total, size_precision)?;
            if !held.is_zero() {
                if !reports
                    .iter()
                    .any(|report| report.instrument_id == instrument_id)
                {
                    let keys: Vec<&str> = rows
                        .iter()
                        .filter(|(_, amount)| !amount.is_zero())
                        .map(|(key, _)| *key)
                        .collect();
                    log::warn!(
                        "Withholding flat position report for {instrument_id}: {base} balance {held} held in {}",
                        keys.join(", "),
                    );
                }

                continue;
            }

            reports.push(PositionStatusReport::new(
                account_id,
                instrument_id,
                PositionSide::Flat,
                Quantity::zero(size_precision),
                ts_init,
                ts_init,
                None,
                None,
                None,
            ));
        }

        Ok(reports)
    }

    /// Returns whether a bulk position read covers `instrument_id`, so that an absent report is
    /// evidence the position is flat.
    ///
    /// This mirrors [`Self::request_position_status_reports`] with `instrument_id` left unset.
    /// Margin mode reads `OpenPositions`, which reports leveraged positions only, and cash mode
    /// without `use_spot_position_reports` reads nothing, so neither covers a spot holding. The
    /// wallet read covers an instrument only when it would enumerate it, which one shared
    /// predicate decides for the read and for this answer alike.
    pub fn covers_bulk_position_reports(
        &self,
        instrument_id: InstrumentId,
        account_type: AccountType,
        use_spot_position_reports: bool,
        quote_currency: Ustr,
    ) -> bool {
        if account_type == AccountType::Margin || !use_spot_position_reports {
            return false;
        }

        self.get_cached_instrument(&instrument_id.symbol.inner())
            .is_some_and(|instrument| {
                wallet_report_base_currency(&instrument, quote_currency).is_some()
            })
    }

    /// Generates position reports from Kraken `OpenPositions` (margin mode).
    async fn generate_margin_position_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let open_positions = self
            .inner
            .get_open_positions(&SpotOpenPositionsParams::default())
            .await?;

        let ts_init = self.generate_ts_init();

        // Aggregate individual lot entries by pair into a signed net quantity.
        // Kraken returns one entry per order lot (keyed by ordertxid); buy lots add to net
        // quantity and sell lots subtract. A single signed value per pair is correct for a
        // NETTING account and avoids emitting conflicting long+short reports for the same
        // instrument when opposing lots exist on the same pair. Aggregation uses `Decimal`
        // so opposing lots cancel exactly and partial-close noise does not leave residual
        // float dust in the reported quantity.
        let mut agg: IndexMap<String, OpenPositionAggregate> = IndexMap::new();

        let target_pair: Option<Ustr> = match &instrument_id {
            Some(target_id) => match self.get_cached_instrument(&target_id.symbol.inner()) {
                Some(inst) => Some(Ustr::from(inst.raw_symbol().as_str())),
                None => return Ok(Vec::new()),
            },
            None => None,
        };

        for (_pos_id, pos) in open_positions.iter() {
            if let Some(pair) = target_pair
                && pair.as_str() != pos.pair
            {
                continue;
            }

            if let Some(status) = pos.posstatus.as_deref()
                && status != "open"
            {
                log::debug!(
                    "Skipping non-open OpenPositions entry for {}: posstatus={status}",
                    pos.pair,
                );
                continue;
            }

            let instrument = self
                .get_instrument_by_raw_symbol(pos.pair.as_str())
                .ok_or_else(|| {
                    anyhow::anyhow!(
                        "OpenPositions: instrument not in cache for pair {}",
                        pos.pair
                    )
                })?;

            let vol = Decimal::from_str_exact(&pos.vol)
                .with_context(|| format!("OpenPositions: failed to parse vol for {}", pos.pair))?;

            let vol_closed = Decimal::from_str_exact(&pos.vol_closed).with_context(|| {
                format!("OpenPositions: failed to parse vol_closed for {}", pos.pair)
            })?;

            let lot_net = (vol - vol_closed).max(Decimal::ZERO);
            let signed_lot = match pos.side {
                KrakenOrderSide::Buy => lot_net,
                KrakenOrderSide::Sell => -lot_net,
            };

            // `cost` is the quote volume for the whole `vol`, so the lot's entry price is their
            // ratio. Accumulate each side separately: a blended average across opposing lots
            // would not describe the surviving exposure.
            let cost = Decimal::from_str_exact(&pos.cost)
                .with_context(|| format!("OpenPositions: failed to parse cost for {}", pos.pair))?;

            let entry = agg
                .entry(pos.pair.clone())
                .or_insert_with(|| OpenPositionAggregate::new(instrument.id()));
            entry.signed_qty += signed_lot;

            if !vol.is_zero() {
                let entry_px = cost / vol;

                match pos.side {
                    KrakenOrderSide::Buy => {
                        entry.long_qty += lot_net;
                        entry.long_notional += lot_net * entry_px;
                    }
                    KrakenOrderSide::Sell => {
                        entry.short_qty += lot_net;
                        entry.short_notional += lot_net * entry_px;
                    }
                }
            }
        }

        let mut reports = Vec::new();

        for (_, aggregate) in agg {
            let signed_qty = aggregate.signed_qty;
            let inst_id = aggregate.instrument_id;
            let instrument = self
                .get_cached_instrument(&inst_id.symbol.inner())
                .ok_or_else(|| InstrumentLookupError::not_found(inst_id))?;

            let side = if signed_qty.is_sign_positive() && !signed_qty.is_zero() {
                PositionSide::Long
            } else if signed_qty.is_sign_negative() && !signed_qty.is_zero() {
                PositionSide::Short
            } else {
                PositionSide::Flat
            };

            let quantity = Quantity::from_decimal_dp(signed_qty.abs(), instrument.size_precision())
                .map_err(|e| {
                    anyhow::anyhow!("OpenPositions: failed to build Quantity for {inst_id}: {e:?}")
                })?;

            let avg_px_open = aggregate.avg_px_open(side);
            let report = PositionStatusReport::new(
                account_id,
                inst_id,
                side,
                quantity,
                ts_init,
                ts_init,
                None,
                None,
                avg_px_open,
            )
            // Kraken averages the lots that remain open under FIFO, so after a partial close it
            // describes the surviving lots rather than the opening fills. It can open a position
            // from flat, but must not be compared with a netting average.
            .with_avg_px_open_reconciliation(AvgPxReconciliation::OpeningOnly);
            reports.push(report);
        }

        // If a specific instrument was requested but no open position exists for it, emit
        // a FLAT report so the engine can reconcile a previously-open position to closed.
        // (Kraken omits fully-closed positions from OpenPositions entirely.)
        // Only emit for instruments known to this spot client; a missing cache entry means
        // the target belongs to a different product type (e.g. futures) and must not receive
        // a spurious FLAT from the spot reconciliation path.
        if let Some(target_id) = instrument_id {
            let already_reported = reports.iter().any(|r| r.instrument_id == target_id);
            if !already_reported
                && let Some(instrument) = self.get_cached_instrument(&target_id.symbol.inner())
            {
                let precision = instrument.size_precision();
                reports.push(PositionStatusReport::new(
                    account_id,
                    target_id,
                    PositionSide::Flat,
                    Quantity::zero(precision),
                    ts_init,
                    ts_init,
                    None,
                    None,
                    None,
                ));
            }
        }

        Ok(reports)
    }

    /// Generates SPOT position reports from wallet balances.
    ///
    /// Kraken spot balances are simple totals (no borrowing concept). A requested instrument is
    /// reported LONG for a positive balance and FLAT otherwise. The bulk read reports LONG for each
    /// covered instrument whose balance is nonzero at its size precision and omits every other
    /// instrument.
    async fn generate_spot_position_reports_from_wallet(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        quote_currency: Ustr,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let balances_raw = self.inner.get_balance().await?;
        let ts_init = self.generate_ts_init();
        self.spot_position_reports_from_balances(
            &balances_raw,
            account_id,
            instrument_id,
            quote_currency,
            ts_init,
        )
    }

    fn spot_position_reports_from_balances(
        &self,
        balances_raw: &BalanceResponse,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        quote_currency: Ustr,
        ts_init: UnixNanos,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let mut wallet_by_coin: HashMap<Ustr, Decimal> = HashMap::new();

        for (currency_code, amount_str) in balances_raw {
            let balance = match Decimal::from_str_exact(amount_str) {
                Ok(b) => b,
                Err(_) => continue,
            };

            if balance.is_zero() {
                continue;
            }

            wallet_by_coin.insert(Ustr::from(normalize_currency_code(currency_code)), balance);
        }

        let mut reports = Vec::new();

        if let Some(instrument_id) = instrument_id {
            if let Some(instrument) = self.get_cached_instrument(&instrument_id.symbol.inner()) {
                let base_currency = match instrument.base_currency() {
                    Some(currency) => currency,
                    None => return Ok(reports),
                };

                let coin = Ustr::from(base_currency.code.as_str());
                let wallet_balance = wallet_by_coin.get(&coin).copied().unwrap_or(Decimal::ZERO);
                let side = if wallet_balance > Decimal::ZERO {
                    PositionSide::Long
                } else {
                    PositionSide::Flat
                };

                let abs_balance = wallet_balance.abs();
                let quantity = Quantity::from_decimal_dp(abs_balance, instrument.size_precision())?;

                let report = PositionStatusReport::new(
                    account_id,
                    instrument_id,
                    side,
                    quantity,
                    ts_init,
                    ts_init,
                    None,
                    None,
                    None,
                );

                reports.push(report);
            }
        } else {
            let instruments_guard = self.instruments_cache.load();
            for instrument in instruments_guard.values() {
                let Some(base_currency) = wallet_report_base_currency(instrument, quote_currency)
                else {
                    continue;
                };

                let coin = Ustr::from(base_currency.code.as_str());
                let wallet_balance = wallet_by_coin.get(&coin).copied().unwrap_or(Decimal::ZERO);
                if wallet_balance.is_zero() {
                    continue;
                }

                let side = PositionSide::Long;
                let quantity =
                    Quantity::from_decimal_dp(wallet_balance, instrument.size_precision())?;

                if quantity.is_zero() {
                    continue;
                }

                log::debug!(
                    "Spot position: {} {} (quote: {})",
                    quantity,
                    base_currency.code,
                    instrument.quote_currency().code
                );

                let report = PositionStatusReport::new(
                    account_id,
                    instrument.id(),
                    side,
                    quantity,
                    ts_init,
                    ts_init,
                    None,
                    None,
                    None,
                );

                reports.push(report);
            }
        }

        Ok(reports)
    }

    /// Submits a new order to the Kraken Spot exchange.
    ///
    /// Returns the venue order ID on success. WebSocket handles all execution events.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The instrument is not found in cache.
    /// - The order type or time in force is not supported.
    /// - The request fails.
    /// - The order is rejected.
    /// - The response carries an invalid order ID.
    #[expect(clippy::too_many_arguments)]
    pub async fn submit_order(
        &self,
        _account_id: AccountId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        trailing_offset: Option<Decimal>,
        limit_offset: Option<Decimal>,
        reduce_only: bool,
        post_only: bool,
        quote_quantity: bool,
        display_qty: Option<Quantity>,
        leverage: Option<u16>,
        account_type: AccountType,
    ) -> anyhow::Result<VenueOrderId> {
        let params = self.build_add_order_params(
            instrument_id,
            client_order_id,
            order_side,
            order_type,
            quantity,
            time_in_force,
            expire_time,
            price,
            trigger_price,
            trigger_type,
            trailing_offset,
            limit_offset,
            reduce_only,
            post_only,
            quote_quantity,
            display_qty,
            leverage,
            account_type,
        )?;
        let response = self.inner.add_order(&params).await?;

        let venue_order_id =
            response
                .txid
                .first()
                .ok_or_else(|| KrakenSubmitOrderError::MissingOrderId {
                    detail: "transaction ID was absent".to_string(),
                })?;

        parse_venue_order_id(venue_order_id, "spot submit response").map_err(|e| {
            KrakenSubmitOrderError::InvalidOrderId {
                detail: format!("{e:#}"),
            }
            .into()
        })
    }

    /// Submits multiple orders to the Kraken Spot exchange.
    ///
    /// Automatically groups orders by pair and chunks batch requests at the venue
    /// limit. Single-order groups fall back to `AddOrder`.
    #[expect(clippy::type_complexity)]
    pub async fn submit_orders_batch(
        &self,
        orders: Vec<(
            InstrumentId,
            ClientOrderId,
            OrderSide,
            OrderType,
            Quantity,
            TimeInForce,
            Option<UnixNanos>,
            Option<Price>,
            Option<Price>,
            Option<TriggerType>,
            Option<Decimal>,
            Option<Decimal>,
            bool,
            bool,
            bool,
            Option<Quantity>,
            Option<u16>,
        )>,
        account_type: AccountType,
    ) -> anyhow::Result<Vec<String>> {
        let mut results: Vec<Option<anyhow::Result<SpotBatchOrderResponse>>> =
            (0..orders.len()).map(|_| None).collect();
        self.send_order_batches(orders, account_type, |idx, result| {
            results[idx] = Some(result);
        })
        .await;

        Ok(results
            .into_iter()
            .map(|result| result.unwrap_or_else(|| Err(KrakenBatchOrderError::NotAttempted.into())))
            .map(|result| match result {
                Ok(order) if order.txid.is_some() => "placed".to_string(),
                Ok(order) => order.error.unwrap_or_else(|| "Unknown error".to_string()),
                Err(e)
                    if matches!(
                        e.downcast_ref::<KrakenBatchOrderError>(),
                        Some(KrakenBatchOrderError::Validation { .. })
                    ) =>
                {
                    format!("validation_error: {e}")
                }
                Err(e) => format!("batch_error: {e}"),
            })
            .collect())
    }

    /// Sends `orders` as one request per pair, split at the venue's batch limit, one request after
    /// another, and passes each order's result to `settle` with its index in `orders` once the
    /// request carrying it returns, before the next request is sent.
    ///
    /// An order whose parameters cannot be built settles before any request. Once a request fails
    /// without per-order results, its orders settle with that error and every later order settles
    /// as not attempted without being sent.
    pub(crate) async fn send_order_batches(
        &self,
        orders: Vec<SpotBatchOrder>,
        account_type: AccountType,
        mut settle: impl FnMut(usize, anyhow::Result<SpotBatchOrderResponse>),
    ) {
        let mut grouped: AHashMap<Ustr, Vec<(usize, KrakenSpotAddOrderParams)>> = AHashMap::new();

        for (
            idx,
            (
                instrument_id,
                client_order_id,
                order_side,
                order_type,
                quantity,
                time_in_force,
                expire_time,
                price,
                trigger_price,
                trigger_type,
                trailing_offset,
                limit_offset,
                reduce_only,
                post_only,
                quote_quantity,
                display_qty,
                leverage,
            ),
        ) in orders.into_iter().enumerate()
        {
            match self.build_add_order_params(
                instrument_id,
                client_order_id,
                order_side,
                order_type,
                quantity,
                time_in_force,
                expire_time,
                price,
                trigger_price,
                trigger_type,
                trailing_offset,
                limit_offset,
                reduce_only,
                post_only,
                quote_quantity,
                display_qty,
                leverage,
                account_type,
            ) {
                Ok(params) => {
                    grouped.entry(params.pair).or_default().push((idx, params));
                }
                Err(e) => settle(
                    idx,
                    Err(KrakenBatchOrderError::Validation {
                        reason: e.to_string(),
                    }
                    .into()),
                ),
            }
        }

        let mut batches = Vec::new();
        let mut grouped_orders: Vec<_> = grouped.into_values().collect();
        grouped_orders.sort_by_key(|group| group.first().map_or(usize::MAX, |(idx, _)| *idx));

        for group in grouped_orders {
            batches.extend(group.chunks(BATCH_SUBMIT_LIMIT).map(|chunk| chunk.to_vec()));
        }

        for (batch_index, batch) in batches.iter().enumerate() {
            let response = if batch.len() == 1 {
                self.inner
                    .add_order(&batch[0].1)
                    .await
                    .map(|response| SpotAddOrderBatchResponse {
                        orders: vec![SpotBatchOrderResponse {
                            descr: response.descr,
                            error: None,
                            txid: response.txid.into_iter().next(),
                        }],
                    })
            } else {
                let params = KrakenSpotAddOrderBatchParams {
                    pair: batch[0].1.pair,
                    orders: batch
                        .iter()
                        .map(|(_, params)| params.clone().into())
                        .collect(),
                    asset_class: batch[0].1.asset_class,
                };

                self.inner.add_order_batch(&params).await
            };

            match response {
                // AddOrderBatch returns result items in request order, so exact cardinality makes
                // positional correlation unambiguous.
                Ok(response) if response.orders.len() == batch.len() => {
                    for ((idx, _), order) in batch.iter().zip(response.orders) {
                        settle(*idx, Ok(order));
                    }
                }
                Ok(response) => {
                    for (idx, _) in batch {
                        settle(
                            *idx,
                            Err(KrakenBatchOrderError::ResponseCount {
                                expected: batch.len(),
                                actual: response.orders.len(),
                            }
                            .into()),
                        );
                    }
                }
                Err(e) => {
                    for (idx, _) in batch {
                        settle(*idx, Err(anyhow::Error::new(e.clone())));
                    }

                    for later_batch in &batches[batch_index + 1..] {
                        for (idx, _) in later_batch {
                            settle(*idx, Err(KrakenBatchOrderError::NotAttempted.into()));
                        }
                    }

                    break;
                }
            }
        }
    }

    /// Modifies an existing order on the Kraken Spot exchange using atomic amend.
    ///
    /// Uses the `AmendOrder` endpoint which modifies the order in-place,
    /// keeping the same order ID and queue position.
    ///
    /// Returns the supplied `venue_order_id` as `Some`, or `None` when amending
    /// by `client_order_id` alone.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Neither `client_order_id` nor `venue_order_id` is provided.
    /// - The instrument is not found in cache.
    /// - The request fails.
    pub async fn modify_order(
        &self,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) -> anyhow::Result<Option<VenueOrderId>> {
        let _ = self
            .get_cached_instrument(&instrument_id.symbol.inner())
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;

        let txid = venue_order_id.as_ref().map(|id| id.to_string());
        let cl_ord_id = client_order_id.as_ref().map(truncate_cl_ord_id);
        if txid.is_none() && cl_ord_id.is_none() {
            anyhow::bail!("Either client_order_id or venue_order_id must be provided");
        }

        let mut builder = KrakenSpotAmendOrderParamsBuilder::default();
        if let Some(ref id) = txid {
            builder.txid(id.clone());
        } else if let Some(ref id) = cl_ord_id {
            builder.cl_ord_id(id.clone());
        }

        if let Some(qty) = quantity {
            builder.order_qty(qty.to_string());
        }

        if let Some(p) = price {
            builder.limit_price(p.to_string());
        }

        if let Some(tp) = trigger_price {
            builder.trigger_price(tp.to_string());
        }

        let params = builder
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build amend order params: {e}"))?;

        let _response = self.inner.amend_order(&params).await?;

        // AmendOrder modifies in-place, so the order keeps its original ID if provided
        Ok(venue_order_id)
    }

    /// Cancels an order on the Kraken Spot exchange.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Neither `client_order_id` nor `venue_order_id` is provided.
    /// - The request fails.
    /// - The order cancellation is rejected.
    pub async fn cancel_order(
        &self,
        _account_id: AccountId,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> anyhow::Result<()> {
        let _ = self
            .get_cached_instrument(&instrument_id.symbol.inner())
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;

        let txid = venue_order_id.as_ref().map(|id| id.to_string());
        let cl_ord_id = client_order_id.as_ref().map(truncate_cl_ord_id);
        if txid.is_none() && cl_ord_id.is_none() {
            anyhow::bail!("Either client_order_id or venue_order_id must be provided");
        }

        // Prefer txid (venue identifier) since Kraken always knows it.
        // cl_ord_id may not be known to Kraken for reconciled orders.
        let mut builder = KrakenSpotCancelOrderParamsBuilder::default();
        if let Some(ref id) = txid {
            builder.txid(id.clone());
        } else if let Some(ref id) = cl_ord_id {
            builder.cl_ord_id(id.clone());
        }

        let params = builder
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build cancel params: {e}"))?;

        self.inner.cancel_order(&params).await?;

        Ok(())
    }

    /// Cancels multiple orders on the Kraken Spot exchange (batched, max 50 per request).
    pub async fn cancel_orders_batch(
        &self,
        venue_order_ids: Vec<VenueOrderId>,
    ) -> anyhow::Result<i32> {
        if venue_order_ids.is_empty() {
            return Ok(0);
        }

        let mut total_cancelled = 0;

        for chunk in venue_order_ids.chunks(BATCH_CANCEL_LIMIT) {
            let orders: Vec<String> = chunk.iter().map(|id| id.to_string()).collect();

            let params = KrakenSpotCancelOrderBatchParams {
                orders,
                cl_ord_ids: Vec::new(),
            };

            let response = self.inner.cancel_order_batch(&params).await?;
            total_cancelled += response.count;
        }

        Ok(total_cancelled)
    }

    #[expect(clippy::too_many_arguments)]
    fn build_add_order_params(
        &self,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        time_in_force: TimeInForce,
        expire_time: Option<UnixNanos>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        trailing_offset: Option<Decimal>,
        limit_offset: Option<Decimal>,
        reduce_only: bool,
        post_only: bool,
        quote_quantity: bool,
        display_qty: Option<Quantity>,
        leverage: Option<u16>,
        account_type: AccountType,
    ) -> anyhow::Result<KrakenSpotAddOrderParams> {
        let instrument = self
            .get_cached_instrument(&instrument_id.symbol.inner())
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;

        let raw_symbol = instrument.raw_symbol().inner();
        let asset_class = Self::asset_class_for(&instrument);

        let kraken_side = match order_side {
            OrderSide::Buy => KrakenOrderSide::Buy,
            OrderSide::Sell => KrakenOrderSide::Sell,
        };

        let kraken_order_type = match order_type {
            OrderType::Market => KrakenOrderType::Market,
            OrderType::Limit => KrakenOrderType::Limit,
            OrderType::StopMarket => KrakenOrderType::StopLoss,
            OrderType::StopLimit => KrakenOrderType::StopLossLimit,
            OrderType::MarketIfTouched => KrakenOrderType::TakeProfit,
            OrderType::LimitIfTouched => KrakenOrderType::TakeProfitLimit,
            OrderType::TrailingStopMarket => KrakenOrderType::TrailingStop,
            OrderType::TrailingStopLimit => KrakenOrderType::TrailingStopLimit,
            _ => anyhow::bail!("Unsupported order type: {order_type:?}"),
        };

        let mut oflags = Vec::new();
        let is_limit_order = matches!(
            order_type,
            OrderType::Limit
                | OrderType::StopLimit
                | OrderType::LimitIfTouched
                | OrderType::TrailingStopLimit
        );

        if time_in_force == TimeInForce::Fok && order_type != OrderType::Limit {
            anyhow::bail!("FOK time in force only supported for LIMIT orders on Kraken Spot");
        }

        let (timeinforce, expiretm) =
            compute_time_in_force(is_limit_order, time_in_force, expire_time)?;

        if post_only {
            oflags.push(KRAKEN_OFLAG_POST_ONLY);
        }

        if quote_quantity {
            oflags.push(KRAKEN_OFLAG_QUOTE_QUANTITY);
        }

        let mut builder = KrakenSpotAddOrderParamsBuilder::default();
        builder
            .cl_ord_id(truncate_cl_ord_id(&client_order_id))
            .broker(NAUTILUS_KRAKEN_BROKER_ID)
            .pair(raw_symbol)
            .side(kraken_side)
            .volume(quantity.to_string())
            .order_type(kraken_order_type);

        let is_conditional = matches!(
            order_type,
            OrderType::StopMarket
                | OrderType::StopLimit
                | OrderType::MarketIfTouched
                | OrderType::LimitIfTouched
                | OrderType::TrailingStopMarket
                | OrderType::TrailingStopLimit
        );

        let is_trailing = matches!(
            order_type,
            OrderType::TrailingStopMarket | OrderType::TrailingStopLimit
        );

        if is_trailing {
            if trigger_price.is_some() {
                anyhow::bail!(
                    "Kraken Spot trailing stops do not support activation trigger prices"
                );
            }

            if let Some(offset) = trailing_offset {
                builder.price(offset.to_string());
            }

            if let Some(offset) = limit_offset {
                builder.price2(offset.to_string());
            }
        } else if is_conditional {
            if let Some(trigger) = trigger_price {
                builder.price(trigger.to_string());
            }

            if let Some(limit) = price {
                builder.price2(limit.to_string());
            }
        } else if let Some(limit) = price {
            builder.price(limit.to_string());
        }

        if is_conditional {
            match trigger_type {
                Some(TriggerType::IndexPrice) => {
                    builder.trigger("index".to_string());
                }
                Some(TriggerType::LastPrice | TriggerType::Default) | None => {}
                Some(other) => {
                    anyhow::bail!(
                        "Unsupported trigger type for Kraken Spot: {other:?} (only LastPrice and IndexPrice supported)"
                    );
                }
            }
        }

        if !oflags.is_empty() {
            builder.oflags(oflags.join(","));
        }

        if let Some(tif) = timeinforce {
            builder.timeinforce(tif);
        }

        if let Some(expire) = expiretm {
            builder.expiretm(expire);
        }

        if let Some(dq) = display_qty.filter(|qty| *qty < quantity) {
            builder.displayvol(dq.to_string());
        }

        if let Some(ac) = asset_class {
            builder.asset_class(ac);
        }

        if leverage.is_some() && account_type != AccountType::Margin {
            anyhow::bail!("leverage requires spot_account_type=Margin (current: Cash)");
        }

        if let Some(n) = leverage {
            let tiers = self.leverage_tiers_cache.get_cloned(&raw_symbol);

            let (buy_tiers, sell_tiers) = tiers.ok_or_else(|| {
                anyhow::anyhow!(
                    "Leverage tiers not loaded for {raw_symbol}; cannot validate leverage {n}:1 (instruments must be initialized before submitting margin orders)"
                )
            })?;

            let valid_tiers = match order_side {
                OrderSide::Buy => buy_tiers,
                _ => sell_tiers,
            };

            let side_label = match order_side {
                OrderSide::Buy => "buy",
                _ => "sell",
            };

            if valid_tiers.is_empty() {
                anyhow::bail!("Leverage not supported for {raw_symbol} on {side_label} side");
            }

            if !valid_tiers.contains(&(n as i32)) {
                anyhow::bail!(
                    "Leverage {n}:1 not supported for {raw_symbol} on {side_label} side (valid: {valid_tiers:?})"
                );
            }

            builder.leverage(format!("{n}:1"));
        }

        if reduce_only {
            if account_type != AccountType::Margin {
                anyhow::bail!("reduce_only requires spot_account_type=Margin (current: Cash)");
            }

            builder.reduce_only(true);
        }

        builder
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build order params: {e}"))
    }
}

fn collect_spot_statuses(
    asset_pairs: &AssetPairsResponse,
) -> AHashMap<InstrumentId, MarketStatusAction> {
    asset_pairs
        .iter()
        .map(|(_, definition)| {
            let symbol_str = definition.wsname.as_ref().unwrap_or(&definition.altname);
            let normalized_symbol = normalize_spot_symbol(symbol_str.as_str());
            let instrument_id = InstrumentId::new(Symbol::new(&normalized_symbol), *KRAKEN_VENUE);
            let action = definition
                .status
                .map_or(MarketStatusAction::Trading, MarketStatusAction::from);

            (instrument_id, action)
        })
        .collect()
}

/// Maps raw symbol (altname, e.g. "XBTUSD") to leverage tiers.
type LeverageTiersCache = Arc<AtomicMap<Ustr, (Vec<i32>, Vec<i32>)>>;

/// Accumulates `OpenPositions` lots for one pair.
///
/// Each side is tracked separately, so the entry average describes the side that survives netting
/// rather than blending opposing lots.
struct OpenPositionAggregate {
    instrument_id: InstrumentId,
    signed_qty: Decimal,
    long_qty: Decimal,
    long_notional: Decimal,
    short_qty: Decimal,
    short_notional: Decimal,
}

impl OpenPositionAggregate {
    fn new(instrument_id: InstrumentId) -> Self {
        Self {
            instrument_id,
            signed_qty: Decimal::ZERO,
            long_qty: Decimal::ZERO,
            long_notional: Decimal::ZERO,
            short_qty: Decimal::ZERO,
            short_notional: Decimal::ZERO,
        }
    }

    /// Returns the entry average for the netted side, or `None` when it cannot be derived.
    fn avg_px_open(&self, side: PositionSide) -> Option<Decimal> {
        match side {
            PositionSide::Long if !self.long_qty.is_zero() => {
                Some(self.long_notional / self.long_qty)
            }
            PositionSide::Short if !self.short_qty.is_zero() => {
                Some(self.short_notional / self.short_qty)
            }
            _ => None,
        }
    }
}

struct TradeBalanceSnapshot {
    margins: Vec<MarginBalance>,
    metrics: IndexMap<String, String>,
    free_margin: Decimal,
    equity: Decimal,
}

/// Returns the base currency whose wallet balance the bulk position read reports for `instrument`,
/// or `None` when the read skips it.
///
/// The read only covers pairs quoted in the configured `spot_positions_quote_currency`, and it
/// needs a base currency to name the holding. A configured code matches in either spelling, so an
/// existing `ZEUR` setting still selects euro-quoted instruments now that they carry `EUR`. Both
/// decisions live here so that the coverage declared through
/// [`KrakenSpotHttpClient::covers_bulk_position_reports`] cannot drift from what the read actually
/// enumerates.
fn wallet_report_base_currency(
    instrument: &InstrumentAny,
    quote_currency: Ustr,
) -> Option<Currency> {
    let quote_filter = Ustr::from(normalize_currency_code(quote_currency.as_str()));
    if instrument.quote_currency().code != quote_filter {
        return None;
    }

    instrument.base_currency()
}

/// Returns the covered base currency that a `Balance` row counts toward, or `None`.
///
/// The whole key matches first, so a dotted code such as `BRK.Bx` stays whole. Otherwise a dotted
/// key counts toward the code before its last dot, as is or with trailing digits stripped, so
/// `XBT.F`, `L3.F`, `DOT28.S` and `EUR.HOLD` count toward `BTC`, `L3`, `DOT` and `EUR`.
fn covered_balance_base(key: &str, covered_bases: &HashSet<Ustr>) -> Option<Ustr> {
    let whole = Ustr::from(normalize_currency_code(key));
    if covered_bases.contains(&whole) {
        return Some(whole);
    }

    let (code, _) = key.rsplit_once('.')?;
    let base = Ustr::from(normalize_currency_code(code));
    if covered_bases.contains(&base) {
        return Some(base);
    }

    let stripped = code.trim_end_matches(|c: char| c.is_ascii_digit());
    let base = Ustr::from(normalize_currency_code(stripped));
    covered_bases.contains(&base).then_some(base)
}

/// Parses an optional `BalanceEx` credit amount, treating an absent field as zero.
///
/// Kraken only includes `credit` and `credit_used` for accounts holding a credit line, so their
/// absence means no credit rather than an unknown amount. Returns `None` when the field is present
/// but unparsable, so the caller can skip the balance rather than understate it.
fn optional_credit_amount(value: Option<&str>) -> Option<Decimal> {
    match value {
        Some(amount) => Decimal::from_str_exact(amount).ok(),
        None => Some(Decimal::ZERO),
    }
}

/// Resolves the Nautilus [`Currency`] used to denominate `TradeBalance` margin metrics.
///
/// Kraken's `TradeBalance` defaults to `ZUSD` when no asset is supplied. This maps Kraken's
/// legacy asset codes to their standard equivalents and falls back to a 2dp fiat currency for
/// unknown codes so unusual collateral assets still produce a tagged `MarginBalance`.
fn trade_balance_currency(asset: Option<&str>) -> Currency {
    let raw = asset.unwrap_or("ZUSD");
    let normalized = normalize_currency_code(raw);
    Currency::try_from_str(normalized)
        .unwrap_or_else(|| Currency::new(normalized, 2, 0, normalized, CurrencyType::Fiat))
}

fn compute_time_in_force(
    is_limit_order: bool,
    time_in_force: TimeInForce,
    expire_time: Option<UnixNanos>,
) -> anyhow::Result<(Option<String>, Option<String>)> {
    if !is_limit_order {
        return Ok((None, None));
    }

    match time_in_force {
        TimeInForce::Gtc => Ok((None, None)),
        TimeInForce::Ioc => Ok((Some("IOC".to_string()), None)),
        TimeInForce::Fok => Ok((Some("FOK".to_string()), None)),
        TimeInForce::Gtd => {
            let expire = expire_time.ok_or_else(|| {
                anyhow::anyhow!("GTD time in force requires expire_time parameter")
            })?;

            let expire_secs = expire.as_u64() / NANOSECONDS_IN_SECOND;
            Ok((Some("GTD".to_string()), Some(expire_secs.to_string())))
        }
        _ => anyhow::bail!("Unsupported time in force: {time_in_force:?}"),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
        time::Duration,
    };

    use axum::{Router, http::header, routing::post};
    use nautilus_model::{enums::OrderStatus, instruments::CurrencyPair};
    use nautilus_testkit::http::assert_http_redirect_rejected;
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_cache_instrument_keeps_previous_tokenized_pair_name() {
        let fixture: serde_json::Value = serde_json::from_str(include_str!(
            "../../../test_data/http_asset_pairs_tokenized.json"
        ))
        .unwrap();
        let definition: AssetPairInfo =
            serde_json::from_value(fixture["result"]["AAPLxUSD"].clone()).unwrap();
        let client = KrakenSpotHttpClient::default();
        let legacy = parse_tokenized_instrument(
            "AAPLSPVUSD",
            &definition,
            UnixNanos::from(1),
            UnixNanos::from(1),
        )
        .unwrap();
        let current = parse_tokenized_instrument(
            "AAPLxUSD",
            &definition,
            UnixNanos::from(2),
            UnixNanos::from(2),
        )
        .unwrap();

        client.cache_instrument(legacy);
        client.cache_instrument(current);

        let resolved = client.get_instrument_by_raw_symbol("AAPLSPVUSD").unwrap();
        assert_eq!(resolved.id(), InstrumentId::from("AAPLx/USD.KRAKEN"));
        assert_eq!(resolved.raw_symbol().as_str(), "AAPLxUSD");
        assert_eq!(resolved.ts_init(), UnixNanos::from(2));
    }

    #[tokio::test]
    async fn test_authenticated_client_rejects_redirects() {
        let client = KrakenSpotRawHttpClient::with_credentials(
            "key".into(),
            "secret".into(),
            KrakenEnvironment::Live,
            None,
            3,
            Some(0),
            None,
            None,
            None,
            10,
        )
        .unwrap()
        .client;
        assert_http_redirect_rejected(|url| async move {
            client
                .get(url, None, None, Some(3), None)
                .await
                .unwrap()
                .status
                .as_u16()
        })
        .await;
    }

    #[rstest]
    fn test_raw_client_creation() {
        let client = KrakenSpotRawHttpClient::default();
        assert!(client.credential.is_none());
    }

    #[rstest]
    fn test_raw_client_with_credentials() {
        let client = KrakenSpotRawHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            KrakenEnvironment::Live,
            None,
            60,
            None,
            None,
            None,
            None,
            KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND,
        )
        .unwrap();
        assert!(client.credential.is_some());
    }

    #[rstest]
    #[tokio::test]
    async fn test_order_request_cancellation_before_transport() {
        let client = Arc::new(KrakenSpotRawHttpClient::default());
        let guard = client.auth_mutex.lock().await;
        let cancellation_token = client.cancellation_token();
        let waiting_token = cancellation_token.clone();
        let waiting_client = Arc::clone(&client);
        let waiting = tokio::spawn(async move {
            waiting_client
                .lock_order_request(&waiting_token)
                .await
                .map(drop)
        });

        tokio::task::yield_now().await;
        client.cancel_all_requests();
        let waiting_result = tokio::time::timeout(Duration::from_secs(1), waiting)
            .await
            .expect("auth lock wait should stop on cancellation")
            .expect("auth lock task should complete");
        let request_result = client
            .send_order_request(
                Method::POST,
                "/0/private/AddOrder",
                KrakenSpotRawHttpClient::default_headers(),
                None,
                &cancellation_token,
            )
            .await;
        drop(guard);
        client.reset_cancellation_token();
        let reset_token = client.cancellation_token();

        assert!(matches!(
            waiting_result,
            Err(KrakenHttpError::RequestNotStarted(ref message))
                if message == "Request canceled before transport invocation"
        ));
        assert!(matches!(
            request_result,
            Err(KrakenHttpError::RequestNotStarted(ref message))
                if message == "Request canceled before transport invocation"
        ));
        assert!(!reset_token.is_cancelled());
    }

    #[rstest]
    #[tokio::test]
    async fn test_trade_volume_request_cancellation_before_transport() {
        let client = KrakenSpotRawHttpClient::with_credentials(
            "test_key".to_string(),
            "dGVzdF9hcGlfc2VjcmV0X2Jhc2U2NA==".to_string(),
            KrakenEnvironment::Live,
            Some("http://127.0.0.1:1".to_string()),
            1,
            None,
            None,
            None,
            None,
            KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND,
        )
        .unwrap();

        let params = SpotTradeVolumeParams {
            pair: SpotTradeVolumePairs::Names("XBTUSDT".to_string()),
        };

        client.cancel_all_requests();

        let result = client.get_trade_volume(&params).await;

        assert!(matches!(
            result,
            Err(KrakenHttpError::NetworkError(ref message))
                if message.contains("canceled") || message.contains("cancelled")
        ));
    }

    #[rstest]
    fn test_client_creation() {
        let client = KrakenSpotHttpClient::default();
        assert!(client.instruments_cache.is_empty());
    }

    #[rstest]
    fn test_client_with_credentials() {
        let client = KrakenSpotHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            KrakenEnvironment::Live,
            None,
            60,
            None,
            None,
            None,
            None,
            KRAKEN_SPOT_DEFAULT_RATE_LIMIT_PER_SECOND,
        )
        .unwrap();
        assert!(client.instruments_cache.is_empty());
    }

    #[rstest]
    fn test_nonce_generation_strictly_increasing() {
        let client = KrakenSpotRawHttpClient::default();

        let nonce1 = client.generate_nonce();
        let nonce2 = client.generate_nonce();
        let nonce3 = client.generate_nonce();

        assert!(
            nonce2 > nonce1,
            "nonce2 ({nonce2}) should be > nonce1 ({nonce1})"
        );
        assert!(
            nonce3 > nonce2,
            "nonce3 ({nonce3}) should be > nonce2 ({nonce2})"
        );
    }

    #[rstest]
    fn test_nonce_is_nanosecond_timestamp() {
        let client = KrakenSpotRawHttpClient::default();

        let nonce = client.generate_nonce();

        // Nonce should be a nanosecond timestamp (roughly 1.7e18 for Dec 2025)
        // Verify it's in a reasonable range (> 1.5e18, which is ~2017)
        assert!(
            nonce > 1_500_000_000_000_000_000,
            "Nonce should be nanosecond timestamp"
        );
    }

    #[rstest]
    #[case::gtc_limit(true, TimeInForce::Gtc, None, None, None)]
    #[case::ioc_limit(true, TimeInForce::Ioc, None, Some("IOC"), None)]
    #[case::fok_limit(true, TimeInForce::Fok, None, Some("FOK"), None)]
    #[case::gtd_limit_with_expire(
        true,
        TimeInForce::Gtd,
        Some(1_704_067_200_000_000_000_u64),
        Some("GTD"),
        Some("1704067200")
    )]
    #[case::gtc_market(false, TimeInForce::Gtc, None, None, None)]
    #[case::ioc_market(false, TimeInForce::Ioc, None, None, None)]
    fn test_compute_time_in_force_success(
        #[case] is_limit: bool,
        #[case] tif: TimeInForce,
        #[case] expire_nanos: Option<u64>,
        #[case] expected_tif: Option<&str>,
        #[case] expected_expire: Option<&str>,
    ) {
        let expire_time = expire_nanos.map(UnixNanos::from);
        let result = compute_time_in_force(is_limit, tif, expire_time).unwrap();
        assert_eq!(result.0, expected_tif.map(String::from));
        assert_eq!(result.1, expected_expire.map(String::from));
    }

    #[rstest]
    #[case::gtd_missing_expire(TimeInForce::Gtd, None, "expire_time")]
    fn test_compute_time_in_force_errors(
        #[case] tif: TimeInForce,
        #[case] expire_nanos: Option<u64>,
        #[case] expected_error: &str,
    ) {
        let expire_time = expire_nanos.map(UnixNanos::from);
        let result = compute_time_in_force(true, tif, expire_time);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains(expected_error));
    }

    #[rstest]
    fn test_build_add_order_params_sets_index_trigger_for_conditional_orders() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id = cache_test_spot_instrument(&client);

        let params = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("spot-trigger-index"),
                OrderSide::Buy,
                OrderType::StopMarket,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                None,
                Some(Price::from("50000")),
                Some(TriggerType::IndexPrice),
                None,
                None,
                false,
                false,
                false,
                None,
                None,
                AccountType::Cash,
            )
            .unwrap();

        assert_eq!(params.trigger, Some("index".to_string()));
        assert_eq!(params.price, Some("50000".to_string()));
    }

    #[rstest]
    fn test_build_add_order_params_sets_trailing_offsets() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id = cache_test_spot_instrument(&client);

        let params = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("spot-trailing"),
                OrderSide::Sell,
                OrderType::TrailingStopLimit,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("49900")),
                None,
                Some(TriggerType::LastPrice),
                Some(Decimal::from(50)),
                Some(Decimal::from(25)),
                false,
                false,
                false,
                Some(Quantity::from("0.005")),
                None,
                AccountType::Cash,
            )
            .unwrap();

        assert_eq!(params.price, Some("50".to_string()));
        assert_eq!(params.price2, Some("25".to_string()));
        assert_eq!(params.trigger, None);
        assert_eq!(params.displayvol, Some("0.005".to_string()));
    }

    #[rstest]
    #[case::below_quantity("0.5", Some("0.4"))]
    #[case::equal_to_quantity("0.4", None)]
    #[case::above_quantity("0.3", None)]
    fn test_build_add_order_params_sends_displayvol_only_below_quantity(
        #[case] quantity: &str,
        #[case] expected: Option<&str>,
    ) {
        let client = KrakenSpotHttpClient::default();
        let instrument_id = cache_test_spot_instrument(&client);

        let params = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("spot-display"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from(quantity),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000")),
                None,
                None,
                None,
                None,
                false,
                false,
                false,
                Some(Quantity::from("0.4")),
                None,
                AccountType::Cash,
            )
            .unwrap();

        assert_eq!(params.volume, quantity);
        assert_eq!(params.displayvol.as_deref(), expected);
    }

    #[rstest]
    fn test_build_add_order_params_rejects_unsupported_trigger_type() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id = cache_test_spot_instrument(&client);

        let error = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("spot-trigger-invalid"),
                OrderSide::Buy,
                OrderType::StopMarket,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                None,
                Some(Price::from("50000")),
                Some(TriggerType::MarkPrice),
                None,
                None,
                false,
                false,
                false,
                None,
                None,
                AccountType::Cash,
            )
            .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Unsupported trigger type for Kraken Spot")
        );
    }

    fn cache_spot_pair(
        client: &KrakenSpotHttpClient,
        symbol: &str,
        quote: Currency,
    ) -> InstrumentId {
        let instrument_id = InstrumentId::from(symbol);

        client.cache_instrument(InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new(instrument_id.symbol.as_str()))
                .base_currency(Currency::BTC())
                .quote_currency(quote)
                .price_precision(1)
                .size_precision(8)
                .price_increment(Price::from("0.1"))
                .size_increment(Quantity::from("0.00000001"))
                .ts_event(0.into())
                .ts_init(0.into())
                .build()
                .unwrap(),
        ));

        instrument_id
    }

    /// Bulk position coverage must answer for exactly the instruments the bulk read enumerates.
    ///
    /// The wallet read only reports pairs quoted in `spot_positions_quote_currency`, so claiming
    /// coverage for every instrument would let an absent report force-close a holding the read
    /// could never have reported.
    #[rstest]
    #[case(AccountType::Margin, true, "XBT/USDT.KRAKEN", false)]
    #[case(AccountType::Margin, false, "XBT/USDT.KRAKEN", false)]
    #[case(AccountType::Cash, false, "XBT/USDT.KRAKEN", false)]
    #[case(AccountType::Cash, true, "XBT/USDT.KRAKEN", true)]
    #[case(AccountType::Cash, true, "XBT/USD.KRAKEN", false)]
    #[case(AccountType::Cash, true, "XBT/EUR.KRAKEN", false)]
    fn test_covers_bulk_position_reports(
        #[case] account_type: AccountType,
        #[case] use_spot_position_reports: bool,
        #[case] instrument: &str,
        #[case] expected: bool,
    ) {
        let client = KrakenSpotHttpClient::default();
        cache_spot_pair(&client, "XBT/USDT.KRAKEN", Currency::USDT());
        cache_spot_pair(&client, "XBT/USD.KRAKEN", Currency::USD());

        // `XBT/EUR` is never cached, standing for an instrument the read cannot enumerate.
        let covered = client.covers_bulk_position_reports(
            InstrumentId::from(instrument),
            account_type,
            use_spot_position_reports,
            Ustr::from("USDT"),
        );

        assert_eq!(covered, expected);
    }

    /// A legacy quote code must select the same instruments as its standard spelling.
    ///
    /// Instruments now carry standard codes, so `ZEUR` has to normalize to `EUR` or an existing
    /// setting would stop matching and an absent report could close a holding the read still sees.
    #[rstest]
    fn test_covers_bulk_position_reports_accepts_legacy_quote_code() {
        let client = KrakenSpotHttpClient::default();
        let eur = cache_spot_pair(&client, "XBT/EUR.KRAKEN", Currency::EUR());
        cache_spot_pair(&client, "XBT/USDT.KRAKEN", Currency::USDT());

        let legacy =
            client.covers_bulk_position_reports(eur, AccountType::Cash, true, Ustr::from("ZEUR"));
        let standard =
            client.covers_bulk_position_reports(eur, AccountType::Cash, true, Ustr::from("EUR"));
        let other = client.covers_bulk_position_reports(
            InstrumentId::from("XBT/USDT.KRAKEN"),
            AccountType::Cash,
            true,
            Ustr::from("ZEUR"),
        );

        assert!(legacy);
        assert!(standard);
        assert!(!other);
    }

    /// A `Balance` row counts toward the covered base it names, in any spelling or suffix, and a
    /// dotted base code stays whole when it is itself covered.
    #[rstest]
    #[case::legacy("XXBT", &["BTC"], Some("BTC"))]
    #[case::standard("XBT", &["BTC"], Some("BTC"))]
    #[case::suffixed("XBT.F", &["BTC"], Some("BTC"))]
    #[case::legacy_suffixed("XXBT.F", &["BTC"], Some("BTC"))]
    #[case::margin_suffix("XBT.M", &["BTC"], Some("BTC"))]
    #[case::staked("DOT.S", &["DOT"], Some("DOT"))]
    #[case::staked_term("DOT28.S", &["DOT"], Some("DOT"))]
    #[case::staked_digit_code("ETH2.S", &["ETH"], Some("ETH"))]
    #[case::staked_term_atom("ATOM21.S", &["ATOM"], Some("ATOM"))]
    #[case::hold("EUR.HOLD", &["EUR"], Some("EUR"))]
    #[case::hold_uncovered("EUR.HOLD", &["BTC"], None)]
    #[case::bare_digit_code("ETH2", &["ETH"], None)]
    #[case::bare_digit_code_luna("LUNA2", &["LUNA"], None)]
    #[case::fee_credit("KFEE", &["BTC"], None)]
    #[case::uncovered("XXBT", &["ETH"], None)]
    #[case::digit_base_suffixed("L3.F", &["L3"], Some("L3"))]
    #[case::digit_base_before_stripped("LUNA2.S", &["LUNA2", "LUNA"], Some("LUNA2"))]
    #[case::digit_base_stripped("LUNA2.S", &["LUNA"], Some("LUNA"))]
    #[case::dotted_base_whole("BRK.Bx", &["BRK.Bx", "BRK"], Some("BRK.Bx"))]
    #[case::dotted_base_prefix("BRK.Bx", &["BRK"], Some("BRK"))]
    fn test_covered_balance_base(
        #[case] key: &str,
        #[case] covered: &[&str],
        #[case] expected: Option<&str>,
    ) {
        let covered_bases: HashSet<Ustr> = covered.iter().map(|code| Ustr::from(code)).collect();

        assert_eq!(
            covered_balance_base(key, &covered_bases),
            expected.map(Ustr::from)
        );
    }

    /// An order the venue placed, answered with a transaction ID the model cannot hold, returns the
    /// typed error: an untyped one would read as a command never sent and reject a live order.
    #[rstest]
    #[tokio::test]
    async fn test_submit_order_returns_a_typed_error_for_an_invalid_order_id() {
        use axum::{Router, http::header, routing::any};

        let body = include_str!("../../../test_data/http_add_order_spot.json")
            .replace("OUF4EM-FRGI2-MQMWZD", "");

        let app = Router::new().route(
            "/0/private/AddOrder",
            any(move || {
                let body = body.clone();
                async move { ([(header::CONTENT_TYPE, "application/json")], body) }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = KrakenSpotHttpClient::with_credentials(
            "test".to_string(),
            "c2VjcmV0".to_string(),
            KrakenEnvironment::Live,
            Some(format!("http://{addr}")),
            10,
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        let instrument_id = cache_test_spot_instrument(&client);

        let error = client
            .submit_order(
                AccountId::from("KRAKEN-001"),
                instrument_id,
                ClientOrderId::from("O-SUBMIT"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("0.00100000"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000.0")),
                None,
                None,
                None,
                None,
                false,
                false,
                false,
                None,
                None,
                AccountType::Cash,
            )
            .await
            .unwrap_err();

        assert!(
            matches!(
                error.downcast_ref::<KrakenSubmitOrderError>(),
                Some(KrakenSubmitOrderError::InvalidOrderId { detail })
                    if detail.starts_with("Invalid order_id '' in Kraken spot submit response")
            ),
            "{error:#}"
        );
    }

    /// A spot command that can change venue state, with the endpoint it writes to.
    #[derive(Clone, Copy, Debug)]
    enum StateChangingSpotCommand {
        CancelOrder,
        CancelAll,
        EditOrder,
    }

    impl StateChangingSpotCommand {
        fn endpoint(self) -> &'static str {
            match self {
                Self::CancelOrder => "/0/private/CancelOrder",
                Self::CancelAll => "/0/private/CancelAll",
                Self::EditOrder => "/0/private/EditOrder",
            }
        }

        async fn send(
            self,
            client: &KrakenSpotRawHttpClient,
        ) -> anyhow::Result<(), KrakenHttpError> {
            match self {
                Self::CancelOrder => {
                    let params = KrakenSpotCancelOrderParamsBuilder::default()
                        .txid("V-001".to_string())
                        .build()
                        .expect("cancel params should build");
                    client.cancel_order(&params).await.map(|_| ())
                }
                Self::CancelAll => client.cancel_all_orders().await.map(|_| ()),
                Self::EditOrder => {
                    let params = KrakenSpotEditOrderParamsBuilder::default()
                        .pair(Ustr::from("XXBTZUSD"))
                        .txid("V-001".to_string())
                        .volume("0.00100000".to_string())
                        .build()
                        .expect("edit params should build");
                    client.edit_order(&params).await.map(|_| ())
                }
            }
        }
    }

    /// A retryable transport failure as the mock venue presents it.
    #[derive(Clone, Copy, Debug)]
    enum RetryableTransportFailure {
        /// Accepted connections are dropped before any response, failing at the transport layer.
        DroppedConnection,
        /// HTTP 429, which the client classifies as a retryable network error.
        Http429,
        /// HTTP 500, which the client classifies as a retryable network error.
        Http500,
        /// HTTP 200 carrying a rate-limit error array, Kraken's other retryable class.
        ApiRateLimit,
    }

    /// Serves `endpoint` with the given failure and counts the requests that reach it.
    async fn spawn_failing_spot_mock(
        endpoint: &'static str,
        failure: RetryableTransportFailure,
    ) -> (String, Arc<AtomicUsize>) {
        use axum::{Router, http::StatusCode, routing::post};

        let request_count = Arc::new(AtomicUsize::new(0));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        match failure {
            RetryableTransportFailure::DroppedConnection => {
                let handler_count = request_count.clone();

                tokio::spawn(async move {
                    loop {
                        match listener.accept().await {
                            Ok((socket, _)) => {
                                handler_count.fetch_add(1, Ordering::Relaxed);
                                drop(socket);
                            }
                            Err(_) => return,
                        }
                    }
                });
            }
            RetryableTransportFailure::ApiRateLimit => {
                let handler_count = request_count.clone();
                let router = Router::new().route(
                    endpoint,
                    post(move || {
                        let handler_count = handler_count.clone();

                        async move {
                            use axum::response::IntoResponse;

                            handler_count.fetch_add(1, Ordering::Relaxed);

                            (
                                [(axum::http::header::CONTENT_TYPE, "application/json")],
                                r#"{"error":["EAPI:Rate limit exceeded"],"result":null}"#,
                            )
                                .into_response()
                        }
                    }),
                );

                tokio::spawn(async move {
                    axum::serve(listener, router).await.unwrap();
                });
            }
            RetryableTransportFailure::Http429 | RetryableTransportFailure::Http500 => {
                let status = match failure {
                    RetryableTransportFailure::Http429 => StatusCode::TOO_MANY_REQUESTS,
                    RetryableTransportFailure::Http500 => StatusCode::INTERNAL_SERVER_ERROR,
                    RetryableTransportFailure::DroppedConnection
                    | RetryableTransportFailure::ApiRateLimit => unreachable!(),
                };

                let handler_count = request_count.clone();
                let router = Router::new().route(
                    endpoint,
                    post(move || {
                        let handler_count = handler_count.clone();
                        async move {
                            handler_count.fetch_add(1, Ordering::Relaxed);
                            status
                        }
                    }),
                );

                tokio::spawn(async move {
                    axum::serve(listener, router).await.unwrap();
                });
            }
        }

        (format!("http://{addr}"), request_count)
    }

    /// Builds a client with retries enabled (three retries, millisecond backoff) so send-once
    /// behavior comes from the command's transport, not from the retry configuration.
    fn retry_enabled_spot_client(base_url: String) -> KrakenSpotRawHttpClient {
        KrakenSpotRawHttpClient::with_credentials(
            "test".to_string(),
            "c2VjcmV0".to_string(),
            KrakenEnvironment::Live,
            Some(base_url),
            10,
            Some(3),
            Some(1),
            Some(2),
            None,
            100,
        )
        .unwrap()
    }

    /// A spot command that can change venue state reaches the venue exactly once on a retryable
    /// failure: a retransmitted cancel or edit may act on venue state twice.
    #[rstest]
    #[case::cancel_order_dropped_connection(
        StateChangingSpotCommand::CancelOrder,
        RetryableTransportFailure::DroppedConnection
    )]
    #[case::cancel_order_http_429(
        StateChangingSpotCommand::CancelOrder,
        RetryableTransportFailure::Http429
    )]
    #[case::cancel_order_http_500(
        StateChangingSpotCommand::CancelOrder,
        RetryableTransportFailure::Http500
    )]
    #[case::cancel_order_api_rate_limit(
        StateChangingSpotCommand::CancelOrder,
        RetryableTransportFailure::ApiRateLimit
    )]
    #[case::cancel_all_dropped_connection(
        StateChangingSpotCommand::CancelAll,
        RetryableTransportFailure::DroppedConnection
    )]
    #[case::cancel_all_http_429(
        StateChangingSpotCommand::CancelAll,
        RetryableTransportFailure::Http429
    )]
    #[case::cancel_all_http_500(
        StateChangingSpotCommand::CancelAll,
        RetryableTransportFailure::Http500
    )]
    #[case::cancel_all_api_rate_limit(
        StateChangingSpotCommand::CancelAll,
        RetryableTransportFailure::ApiRateLimit
    )]
    #[case::edit_order_dropped_connection(
        StateChangingSpotCommand::EditOrder,
        RetryableTransportFailure::DroppedConnection
    )]
    #[case::edit_order_http_429(
        StateChangingSpotCommand::EditOrder,
        RetryableTransportFailure::Http429
    )]
    #[case::edit_order_http_500(
        StateChangingSpotCommand::EditOrder,
        RetryableTransportFailure::Http500
    )]
    #[case::edit_order_api_rate_limit(
        StateChangingSpotCommand::EditOrder,
        RetryableTransportFailure::ApiRateLimit
    )]
    #[tokio::test]
    async fn test_state_changing_spot_command_sends_once_on_retryable_failure(
        #[case] command: StateChangingSpotCommand,
        #[case] failure: RetryableTransportFailure,
    ) {
        let (base_url, request_count) = spawn_failing_spot_mock(command.endpoint(), failure).await;
        let client = retry_enabled_spot_client(base_url);

        let result = command.send(&client).await;

        // The failing attempt must be retryable-class, so the single request count below
        // proves the command's transport is send-once rather than the failure being final.
        assert!(
            result.as_ref().is_err_and(kraken_http_should_retry),
            "{command:?} on {failure:?} must fail retryably, received {result:?}"
        );
        assert_eq!(
            request_count.load(Ordering::Relaxed),
            1,
            "{command:?} on {failure:?} must reach the venue exactly once"
        );
    }

    /// Reads keep the retrying transport: a transient HTTP 500 is retried and then succeeds.
    #[tokio::test]
    async fn test_spot_read_request_still_retries_transient_failure() {
        use axum::{
            Router,
            http::{StatusCode, header},
            routing::any,
        };

        let request_count = Arc::new(AtomicUsize::new(0));
        let handler_count = request_count.clone();
        let body = include_str!("../../../test_data/http_server_time.json").to_string();

        let router = Router::new().route(
            "/0/public/Time",
            any(move || {
                let handler_count = handler_count.clone();
                let body = body.clone();

                async move {
                    use axum::response::IntoResponse;

                    if handler_count.fetch_add(1, Ordering::Relaxed) == 0 {
                        StatusCode::INTERNAL_SERVER_ERROR.into_response()
                    } else {
                        ([(header::CONTENT_TYPE, "application/json")], body).into_response()
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, router).await.unwrap();
        });

        let client = retry_enabled_spot_client(format!("http://{addr}"));

        let server_time = client.get_server_time().await.unwrap();

        assert_eq!(request_count.load(Ordering::Relaxed), 2);
        assert_eq!(server_time.unixtime, 1_762_820_224);
        assert_eq!(server_time.rfc1123, "Tue, 11 Nov 25 00:17:04 +0000");
    }

    fn cache_test_spot_instrument(client: &KrakenSpotHttpClient) -> InstrumentId {
        let instrument_id = InstrumentId::from("XBT/USD.KRAKEN");

        client.cache_instrument(InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(instrument_id)
                .raw_symbol(Symbol::new("XBTUSD"))
                .base_currency(Currency::BTC())
                .quote_currency(Currency::USD())
                .price_precision(1)
                .size_precision(8)
                .price_increment(Price::from("0.1"))
                .size_increment(Quantity::from("0.00000001"))
                .ts_event(0.into())
                .ts_init(0.into())
                .build()
                .unwrap(),
        ));

        instrument_id
    }

    fn cache_test_spot_instrument_with_leverage(
        client: &KrakenSpotHttpClient,
        leverage_buy: &[i32],
        leverage_sell: &[i32],
    ) -> InstrumentId {
        let instrument_id = cache_test_spot_instrument(client);

        let InstrumentAny::CurrencyPair(mut instrument) = client
            .get_cached_instrument(&instrument_id.symbol.inner())
            .unwrap()
        else {
            panic!("expected currency pair");
        };

        instrument.info = Some(Params::new(
            [(
                KRAKEN_LEVERAGE_TIERS_KEY.to_owned(),
                serde_json::json!([leverage_buy, leverage_sell]),
            )]
            .into(),
        ));
        client.cache_instrument(instrument.into());
        instrument_id
    }

    #[rstest]
    fn test_build_add_order_params_leverage_serialized_as_ratio() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id =
            cache_test_spot_instrument_with_leverage(&client, &[2, 3, 5], &[2, 3, 5]);

        let params = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("spot-margin-buy"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000")),
                None,
                None,
                None,
                None,
                false,
                false,
                false,
                None,
                Some(3),
                AccountType::Margin,
            )
            .unwrap();

        assert_eq!(params.leverage, Some("3:1".to_string()));
    }

    #[rstest]
    fn test_build_add_order_params_invalid_leverage_rejected() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id =
            cache_test_spot_instrument_with_leverage(&client, &[2, 3, 5], &[2, 3, 5]);

        let err = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("spot-margin-bad"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000")),
                None,
                None,
                None,
                None,
                false,
                false,
                false,
                None,
                Some(7),
                AccountType::Margin,
            )
            .unwrap_err();

        assert!(
            err.to_string().contains("not supported"),
            "Expected tier-validation error: {err}"
        );
    }

    #[rstest]
    fn test_build_add_order_params_no_leverage_is_cash() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id =
            cache_test_spot_instrument_with_leverage(&client, &[2, 3, 5], &[2, 3, 5]);

        let params = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("spot-cash"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000")),
                None,
                None,
                None,
                None,
                false,
                false,
                false,
                None,
                None,
                AccountType::Cash,
            )
            .unwrap();

        assert_eq!(
            params.leverage, None,
            "Cash order should not have leverage field"
        );
    }

    #[rstest]
    fn test_build_add_order_params_rejects_per_order_leverage_in_cash_mode() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id = cache_test_spot_instrument(&client);

        let err = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("cash-with-leverage"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000")),
                None,
                None,
                None,
                None,
                false,
                false,
                false,
                None,
                Some(3),
                AccountType::Cash,
            )
            .unwrap_err();

        assert!(
            err.to_string().contains("Margin"),
            "Expected Margin mode rejection: {err}"
        );
    }

    #[rstest]
    fn test_build_add_order_params_reduce_only_forwarded_in_margin_mode() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id = cache_test_spot_instrument(&client);

        let params = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("margin-reduce-only"),
                OrderSide::Sell,
                OrderType::Limit,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000")),
                None,
                None,
                None,
                None,
                true,
                false,
                false,
                None,
                None,
                AccountType::Margin,
            )
            .unwrap();

        assert_eq!(params.reduce_only, Some(true));
    }

    #[rstest]
    fn test_build_add_order_params_rejects_reduce_only_in_cash_mode() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id = cache_test_spot_instrument(&client);

        let err = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("cash-reduce-only"),
                OrderSide::Sell,
                OrderType::Limit,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000")),
                None,
                None,
                None,
                None,
                true,
                false,
                false,
                None,
                None,
                AccountType::Cash,
            )
            .unwrap_err();

        assert!(
            err.to_string().contains("reduce_only requires"),
            "expected reduce_only Margin rejection: {err}"
        );
    }

    #[rstest]
    fn test_build_add_order_params_rejects_leverage_when_tiers_not_loaded() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id = cache_test_spot_instrument(&client);

        let err = client
            .build_add_order_params(
                instrument_id,
                ClientOrderId::new("missing-tiers"),
                OrderSide::Buy,
                OrderType::Limit,
                Quantity::from("0.01"),
                TimeInForce::Gtc,
                None,
                Some(Price::from("50000")),
                None,
                None,
                None,
                None,
                false,
                false,
                false,
                None,
                Some(3),
                AccountType::Margin,
            )
            .unwrap_err();

        assert!(
            err.to_string().contains("Leverage tiers not loaded"),
            "expected cache-miss rejection: {err}"
        );
    }

    #[rstest]
    #[case::venue_id(None, Some(VenueOrderId::from("V-ORDER-001")))]
    #[case::client_id(Some(ClientOrderId::new("C-ORDER-001")), None)]
    #[tokio::test]
    async fn test_modify_order_returns_supplied_venue_id(
        #[case] client_order_id: Option<ClientOrderId>,
        #[case] venue_order_id: Option<VenueOrderId>,
    ) {
        let app = Router::new().route(
            "/0/private/AmendOrder",
            post(|| async {
                (
                    [(header::CONTENT_TYPE, "application/json")],
                    include_str!("../../../test_data/http_amend_order_spot.json"),
                )
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = KrakenSpotHttpClient::with_credentials(
            "test".to_string(),
            "c2VjcmV0".to_string(),
            KrakenEnvironment::Live,
            Some(format!("http://{addr}")),
            10,
            None,
            None,
            None,
            None,
            10,
        )
        .unwrap();
        let instrument_id = cache_test_spot_instrument(&client);

        let result = client
            .modify_order(
                instrument_id,
                client_order_id,
                venue_order_id,
                Some(Quantity::from("0.02")),
                Some(Price::from("51000.0")),
                None,
            )
            .await
            .unwrap();

        assert_eq!(result, venue_order_id);
    }

    #[rstest]
    #[tokio::test]
    async fn test_modify_order_without_ids_fails() {
        let client = KrakenSpotHttpClient::default();
        let instrument_id = cache_test_spot_instrument(&client);

        let err = client
            .modify_order(
                instrument_id,
                None,
                None,
                Some(Quantity::from("0.02")),
                Some(Price::from("51000.0")),
                None,
            )
            .await
            .unwrap_err();

        assert!(
            err.to_string()
                .contains("Either client_order_id or venue_order_id must be provided"),
            "expected missing ID rejection: {err}"
        );
    }

    #[rstest]
    #[case::unbounded(None, None, 100_000_000_000, false)]
    #[case::start_excludes_same_second(Some(100), None, 100_999_999_999, true)]
    #[case::start_includes_next_second(Some(100), None, 101_000_000_000, false)]
    #[case::negative_start_includes_all(Some(-1), None, 0, false)]
    #[case::end_bound_can_hide_newer(None, Some(200), 101_000_000_000, true)]
    fn test_closed_orders_scope_window_bounds(
        #[case] start_ts: Option<i64>,
        #[case] end_ts: Option<i64>,
        #[case] earliest_match_ns: u64,
        #[case] expected_could_miss: bool,
    ) {
        let scope = ClosedOrdersScope::from_bounds(start_ts, end_ts);
        assert_eq!(
            scope.could_miss_order_from(UnixNanos::from(earliest_match_ns)),
            expected_could_miss
        );
        assert!(
            ClosedOrdersScope::Skipped.could_miss_order_from(UnixNanos::from(earliest_match_ns))
        );
    }

    async fn spawn_spot_http_client(app: Router) -> (KrakenSpotHttpClient, InstrumentId) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        let client = KrakenSpotHttpClient::with_credentials(
            "test".to_string(),
            "c2VjcmV0".to_string(),
            KrakenEnvironment::Live,
            Some(format!("http://{addr}")),
            10,
            None,
            None,
            None,
            None,
            100,
        )
        .unwrap();
        let instrument_id = cache_test_spot_instrument(&client);
        (client, instrument_id)
    }

    fn spot_order_report(
        account_id: AccountId,
        instrument_id: InstrumentId,
        client_order_id: &str,
        venue_order_id: &str,
        status: OrderStatus,
        qty: &str,
        filled_qty: &str,
    ) -> OrderStatusReport {
        OrderStatusReport::new(
            account_id,
            instrument_id,
            Some(ClientOrderId::new(client_order_id)),
            VenueOrderId::from(venue_order_id),
            Some(OrderSide::Buy),
            OrderType::Limit,
            TimeInForce::Gtc,
            status,
            Quantity::from(qty),
            Quantity::from(filled_qty),
            UnixNanos::from(1_700_000_099_000_000_000_u64),
            UnixNanos::from(1_700_000_130_000_000_000_u64),
            UnixNanos::default(),
            None,
        )
    }

    fn spot_trade_json(ordertxid: &str, pair: &str, side: &str, time: f64) -> serde_json::Value {
        serde_json::json!({
            "ordertxid": ordertxid,
            "pair": pair,
            "time": time,
            "type": side,
            "ordertype": "limit",
            "price": "50000.0",
            "cost": "500.0",
            "fee": "0.5",
            "vol": "0.01000000",
        })
    }

    #[tokio::test]
    async fn test_request_order_fill_reports_chunks_query_trades_and_handles_minimal_payload() {
        let bodies = Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let recorded = Arc::clone(&bodies);
        let app = Router::new().route(
            "/0/private/QueryTrades",
            post(move |body: String| {
                let recorded = Arc::clone(&recorded);
                async move {
                    let fields: AHashMap<String, String> =
                        serde_urlencoded::from_str(&body).unwrap();
                    assert!(!fields.contains_key("trades"));
                    let txids: Vec<&str> = fields["txid"].split(',').collect();
                    let mut result = serde_json::Map::new();

                    for (idx, txid) in txids.iter().enumerate() {
                        let mut trade = spot_trade_json(
                            "O-CHUNK-1",
                            "XBTUSD",
                            "buy",
                            1_700_000_100.0 + (idx as f64),
                        );
                        trade["postxid"] = serde_json::Value::Null;
                        trade["margin"] = serde_json::Value::Null;
                        trade["misc"] = serde_json::Value::Null;
                        result.insert((*txid).to_string(), trade);
                    }

                    recorded.lock().await.push(txids.len());
                    axum::Json(serde_json::json!({"error": [], "result": result}))
                }
            }),
        );

        let (client, instrument_id) = spawn_spot_http_client(app).await;
        let account_id = AccountId::from("KRAKEN-001");
        let client_order_id = ClientOrderId::new("O-CLIENT-CHUNK");
        let report = spot_order_report(
            account_id,
            instrument_id,
            client_order_id.as_str(),
            "O-CHUNK-1",
            OrderStatus::Filled,
            "0.25000000",
            "0.25000000",
        );

        let mut ids: Vec<String> = (0..25).map(|i| format!("T-CHUNK-{i:02}")).collect();
        ids.push("T-CHUNK-00".to_string());

        let fills = client
            .request_order_fill_reports(account_id, &report, Some(&ids), true)
            .await
            .unwrap();

        assert_eq!(*bodies.lock().await, vec![20, 5]);
        assert_eq!(fills.len(), 25);
        assert!(
            fills
                .iter()
                .all(|fill| fill.client_order_id == Some(client_order_id))
        );
    }

    #[rstest]
    #[case::missing_trade(None, "omitted trade")]
    #[case::wrong_order(Some(("O-OTHER", "XBTUSD", "buy")), "for order O-OTHER")]
    #[case::unknown_pair(Some(("O-EXPECTED", "SOLUSD", "buy")), "not in cache for pair SOLUSD")]
    #[case::mismatched_pair(
        Some(("O-EXPECTED", "ETHUSD", "buy")),
        "resolved to ETH/USD.KRAKEN"
    )]
    #[case::wrong_side(Some(("O-EXPECTED", "XBTUSD", "sell")), "did not match order side")]
    #[tokio::test]
    async fn test_request_order_fill_reports_rejects_invalid_query_trades_response(
        #[case] trade: Option<(&str, &str, &str)>,
        #[case] expected_err: &str,
    ) {
        let result = match trade {
            Some((ordertxid, pair, side)) => serde_json::json!({
                "T-BAD-1": spot_trade_json(ordertxid, pair, side, 1_700_000_100.0)
            }),
            None => serde_json::json!({}),
        };
        let app = Router::new().route(
            "/0/private/QueryTrades",
            post(move || {
                let result = result.clone();
                async move { axum::Json(serde_json::json!({"error": [], "result": result})) }
            }),
        );

        let (client, instrument_id) = spawn_spot_http_client(app).await;
        client.cache_instrument(InstrumentAny::CurrencyPair(
            CurrencyPair::builder()
                .instrument_id(InstrumentId::from("ETH/USD.KRAKEN"))
                .raw_symbol(Symbol::new("ETHUSD"))
                .base_currency(Currency::ETH())
                .quote_currency(Currency::USD())
                .price_precision(2)
                .size_precision(8)
                .price_increment(Price::from("0.01"))
                .size_increment(Quantity::from("0.00000001"))
                .ts_event(0.into())
                .ts_init(0.into())
                .build()
                .unwrap(),
        ));
        let account_id = AccountId::from("KRAKEN-001");
        let report = spot_order_report(
            account_id,
            instrument_id,
            "O-CLIENT",
            "O-EXPECTED",
            OrderStatus::Filled,
            "0.01000000",
            "0.01000000",
        );

        let err = client
            .request_order_fill_reports(account_id, &report, Some(&["T-BAD-1".to_string()]), true)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains(expected_err),
            "expected '{expected_err}', received: {err:#}"
        );
    }

    #[tokio::test]
    async fn test_request_order_fill_reports_marks_unresolved_scoped_trade_incomplete() {
        let app = Router::new().route(
            "/0/private/TradesHistory",
            post(|body: String| async move {
                let result = if body.contains("ofs=0") {
                    serde_json::json!({
                        "trades": {
                            "T-UNKNOWN": spot_trade_json("O-EXPECTED", "NOSUCHPAIR", "buy", 1_700_000_100.0)
                        },
                        "count": 1,
                    })
                } else {
                    serde_json::json!({"trades": {}, "count": 0})
                };
                axum::Json(serde_json::json!({"error": [], "result": result}))
            }),
        );

        let (client, instrument_id) = spawn_spot_http_client(app).await;
        let account_id = AccountId::from("KRAKEN-001");
        let report = spot_order_report(
            account_id,
            instrument_id,
            "O-CLIENT",
            "O-EXPECTED",
            OrderStatus::Canceled,
            "0.10000000",
            "0.01000000",
        );

        let err = client
            .request_order_fill_reports(account_id, &report, None, false)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("Incomplete TradesHistory"),
            "{err:#}"
        );
    }

    #[tokio::test]
    async fn test_request_order_status_reports_deduplicates_and_drops_skipped_open_row() {
        let open_row = |vol_exec: &str, trades: serde_json::Value| {
            serde_json::json!({
                "status": "open",
                "opentm": 1_700_000_000.0,
                "descr": {
                    "pair": "XBTUSD",
                    "type": "buy",
                    "ordertype": "limit",
                    "price": "50000.0",
                    "price2": "0",
                    "leverage": "none",
                    "order": "buy 1.0 XBTUSD @ limit 50000.0"
                },
                "vol": "1.00000000",
                "vol_exec": vol_exec,
                "cost": "0.00000",
                "fee": "0.00000",
                "price": "0.00000",
                "misc": "",
                "oflags": "",
                "trades": trades
            })
        };
        let closed_ok = serde_json::json!({
            "status": "closed",
            "opentm": 1_700_000_000.0,
            "closetm": 1_700_000_005.0,
            "descr": {
                "pair": "XBTUSD",
                "type": "buy",
                "ordertype": "limit",
                "price": "50000.0",
                "price2": "0",
                "leverage": "none",
                "order": "buy 1.0 XBTUSD @ limit 50000.0"
            },
            "vol": "1.00000000",
            "vol_exec": "1.00000000",
            "cost": "50000.00000",
            "fee": "10.00000",
            "price": "50000.00000",
            "misc": "",
            "oflags": ""
        });
        let closed_unparsable = serde_json::json!({
            "status": "closed",
            "opentm": 1_700_000_000.0,
            "closetm": 1_700_000_006.0,
            "descr": {
                "pair": "XBTUSD",
                "type": "buy",
                "ordertype": "limit",
                "price": "50000.0",
                "price2": "0",
                "leverage": "none",
                "order": "buy 1.0 XBTUSD @ limit 50000.0"
            },
            "vol": "not-a-number",
            "vol_exec": "1.00000000",
            "cost": "50000.00000",
            "fee": "10.00000",
            "price": "50000.00000",
            "misc": "",
            "oflags": ""
        });
        let app = Router::new()
            .route(
                "/0/private/OpenOrders",
                post({
                    let open = serde_json::json!({
                        "O-DEDUP": open_row("0.40000000", serde_json::json!(["T-OPEN-ONLY"])),
                        "O-SKIP": open_row("0.00000000", serde_json::json!([])),
                    });
                    move || {
                        let open = open.clone();
                        async move {
                            axum::Json(serde_json::json!({"error": [], "result": {"open": open}}))
                        }
                    }
                }),
            )
            .route(
                "/0/private/ClosedOrders",
                post({
                    let closed = serde_json::json!({
                        "O-DEDUP": closed_ok,
                        "O-SKIP": closed_unparsable,
                    });
                    move |body: String| {
                        let closed = closed.clone();
                        async move {
                            let result = if body.contains("ofs=0") {
                                serde_json::json!({"closed": closed, "count": 2})
                            } else {
                                serde_json::json!({"closed": {}, "count": 0})
                            };
                            axum::Json(serde_json::json!({"error": [], "result": result}))
                        }
                    }
                }),
            );

        let (client, instrument_id) = spawn_spot_http_client(app).await;
        let read = client
            .request_order_status_reports_checked(
                AccountId::from("KRAKEN-001"),
                Some(instrument_id),
                None,
                None,
                false,
                None,
            )
            .await
            .unwrap();

        assert_eq!(read.reports.len(), 1);
        assert_eq!(
            read.reports[0].venue_order_id,
            VenueOrderId::from("O-DEDUP")
        );
        assert_eq!(read.reports[0].order_status, OrderStatus::Filled);
        assert!(
            !read
                .order_trades
                .contains_key(&VenueOrderId::from("O-DEDUP"))
        );
        assert!(!read.coverage.is_complete());
    }
}
