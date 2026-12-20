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

//! Raw and domain HTTP clients for Lighter REST endpoints.

use std::{collections::HashMap, ops::RangeInclusive, sync::Arc, time::Duration};

use ahash::AHashSet;
use anyhow::Context;
use jiff::Timestamp;
use nautilus_core::{
    AtomicTime, UnixNanos, hex, string::secret::SecretString, time::get_atomic_clock_realtime,
};
use nautilus_model::{
    data::{Bar, BarType, FundingRateUpdate, OrderBookDeltas, TradeTick},
    identifiers::{InstrumentId, TradeId},
    instruments::{Instrument, InstrumentAny},
};
use nautilus_network::{
    http::{
        HttpClient, HttpRedirectPolicy, HttpResponse, Method, create_standard_nautilus_headers,
        parse_retry_after,
    },
    ratelimiter::quota::Quota,
    retry::{RetryManager, create_http_retry_manager},
};
use rust_decimal::Decimal;
use serde::{Serialize, de::DeserializeOwned};
use url::form_urlencoded;
use zeroize::Zeroizing;

use crate::{
    common::{
        credential::Credential,
        enums::{
            LighterCandleResolution, LighterEnvironment, LighterFundingResolution,
            LighterMarketStatus, LighterTradeType,
        },
        rate_limit::{
            LIGHTER_REST_BUCKET, LIGHTER_REST_QUOTA, LighterTxRateLimiter, await_tx_quota,
        },
        symbol::{MarketRegistry, format_instrument_id_with_venue},
        urls::lighter_http_base_url,
    },
    config::LighterBinaryOptionsConfig,
    http::{
        error::{
            LighterHttpError, LighterHttpResult, create_lighter_http_timeout_error,
            should_retry_lighter_http_error,
        },
        models::{
            LighterAccountDetail, LighterAccountsResponse, LighterApiKeys, LighterCandle,
            LighterCandles, LighterEvent, LighterEvents, LighterFunding, LighterFundings,
            LighterMakerOnlyApiKeys, LighterNextNonce, LighterOrderBook, LighterOrderBookDetails,
            LighterOrderBookOrders, LighterOrderBooks, LighterOrders, LighterResultCode,
            LighterSendTxBatchRequest, LighterSendTxBatchResponse, LighterSendTxRequest,
            LighterSendTxResponse, LighterTrade, LighterTrades, LighterTx,
        },
        parse::{
            BinaryOptionBookLifecycle, parse_binary_option_events_with_lifecycle, parse_candle_bar,
            parse_funding_rate_update, parse_order_book_details_instruments_with_status,
            parse_order_book_snapshot, parse_trade_tick, register_order_books,
        },
        query::{
            LighterAccountActiveOrdersQuery, LighterAccountInactiveOrdersQuery,
            LighterAccountLookup, LighterAccountOrdersQuery, LighterAccountQuery,
            LighterCandlesQuery, LighterEventsQuery, LighterFundingsQuery,
            LighterMakerOnlyApiKeysQuery, LighterNextNonceQuery, LighterOrderBookDetailsQuery,
            LighterOrderBookOrdersQuery, LighterOrderBooksQuery, LighterRecentTradesQuery,
            LighterSortDirection, LighterTradeQueryType, LighterTradeSortBy, LighterTradesQuery,
            LighterTxLookup, LighterTxQuery, validate_client_order_indexes,
        },
    },
};

const API_V1: &str = "/api/v1";
const ENDPOINT_ACCOUNT: &str = "/api/v1/account";
const ENDPOINT_ACCOUNT_ACTIVE_ORDERS: &str = "/api/v1/accountActiveOrders";
const ENDPOINT_ACCOUNT_INACTIVE_ORDERS: &str = "/api/v1/accountInactiveOrders";
const ENDPOINT_ACCOUNT_ORDERS: &str = "/api/v1/accountOrders";
const ENDPOINT_API_KEYS: &str = "/api/v1/apikeys";
const ENDPOINT_CANDLES: &str = "/api/v1/candles";
const ENDPOINT_EVENTS: &str = "/api/v1/events";
const ENDPOINT_FUNDINGS: &str = "/api/v1/fundings";
const ENDPOINT_MAKER_ONLY_API_KEYS: &str = "/api/v1/getMakerOnlyApiKeys";
const ENDPOINT_NEXT_NONCE: &str = "/api/v1/nextNonce";
const ENDPOINT_ORDER_BOOK_DETAILS: &str = "/api/v1/orderBookDetails";
const ENDPOINT_ORDER_BOOK_ORDERS: &str = "/api/v1/orderBookOrders";
const ENDPOINT_ORDER_BOOKS: &str = "/api/v1/orderBooks";
const ENDPOINT_RECENT_TRADES: &str = "/api/v1/recentTrades";
const ENDPOINT_REFERRAL_USE: &str = "/api/v1/referral/use";
const ENDPOINT_SEND_TX: &str = "/api/v1/sendTx";
const ENDPOINT_SEND_TX_BATCH: &str = "/api/v1/sendTxBatch";
const ENDPOINT_TRADES: &str = "/api/v1/trades";
const ENDPOINT_TX: &str = "/api/v1/tx";
const HEADER_AUTHORIZATION: &str = "authorization";
const HEADER_RETRY_AFTER: &str = "retry-after";
const MULTIPART_BOUNDARY: &str = "nautilus-lighter-form-boundary";

/// Maximum page size accepted by Lighter REST list endpoints (`/api/v1/trades`,
/// `/api/v1/accountInactiveOrders`). Values above this trigger `20001 invalid
/// param` from the venue, so reconciliation paginates at this cap and follows
/// `next_cursor` until the response is empty.
pub const LIGHTER_REST_PAGE_SIZE: u16 = 100;
pub const LIGHTER_CANDLES_MAX_LIMIT: u16 = 500;

/// Maximum rows returned per `/api/v1/fundings` call (the venue per-call cap).
pub const LIGHTER_FUNDINGS_MAX_LIMIT: u16 = 100;

/// Maximum events returned per `/api/v1/events` call.
pub const LIGHTER_EVENTS_MAX_LIMIT: u16 = 100;

/// Maximum `event_ids` or `market_ids` accepted per `/api/v1/events` call.
pub const LIGHTER_EVENTS_MAX_IDS: usize = 50;

const DEFAULT_BARS_LIMIT: usize = LIGHTER_CANDLES_MAX_LIMIT as usize;
const DEFAULT_FUNDING_RATES_LIMIT: usize = 100;
const MAX_BAR_REQUEST_PAGES: usize = 500;
const MAX_FUNDING_REQUEST_PAGES: usize = 500;
const MAX_EVENTS_REQUEST_PAGES: usize = 500;
const MAX_TRADES_REQUEST_PAGES: usize = 500;

trait LighterResponseCheck {
    fn response_code(&self) -> i32;

    fn response_message(&self) -> Option<&str>;
}

macro_rules! impl_lighter_response_check {
    ($($ty:ty),+ $(,)?) => {
        $(
            impl LighterResponseCheck for $ty {
                fn response_code(&self) -> i32 {
                    self.code
                }

                fn response_message(&self) -> Option<&str> {
                    self.message.as_deref()
                }
            }
        )+
    };
}

impl_lighter_response_check!(
    LighterAccountsResponse,
    LighterApiKeys,
    LighterCandles,
    LighterEvents,
    LighterFundings,
    LighterMakerOnlyApiKeys,
    LighterNextNonce,
    LighterOrderBookDetails,
    LighterOrderBookOrders,
    LighterOrderBooks,
    LighterOrders,
    LighterResultCode,
    LighterSendTxBatchResponse,
    LighterSendTxResponse,
    LighterTrades,
    LighterTx,
);

/// Raw HTTP client for Lighter REST API operations.
///
/// This client owns the transport, base URL, default headers, and rate limit. Methods map directly
/// to venue endpoints and return venue response models without converting to Nautilus domain types.
#[derive(Clone, Debug)]
pub struct LighterRawHttpClient {
    base_url: String,
    environment: LighterEnvironment,
    client: HttpClient,
    retry_manager: RetryManager<LighterHttpError>,
    tx_rate_limiter: Option<Arc<LighterTxRateLimiter>>,
}

impl Default for LighterRawHttpClient {
    fn default() -> Self {
        Self::new(LighterEnvironment::Mainnet, None, 60, None)
            .expect("failed to create default Lighter raw HTTP client")
    }
}

impl LighterRawHttpClient {
    /// Creates a new [`LighterRawHttpClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be created.
    pub fn new(
        environment: LighterEnvironment,
        base_url: Option<String>,
        timeout_secs: u64,
        proxy_url: Option<String>,
    ) -> LighterHttpResult<Self> {
        Self::new_with_quotas(
            environment,
            base_url,
            timeout_secs,
            proxy_url,
            *LIGHTER_REST_QUOTA,
            None,
        )
    }

    /// Creates a new [`LighterRawHttpClient`] with an explicit read quota and an
    /// optional shared transaction limiter.
    ///
    /// `default_quota` governs the REST read bucket ([`LIGHTER_REST_BUCKET`]),
    /// resolved from the client's configured `rest_quota_per_min` (detected tier
    /// only logs hints). `tx_rate_limiter` paces `sendTx` / `sendTxBatch`; the
    /// execution client shares one limiter across this and the WebSocket
    /// `sendTx` path so their combined rate honors the single venue tx bucket.
    /// The data client passes `None` (it sends no transactions).
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be created.
    pub fn new_with_quotas(
        environment: LighterEnvironment,
        base_url: Option<String>,
        timeout_secs: u64,
        proxy_url: Option<String>,
        default_quota: Quota,
        tx_rate_limiter: Option<Arc<LighterTxRateLimiter>>,
    ) -> LighterHttpResult<Self> {
        let base_url = base_url
            .unwrap_or_else(|| lighter_http_base_url(environment).to_string())
            .trim_end_matches('/')
            .to_string();

        Ok(Self {
            base_url,
            environment,
            client: HttpClient::builder()
                .redirect_policy(HttpRedirectPolicy::Reject)
                .header_keys(vec![HEADER_RETRY_AFTER.to_string()])
                .headers(Self::default_headers())
                .default_quota(default_quota)
                .timeout_secs(timeout_secs)
                .maybe_proxy_url(proxy_url)
                .build()?,
            retry_manager: create_http_retry_manager(),
            tx_rate_limiter,
        })
    }

    /// Returns the configured REST base URL.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.base_url.as_str()
    }

    /// Returns the configured Lighter environment.
    #[must_use]
    pub const fn environment(&self) -> LighterEnvironment {
        self.environment
    }

    /// Overrides the REST base URL. Intended for mock-server tests.
    pub fn set_base_url(&mut self, base_url: &str) {
        self.base_url = base_url.trim_end_matches('/').to_string();
    }

    /// Overrides the retry manager. Intended for mock-server tests that need
    /// shorter backoff than [`create_http_retry_manager`] produces.
    pub fn set_retry_manager(&mut self, retry_manager: RetryManager<LighterHttpError>) {
        self.retry_manager = retry_manager;
    }

    /// Fetches a page of binary options event and book metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_events(&self, query: &LighterEventsQuery) -> LighterHttpResult<LighterEvents> {
        self.send_get_request(ENDPOINT_EVENTS, Some(query)).await
    }

    /// Calls `GET /api/v1/orderBooks`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_order_books(
        &self,
        query: &LighterOrderBooksQuery,
    ) -> LighterHttpResult<LighterOrderBooks> {
        self.send_get_request(ENDPOINT_ORDER_BOOKS, Some(query))
            .await
    }

    /// Calls `GET /api/v1/orderBookDetails`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_order_book_details(
        &self,
        query: &LighterOrderBookDetailsQuery,
    ) -> LighterHttpResult<LighterOrderBookDetails> {
        self.send_get_request(ENDPOINT_ORDER_BOOK_DETAILS, Some(query))
            .await
    }

    /// Calls `GET /api/v1/orderBookOrders`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_order_book_orders(
        &self,
        query: &LighterOrderBookOrdersQuery,
    ) -> LighterHttpResult<LighterOrderBookOrders> {
        self.send_get_request(ENDPOINT_ORDER_BOOK_ORDERS, Some(query))
            .await
    }

    /// Calls `GET /api/v1/recentTrades`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_recent_trades(
        &self,
        query: &LighterRecentTradesQuery,
    ) -> LighterHttpResult<LighterTrades> {
        self.send_get_request(ENDPOINT_RECENT_TRADES, Some(query))
            .await
    }

    /// Calls `GET /api/v1/trades`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_trades(&self, query: &LighterTradesQuery) -> LighterHttpResult<LighterTrades> {
        let headers = authorization_headers(query.authorization.as_ref(), query.auth.as_ref());
        self.send_get_request_with_headers(ENDPOINT_TRADES, Some(query), headers)
            .await
    }

    /// Calls `GET /api/v1/candles`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_candles(
        &self,
        query: &LighterCandlesQuery,
    ) -> LighterHttpResult<LighterCandles> {
        self.send_get_request(ENDPOINT_CANDLES, Some(query)).await
    }

    /// Calls `GET /api/v1/fundings`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_fundings(
        &self,
        query: &LighterFundingsQuery,
    ) -> LighterHttpResult<LighterFundings> {
        self.send_get_request(ENDPOINT_FUNDINGS, Some(query)).await
    }

    /// Calls `GET /api/v1/account`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_account(
        &self,
        query: &LighterAccountQuery,
    ) -> LighterHttpResult<LighterAccountsResponse> {
        self.send_get_request(ENDPOINT_ACCOUNT, Some(query)).await
    }

    /// Calls `GET /api/v1/accountActiveOrders`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_account_active_orders(
        &self,
        query: &LighterAccountActiveOrdersQuery,
    ) -> LighterHttpResult<LighterOrders> {
        let headers = authorization_headers(query.authorization.as_ref(), query.auth.as_ref());
        self.send_get_request_with_headers(ENDPOINT_ACCOUNT_ACTIVE_ORDERS, Some(query), headers)
            .await
    }

    /// Calls `GET /api/v1/accountInactiveOrders`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_account_inactive_orders(
        &self,
        query: &LighterAccountInactiveOrdersQuery,
    ) -> LighterHttpResult<LighterOrders> {
        let headers = authorization_headers(query.authorization.as_ref(), query.auth.as_ref());
        self.send_get_request_with_headers(ENDPOINT_ACCOUNT_INACTIVE_ORDERS, Some(query), headers)
            .await
    }

    /// Calls `GET /api/v1/accountOrders`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_account_orders(
        &self,
        query: &LighterAccountOrdersQuery,
    ) -> LighterHttpResult<LighterOrders> {
        validate_client_order_indexes(&query.client_order_indexes)
            .map_err(LighterHttpError::Parse)?;
        let headers = authorization_headers(query.authorization.as_ref(), query.auth.as_ref());
        self.send_get_request_with_headers(ENDPOINT_ACCOUNT_ORDERS, Some(query), headers)
            .await
    }

    async fn get_api_keys(
        &self,
        account_index: i64,
        api_key_index: u8,
    ) -> LighterHttpResult<LighterApiKeys> {
        let params = LighterApiKeysParams {
            account_index,
            api_key_index,
        };

        self.send_get_request(ENDPOINT_API_KEYS, Some(&params))
            .await
    }

    /// Calls `GET /api/v1/nextNonce`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_next_nonce(
        &self,
        query: &LighterNextNonceQuery,
    ) -> LighterHttpResult<LighterNextNonce> {
        self.send_get_request(ENDPOINT_NEXT_NONCE, Some(query))
            .await
    }

    /// Calls `GET /api/v1/tx`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_tx(&self, query: &LighterTxQuery) -> LighterHttpResult<LighterTx> {
        self.send_get_request(ENDPOINT_TX, Some(query)).await
    }

    /// Calls `GET /api/v1/getMakerOnlyApiKeys`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_maker_only_api_keys(
        &self,
        query: &LighterMakerOnlyApiKeysQuery,
    ) -> LighterHttpResult<LighterMakerOnlyApiKeys> {
        let params = LighterMakerOnlyApiKeysParams {
            account_index: query.account_index,
        };

        let headers = authorization_headers(query.authorization.as_ref(), query.auth.as_ref());
        self.send_get_request_with_headers(ENDPOINT_MAKER_ONLY_API_KEYS, Some(&params), headers)
            .await
    }

    /// Calls `POST /api/v1/referral/use`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn use_referral(
        &self,
        l1_address: &str,
        referral_code: &str,
        auth_token: &str,
    ) -> LighterHttpResult<LighterResultCode> {
        let fields = [("l1_address", l1_address), ("referral_code", referral_code)];
        self.send_post_urlencoded(ENDPOINT_REFERRAL_USE, &fields, auth_token)
            .await
    }

    /// Calls `POST /api/v1/sendTx`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn send_tx(
        &self,
        request: &LighterSendTxRequest,
    ) -> LighterHttpResult<LighterSendTxResponse> {
        let fields = request.form_fields();
        self.send_post_form(ENDPOINT_SEND_TX, &fields).await
    }

    /// Calls `POST /api/v1/sendTxBatch`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn send_tx_batch(
        &self,
        request: &LighterSendTxBatchRequest,
    ) -> LighterHttpResult<LighterSendTxBatchResponse> {
        let fields = request.form_fields();
        self.send_post_form(ENDPOINT_SEND_TX_BATCH, &fields).await
    }

    async fn send_get_request<T, P>(
        &self,
        endpoint: &str,
        params: Option<&P>,
    ) -> LighterHttpResult<T>
    where
        T: DeserializeOwned + LighterResponseCheck,
        P: Serialize,
    {
        self.send_get_request_with_headers(endpoint, params, None)
            .await
    }

    async fn send_get_request_with_headers<T, P>(
        &self,
        endpoint: &str,
        params: Option<&P>,
        headers: Option<HashMap<String, String>>,
    ) -> LighterHttpResult<T>
    where
        T: DeserializeOwned + LighterResponseCheck,
        P: Serialize,
    {
        let url = self.url(endpoint);
        let rate_limit_keys = Self::rate_limit_keys(endpoint);
        self.retry_manager
            .invocation(
                endpoint,
                || {
                    let url = url.clone();
                    let rate_limit_keys = rate_limit_keys.clone();
                    let headers = headers.clone();

                    async move {
                        let response = self
                            .client
                            .request_with_params(
                                Method::GET,
                                url,
                                params,
                                headers,
                                None,
                                None,
                                Some(rate_limit_keys),
                            )
                            .await?;
                        Self::parse_response(&response)
                    }
                },
                should_retry_lighter_http_error,
                |e| create_lighter_http_timeout_error(e.to_string()),
            )
            .retry_delay(&LighterHttpError::retry_after)
            .execute()
            .await
    }

    // Single-shot: sendTx / sendTxBatch carry a signed nonce; transport-layer
    // retry could double-submit if the original landed and only the ack was lost.
    async fn send_post_form<T>(
        &self,
        endpoint: &str,
        fields: &[(&str, String)],
    ) -> LighterHttpResult<T>
    where
        T: DeserializeOwned + LighterResponseCheck,
    {
        // send_post_form only carries sendTx / sendTxBatch. With a shared tx
        // limiter (execution client) pace on it and pass no REST keys, so the
        // read quota does not also cap transactions. Without one (e.g. the
        // integrator-revoke utility) fall back to the internal REST limiter so
        // the request is still bounded rather than unthrottled.
        let rate_keys = match &self.tx_rate_limiter {
            Some(limiter) => {
                await_tx_quota(limiter).await;
                None
            }
            None => Some(Self::rate_limit_keys(endpoint)),
        };

        let response = self
            .client
            .request(
                Method::POST,
                self.url(endpoint),
                None,
                Some(multipart_headers()),
                Some(multipart_form_bytes(fields)),
                None,
                rate_keys,
            )
            .await?;

        Self::parse_response(&response)
    }

    // Single-shot because referral use changes account-level state and the API
    // does not document idempotency for a response lost after submission.
    async fn send_post_urlencoded<T>(
        &self,
        endpoint: &str,
        fields: &[(&str, &str)],
        auth_token: &str,
    ) -> LighterHttpResult<T>
    where
        T: DeserializeOwned + LighterResponseCheck,
    {
        let mut serializer = form_urlencoded::Serializer::new(String::new());
        serializer.extend_pairs(fields.iter().copied());
        let body = serializer.finish().into_bytes();

        let headers = HashMap::from([
            ("Accept".to_string(), "application/json".to_string()),
            (
                "Content-Type".to_string(),
                "application/x-www-form-urlencoded".to_string(),
            ),
            (HEADER_AUTHORIZATION.to_string(), auth_token.to_string()),
        ]);

        let response = self
            .client
            .request(
                Method::POST,
                self.url(endpoint),
                None,
                Some(headers),
                Some(body),
                None,
                Some(Self::rate_limit_keys(endpoint)),
            )
            .await?;

        Self::parse_response(&response)
    }

    fn parse_response<T>(response: &HttpResponse) -> LighterHttpResult<T>
    where
        T: DeserializeOwned + LighterResponseCheck,
    {
        let retry_after = response.headers.get(HEADER_RETRY_AFTER).and_then(|value| {
            let now = get_atomic_clock_realtime().get_time_ns().to_datetime_utc();
            parse_retry_after(value, now)
        });

        if !response.status.is_success() {
            let status = response.status.as_u16();
            let body = String::from_utf8_lossy(&response.body).to_string();

            // Status-first: a `{code,message}` body must not override the
            // retry decision for 5xx / 429.
            if status >= 500 {
                return Err(LighterHttpError::Http {
                    status,
                    body,
                    retry_after,
                });
            }

            // HTTP 405 is a Lighter rate-limit status like 429 per the docs, not a method error
            if status == 429 || status == 405 {
                return Err(LighterHttpError::RateLimit {
                    message: body,
                    retry_after,
                });
            }

            if let Ok(result) = serde_json::from_slice::<LighterResultCode>(&response.body)
                && result.code != 200
            {
                Self::result_code_error(
                    result.code,
                    result.message.as_deref(),
                    "HTTP error",
                    retry_after,
                )?;
            }

            return Err(LighterHttpError::Http {
                status,
                body,
                retry_after,
            });
        }

        let payload: T = match serde_json::from_slice(&response.body) {
            Ok(payload) => payload,
            Err(payload_error) => {
                if let Ok(result) = serde_json::from_slice::<LighterResultCode>(&response.body) {
                    Self::check_response(&result, retry_after)?;
                }

                return Err(payload_error.into());
            }
        };

        Self::check_response(&payload, retry_after)?;
        Ok(payload)
    }

    fn check_response<T: LighterResponseCheck>(
        payload: &T,
        retry_after: Option<Duration>,
    ) -> LighterHttpResult<()> {
        Self::result_code_error(
            payload.response_code(),
            payload.response_message(),
            "Lighter request failed",
            retry_after,
        )
    }

    fn result_code_error(
        code: i32,
        message: Option<&str>,
        default_message: &str,
        retry_after: Option<Duration>,
    ) -> LighterHttpResult<()> {
        match code {
            200 => Ok(()),
            405 | 429 => Err(LighterHttpError::RateLimit {
                message: message.unwrap_or("Lighter rate limit exceeded").to_string(),
                retry_after,
            }),
            code => Err(venue_error(code, message, default_message)),
        }
    }

    fn url(&self, endpoint: &str) -> String {
        format!("{}{}", self.base_url, endpoint)
    }

    fn rate_limit_keys(endpoint: &str) -> Vec<String> {
        let route = endpoint.strip_prefix(API_V1).unwrap_or(endpoint);
        vec![
            LIGHTER_REST_BUCKET.to_string(),
            format!("lighter:{}", route.trim_start_matches('/')),
        ]
    }

    fn default_headers() -> HashMap<String, String> {
        create_standard_nautilus_headers().into_iter().collect()
    }
}

#[derive(Serialize)]
struct LighterApiKeysParams {
    account_index: i64,
    api_key_index: u8,
}

#[derive(Serialize)]
struct LighterMakerOnlyApiKeysParams {
    account_index: i64,
}

fn authorization_headers(
    authorization: Option<&SecretString>,
    auth: Option<&SecretString>,
) -> Option<HashMap<String, String>> {
    authorization.or(auth).map(|token| {
        HashMap::from([(
            HEADER_AUTHORIZATION.to_string(),
            token.expose_secret().to_owned(),
        )])
    })
}

fn multipart_headers() -> HashMap<String, String> {
    HashMap::from([
        ("Accept".to_string(), "application/json".to_string()),
        (
            "Content-Type".to_string(),
            format!("multipart/form-data; boundary={MULTIPART_BOUNDARY}"),
        ),
    ])
}

fn multipart_form_bytes(fields: &[(&str, String)]) -> Vec<u8> {
    let mut body = String::new();
    for (name, value) in fields {
        body.push_str("--");
        body.push_str(MULTIPART_BOUNDARY);
        body.push_str("\r\nContent-Disposition: form-data; name=\"");
        body.push_str(name);
        body.push_str("\"\r\n\r\n");
        body.push_str(value);
        body.push_str("\r\n");
    }

    body.push_str("--");
    body.push_str(MULTIPART_BOUNDARY);
    body.push_str("--\r\n");
    body.into_bytes()
}

/// Domain HTTP client for Lighter REST operations.
///
/// This client wraps [`LighterRawHttpClient`] and converts selected endpoint responses into
/// Nautilus domain data. Order-book discovery populates the shared [`MarketRegistry`].
#[derive(Clone, Debug)]
pub struct LighterHttpClient {
    pub(crate) inner: Arc<LighterRawHttpClient>,
    market_registry: Arc<MarketRegistry>,
    clock: &'static AtomicTime,
}

impl Default for LighterHttpClient {
    fn default() -> Self {
        Self::new(LighterEnvironment::Mainnet, None, 60, None)
            .expect("failed to create default Lighter HTTP client")
    }
}

impl LighterHttpClient {
    /// Creates a new [`LighterHttpClient`].
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying raw HTTP client cannot be created.
    pub fn new(
        environment: LighterEnvironment,
        base_url: Option<String>,
        timeout_secs: u64,
        proxy_url: Option<String>,
    ) -> LighterHttpResult<Self> {
        let raw_client = LighterRawHttpClient::new(environment, base_url, timeout_secs, proxy_url)?;
        Ok(Self::from_raw(raw_client))
    }

    /// Wraps an existing raw HTTP client.
    #[must_use]
    pub fn from_raw(raw_client: LighterRawHttpClient) -> Self {
        Self::from_raw_with_registry(raw_client, Arc::new(MarketRegistry::new()))
    }

    /// Wraps an existing raw HTTP client and shared market registry.
    #[must_use]
    pub fn from_raw_with_registry(
        raw_client: LighterRawHttpClient,
        market_registry: Arc<MarketRegistry>,
    ) -> Self {
        Self {
            inner: Arc::new(raw_client),
            market_registry,
            clock: get_atomic_clock_realtime(),
        }
    }

    /// Returns the configured REST base URL.
    #[must_use]
    pub fn base_url(&self) -> &str {
        self.inner.base_url()
    }

    /// Returns the configured Lighter environment.
    #[must_use]
    pub fn environment(&self) -> LighterEnvironment {
        self.inner.environment()
    }

    /// Returns the shared market registry used by this client.
    #[must_use]
    pub fn market_registry(&self) -> Arc<MarketRegistry> {
        self.market_registry.clone()
    }

    /// Overrides the REST base URL. Intended for mock-server tests.
    ///
    /// # Panics
    ///
    /// Panics if the raw client is shared by another [`Arc`].
    pub fn set_base_url(&mut self, base_url: &str) {
        Arc::get_mut(&mut self.inner)
            .expect("cannot override URL: raw client is shared")
            .set_base_url(base_url);
    }

    /// Fetches a page of binary options event and book metadata.
    ///
    /// Returns venue models directly without registering the books.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_events(&self, query: &LighterEventsQuery) -> LighterHttpResult<LighterEvents> {
        self.inner.get_events(query).await
    }

    /// Fetches binary options events matching `query` by following cursor pagination from
    /// `query.cursor` (when set) and chunking `event_ids` or `market_ids` in batches of
    /// [`LIGHTER_EVENTS_MAX_IDS`].
    ///
    /// Keeps the first payload seen per `event_id`, stops a chunk early once every requested ID
    /// has been observed, and returns accumulated events if a pagination cursor repeats.
    ///
    /// # Errors
    ///
    /// Returns an error if both `event_ids` and `market_ids` are non-empty, pagination exceeds
    /// the page cap, or a request fails.
    pub async fn request_events(
        &self,
        query: &LighterEventsQuery,
    ) -> LighterHttpResult<Vec<LighterEvent>> {
        if !query.event_ids.is_empty() && !query.market_ids.is_empty() {
            return Err(LighterHttpError::Parse(
                "Lighter events query event_ids and market_ids are mutually exclusive".to_string(),
            ));
        }

        let mut events = Vec::new();
        let mut seen_event_ids = AHashSet::new();

        if !query.event_ids.is_empty() {
            for chunk in query.event_ids.chunks(LIGHTER_EVENTS_MAX_IDS) {
                let mut chunk_query = query.clone();
                chunk_query.event_ids = chunk.to_vec();
                self.paginate_events_query(&chunk_query, &mut events, &mut seen_event_ids)
                    .await?;
            }

            return Ok(events);
        }

        if !query.market_ids.is_empty() {
            for chunk in query.market_ids.chunks(LIGHTER_EVENTS_MAX_IDS) {
                let mut chunk_query = query.clone();
                chunk_query.market_ids = chunk.to_vec();
                self.paginate_events_query(&chunk_query, &mut events, &mut seen_event_ids)
                    .await?;
            }

            return Ok(events);
        }

        self.paginate_events_query(query, &mut events, &mut seen_event_ids)
            .await?;
        Ok(events)
    }

    /// Requests eligible binary option instruments matching `config` and registers them.
    ///
    /// # Errors
    ///
    /// Returns an error if `config` is invalid or the events requests fail.
    pub async fn request_binary_option_instruments(
        &self,
        config: &LighterBinaryOptionsConfig,
    ) -> LighterHttpResult<Vec<InstrumentAny>> {
        self.request_binary_option_instruments_with_status(config)
            .await
            .map(|items| {
                items
                    .into_iter()
                    .map(|(instrument, _)| instrument)
                    .collect()
            })
    }

    /// Requests eligible binary option instruments and statuses matching `config` and registers them.
    ///
    /// # Errors
    ///
    /// Returns an error if `config` is invalid or the events requests fail.
    pub async fn request_binary_option_instruments_with_status(
        &self,
        config: &LighterBinaryOptionsConfig,
    ) -> LighterHttpResult<Vec<(InstrumentAny, LighterMarketStatus)>> {
        let events = self.fetch_binary_option_events(config).await?;
        self.parse_binary_option_events(&events, Some(config), true)
    }

    /// Recovers eligible binary option instruments (including inactive or settled markets) by
    /// their Lighter `market_id`s and registers them.
    ///
    /// # Errors
    ///
    /// Returns an error if any `market_id` is non-positive or the events requests fail.
    pub async fn request_binary_option_instruments_by_market_ids(
        &self,
        market_ids: &[i64],
    ) -> LighterHttpResult<Vec<(InstrumentAny, LighterMarketStatus)>> {
        for &market_id in market_ids {
            if market_id <= 0 {
                return Err(LighterHttpError::Parse(format!(
                    "Lighter binary option market_id must be positive, was {market_id}",
                )));
            }
        }

        let Some(recovery_config) = LighterBinaryOptionsConfig::for_recovery_market_ids(market_ids)
        else {
            return Ok(Vec::new());
        };

        let events = self.fetch_binary_option_events(&recovery_config).await?;
        self.parse_binary_option_events(&events, Some(&recovery_config), true)
    }

    pub(crate) async fn fetch_binary_option_events(
        &self,
        config: &LighterBinaryOptionsConfig,
    ) -> LighterHttpResult<Vec<LighterEvent>> {
        config.validate()?;

        let query = LighterEventsQuery {
            tag: config.tag.as_deref().map(|t| t.trim().to_string()),
            active: config.active,
            event_ids: config.event_ids.iter().map(|&id| id as i64).collect(),
            market_ids: config.market_ids.iter().map(|&id| id as i64).collect(),
            creator_account_index: config.creator_account_index.map(|v| v as i64),
            event_kind: config.event_kind,
            limit: Some(LIGHTER_EVENTS_MAX_LIMIT),
            ..Default::default()
        };

        self.request_events(&query).await
    }

    pub(crate) fn parse_binary_option_events(
        &self,
        events: &[LighterEvent],
        config: Option<&LighterBinaryOptionsConfig>,
        apply: bool,
    ) -> LighterHttpResult<Vec<(InstrumentAny, LighterMarketStatus)>> {
        self.parse_binary_option_events_with_lifecycle(events, config, apply)
            .map(|items| {
                items
                    .into_iter()
                    .map(|(instrument, lifecycle)| (instrument, lifecycle.status))
                    .collect()
            })
    }

    pub(crate) fn parse_binary_option_events_with_lifecycle(
        &self,
        events: &[LighterEvent],
        config: Option<&LighterBinaryOptionsConfig>,
        apply: bool,
    ) -> LighterHttpResult<Vec<(InstrumentAny, BinaryOptionBookLifecycle)>> {
        self.parse_binary_option_events_with_lifecycle_at(
            events,
            config,
            apply,
            self.generate_ts_init(),
        )
    }

    pub(crate) fn parse_binary_option_events_with_lifecycle_at(
        &self,
        events: &[LighterEvent],
        config: Option<&LighterBinaryOptionsConfig>,
        apply: bool,
        ts_init: UnixNanos,
    ) -> LighterHttpResult<Vec<(InstrumentAny, BinaryOptionBookLifecycle)>> {
        let detached;

        let registry = if apply {
            self.market_registry.as_ref()
        } else {
            detached = MarketRegistry::new_with_venue_and_settlement_currency(
                self.market_registry.venue(),
                self.market_registry.settlement_currency(),
            );
            &detached
        };

        parse_binary_option_events_with_lifecycle(registry, events, config, ts_init)
            .map_err(LighterHttpError::from)
    }

    async fn paginate_events_query(
        &self,
        base_query: &LighterEventsQuery,
        events: &mut Vec<LighterEvent>,
        seen_event_ids: &mut AHashSet<i64>,
    ) -> LighterHttpResult<()> {
        let mut cursor = base_query.cursor;
        let mut seen_cursors = AHashSet::new();
        if let Some(initial) = cursor {
            seen_cursors.insert(initial);
        }

        let mut target = EventsPaginationTarget::from_query(base_query);
        let mut page_query = base_query.clone();
        page_query.limit = page_query.limit.or(Some(LIGHTER_EVENTS_MAX_LIMIT));
        for _ in 0..MAX_EVENTS_REQUEST_PAGES {
            page_query.cursor = cursor;

            let response = self.inner.get_events(&page_query).await?;
            if response.events.is_empty() {
                return Ok(());
            }

            for event in response.events {
                target.record_event(&event);
                if seen_event_ids.insert(event.event_id) {
                    events.push(event);
                }
            }

            if target.is_satisfied() {
                return Ok(());
            }

            match response.next_cursor {
                Some(next) if next > 0 && seen_cursors.insert(next) => cursor = Some(next),
                _ => return Ok(()),
            }
        }

        Err(LighterHttpError::Parse(format!(
            "Lighter events pagination exceeded {MAX_EVENTS_REQUEST_PAGES} pages",
        )))
    }

    /// Calls `GET /api/v1/orderBooks` and registers returned markets.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_order_books(
        &self,
        query: &LighterOrderBooksQuery,
    ) -> LighterHttpResult<LighterOrderBooks> {
        let response = self.inner.get_order_books(query).await?;
        register_order_books(&self.market_registry, &response.order_books);
        Ok(response)
    }

    /// Calls `GET /api/v1/orderBookDetails` and registers returned markets.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_order_book_details(
        &self,
        query: &LighterOrderBookDetailsQuery,
    ) -> LighterHttpResult<LighterOrderBookDetails> {
        let response = self.inner.get_order_book_details(query).await?;
        parse_order_book_details_instruments_with_status(
            &self.market_registry,
            &response.order_book_details,
            &response.spot_order_book_details,
            self.generate_ts_init(),
        )?;
        Ok(response)
    }

    /// Calls `GET /api/v1/orderBookOrders`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_order_book_orders(
        &self,
        query: &LighterOrderBookOrdersQuery,
    ) -> LighterHttpResult<LighterOrderBookOrders> {
        self.inner.get_order_book_orders(query).await
    }

    /// Calls `GET /api/v1/recentTrades`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_recent_trades(
        &self,
        query: &LighterRecentTradesQuery,
    ) -> LighterHttpResult<LighterTrades> {
        self.inner.get_recent_trades(query).await
    }

    /// Calls `GET /api/v1/trades`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_trades(&self, query: &LighterTradesQuery) -> LighterHttpResult<LighterTrades> {
        self.inner.get_trades(query).await
    }

    /// Calls `GET /api/v1/candles`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_candles(
        &self,
        query: &LighterCandlesQuery,
    ) -> LighterHttpResult<LighterCandles> {
        self.inner.get_candles(query).await
    }

    /// Calls `GET /api/v1/fundings`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_fundings(
        &self,
        query: &LighterFundingsQuery,
    ) -> LighterHttpResult<LighterFundings> {
        self.inner.get_fundings(query).await
    }

    /// Fetches the account row for `account_index` via `GET /api/v1/account`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, the response is invalid, or the
    /// venue returns no account for the index.
    pub async fn get_account_detail(
        &self,
        account_index: i64,
    ) -> LighterHttpResult<LighterAccountDetail> {
        let query = LighterAccountQuery {
            by: LighterAccountLookup::Index,
            value: account_index.to_string(),
            cursor: None,
            active_only: None,
        };

        self.inner
            .get_account(&query)
            .await?
            .accounts
            .into_iter()
            .next()
            .ok_or_else(|| {
                LighterHttpError::Parse(format!("no account returned for index {account_index}"))
            })
    }

    /// Calls `GET /api/v1/accountActiveOrders`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_account_active_orders(
        &self,
        query: &LighterAccountActiveOrdersQuery,
    ) -> LighterHttpResult<LighterOrders> {
        self.inner.get_account_active_orders(query).await
    }

    /// Calls `GET /api/v1/accountInactiveOrders`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_account_inactive_orders(
        &self,
        query: &LighterAccountInactiveOrdersQuery,
    ) -> LighterHttpResult<LighterOrders> {
        self.inner.get_account_inactive_orders(query).await
    }

    /// Calls `GET /api/v1/accountOrders`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_account_orders(
        &self,
        query: &LighterAccountOrdersQuery,
    ) -> LighterHttpResult<LighterOrders> {
        self.inner.get_account_orders(query).await
    }

    /// Verifies that the venue registered the configured ECDSA key at its account and slot.
    ///
    /// Absent and Schnorr credentials require no metadata request.
    ///
    /// # Errors
    ///
    /// Returns an error if the metadata request fails or the slot does not match the key.
    pub async fn verify_ecdsa_api_key(
        &self,
        credential: Option<&Credential>,
    ) -> anyhow::Result<()> {
        let Some(credential) = credential else {
            return Ok(());
        };

        let Some(expected) = credential.ecdsa_address() else {
            return Ok(());
        };

        let account_index = credential.account_index();
        let api_key_index = credential.api_key_index();
        let keys = self
            .inner
            .get_api_keys(account_index, api_key_index)
            .await
            .context("failed to fetch Lighter ECDSA API key metadata")?;
        let mut matches = keys
            .api_keys
            .iter()
            .filter(|key| key.account_index == account_index && key.api_key_index == api_key_index);
        let key = matches
            .next()
            .context("Lighter API key metadata is missing the configured account and slot")?;
        anyhow::ensure!(
            matches.next().is_none(),
            "Lighter API key metadata returned duplicate records for the configured account and slot"
        );
        anyhow::ensure!(
            key.key_type == Some(1),
            "Lighter API key metadata does not identify the configured slot as ECDSA"
        );
        anyhow::ensure!(
            key.public_key
                .strip_prefix("0x")
                .and_then(|address| hex::decode_array(address).ok())
                == Some(expected),
            "Lighter ECDSA API key address does not match the configured private key"
        );
        Ok(())
    }

    /// Calls `GET /api/v1/nextNonce` for `(account_index, api_key_index)`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_next_nonce(
        &self,
        account_index: i64,
        api_key_index: u8,
    ) -> LighterHttpResult<LighterNextNonce> {
        let query = LighterNextNonceQuery {
            account_index,
            api_key_index,
        };

        self.inner.get_next_nonce(&query).await
    }

    /// Calls `GET /api/v1/tx` for `tx_hash`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_tx(&self, tx_hash: impl Into<String>) -> LighterHttpResult<LighterTx> {
        self.inner
            .get_tx(&LighterTxQuery {
                by: LighterTxLookup::Hash,
                value: tx_hash.into(),
            })
            .await
    }

    /// Calls `GET /api/v1/getMakerOnlyApiKeys` for `account_index`.
    ///
    /// `auth_token` is the canonical Lighter auth string minted from the
    /// caller's credential.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn get_maker_only_api_keys(
        &self,
        account_index: i64,
        auth_token: impl Into<SecretString>,
    ) -> LighterHttpResult<LighterMakerOnlyApiKeys> {
        let query = Zeroizing::new(LighterMakerOnlyApiKeysQuery {
            authorization: Some(auth_token.into()),
            auth: None,
            account_index,
        });

        self.inner.get_maker_only_api_keys(&query).await
    }

    /// Applies `referral_code` to the L1 address.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn use_referral(
        &self,
        l1_address: &str,
        referral_code: &str,
        auth_token: &SecretString,
    ) -> LighterHttpResult<LighterResultCode> {
        self.inner
            .use_referral(l1_address, referral_code, auth_token.expose_secret())
            .await
    }

    /// Calls `POST /api/v1/sendTx`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn send_tx(
        &self,
        request: &LighterSendTxRequest,
    ) -> LighterHttpResult<LighterSendTxResponse> {
        self.inner.send_tx(request).await
    }

    /// Calls `POST /api/v1/sendTxBatch`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response is invalid.
    pub async fn send_tx_batch(
        &self,
        request: &LighterSendTxBatchRequest,
    ) -> LighterHttpResult<LighterSendTxBatchResponse> {
        self.inner.send_tx_batch(request).await
    }

    /// Requests recent trades for an instrument and parses them into [`TradeTick`]s.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument has not been registered, the request fails, or a trade
    /// cannot be parsed.
    pub async fn request_recent_trades(
        &self,
        instrument: &InstrumentAny,
        limit: u16,
    ) -> LighterHttpResult<Vec<TradeTick>> {
        let market_id = self.market_index(instrument)?;
        let query = LighterRecentTradesQuery { market_id, limit };
        let response = self.inner.get_recent_trades(&query).await?;
        self.parse_trades(&response.trades, instrument)
    }

    /// Requests historical trades and parses them into [`TradeTick`]s.
    ///
    /// If `query.market_id` is `None`, the value is resolved from the shared market registry.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument has not been registered, the request fails, or a trade
    /// cannot be parsed.
    pub async fn request_trades(
        &self,
        instrument: &InstrumentAny,
        query: LighterTradesQuery,
    ) -> LighterHttpResult<Vec<TradeTick>> {
        let mut query = Zeroizing::new(query);
        if query.market_id.is_none() {
            query.market_id = Some(self.market_index(instrument)?);
        }

        let response = self.inner.get_trades(&query).await?;
        self.parse_trades(&response.trades, instrument)
    }

    pub(crate) async fn request_binary_option_trades(
        &self,
        instrument: &InstrumentAny,
        start_nanos: Option<UnixNanos>,
        end_nanos: Option<UnixNanos>,
        limit: Option<usize>,
    ) -> LighterHttpResult<Vec<TradeTick>> {
        if limit == Some(0) || start_nanos.zip(end_nanos).is_some_and(|(s, e)| s > e) {
            return Ok(Vec::new());
        }

        let market_id = self.market_index(instrument)?;
        let start_ms = start_nanos.map(|ns| (ns.as_u64() / 1_000_000) as i64);
        let mut cursor: Option<String> = None;
        let mut seen_cursors = AHashSet::new();
        let mut seen_trade_ids = AHashSet::<TradeId>::new();
        let mut ticks = Vec::new();
        let mut reached_end = false;

        for _ in 0..MAX_TRADES_REQUEST_PAGES {
            let query = Zeroizing::new(LighterTradesQuery {
                market_id: Some(market_id),
                sort_by: LighterTradeSortBy::Timestamp,
                sort_dir: Some(LighterSortDirection::Desc),
                trade_type: Some(LighterTradeQueryType::Trade),
                cursor: cursor.clone(),
                limit: LIGHTER_REST_PAGE_SIZE,
                ..Default::default()
            });

            let response = self.inner.get_trades(&query).await?;
            if !response.trades.is_empty() {
                let filter = BinaryOptionTradePageFilter {
                    instrument,
                    start_nanos,
                    end_nanos,
                    limit,
                };

                let (oldest_ms, limit_reached) = collect_binary_option_trade_page(
                    &response.trades,
                    &filter,
                    &mut seen_trade_ids,
                    &mut ticks,
                )?;

                if limit_reached
                    || start_ms
                        .zip(oldest_ms)
                        .is_some_and(|(start, oldest)| oldest < start)
                {
                    reached_end = true;
                    break;
                }
            }

            let Some(next) = response.next_cursor else {
                reached_end = true;
                break;
            };

            if next.is_empty() {
                reached_end = true;
                break;
            }

            if !seen_cursors.insert(next.clone()) {
                return Err(LighterHttpError::Parse(format!(
                    "Lighter binary option trades pagination repeated cursor `{next}` \
                     for market_id={market_id}",
                )));
            }

            cursor = Some(next);
        }

        if !reached_end {
            return Err(LighterHttpError::Parse(format!(
                "Lighter binary option trades pagination exceeded {MAX_TRADES_REQUEST_PAGES} pages",
            )));
        }

        ticks.sort_by_key(|tick| (tick.ts_event, tick.trade_id));
        Ok(ticks)
    }

    /// Requests historical candles and parses them into Nautilus [`Bar`]s.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument is a binary option or has not been
    /// registered, the bar type is unsupported, the request fails, the page
    /// cap leaves part of the requested range uncovered, or a candle cannot be
    /// parsed.
    pub async fn request_bars(
        &self,
        instrument: &InstrumentAny,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> LighterHttpResult<Vec<Bar>> {
        if matches!(instrument, InstrumentAny::BinaryOption(_)) {
            return Err(LighterHttpError::Parse(format!(
                "contract bars are not available for binary option instruments: {}",
                instrument.id(),
            )));
        }

        let market_id = self.market_index(instrument)?;
        let resolution = LighterCandleResolution::try_from(&bar_type)?;
        let interval_ms = resolution.interval_millis();
        let now = Timestamp::now();

        let Some(range) = HistoryRange::new(
            start,
            end,
            now,
            limit.map(|n| n as usize),
            DEFAULT_BARS_LIMIT,
            interval_ms,
            "bar",
        )?
        else {
            return Ok(Vec::new());
        };

        let now_ms = now.as_millisecond();
        let mut bars = Vec::new();
        let mut cursor_ms = range.start_ms;
        let mut pages = 0_usize;
        let page_span_ms = interval_ms.saturating_mul(i64::from(LIGHTER_CANDLES_MAX_LIMIT));
        while cursor_ms < range.end_ms
            && pages < MAX_BAR_REQUEST_PAGES
            && !range.limit_reached(bars.len())
        {
            let window_end_ms = cursor_ms.saturating_add(page_span_ms).min(range.end_ms);
            if window_end_ms <= cursor_ms {
                break;
            }

            let query = LighterCandlesQuery {
                market_id,
                resolution,
                start_timestamp: cursor_ms,
                end_timestamp: window_end_ms,
                count_back: i64::from(LIGHTER_CANDLES_MAX_LIMIT),
                set_timestamp_to_end: Some(false),
                merge_mark_price: None,
            };

            let response = self.get_candles(&query).await?;
            let mut page = self.parse_bars(&response.candles, instrument, bar_type)?;

            page.sort_by_key(|bar| bar.ts_event);
            for bar in page {
                let bar_start_ms = i64::try_from(bar.ts_event.as_u64() / 1_000_000)
                    .map_err(|e| LighterHttpError::Parse(e.to_string()))?;

                if bar_start_ms < cursor_ms
                    || bar_start_ms >= range.end_ms
                    || bar_start_ms.saturating_add(interval_ms) > now_ms
                    || bars
                        .last()
                        .is_some_and(|last: &Bar| last.ts_event == bar.ts_event)
                {
                    continue;
                }

                bars.push(bar);
                if range.limit_reached(bars.len()) {
                    break;
                }
            }

            cursor_ms = window_end_ms;
            pages += 1;
        }

        range.finish(bars, cursor_ms, pages, MAX_BAR_REQUEST_PAGES, "bar")
    }

    /// Requests historical funding rates and parses them into Nautilus updates.
    ///
    /// Lighter's public `/api/v1/fundings` endpoint returns settled funding
    /// rows at hourly or daily resolution. The adapter requests hourly rows and
    /// returns them in chronological order.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument is not a perpetual, the instrument
    /// has not been registered, the request range is invalid, the page cap
    /// leaves part of the requested range uncovered, or a row cannot be parsed.
    pub async fn request_funding_rates(
        &self,
        instrument: &InstrumentAny,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<usize>,
    ) -> LighterHttpResult<Vec<FundingRateUpdate>> {
        if !matches!(instrument, InstrumentAny::CryptoPerpetual(_)) {
            return Err(LighterHttpError::Parse(format!(
                "funding rates are only available for perpetual instruments: {}",
                instrument.id()
            )));
        }

        let market_id = self.market_index(instrument)?;
        let resolution = LighterFundingResolution::OneHour;
        let interval_ms = resolution.interval_millis();
        let now = Timestamp::now();

        let Some(range) = HistoryRange::new(
            start,
            end,
            now,
            limit,
            DEFAULT_FUNDING_RATES_LIMIT,
            interval_ms,
            "funding",
        )?
        else {
            return Ok(Vec::new());
        };

        let ts_init = self.generate_ts_init();
        let interval = Some(resolution.interval_minutes());
        let mut funding_rates = Vec::new();
        let mut cursor_ms = range.start_ms;
        let mut pages = 0_usize;
        // `cap - 1`, not `cap`: the endpoint excludes `end_timestamp`, so a
        // full-cap span with `count_back = cap` would drop the row at the cursor.
        let page_span_ms =
            interval_ms.saturating_mul(i64::from(LIGHTER_FUNDINGS_MAX_LIMIT.saturating_sub(1)));

        while cursor_ms < range.end_ms
            && pages < MAX_FUNDING_REQUEST_PAGES
            && !range.limit_reached(funding_rates.len())
        {
            let window_end_ms = cursor_ms.saturating_add(page_span_ms).min(range.end_ms);
            if window_end_ms <= cursor_ms {
                break;
            }

            let query = LighterFundingsQuery {
                market_id,
                resolution,
                start_timestamp: cursor_ms,
                end_timestamp: window_end_ms,
                count_back: i64::from(LIGHTER_FUNDINGS_MAX_LIMIT),
            };

            let response = self.get_fundings(&query).await?;

            let page = parse_funding_rates_in_range(
                &response.fundings,
                instrument.id(),
                interval,
                ts_init,
                cursor_ms..=range.end_ms,
            )?;

            for update in page {
                if funding_rates
                    .last()
                    .is_some_and(|last: &FundingRateUpdate| last.ts_event == update.ts_event)
                {
                    continue;
                }

                funding_rates.push(update);
                if range.limit_reached(funding_rates.len()) {
                    break;
                }
            }

            cursor_ms = window_end_ms;
            pages += 1;
        }

        range.finish(
            funding_rates,
            cursor_ms,
            pages,
            MAX_FUNDING_REQUEST_PAGES,
            "funding rate",
        )
    }

    /// Requests all instruments from Lighter order book metadata.
    ///
    /// Lighter exposes market definitions through `GET /api/v1/orderBookDetails`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or supported markets contain no valid instruments.
    pub async fn request_instruments(&self) -> LighterHttpResult<Vec<InstrumentAny>> {
        self.request_instruments_for_query(&LighterOrderBookDetailsQuery::default())
            .await
    }

    /// Requests all instruments and their market statuses from Lighter order book metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or supported markets contain no valid instruments.
    pub async fn request_instruments_with_status(
        &self,
    ) -> LighterHttpResult<Vec<(InstrumentAny, LighterMarketStatus)>> {
        self.request_instruments_with_status_for_query(&LighterOrderBookDetailsQuery::default())
            .await
    }

    /// Requests a single instrument from Lighter order book metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, the instrument is not found, or the instrument
    /// cannot be parsed.
    pub async fn request_instrument(
        &self,
        instrument_id: InstrumentId,
    ) -> LighterHttpResult<InstrumentAny> {
        self.request_instrument_with_status(instrument_id)
            .await
            .map(|(instrument, _)| instrument)
    }

    /// Requests a single instrument and its market status from Lighter order book metadata.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, the instrument is not found, or the instrument
    /// cannot be parsed.
    pub async fn request_instrument_with_status(
        &self,
        instrument_id: InstrumentId,
    ) -> LighterHttpResult<(InstrumentAny, LighterMarketStatus)> {
        let response = self.fetch_instrument_details(Some(instrument_id)).await?;
        self.parse_instrument_detail(response, instrument_id, true)
    }

    pub(crate) async fn fetch_instrument_details(
        &self,
        instrument_id: Option<InstrumentId>,
    ) -> LighterHttpResult<LighterOrderBookDetails> {
        let query = LighterOrderBookDetailsQuery {
            market_id: instrument_id.and_then(|id| self.market_registry.market_index(&id)),
            filter: None,
        };

        self.inner.get_order_book_details(&query).await
    }

    pub(crate) fn parse_instrument_detail(
        &self,
        mut response: LighterOrderBookDetails,
        instrument_id: InstrumentId,
        apply: bool,
    ) -> LighterHttpResult<(InstrumentAny, LighterMarketStatus)> {
        let matches = |row: &LighterOrderBook| {
            format_instrument_id_with_venue(
                row.symbol.as_str(),
                row.market_type,
                self.market_registry.venue(),
            ) == instrument_id
        };

        response
            .order_book_details
            .retain(|row| matches(&row.order_book));
        response
            .spot_order_book_details
            .retain(|row| matches(&row.order_book));

        self.parse_instrument_details(&response, apply)?
            .into_iter()
            .next()
            .ok_or_else(|| LighterHttpError::Parse(format!("instrument {instrument_id} not found")))
    }

    /// Requests an HTTP order book snapshot and parses it into Nautilus order book deltas.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument has not been registered, the request fails, or any level
    /// cannot be parsed.
    pub async fn request_order_book_snapshot(
        &self,
        instrument: &InstrumentAny,
        limit: u16,
    ) -> LighterHttpResult<OrderBookDeltas> {
        let query = LighterOrderBookOrdersQuery {
            market_id: self.market_index(instrument)?,
            limit,
        };

        let snapshot = self.inner.get_order_book_orders(&query).await?;
        let ts_init = self.generate_ts_init();

        parse_order_book_snapshot(
            &snapshot,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            ts_init,
            ts_init,
        )
        .map_err(LighterHttpError::from)
    }

    async fn request_instruments_for_query(
        &self,
        query: &LighterOrderBookDetailsQuery,
    ) -> LighterHttpResult<Vec<InstrumentAny>> {
        self.request_instruments_with_status_for_query(query)
            .await
            .map(|instruments| {
                instruments
                    .into_iter()
                    .map(|(instrument, _)| instrument)
                    .collect()
            })
    }

    async fn request_instruments_with_status_for_query(
        &self,
        query: &LighterOrderBookDetailsQuery,
    ) -> LighterHttpResult<Vec<(InstrumentAny, LighterMarketStatus)>> {
        let response = self.inner.get_order_book_details(query).await?;
        self.parse_instrument_details(&response, true)
    }

    pub(crate) fn parse_instrument_details(
        &self,
        response: &LighterOrderBookDetails,
        apply: bool,
    ) -> LighterHttpResult<Vec<(InstrumentAny, LighterMarketStatus)>> {
        let detached;

        let registry = if apply {
            self.market_registry.as_ref()
        } else {
            detached = MarketRegistry::new_with_venue_and_settlement_currency(
                self.market_registry.venue(),
                self.market_registry.settlement_currency(),
            );
            &detached
        };

        let ts_init = self.generate_ts_init();
        parse_order_book_details_instruments_with_status(
            registry,
            &response.order_book_details,
            &response.spot_order_book_details,
            ts_init,
        )
        .map_err(LighterHttpError::from)
    }

    fn parse_trades(
        &self,
        trades: &[LighterTrade],
        instrument: &InstrumentAny,
    ) -> LighterHttpResult<Vec<TradeTick>> {
        let ts_init = self.generate_ts_init();
        trades
            .iter()
            .filter(|trade| trade.trade_type != LighterTradeType::MarketSettlement)
            .map(|trade| parse_trade_tick(trade, instrument, ts_init).map_err(Into::into))
            .collect()
    }

    fn parse_bars(
        &self,
        candles: &[LighterCandle],
        instrument: &InstrumentAny,
        bar_type: BarType,
    ) -> LighterHttpResult<Vec<Bar>> {
        let ts_init = self.generate_ts_init();
        candles
            .iter()
            .filter_map(|candle| {
                let has_positive_ohlc = candle.open > Decimal::ZERO
                    && candle.high > Decimal::ZERO
                    && candle.low > Decimal::ZERO
                    && candle.close > Decimal::ZERO;

                if !has_positive_ohlc {
                    log::warn!(
                        "Skipping Lighter candle at timestamp {} with non-positive OHLC values",
                        candle.timestamp,
                    );
                    return None;
                }

                Some(parse_candle_bar(candle, bar_type, instrument, ts_init).map_err(Into::into))
            })
            .collect()
    }

    fn market_index(&self, instrument: &InstrumentAny) -> LighterHttpResult<i64> {
        self.market_registry
            .market_index(&instrument.id())
            .ok_or_else(|| {
                LighterHttpError::Parse(format!(
                    "market index not registered for instrument {}",
                    instrument.id()
                ))
            })
    }

    fn generate_ts_init(&self) -> UnixNanos {
        self.clock.get_time_ns()
    }
}

struct BinaryOptionTradePageFilter<'a> {
    instrument: &'a InstrumentAny,
    start_nanos: Option<UnixNanos>,
    end_nanos: Option<UnixNanos>,
    limit: Option<usize>,
}

fn collect_binary_option_trade_page(
    trades: &[LighterTrade],
    filter: &BinaryOptionTradePageFilter<'_>,
    seen_trade_ids: &mut AHashSet<TradeId>,
    ticks: &mut Vec<TradeTick>,
) -> LighterHttpResult<(Option<i64>, bool)> {
    let mut oldest_ms: Option<i64> = None;
    for trade in trades {
        oldest_ms = Some(oldest_ms.map_or(trade.timestamp, |prev| prev.min(trade.timestamp)));

        if trade.trade_type == LighterTradeType::MarketSettlement {
            continue;
        }

        // Use historical `ts_event` as `ts_init` so `DataEngine` merges multi-page
        // descending responses chronologically and preserves ticks during bounded
        // `trim_to_bounds` checks.
        let mut tick = parse_trade_tick(trade, filter.instrument, UnixNanos::default())
            .map_err(LighterHttpError::from)?;
        tick.ts_init = tick.ts_event;

        if !seen_trade_ids.insert(tick.trade_id) {
            continue;
        }

        let out_of_range = filter.end_nanos.is_some_and(|end| tick.ts_event > end)
            || filter
                .start_nanos
                .is_some_and(|start| tick.ts_event < start);

        if out_of_range {
            continue;
        }

        ticks.push(tick);

        if filter.limit.is_some_and(|max| ticks.len() >= max) {
            return Ok((oldest_ms, true));
        }
    }

    Ok((oldest_ms, false))
}

enum EventsPaginationTarget {
    None,
    EventIds(AHashSet<i64>),
    MarketIds(AHashSet<i64>),
}

impl EventsPaginationTarget {
    fn from_query(query: &LighterEventsQuery) -> Self {
        if !query.event_ids.is_empty() {
            Self::EventIds(query.event_ids.iter().copied().collect())
        } else if !query.market_ids.is_empty() {
            Self::MarketIds(query.market_ids.iter().copied().collect())
        } else {
            Self::None
        }
    }

    fn record_event(&mut self, event: &LighterEvent) {
        match self {
            Self::None => {}
            Self::EventIds(remaining) => {
                remaining.remove(&event.event_id);
            }
            Self::MarketIds(remaining) => {
                for book in &event.order_books {
                    remaining.remove(&book.order_book.market_id);
                }
            }
        }
    }

    fn is_satisfied(&self) -> bool {
        match self {
            Self::None => false,
            Self::EventIds(remaining) | Self::MarketIds(remaining) => remaining.is_empty(),
        }
    }
}

fn parse_funding_rates_in_range(
    fundings: &[LighterFunding],
    instrument_id: InstrumentId,
    interval: Option<u16>,
    ts_init: UnixNanos,
    range_ms: RangeInclusive<i64>,
) -> LighterHttpResult<Vec<FundingRateUpdate>> {
    let mut page = Vec::with_capacity(fundings.len());
    for funding in fundings {
        let update = parse_funding_rate_update(funding, instrument_id, interval, ts_init)
            .map_err(LighterHttpError::from)?;
        let timestamp_ms = i64::try_from(update.ts_event.as_u64() / 1_000_000)
            .map_err(|e| LighterHttpError::Parse(e.to_string()))?;

        if range_ms.contains(&timestamp_ms) {
            page.push(update);
        }
    }

    page.sort_by_key(|rate| rate.ts_event);
    Ok(page)
}

struct HistoryRange {
    start_ms: i64,
    end_ms: i64,
    limit: HistoryLimit,
}

enum HistoryLimit {
    Earliest(Option<usize>),
    Latest(usize),
}

impl HistoryRange {
    fn new(
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        now: Timestamp,
        limit: Option<usize>,
        default_limit: usize,
        interval_ms: i64,
        data_type: &str,
    ) -> LighterHttpResult<Option<Self>> {
        if let (Some(start), Some(end)) = (start, end)
            && start >= end
        {
            return Err(LighterHttpError::Parse(format!(
                "invalid {data_type} request range: start={start}, end={end}",
            )));
        }

        let end = end.unwrap_or(now).min(now);

        if start.is_some_and(|start| start >= end) {
            return Ok(None);
        }

        let end_ms = end.as_millisecond().max(0);
        if end_ms == 0 {
            return Ok(None);
        }

        let limit = limit.filter(|n| *n > 0);
        let (start_ms, limit) = if let Some(start) = start {
            (start.as_millisecond().max(0), HistoryLimit::Earliest(limit))
        } else {
            let limit = limit.unwrap_or(default_limit);
            let lookback = i64::try_from(limit.saturating_add(1)).unwrap_or(i64::MAX);
            let start_ms = end_ms.saturating_sub(interval_ms.saturating_mul(lookback));
            (start_ms, HistoryLimit::Latest(limit))
        };

        Ok((start_ms < end_ms).then_some(Self {
            start_ms,
            end_ms,
            limit,
        }))
    }

    fn limit_reached(&self, rows: usize) -> bool {
        matches!(self.limit, HistoryLimit::Earliest(Some(limit)) if rows >= limit)
    }

    fn finish<T>(
        &self,
        mut rows: Vec<T>,
        cursor_ms: i64,
        pages: usize,
        page_cap: usize,
        data_type: &'static str,
    ) -> LighterHttpResult<Vec<T>> {
        if pages >= page_cap && cursor_ms < self.end_ms && !self.limit_reached(rows.len()) {
            return Err(LighterHttpError::HistoryIncomplete { data_type, pages });
        }

        if let HistoryLimit::Latest(limit) = self.limit
            && rows.len() > limit
        {
            rows = rows.split_off(rows.len() - limit);
        }

        Ok(rows)
    }
}

fn venue_error(code: i32, message: Option<&str>, default_message: &str) -> LighterHttpError {
    LighterHttpError::Venue {
        code: i64::from(code),
        message: message.unwrap_or(default_message).to_string(),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_model::{
        data::BarSpecification,
        enums::{AggregationSource, BarAggregation, PriceType},
    };
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::equal_future_bounds(3_000, 3_000, true)]
    #[case::valid_future_range(3_000, 4_000, false)]
    fn test_history_range_distinguishes_invalid_and_empty_requests(
        #[case] start_ms: i64,
        #[case] end_ms: i64,
        #[case] invalid: bool,
    ) {
        let start = Timestamp::from_millisecond(start_ms).unwrap();
        let end = Timestamp::from_millisecond(end_ms).unwrap();
        let now = Timestamp::from_millisecond(2_000).unwrap();
        let result = HistoryRange::new(Some(start), Some(end), now, None, 10, 1_000, "bar");
        if invalid {
            let Some(LighterHttpError::Parse(message)) = result.err() else {
                panic!("expected a history range parse error");
            };

            assert_eq!(
                message,
                format!("invalid bar request range: start={start}, end={end}")
            );
        } else {
            assert!(result.is_ok_and(|range| range.is_none()));
        }
    }

    #[rstest]
    fn test_parse_response_does_not_register_live_markets() {
        let fixture = include_str!("../../test_data/http_order_book_details.json");
        let response: LighterOrderBookDetails = serde_json::from_str(fixture).unwrap();
        let client = LighterHttpClient::new(LighterEnvironment::Mainnet, None, 10, None).unwrap();
        let id = InstrumentId::from("ETH-PERP.LIGHTER");

        let (instrument, status) = client.parse_instrument_detail(response, id, false).unwrap();

        assert_eq!(instrument.id(), id);
        assert_eq!(status, LighterMarketStatus::Active);
        assert_eq!(client.market_registry().market_index(&id), None);
        assert_eq!(client.market_registry().instrument_id(0), None);
    }

    #[rstest]
    #[case(ENDPOINT_TRADES, "lighter:trades")]
    #[case(ENDPOINT_SEND_TX, "lighter:sendTx")]
    #[case(ENDPOINT_SEND_TX_BATCH, "lighter:sendTxBatch")]
    fn test_rate_limit_keys_uses_rest_bucket_and_route(
        #[case] endpoint: &str,
        #[case] route: &str,
    ) {
        // Transactions are paced by the shared tx limiter, not a separate HTTP
        // key, so every endpoint (reads and tx) keys uniformly on the rest bucket.
        assert_eq!(
            LighterRawHttpClient::rate_limit_keys(endpoint),
            vec![LIGHTER_REST_BUCKET.to_string(), route.to_string()],
        );
    }

    #[tokio::test]
    async fn test_request_bars_rejects_binary_option_instrument() {
        let client = LighterHttpClient::new(LighterEnvironment::Mainnet, None, 10, None).unwrap();
        let fixture = include_str!("../../test_data/http_binary_option_events.json");
        let events: LighterEvents = serde_json::from_str(fixture).unwrap();
        let parsed = client
            .parse_binary_option_events_with_lifecycle(&events.events, None, true)
            .unwrap();
        let (bo_instrument, _) = &parsed[0];

        let bar_type = BarType::new(
            bo_instrument.id(),
            BarSpecification::new(1, BarAggregation::Minute, PriceType::Last),
            AggregationSource::External,
        );

        let err = client
            .request_bars(bo_instrument, bar_type, None, None, None)
            .await
            .unwrap_err();
        assert!(
            err.to_string().contains("binary option"),
            "expected binary option rejection, was: {err}",
        );
    }

    #[rstest]
    fn test_collect_binary_option_trade_page_filters_range_dedups_and_enforces_limit() {
        let client = LighterHttpClient::new(LighterEnvironment::Mainnet, None, 10, None).unwrap();
        let fixture = include_str!("../../test_data/http_binary_option_events.json");
        let events: LighterEvents = serde_json::from_str(fixture).unwrap();
        let parsed = client
            .parse_binary_option_events_with_lifecycle(&events.events, None, true)
            .unwrap();
        let (bo_instrument, _) = &parsed[0];

        let make_trade = |trade_id: i64, ts_ms: i64, kind: &str, price: &str| -> LighterTrade {
            serde_json::from_value(serde_json::json!({
                "trade_id": trade_id,
                "tx_hash": "0x01",
                "type": kind,
                "market_id": 4331,
                "size": "1.000",
                "price": price,
                "usd_amount": price,
                "ask_id": 10,
                "bid_id": 11,
                "ask_client_id": 0,
                "bid_client_id": 0,
                "ask_account_id": 1,
                "bid_account_id": 2,
                "is_maker_ask": true,
                "block_height": 100,
                "timestamp": ts_ms,
                "transaction_time": ts_ms * 1_000
            }))
            .unwrap()
        };

        let page = vec![
            make_trade(105, 5_000, "trade", "0.550"), // after end_nanos
            make_trade(104, 4_000, "market-settlement", "0.393"), // settlement row skipped
            make_trade(103, 3_500, "trade", "0.530"), // included (1)
            make_trade(103, 3_500, "trade", "0.530"), // duplicate skipped
            make_trade(102, 2_500, "trade", "0.520"), // included (2) -> hits limit
            make_trade(101, 1_000, "trade", "0.510"), // after limit
        ];

        let filter = BinaryOptionTradePageFilter {
            instrument: bo_instrument,
            start_nanos: Some(UnixNanos::from(2_000_000_000)),
            end_nanos: Some(UnixNanos::from(4_500_000_000)),
            limit: Some(2),
        };

        let mut seen = AHashSet::new();
        let mut ticks = Vec::new();
        let (oldest_ms, limit_reached) =
            collect_binary_option_trade_page(&page, &filter, &mut seen, &mut ticks).unwrap();

        assert_eq!(oldest_ms, Some(2_500));
        assert!(limit_reached);
        assert_eq!(ticks.len(), 2);
        assert_eq!(ticks[0].trade_id.as_str(), "103");
        assert_eq!(ticks[0].ts_init, ticks[0].ts_event);
        assert_eq!(ticks[1].trade_id.as_str(), "102");
        assert_eq!(ticks[1].ts_init, ticks[1].ts_event);
    }

    #[tokio::test]
    async fn test_request_binary_option_trades_two_page_bounded_timestamps_survive_trim() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::{Router, response::Json, routing::get};
        use nautilus_common::messages::data::{DataResponse, TradesResponse};
        use nautilus_core::UUID4;
        use nautilus_model::identifiers::ClientId;

        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let app = Router::new().route(
            "/api/v1/trades",
            get(move || {
                let calls = Arc::clone(&calls_ref);
                async move {
                    if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                        // Page 1 (newer historical trades, descending)
                        Json(serde_json::json!({
                            "code": 200,
                            "next_cursor": "cursor-older",
                            "trades": [{
                                "trade_id": 302,
                                "tx_hash": "0x02",
                                "type": "trade",
                                "market_id": 4331,
                                "size": "2.000",
                                "price": "0.620",
                                "usd_amount": "1.240",
                                "ask_id": 10,
                                "bid_id": 11,
                                "ask_client_id": 0,
                                "bid_client_id": 0,
                                "ask_account_id": 1,
                                "bid_account_id": 2,
                                "is_maker_ask": false,
                                "block_height": 102,
                                "timestamp": 4_000,
                                "transaction_time": 4_000_000
                            }]
                        }))
                    } else {
                        // Page 2 (older historical trade, arrives later in wall-clock time)
                        Json(serde_json::json!({
                            "code": 200,
                            "next_cursor": "",
                            "trades": [{
                                "trade_id": 301,
                                "tx_hash": "0x01",
                                "type": "trade",
                                "market_id": 4331,
                                "size": "1.000",
                                "price": "0.510",
                                "usd_amount": "0.510",
                                "ask_id": 10,
                                "bid_id": 11,
                                "ask_client_id": 0,
                                "bid_client_id": 0,
                                "ask_account_id": 1,
                                "bid_account_id": 2,
                                "is_maker_ask": true,
                                "block_height": 101,
                                "timestamp": 2_000,
                                "transaction_time": 2_000_000
                            }]
                        }))
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = LighterHttpClient::new(
            LighterEnvironment::Mainnet,
            Some(format!("http://{addr}")),
            5,
            None,
        )
        .unwrap();
        let fixture = include_str!("../../test_data/http_binary_option_events.json");
        let events: LighterEvents = serde_json::from_str(fixture).unwrap();
        let parsed = client
            .parse_binary_option_events_with_lifecycle(&events.events, None, true)
            .unwrap();
        let (bo_instrument, _) = &parsed[0];

        let start = Some(UnixNanos::from(1_500_000_000));
        let end = Some(UnixNanos::from(4_500_000_000));
        let ticks = client
            .request_binary_option_trades(bo_instrument, start, end, None)
            .await
            .unwrap();
        server.abort();

        assert_eq!(ticks.len(), 2);
        assert_eq!(ticks[0].trade_id.as_str(), "301");
        assert_eq!(ticks[1].trade_id.as_str(), "302");
        assert!(ticks[0].ts_init < ticks[1].ts_init);
        assert_eq!(ticks[0].ts_init, ticks[0].ts_event);
        assert_eq!(ticks[1].ts_init, ticks[1].ts_event);

        // Bounded DataEngine trim uses `ts_init`, so both historical ticks must survive.
        let mut response = DataResponse::Trades(TradesResponse::new(
            UUID4::new(),
            ClientId::from("LIGHTER"),
            bo_instrument.id(),
            ticks,
            start,
            end,
            UnixNanos::from(9_999_000_000),
            None,
        ));
        response.trim_to_bounds();

        let DataResponse::Trades(trimmed) = response else {
            unreachable!()
        };

        assert_eq!(trimmed.data.len(), 2);
        assert_eq!(trimmed.data[0].trade_id.as_str(), "301");
        assert_eq!(trimmed.data[1].trade_id.as_str(), "302");
    }

    #[tokio::test]
    async fn test_request_binary_option_trades_rejects_repeated_nonempty_cursor() {
        use axum::{Router, response::Json, routing::get};

        let app = Router::new().route(
            "/api/v1/trades",
            get(|| async {
                Json(serde_json::json!({
                    "code": 200,
                    "next_cursor": "cursor-stuck",
                    "trades": [{
                        "trade_id": 103,
                        "tx_hash": "0x01",
                        "type": "trade",
                        "market_id": 4331,
                        "size": "1.000",
                        "price": "0.530",
                        "usd_amount": "0.530",
                        "ask_id": 10,
                        "bid_id": 11,
                        "ask_client_id": 0,
                        "bid_client_id": 0,
                        "ask_account_id": 1,
                        "bid_account_id": 2,
                        "is_maker_ask": true,
                        "block_height": 100,
                        "timestamp": 3_500,
                        "transaction_time": 3_500_000
                    }]
                }))
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = LighterHttpClient::new(
            LighterEnvironment::Mainnet,
            Some(format!("http://{addr}")),
            5,
            None,
        )
        .unwrap();
        let fixture = include_str!("../../test_data/http_binary_option_events.json");
        let events: LighterEvents = serde_json::from_str(fixture).unwrap();
        let parsed = client
            .parse_binary_option_events_with_lifecycle(&events.events, None, true)
            .unwrap();
        let (bo_instrument, _) = &parsed[0];

        let err = client
            .request_binary_option_trades(bo_instrument, None, None, None)
            .await
            .unwrap_err();
        server.abort();

        assert!(
            err.to_string().contains("repeated cursor `cursor-stuck`"),
            "expected repeated cursor error, was: {err}",
        );
    }

    #[tokio::test]
    async fn test_request_binary_option_trades_checks_cursor_on_empty_pages() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::{Router, response::Json, routing::get};

        // 1. Empty page with a new cursor continues to the next page.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let app = Router::new().route(
            "/api/v1/trades",
            get(move || {
                let calls = Arc::clone(&calls_ref);
                async move {
                    if calls.fetch_add(1, Ordering::Relaxed) == 0 {
                        Json(serde_json::json!({
                            "code": 200,
                            "next_cursor": "cursor-page-2",
                            "trades": []
                        }))
                    } else {
                        Json(serde_json::json!({
                            "code": 200,
                            "next_cursor": "",
                            "trades": [{
                                "trade_id": 201,
                                "tx_hash": "0x02",
                                "type": "trade",
                                "market_id": 4331,
                                "size": "2.000",
                                "price": "0.610",
                                "usd_amount": "1.220",
                                "ask_id": 10,
                                "bid_id": 11,
                                "ask_client_id": 0,
                                "bid_client_id": 0,
                                "ask_account_id": 1,
                                "bid_account_id": 2,
                                "is_maker_ask": false,
                                "block_height": 101,
                                "timestamp": 4_000,
                                "transaction_time": 4_000_000
                            }]
                        }))
                    }
                }
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = LighterHttpClient::new(
            LighterEnvironment::Mainnet,
            Some(format!("http://{addr}")),
            5,
            None,
        )
        .unwrap();
        let fixture = include_str!("../../test_data/http_binary_option_events.json");
        let events: LighterEvents = serde_json::from_str(fixture).unwrap();
        let parsed = client
            .parse_binary_option_events_with_lifecycle(&events.events, None, true)
            .unwrap();
        let (bo_instrument, _) = &parsed[0];

        let ticks = client
            .request_binary_option_trades(bo_instrument, None, None, None)
            .await
            .unwrap();
        server.abort();

        assert_eq!(ticks.len(), 1);
        assert_eq!(ticks[0].trade_id.as_str(), "201");

        // 2. Empty page repeating the same non-empty cursor fails instead of truncating.
        let stalled_app = Router::new().route(
            "/api/v1/trades",
            get(|| async {
                Json(serde_json::json!({
                    "code": 200,
                    "next_cursor": "cursor-empty-loop",
                    "trades": []
                }))
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, stalled_app).await;
        });

        let stalled_client = LighterHttpClient::new(
            LighterEnvironment::Mainnet,
            Some(format!("http://{addr}")),
            5,
            None,
        )
        .unwrap();
        let _ = stalled_client
            .parse_binary_option_events_with_lifecycle(&events.events, None, true)
            .unwrap();

        let err = stalled_client
            .request_binary_option_trades(bo_instrument, None, None, None)
            .await
            .unwrap_err();
        server.abort();

        assert!(
            err.to_string()
                .contains("repeated cursor `cursor-empty-loop`"),
            "expected repeated cursor error on empty page, was: {err}",
        );
    }
}
