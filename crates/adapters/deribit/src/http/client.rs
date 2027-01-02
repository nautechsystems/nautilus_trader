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

//! Deribit HTTP client implementation.

use std::{
    collections::HashMap,
    future::ready,
    num::NonZeroUsize,
    str::FromStr,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use futures_util::{Stream, StreamExt, stream};
use indexmap::{IndexMap, map::Entry};
use jiff::Timestamp;
use nautilus_common::cache::InstrumentLookupError;
use nautilus_core::{
    AtomicMap, AtomicTime, Params,
    datetime::{
        NANOSECONDS_IN_DAY, NANOSECONDS_IN_MILLISECOND, datetime_to_unix_nanos, nanos_to_millis,
        try_datetime_to_unix_nanos,
    },
    nanos::{DurationNanos, UnixNanos},
    time::get_atomic_clock_realtime,
};
use nautilus_model::{
    data::{Bar, BarType, FundingRateUpdate, InstrumentClose, TradeTick, bar::get_bar_interval_ns},
    enums::{
        AggregationSource, BarAggregation, CurrencyType, InstrumentCloseType, LiquiditySide,
        OptionKind,
    },
    events::AccountState,
    identifiers::{AccountId, ClientOrderId, InstrumentId, Symbol, TradeId, VenueOrderId},
    instruments::{CryptoOption, Instrument, InstrumentAny},
    orderbook::OrderBook,
    reports::{FillReport, OrderStatusReport, PositionStatusReport, mass_status::OptionDelivery},
    types::{Currency, Price},
};
use nautilus_network::{
    http::{
        HttpClient, HttpRedirectPolicy, Method, create_standard_nautilus_headers, parse_retry_after,
    },
    ratelimiter::quota::Quota,
    retry::{RetryConfig, RetryManager},
};
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use serde_json::{json, value::RawValue};
use strum::IntoEnumIterator;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    error::DeribitHttpError,
    models::{
        DeribitAccountSummariesResponse, DeribitBookSummaryRaw, DeribitCombo, DeribitCurrency,
        DeribitDeliveryInstrument, DeribitDeliveryPrices, DeribitExpirationsResponse,
        DeribitFillHistoryPage, DeribitFillHistoryRow, DeribitFundingRateHistoryEntry,
        DeribitInstrument, DeribitJsonRpcRequest, DeribitJsonRpcResponse, DeribitOptionType,
        DeribitPosition, DeribitProductType, DeribitTicker, DeribitTransaction,
        DeribitTransactionLog, DeribitUserTradesResponse,
    },
    query::{
        DeribitExpirationKind, GetAccountSummariesParams, GetBookSummaryByCurrencyParams,
        GetCombosParams, GetExpirationsParams, GetFundingRateHistoryParams, GetInstrumentParams,
        GetInstrumentsParams, GetOpenOrdersByInstrumentParams, GetOpenOrdersParams,
        GetOrderHistoryByCurrencyParams, GetOrderHistoryByInstrumentParams, GetOrderStateParams,
        GetPositionsParams, GetTickerParams, GetUserTradesByCurrencyAndTimeParams,
        GetUserTradesByInstrumentAndTimeParams,
    },
    reconciliation::{
        ReconciliationScope, ReportRead, instrument_id_from_name, is_historical_order_state,
        millis_in_window, record_historical_miss, timestamp_in_window,
    },
};
use crate::{
    common::{
        capabilities,
        consts::{
            DERIBIT_ACCOUNT_RATE_KEY, DERIBIT_API_PATH, DERIBIT_GLOBAL_RATE_KEY,
            DERIBIT_HTTP_ACCOUNT_QUOTA, DERIBIT_HTTP_ORDER_QUOTA, DERIBIT_HTTP_REST_QUOTA,
            DERIBIT_HTTP_TICKER_BOOK_QUOTA, DERIBIT_HTTP_TRANSACTION_LOG_QUOTA,
            DERIBIT_ORDER_RATE_KEY, DERIBIT_TICKER_BOOK_RATE_KEY, DERIBIT_VENUE, JSONRPC_VERSION,
        },
        credential::{Credential, credential_env_vars},
        enums::DeribitEnvironment,
        parse::{
            ensure_supported_bar_price_type, extract_server_timestamp, parse_account_state,
            parse_bars, parse_deribit_instrument_any, parse_order_book, parse_trade_tick,
            use_cost_for_bar_volume,
        },
        urls::get_http_base_url,
    },
    http::{
        models::{DeribitOrderBook, DeribitTradesResponse, DeribitTradingViewChartData},
        query::{
            GetLastTradesByCurrencyParams, GetLastTradesByInstrumentAndTimeParams,
            GetOrderBookParams, GetTradingViewChartDataParams,
        },
    },
    websocket::{
        messages::{DeribitOrderMsg, DeribitUserTradeHistory},
        parse::{
            ParsedUserTrade, parse_position_status_report, parse_user_order_msg,
            parse_user_trade_fields,
        },
    },
};

/// Maximum number of trades per request for Deribit's historical trades API.
/// Deribit's default is 10 which is insufficient for most use cases.
/// The API maximum is 1000.
pub const DERIBIT_HISTORICAL_TRADES_MAX_COUNT: u32 = 1000;

const ORDER_HISTORY_PAGE_SIZE: u32 = 100;
const USER_TRADES_BY_INSTRUMENT_AND_TIME_METHOD: &str =
    "private/get_user_trades_by_instrument_and_time";
const USER_TRADES_BY_CURRENCY_AND_TIME_METHOD: &str =
    "private/get_user_trades_by_currency_and_time";
const INSTRUMENT_METHOD: &str = "public/get_instrument";
const INSTRUMENT_REQUEST_CONCURRENCY: usize = 4;
const ORDER_BOOK_METHOD: &str = "public/get_order_book";
const TICKER_METHOD: &str = "public/ticker";
const TRANSACTION_LOG_METHOD: &str = "private/get_transaction_log";
const RETRY_AFTER_HEADER: &str = "Retry-After";

/// Low-level Deribit HTTP client for raw API operations.
///
/// This client handles JSON-RPC 2.0 protocol, request signing, rate limiting,
/// and retry logic. It returns venue-specific response types.
#[derive(Debug)]
pub struct DeribitRawHttpClient {
    base_url: String,
    client: HttpClient,
    credential: Option<Credential>,
    retry_manager: RetryManager<DeribitHttpError>,
    cancellation_token: CancellationToken,
    request_id: AtomicU64,
}

impl DeribitRawHttpClient {
    /// Creates a new [`DeribitRawHttpClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be created.
    pub fn new(
        base_url: Option<String>,
        environment: DeribitEnvironment,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, DeribitHttpError> {
        let base_url = base_url
            .unwrap_or_else(|| format!("{}{}", get_http_base_url(environment), DERIBIT_API_PATH));

        let retry_config = RetryConfig {
            max_retries,
            initial_delay_ms: retry_delay_ms,
            max_delay_ms: retry_delay_max_ms,
            backoff_factor: 2.0,
            jitter_ms: 1000,
            operation_timeout_ms: Some(60_000),
            immediate_first: false,
            max_elapsed_ms: Some(180_000),
        };

        Self::assemble(base_url, None, timeout_secs, retry_config, proxy_url, false)
    }

    /// Get the cancellation token for this client.
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Returns whether this client is connected to testnet.
    #[must_use]
    pub fn is_testnet(&self) -> bool {
        self.base_url.contains("test.")
    }

    /// Returns the rate limiter quotas for the HTTP client.
    ///
    /// Quotas are organized by:
    /// - Global: Overall rate limit for all requests
    /// - Orders: Matching engine operations (buy, sell, cancel, etc.)
    /// - Account: Account information endpoints
    fn rate_limiter_quotas() -> Vec<(String, Quota)> {
        vec![
            (
                DERIBIT_GLOBAL_RATE_KEY.to_string(),
                *DERIBIT_HTTP_REST_QUOTA,
            ),
            (
                DERIBIT_ORDER_RATE_KEY.to_string(),
                *DERIBIT_HTTP_ORDER_QUOTA,
            ),
            (
                DERIBIT_ACCOUNT_RATE_KEY.to_string(),
                *DERIBIT_HTTP_ACCOUNT_QUOTA,
            ),
            (
                DERIBIT_TICKER_BOOK_RATE_KEY.to_string(),
                *DERIBIT_HTTP_TICKER_BOOK_QUOTA,
            ),
            (
                format!("deribit:{TRANSACTION_LOG_METHOD}"),
                *DERIBIT_HTTP_TRANSACTION_LOG_QUOTA,
            ),
        ]
    }

    /// Returns rate limit keys for a given RPC method.
    ///
    /// Maps Deribit JSON-RPC methods to appropriate rate limit buckets.
    fn rate_limit_keys(method: &str) -> Vec<String> {
        let mut keys = vec![DERIBIT_GLOBAL_RATE_KEY.to_string()];

        // Categorize by method type
        if Self::is_order_method(method) {
            keys.push(DERIBIT_ORDER_RATE_KEY.to_string());
        } else if Self::is_account_method(method) {
            keys.push(DERIBIT_ACCOUNT_RATE_KEY.to_string());
        }

        let method_key = match method {
            ORDER_BOOK_METHOD | TICKER_METHOD => DERIBIT_TICKER_BOOK_RATE_KEY.to_string(),
            _ => format!("deribit:{method}"),
        };

        keys.push(method_key);

        keys
    }

    /// Returns true if the method is an order operation (matching engine).
    fn is_order_method(method: &str) -> bool {
        matches!(
            method,
            "private/buy"
                | "private/sell"
                | "private/edit"
                | "private/cancel"
                | "private/cancel_all"
                | "private/cancel_all_by_currency"
                | "private/cancel_all_by_instrument"
                | "private/cancel_by_label"
                | "private/close_position"
        )
    }

    /// Returns true if the method accesses account information.
    fn is_account_method(method: &str) -> bool {
        matches!(
            method,
            "private/get_account_summaries"
                | "private/get_account_summary"
                | "private/get_positions"
                | "private/get_position"
                | "private/get_open_orders_by_currency"
                | "private/get_open_orders_by_instrument"
                | "private/get_order_state"
                | "private/get_user_trades_by_currency"
                | "private/get_user_trades_by_instrument"
        )
    }

    /// Creates a new [`DeribitRawHttpClient`] with explicit credentials.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn with_credentials(
        api_key: String,
        api_secret: String,
        base_url: Option<String>,
        environment: DeribitEnvironment,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, DeribitHttpError> {
        let base_url = base_url
            .unwrap_or_else(|| format!("{}{}", get_http_base_url(environment), DERIBIT_API_PATH));

        let retry_config = RetryConfig {
            max_retries,
            initial_delay_ms: retry_delay_ms,
            max_delay_ms: retry_delay_max_ms,
            backoff_factor: 2.0,
            jitter_ms: 1000,
            operation_timeout_ms: Some(60_000),
            immediate_first: false,
            max_elapsed_ms: Some(180_000),
        };

        let credential = Credential::new(api_key, api_secret);
        Self::assemble(
            base_url,
            Some(credential),
            timeout_secs,
            retry_config,
            proxy_url,
            true,
        )
    }

    fn assemble(
        base_url: String,
        credential: Option<Credential>,
        timeout_secs: u64,
        retry_config: RetryConfig,
        proxy_url: Option<String>,
        reject_redirects: bool,
    ) -> Result<Self, DeribitHttpError> {
        Ok(Self {
            base_url,
            client: Self::build_http_client(timeout_secs, proxy_url, reject_redirects)?,
            credential,
            retry_manager: RetryManager::new(retry_config),
            cancellation_token: CancellationToken::new(),
            request_id: AtomicU64::new(1),
        })
    }

    fn build_http_client(
        timeout_secs: u64,
        proxy_url: Option<String>,
        reject_redirects: bool,
    ) -> Result<HttpClient, DeribitHttpError> {
        let headers = create_standard_nautilus_headers().into_iter().collect();
        let header_keys = vec![RETRY_AFTER_HEADER.to_string()];
        let quotas = Self::rate_limiter_quotas();
        let build_error = |e| anyhow::anyhow!("Failed to create HTTP client: {e}").into();

        if reject_redirects {
            HttpClient::builder()
                .redirect_policy(HttpRedirectPolicy::Reject)
                .headers(headers)
                .header_keys(header_keys)
                .keyed_quotas(quotas)
                .default_quota(*DERIBIT_HTTP_REST_QUOTA)
                .timeout_secs(timeout_secs)
                .maybe_proxy_url(proxy_url)
                .build()
                .map_err(build_error)
        } else {
            HttpClient::builder()
                .headers(headers)
                .header_keys(header_keys)
                .keyed_quotas(quotas)
                .default_quota(*DERIBIT_HTTP_REST_QUOTA)
                .timeout_secs(timeout_secs)
                .maybe_proxy_url(proxy_url)
                .build()
                .map_err(build_error)
        }
    }

    /// Creates a new [`DeribitRawHttpClient`] with credentials from environment variables.
    ///
    /// If `api_key` or `api_secret` are not provided, they will be loaded from environment:
    /// - Mainnet: `DERIBIT_API_KEY`, `DERIBIT_API_SECRET`
    /// - Testnet: `DERIBIT_TESTNET_API_KEY`, `DERIBIT_TESTNET_API_SECRET`
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The HTTP client cannot be created.
    /// - Credentials are not provided and environment variables are not set.
    #[expect(clippy::too_many_arguments)]
    pub fn new_with_env(
        api_key: Option<String>,
        api_secret: Option<String>,
        base_url: Option<String>,
        environment: DeribitEnvironment,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, DeribitHttpError> {
        // Determine environment variable names based on environment
        let (key_env, secret_env) = credential_env_vars(environment);

        // Resolve credentials from explicit params or environment
        let api_key = nautilus_core::env::get_or_env_var_opt(api_key, key_env);
        let api_secret = nautilus_core::env::get_or_env_var_opt(api_secret, secret_env);

        // If credentials were resolved, create authenticated client
        if let (Some(key), Some(secret)) = (api_key, api_secret) {
            Self::with_credentials(
                key,
                secret,
                base_url,
                environment,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                proxy_url,
            )
        } else {
            // No credentials - create unauthenticated client
            Self::new(
                base_url,
                environment,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                proxy_url,
            )
        }
    }

    /// Sends a JSON-RPC 2.0 request to the Deribit API.
    async fn send_request<T, P>(
        &self,
        method: &str,
        params: P,
        authenticate: bool,
    ) -> Result<DeribitJsonRpcResponse<T>, DeribitHttpError>
    where
        T: DeserializeOwned,
        P: Serialize,
    {
        // Create operation identifier combining URL and RPC method
        let operation_id = format!("{}#{}", self.base_url, method);
        let params_clone = serde_json::to_value(&params)?;

        let operation = || {
            let method = method.to_string();
            let params_clone = params_clone.clone();

            async move {
                // Build JSON-RPC request
                let id = self.request_id.fetch_add(1, Ordering::SeqCst);

                let request = DeribitJsonRpcRequest {
                    jsonrpc: JSONRPC_VERSION,
                    id,
                    method: method.clone(),
                    params: params_clone.clone(),
                };

                let body = serde_json::to_vec(&request)?;

                // Build headers
                let mut headers = HashMap::new();
                headers.insert("Content-Type".to_string(), "application/json".to_string());

                // Add authentication headers if required
                if authenticate {
                    let credentials = self
                        .credential
                        .as_ref()
                        .ok_or(DeribitHttpError::MissingCredentials)?;
                    let auth_headers = credentials.sign_auth_headers("POST", "/api/v2", &body)?;
                    headers.extend(auth_headers);
                }

                let rate_limit_keys = Self::rate_limit_keys(&method);
                let resp = self
                    .client
                    .request(
                        Method::POST,
                        self.base_url.clone(),
                        None,
                        Some(headers),
                        Some(body),
                        None,
                        Some(rate_limit_keys),
                    )
                    .await
                    .map_err(|e| DeribitHttpError::NetworkError(e.to_string()))?;
                let header_delay = Self::header_retry_after(&resp.headers);

                // Parse as JSON-RPC first, because Deribit can return an RPC error on a
                // non-2xx status. A retryable status whose body is not an RPC envelope
                // keeps that status and Retry-After, and other decode failures stay JSON
                // errors.

                // Decode the body directly so exact decimal fields read the raw numeric tokens
                let json_rpc_response: DeribitJsonRpcResponse<T> = match serde_json::from_slice(
                    &resp.body,
                ) {
                    Ok(response) => response,
                    Err(e) if e.is_data() => {
                        let status = resp.status.as_u16();
                        if DeribitHttpError::retryable_status(status) {
                            log::warn!(
                                "Non-RPC response on retryable status: method={method}, status={status}, error={e}"
                            );
                            return Err(Self::unexpected_status(status, &resp.body, header_delay));
                        }

                        log::warn!(
                            "Failed to deserialize Deribit JSON-RPC response: method={method}, status={status}, error={e}"
                        );
                        log::debug!(
                            "Response JSON (first 2000 chars): {}",
                            String::from_utf8_lossy(&resp.body)
                                .chars()
                                .take(2000)
                                .collect::<String>()
                        );
                        return Err(DeribitHttpError::JsonError(e.to_string()));
                    }
                    Err(_) => {
                        // Not valid JSON - treat as HTTP error
                        let status = resp.status.as_u16();
                        log::warn!(
                            "Non-JSON response: method={method}, status={status}, body={}",
                            String::from_utf8_lossy(&resp.body)
                        );
                        return Err(Self::unexpected_status(status, &resp.body, header_delay));
                    }
                };

                // Check if it's a success or error result
                if json_rpc_response.result.is_some() {
                    Ok(json_rpc_response)
                } else if let Some(error) = &json_rpc_response.error {
                    // JSON-RPC error (may come with any HTTP status)
                    log::warn!(
                        "Deribit RPC error response: method={method}, http_status={}, error_code={}, error_message={}, error_data={:?}",
                        resp.status.as_u16(),
                        error.code,
                        error.message,
                        error.data
                    );

                    // Map JSON-RPC error to appropriate error variant
                    Err(DeribitHttpError::from_jsonrpc_error(
                        error.code,
                        error.message.clone(),
                        error.data.as_ref(),
                    )
                    .apply_retry_after(header_delay))
                } else {
                    let status = resp.status.as_u16();
                    log::warn!(
                        "Response contains neither result nor error field: method={method}, status={status}, request_id={:?}",
                        json_rpc_response.id
                    );

                    if DeribitHttpError::retryable_status(status) {
                        Err(Self::unexpected_status(status, &resp.body, header_delay))
                    } else {
                        Err(DeribitHttpError::JsonError(
                            "Response contains neither result nor error".to_string(),
                        ))
                    }
                }
            }
        };

        // Reads retry transient transport and venue failures. Order methods are not
        // retried. Retry control errors keep their own variants so a timeout or
        // exhausted budget is not relabeled as a network error.
        let should_retry = |error: &DeribitHttpError| -> bool {
            !Self::is_order_method(method) && error.is_retryable()
        };

        let create_error = DeribitHttpError::from_retry_error;

        let result = self
            .retry_manager
            .invocation(&operation_id, operation, should_retry, create_error)
            .retry_delay(&DeribitHttpError::retry_after)
            .cancellation_token(&self.cancellation_token)
            .execute()
            .await;

        if let Err(ref e) = result
            && e.is_retryable()
        {
            log::warn!("Request exhausted retries: method={method}, error={e}");
        }

        result
    }

    fn header_retry_after(headers: &HashMap<String, String>) -> Option<std::time::Duration> {
        let value = headers.get(RETRY_AFTER_HEADER)?;
        let delay = parse_retry_after(value, Timestamp::now());
        if delay.is_none() {
            log::warn!("Invalid Deribit response header {RETRY_AFTER_HEADER}={value:?}");
        }

        delay
    }

    fn unexpected_status(
        status: u16,
        body: &[u8],
        retry_after: Option<std::time::Duration>,
    ) -> DeribitHttpError {
        DeribitHttpError::UnexpectedStatus {
            status,
            body: String::from_utf8_lossy(body).to_string(),
            retry_after,
        }
    }

    /// Gets available trading instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_instruments(
        &self,
        params: GetInstrumentsParams,
    ) -> Result<DeribitJsonRpcResponse<Vec<DeribitInstrument>>, DeribitHttpError> {
        self.send_request("public/get_instruments", params, false)
            .await
    }

    /// Gets details for a specific trading instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_instrument(
        &self,
        params: GetInstrumentParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitInstrument>, DeribitHttpError> {
        self.send_request(INSTRUMENT_METHOD, params, false).await
    }

    /// Gets combo definitions for a currency.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_combos(
        &self,
        params: GetCombosParams,
    ) -> Result<DeribitJsonRpcResponse<Vec<DeribitCombo>>, DeribitHttpError> {
        self.send_request("public/get_combos", params, false).await
    }

    /// Gets recent trades for an instrument within a time range.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_last_trades_by_instrument_and_time(
        &self,
        params: GetLastTradesByInstrumentAndTimeParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitTradesResponse>, DeribitHttpError> {
        self.send_request(
            "public/get_last_trades_by_instrument_and_time",
            params,
            false,
        )
        .await
    }

    /// Gets recent trades for a currency, optionally filtered by product kind.
    ///
    /// The instrument-and-time variant accepts combo instrument names, but
    /// this currency-scoped endpoint is the only way to sweep trades across
    /// all combos of a given kind (e.g., every BTC future combo) in one call.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_last_trades_by_currency(
        &self,
        params: GetLastTradesByCurrencyParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitTradesResponse>, DeribitHttpError> {
        self.send_request("public/get_last_trades_by_currency", params, false)
            .await
    }

    /// Gets traded expirations by currency and instrument kind.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_expirations(
        &self,
        params: GetExpirationsParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitExpirationsResponse>, DeribitHttpError> {
        self.send_request("public/get_expirations", params, false)
            .await
    }

    async fn get_funding_rate_history(
        &self,
        params: &GetFundingRateHistoryParams,
    ) -> Result<DeribitJsonRpcResponse<Vec<DeribitFundingRateHistoryEntry>>, DeribitHttpError> {
        self.send_request("public/get_funding_rate_history", params, false)
            .await
    }

    /// Gets OHLCV chart data for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_tradingview_chart_data(
        &self,
        params: GetTradingViewChartDataParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitTradingViewChartData>, DeribitHttpError> {
        self.send_request("public/get_tradingview_chart_data", params, false)
            .await
    }

    /// Gets account summaries for all currencies.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails (invalid signature, expired timestamp).
    /// - The request fails or the response cannot be parsed.
    pub async fn get_account_summaries(
        &self,
        params: GetAccountSummariesParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitAccountSummariesResponse>, DeribitHttpError> {
        self.send_request("private/get_account_summaries", params, true)
            .await
    }

    /// Gets order book for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_order_book(
        &self,
        params: GetOrderBookParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitOrderBook>, DeribitHttpError> {
        self.send_request(ORDER_BOOK_METHOD, params, false).await
    }

    /// Gets a single order by its ID.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails (invalid signature, expired timestamp).
    /// - The request fails or the response cannot be parsed.
    pub async fn get_order_state(
        &self,
        params: GetOrderStateParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitOrderMsg>, DeribitHttpError> {
        self.send_request("private/get_order_state", params, true)
            .await
    }

    /// Gets all open orders across all currencies and instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails (invalid signature, expired timestamp).
    /// - The request fails or the response cannot be parsed.
    pub async fn get_open_orders(
        &self,
        params: GetOpenOrdersParams,
    ) -> Result<DeribitJsonRpcResponse<Vec<DeribitOrderMsg>>, DeribitHttpError> {
        self.send_request("private/get_open_orders", params, true)
            .await
    }

    /// Gets open orders for a specific instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails (invalid signature, expired timestamp).
    /// - The request fails or the response cannot be parsed.
    pub async fn get_open_orders_by_instrument(
        &self,
        params: GetOpenOrdersByInstrumentParams,
    ) -> Result<DeribitJsonRpcResponse<Vec<DeribitOrderMsg>>, DeribitHttpError> {
        self.send_request("private/get_open_orders_by_instrument", params, true)
            .await
    }

    /// Gets historical orders for a specific instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails (invalid signature, expired timestamp).
    /// - The request fails or the response cannot be parsed.
    pub async fn get_order_history_by_instrument(
        &self,
        params: GetOrderHistoryByInstrumentParams,
    ) -> Result<DeribitJsonRpcResponse<Vec<DeribitOrderMsg>>, DeribitHttpError> {
        self.send_request("private/get_order_history_by_instrument", params, true)
            .await
    }

    /// Gets historical orders for a specific currency.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails (invalid signature, expired timestamp).
    /// - The request fails or the response cannot be parsed.
    pub async fn get_order_history_by_currency(
        &self,
        params: GetOrderHistoryByCurrencyParams,
    ) -> Result<DeribitJsonRpcResponse<Vec<DeribitOrderMsg>>, DeribitHttpError> {
        self.send_request("private/get_order_history_by_currency", params, true)
            .await
    }

    /// Gets user trades for a specific instrument within a time range.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails (invalid signature, expired timestamp).
    /// - The request fails or the response cannot be parsed.
    pub async fn get_user_trades_by_instrument_and_time(
        &self,
        params: GetUserTradesByInstrumentAndTimeParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitUserTradesResponse>, DeribitHttpError> {
        self.send_request(USER_TRADES_BY_INSTRUMENT_AND_TIME_METHOD, params, true)
            .await
    }

    /// Gets user trades for a specific currency within a time range.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails (invalid signature, expired timestamp).
    /// - The request fails or the response cannot be parsed.
    pub async fn get_user_trades_by_currency_and_time(
        &self,
        params: GetUserTradesByCurrencyAndTimeParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitUserTradesResponse>, DeribitHttpError> {
        self.send_request(USER_TRADES_BY_CURRENCY_AND_TIME_METHOD, params, true)
            .await
    }

    /// Gets book summaries for all instruments of a given currency.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_book_summary_by_currency(
        &self,
        params: GetBookSummaryByCurrencyParams,
    ) -> Result<DeribitJsonRpcResponse<Vec<DeribitBookSummaryRaw>>, DeribitHttpError> {
        self.send_request("public/get_book_summary_by_currency", params, false)
            .await
    }

    /// Gets ticker data for a single instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    pub async fn get_ticker(
        &self,
        params: GetTickerParams,
    ) -> Result<DeribitJsonRpcResponse<DeribitTicker>, DeribitHttpError> {
        self.send_request(TICKER_METHOD, params, false).await
    }

    /// Gets positions for a specific currency.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - Authentication fails (invalid signature, expired timestamp).
    /// - The request fails or the response cannot be parsed.
    pub async fn get_positions(
        &self,
        params: GetPositionsParams,
    ) -> Result<DeribitJsonRpcResponse<Vec<DeribitPosition>>, DeribitHttpError> {
        self.send_request("private/get_positions", params, true)
            .await
    }
}

/// High-level Deribit HTTP client with domain-level abstractions.
///
/// This client wraps the raw HTTP client and provides methods that use Nautilus
/// domain types. It maintains an instrument cache for efficient lookups.
#[derive(Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.deribit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.deribit")
)]
pub struct DeribitHttpClient {
    pub(crate) inner: Arc<DeribitRawHttpClient>,
    pub(crate) instruments_cache: Arc<AtomicMap<Ustr, InstrumentAny>>,
    clock: &'static AtomicTime,
    cache_initialized: AtomicBool,
}

impl Clone for DeribitHttpClient {
    fn clone(&self) -> Self {
        let cache_initialized = AtomicBool::new(false);

        let is_initialized = self.cache_initialized.load(Ordering::Acquire);
        if is_initialized {
            cache_initialized.store(true, Ordering::Release);
        }

        Self {
            inner: self.inner.clone(),
            instruments_cache: self.instruments_cache.clone(),
            cache_initialized,
            clock: self.clock,
        }
    }
}

impl DeribitHttpClient {
    /// Returns a reference to the underlying raw HTTP client.
    ///
    /// Exposes low-level endpoint methods (e.g., `get_last_trades_by_currency`)
    /// that this wrapper does not yet adapt.
    #[must_use]
    pub fn inner(&self) -> &DeribitRawHttpClient {
        &self.inner
    }

    /// Creates a new [`DeribitHttpClient`] with default configuration.
    ///
    /// # Parameters
    /// - `base_url`: Optional custom base URL (for testing)
    /// - `environment`: The Deribit environment to connect to
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be created.
    pub fn new(
        base_url: Option<String>,
        environment: DeribitEnvironment,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        let raw_client = Arc::new(DeribitRawHttpClient::new(
            base_url,
            environment,
            timeout_secs,
            max_retries,
            retry_delay_ms,
            retry_delay_max_ms,
            proxy_url,
        )?);

        Ok(Self {
            inner: raw_client,
            instruments_cache: Arc::new(AtomicMap::new()),
            cache_initialized: AtomicBool::new(false),
            clock: get_atomic_clock_realtime(),
        })
    }

    /// Creates a new [`DeribitHttpClient`] with credentials from environment variables.
    ///
    /// If `api_key` or `api_secret` are not provided, they will be loaded from environment:
    /// - Mainnet: `DERIBIT_API_KEY`, `DERIBIT_API_SECRET`
    /// - Testnet: `DERIBIT_TESTNET_API_KEY`, `DERIBIT_TESTNET_API_SECRET`
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The HTTP client cannot be created.
    /// - Credentials are not provided and environment variables are not set.
    #[expect(clippy::too_many_arguments)]
    pub fn new_with_env(
        api_key: Option<String>,
        api_secret: Option<String>,
        base_url: Option<String>,
        environment: DeribitEnvironment,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        let raw_client = Arc::new(DeribitRawHttpClient::new_with_env(
            api_key,
            api_secret,
            base_url,
            environment,
            timeout_secs,
            max_retries,
            retry_delay_ms,
            retry_delay_max_ms,
            proxy_url,
        )?);

        Ok(Self {
            inner: raw_client,
            instruments_cache: Arc::new(AtomicMap::new()),
            cache_initialized: AtomicBool::new(false),
            clock: get_atomic_clock_realtime(),
        })
    }

    /// Requests instruments for a specific currency.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or instruments cannot be parsed.
    pub async fn request_instruments(
        &self,
        currency: DeribitCurrency,
        product_type: Option<DeribitProductType>,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        // Build parameters
        let params = if let Some(pt) = product_type {
            GetInstrumentsParams::with_kind(currency, pt)
        } else {
            GetInstrumentsParams::new(currency)
        };

        let ts_init = self.generate_ts_init();
        let full_response = self.inner.get_instruments(params).await?;
        let result = full_response
            .result
            .ok_or_else(|| anyhow::anyhow!("No result in response"))?;
        let ts_event = extract_server_timestamp(full_response.us_out)?;
        let combo_by_id = self.combo_map_for_instruments(currency, &result).await;

        // Parse each instrument
        let mut instruments = Vec::new();
        let mut skipped_count = 0;
        let mut error_count = 0;

        for raw_instrument in result {
            match parse_deribit_instrument_any(&raw_instrument, ts_init, ts_event) {
                Ok(Some(mut instrument)) => {
                    if let Some(combo) = combo_by_id.get(&raw_instrument.instrument_name) {
                        Self::attach_combo_leg_info(&mut instrument, combo);
                    }

                    instruments.push(instrument);
                }
                Ok(None) => {
                    // Unsupported instrument type (e.g., combos)
                    skipped_count += 1;
                    log::debug!(
                        "Skipped unsupported instrument type: {} (kind: {:?})",
                        raw_instrument.instrument_name,
                        raw_instrument.kind
                    );
                }
                Err(e) => {
                    error_count += 1;
                    log::warn!(
                        "Failed to parse instrument {}: {}",
                        raw_instrument.instrument_name,
                        e
                    );
                }
            }
        }

        log::debug!(
            "Parsed {} instruments ({} skipped, {} errors)",
            instruments.len(),
            skipped_count,
            error_count
        );

        Ok(instruments)
    }

    /// Requests a specific instrument by its Nautilus instrument ID.
    ///
    /// This is a high-level method that fetches the raw instrument data from Deribit
    /// and converts it to a Nautilus `InstrumentAny` type.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument name format is invalid (error code `-32602`).
    /// - The instrument doesn't exist (error code `13020`).
    /// - Network or API errors occur.
    pub async fn request_instrument(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        let params = GetInstrumentParams {
            instrument_name: instrument_id.symbol.to_string(),
        };

        let ts_init = self.generate_ts_init();
        let full_response = self.inner.get_instrument(params).await?;
        let response = full_response
            .result
            .ok_or_else(|| anyhow::anyhow!("No result in response"))?;
        let ts_event = extract_server_timestamp(full_response.us_out)?;
        match parse_deribit_instrument_any(&response, ts_init, ts_event)? {
            Some(mut instrument) => {
                if Self::is_combo_kind(response.kind) {
                    let currency = DeribitCurrency::from_str(response.base_currency.as_str())
                        .unwrap_or(DeribitCurrency::ANY);
                    let combo_by_id = self
                        .combo_map_for_instruments(currency, std::slice::from_ref(&response))
                        .await;

                    if let Some(combo) = combo_by_id.get(&response.instrument_name) {
                        Self::attach_combo_leg_info(&mut instrument, combo);
                    }
                }

                Ok(instrument)
            }
            None => anyhow::bail!(
                "Unsupported instrument type: {} (kind: {:?})",
                response.instrument_name,
                response.kind
            ),
        }
    }

    pub(crate) async fn request_option_delivery(
        &self,
        option: &CryptoOption,
    ) -> anyhow::Result<Option<OptionDelivery>> {
        let Some(close) = self.request_option_close(option).await? else {
            return Ok(None);
        };

        let mut delivery_qty = None;
        let mut continuations = AHashSet::new();
        let mut continuation = None;
        let start_ms = close.ts_event.as_millis();
        let end = self.generate_ts_init();

        loop {
            let mut params = json!({
                "currency": option.settlement_currency.code.as_str(),
                "start_timestamp": start_ms,
                "end_timestamp": end.as_millis(),
                "count": 1000,
            });

            if let Some(continuation) = continuation {
                params["continuation"] = json!(continuation);
            }

            let response: DeribitJsonRpcResponse<DeribitTransactionLog> = self
                .inner
                .send_request(TRANSACTION_LOG_METHOD, params, true)
                .await?;
            let page = response
                .result
                .context("missing account transaction log result")?;

            for row in page.logs {
                if row.instrument_name != Some(option.raw_symbol.inner())
                    || row.timestamp < start_ms
                {
                    continue;
                }

                match row.kind.as_str() {
                    "expiry" | "exercise" | "assignment" | "delivery" => {
                        let signed_qty = signed_delivery_qty(&row)?;
                        anyhow::ensure!(
                            delivery_qty.replace(signed_qty).is_none(),
                            "multiple account delivery records for the option",
                        );
                    }
                    "position move"
                    | "ADL transfer"
                    | "LSP transfer"
                    | "liquidation transfer"
                    | "correction" => {
                        anyhow::bail!("unreconciled option transaction: {}", row.kind)
                    }
                    _ => {}
                }
            }

            let Some(next) = page.continuation else {
                break;
            };

            anyhow::ensure!(
                continuations.insert(next),
                "repeated transaction log continuation"
            );
            continuation = Some(next);
        }

        Ok(delivery_qty.map(|signed_qty| OptionDelivery { close, signed_qty }))
    }

    async fn request_option_close(
        &self,
        option: &CryptoOption,
    ) -> anyhow::Result<Option<InstrumentClose>> {
        let expiration = option.expiration_ns;
        if expiration > self.generate_ts_init() {
            return Ok(None);
        }

        let params = GetInstrumentParams {
            instrument_name: option.raw_symbol.to_string(),
        };

        let response: DeribitJsonRpcResponse<DeribitDeliveryInstrument> = self
            .inner
            .send_request(INSTRUMENT_METHOD, params, false)
            .await?;
        let definition = response.result.context("missing option definition")?;

        if !matches!(
            definition.state.as_deref(),
            Some("delivered" | "archivized")
        ) {
            return Ok(None);
        }

        let expiry_ms = i64::try_from(expiration.as_millis())?;

        let option_type = match option.option_kind {
            OptionKind::Call => DeribitOptionType::Call,
            OptionKind::Put => DeribitOptionType::Put,
        };

        let instrument_type = if option.is_inverse {
            "reversed"
        } else {
            "linear"
        };

        anyhow::ensure!(
            definition.instrument_name == option.raw_symbol.inner()
                && definition.kind == DeribitProductType::Option
                && definition.expiration_timestamp == Some(expiry_ms)
                && definition.option_type == Some(option_type)
                && definition.instrument_type.as_deref() == Some(instrument_type)
                && definition.strike == Some(option.strike_price.as_decimal())
                && definition
                    .settlement_currency
                    .unwrap_or(definition.base_currency)
                    == option.settlement_currency.code
                && option.cost_currency() == option.settlement_currency,
            "delivery definition differs from cached option",
        );

        let index_name = definition
            .price_index
            .context("missing option delivery index")?;
        let expiry_date = Timestamp::from_millisecond(expiry_ms)?
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date()
            .to_string();
        let params = json!({
            "index_name": index_name,
            "start_timestamp": expiry_ms,
            "end_timestamp": expiry_ms,
            "count": 2,
        });
        let response: DeribitJsonRpcResponse<DeribitDeliveryPrices> = self
            .inner
            .send_request("public/get_delivery_prices", params, false)
            .await?;
        let result = response
            .result
            .context("missing option delivery price result")?;

        let [delivery] = result.data.as_slice() else {
            return Ok(None);
        };

        if delivery.date != expiry_date {
            return Ok(None);
        }

        let close_price = option_payout(option, delivery.delivery_price)?;

        let close = InstrumentClose::new(
            option.id(),
            close_price,
            InstrumentCloseType::ContractExpired,
            expiration,
            self.generate_ts_init(),
        );

        Ok(Some(close))
    }

    async fn combo_map_for_instruments(
        &self,
        requested_currency: DeribitCurrency,
        raw_instruments: &[DeribitInstrument],
    ) -> AHashMap<Ustr, DeribitCombo> {
        if !raw_instruments
            .iter()
            .any(|instrument| Self::is_combo_kind(instrument.kind))
        {
            return AHashMap::new();
        }

        let currencies = if requested_currency == DeribitCurrency::ANY {
            raw_instruments
                .iter()
                .filter(|instrument| Self::is_combo_kind(instrument.kind))
                .filter_map(|instrument| {
                    DeribitCurrency::from_str(instrument.base_currency.as_str()).ok()
                })
                .collect()
        } else {
            AHashSet::from([requested_currency])
        };

        let mut combo_by_id = AHashMap::new();

        for currency in currencies {
            let response = match self.inner.get_combos(GetCombosParams::new(currency)).await {
                Ok(response) => response,
                Err(e) => {
                    log::warn!("Failed to load Deribit combo definitions for {currency}: {e}");
                    continue;
                }
            };

            let Some(combos) = response.result else {
                continue;
            };

            for combo in combos {
                combo_by_id.insert(combo.id, combo);
            }
        }

        combo_by_id
    }

    fn is_combo_kind(kind: DeribitProductType) -> bool {
        matches!(
            kind,
            DeribitProductType::FutureCombo | DeribitProductType::OptionCombo
        )
    }

    fn attach_combo_leg_info(instrument: &mut InstrumentAny, combo: &DeribitCombo) {
        let info = match instrument {
            InstrumentAny::CryptoOptionSpread(spread) => &mut spread.info,
            InstrumentAny::CryptoFuturesSpread(spread) => &mut spread.info,
            _ => return,
        };

        let mut merged = info.as_ref().map_or_default(|info| IndexMap::clone(info));

        let legs = combo
            .legs
            .iter()
            .map(|leg| {
                let instrument_id =
                    InstrumentId::new(Symbol::new(leg.instrument_name), *DERIBIT_VENUE);

                json!({
                    "amount": leg.amount,
                    "instrument_id": instrument_id.to_string(),
                    "instrument_name": leg.instrument_name,
                })
            })
            .collect::<Vec<_>>();

        merged.insert("deribit_combo_id".to_string(), json!(combo.id));
        merged.insert(
            "deribit_combo_state".to_string(),
            json!(combo.state.as_str()),
        );
        merged.insert("deribit_combo_legs".to_string(), json!(legs));
        *info = Some(Params::new(merged));
    }

    /// Requests historical trades for an instrument within a time range.
    ///
    /// Fetches trade ticks from Deribit and converts them to Nautilus [`TradeTick`] objects.
    ///
    /// # Arguments
    ///
    /// * `instrument_id` - The instrument to fetch trades for
    /// * `start` - Optional start time filter
    /// * `end` - Optional end time filter
    /// * `limit` - Optional limit on number of trades (max 1000)
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not found in cache.
    /// - The request fails.
    /// - Trade parsing fails.
    ///
    /// # Pagination
    ///
    /// When `limit` is `None`, this function automatically paginates through all available
    /// trades in the time range using the `has_more` field from the API response.
    /// When `limit` is specified, pagination stops once that many trades are collected.
    pub async fn request_trades(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<TradeTick>> {
        let mut trades = Vec::new();
        self.collect_trades(instrument_id, start, end, limit, &mut trades)
            .await?;
        Ok(trades)
    }

    pub(crate) async fn collect_trades(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
        trades: &mut Vec<TradeTick>,
    ) -> anyhow::Result<()> {
        // Get instrument from cache to determine precisions
        let (price_precision, size_precision) =
            if let Some(instrument) = self.get_instrument(&instrument_id.symbol.inner()) {
                capabilities::validate_public_trades(&instrument)?;
                (instrument.price_precision(), instrument.size_precision())
            } else {
                log::warn!("Instrument {instrument_id} not in cache, skipping trades request");
                return Err(InstrumentLookupError::not_found(instrument_id).into());
            };

        // Convert timestamps to milliseconds
        let now = Timestamp::now();
        let end_dt = end.unwrap_or(now);
        let start_dt = start.unwrap_or(end_dt - jiff::SignedDuration::from_hours(1));

        if let (Some(s), Some(e)) = (start, end) {
            anyhow::ensure!(s <= e, "Invalid time range: start={s:?} end={e:?}");
        }

        let start_ms = start_dt.as_millisecond();
        let end_ms = end_dt.as_millisecond();
        let start_ns = datetime_to_unix_nanos(start);
        let end_ns = datetime_to_unix_nanos(end);
        let mut paginator = TradePaginator::new(start_ms, end_ms);

        loop {
            let params = GetLastTradesByInstrumentAndTimeParams::new(
                instrument_id.symbol.to_string(),
                paginator.cursor,
                end_ms,
                Some(DERIBIT_HISTORICAL_TRADES_MAX_COUNT),
                Some("asc".to_string()),
            );

            let full_response = self
                .inner
                .get_last_trades_by_instrument_and_time(params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            let response_data = full_response
                .result
                .ok_or_else(|| anyhow::anyhow!("No result in response"))?;

            let ids: Vec<String> = response_data
                .trades
                .iter()
                .map(|t| t.trade_id.clone())
                .collect();
            let timestamps: Vec<i64> = response_data.trades.iter().map(|t| t.timestamp).collect();

            let Some(new_indices) = paginator.advance(&ids, &timestamps, response_data.has_more)
            else {
                break;
            };

            for i in &new_indices {
                let raw_trade = &response_data.trades[*i];

                match parse_trade_tick(
                    raw_trade,
                    instrument_id,
                    price_precision,
                    size_precision,
                    UnixNanos::default(),
                ) {
                    Ok(mut trade) if timestamp_in_window(trade.ts_event, start_ns, end_ns) => {
                        trade.ts_init = trade.ts_event;
                        trades.push(trade);

                        if let Some(max) = limit
                            && trades.len() >= max as usize
                        {
                            return Ok(());
                        }
                    }
                    Ok(_) => {}
                    Err(e) => {
                        log::warn!(
                            "Failed to parse trade {} for {}: {}",
                            raw_trade.trade_id,
                            instrument_id,
                            e
                        );
                    }
                }
            }

            if !response_data.has_more || paginator.is_exhausted() {
                break;
            }
        }

        log::debug!(
            "Fetched {} historical trades for {} from {} to {}",
            trades.len(),
            instrument_id,
            start_dt,
            end_dt
        );

        Ok(())
    }

    pub(crate) async fn request_funding_rates(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        cancelled: &CancellationToken,
    ) -> (Vec<FundingRateUpdate>, anyhow::Result<()>) {
        let mut rates = Vec::new();
        let result = tokio::select! {
            biased;
            () = cancelled.cancelled() => Err(anyhow::anyhow!("funding rates request cancelled")),
            result = self.collect_funding_rates(instrument_id, start, end, limit, &mut rates) => result,
        };

        rates.sort_unstable_by_key(|rate| rate.ts_event);
        if let Some(limit) = limit
            && rates.len() > limit.get()
        {
            rates.drain(..rates.len() - limit.get());
        }

        (rates, result)
    }

    async fn collect_funding_rates(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<NonZeroUsize>,
        rates: &mut Vec<FundingRateUpdate>,
    ) -> anyhow::Result<()> {
        // Deribit silently truncates wider funding history queries to the latest 31 days
        const MAX_WINDOW_MS: i64 = 31 * 24 * 60 * 60 * 1_000;

        let symbol = instrument_id.symbol.inner();
        let instrument = self
            .get_instrument(&symbol)
            .filter(|instrument| instrument.id() == instrument_id)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        anyhow::ensure!(
            matches!(instrument, InstrumentAny::CryptoPerpetual(_)),
            "Funding rates are only available for perpetual instruments: {instrument_id}",
        );

        let end = end.unwrap_or_else(Timestamp::now);
        try_datetime_to_unix_nanos(end)?;

        let start = start.unwrap_or_else(|| {
            (end - jiff::SignedDuration::from_hours(1)).max(Timestamp::UNIX_EPOCH)
        });

        anyhow::ensure!(start <= end, "Invalid time range: start={start} end={end}");
        let start_ns = try_datetime_to_unix_nanos(start)?;

        // Deribit's lower bound is exclusive. A fractional millisecond is already rounded down
        let start_on_millisecond = start_ns.as_u64().is_multiple_of(NANOSECONDS_IN_MILLISECOND);
        let mut start_ms = (start.as_millisecond() - i64::from(start_on_millisecond)).max(0);
        let end_ms = end.as_millisecond();

        let mut params = GetFundingRateHistoryParams {
            instrument_name: symbol.to_string(),
            start_timestamp: start_ms,
            end_timestamp: end_ms,
        };

        let mut creation_checked = false;

        while params.end_timestamp > start_ms {
            params.start_timestamp = (params.end_timestamp - MAX_WINDOW_MS).max(start_ms);
            let entries = self
                .inner
                .get_funding_rate_history(&params)
                .await?
                .result
                .context("No result in response")?;
            let empty_page = entries.is_empty();

            for entry in entries {
                if entry.timestamp <= params.start_timestamp
                    || entry.timestamp > params.end_timestamp
                {
                    continue;
                }

                let ts_event = UnixNanos::from_millis(entry.timestamp.cast_unsigned());
                rates.push(FundingRateUpdate::new(
                    instrument_id,
                    entry.interest_1h,
                    None,
                    None,
                    ts_event,
                    ts_event,
                ));
            }

            if params.start_timestamp == start_ms
                || limit.is_some_and(|limit| rates.len() >= limit.get())
            {
                break;
            }

            // An empty slice can precede listing or be a gap in the venue's history
            if empty_page && !creation_checked {
                creation_checked = true;
                start_ms = self
                    .get_instrument_creation_ms(instrument_id)
                    .await
                    .map_or(start_ms, |created_ms| {
                        start_ms.max(created_ms.saturating_sub(1))
                    });
            }

            params.end_timestamp = params.start_timestamp;
        }

        Ok(())
    }

    async fn get_instrument_creation_ms(&self, instrument_id: InstrumentId) -> Option<i64> {
        let symbol = instrument_id.symbol.inner();

        let response = self
            .inner
            .get_instrument(GetInstrumentParams {
                instrument_name: symbol.to_string(),
            })
            .await;

        match response {
            Ok(response) => response
                .result
                .filter(|definition| definition.instrument_name == symbol)
                .map(|definition| definition.creation_timestamp),
            Err(e) => {
                log::warn!("Failed to read creation time for Deribit {instrument_id}: {e:#}");
                None
            }
        }
    }

    /// Requests historical bars (OHLCV) for an instrument.
    ///
    /// Uses the `public/get_tradingview_chart_data` endpoint to fetch candlestick data.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Aggregation source is not EXTERNAL.
    /// - Bar aggregation type is not supported by Deribit.
    /// - The instrument is not found in cache.
    /// - The request fails or response cannot be parsed.
    ///
    /// # Supported Resolutions
    ///
    /// Deribit supports: 1, 3, 5, 10, 15, 30, 60, 120, 180, 360, 720 minutes, and 1D (daily)
    pub async fn request_bars(
        &self,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<Bar>> {
        ensure_supported_bar_price_type(bar_type)?;
        anyhow::ensure!(
            bar_type.aggregation_source() == AggregationSource::External,
            "Only EXTERNAL aggregation is supported"
        );

        let now = Timestamp::now();

        // Default to last hour if no start/end provided
        let end_dt = end.unwrap_or(now);
        let start_dt = start.unwrap_or(end_dt - jiff::SignedDuration::from_hours(1));

        if let (Some(s), Some(e)) = (start, end) {
            anyhow::ensure!(s <= e, "Invalid time range: start={s:?} end={e:?}");
        }

        // Convert BarType to Deribit resolution
        let spec = bar_type.spec();
        let step = spec.step.get();

        let resolution = match spec.aggregation {
            BarAggregation::Minute => format!("{step}"),
            BarAggregation::Hour => format!("{}", step * 60),
            BarAggregation::Day => "1D".to_string(),
            a => anyhow::bail!("Deribit does not support {a:?} aggregation"),
        };

        // Validate resolution is supported by Deribit
        let supported_resolutions = [
            "1", "3", "5", "10", "15", "30", "60", "120", "180", "360", "720", "1D",
        ];

        if !supported_resolutions.contains(&resolution.as_str()) {
            anyhow::bail!(
                "Deribit does not support resolution '{resolution}'. Supported: {supported_resolutions:?}"
            );
        }

        let interval = if resolution == "1D" {
            DurationNanos::new(NANOSECONDS_IN_DAY)
        } else {
            get_bar_interval_ns(&bar_type)
        };

        let instrument_id = bar_type.instrument_id();
        let (price_precision, size_precision, use_cost_for_volume) =
            if let Some(instrument) = self.get_instrument(&instrument_id.symbol.inner()) {
                capabilities::validate_public_trades(&instrument)?;

                (
                    instrument.price_precision(),
                    instrument.size_precision(),
                    use_cost_for_bar_volume(&instrument),
                )
            } else {
                log::warn!("Instrument {instrument_id} not in cache, skipping bars request");
                return Err(InstrumentLookupError::not_found(instrument_id).into());
            };

        let instrument_name = instrument_id.symbol.to_string();

        // The candle closing at the inclusive start is labeled by its earlier open
        let start_timestamp = start_dt
            .as_millisecond()
            .saturating_sub(interval.as_millis().cast_signed())
            .max(0);

        let end_timestamp = end_dt.as_millisecond();

        let params = GetTradingViewChartDataParams::new(
            instrument_name,
            start_timestamp,
            end_timestamp,
            resolution,
        );

        let full_response = self.inner.get_tradingview_chart_data(params).await?;
        let chart_data = full_response
            .result
            .ok_or_else(|| anyhow::anyhow!("No result in response"))?;

        if chart_data.status == "no_data" {
            log::debug!("No bar data returned for {bar_type}");
            return Ok(Vec::new());
        }

        let mut bars = parse_bars(
            &chart_data,
            bar_type,
            price_precision,
            size_precision,
            use_cost_for_volume,
            UnixNanos::default(),
        )?;

        for bar in &mut bars {
            bar.ts_init = bar
                .ts_event
                .checked_add(interval)
                .context("Deribit candle close timestamp overflows UnixNanos")?;
        }

        let now_ns = UnixNanos::from(now);
        let start_ns = datetime_to_unix_nanos(Some(start_dt));
        let end_ns = datetime_to_unix_nanos(end);
        bars.retain(|bar| {
            bar.ts_init <= now_ns && timestamp_in_window(bar.ts_init, start_ns, end_ns)
        });

        if let Some(max) = limit {
            let max = max as usize;
            if bars.len() > max {
                bars.drain(..bars.len() - max);
            }
        }

        log::debug!("Parsed {} bars for {}", bars.len(), bar_type);

        Ok(bars)
    }

    /// Requests a snapshot of the order book for an instrument.
    ///
    /// Fetches the order book from Deribit and converts it to a Nautilus [`OrderBook`].
    ///
    /// # Arguments
    ///
    /// * `instrument_id` - The instrument to fetch the order book for
    /// * `depth` - Optional depth limit (valid values: 1, 5, 10, 20, 50, 100, 1000, 10000)
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not found in cache.
    /// - The request fails.
    /// - Order book parsing fails.
    pub async fn request_book_snapshot(
        &self,
        instrument_id: InstrumentId,
        depth: Option<u32>,
    ) -> anyhow::Result<OrderBook> {
        let (price_precision, size_precision) =
            if let Some(instrument) = self.get_instrument(&instrument_id.symbol.inner()) {
                (instrument.price_precision(), instrument.size_precision())
            } else {
                return Err(InstrumentLookupError::not_found(instrument_id).into());
            };

        let params = GetOrderBookParams::new(instrument_id.symbol.to_string(), depth);
        let full_response = self
            .inner
            .get_order_book(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let order_book_data = full_response
            .result
            .ok_or_else(|| anyhow::anyhow!("No result in response"))?;

        let ts_init = self.generate_ts_init();
        let book = parse_order_book(
            &order_book_data,
            instrument_id,
            price_precision,
            size_precision,
            ts_init,
        )?;

        log::debug!(
            "Fetched order book for {} with {} bids and {} asks",
            instrument_id,
            order_book_data.bids.len(),
            order_book_data.asks.len()
        );

        Ok(book)
    }

    /// Requests account state for all currencies.
    ///
    /// Fetches account balance and margin information for all currencies from Deribit
    /// and converts it to Nautilus [`AccountState`] event.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - Currency conversion fails.
    pub async fn request_account_state(
        &self,
        account_id: AccountId,
    ) -> anyhow::Result<AccountState> {
        let params = GetAccountSummariesParams::default();
        let full_response = self
            .inner
            .get_account_summaries(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let response_data = full_response
            .result
            .ok_or_else(|| anyhow::anyhow!("No result in response"))?;
        let ts_init = self.generate_ts_init();
        let ts_event = extract_server_timestamp(full_response.us_out)?;

        parse_account_state(&response_data.summaries, account_id, ts_init, ts_event)
    }

    /// Generates a timestamp for initialization.
    fn generate_ts_init(&self) -> UnixNanos {
        self.clock.get_time_ns()
    }

    /// Caches instruments for later retrieval.
    pub fn cache_instruments(&self, instruments: &[InstrumentAny]) {
        self.instruments_cache.rcu(|m| {
            for inst in instruments {
                m.insert(inst.raw_symbol().inner(), inst.clone());
            }
        });

        self.cache_initialized.store(true, Ordering::Release);
    }

    pub(crate) fn clear_cached_instruments(&self) {
        self.instruments_cache.store(AHashMap::new());
        self.cache_initialized.store(false, Ordering::Release);
    }

    /// Retrieves a cached instrument by symbol.
    #[must_use]
    pub fn get_instrument(&self, symbol: &Ustr) -> Option<InstrumentAny> {
        self.instruments_cache.get_cloned(symbol)
    }

    /// Checks if the instrument cache has been initialized.
    #[must_use]
    pub fn is_cache_initialized(&self) -> bool {
        self.cache_initialized.load(Ordering::Acquire)
    }

    /// Returns whether this client is connected to testnet.
    #[must_use]
    pub fn is_testnet(&self) -> bool {
        self.inner.is_testnet()
    }

    /// Requests order status reports for reconciliation.
    ///
    /// With an instrument filter, fetches that instrument's open orders and history.
    /// Otherwise, fetches all open orders and reads history by currency. When `open_only`
    /// is true, the client skips history.
    ///
    /// # Errors
    ///
    /// Returns an error if a request fails, an in-scope order that may be active cannot be resolved
    /// or parsed, or an in-scope order from an open orders endpoint cannot be parsed.
    /// For in-scope closed orders inside the request window, a missing instrument or history parse
    /// error also fails the read.
    pub async fn request_order_status_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        open_only: bool,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let read = self
            .request_order_status_reports_in_scope(
                account_id,
                instrument_id,
                None,
                start,
                end,
                open_only,
                ReconciliationScope::unrestricted(),
            )
            .await?;

        read.into_reports()
    }

    /// Requests scoped order status reports and retains evidence of incomplete history.
    ///
    /// For in-scope closed orders inside the request window, records each missing instrument ID
    /// once and retains the first parse error from a history order. This read uses cached
    /// instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if a request fails, an in-scope order that may be active cannot be resolved
    /// or parsed, or an in-scope order from an open orders endpoint cannot be parsed.
    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_order_status_reports_in_scope(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        client_order_id: Option<ClientOrderId>,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        open_only: bool,
        scope: ReconciliationScope,
    ) -> anyhow::Result<ReportRead<OrderStatusReport>> {
        let ts_init = self.generate_ts_init();

        let mut read = ReportRead {
            reports: Vec::new(),
            historical_misses: Vec::new(),
            historical_parse_error: None,
        };

        let mut reports = IndexMap::new();

        let mut parse_and_add = |order: &DeribitOrderMsg, from_history| {
            if client_order_id.is_some_and(|id| order.label.as_deref() != Some(id.as_str())) {
                return Ok(());
            }

            self.accept_order_report(
                order,
                from_history,
                account_id,
                instrument_id,
                start,
                end,
                ts_init,
                &scope,
                &mut reports,
                &mut read,
            )
        };

        if let Some(instrument_id) = instrument_id {
            self.collect_instrument_order_reports(instrument_id, open_only, &mut parse_and_add)
                .await?;
        } else {
            self.collect_account_order_reports(open_only, &mut parse_and_add)
                .await?;
        }

        read.reports = reports.into_values().collect();
        log::debug!("Generated {} order status reports", read.reports.len());
        Ok(read)
    }

    #[expect(clippy::too_many_arguments)]
    fn accept_order_report(
        &self,
        order: &DeribitOrderMsg,
        from_history: bool,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        ts_init: UnixNanos,
        scope: &ReconciliationScope,
        reports: &mut IndexMap<VenueOrderId, OrderStatusReport>,
        read: &mut ReportRead<OrderStatusReport>,
    ) -> anyhow::Result<()> {
        let record_id = instrument_id_from_name(order.instrument_name);

        if instrument_id.is_some_and(|id| id != record_id) {
            return Ok(());
        }

        if !scope.includes(record_id) {
            log::debug!("Skipping report for out-of-scope instrument {record_id}");
            return Ok(());
        }

        let Some(instrument) = self.get_instrument(&order.instrument_name) else {
            if !is_historical_order_state(order.order_state.as_str()) {
                anyhow::bail!(
                    "Open order {} has unresolved instrument {record_id}",
                    order.order_id
                );
            }

            if millis_in_window(order.last_update_timestamp, start, end) {
                record_historical_miss(&mut read.historical_misses, record_id);
            }

            return Ok(());
        };

        let report =
            parse_user_order_msg(order, &instrument, account_id, ts_init).with_context(|| {
                format!(
                    "failed to parse Deribit order {} for {record_id}",
                    order.order_id
                )
            });

        let supersedes = |prior: &OrderStatusReport, ts_last| {
            prior.instrument_id == record_id
                && ts_last > prior.ts_last
                && !timestamp_in_window(prior.ts_last, start, end)
        };

        let report = match report {
            Ok(report) => report,
            Err(e) if from_history && is_historical_order_state(order.order_state.as_str()) => {
                if !millis_in_window(order.last_update_timestamp, start, end) {
                    return Ok(());
                }

                log::warn!("{e:#}");
                read.historical_parse_error.get_or_insert(e);

                if let Some(ts_last) = order
                    .last_update_timestamp
                    .checked_mul(NANOSECONDS_IN_MILLISECOND)
                    .map(UnixNanos::from)
                    && let Ok(order_id) = VenueOrderId::new_checked(&order.order_id)
                    && reports
                        .get(&order_id)
                        .is_some_and(|prior| supersedes(prior, ts_last))
                {
                    reports.shift_remove(&order_id);
                }

                return Ok(());
            }
            Err(e) => return Err(e),
        };

        if report.order_status.is_closed() && !timestamp_in_window(report.ts_last, start, end) {
            return Ok(());
        }

        match reports.entry(report.venue_order_id) {
            Entry::Vacant(entry) => {
                entry.insert(report);
            }
            // A later report can supersede an active row retained outside the window
            Entry::Occupied(mut entry) if supersedes(entry.get(), report.ts_last) => {
                entry.insert(report);
            }
            Entry::Occupied(_) => {}
        }

        Ok(())
    }

    async fn collect_instrument_order_reports(
        &self,
        instrument_id: InstrumentId,
        open_only: bool,
        parse_and_add: &mut impl FnMut(&DeribitOrderMsg, bool) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let instrument_name = instrument_id.symbol.to_string();

        let open_params = GetOpenOrdersByInstrumentParams {
            instrument_name: instrument_name.clone(),
            r#type: None,
        };

        if let Some(orders) = self
            .inner
            .get_open_orders_by_instrument(open_params)
            .await?
            .result
        {
            for order in &orders {
                parse_and_add(order, false)?;
            }
        }

        if open_only {
            return Ok(());
        }

        let mut offset = 0;

        loop {
            let history_params = GetOrderHistoryByInstrumentParams {
                instrument_name: instrument_name.clone(),
                count: Some(ORDER_HISTORY_PAGE_SIZE),
                offset: Some(offset),
                include_old: Some(true),
                include_unfilled: Some(true),
            };

            let orders = self
                .inner
                .get_order_history_by_instrument(history_params)
                .await?
                .result
                .unwrap_or_default();
            let count = orders.len() as u32;

            for order in &orders {
                parse_and_add(order, true)?;
            }

            if count < ORDER_HISTORY_PAGE_SIZE {
                break;
            }

            offset += count;
        }

        Ok(())
    }

    async fn collect_account_order_reports(
        &self,
        open_only: bool,
        parse_and_add: &mut impl FnMut(&DeribitOrderMsg, bool) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        if let Some(orders) = self
            .inner
            .get_open_orders(GetOpenOrdersParams::default())
            .await?
            .result
        {
            for order in &orders {
                parse_and_add(order, false)?;
            }
        }

        if open_only {
            return Ok(());
        }

        for currency in DeribitCurrency::iter().filter(|currency| *currency != DeribitCurrency::ANY)
        {
            let mut offset = 0;

            loop {
                let history_params = GetOrderHistoryByCurrencyParams {
                    currency,
                    kind: None,
                    count: Some(ORDER_HISTORY_PAGE_SIZE),
                    offset: Some(offset),
                    include_old: Some(true),
                    include_unfilled: Some(true),
                };

                let orders = self
                    .inner
                    .get_order_history_by_currency(history_params)
                    .await?
                    .result
                    .unwrap_or_default();
                let count = orders.len() as u32;

                for order in &orders {
                    parse_and_add(order, true)?;
                }

                if count < ORDER_HISTORY_PAGE_SIZE {
                    break;
                }

                offset += count;
            }
        }

        Ok(())
    }

    /// Requests fill reports for reconciliation.
    ///
    /// Fetches user trades from Deribit and converts them to Nautilus [`FillReport`].
    /// Automatically paginates through all results using time-cursor advancement.
    ///
    /// When no instrument is specified, every instrument is in scope. In-scope trades inside the
    /// request window require a cached instrument.
    ///
    /// # Strategy
    /// - Uses `/private/get_user_trades_by_instrument_and_time` when instrument is provided
    /// - Otherwise iterates over currencies using `/private/get_user_trades_by_currency_and_time`
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - Pagination cannot cover the request window.
    /// - A trade that cannot be excluded by the filters has invalid required data or cannot be
    ///   converted to a fill report, including its commission.
    /// - An in-scope trade inside the request window has no cached instrument.
    /// - Copies of the same trade for the same order contain conflicting fill data.
    pub async fn request_fill_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
    ) -> anyhow::Result<Vec<FillReport>> {
        let read = self
            .request_fill_reports_scoped(
                account_id,
                instrument_id,
                start,
                end,
                None,
                ReconciliationScope::unrestricted(),
            )
            .await?;

        read.into_reports()
    }

    /// Requests fill reports, optionally limited to one venue order.
    ///
    /// Applies the instrument and time filters first. For a request filtered by `venue_order_id`,
    /// a trade with a valid order ID that differs from the requested ID is skipped before decoding
    /// its fill data or resolving its instrument.
    ///
    /// Resolves instruments from the cache only. An in-scope trade with valid instrument-independent
    /// data is recorded on [`ReportRead::historical_misses`] if its instrument is not cached.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - Pagination cannot cover the request window.
    /// - A trade that cannot be excluded by the filters has invalid required data or cannot be
    ///   converted to a fill report, including its commission.
    /// - Copies of the same trade for the same order contain conflicting fill data.
    pub(crate) async fn request_fill_reports_scoped(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        venue_order_id: Option<&VenueOrderId>,
        scope: ReconciliationScope,
    ) -> anyhow::Result<ReportRead<FillReport>> {
        let ts_init = self.generate_ts_init();
        let now_ms = Timestamp::now().as_millisecond();

        let start_ms = start.map_or(0, |ns| nanos_to_millis(ns.as_u64()) as i64);
        let end_ms = end.map_or(now_ms, |ns| nanos_to_millis(ns.as_u64()) as i64);

        let first_in_window_ms = start.map_or(0, |ns| {
            ns.as_u64().div_ceil(NANOSECONDS_IN_MILLISECOND) as i64
        });

        let mut trades = IndexMap::new();

        let mut parse_and_add =
            |row: &DeribitFillHistoryRow<'_>, raw: &RawValue| -> anyhow::Result<()> {
                let Some(fill) = self.parse_fill_history_trade(
                    row,
                    raw,
                    instrument_id,
                    start,
                    end,
                    venue_order_id,
                    &scope,
                )?
                else {
                    return Ok(());
                };

                let record_id = fill.instrument_id;
                let key = (record_id, fill.trade.venue_order_id, fill.trade.trade_id);
                match trades.entry(key) {
                    Entry::Vacant(entry) => {
                        entry.insert(fill);
                    }
                    Entry::Occupied(mut entry) => entry.get_mut().merge(fill)?,
                }

                Ok(())
            };

        if let Some(instrument_id) = instrument_id {
            self.collect_fill_history(
                USER_TRADES_BY_INSTRUMENT_AND_TIME_METHOD,
                start_ms,
                end_ms,
                first_in_window_ms,
                |cursor| GetUserTradesByInstrumentAndTimeParams {
                    instrument_name: instrument_id.symbol.to_string(),
                    start_timestamp: cursor,
                    end_timestamp: end_ms,
                    count: Some(DERIBIT_HISTORICAL_TRADES_MAX_COUNT),
                    sorting: Some("asc".to_string()),
                },
                &mut parse_and_add,
            )
            .await?;
        } else {
            for currency in
                DeribitCurrency::iter().filter(|currency| *currency != DeribitCurrency::ANY)
            {
                self.collect_fill_history(
                    USER_TRADES_BY_CURRENCY_AND_TIME_METHOD,
                    start_ms,
                    end_ms,
                    first_in_window_ms,
                    |cursor| GetUserTradesByCurrencyAndTimeParams {
                        currency,
                        start_timestamp: cursor,
                        end_timestamp: end_ms,
                        kind: None,
                        count: Some(DERIBIT_HISTORICAL_TRADES_MAX_COUNT),
                        sorting: Some("asc".to_string()),
                    },
                    &mut parse_and_add,
                )
                .await?;
            }
        }

        let mut reports = Vec::new();
        let mut historical_misses = Vec::new();

        for fill in trades.into_values() {
            if let Some(id) = fill.cached_instrument_id {
                reports.push(fill.trade.into_report(account_id, id, ts_init));
            } else {
                record_historical_miss(&mut historical_misses, fill.instrument_id);
            }
        }

        log::debug!("Generated {} fill reports", reports.len());
        Ok(ReportRead {
            reports,
            historical_misses,
            historical_parse_error: None,
        })
    }

    #[expect(clippy::too_many_arguments)]
    fn parse_fill_history_trade(
        &self,
        row: &DeribitFillHistoryRow<'_>,
        raw: &RawValue,
        instrument_id: Option<InstrumentId>,
        start: Option<UnixNanos>,
        end: Option<UnixNanos>,
        venue_order_id: Option<&VenueOrderId>,
        scope: &ReconciliationScope,
    ) -> anyhow::Result<Option<FillHistoryTrade>> {
        let record_id = row.instrument_id();

        if let Some(record_id) = record_id {
            if instrument_id.is_some_and(|id| id != record_id) {
                return Ok(None);
            }

            if !scope.includes(record_id) {
                log::debug!("Skipping report for out-of-scope instrument {record_id}");
                return Ok(None);
            }
        }

        if row
            .timestamp
            .is_some_and(|timestamp| !millis_in_window(timestamp, start, end))
        {
            return Ok(None);
        }

        let order_id = row.venue_order_id();

        if let (Some(expected), Ok(actual)) = (venue_order_id, &order_id)
            && expected != actual
        {
            return Ok(None);
        }

        let parse_context = || {
            let trade_id = row.trade_id_text();
            format!(
                "failed to parse trade {} for {}",
                trade_id.as_deref().unwrap_or("<unknown>"),
                row.instrument_name
                    .as_ref()
                    .map_or("<unknown>", Ustr::as_str),
            )
        };

        order_id
            .context("invalid Deribit fill order_id")
            .with_context(parse_context)?;
        let record_id = record_id
            .context("invalid Deribit fill instrument_name")
            .with_context(parse_context)?;
        let trade = DeribitUserTradeHistory::deserialize(raw).with_context(parse_context)?;

        let instrument = self.get_instrument(&record_id.symbol.inner());
        let fields = parse_user_trade_fields(&trade, instrument.as_ref(), |code| {
            instrument
                .is_none()
                .then_some(code)
                .and_then(parse_uncached_fill_fee_currency)
        })
        .with_context(parse_context)?;

        Ok(Some(FillHistoryTrade {
            instrument_id: record_id,
            cached_instrument_id: instrument.as_ref().map(Instrument::id),
            trade: fields,
            amount: trade.amount,
            price: trade.price,
            fee: trade.fee,
        }))
    }

    async fn collect_fill_history<P: Serialize>(
        &self,
        method: &str,
        start_ms: i64,
        end_ms: i64,
        first_in_window_ms: i64,
        params: impl Fn(i64) -> P,
        parse_and_add: &mut impl FnMut(&DeribitFillHistoryRow<'_>, &RawValue) -> anyhow::Result<()>,
    ) -> anyhow::Result<()> {
        let mut cursor = FillHistoryCursor {
            timestamp: start_ms,
            overlap: None,
        };

        loop {
            let page = self
                .inner
                .send_request::<DeribitFillHistoryPage, _>(method, params(cursor.timestamp), true)
                .await?
                .result
                .context("missing Deribit fill history result")?;

            let Some(next) =
                cursor.consume_page(&page, start_ms, end_ms, first_in_window_ms, parse_and_add)?
            else {
                return Ok(());
            };

            cursor = next;
        }
    }

    /// Requests ticker data for a single instrument.
    ///
    /// Returns the `DeribitTicker` including its option-chain reference price.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_ticker(&self, instrument_name: &str) -> anyhow::Result<DeribitTicker> {
        let params = GetTickerParams {
            instrument_name: instrument_name.to_string(),
        };

        let response = self
            .inner
            .get_ticker(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        response
            .result
            .ok_or_else(|| anyhow::anyhow!("No result in ticker response"))
    }

    /// Requests book summaries for a currency via `public/get_book_summary_by_currency`.
    ///
    /// Defaults to product kind `option`.
    /// Entries include mark/IV, bid-ask, volumes, and `underlying_price` (forward) when present.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_book_summaries(
        &self,
        currency: &str,
    ) -> anyhow::Result<Vec<DeribitBookSummaryRaw>> {
        self.request_book_summaries_kind(currency, Some("option"))
            .await
    }

    /// Requests book summaries for a currency with an optional product `kind` filter.
    ///
    /// When `kind` is `None`, Deribit returns summaries for all product kinds.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_book_summaries_kind(
        &self,
        currency: &str,
        kind: Option<&str>,
    ) -> anyhow::Result<Vec<DeribitBookSummaryRaw>> {
        let params = GetBookSummaryByCurrencyParams {
            currency: currency.to_string(),
            kind: kind.map(str::to_string),
        };

        let full_response = self
            .inner
            .get_book_summary_by_currency(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        full_response
            .result
            .ok_or_else(|| anyhow::anyhow!("No result in book summary response"))
    }

    /// Requests traded option expirations for a settlement currency.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_option_expirations(
        &self,
        currency: DeribitCurrency,
    ) -> anyhow::Result<Vec<String>> {
        let params = GetExpirationsParams::new(currency.as_str(), DeribitExpirationKind::Option);
        let full_response = self
            .inner
            .get_expirations(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let response = full_response
            .result
            .ok_or_else(|| anyhow::anyhow!("No result in expirations response"))?;
        let expirations = response
            .expirations_for_currency(currency.as_str())
            .ok_or_else(|| anyhow::anyhow!("No option expirations for {currency}"))?;

        Ok(expirations.option.clone())
    }

    /// Requests position status reports for reconciliation.
    ///
    /// Fetches positions from Deribit and converts them to Nautilus [`PositionStatusReport`].
    /// Every instrument is in scope. A non-flat position whose instrument is not cached, or whose
    /// size or direction cannot be parsed, fails the request, and no reports are returned.
    ///
    /// # Strategy
    /// - Uses `currency=any` to fetch all positions in one call
    /// - Filters by `instrument_id` if provided
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, a non-flat position cannot be parsed, or an in-scope
    /// non-flat position cannot be resolved.
    pub async fn request_position_status_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        Ok(self
            .request_position_status_reports_in_scope(
                account_id,
                instrument_id,
                ReconciliationScope::unrestricted(),
            )
            .await?
            .reports)
    }

    /// Requests position status reports and classifies instrument misses by `scope`.
    ///
    /// A position outside `scope`, or outside `instrument_id` when that filter is set, is omitted.
    /// An in-scope non-flat position whose instrument is not cached fails the read. Flat positions
    /// are omitted before scope classification. This method does not request the missing instrument
    /// from the venue.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, a non-flat position cannot be parsed, or an in-scope
    /// non-flat position cannot be resolved. No reports are returned in that case.
    pub(crate) async fn request_position_status_reports_in_scope(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        scope: ReconciliationScope,
    ) -> anyhow::Result<ReportRead<PositionStatusReport>> {
        let ts_init = self.generate_ts_init();
        let mut reports = Vec::new();

        // Use ANY to get all positions across all currencies in one call
        let params = GetPositionsParams::new(DeribitCurrency::ANY);
        if let Some(positions) = self.inner.get_positions(params).await?.result {
            for position in &positions {
                // Skip flat positions (size == 0)
                if position.size.is_zero() {
                    continue;
                }

                let record_id = instrument_id_from_name(position.instrument_name);

                if instrument_id.is_some_and(|id| id != record_id) {
                    continue;
                }

                if !scope.includes(record_id) {
                    log::debug!("Skipping report for out-of-scope instrument {record_id}");
                    continue;
                }

                let symbol = position.instrument_name;

                let Some(instrument) = self.get_instrument(&symbol) else {
                    anyhow::bail!("Position has unresolved instrument {record_id}");
                };

                let report =
                    parse_position_status_report(position, &instrument, account_id, ts_init)
                        .with_context(|| format!("failed to parse position {record_id}"))?;
                reports.push(report);
            }
        }

        log::debug!("Generated {} position status reports", reports.len());
        Ok(ReportRead {
            reports,
            historical_misses: Vec::new(),
            historical_parse_error: None,
        })
    }

    /// Loads configured instruments that are not already cached.
    ///
    /// Each returned instrument id matches the requested id. The caller caches the result. Report
    /// generation does not call this method.
    ///
    /// # Errors
    ///
    /// Returns an error if a request fails or the venue returns a different instrument.
    pub(crate) async fn request_uncached_instruments(
        &self,
        instrument_ids: &[InstrumentId],
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        let mut loaded = Vec::new();

        for instrument_id in instrument_ids {
            if self.get_instrument(&instrument_id.symbol.inner()).is_some() {
                continue;
            }

            loaded.push(self.request_instrument_by_id(*instrument_id).await?);
        }

        Ok(loaded)
    }

    pub(crate) fn stream_account_instrument_ids(
        &self,
        scope: ReconciliationScope,
    ) -> impl Stream<Item = InstrumentId> {
        stream::select(
            stream::once(self.request_open_order_instrument_ids()),
            stream::once(self.request_position_instrument_ids()),
        )
        .flat_map(stream::iter)
        .filter(move |id| ready(scope.includes(*id)))
    }

    async fn request_open_order_instrument_ids(&self) -> Vec<InstrumentId> {
        match self
            .inner
            .get_open_orders(GetOpenOrdersParams::default())
            .await
        {
            Ok(response) => response
                .result
                .into_iter()
                .flatten()
                .filter(|order| !is_historical_order_state(order.order_state.as_str()))
                .map(|order| instrument_id_from_name(order.instrument_name))
                .collect(),
            Err(e) => {
                log::warn!("Failed to read Deribit open orders during connect: {e}");
                Vec::new()
            }
        }
    }

    async fn request_position_instrument_ids(&self) -> Vec<InstrumentId> {
        match self
            .inner
            .get_positions(GetPositionsParams::new(DeribitCurrency::ANY))
            .await
        {
            Ok(response) => response
                .result
                .into_iter()
                .flatten()
                .filter(|position| !position.size.is_zero())
                .map(|position| instrument_id_from_name(position.instrument_name))
                .collect(),
            Err(e) => {
                log::warn!("Failed to read Deribit positions during connect: {e}");
                Vec::new()
            }
        }
    }

    pub(crate) fn request_instruments_by_id(
        &self,
        instrument_ids: impl Stream<Item = InstrumentId>,
    ) -> impl Stream<Item = anyhow::Result<InstrumentAny>> {
        instrument_ids
            .map(|instrument_id| self.request_instrument_by_id(instrument_id))
            .buffer_unordered(INSTRUMENT_REQUEST_CONCURRENCY)
    }

    async fn request_instrument_by_id(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        let instrument = self
            .request_instrument(instrument_id)
            .await
            .with_context(|| format!("failed to load reconciliation instrument {instrument_id}"))?;
        anyhow::ensure!(
            instrument.id() == instrument_id,
            "loaded instrument {} does not match required {instrument_id}",
            instrument.id(),
        );
        Ok(instrument)
    }
}

type FillHistoryIdentity = (InstrumentId, VenueOrderId, TradeId);

impl DeribitFillHistoryRow<'_> {
    fn instrument_id(&self) -> Option<InstrumentId> {
        self.instrument_name
            .and_then(|name| Symbol::new_checked(name.as_str()).ok())
            .map(|symbol| InstrumentId::new(symbol, *DERIBIT_VENUE))
    }

    fn venue_order_id(&self) -> anyhow::Result<VenueOrderId> {
        self.order_id
            .as_deref()
            .context("missing or unreadable order_id")
            .and_then(|id| VenueOrderId::new_checked(id).map_err(Into::into))
    }

    fn trade_id_text(&self) -> Option<String> {
        self.trade_id
            .and_then(|id| serde_json::from_str(id.get()).ok())
    }

    fn boundary_identity(&self) -> FillHistoryBoundaryIdentity {
        FillHistoryBoundaryIdentity {
            instrument_id: self.instrument_id(),
            venue_order_id: self.venue_order_id().ok(),
            trade_id: self
                .trade_id_text()
                .and_then(|id| TradeId::new_checked(id).ok()),
        }
    }
}

struct FillHistoryTrade {
    instrument_id: InstrumentId,
    cached_instrument_id: Option<InstrumentId>,
    trade: ParsedUserTrade,
    amount: Decimal,
    price: Decimal,
    fee: Decimal,
}

impl FillHistoryTrade {
    fn merge(&mut self, other: Self) -> anyhow::Result<()> {
        let trade = &mut self.trade;
        let other_trade = other.trade;
        anyhow::ensure!(
            (self.amount, self.price, self.fee) == (other.amount, other.price, other.fee)
                && trade.order_side == other_trade.order_side
                && trade.commission.currency == other_trade.commission.currency
                && trade.ts_event == other_trade.ts_event,
            "conflicting Deribit trade {} for order {}",
            trade.trade_id,
            trade.venue_order_id,
        );

        if let Some(client_order_id) = other_trade.client_order_id {
            anyhow::ensure!(
                trade
                    .client_order_id
                    .is_none_or(|existing| existing == client_order_id),
                "conflicting Deribit trade label for order {}",
                trade.venue_order_id,
            );
            trade.client_order_id = Some(client_order_id);
        }

        if other_trade.liquidity_side != LiquiditySide::NoLiquiditySide {
            anyhow::ensure!(
                trade.liquidity_side == LiquiditySide::NoLiquiditySide
                    || trade.liquidity_side == other_trade.liquidity_side,
                "conflicting Deribit trade liquidity for order {}",
                trade.venue_order_id,
            );
            trade.liquidity_side = other_trade.liquidity_side;
        }

        if self.cached_instrument_id.is_none() && other.cached_instrument_id.is_some() {
            self.cached_instrument_id = other.cached_instrument_id;
            trade.last_qty = other_trade.last_qty;
            trade.last_px = other_trade.last_px;
            trade.commission = other_trade.commission;
        }

        Ok(())
    }
}

fn parse_uncached_fill_fee_currency(code: &str) -> Option<Currency> {
    let currency = code.parse::<DeribitCurrency>().ok()?;
    if currency == DeribitCurrency::ANY {
        return None;
    }

    // Use the adapter's usual crypto precision for validation without registering the currency
    let code = currency.as_str();
    Currency::new_checked(code, 8, 0, code, CurrencyType::Crypto).ok()
}

struct FillHistoryCursor {
    timestamp: i64,
    overlap: Option<FillHistoryBoundary>,
}

#[derive(Clone, Copy, Default, PartialEq, Eq, Hash)]
struct FillHistoryBoundaryIdentity {
    instrument_id: Option<InstrumentId>,
    venue_order_id: Option<VenueOrderId>,
    trade_id: Option<TradeId>,
}

impl FillHistoryBoundaryIdentity {
    fn complete(self) -> Option<FillHistoryIdentity> {
        Some((self.instrument_id?, self.venue_order_id?, self.trade_id?))
    }

    fn matches(self, replay: Self) -> bool {
        self.instrument_id
            .is_none_or(|id| replay.instrument_id == Some(id))
            && self
                .venue_order_id
                .is_none_or(|id| replay.venue_order_id == Some(id))
            && self.trade_id.is_none_or(|id| replay.trade_id == Some(id))
    }
}

#[derive(Default)]
struct FillHistoryBoundary {
    complete: AHashSet<FillHistoryIdentity>,
    partial: AHashSet<FillHistoryBoundaryIdentity>,
}

impl FillHistoryBoundary {
    fn from_rows(rows: &[DeribitFillHistoryRow<'_>]) -> Self {
        let mut boundary = Self::default();

        for identity in rows.iter().map(DeribitFillHistoryRow::boundary_identity) {
            if let Some(complete) = identity.complete() {
                boundary.complete.insert(complete);
            } else if identity != FillHistoryBoundaryIdentity::default() {
                boundary.partial.insert(identity);
            }
        }
        boundary
    }

    fn observe(&mut self, row: &DeribitFillHistoryRow<'_>) {
        let replay = row.boundary_identity();
        if let Some(complete) = replay.complete() {
            self.complete.remove(&complete);
        }
        self.partial.retain(|identity| !identity.matches(replay));
    }

    fn is_empty(&self) -> bool {
        self.complete.is_empty() && self.partial.is_empty()
    }
}

impl FillHistoryCursor {
    fn consume_page(
        mut self,
        page: &DeribitFillHistoryPage,
        start_ms: i64,
        end_ms: i64,
        first_in_window_ms: i64,
        parse_and_add: &mut impl FnMut(&DeribitFillHistoryRow<'_>, &RawValue) -> anyhow::Result<()>,
    ) -> anyhow::Result<Option<Self>> {
        let validate_window = page.has_more || self.timestamp != start_ms;
        let mut previous = self.timestamp;
        let mut overlaps = false;
        let mut last = None;
        let mut trailing_rows = Vec::new();

        for raw in &page.trades {
            let row: DeribitFillHistoryRow<'_> =
                serde_json::from_str(raw.get()).context("invalid Deribit fill history row")?;
            parse_and_add(&row, raw)?;

            if !validate_window {
                continue;
            }

            last = row
                .timestamp
                .map(i64::try_from)
                .transpose()
                .context("invalid Deribit fill history timestamp")?;
            let Some(timestamp) = last else {
                continue;
            };

            anyhow::ensure!(
                (previous..=end_ms).contains(&timestamp),
                "Deribit fill history page has an out-of-order or out-of-window timestamp {timestamp}",
            );

            overlaps |= timestamp == self.timestamp;

            if let Some(expected) = self
                .overlap
                .as_mut()
                .filter(|_| timestamp == self.timestamp)
            {
                expected.observe(&row);
            }

            if timestamp != previous {
                trailing_rows.clear();
            }
            trailing_rows.extend(page.has_more.then_some(row));
            previous = timestamp;
        }

        if let Some(expected) = self.overlap {
            anyhow::ensure!(
                overlaps,
                "Deribit fill history continuation lacks trades at {}",
                self.timestamp,
            );
            anyhow::ensure!(
                expected.is_empty(),
                "Deribit fill history continuation lacks an observed fill at {}",
                self.timestamp,
            );
        }

        if !page.has_more {
            return Ok(None);
        }

        let timestamp = last.context("Deribit fill history page has no continuation timestamp")?;
        if timestamp > self.timestamp {
            // The lower bound is inclusive, so the next page can contain more fills at this timestamp
            return Ok(Some(Self {
                timestamp,
                overlap: Some(FillHistoryBoundary::from_rows(&trailing_rows)),
            }));
        }

        if timestamp < first_in_window_ms {
            return Ok((first_in_window_ms <= end_ms).then_some(Self {
                timestamp: first_in_window_ms,
                overlap: None,
            }));
        }

        anyhow::bail!("Deribit fill history cannot advance past timestamp {timestamp}");
    }
}

// Dedup and cursor state for timestamp-based trade pagination.
// Deribit provides no offset cursor, so when multiple trades share
// one millisecond we use trade-ID dedup to avoid reprocessing.
// If an entire page contains only seen IDs we advance past that
// millisecond, which can skip trades when >1000 share one timestamp.
struct TradePaginator {
    seen_ids: AHashSet<String>,
    cursor: i64,
    end: i64,
}

impl TradePaginator {
    fn new(start: i64, end: i64) -> Self {
        Self {
            seen_ids: AHashSet::new(),
            cursor: start,
            end,
        }
    }

    // Returns indices of new (unseen) items and advances the cursor.
    // Returns None when the page is empty (pagination should stop).
    fn advance(
        &mut self,
        ids: &[String],
        timestamps: &[i64],
        has_more: bool,
    ) -> Option<Vec<usize>> {
        if ids.is_empty() {
            return None;
        }

        let mut new_indices = Vec::new();
        let mut last_ts = self.cursor;
        for (i, id) in ids.iter().enumerate() {
            last_ts = timestamps[i];
            if self.seen_ids.insert(id.clone()) {
                new_indices.push(i);
            }
        }

        if !has_more {
            return Some(new_indices);
        }

        if new_indices.is_empty() {
            self.cursor = last_ts + 1;
        } else {
            self.cursor = last_ts;
        }

        Some(new_indices)
    }

    // Strict greater-than so pages at exactly end_ms are still
    // fetched (Deribit treats start_timestamp as inclusive).
    fn is_exhausted(&self) -> bool {
        self.cursor > self.end
    }
}

fn signed_delivery_qty(row: &DeribitTransaction) -> anyhow::Result<Decimal> {
    let amount = row.amount.context("missing delivered option amount")?.abs();
    anyhow::ensure!(
        amount > Decimal::ZERO,
        "nonpositive delivered option amount"
    );

    match row.side.as_deref() {
        Some("close sell" | "long") => Ok(amount),
        Some("close buy" | "short") => Ok(-amount),
        _ => anyhow::bail!("unknown delivered option side: {:?}", row.side),
    }
}

fn option_payout(option: &CryptoOption, delivery_price: Decimal) -> anyhow::Result<Price> {
    anyhow::ensure!(
        delivery_price > Decimal::ZERO,
        "option delivery price must be positive",
    );

    let strike = option.strike_price.as_decimal();
    let intrinsic = match option.option_kind {
        OptionKind::Call => delivery_price.checked_sub(strike),
        OptionKind::Put => strike.checked_sub(delivery_price),
    }
    .context("cannot calculate option intrinsic value")?
    .max(Decimal::ZERO);

    let payout = if option.is_inverse {
        intrinsic
            .checked_div(delivery_price)
            .context("cannot convert inverse option payout to settlement currency")?
    } else {
        intrinsic
    };

    Ok(Price::from_decimal(payout)?)
}

#[cfg(test)]
mod tests {
    use std::{future::poll_fn, pin::pin, sync::mpsc, task::Poll, time::Duration};

    use futures_util::poll;
    use nautilus_model::{
        instruments::stubs::crypto_option_btc_deribit,
        types::{Money, Quantity},
    };
    use nautilus_testkit::{clock::with_clock_hold, http::assert_http_redirect_rejected};
    use rstest::rstest;

    use super::*;
    use crate::common::{
        consts::{DERIBIT_ACCOUNT_RATE_KEY, DERIBIT_GLOBAL_RATE_KEY, DERIBIT_ORDER_RATE_KEY},
        testing::routed_spot_instrument,
    };

    #[rstest]
    #[case("MARK")]
    #[case("INDEX")]
    #[tokio::test]
    async fn test_request_bars_rejects_reference_candles(#[case] price_type: &str) {
        let client = DeribitHttpClient::new(
            Some("http://127.0.0.1:1".to_string()),
            DeribitEnvironment::Testnet,
            1,
            0,
            1,
            1,
            None,
        )
        .unwrap();
        let error = client
            .request_bars(
                BarType::from(
                    format!("BTC-PERPETUAL.DERIBIT-1-MINUTE-{price_type}-EXTERNAL").as_str(),
                ),
                None,
                None,
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Deribit trade candles do not support {price_type} bars")
        );
    }

    #[rstest]
    #[case::inverse_put(true, OptionKind::Put, "12500", "0.28")]
    #[case::inverse_call(true, OptionKind::Call, "20000", "0.20")]
    #[case::inverse_worthless(true, OptionKind::Call, "12500", "0")]
    #[case::linear_put(false, OptionKind::Put, "12500.25", "3499.75")]
    #[case::linear_call(false, OptionKind::Call, "20000.25", "4000.25")]
    #[case::linear_worthless(false, OptionKind::Put, "20000", "0")]
    fn option_delivery_payout(
        mut crypto_option_btc_deribit: CryptoOption,
        #[case] is_inverse: bool,
        #[case] kind: OptionKind,
        #[case] delivery_price: Decimal,
        #[case] expected: Decimal,
    ) {
        crypto_option_btc_deribit.is_inverse = is_inverse;
        crypto_option_btc_deribit.option_kind = kind;

        let payout = option_payout(&crypto_option_btc_deribit, delivery_price).unwrap();

        assert_eq!(payout.as_decimal(), expected);
    }

    #[rstest]
    #[case::confirmed("archivized", "2024-12-27", true, true)]
    #[case::not_delivered("settlement", "2024-12-27", true, false)]
    #[case::wrong_date("delivered", "2024-12-26", true, false)]
    #[case::no_account_evidence("delivered", "2024-12-27", false, false)]
    #[tokio::test]
    async fn option_delivery_requires_instrument_price_and_account_evidence(
        #[case] state: &'static str,
        #[case] date: &'static str,
        #[case] account_evidence: bool,
        #[case] delivered: bool,
    ) {
        let fixture = include_str!("../../test_data/http_get_instrument_option.json");
        let mut definition: serde_json::Value = serde_json::from_str(fixture).unwrap();
        let definition = definition["result"].as_object_mut().unwrap();
        definition.insert("state".to_string(), json!(state));
        let definition = serde_json::Value::Object(definition.clone());
        let symbol = "BTC-27DEC24-100000-C";
        let expiry_ms = 1_735_300_800_000_u64;
        let expiry = UnixNanos::from_millis(expiry_ms);
        let wire = serde_json::to_string(&definition).unwrap();
        let model: DeribitInstrument = serde_json::from_str(&wire).unwrap();

        let Some(InstrumentAny::CryptoOption(option)) =
            parse_deribit_instrument_any(&model, expiry, expiry).unwrap()
        else {
            panic!("expected a crypto option");
        };

        let route =
            axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
                let definition = definition.clone();

                async move {
                    let result = match request["method"].as_str().unwrap() {
                        "public/get_instrument" => {
                            assert_eq!(request["params"]["instrument_name"], symbol);
                            definition
                        }
                        "public/get_delivery_prices" => {
                            assert_eq!(request["params"]["index_name"], "btc_usd");
                            assert_eq!(request["params"]["start_timestamp"], expiry_ms);
                            assert_eq!(request["params"]["end_timestamp"], expiry_ms);
                            json!({"data": [{"date": date, "delivery_price": 125_000.01}]})
                        }
                        "private/get_transaction_log" => {
                            assert_eq!(request["params"]["currency"], "BTC");
                            assert_eq!(request["params"]["start_timestamp"], expiry_ms);
                            let mut logs = Vec::new();
                            if account_evidence {
                                logs.push(json!({
                                    "instrument_name": symbol,
                                    "type": "exercise",
                                    "side": "close sell",
                                    "amount": 0.2,
                                    "timestamp": expiry_ms,
                                }));
                            }

                            json!({"logs": logs, "continuation": null})
                        }
                        method => panic!("unexpected method {method}"),
                    };

                    axum::Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
                }
            });

        let app = axum::Router::new().route("/api/v2", route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = DeribitHttpClient::new_with_env(
            Some("test-key".to_string()),
            Some("test-secret".to_string()),
            Some(format!("http://{addr}/api/v2")),
            DeribitEnvironment::Testnet,
            1,
            0,
            1,
            1,
            None,
        )
        .unwrap();
        let delivery = client.request_option_delivery(&option).await.unwrap();
        if delivered {
            let delivery = delivery.unwrap();
            let expected: Decimal = "0.20000006399999488".parse().unwrap();
            assert_eq!(
                delivery.close.close_price,
                Price::from_decimal(expected).unwrap()
            );
            assert_eq!(delivery.close.ts_event, expiry);
            assert_eq!(delivery.close.instrument_id, option.id());
            assert_eq!(delivery.signed_qty, "0.2".parse::<Decimal>().unwrap());
        } else {
            assert!(delivery.is_none());
        }

        server.abort();
    }

    #[tokio::test]
    async fn routed_spot_rejects_trade_and_bar_history_before_http() {
        let client = DeribitHttpClient::new(
            Some("http://127.0.0.1:1".into()),
            DeribitEnvironment::Testnet,
            1,
            0,
            1,
            1,
            None,
        )
        .unwrap();
        let instrument = routed_spot_instrument();
        let instrument_id = instrument.id();
        client.cache_instruments(&[instrument]);

        let trades_error = client
            .request_trades(instrument_id, None, None, None)
            .await
            .unwrap_err();
        let bars_error = client
            .request_bars(
                "BTC_USDC.DERIBIT-1-MINUTE-LAST-EXTERNAL".parse().unwrap(),
                None,
                None,
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(
            trades_error.to_string(),
            "Deribit routed spot does not support public trades or charts for BTC_USDC.DERIBIT"
        );
        assert_eq!(bars_error.to_string(), trades_error.to_string());
    }

    #[tokio::test]
    async fn test_authenticated_client_rejects_redirects() {
        let client = DeribitRawHttpClient::with_credentials(
            "key".into(),
            "secret".into(),
            None,
            DeribitEnvironment::Testnet,
            3,
            0,
            1,
            1,
            None,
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
    #[case("private/buy", true, false)]
    #[case("private/cancel", true, false)]
    #[case("private/get_account_summaries", false, true)]
    #[case("private/get_positions", false, true)]
    #[case("public/get_instruments", false, false)]
    fn test_method_classification(
        #[case] method: &str,
        #[case] is_order: bool,
        #[case] is_account: bool,
    ) {
        assert_eq!(DeribitRawHttpClient::is_order_method(method), is_order);
        assert_eq!(DeribitRawHttpClient::is_account_method(method), is_account);
    }

    #[rstest]
    #[case(ORDER_BOOK_METHOD, vec![DERIBIT_GLOBAL_RATE_KEY, DERIBIT_TICKER_BOOK_RATE_KEY])]
    #[case(TICKER_METHOD, vec![DERIBIT_GLOBAL_RATE_KEY, DERIBIT_TICKER_BOOK_RATE_KEY])]
    #[case("public/get_instruments", vec![DERIBIT_GLOBAL_RATE_KEY, "deribit:public/get_instruments"])]
    #[case("private/buy", vec![DERIBIT_GLOBAL_RATE_KEY, DERIBIT_ORDER_RATE_KEY, "deribit:private/buy"])]
    #[case("private/get_account_summaries", vec![
        DERIBIT_GLOBAL_RATE_KEY, DERIBIT_ACCOUNT_RATE_KEY, "deribit:private/get_account_summaries"
    ])]
    #[case(TRANSACTION_LOG_METHOD, vec![DERIBIT_GLOBAL_RATE_KEY, "deribit:private/get_transaction_log"])]
    fn test_rate_limit_keys(#[case] method: &str, #[case] expected_keys: Vec<&str>) {
        assert_eq!(DeribitRawHttpClient::rate_limit_keys(method), expected_keys);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn ticker_and_book_share_burst_and_refill_with_global_quota() {
        let client = probe_client(
            "http://127.0.0.1:1/api/v2",
            probe_retry_config(0, 5_000, 5_000),
        );

        let keys = |method| {
            DeribitRawHttpClient::rate_limit_keys(method)
                .iter()
                .map(|key| Ustr::from(key.as_str()))
                .collect::<Vec<_>>()
        };

        let book = keys(ORDER_BOOK_METHOD);
        let ticker = keys(TICKER_METHOD);
        let instruments = keys("public/get_instruments");
        let global = [Ustr::from(DERIBIT_GLOBAL_RATE_KEY); 94];
        let reserve = |keys| client.client.await_rate_limits(Some(keys));

        reserve(&global).await.unwrap();

        let mixed_burst = async {
            tokio::try_join!(
                reserve(&book),
                reserve(&ticker),
                reserve(&book),
                reserve(&ticker),
                reserve(&book),
            )
        };

        assert!(matches!(poll!(pin!(mixed_burst)), Poll::Ready(Ok(_))));
        assert!(poll!(pin!(reserve(&ticker))).is_pending());
        assert!(matches!(
            poll!(pin!(reserve(&instruments))),
            Poll::Ready(Ok(()))
        ));

        tokio::time::advance(Duration::from_millis(49)).await;
        assert!(poll!(pin!(reserve(&instruments))).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(matches!(
            poll!(pin!(reserve(&instruments))),
            Poll::Ready(Ok(()))
        ));

        tokio::time::advance(Duration::from_millis(949)).await;
        assert!(poll!(pin!(reserve(&book))).is_pending());
        tokio::time::advance(Duration::from_millis(1)).await;
        assert!(matches!(poll!(pin!(reserve(&ticker))), Poll::Ready(Ok(()))));
        assert!(poll!(pin!(reserve(&book))).is_pending());
    }

    #[rstest]
    fn test_paginator_empty_page_returns_none() {
        let mut p = TradePaginator::new(100, 200);
        assert!(p.advance(&[], &[], true).is_none());
    }

    #[rstest]
    fn test_paginator_single_page_no_more() {
        let mut p = TradePaginator::new(100, 200);
        let ids = vec!["t1".into(), "t2".into()];
        let ts = vec![150, 160];

        let result = p.advance(&ids, &ts, false);
        assert_eq!(result, Some(vec![0, 1]));
    }

    #[rstest]
    fn test_paginator_dedup_across_pages() {
        let mut p = TradePaginator::new(100, 200);

        // First page: two new trades
        let ids1 = vec!["t1".into(), "t2".into()];
        let ts1 = vec![150, 150];
        let r1 = p.advance(&ids1, &ts1, true);
        assert_eq!(r1, Some(vec![0, 1]));
        assert_eq!(p.cursor, 150);

        // Second page: t2 repeated, t3 new
        let ids2 = vec!["t2".into(), "t3".into()];
        let ts2 = vec![150, 150];
        let r2 = p.advance(&ids2, &ts2, false);
        assert_eq!(r2, Some(vec![1])); // Only t3 is new
    }

    #[rstest]
    fn test_paginator_all_duplicates_advances_past_timestamp() {
        let mut p = TradePaginator::new(100, 200);

        // First page
        let ids = vec!["t1".into(), "t2".into()];
        let ts = vec![150, 150];
        p.advance(&ids, &ts, true);
        assert_eq!(p.cursor, 150);

        // Second page: same trades again (all duplicates)
        let r2 = p.advance(&ids, &ts, true);
        assert_eq!(r2, Some(vec![])); // No new items
        assert_eq!(p.cursor, 151); // Advanced past 150
    }

    #[rstest]
    fn test_paginator_is_exhausted_strict_greater_than() {
        let mut p = TradePaginator::new(100, 150);

        let ids = vec!["t1".into()];
        let ts = vec![150];
        p.advance(&ids, &ts, true);

        // Cursor at end (150) should NOT be exhausted
        assert_eq!(p.cursor, 150);
        assert!(!p.is_exhausted());

        // All duplicates: cursor advances to 151
        p.advance(&ids, &ts, true);
        assert_eq!(p.cursor, 151);
        assert!(p.is_exhausted());
    }

    #[rstest]
    #[case::cache_added(false, false, None)]
    #[case::cache_removed(true, false, None)]
    #[case::different_fill_unresolved(false, true, None)]
    #[case::fee_precision(
        false,
        false,
        Some(Currency::new("EURR", 4, 0, "EURR", CurrencyType::Crypto))
    )]
    #[tokio::test]
    async fn test_fill_history_reconciles_instrument_cache_changes_between_pages(
        #[case] cached_first: bool,
        #[case] different_fill_unresolved: bool,
        #[case] late_currency: Option<Currency>,
    ) {
        let mut instrument = routed_spot_instrument();

        if let (InstrumentAny::CurrencyPair(spot), Some(currency)) =
            (&mut instrument, late_currency)
        {
            assert!(Currency::try_from_str(currency.code.as_str()).is_none());
            spot.id = InstrumentId::from("BTC_EURR.DERIBIT");
            spot.raw_symbol = spot.id.symbol;
            spot.quote_currency = currency;
        }

        let instrument_id = instrument.id();
        let currency = instrument.quote_currency();
        let timestamp = 100;
        let trade = json!({
            "trade_id": "TRADE-REPLAY",
            "order_id": "ORDER-REPLAY",
            "instrument_name": instrument_id.symbol.as_str(),
            "direction": "buy",
            "price": "43210.12",
            "amount": "0.00123456",
            "fee": "0.01234567",
            "fee_currency": currency.code.as_str(),
            "timestamp": timestamp,
            "trade_seq": 2,
            "mark_price": "43210.10",
            "index_price": "43210.20",
            "tick_direction": 0,
            "state": "filled",
        });
        let mut first = vec![trade.clone()];
        if different_fill_unresolved {
            let mut other = trade.clone();
            other["trade_id"] = json!("TRADE-UNRESOLVED");
            other["trade_seq"] = json!(1);
            other["timestamp"] = json!(timestamp - 1);
            first.insert(0, other);
        }

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = DeribitHttpClient::new_with_env(
            Some("test-key".to_owned()),
            Some("test-secret".to_owned()),
            Some(format!("http://{addr}/api/v2")),
            DeribitEnvironment::Testnet,
            1,
            0,
            20,
            20,
            None,
        )
        .unwrap();

        if cached_first {
            client.cache_instruments(std::slice::from_ref(&instrument));
        }

        let route_client = client.clone();
        let route =
            axum::routing::post(move |axum::Json(request): axum::Json<serde_json::Value>| {
                let cursor = request["params"]["start_timestamp"].as_i64().unwrap();
                let result = if cursor == 0 {
                    json!({"has_more": true, "trades": first})
                } else {
                    assert_eq!(cursor, timestamp);

                    if cached_first {
                        route_client.clear_cached_instruments();
                    } else {
                        if let Some(currency) = late_currency {
                            Currency::register(currency, false).unwrap();
                        }
                        route_client.cache_instruments(std::slice::from_ref(&instrument));
                    }
                    json!({"has_more": false, "trades": [trade]})
                };
                async move {
                    axum::Json(json!({"jsonrpc": "2.0", "id": request["id"], "result": result}))
                }
            });
        let app = axum::Router::new().route("/api/v2", route);
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let read = client
            .request_fill_reports_scoped(
                AccountId::from("DERIBIT-001"),
                Some(instrument_id),
                None,
                None,
                None,
                ReconciliationScope::unrestricted(),
            )
            .await;
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        let read = read.unwrap();

        assert_eq!(read.reports.len(), 1);
        let report = &read.reports[0];
        assert_eq!(report.trade_id, TradeId::from("TRADE-REPLAY"));
        assert_eq!(report.venue_order_id, VenueOrderId::from("ORDER-REPLAY"));
        assert_eq!(report.instrument_id, instrument_id);
        assert_eq!(report.last_qty, Quantity::from("0.0012"));
        assert_eq!(report.last_px, Price::from("43210.12"));
        assert_eq!(
            report.commission,
            Money::from_decimal("0.01234567".parse().unwrap(), currency).unwrap(),
        );
        assert_eq!(report.commission.currency.precision, currency.precision);
        assert_eq!(
            read.historical_misses,
            different_fill_unresolved
                .then_some(instrument_id)
                .into_iter()
                .collect::<Vec<_>>()
        );
    }

    fn probe_retry_config(
        max_retries: u32,
        max_elapsed_ms: u64,
        operation_timeout_ms: u64,
    ) -> RetryConfig {
        RetryConfig {
            max_retries,
            initial_delay_ms: 1,
            max_delay_ms: 5,
            backoff_factor: 2.0,
            jitter_ms: 0,
            operation_timeout_ms: Some(operation_timeout_ms),
            immediate_first: false,
            max_elapsed_ms: Some(max_elapsed_ms),
        }
    }

    #[derive(Clone)]
    enum ProbeStep {
        Hang,
        Status {
            code: u16,
            retry_after: Option<&'static str>,
            body: &'static str,
        },
        Json(serde_json::Value),
    }

    struct RetryProbe {
        url: String,
        attempts: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        requests: std::sync::Arc<tokio::sync::Mutex<Vec<serde_json::Value>>>,
        started: std::sync::Arc<tokio::sync::Notify>,
        server: tokio::task::JoinHandle<()>,
    }

    async fn spawn_retry_probe(steps: Vec<ProbeStep>) -> RetryProbe {
        use axum::response::IntoResponse;

        let attempts = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let requests = std::sync::Arc::new(tokio::sync::Mutex::new(Vec::new()));
        let started = std::sync::Arc::new(tokio::sync::Notify::new());
        let attempt_count = std::sync::Arc::clone(&attempts);
        let captured = std::sync::Arc::clone(&requests);
        let arrived = std::sync::Arc::clone(&started);
        let steps = std::sync::Arc::new(steps);

        let route = axum::routing::post(move |axum::Json(body): axum::Json<serde_json::Value>| {
            let attempt_count = std::sync::Arc::clone(&attempt_count);
            let captured = std::sync::Arc::clone(&captured);
            let arrived = std::sync::Arc::clone(&arrived);
            let steps = std::sync::Arc::clone(&steps);

            async move {
                let attempt = attempt_count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                captured.lock().await.push(body);
                arrived.notify_one();
                let step = steps
                    .get(attempt)
                    .unwrap_or_else(|| steps.last().expect("probe script"));

                match step {
                    ProbeStep::Hang => {
                        std::future::pending::<()>().await;
                        axum::http::StatusCode::OK.into_response()
                    }
                    ProbeStep::Status {
                        code,
                        retry_after,
                        body,
                    } => {
                        let mut response =
                            (axum::http::StatusCode::from_u16(*code).unwrap(), *body)
                                .into_response();

                        if let Some(retry_after) = retry_after {
                            response
                                .headers_mut()
                                .insert("Retry-After", retry_after.parse().expect("retry-after"));
                        }

                        response
                    }
                    ProbeStep::Json(value) => axum::Json(value.clone()).into_response(),
                }
            }
        });

        let app = axum::Router::new().route("/api/v2", route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        RetryProbe {
            url: format!("http://{addr}/api/v2"),
            attempts,
            requests,
            started,
            server,
        }
    }

    fn probe_client(url: &str, config: RetryConfig) -> DeribitRawHttpClient {
        DeribitRawHttpClient::assemble(url.to_string(), None, 5, config, None, false).unwrap()
    }

    fn empty_result() -> ProbeStep {
        ProbeStep::Json(json!({"jsonrpc": "2.0", "id": 1, "result": []}))
    }

    fn too_many_requests(retry_after: Option<&'static str>) -> ProbeStep {
        ProbeStep::Status {
            code: 429,
            retry_after,
            body: "busy",
        }
    }

    async fn read_instruments(
        client: &DeribitRawHttpClient,
    ) -> Result<DeribitJsonRpcResponse<Vec<crate::http::models::DeribitInstrument>>, DeribitHttpError>
    {
        client
            .get_instruments(GetInstrumentsParams::new(
                crate::common::enums::DeribitCurrency::BTC,
            ))
            .await
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn read_retries_without_a_backoff_hint_and_keeps_request_params() {
        let probe = spawn_retry_probe(vec![too_many_requests(None), empty_result()]).await;
        let mut config = probe_retry_config(1, 5_000, 5_000);
        config.immediate_first = true;
        let client = probe_client(&probe.url, config);

        let response = with_clock_hold("immediate read retry", read_instruments(&client))
            .await
            .unwrap();
        let requests = probe.requests.lock().await.clone();
        probe.server.abort();

        assert_eq!(response.result.unwrap().len(), 0);
        assert_eq!(probe.attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0]["method"], "public/get_instruments");
        assert_eq!(requests[0]["params"]["currency"], "BTC");
        assert_eq!(requests[1]["method"], requests[0]["method"]);
        assert_eq!(requests[1]["params"], requests[0]["params"]);
    }

    #[rstest]
    #[case::http_429(too_many_requests(Some("1")), 1_000)]
    #[case::non_rpc_json_429(
        ProbeStep::Status {
            code: 429,
            retry_after: Some("1"),
            body: r#"{"error":"rate limited"}"#,
        },
        1_000
    )]
    #[case::empty_rpc_429(
        ProbeStep::Status {
            code: 429,
            retry_after: Some("1"),
            body: r#"{"jsonrpc":"2.0","id":1}"#,
        },
        1_000
    )]
    #[case::longer_header_on_jsonrpc_429(
        ProbeStep::Status {
            code: 429,
            retry_after: Some("2"),
            body: r#"{"jsonrpc":"2.0","id":1,"error":{"code":10028,"message":"too_many_requests","data":{"wait":1}}}"#,
        },
        2_000
    )]
    #[tokio::test(start_paused = true)]
    async fn read_honors_retry_after(#[case] rejected: ProbeStep, #[case] delay_ms: u64) {
        let probe = spawn_retry_probe(vec![rejected, empty_result()]).await;
        let mut config = probe_retry_config(1, delay_ms, 5_000);
        config.immediate_first = true;
        let client = probe_client(&probe.url, config);

        let error = with_clock_hold(
            "read retry at the budget boundary",
            read_instruments(&client),
        )
        .await
        .unwrap_err();
        probe.server.abort();

        assert!(error.is_retryable());
        assert_eq!(error.retry_after(), Some(Duration::from_millis(delay_ms)));
        assert_eq!(probe.attempts.load(Ordering::SeqCst), 1);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn read_waits_for_retry_after_before_starting_the_next_request() {
        static REJECTION_DECODED: tokio::sync::Notify = tokio::sync::Notify::const_new();

        #[derive(Debug)]
        struct RetryProbeResult;

        impl<'de> serde::Deserialize<'de> for RetryProbeResult {
            fn deserialize<D: serde::Deserializer<'de>>(source: D) -> Result<Self, D::Error> {
                if serde::Deserialize::deserialize(source)? {
                    Ok(Self)
                } else {
                    REJECTION_DECODED.notify_one();
                    Err(serde::de::Error::custom("scripted retryable response"))
                }
            }
        }

        let probe = spawn_retry_probe(vec![
            ProbeStep::Status {
                code: 429,
                retry_after: Some("2"),
                body: r#"{"jsonrpc":"2.0","id":1,"result":false}"#,
            },
            ProbeStep::Json(json!({"jsonrpc": "2.0", "id": 2, "result": true})),
        ])
        .await;
        let client = probe_client(&probe.url, probe_retry_config(1, 5_000, 5_000));

        with_clock_hold("retry-after dispatch boundary", async {
            let mut read = pin!(client.send_request::<RetryProbeResult, _>(
                "public/get_instruments",
                GetInstrumentsParams::new(crate::common::enums::DeribitCurrency::BTC),
                false,
            ));
            tokio::select! {
                () = REJECTION_DECODED.notified() => {},
                result = &mut read => panic!("read completed before receiving the scripted rejection: {result:?}"),
            }

            tokio::time::advance(Duration::from_millis(1_999)).await;
            assert!(poll!(&mut read).is_pending());
            assert_eq!(client.request_id.load(Ordering::SeqCst), 2);

            tokio::time::advance(Duration::from_millis(1)).await;
            assert!(read.await.unwrap().result.is_some());
        }).await;

        probe.server.abort();

        assert_eq!(probe.attempts.load(Ordering::SeqCst), 2);
    }

    #[rstest]
    #[tokio::test(start_paused = true)]
    async fn read_stops_when_documented_wait_exceeds_the_budget() {
        let probe = spawn_retry_probe(vec![ProbeStep::Json(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "error": {"code": 10028, "message": "too_many_requests", "data": {"wait": 2}}
        }))])
        .await;
        let client = probe_client(&probe.url, probe_retry_config(3, 40, 5_000));
        let started = tokio::time::Instant::now();

        let error = with_clock_hold("over-budget read rejection", read_instruments(&client))
            .await
            .unwrap_err();
        probe.server.abort();

        assert!(matches!(
            error,
            DeribitHttpError::DeribitError {
                error_code: 10028,
                ..
            }
        ));
        assert_eq!(error.retry_after(), Some(std::time::Duration::from_secs(2)));
        assert_eq!(probe.attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(started.elapsed(), Duration::ZERO);
    }

    #[rstest]
    #[case::retry_exhaustion(false, 2)]
    #[case::cancellation(true, 1)]
    #[tokio::test(start_paused = true)]
    async fn throttled_book_retry_waits_for_shared_quota(
        #[case] cancel: bool,
        #[case] expected_attempts: usize,
    ) {
        // Keep the paused clock from auto-advancing while the loopback peer handles I/O
        let (release_clock, hold_clock) = mpsc::channel();

        let clock_guard =
            tokio::task::spawn_blocking(move || hold_clock.recv_timeout(Duration::from_secs(30)));
        let rejected: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/ws_error.json")).unwrap();
        let mut rejected_retry = rejected.clone();
        rejected_retry["id"] = json!(2);

        let probe = spawn_retry_probe(vec![
            ProbeStep::Json(rejected),
            ProbeStep::Json(rejected_retry),
        ])
        .await;
        let mut config = probe_retry_config(1, 5_000, 5_000);
        config.immediate_first = true;
        let client = probe_client(&probe.url, config);
        let ticker_keys = DeribitRawHttpClient::rate_limit_keys(TICKER_METHOD)
            .iter()
            .map(|key| Ustr::from(key.as_str()))
            .collect::<Vec<_>>();

        for _ in 0..4 {
            client
                .client
                .await_rate_limits(Some(&ticker_keys))
                .await
                .unwrap();
        }

        let params = GetOrderBookParams::new("BTC-PERPETUAL".to_string(), Some(5));
        let mut request = pin!(client.get_order_book(params));

        let retry_started = poll_fn(|context| {
            assert!(request.as_mut().poll(context).is_pending());

            // Each attempt allocates its request ID before transport quota admission
            if client.request_id.load(Ordering::Relaxed) == 3 {
                Poll::Ready(())
            } else {
                Poll::Pending
            }
        });

        tokio::time::timeout(Duration::from_secs(2), retry_started)
            .await
            .expect("retry must reach the quota wait");
        assert_eq!(probe.requests.lock().await.len(), 1);

        if cancel {
            client.cancellation_token().cancel();
        } else {
            tokio::time::advance(Duration::from_millis(1001)).await;
        }

        let error = tokio::time::timeout(Duration::from_secs(2), request)
            .await
            .unwrap()
            .unwrap_err();
        let requests = probe.requests.lock().await;
        probe.server.abort();

        if cancel {
            assert!(matches!(error, DeribitHttpError::Canceled(_)));
        } else {
            assert!(matches!(
                error,
                DeribitHttpError::DeribitError {
                    error_code: 10028,
                    ref message,
                    retry_after: None,
                } if message == "too_many_requests"
            ));
            let reserve = client.client.await_rate_limits(Some(&ticker_keys));
            assert!(poll!(pin!(reserve)).is_pending());
        }

        assert_eq!(requests.len(), expected_attempts);

        for (index, request) in requests.iter().enumerate() {
            assert_eq!(request["id"], index + 1);
            assert_eq!(request["method"], ORDER_BOOK_METHOD);
            assert_eq!(
                request["params"],
                json!({"instrument_name": "BTC-PERPETUAL", "depth": 5})
            );
        }

        release_clock.send(()).unwrap();
        clock_guard.await.unwrap().unwrap();
    }

    #[rstest]
    #[tokio::test]
    async fn cancellation_stops_a_read_before_another_attempt() {
        let probe = spawn_retry_probe(vec![ProbeStep::Hang]).await;
        let client = probe_client(&probe.url, probe_retry_config(3, 5_000, 5_000));
        let token = client.cancellation_token().clone();
        let mut call = tokio::spawn(async move { read_instruments(&client).await });

        let arrived = tokio::time::timeout(std::time::Duration::from_secs(2), async {
            tokio::select! {
                () = probe.started.notified() => Ok(()),
                result = &mut call => Err(result),
            }
        })
        .await
        .expect("request arrival or failure");

        arrived.expect("read finished before the probe saw it");
        token.cancel();

        let error = call.await.unwrap().unwrap_err();
        probe.server.abort();

        assert!(matches!(error, DeribitHttpError::Canceled(_)));
        assert_eq!(probe.attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn per_attempt_timeout_retries_a_read() {
        let probe = spawn_retry_probe(vec![ProbeStep::Hang, empty_result()]).await;
        let client = probe_client(&probe.url, probe_retry_config(1, 5_000, 80));

        let response = read_instruments(&client).await.unwrap();
        probe.server.abort();

        assert!(response.result.is_some());
        assert_eq!(probe.attempts.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[rstest]
    #[tokio::test]
    async fn elapsed_budget_is_not_a_network_error() {
        let probe = spawn_retry_probe(vec![too_many_requests(None)]).await;
        let mut config = probe_retry_config(4, 30, 5_000);
        config.initial_delay_ms = 100;
        config.max_delay_ms = 100;
        let client = probe_client(&probe.url, config);

        let error = read_instruments(&client).await.unwrap_err();
        probe.server.abort();

        assert!(matches!(error, DeribitHttpError::RetryBudgetExceeded(_)));
        assert_eq!(probe.attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[rstest]
    #[tokio::test]
    async fn order_method_is_not_retried_after_a_retryable_status() {
        let probe = spawn_retry_probe(vec![too_many_requests(None)]).await;
        let client = probe_client(&probe.url, probe_retry_config(3, 5_000, 5_000));

        let error = client
            .send_request::<serde_json::Value, _>("private/buy", json!({}), false)
            .await
            .unwrap_err();
        probe.server.abort();

        assert!(error.is_retryable());
        assert_eq!(probe.attempts.load(std::sync::atomic::Ordering::SeqCst), 1);
    }
}
