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

//! Provides the HTTP client integration for the Ax REST API.

use std::{
    collections::{HashMap, HashSet},
    fmt::Debug,
    num::NonZeroU32,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use http::Method;
use jiff::{Timestamp, civil::Date};
use nautilus_core::{
    AtomicMap, AtomicTime, UUID4,
    nanos::UnixNanos,
    string::secret::{REDACTED, SecretString},
    time::get_atomic_clock_realtime,
};
use nautilus_model::{
    data::{
        Bar, BookOrder, FundingRateUpdate, IndexPriceUpdate, TradeTick, bar::get_bar_interval_ns,
    },
    enums::{BookType, OrderSide, OrderStatus, OrderType, TimeInForce},
    events::AccountState,
    fees::MakerTakerFeeRates,
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{Instrument, any::InstrumentAny},
    orderbook::OrderBook,
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{Price, Quantity},
};
use nautilus_network::{
    backoff::ExponentialBackoff,
    http::{HttpClient, HttpClientError, HttpRedirectPolicy, create_standard_nautilus_headers},
    ratelimiter::quota::Quota,
    retry::{RetryConfig, RetryError, RetryManager},
};
use parking_lot::RwLock;
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    error::{AxErrorResponse, AxHttpError},
    models::{
        AuthenticateApiKeyRequest, AxAuthenticateResponse, AxBalancesResponse, AxBookResponse,
        AxCancelAllOrdersResponse, AxCancelOrderResponse, AxCandle, AxCandleResponse,
        AxCandlesResponse, AxFillsResponse, AxFundingRatesResponse, AxFundingSlotsResponse,
        AxInitialMarginRequirementResponse, AxInstrument, AxInstrumentsResponse,
        AxOpenOrdersResponse, AxOrderDetail, AxOrderRejectReason, AxOrderStatusDetail,
        AxOrderStatusQueryResponse, AxOrdersResponse, AxPlaceOrderResponse, AxPositionsResponse,
        AxPreviewAggressiveLimitOrderResponse, AxReplaceOrderResponse, AxRiskSnapshotResponse,
        AxTicker, AxTickerResponse, AxTickersResponse, AxTradesResponse, AxTransactionsResponse,
        AxUnderlyingPricesResponse, AxWhoAmI, CancelAllOrdersRequest, CancelOrderRequest,
        PlaceOrderRequest, PreviewAggressiveLimitOrderRequest, ReplaceOrderRequest,
    },
    parse::{
        parse_account_state, parse_bar, parse_fill_report, parse_funding_rate, parse_index_price,
        parse_instrument, parse_order_detail_status_report, parse_order_status,
        parse_order_status_report, parse_position_status_report, parse_trade_tick,
        update_order_report_timestamps,
    },
    query::{
        GetBookParams, GetCandleParams, GetCandlesParams, GetFillsParams, GetFundingRatesParams,
        GetFundingSlotsParams, GetInstrumentParams, GetOpenOrdersParams, GetOrderStatusParams,
        GetOrdersParams, GetTickerParams, GetTickersParams, GetTradesParams, GetTransactionsParams,
        GetUnderlyingPricesParams,
    },
};
use crate::common::{
    consts::{
        AX_FILLS_MAX_LOOKBACK_DAYS, AX_HTTP_SANDBOX_URL, AX_HTTP_URL, AX_ORDERS_SANDBOX_URL,
        AX_ORDERS_URL,
    },
    credential::Credential,
    enums::{AxCandleWidth, AxOrderStatus},
    parse::{ax_timestamp_stn_to_unix_nanos, cid_to_client_order_id, client_order_id_to_cid},
};

/// Default Ax REST API rate limit.
///
/// Conservative default of 10 requests per second.
pub static AX_REST_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant")
});

const AX_GLOBAL_RATE_KEY: &str = "architect:global";

/// Raw HTTP client for low-level AX Exchange API operations.
///
/// This client handles request/response operations with the AX Exchange API,
/// returning venue-specific response types. It does not parse to Nautilus domain types.
/// Order-management operations require `orders_base_url` when `base_url` is a custom endpoint.
pub struct AxRawHttpClient {
    base_url: String,
    orders_base_url: Option<String>,
    client: HttpClient,
    credential: Option<Credential>,
    session_token: RwLock<Option<SecretString>>,
    retry_manager: RetryManager<AxHttpError>,
    cancellation_token: RwLock<CancellationToken>,
}

impl Default for AxRawHttpClient {
    fn default() -> Self {
        Self::new(None, None, 60, 3, 1000, 10_000, None)
            .expect("Failed to create default AxRawHttpClient")
    }
}

impl Debug for AxRawHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let has_session_token = self.session_token.read().is_some();
        f.debug_struct(stringify!(AxRawHttpClient))
            .field("base_url", &self.base_url)
            .field("orders_base_url", &self.orders_base_url)
            .field("has_credentials", &self.credential.is_some())
            .field("has_session_token", &has_session_token)
            .finish()
    }
}

impl AxRawHttpClient {
    /// Returns the base URL for this client.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    fn orders_base_url(&self) -> Result<&str, AxHttpError> {
        self.orders_base_url.as_deref().ok_or_else(|| {
            AxHttpError::ValidationError(
                "Orders base URL is required for order-management operations with a custom API base URL"
                    .to_string(),
            )
        })
    }

    /// Returns a masked version of the API key for logging purposes.
    #[must_use]
    pub fn api_key_masked(&self) -> String {
        self.credential
            .as_ref()
            .map_or_else(|| "None".to_string(), |c| c.masked_api_key())
    }

    /// Cancel all pending HTTP requests.
    pub fn cancel_all_requests(&self) {
        self.cancellation_token.read().cancel();
    }

    /// Replaces the cancelled token so new requests can proceed after reconnect.
    pub fn reset_cancellation_token(&self) {
        *self.cancellation_token.write() = CancellationToken::new();
    }

    /// Get a clone of the current cancellation token.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.read().clone()
    }

    /// Creates a new [`AxRawHttpClient`] using the default Ax HTTP URL.
    ///
    /// # Errors
    ///
    /// Returns an error if the retry manager cannot be created.
    pub fn new(
        base_url: Option<String>,
        orders_base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, AxHttpError> {
        let retry_config = retry_config(
            timeout_secs,
            max_retries,
            retry_delay_ms,
            retry_delay_max_ms,
        )?;
        let retry_manager = RetryManager::new(retry_config);
        let (base_url, orders_base_url) = resolve_base_urls(base_url, orders_base_url);

        Ok(Self {
            base_url,
            orders_base_url,
            client: HttpClient::builder()
                .redirect_policy(HttpRedirectPolicy::Reject)
                .headers(Self::default_headers())
                .keyed_quotas(Self::rate_limiter_quotas())
                .default_quota(*AX_REST_QUOTA)
                .timeout_secs(timeout_secs)
                .maybe_proxy_url(proxy_url)
                .build()
                .map_err(|e| {
                    AxHttpError::NetworkError(format!("Failed to create HTTP client: {e}"))
                })?,
            credential: None,
            session_token: RwLock::new(None),
            retry_manager,
            cancellation_token: RwLock::new(CancellationToken::new()),
        })
    }

    /// Creates a new [`AxRawHttpClient`] configured with credentials.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn with_credentials(
        api_key: String,
        api_secret: String,
        base_url: Option<String>,
        orders_base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, AxHttpError> {
        let retry_config = retry_config(
            timeout_secs,
            max_retries,
            retry_delay_ms,
            retry_delay_max_ms,
        )?;
        let retry_manager = RetryManager::new(retry_config);
        let (base_url, orders_base_url) = resolve_base_urls(base_url, orders_base_url);

        Ok(Self {
            base_url,
            orders_base_url,
            client: HttpClient::builder()
                .redirect_policy(HttpRedirectPolicy::Reject)
                .headers(Self::default_headers())
                .keyed_quotas(Self::rate_limiter_quotas())
                .default_quota(*AX_REST_QUOTA)
                .timeout_secs(timeout_secs)
                .maybe_proxy_url(proxy_url)
                .build()
                .map_err(|e| {
                    AxHttpError::NetworkError(format!("Failed to create HTTP client: {e}"))
                })?,
            credential: Some(Credential::new(api_key, api_secret)),
            session_token: RwLock::new(None),
            retry_manager,
            cancellation_token: RwLock::new(CancellationToken::new()),
        })
    }

    /// Sets the session token for authenticated requests.
    ///
    /// The session token is obtained through the login flow and used for bearer token authentication.
    pub fn set_session_token(&self, token: SecretString) {
        *self.session_token.write() = Some(token);
    }

    fn default_headers() -> HashMap<String, String> {
        let mut headers: HashMap<String, String> =
            create_standard_nautilus_headers().into_iter().collect();
        headers.insert("Accept".to_string(), "application/json".to_string());
        headers
    }

    fn rate_limiter_quotas() -> Vec<(String, Quota)> {
        vec![(AX_GLOBAL_RATE_KEY.to_string(), *AX_REST_QUOTA)]
    }

    fn rate_limit_keys(endpoint: &str) -> Vec<String> {
        let normalized = endpoint.split('?').next().unwrap_or(endpoint);
        let route = format!("architect:{normalized}");

        vec![AX_GLOBAL_RATE_KEY.to_string(), route]
    }

    fn auth_headers(&self) -> Result<HashMap<String, String>, AxHttpError> {
        let guard = self.session_token.read();
        let session_token = guard.as_ref().ok_or(AxHttpError::MissingSessionToken)?;

        let mut headers = HashMap::new();
        headers.insert(
            "Authorization".to_string(),
            format!("Bearer {}", session_token.expose_secret()),
        );

        Ok(headers)
    }

    async fn send_request<T: DeserializeOwned, P: Serialize>(
        &self,
        method: Method,
        endpoint: &str,
        params: Option<&P>,
        body: Option<Vec<u8>>,
        authenticate: bool,
    ) -> Result<T, AxHttpError> {
        self.send_request_to_url(&self.base_url, method, endpoint, params, body, authenticate)
            .await
    }

    async fn send_request_to_url<T: DeserializeOwned, P: Serialize>(
        &self,
        base_url: &str,
        method: Method,
        endpoint: &str,
        params: Option<&P>,
        body: Option<Vec<u8>>,
        authenticate: bool,
    ) -> Result<T, AxHttpError> {
        let endpoint = endpoint.to_string();
        let url = format!("{base_url}{endpoint}");

        let params_str = if method == Method::GET || method == Method::DELETE {
            params
                .map(serde_urlencoded::to_string)
                .transpose()
                .map_err(|e| AxHttpError::JsonError(format!("Failed to serialize params: {e}")))?
        } else {
            None
        };

        let operation = || {
            let url = url.clone();
            let method = method.clone();
            let endpoint = endpoint.clone();
            let params_str = params_str.clone();
            let body = body.clone();

            async move {
                let mut headers = Self::default_headers();

                if authenticate {
                    let auth_headers = self.auth_headers()?;
                    headers.extend(auth_headers);
                }

                if body.is_some() {
                    headers.insert("Content-Type".to_string(), "application/json".to_string());
                }

                let full_url = if let Some(ref query) = params_str {
                    if query.is_empty() {
                        url
                    } else {
                        format!("{url}?{query}")
                    }
                } else {
                    url
                };

                let rate_limit_keys = Self::rate_limit_keys(&endpoint);

                let response = self
                    .client
                    .request(
                        method,
                        full_url,
                        None,
                        Some(headers),
                        body,
                        None,
                        Some(rate_limit_keys),
                    )
                    .await?;

                let status = response.status;
                let response_body = String::from_utf8_lossy(&response.body).to_string();

                if !status.is_success() {
                    return Err(AxHttpError::UnexpectedStatus {
                        status: status.as_u16(),
                        body: response_body,
                    });
                }

                serde_json::from_str(&response_body).map_err(|e| {
                    AxHttpError::JsonError(format!(
                        "Failed to deserialize response: {e}\nBody: {response_body}"
                    ))
                })
            }
        };

        // Only retry idempotent methods to avoid duplicate orders/cancels
        let is_idempotent = matches!(method, Method::GET | Method::HEAD | Method::OPTIONS);
        let should_retry = |error: &AxHttpError| -> bool { is_idempotent && error.is_retryable() };

        let cancel_token = self.cancellation_token.read().clone();

        self.retry_manager
            .invocation(endpoint.as_str(), operation, should_retry, retry_error)
            .cancellation_token(&cancel_token)
            .execute()
            .await
    }

    /// Fetches the current authenticated user information.
    ///
    /// # Endpoint
    /// `GET /whoami`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_whoami(&self) -> Result<AxWhoAmI, AxHttpError> {
        self.send_request::<AxWhoAmI, ()>(Method::GET, "/whoami", None, None, true)
            .await
    }

    /// Fetches all available instruments.
    ///
    /// # Endpoint
    /// `GET /instruments`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_instruments(&self) -> Result<AxInstrumentsResponse, AxHttpError> {
        self.send_request::<AxInstrumentsResponse, ()>(
            Method::GET,
            "/instruments",
            None,
            None,
            false,
        )
        .await
    }

    /// Fetches all account balances for the authenticated user.
    ///
    /// # Endpoint
    /// `GET /balances`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_balances(&self) -> Result<AxBalancesResponse, AxHttpError> {
        self.send_request::<AxBalancesResponse, ()>(Method::GET, "/balances", None, None, true)
            .await
    }

    /// Fetches all open positions for the authenticated user.
    ///
    /// # Endpoint
    /// `GET /positions`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_positions(&self) -> Result<AxPositionsResponse, AxHttpError> {
        self.send_request::<AxPositionsResponse, ()>(Method::GET, "/positions", None, None, true)
            .await
    }

    /// Fetches all tickers.
    ///
    /// # Endpoint
    /// `GET /tickers`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_tickers(&self) -> Result<AxTickersResponse, AxHttpError> {
        self.send_request::<AxTickersResponse, ()>(Method::GET, "/tickers", None, None, true)
            .await
    }

    /// Fetches tickers with optional pagination and sorting.
    ///
    /// # Endpoint
    /// `GET /tickers`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_tickers_with_params(
        &self,
        params: &GetTickersParams,
    ) -> Result<AxTickersResponse, AxHttpError> {
        self.send_request::<AxTickersResponse, _>(Method::GET, "/tickers", Some(params), None, true)
            .await
    }

    /// Fetches a single ticker by symbol.
    ///
    /// # Endpoint
    /// `GET /ticker?symbol=<symbol>`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_ticker(&self, symbol: Ustr) -> Result<AxTicker, AxHttpError> {
        let params = GetTickerParams::new(symbol);
        self.send_request::<AxTickerResponse, _>(Method::GET, "/ticker", Some(&params), None, true)
            .await
            .map(|response| response.ticker)
    }

    /// Fetches a single instrument by symbol.
    ///
    /// # Endpoint
    /// `GET /instrument?symbol=<symbol>`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_instrument(&self, symbol: Ustr) -> Result<AxInstrument, AxHttpError> {
        let params = GetInstrumentParams::new(symbol);
        self.send_request::<AxInstrument, _>(Method::GET, "/instrument", Some(&params), None, false)
            .await
    }

    /// Authenticates using API key and secret to obtain a session token.
    ///
    /// # Endpoint
    /// `POST /authenticate`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn authenticate(
        &self,
        api_key: &str,
        api_secret: &str,
        expiration_seconds: i32,
    ) -> Result<AxAuthenticateResponse, AxHttpError> {
        let request = AuthenticateApiKeyRequest::new(api_key, api_secret, expiration_seconds);

        let body = serde_json::to_string(&request)
            .map(SecretString::from)
            .map_err(|_| {
                AxHttpError::JsonError("Failed to serialize authentication request".into())
            })?;

        let endpoint = "/authenticate";
        let url = format!("{}{endpoint}", self.base_url);
        let mut headers = Self::default_headers();
        headers.insert("Content-Type".to_string(), "application/json".to_string());
        let rate_limit_keys = Self::rate_limit_keys(endpoint);

        let operation = || async {
            let response = self
                .client
                .request_with_secret_body(
                    Method::POST,
                    url.clone(),
                    None,
                    Some(headers.clone()),
                    body.clone(),
                    None,
                    Some(rate_limit_keys.clone()),
                )
                .await
                .map_err(|e| {
                    let message = match e {
                        HttpClientError::TimeoutError(_) => "Authentication request timed out",
                        _ => "Authentication HTTP request failed",
                    };

                    AxHttpError::NetworkError(message.to_string())
                })?;

            let status = response.status.as_u16();
            if !response.status.is_success() {
                return Err(AxHttpError::UnexpectedStatus {
                    status,
                    body: REDACTED.to_string(),
                });
            }

            serde_json::from_slice(&response.body).map_err(|_| {
                AxHttpError::JsonError(format!(
                    "Failed to deserialize authentication response (HTTP {status})"
                ))
            })
        };

        let cancel_token = self.cancellation_token.read().clone();

        self.retry_manager
            .invocation(endpoint, operation, |_| false, retry_error)
            .cancellation_token(&cancel_token)
            .execute()
            .await
    }

    /// Authenticates using stored credentials or environment variables.
    ///
    /// # Credential Resolution
    ///
    /// Credentials are resolved in the following order:
    /// 1. Stored credentials (from `with_credentials` constructor)
    /// 2. Environment variables (`AX_API_KEY` and `AX_API_SECRET`)
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No credentials are available from either source.
    /// - The HTTP request fails.
    /// - The credentials are invalid.
    pub async fn authenticate_auto(
        &self,
        expiration_seconds: i32,
    ) -> Result<AxAuthenticateResponse, AxHttpError> {
        let (api_key, api_secret) = self
            .resolve_credentials()
            .ok_or(AxHttpError::MissingCredentials)?;

        self.authenticate(
            api_key.expose_secret(),
            api_secret.expose_secret(),
            expiration_seconds,
        )
        .await
    }

    fn resolve_credentials(&self) -> Option<(SecretString, SecretString)> {
        if let Some(cred) = &self.credential {
            return Some((
                SecretString::from(cred.api_key()),
                SecretString::from(cred.api_secret()),
            ));
        }

        let cred = Credential::resolve(None, None)?;
        Some((
            SecretString::from(cred.api_key()),
            SecretString::from(cred.api_secret()),
        ))
    }

    /// Places a new order.
    ///
    /// # Endpoint
    /// `POST /place-order` (orders base URL)
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn place_order(
        &self,
        request: &PlaceOrderRequest,
    ) -> Result<AxPlaceOrderResponse, AxHttpError> {
        let body = serde_json::to_vec(request)
            .map_err(|e| AxHttpError::JsonError(format!("Failed to serialize request: {e}")))?;
        self.send_request_to_url::<AxPlaceOrderResponse, ()>(
            self.orders_base_url()?,
            Method::POST,
            "/place-order",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Cancels an existing order.
    ///
    /// # Endpoint
    /// `POST /cancel-order` (orders base URL)
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn cancel_order(&self, order_id: &str) -> Result<AxCancelOrderResponse, AxHttpError> {
        let request = CancelOrderRequest::new(order_id);
        let body = serde_json::to_vec(&request)
            .map_err(|e| AxHttpError::JsonError(format!("Failed to serialize request: {e}")))?;
        self.send_request_to_url::<AxCancelOrderResponse, ()>(
            self.orders_base_url()?,
            Method::POST,
            "/cancel-order",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Replaces (amends) an existing order.
    ///
    /// The exchange cancels the original order and creates a new one with the
    /// updated fields. Unspecified optional fields inherit from the original.
    ///
    /// # Endpoint
    /// `POST /replace-order` (orders base URL)
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn replace_order(
        &self,
        request: &ReplaceOrderRequest,
    ) -> Result<AxReplaceOrderResponse, AxHttpError> {
        let body = serde_json::to_vec(request)
            .map_err(|e| AxHttpError::JsonError(format!("Failed to serialize request: {e}")))?;
        self.send_request_to_url::<AxReplaceOrderResponse, ()>(
            self.orders_base_url()?,
            Method::POST,
            "/replace-order",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Cancels all open orders, optionally filtered by account or symbol.
    ///
    /// # Endpoint
    /// `POST /cancel-all-orders` (orders base URL)
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn cancel_all_orders(
        &self,
        request: &CancelAllOrdersRequest,
    ) -> Result<AxCancelAllOrdersResponse, AxHttpError> {
        let body = serde_json::to_vec(request)
            .map_err(|e| AxHttpError::JsonError(format!("Failed to serialize request: {e}")))?;
        self.send_request_to_url::<AxCancelAllOrdersResponse, ()>(
            self.orders_base_url()?,
            Method::POST,
            "/cancel-all-orders",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Fetches all open orders.
    ///
    /// # Endpoint
    /// `GET /open-orders` (orders base URL)
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_open_orders(&self) -> Result<AxOpenOrdersResponse, AxHttpError> {
        self.get_open_orders_page(&GetOpenOrdersParams::new()).await
    }

    /// Fetches one page of open orders.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_open_orders_page(
        &self,
        params: &GetOpenOrdersParams,
    ) -> Result<AxOpenOrdersResponse, AxHttpError> {
        self.send_request_to_url::<AxOpenOrdersResponse, _>(
            self.orders_base_url()?,
            Method::GET,
            "/open-orders",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches the default page of fills/trades.
    ///
    /// # Endpoint
    /// `GET /fills`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_fills(
        &self,
        start_timestamp_ns: i64,
        end_timestamp_ns: i64,
    ) -> Result<AxFillsResponse, AxHttpError> {
        let params = GetFillsParams::new(start_timestamp_ns, end_timestamp_ns);
        self.get_fills_page(&params).await
    }

    /// Fetches one page of fills/trades.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_fills_page(
        &self,
        params: &GetFillsParams,
    ) -> Result<AxFillsResponse, AxHttpError> {
        self.send_request::<AxFillsResponse, _>(Method::GET, "/fills", Some(params), None, true)
            .await
    }

    /// Fetches historical candles.
    ///
    /// # Endpoint
    /// `GET /candles`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_candles(
        &self,
        symbol: Ustr,
        start_timestamp_ns: i64,
        end_timestamp_ns: i64,
        candle_width: AxCandleWidth,
    ) -> Result<AxCandlesResponse, AxHttpError> {
        let params =
            GetCandlesParams::new(symbol, start_timestamp_ns, end_timestamp_ns, candle_width);
        self.send_request::<AxCandlesResponse, _>(
            Method::GET,
            "/candles",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Fetches the current (incomplete) candle.
    ///
    /// # Endpoint
    /// `GET /candles/current`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_current_candle(
        &self,
        symbol: Ustr,
        candle_width: AxCandleWidth,
    ) -> Result<AxCandle, AxHttpError> {
        let params = GetCandleParams::new(symbol, candle_width);
        let response = self
            .send_request::<AxCandleResponse, _>(
                Method::GET,
                "/candles/current",
                Some(&params),
                None,
                true,
            )
            .await?;
        Ok(response.candle)
    }

    /// Fetches the last completed candle.
    ///
    /// # Endpoint
    /// `GET /candles/last`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_last_candle(
        &self,
        symbol: Ustr,
        candle_width: AxCandleWidth,
    ) -> Result<AxCandle, AxHttpError> {
        let params = GetCandleParams::new(symbol, candle_width);
        let response = self
            .send_request::<AxCandleResponse, _>(
                Method::GET,
                "/candles/last",
                Some(&params),
                None,
                true,
            )
            .await?;
        Ok(response.candle)
    }

    /// Fetches underlying (index) prices for a symbol.
    ///
    /// # Endpoint
    /// `GET /underlying-prices`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_underlying_prices(
        &self,
        params: &GetUnderlyingPricesParams,
    ) -> Result<AxUnderlyingPricesResponse, AxHttpError> {
        self.send_request::<AxUnderlyingPricesResponse, _>(
            Method::GET,
            "/underlying-prices",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches the default page of funding rates for a symbol.
    ///
    /// # Endpoint
    /// `GET /funding-rates`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_funding_rates(
        &self,
        symbol: Ustr,
        start_timestamp_ns: i64,
        end_timestamp_ns: i64,
    ) -> Result<AxFundingRatesResponse, AxHttpError> {
        let params = GetFundingRatesParams::new(symbol, start_timestamp_ns, end_timestamp_ns);
        self.get_funding_rates_page(&params).await
    }

    /// Fetches one page of funding rates for a symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_funding_rates_page(
        &self,
        params: &GetFundingRatesParams,
    ) -> Result<AxFundingRatesResponse, AxHttpError> {
        self.send_request::<AxFundingRatesResponse, _>(
            Method::GET,
            "/funding-rates",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches the funding-slot schedule for a symbol on a trading day.
    ///
    /// # Endpoint
    /// `GET /funding-slots`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_funding_slots(
        &self,
        params: &GetFundingSlotsParams,
    ) -> Result<AxFundingSlotsResponse, AxHttpError> {
        self.send_request::<AxFundingSlotsResponse, _>(
            Method::GET,
            "/funding-slots",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches the current risk snapshot.
    ///
    /// # Endpoint
    /// `GET /risk-snapshot`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_risk_snapshot(&self) -> Result<AxRiskSnapshotResponse, AxHttpError> {
        self.send_request::<AxRiskSnapshotResponse, ()>(
            Method::GET,
            "/risk-snapshot",
            None,
            None,
            true,
        )
        .await
    }

    /// Previews an aggressive limit order to get the "take through" price.
    ///
    /// This endpoint calculates the price needed to sweep the order book for a given
    /// quantity, which is used to simulate market orders on AX (which only supports
    /// limit orders natively).
    ///
    /// # Endpoint
    /// `POST /preview-aggressive-limit-order`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn preview_aggressive_limit_order(
        &self,
        request: &PreviewAggressiveLimitOrderRequest,
    ) -> Result<AxPreviewAggressiveLimitOrderResponse, AxHttpError> {
        let body = serde_json::to_vec(request)
            .map_err(|e| AxHttpError::JsonError(format!("Failed to serialize request: {e}")))?;
        self.send_request::<AxPreviewAggressiveLimitOrderResponse, ()>(
            Method::POST,
            "/preview-aggressive-limit-order",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Fetches the default page of transactions filtered by type.
    ///
    /// # Endpoint
    /// `GET /transactions`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_transactions(
        &self,
        transaction_types: Vec<Ustr>,
        start_timestamp_ns: i64,
        end_timestamp_ns: i64,
    ) -> Result<AxTransactionsResponse, AxHttpError> {
        let params =
            GetTransactionsParams::new(transaction_types, start_timestamp_ns, end_timestamp_ns);
        self.get_transactions_page(&params).await
    }

    /// Fetches one page of transactions.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_transactions_page(
        &self,
        params: &GetTransactionsParams,
    ) -> Result<AxTransactionsResponse, AxHttpError> {
        self.send_request::<AxTransactionsResponse, _>(
            Method::GET,
            "/transactions",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches recent trades for a symbol.
    ///
    /// # Endpoint
    /// `GET /trades`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_trades(
        &self,
        symbol: Ustr,
        limit: Option<i32>,
    ) -> Result<AxTradesResponse, AxHttpError> {
        let params = GetTradesParams::new(symbol, limit);
        self.send_request::<AxTradesResponse, _>(Method::GET, "/trades", Some(&params), None, true)
            .await
    }

    /// Fetches an order book snapshot for a symbol.
    ///
    /// # Endpoint
    /// `GET /book`
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_book(
        &self,
        symbol: Ustr,
        level: Option<i32>,
    ) -> Result<AxBookResponse, AxHttpError> {
        let params = GetBookParams::new(symbol, level);
        // The AX sandbox requires authentication for `/book` despite the public schema
        self.send_request::<AxBookResponse, _>(Method::GET, "/book", Some(&params), None, true)
            .await
    }

    /// Fetches the status of a single order by order ID.
    ///
    /// # Endpoint
    /// `GET /order-status` (orders base URL)
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_order_status_by_id(
        &self,
        order_id: &str,
    ) -> Result<AxOrderStatusQueryResponse, AxHttpError> {
        let params = GetOrderStatusParams::by_order_id(order_id);
        self.send_request_to_url::<AxOrderStatusQueryResponse, _>(
            self.orders_base_url()?,
            Method::GET,
            "/order-status",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Fetches the status of a single order by client order ID.
    ///
    /// # Endpoint
    /// `GET /order-status` (orders base URL)
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_order_status_by_cid(
        &self,
        client_order_id: u64,
    ) -> Result<AxOrderStatusQueryResponse, AxHttpError> {
        let params = GetOrderStatusParams::by_client_order_id(client_order_id);
        self.send_request_to_url::<AxOrderStatusQueryResponse, _>(
            self.orders_base_url()?,
            Method::GET,
            "/order-status",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Fetches historical orders with optional filters.
    ///
    /// # Endpoint
    /// `GET /orders` (orders base URL)
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_orders(
        &self,
        params: &GetOrdersParams,
    ) -> Result<AxOrdersResponse, AxHttpError> {
        self.send_request_to_url::<AxOrdersResponse, _>(
            self.orders_base_url()?,
            Method::GET,
            "/orders",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Checks the initial margin requirement for a proposed order.
    ///
    /// # Endpoint
    /// `POST /initial-margin-requirement` (orders base URL)
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn check_initial_margin(
        &self,
        request: &PlaceOrderRequest,
    ) -> Result<AxInitialMarginRequirementResponse, AxHttpError> {
        let body = serde_json::to_vec(request)
            .map_err(|e| AxHttpError::JsonError(format!("Failed to serialize request: {e}")))?;
        self.send_request_to_url::<AxInitialMarginRequirementResponse, ()>(
            self.orders_base_url()?,
            Method::POST,
            "/initial-margin-requirement",
            None,
            Some(body),
            true,
        )
        .await
    }
}

fn retry_error(e: RetryError) -> AxHttpError {
    match e {
        RetryError::Canceled => {
            AxHttpError::Canceled("Adapter disconnecting or shutting down".to_string())
        }
        e => AxHttpError::NetworkError(e.to_string()),
    }
}

fn retry_config(
    timeout_secs: u64,
    max_retries: u32,
    retry_delay_ms: u64,
    retry_delay_max_ms: u64,
) -> Result<RetryConfig, AxHttpError> {
    if timeout_secs == 0 {
        return Err(AxHttpError::ValidationError(
            "HTTP timeout must be non-zero".to_string(),
        ));
    }

    let operation_timeout_ms = timeout_secs.checked_mul(1_000).ok_or_else(|| {
        AxHttpError::ValidationError("HTTP timeout in milliseconds exceeds u64::MAX".to_string())
    })?;

    ExponentialBackoff::new(
        Duration::from_millis(retry_delay_ms),
        Duration::from_millis(retry_delay_max_ms),
        2.0,
        1_000,
        false,
    )
    .map_err(|e| AxHttpError::ValidationError(format!("Invalid retry configuration: {e}")))?;

    Ok(RetryConfig {
        max_retries,
        initial_delay_ms: retry_delay_ms,
        max_delay_ms: retry_delay_max_ms,
        backoff_factor: 2.0,
        jitter_ms: 1_000,
        operation_timeout_ms: Some(operation_timeout_ms),
        immediate_first: false,
        max_elapsed_ms: None,
    })
}

fn resolve_base_urls(
    base_url: Option<String>,
    orders_base_url: Option<String>,
) -> (String, Option<String>) {
    let base_url = base_url.map_or_else(|| AX_HTTP_URL.to_string(), normalize_base_url);

    let orders_base_url = match orders_base_url {
        Some(url) => Some(normalize_base_url(url)),
        None => match base_url.as_str() {
            AX_HTTP_URL => Some(AX_ORDERS_URL.to_string()),
            AX_HTTP_SANDBOX_URL => Some(AX_ORDERS_SANDBOX_URL.to_string()),
            _ => None,
        },
    };

    (base_url, orders_base_url)
}

fn normalize_base_url(url: String) -> String {
    let normalized = url.trim_end_matches('/');
    if normalized.ends_with(':') {
        return url;
    }

    normalized.to_string()
}

/// High-level HTTP client for the Ax REST API.
///
/// This client wraps the underlying [`AxRawHttpClient`] to provide a convenient
/// interface for Python bindings and instrument caching.
#[derive(Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.architect_ax", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.architect_ax")
)]
pub struct AxHttpClient {
    pub(crate) inner: Arc<AxRawHttpClient>,
    pub(crate) instruments_cache: Arc<AtomicMap<Ustr, InstrumentAny>>,
    pub(crate) account_fee_rates: Arc<AtomicMap<Option<Ustr>, MakerTakerFeeRates>>,
    clock: &'static AtomicTime,
    cache_initialized: Arc<AtomicBool>,
}

impl Clone for AxHttpClient {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            instruments_cache: self.instruments_cache.clone(),
            account_fee_rates: self.account_fee_rates.clone(),
            clock: self.clock,
            cache_initialized: self.cache_initialized.clone(),
        }
    }
}

impl Default for AxHttpClient {
    fn default() -> Self {
        Self::new(None, None, 60, 3, 1000, 10_000, None)
            .expect("Failed to create default AxHttpClient")
    }
}

impl AxHttpClient {
    /// Creates a new [`AxHttpClient`] using the default Ax HTTP URL.
    ///
    /// # Errors
    ///
    /// Returns an error if the retry manager cannot be created.
    pub fn new(
        base_url: Option<String>,
        orders_base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, AxHttpError> {
        Ok(Self {
            inner: Arc::new(AxRawHttpClient::new(
                base_url,
                orders_base_url,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                proxy_url,
            )?),
            instruments_cache: Arc::new(AtomicMap::new()),
            account_fee_rates: Arc::new(AtomicMap::new()),
            clock: get_atomic_clock_realtime(),
            cache_initialized: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Creates a new [`AxHttpClient`] configured with credentials.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn with_credentials(
        api_key: String,
        api_secret: String,
        base_url: Option<String>,
        orders_base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, AxHttpError> {
        Ok(Self {
            inner: Arc::new(AxRawHttpClient::with_credentials(
                api_key,
                api_secret,
                base_url,
                orders_base_url,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                proxy_url,
            )?),
            instruments_cache: Arc::new(AtomicMap::new()),
            account_fee_rates: Arc::new(AtomicMap::new()),
            clock: get_atomic_clock_realtime(),
            cache_initialized: Arc::new(AtomicBool::new(false)),
        })
    }

    /// Returns the base URL for this client.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.inner.base_url()
    }

    /// Returns a masked version of the API key for logging purposes.
    #[must_use]
    pub fn api_key_masked(&self) -> String {
        self.inner.api_key_masked()
    }

    /// Cancel all pending HTTP requests.
    pub fn cancel_all_requests(&self) {
        self.inner.cancel_all_requests();
    }

    /// Replaces the cancelled token so new requests can proceed after reconnect.
    pub fn reset_cancellation_token(&self) {
        self.inner.reset_cancellation_token();
    }

    /// Sets the session token for authenticated requests.
    ///
    /// The session token is obtained through the login flow and used for bearer token authentication.
    pub fn set_session_token(&self, token: SecretString) {
        self.inner.set_session_token(token);
    }

    /// Generates a timestamp for initialization.
    fn generate_ts_init(&self) -> UnixNanos {
        self.clock.get_time_ns()
    }

    /// Checks if the client is initialized.
    ///
    /// The client is considered initialized if any instruments have been cached from the venue.
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.cache_initialized.load(Ordering::Acquire)
    }

    /// Returns a snapshot of all instrument symbols currently held in the internal cache.
    #[must_use]
    pub fn get_cached_symbols(&self) -> Vec<String> {
        self.instruments_cache
            .load()
            .keys()
            .map(|k| k.to_string())
            .collect()
    }

    /// Caches multiple instruments.
    ///
    /// Any existing instruments with the same symbols will be replaced.
    pub fn cache_instruments(&self, instruments: &[InstrumentAny]) {
        self.instruments_cache.rcu(|m| {
            for inst in instruments {
                m.insert(inst.raw_symbol().inner(), inst.clone());
            }
        });
        self.cache_initialized.store(true, Ordering::Release);
    }

    pub(crate) fn cache_fresh_instruments(
        &self,
        instruments: &[InstrumentAny],
    ) -> Vec<InstrumentAny> {
        let mut accepted = Vec::with_capacity(instruments.len());
        self.instruments_cache.rcu(|cache| {
            accepted.clear();

            for instrument in instruments {
                let symbol = instrument.raw_symbol().inner();
                if cache
                    .get(&symbol)
                    .is_none_or(|current| current.ts_init() <= instrument.ts_init())
                {
                    cache.insert(symbol, instrument.clone());
                    accepted.push(instrument.clone());
                }
            }
        });

        if !accepted.is_empty() {
            self.cache_initialized.store(true, Ordering::Release);
        }

        accepted
    }

    /// Caches a single instrument.
    ///
    /// Any existing instrument with the same symbol will be replaced.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        self.instruments_cache
            .insert(instrument.raw_symbol().inner(), instrument);
        self.cache_initialized.store(true, Ordering::Release);
    }

    /// Authenticates with Ax using API credentials.
    ///
    /// On success, the session token is automatically stored for subsequent authenticated requests.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or credentials are invalid.
    pub async fn authenticate(
        &self,
        api_key: &str,
        api_secret: &str,
        expiration_seconds: i32,
    ) -> Result<SecretString, AxHttpError> {
        let resp = self
            .inner
            .authenticate(api_key, api_secret, expiration_seconds)
            .await?;
        let token = resp.into_token();
        self.inner.set_session_token(token.clone());
        Ok(token)
    }

    /// Authenticates using stored credentials or environment variables.
    ///
    /// # Credential Resolution
    ///
    /// Credentials are resolved in the following order:
    /// 1. Stored credentials (from `with_credentials` constructor)
    /// 2. Environment variables (`AX_API_KEY` and `AX_API_SECRET`)
    ///
    /// On success, the session token is automatically stored for subsequent authenticated requests.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No credentials are available from either source.
    /// - The HTTP request fails.
    /// - The credentials are invalid.
    pub async fn authenticate_auto(
        &self,
        expiration_seconds: i32,
    ) -> Result<SecretString, AxHttpError> {
        let resp = self.inner.authenticate_auto(expiration_seconds).await?;
        let token = resp.into_token();
        self.inner.set_session_token(token.clone());
        Ok(token)
    }

    /// Gets an instrument from the cache by symbol.
    pub fn get_instrument(&self, symbol: &Ustr) -> Option<InstrumentAny> {
        self.instruments_cache.get_cloned(symbol)
    }

    /// Resolves the maker and taker fee rates for the account behind the current credentials.
    ///
    /// AX reports fee rates per account rather than per user, and returns the accounts the
    /// credentials can act on. The first entry's rates are returned and serve as the default
    /// for fill payloads without an account identifier. Each successful call replaces the
    /// cached rates for every listed account that supplies both maker and taker rates.
    /// Instruments do not carry these rates.
    ///
    /// Requires an authenticated client.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, the response carries no accounts, or the selected
    /// account supplies no fee rates. An absent rate is not treated as zero, because a zero rate
    /// is itself valid and a silent zero would outlive the response that caused it.
    pub async fn request_account_fees(&self) -> anyhow::Result<(Decimal, Decimal)> {
        let whoami = self
            .inner
            .get_whoami()
            .await
            .map_err(|e| anyhow::anyhow!(e))
            .context("failed to request AX whoami")?;

        let Some(account) = whoami.accounts.first() else {
            anyhow::bail!("AX whoami returned no accounts to resolve fees from");
        };

        if whoami.accounts.len() > 1 {
            log::warn!(
                "AX credentials cover {} accounts, using {} as the fallback for fills without an account ID",
                whoami.accounts.len(),
                account.id,
            );
        }

        let (Some(maker_fee), Some(taker_fee)) = (account.maker_fee, account.taker_fee) else {
            anyhow::bail!("AX whoami account {} supplied no fee rates", account.id);
        };

        let fees = (maker_fee, taker_fee);
        let mut rates = AHashMap::new();
        rates.insert(None, MakerTakerFeeRates::new(maker_fee, taker_fee));

        for account in &whoami.accounts {
            if let (Some(maker), Some(taker)) = (account.maker_fee, account.taker_fee) {
                rates.insert(Some(account.id), MakerTakerFeeRates::new(maker, taker));
            }
        }

        self.account_fee_rates.store(rates);

        Ok(fees)
    }

    /// Requests all instruments from Ax.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or instrument parsing fails.
    pub async fn request_instruments(&self) -> anyhow::Result<Vec<InstrumentAny>> {
        let ts_init = self.generate_ts_init();
        let resp = self
            .inner
            .get_instruments()
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let ts_event = self.generate_ts_init();

        let mut instruments: Vec<InstrumentAny> = Vec::new();

        for inst in &resp.instruments {
            if inst.delisted_at.is_some() {
                log::debug!("Skipping delisted instrument: {}", inst.symbol);
                continue;
            }

            // Skip test instruments (not real tradable products)
            if inst.symbol.starts_with("TEST") {
                log::debug!("Skipping test instrument: {}", inst.symbol);
                continue;
            }

            match parse_instrument(inst, ts_event, ts_init) {
                Ok(instrument) => instruments.push(instrument),
                Err(e) => {
                    log::warn!("Failed to parse instrument {}: {e}", inst.symbol);
                }
            }
        }

        Ok(instruments)
    }

    /// Requests a single instrument from Ax by symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or instrument parsing fails.
    pub async fn request_instrument(&self, symbol: Ustr) -> anyhow::Result<InstrumentAny> {
        let ts_init = self.generate_ts_init();
        let resp = self
            .inner
            .get_instrument(symbol)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let ts_event = self.generate_ts_init();

        parse_instrument(&resp, ts_event, ts_init)
    }

    /// Requests an order book snapshot from Ax and builds a Nautilus [`OrderBook`].
    ///
    /// Requires the instrument to be cached.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not found in the cache.
    /// - The HTTP request fails.
    pub async fn request_book_snapshot(
        &self,
        symbol: Ustr,
        depth: Option<usize>,
    ) -> anyhow::Result<OrderBook> {
        let instrument = self
            .get_instrument(&symbol)
            .ok_or_else(|| anyhow::anyhow!("Instrument {symbol} not found in cache"))?;

        let resp = self
            .inner
            .get_book(symbol, Some(2))
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let instrument_id = instrument.id();
        let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);

        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();
        let ts_event = ax_timestamp_stn_to_unix_nanos(resp.book.ts, resp.book.tn)?;

        for (i, level) in resp.book.b.iter().enumerate() {
            if depth.is_some_and(|d| i >= d) {
                break;
            }
            let price = Price::from_decimal_dp(level.p, price_precision).with_context(|| {
                format!(
                    "Failed to convert AX book bid price {} for {symbol}",
                    level.p
                )
            })?;
            let size = Quantity::new(level.q as f64, size_precision);
            let order = BookOrder::new(OrderSide::Buy, price, size, i as u64);
            book.add(order, 0, i as u64, ts_event);
        }

        let bids_len = resp.book.b.len();
        for (i, level) in resp.book.a.iter().enumerate() {
            if depth.is_some_and(|d| i >= d) {
                break;
            }
            let price = Price::from_decimal_dp(level.p, price_precision).with_context(|| {
                format!(
                    "Failed to convert AX book ask price {} for {symbol}",
                    level.p
                )
            })?;
            let size = Quantity::new(level.q as f64, size_precision);
            let order = BookOrder::new(OrderSide::Sell, price, size, (bids_len + i) as u64);
            book.add(order, 0, (bids_len + i) as u64, ts_event);
        }

        Ok(book)
    }

    /// Requests recent trades from Ax and parses them to Nautilus [`TradeTick`].
    ///
    /// The AX trades endpoint does not accept time range parameters, so
    /// `start` and `end` are applied as client-side filters after fetching.
    /// `limit` keeps the newest of the trades within them.
    ///
    /// Requires the instrument to be cached.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not found in the cache.
    /// - The HTTP request fails.
    /// - Trade parsing fails.
    pub async fn request_trades(
        &self,
        symbol: Ustr,
        limit: Option<i32>,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
    ) -> anyhow::Result<Vec<TradeTick>> {
        const MAX_TRADES: i32 = 100;

        let instrument = self
            .get_instrument(&symbol)
            .ok_or_else(|| anyhow::anyhow!("Instrument {symbol} not found in cache"))?;

        // AX takes no time range, so ask for the most it returns and apply `limit` after the bounds
        let resp = self
            .inner
            .get_trades(symbol, Some(MAX_TRADES))
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let mut ticks = Vec::with_capacity(resp.trades.len());

        for trade in &resp.trades {
            match parse_trade_tick(trade, &instrument, UnixNanos::default()) {
                Ok(mut tick) => {
                    // The data engine trims responses on `ts_init`
                    tick.ts_init = tick.ts_event;

                    if start.is_some_and(|s| tick.ts_event < s) {
                        continue;
                    }

                    if end.is_some_and(|e| tick.ts_event > e) {
                        continue;
                    }
                    ticks.push(tick);
                }
                Err(e) => {
                    log::warn!("Failed to parse trade for {symbol}: {e}");
                }
            }
        }

        ticks.sort_by_key(|tick| tick.ts_event);

        if let Some(limit) = limit.and_then(|n| usize::try_from(n).ok())
            && ticks.len() > limit
        {
            ticks.drain(..ticks.len() - limit);
        }

        Ok(ticks)
    }

    /// Requests historical bars from Ax and parses them to Nautilus Bar types.
    ///
    /// Requires the instrument to be cached (call `request_instruments` first).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not found in the cache.
    /// - The HTTP request fails.
    /// - Bar parsing fails.
    pub async fn request_bars(
        &self,
        symbol: Ustr,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        width: AxCandleWidth,
    ) -> anyhow::Result<Vec<Bar>> {
        let instrument = self
            .get_instrument(&symbol)
            .ok_or_else(|| anyhow::anyhow!("Instrument {symbol} not found in cache"))?;

        let start_ns = start
            .and_then(|dt| i64::try_from(dt.as_nanosecond()).ok())
            .unwrap_or(0);
        let end_ns = end
            .and_then(|dt| i64::try_from(dt.as_nanosecond()).ok())
            .unwrap_or_else(|| self.generate_ts_init().as_i64());
        let resp = self
            .inner
            .get_candles(symbol, start_ns, end_ns, width)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let mut bars = Vec::with_capacity(resp.candles.len());

        for candle in &resp.candles {
            match parse_bar(candle, &instrument, UnixNanos::default()) {
                Ok(mut bar) => {
                    // The data engine trims responses on `ts_init`
                    let interval_ns = get_bar_interval_ns(&bar.bar_type);
                    let Some(ts_close) = bar.ts_event.checked_add(interval_ns) else {
                        log::warn!("Bar close out of range for {symbol}");
                        continue;
                    };
                    bar.ts_init = ts_close;
                    bars.push(bar);
                }
                Err(e) => {
                    log::warn!("Failed to parse bar for {symbol}: {e}");
                }
            }
        }

        bars.sort_by_key(|bar| bar.ts_event);

        Ok(bars)
    }

    /// Requests the latest underlying price for an instrument as a Nautilus [`IndexPriceUpdate`].
    ///
    /// AX publishes underlying prices only while the underlying trades, so the latest price can
    /// be hours old. Returns `None` when AX has no underlying price for the symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument is not cached, the HTTP request fails, AX returns a row
    /// for another symbol, or the price cannot be parsed.
    pub async fn request_index_price(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<IndexPriceUpdate>> {
        let symbol = instrument_id.symbol.inner();
        let mut params = GetUnderlyingPricesParams::new(symbol);
        params.limit = Some(1);
        params.sort_ts = Some("desc".to_string());

        let response = self
            .inner
            .get_underlying_prices(&params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let Some(latest) = response.underlying_prices.first() else {
            return Ok(None);
        };

        anyhow::ensure!(
            latest.symbol == symbol,
            "AX underlying price for {symbol} carried symbol {}",
            latest.symbol
        );

        // Resolve after the response so a refresh during the request sets the precision
        let instrument = self
            .get_instrument(&symbol)
            .ok_or_else(|| anyhow::anyhow!("Instrument {symbol} not found in cache"))?;
        let ts_init = self.generate_ts_init();
        parse_index_price(latest, &instrument, ts_init).map(Some)
    }

    /// Requests funding rates from Ax and parses them to Nautilus types.
    ///
    /// Returns the updates in ascending order of `ts_event`.
    ///
    /// Traverses the provider's cursor chain. This is a best-effort historical
    /// read, not an atomic snapshot if AX corrects rows during the traversal.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails.
    pub async fn request_funding_rates(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
    ) -> Result<Vec<FundingRateUpdate>, AxHttpError> {
        const PAGE_SIZE: i32 = 100;

        let symbol = instrument_id.symbol.inner();
        let start_ns = start
            .and_then(|dt| i64::try_from(dt.as_nanosecond()).ok())
            .unwrap_or(0);
        let end_ns = end
            .and_then(|dt| i64::try_from(dt.as_nanosecond()).ok())
            .unwrap_or_else(|| self.generate_ts_init().as_i64());
        let mut params = GetFundingRatesParams::new(symbol, start_ns, end_ns);
        params.limit = Some(PAGE_SIZE);
        params.sort_ts = Some("desc".to_string());

        let mut funding_rates = Vec::new();
        let mut seen_rows = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut expected_total = None;

        loop {
            let response = self.inner.get_funding_rates_page(&params).await?;
            let page_len = response.funding_rates.len();

            if page_len > PAGE_SIZE as usize {
                return Err(format!(
                    "AX funding-rates page length {page_len} exceeds requested limit {PAGE_SIZE}"
                )
                .into());
            }

            if let Some(limit) = response.limit {
                if !(0..=PAGE_SIZE).contains(&limit) {
                    return Err(format!(
                        "AX funding-rates applied limit must be between 0 and {PAGE_SIZE}, was {limit}"
                    )
                    .into());
                }

                if page_len > limit as usize {
                    return Err(format!(
                        "AX funding-rates page length {page_len} exceeds applied limit {limit}"
                    )
                    .into());
                }
            }

            if let Some(total_count) = response.total_count {
                if total_count < 0 {
                    return Err(format!(
                        "AX funding-rates total_count must be non-negative, was {total_count}"
                    )
                    .into());
                }

                if let Some(expected) = expected_total {
                    if total_count != expected {
                        return Err(format!(
                            "AX funding-rates total_count changed during pagination: expected {expected}, was {total_count}"
                        )
                        .into());
                    }
                } else {
                    expected_total = Some(total_count);
                }
            }

            for rate in response.funding_rates {
                let identity = (
                    rate.symbol,
                    rate.timestamp_ns,
                    rate.funding_rate,
                    rate.funding_amount,
                    rate.benchmark_price,
                    rate.settlement_price,
                );

                if !seen_rows.insert(identity) {
                    return Err(format!(
                        "AX funding-rates pagination returned an exact duplicate row for {} at {}",
                        rate.symbol, rate.timestamp_ns
                    )
                    .into());
                }
                funding_rates.push(rate);
            }

            if let Some(total_count) = expected_total
                && funding_rates.len() as i64 > total_count
            {
                return Err(format!(
                    "AX funding-rates pagination returned more unique rows ({}) than total_count {total_count}",
                    funding_rates.len()
                )
                .into());
            }

            match response.next_cursor {
                Some(next_cursor) => {
                    if next_cursor.is_empty() {
                        return Err("AX funding-rates returned an empty next_cursor"
                            .to_string()
                            .into());
                    }

                    if page_len == 0 {
                        return Err("AX funding-rates returned an empty page with a next_cursor"
                            .to_string()
                            .into());
                    }

                    if !seen_cursors.insert(next_cursor.clone()) {
                        return Err(format!(
                            "AX funding-rates pagination repeated cursor {next_cursor:?}"
                        )
                        .into());
                    }
                    params.cursor = Some(next_cursor);
                }
                None => break,
            }
        }

        if let Some(total_count) = expected_total
            && funding_rates.len() as i64 != total_count
        {
            return Err(format!(
                "AX funding-rates pagination returned {} unique rows, expected {total_count}",
                funding_rates.len()
            )
            .into());
        }

        let mut updates = funding_rates
            .iter()
            .map(|r| parse_funding_rate(r, instrument_id, UnixNanos::default()))
            .collect::<anyhow::Result<Vec<_>>>()
            .map_err(|e| AxHttpError::from(e.to_string()))?;

        // The data engine trims responses on `ts_init`
        for update in &mut updates {
            update.ts_init = update.ts_event;
        }

        // AX pages newest first
        updates.sort_by_key(|update| update.ts_event);

        Ok(updates)
    }

    /// Requests the funding-slot schedule for a symbol on a trading day.
    ///
    /// AX returns a single response covering the whole trading day, so there
    /// is no pagination. The schedule has no Nautilus domain equivalent, so
    /// the venue response is returned verbatim.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be parsed.
    pub async fn request_funding_slots(
        &self,
        instrument_id: InstrumentId,
        date: Option<Date>,
    ) -> Result<AxFundingSlotsResponse, AxHttpError> {
        let symbol = instrument_id.symbol.inner();
        let mut params = GetFundingSlotsParams::new(symbol);

        if let Some(date) = date {
            params.date = Some(date.strftime("%Y-%m-%d").to_string());
        }

        self.inner.get_funding_slots(&params).await
    }

    /// Requests account state from Ax and parses to a Nautilus [`AccountState`].
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or parsing fails.
    pub async fn request_account_state(
        &self,
        account_id: AccountId,
    ) -> anyhow::Result<AccountState> {
        // Time-bound the snapshot so a hung /risk-snapshot cannot stall connect
        const RISK_SNAPSHOT_TIMEOUT_SECS: u64 = 10;

        let (balances, risk) = tokio::join!(
            self.inner.get_balances(),
            tokio::time::timeout(
                Duration::from_secs(RISK_SNAPSHOT_TIMEOUT_SECS),
                self.inner.get_risk_snapshot(),
            ),
        );

        let response = balances.map_err(|e| anyhow::anyhow!(e))?;

        let risk = match risk {
            Ok(Ok(snapshot)) => Some(snapshot.risk_snapshot),
            Ok(Err(e)) => {
                log::warn!(
                    "AX risk snapshot unavailable, account state reports zero locked margin: {e}"
                );
                None
            }
            Err(_) => {
                log::warn!(
                    "AX risk snapshot timed out after {RISK_SNAPSHOT_TIMEOUT_SECS}s, \
                     account state reports zero locked margin"
                );
                None
            }
        };

        let ts_init = self.generate_ts_init();
        parse_account_state(&response, risk.as_ref(), account_id, ts_init, ts_init)
    }

    /// Checks the initial margin requirement for a proposed order.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails.
    pub async fn check_initial_margin(
        &self,
        request: &PlaceOrderRequest,
    ) -> anyhow::Result<Decimal> {
        let resp = self
            .inner
            .check_initial_margin(request)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        Ok(resp.im)
    }

    /// Queries a single order by venue order ID or client order ID using the
    /// dedicated `/order-status` endpoint, which works for any order state.
    ///
    /// The caller must supply `order_side`, `order_type`, and `time_in_force`
    /// because the endpoint does not return these fields.
    /// Canceled, expired, and rejected orders with no remaining quantity use `/orders`
    /// to recover their original quantity.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Neither `venue_order_id` nor `client_order_id` is provided.
    /// - The HTTP request fails.
    /// - The original quantity is unavailable in order history.
    #[expect(clippy::too_many_arguments)]
    pub async fn request_order_status(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
        order_side: Option<OrderSide>,
        order_type: OrderType,
        time_in_force: TimeInForce,
    ) -> anyhow::Result<OrderStatusReport> {
        self.request_order_status_with_detail(
            account_id,
            instrument_id,
            client_order_id,
            venue_order_id,
            order_side,
            order_type,
            time_in_force,
        )
        .await
        .map(|(report, _)| report)
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_order_status_with_detail(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
        order_side: Option<OrderSide>,
        order_type: OrderType,
        time_in_force: TimeInForce,
    ) -> anyhow::Result<(OrderStatusReport, AxOrderStatusDetail)> {
        let resp = if let Some(ref voi) = venue_order_id {
            self.inner.get_order_status_by_id(voi.as_str()).await
        } else if let Some(ref coid) = client_order_id {
            let cid = client_order_id_to_cid(coid);
            self.inner.get_order_status_by_cid(cid).await
        } else {
            anyhow::bail!("Either venue_order_id or client_order_id must be provided")
        }
        .map_err(|e| anyhow::anyhow!(e))?;

        let detail = resp.status;
        let size_precision = self
            .get_instrument(&detail.symbol)
            .map_or(0, |i| i.size_precision());

        let voi = VenueOrderId::new(&detail.order_id);
        let order_status = parse_order_status(detail.state, time_in_force)?;
        let filled = detail.filled_quantity.unwrap_or(0);
        let remaining = detail.remaining_quantity.unwrap_or(0);

        let total = if remaining == 0
            && matches!(
                order_status,
                OrderStatus::Canceled | OrderStatus::Expired | OrderStatus::Rejected
            ) {
            let response = self
                .inner
                .get_orders(&GetOrdersParams {
                    order_id: Some(detail.order_id.clone()),
                    limit: Some(1),
                    ..Default::default()
                })
                .await?;

            let order = response
                .orders
                .iter()
                .find(|order| order.oid == detail.order_id)
                .with_context(|| {
                    format!(
                        "AX order {} original quantity unavailable in history",
                        detail.order_id
                    )
                })?;

            Decimal::from(order.q)
        } else {
            Decimal::from(filled) + Decimal::from(remaining)
        };

        let quantity = Quantity::from_decimal_dp(total, size_precision)?;
        let filled_qty = Quantity::from_decimal_dp(Decimal::from(filled), size_precision)?;
        let ts_init = self.generate_ts_init();

        let resolved_coid = client_order_id.or_else(|| detail.clord_id.map(cid_to_client_order_id));

        let mut report = OrderStatusReport::new(
            account_id,
            instrument_id,
            resolved_coid,
            voi,
            order_side,
            order_type,
            time_in_force,
            order_status,
            quantity,
            filled_qty,
            ts_init,
            ts_init,
            ts_init,
            Some(UUID4::new()),
        );

        if let Some(reason) =
            AxOrderRejectReason::reason_str(detail.reject_reason, detail.reject_message.as_deref())
        {
            report = report.with_cancel_reason(reason);
        }

        Ok((report, detail))
    }

    pub(crate) async fn request_order_report<F>(
        &self,
        account_id: AccountId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
        cid_resolver: Option<F>,
    ) -> anyhow::Result<Option<(OrderStatusReport, AxOrderStatus)>>
    where
        F: Fn(u64) -> Option<ClientOrderId>,
    {
        let response = if let Some(order_id) = venue_order_id {
            self.inner.get_order_status_by_id(order_id.as_str()).await
        } else if let Some(client_order_id) = client_order_id {
            let cid = client_order_id_to_cid(&client_order_id);
            self.inner.get_order_status_by_cid(cid).await
        } else {
            anyhow::bail!("Either venue_order_id or client_order_id must be provided")
        };

        let status = match response {
            Ok(response) => response.status,
            Err(AxHttpError::UnexpectedStatus { status: 404, body })
                if serde_json::from_str::<AxErrorResponse>(&body).is_ok_and(|response| {
                    response.error.as_deref() == Some("no matching orders")
                }) =>
            {
                return Ok(None);
            }
            Err(e) => return Err(e.into()),
        };

        let params = GetOrdersParams {
            order_id: Some(status.order_id.clone()),
            ..Default::default()
        };

        let orders = self.request_order_details(params).await?;
        let order = orders
            .iter()
            .find(|order| order.oid == status.order_id)
            .context("AX order status exists but its complete history record is unavailable")?;
        let instrument = self.resolve_report_instrument(order.s).await?;
        let ts_init = self.generate_ts_init();
        let mut report = parse_order_detail_status_report(
            order,
            account_id,
            &instrument,
            ts_init,
            cid_resolver.as_ref(),
        )?;

        if let Some(client_order_id) = client_order_id {
            report.client_order_id = Some(client_order_id);
        }

        if report.order_status.is_closed() && !report.filled_qty.is_zero() {
            let fills = self.request_fill_reports(account_id, None, None).await?;
            update_order_report_timestamps(std::slice::from_mut(&mut report), &fills);
        }

        Ok(Some((report, order.o)))
    }

    /// Requests open orders from Ax and parses them to Nautilus [`OrderStatusReport`].
    ///
    /// Missing instruments are requested from Ax and cached before parsing order details.
    ///
    /// The `cid_resolver` parameter is an optional function that resolves a `cid` (u64)
    /// to a `ClientOrderId`. This is needed for correlating orders submitted via WebSocket.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The HTTP request fails.
    /// - An order's instrument cannot be fetched or parsed.
    /// - An order cannot be mapped to a complete status report.
    pub async fn request_order_status_reports<F>(
        &self,
        account_id: AccountId,
        cid_resolver: Option<F>,
    ) -> anyhow::Result<Vec<OrderStatusReport>>
    where
        F: Fn(u64) -> Option<ClientOrderId>,
    {
        const PAGE_SIZE: i32 = 100;

        let mut orders = Vec::new();
        let mut seen_order_ids = HashSet::new();
        let mut offset = 0_i64;
        let mut expected_total = None;

        loop {
            let request_offset = i32::try_from(offset)
                .context("AX open-orders offset exceeds the documented int32 range")?;
            let params = GetOpenOrdersParams {
                account_id: None,
                limit: Some(PAGE_SIZE),
                offset: Some(request_offset),
                sort_ts: Some("desc".to_string()),
            };
            let response = self
                .inner
                .get_open_orders_page(&params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            anyhow::ensure!(
                response.total_count >= 0,
                "AX open-orders total_count must be non-negative, was {}",
                response.total_count
            );
            anyhow::ensure!(
                response.limit >= 0 && response.limit <= PAGE_SIZE,
                "AX open-orders applied limit must be between 0 and {PAGE_SIZE}, was {}",
                response.limit
            );
            anyhow::ensure!(
                i64::from(response.offset) == offset,
                "AX open-orders response offset mismatch: requested {offset}, was {}",
                response.offset
            );

            let total_count = *expected_total.get_or_insert(response.total_count);
            anyhow::ensure!(
                response.total_count == total_count,
                "AX open-orders total_count changed during pagination: expected {total_count}, was {}",
                response.total_count
            );

            let page_len = i64::try_from(response.orders.len())
                .context("AX open-orders page length exceeds i64")?;
            anyhow::ensure!(
                page_len <= i64::from(response.limit),
                "AX open-orders page length {page_len} exceeds applied limit {}",
                response.limit
            );
            let next_offset = offset
                .checked_add(page_len)
                .context("AX open-orders offset overflow")?;
            anyhow::ensure!(
                next_offset <= total_count,
                "AX open-orders page exceeds total_count: next offset {next_offset}, total {total_count}"
            );

            if total_count == 0 {
                anyhow::ensure!(
                    response.orders.is_empty(),
                    "AX open-orders returned rows with total_count zero"
                );
                break;
            }

            anyhow::ensure!(
                !response.orders.is_empty(),
                "AX open-orders returned an empty page before offset {offset} reached total {total_count}"
            );

            for order in response.orders {
                anyhow::ensure!(
                    seen_order_ids.insert(order.oid.clone()),
                    "AX open-orders pagination returned duplicate order ID {}",
                    order.oid
                );
                orders.push(order);
            }

            if next_offset == total_count {
                break;
            }

            offset = next_offset;
        }

        anyhow::ensure!(
            i64::try_from(orders.len()).context("AX open-orders result length exceeds i64")?
                == expected_total.unwrap_or_default(),
            "AX open-orders pagination did not return the advertised number of unique orders"
        );

        let ts_init = self.generate_ts_init();
        let mut reports = Vec::with_capacity(orders.len());

        for order in &orders {
            let instrument = self.resolve_report_instrument(order.s).await?;

            let report = parse_order_status_report(
                order,
                account_id,
                &instrument,
                ts_init,
                cid_resolver.as_ref(),
            )
            .with_context(|| format!("failed to parse AX order {}", order.oid))?;
            reports.push(report);
        }

        Ok(reports)
    }

    /// Requests historical orders from Ax and parses them to Nautilus
    /// [`OrderStatusReport`].
    ///
    /// Closed orders with fills trigger a `/fills` request in the same window to set
    /// a lower bound for `ts_last`. The fill window is capped at seven days; without
    /// a matching fill, creation time remains because `/orders` has no terminal timestamp.
    ///
    /// Missing instruments are requested from Ax and cached before parsing orders or fills.
    ///
    /// The `cid_resolver` parameter is an optional function that resolves a `cid` (u64)
    /// to a `ClientOrderId`. This is needed for correlating orders submitted via WebSocket.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The HTTP request or pagination contract fails.
    /// - An order or fill's instrument cannot be fetched or parsed.
    /// - An order or fill cannot be mapped to a complete report.
    /// - A `start` or `end` timestamp exceeds `i64::MAX` nanoseconds.
    pub async fn request_historical_order_status_reports<F>(
        &self,
        account_id: AccountId,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        cid_resolver: Option<F>,
    ) -> anyhow::Result<Vec<OrderStatusReport>>
    where
        F: Fn(u64) -> Option<ClientOrderId>,
    {
        let (reports, _) = self
            .request_order_history_with_fill_timestamps(account_id, start, end, cid_resolver)
            .await?;
        Ok(reports)
    }

    pub(crate) async fn request_order_history_with_fill_timestamps<F>(
        &self,
        account_id: AccountId,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        cid_resolver: Option<F>,
    ) -> anyhow::Result<(Vec<OrderStatusReport>, AHashSet<VenueOrderId>)>
    where
        F: Fn(u64) -> Option<ClientOrderId>,
    {
        let (mut reports, replaced) = self
            .request_order_history(account_id, start, end, cid_resolver)
            .await?;

        if reports
            .iter()
            .any(|report| report.order_status.is_closed() && !report.filled_qty.is_zero())
        {
            let fills = self.request_fill_reports(account_id, start, end).await?;
            update_order_report_timestamps(&mut reports, &fills);
        }

        Ok((reports, replaced))
    }

    pub(crate) async fn request_order_history<F>(
        &self,
        account_id: AccountId,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        cid_resolver: Option<F>,
    ) -> anyhow::Result<(Vec<OrderStatusReport>, AHashSet<VenueOrderId>)>
    where
        F: Fn(u64) -> Option<ClientOrderId>,
    {
        let params = GetOrdersParams {
            start_timestamp_ns: start
                .map(|timestamp| i64::try_from(timestamp.as_u64()))
                .transpose()
                .context("start timestamp exceeds the signed nanosecond range")?,
            end_timestamp_ns: end
                .map(|timestamp| i64::try_from(timestamp.as_u64()))
                .transpose()
                .context("end timestamp exceeds the signed nanosecond range")?,
            ..Default::default()
        };

        let orders = self.request_order_details(params).await?;

        let ts_init = self.generate_ts_init();
        let mut reports = Vec::with_capacity(orders.len());
        let mut replaced = AHashSet::new();

        for order in &orders {
            let instrument = self.resolve_report_instrument(order.s).await?;

            let mut report = parse_order_detail_status_report(
                order,
                account_id,
                &instrument,
                ts_init,
                cid_resolver.as_ref(),
            )
            .with_context(|| format!("failed to parse AX order {}", order.oid))?;

            // AX keeps the CID on replacement, so only the venue ID identifies the old leg
            if order.o == AxOrderStatus::Replaced {
                report.client_order_id = None;
                replaced.insert(report.venue_order_id);
            }

            reports.push(report);
        }

        Ok((reports, replaced))
    }

    async fn request_order_details(
        &self,
        mut params: GetOrdersParams,
    ) -> anyhow::Result<Vec<AxOrderDetail>> {
        const PAGE_SIZE: i32 = 100;
        params.limit = Some(PAGE_SIZE);
        let mut orders = Vec::new();
        let mut seen_cursors = HashSet::new();
        let mut seen_order_ids = HashSet::new();
        let mut expected_total = None;

        loop {
            let response = self
                .inner
                .get_orders(&params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            let page_len = response.orders.len();
            anyhow::ensure!(
                page_len <= PAGE_SIZE as usize,
                "AX orders page length {page_len} exceeds requested limit {PAGE_SIZE}"
            );

            if let Some(limit) = response.limit {
                anyhow::ensure!(
                    (0..=PAGE_SIZE).contains(&limit),
                    "AX orders applied limit must be between 0 and {PAGE_SIZE}, was {limit}"
                );
                anyhow::ensure!(
                    page_len <= limit as usize,
                    "AX orders page length {page_len} exceeds applied limit {limit}"
                );
            }

            if let Some(total_count) = response.total_count {
                anyhow::ensure!(
                    total_count >= 0,
                    "AX orders total_count must be non-negative, was {total_count}"
                );

                if let Some(expected) = expected_total {
                    anyhow::ensure!(
                        total_count == expected,
                        "AX orders total_count changed during pagination: expected {expected}, was {total_count}"
                    );
                } else {
                    expected_total = Some(total_count);
                }
            }

            for order in response.orders {
                anyhow::ensure!(
                    seen_order_ids.insert(order.oid.clone()),
                    "AX orders pagination returned duplicate order ID {}",
                    order.oid
                );
                orders.push(order);
            }

            if let Some(total_count) = expected_total {
                anyhow::ensure!(
                    orders.len() as i64 <= total_count,
                    "AX orders pagination returned more unique rows ({}) than total_count {total_count}",
                    orders.len()
                );
            }

            match response.next_cursor {
                Some(next_cursor) => {
                    anyhow::ensure!(
                        !next_cursor.is_empty(),
                        "AX orders returned an empty next_cursor"
                    );
                    anyhow::ensure!(
                        seen_cursors.insert(next_cursor.clone()),
                        "AX orders pagination repeated cursor {next_cursor:?}"
                    );
                    params.cursor = Some(next_cursor);
                }
                None => break,
            }
        }

        if let Some(total_count) = expected_total {
            anyhow::ensure!(
                orders.len() as i64 == total_count,
                "AX orders pagination returned {} unique rows, expected {total_count}",
                orders.len()
            );
        }

        Ok(orders)
    }

    /// Requests fills from Ax and parses them to Nautilus [`FillReport`].
    ///
    /// Missing instruments are requested from Ax and cached before parsing fill details.
    /// Traverses the provider's cursor chain. This is a best-effort historical
    /// read, not an atomic snapshot if AX corrects rows during the traversal.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The HTTP request fails.
    /// - A fill's instrument cannot be fetched or parsed.
    /// - Fill parsing fails.
    /// - A `start` or `end` timestamp exceeds `i64::MAX` nanoseconds.
    pub async fn request_fill_reports(
        &self,
        account_id: AccountId,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
    ) -> anyhow::Result<Vec<FillReport>> {
        const PAGE_SIZE: i32 = 100;

        // The AX `/fills` endpoint requires a bounded time range and caps the span at 7 days
        let max_span_ns = AX_FILLS_MAX_LOOKBACK_DAYS * 24 * 60 * 60 * 1_000_000_000;
        let end_ns = i64::try_from(end.unwrap_or_else(|| self.generate_ts_init()).as_u64())
            .context("end timestamp exceeds the signed nanosecond range")?;
        let floor_ns = end_ns - max_span_ns;
        let start_ns = start
            .map(|timestamp| i64::try_from(timestamp.as_u64()))
            .transpose()
            .context("start timestamp exceeds the signed nanosecond range")?
            .unwrap_or(floor_ns)
            .max(floor_ns);
        let mut params = GetFillsParams::new(start_ns, end_ns);
        params.limit = Some(PAGE_SIZE);
        params.sort_ts = Some("desc".to_string());

        let mut fills = Vec::new();
        let mut seen_trade_ids = HashSet::new();
        let mut seen_cursors = HashSet::new();
        let mut expected_total = None;

        loop {
            let response = self
                .inner
                .get_fills_page(&params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            let page_len = response.fills.len();

            anyhow::ensure!(
                page_len <= PAGE_SIZE as usize,
                "AX fills page length {page_len} exceeds requested limit {PAGE_SIZE}"
            );

            if let Some(limit) = response.limit {
                anyhow::ensure!(
                    (0..=PAGE_SIZE).contains(&limit),
                    "AX fills applied limit must be between 0 and {PAGE_SIZE}, was {limit}"
                );
                anyhow::ensure!(
                    page_len <= limit as usize,
                    "AX fills page length {page_len} exceeds applied limit {limit}"
                );
            }

            if let Some(total_count) = response.total_count {
                anyhow::ensure!(
                    total_count >= 0,
                    "AX fills total_count must be non-negative, was {total_count}"
                );

                if let Some(expected) = expected_total {
                    anyhow::ensure!(
                        total_count == expected,
                        "AX fills total_count changed during pagination: expected {expected}, was {total_count}"
                    );
                } else {
                    expected_total = Some(total_count);
                }
            }

            for fill in response.fills {
                anyhow::ensure!(
                    seen_trade_ids.insert(fill.trade_id.clone()),
                    "AX fills pagination returned duplicate trade ID {}",
                    fill.trade_id
                );
                fills.push(fill);
            }

            if let Some(total_count) = expected_total {
                anyhow::ensure!(
                    fills.len() as i64 <= total_count,
                    "AX fills pagination returned more unique rows ({}) than total_count {total_count}",
                    fills.len()
                );
            }

            match response.next_cursor {
                Some(next_cursor) => {
                    anyhow::ensure!(
                        !next_cursor.is_empty(),
                        "AX fills returned an empty next_cursor"
                    );
                    anyhow::ensure!(
                        page_len > 0,
                        "AX fills returned an empty page with a next_cursor"
                    );
                    anyhow::ensure!(
                        seen_cursors.insert(next_cursor.clone()),
                        "AX fills pagination repeated cursor {next_cursor:?}"
                    );
                    params.cursor = Some(next_cursor);
                }
                None => break,
            }
        }

        if let Some(total_count) = expected_total {
            anyhow::ensure!(
                fills.len() as i64 == total_count,
                "AX fills pagination returned {} unique rows, expected {total_count}",
                fills.len()
            );
        }

        let ts_init = self.generate_ts_init();
        let mut reports = Vec::with_capacity(fills.len());

        for fill in &fills {
            let instrument = self.resolve_report_instrument(fill.symbol).await?;
            let report = parse_fill_report(fill, account_id, &instrument, ts_init)
                .with_context(|| format!("Failed to parse AX fill {}", fill.trade_id))?;
            reports.push(report);
        }

        Ok(reports)
    }

    /// Requests positions from Ax and parses them to Nautilus [`PositionStatusReport`].
    ///
    /// Missing instruments are requested from Ax and cached before parsing position details.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The HTTP request fails.
    /// - A position's instrument cannot be fetched or parsed.
    /// - A position cannot be parsed.
    pub async fn request_position_reports(
        &self,
        account_id: AccountId,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let response = self
            .inner
            .get_positions()
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let ts_init = self.generate_ts_init();
        let mut reports = Vec::with_capacity(response.positions.len());

        for position in &response.positions {
            let instrument = self.resolve_report_instrument(position.symbol).await?;

            let report = parse_position_status_report(position, account_id, &instrument, ts_init)
                .with_context(|| {
                format!("failed to parse AX position for {}", position.symbol)
            })?;

            reports.push(report);
        }

        Ok(reports)
    }

    async fn resolve_report_instrument(&self, symbol: Ustr) -> anyhow::Result<InstrumentAny> {
        if let Some(instrument) = self.get_instrument(&symbol) {
            return Ok(instrument);
        }

        let instrument = self.request_instrument(symbol).await.map_err(|e| {
            anyhow::anyhow!("Failed to resolve AX instrument {symbol} via GET /instrument: {e}")
        })?;

        let mut current = instrument.clone();
        self.instruments_cache.rcu(|cache| {
            current = cache
                .entry(instrument.raw_symbol().inner())
                .or_insert_with(|| instrument.clone())
                .clone();
        });

        self.cache_initialized.store(true, Ordering::Release);
        Ok(current)
    }

    /// Cancels all open orders for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn cancel_all_orders(&self, instrument_id: InstrumentId) -> Result<(), AxHttpError> {
        let request = CancelAllOrdersRequest::new().with_symbol(instrument_id.symbol.inner());
        self.inner.cancel_all_orders(&request).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::common::enums::{AxOrderSide, AxTimeInForce};

    #[derive(Clone, Copy, Debug)]
    enum OrderOperation {
        Place,
        Cancel,
        Replace,
        CancelAll,
        OpenOrders,
        OrderStatusById,
        OrderStatusByCid,
        Orders,
        InitialMargin,
    }

    fn custom_api_client() -> AxRawHttpClient {
        AxRawHttpClient::new(
            Some("http://mock".to_string()),
            None,
            60,
            3,
            1_000,
            10_000,
            None,
        )
        .unwrap()
    }

    #[rstest]
    #[case::production_defaults(None, None, AX_HTTP_URL, Some(AX_ORDERS_URL))]
    #[case::sandbox_default_orders(
        Some(AX_HTTP_SANDBOX_URL),
        None,
        AX_HTTP_SANDBOX_URL,
        Some(AX_ORDERS_SANDBOX_URL)
    )]
    #[case::sandbox_trailing_slash(
        Some("https://gateway.sandbox.architect.exchange/api/"),
        None,
        AX_HTTP_SANDBOX_URL,
        Some(AX_ORDERS_SANDBOX_URL)
    )]
    #[case::custom_without_orders(Some("http://mock/"), None, "http://mock", None)]
    #[case::explicit_orders(
        Some("http://mock/"),
        Some("http://orders/"),
        "http://mock",
        Some("http://orders")
    )]
    fn test_resolve_base_urls(
        #[case] base_url: Option<&str>,
        #[case] orders_base_url: Option<&str>,
        #[case] expected_base: &str,
        #[case] expected_orders: Option<&str>,
    ) {
        let (base, orders) = resolve_base_urls(
            base_url.map(str::to_string),
            orders_base_url.map(str::to_string),
        );

        assert_eq!(base, expected_base);
        assert_eq!(orders.as_deref(), expected_orders);
    }

    #[rstest]
    fn test_custom_base_url_without_orders_url_rejects_order_route() {
        let client = custom_api_client();

        let error = client.orders_base_url().unwrap_err();

        assert!(matches!(error, AxHttpError::ValidationError(_)));
    }

    #[rstest]
    #[case::place(OrderOperation::Place)]
    #[case::cancel(OrderOperation::Cancel)]
    #[case::replace(OrderOperation::Replace)]
    #[case::cancel_all(OrderOperation::CancelAll)]
    #[case::open_orders(OrderOperation::OpenOrders)]
    #[case::order_status_by_id(OrderOperation::OrderStatusById)]
    #[case::order_status_by_cid(OrderOperation::OrderStatusByCid)]
    #[case::orders(OrderOperation::Orders)]
    #[case::initial_margin(OrderOperation::InitialMargin)]
    #[tokio::test]
    async fn test_order_operations_require_orders_url_for_custom_api_url(
        #[case] operation: OrderOperation,
    ) {
        let client = custom_api_client();

        let place_request = PlaceOrderRequest::new(
            AxOrderSide::Buy,
            Decimal::from(100),
            1,
            Ustr::from("XAU-PERP"),
            AxTimeInForce::Gtc,
            false,
        );

        let result = match operation {
            OrderOperation::Place => client.place_order(&place_request).await.map(|_| ()),
            OrderOperation::Cancel => client.cancel_order("OID-1").await.map(|_| ()),
            OrderOperation::Replace => client
                .replace_order(&ReplaceOrderRequest::new("OID-1"))
                .await
                .map(|_| ()),
            OrderOperation::CancelAll => client
                .cancel_all_orders(&CancelAllOrdersRequest::new())
                .await
                .map(|_| ()),
            OrderOperation::OpenOrders => client.get_open_orders().await.map(|_| ()),
            OrderOperation::OrderStatusById => {
                client.get_order_status_by_id("OID-1").await.map(|_| ())
            }
            OrderOperation::OrderStatusByCid => {
                client.get_order_status_by_cid(123).await.map(|_| ())
            }
            OrderOperation::Orders => client
                .get_orders(&GetOrdersParams::default())
                .await
                .map(|_| ()),
            OrderOperation::InitialMargin => client
                .check_initial_margin(&place_request)
                .await
                .map(|_| ()),
        };

        let error = result.unwrap_err();
        match error {
            AxHttpError::ValidationError(message) => assert_eq!(
                message,
                "Orders base URL is required for order-management operations with a custom API base URL"
            ),
            other => panic!("Expected validation error, was {other}"),
        }
    }

    #[rstest]
    #[case::new(false)]
    #[case::with_credentials(true)]
    fn test_raw_http_constructors_reject_invalid_timing(#[case] with_credentials: bool) {
        let result = if with_credentials {
            AxRawHttpClient::with_credentials(
                "key".to_string(),
                "secret".to_string(),
                None,
                None,
                0,
                3,
                1_000,
                10_000,
                None,
            )
        } else {
            AxRawHttpClient::new(None, None, 0, 3, 1_000, 10_000, None)
        };

        assert!(matches!(
            result.unwrap_err(),
            AxHttpError::ValidationError(_)
        ));
    }

    #[rstest]
    fn test_low_level_http_accepts_socks_proxy() {
        let result = AxRawHttpClient::new(
            None,
            None,
            60,
            3,
            1_000,
            10_000,
            Some("socks5://127.0.0.1:1080".to_string()),
        );

        assert!(result.is_ok());
    }

    #[rstest]
    fn test_retry_config_uses_configured_timeout_without_hidden_elapsed_cap() {
        let config = retry_config(120, 4, 2_000, 8_000).unwrap();

        assert_eq!(config.max_retries, 4);
        assert_eq!(config.initial_delay_ms, 2_000);
        assert_eq!(config.max_delay_ms, 8_000);
        assert_eq!(config.backoff_factor, 2.0);
        assert_eq!(config.jitter_ms, 1_000);
        assert_eq!(config.operation_timeout_ms, Some(120_000));
        assert!(!config.immediate_first);
        assert_eq!(config.max_elapsed_ms, None);
    }

    #[rstest]
    #[case::zero_timeout(0, 3, 1_000, 10_000)]
    #[case::timeout_overflow(u64::MAX, 3, 1_000, 10_000)]
    #[case::zero_initial_delay(60, 3, 0, 10_000)]
    #[case::zero_initial_delay_without_retries(60, 0, 0, 10_000)]
    #[case::reversed_delays(60, 3, 10_001, 10_000)]
    fn test_retry_config_rejects_invalid_timing(
        #[case] timeout_secs: u64,
        #[case] max_retries: u32,
        #[case] retry_delay_ms: u64,
        #[case] retry_delay_max_ms: u64,
    ) {
        let error = retry_config(
            timeout_secs,
            max_retries,
            retry_delay_ms,
            retry_delay_max_ms,
        )
        .unwrap_err();

        assert!(matches!(error, AxHttpError::ValidationError(_)));
    }
}
