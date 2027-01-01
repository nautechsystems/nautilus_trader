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

//! Binance Spot HTTP client with SBE encoding.
//!
//! This client communicates with Binance Spot REST API using SBE (Simple Binary
//! Encoding) for all request/response payloads, providing microsecond timestamp
//! precision and reduced latency compared to JSON.
//!
//! ## Architecture
//!
//! Two-layer client pattern:
//! - [`BinanceRawSpotHttpClient`]: Low-level API methods returning raw bytes.
//! - [`BinanceSpotHttpClient`]: High-level methods with SBE decoding.
//!
//! ## SBE Headers
//!
//! All requests include:
//! - `Accept: application/sbe`
//! - `X-MBX-SBE: 3:5` (schema ID:version)

use std::{
    collections::{HashMap, hash_map::Entry as HashMapEntry},
    fmt::Debug,
    num::NonZeroU32,
    sync::Arc,
};

use ahash::AHashMap;
use anyhow::Context;
use indexmap::{IndexMap, map::Entry};
use jiff::Timestamp;
use nautilus_common::cache::InstrumentLookupError;
use nautilus_core::{
    DurationNanos,
    datetime::{
        NANOSECONDS_IN_MICROSECOND, NANOSECONDS_IN_MILLISECOND, SECONDS_IN_DAY,
        datetime_to_unix_nanos,
    },
    hex,
    nanos::UnixNanos,
    time::AtomicTime,
};
use nautilus_model::{
    data::{Bar, BarType, BookOrder, TradeTick},
    enums::{
        AggregationSource, BarAggregation, BookType, MarketStatusAction, OrderSide, OrderType,
        PriceType, TimeInForce,
    },
    events::AccountState,
    identifiers::{AccountId, ClientOrderId, InstrumentId, Symbol, VenueOrderId},
    instruments::{Instrument, any::InstrumentAny},
    orderbook::OrderBook,
    reports::{FillReport, OrderStatusReport},
    types::{Price, Quantity},
};
use nautilus_network::{
    http::{
        HttpClient, HttpRedirectPolicy, HttpResponse, Method, Url, create_standard_nautilus_headers,
    },
    ratelimiter::quota::Quota,
    retry::{RetryConfig, RetryError, RetryManager},
};
use parking_lot::RwLock;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ustr::Ustr;

use super::{
    error::{BinanceSpotHttpError, BinanceSpotHttpResult},
    models::{
        AvgPrice, BatchCancelResult, BatchOrderResult, BinanceAccountCommission,
        BinanceAccountInfo, BinanceAccountRatesJson, BinanceAccountTrade, BinanceAggTrade,
        BinanceAggTrades, BinanceBalance, BinanceCancelOpenOrdersResponse,
        BinanceCancelOrderListResponse, BinanceCancelOrderResponse, BinanceDepth,
        BinanceExchangeInfoJson, BinanceKline, BinanceKlines, BinanceNewOrderResponse,
        BinanceOrderFill, BinanceOrderResponse, BinancePriceLevel, BinanceSymbolJson,
        BinanceSymbolSbe, BinanceTrade, BinanceTrades, BookTicker, ListenKeyResponse,
        NewOcoOrderListResponse, OrderListOrder, Ticker24hr, TickerPrice, TradeFee,
    },
    parse,
    query::{
        AccountCommissionParams, AccountInfoParams, AccountTradesParams, AggTradesParams,
        AllOrdersParams, AvgPriceParams, BatchCancelItem, BatchOrderItem, CancelOpenOrdersParams,
        CancelOrderParams, CancelReplaceOrderParams, DepthParams, KlinesParams, ListenKeyParams,
        NewOcoOrderListParams, NewOrderParams, OpenOrdersParams, QueryOrderParams, TickerParams,
        TradeFeeParams, TradesParams,
    },
};
use crate::{
    book::pacing::{SnapshotAdmission, SnapshotPermit},
    common::{
        bar::{BinanceBar, BinanceBarBatch},
        consts::{
            BINANCE_API_KEY_HEADER, BINANCE_NAUTILUS_SPOT_BROKER_ID, BINANCE_NO_SUCH_ORDER_CODE,
            BINANCE_RETRY_AFTER_HEADER, BINANCE_SPOT_DEPTH_MAX, BINANCE_SPOT_RATE_LIMITS,
            BINANCE_TRADE_LIMIT_MAX, BINANCE_US_SPOT_DEPTH_MAX, BINANCE_US_SPOT_HTTP_URL,
            BINANCE_VENUE, BinanceRateLimitQuota,
        },
        credential::SigningCredential,
        encoder::{decode_client_order_id, encode_broker_id, legacy_client_order_id},
        enums::{
            BinanceEnvironment, BinanceOrderStatus, BinanceProductType, BinanceRateLimitInterval,
            BinanceRateLimitType, BinanceSelfTradePreventionMode, BinanceSide, BinanceTimeInForce,
        },
        http::{BinanceHttpBackoff, BinanceHttpRateLimitKeys},
        http_weights::request_weight_spot,
        instruments::{BinanceInstrumentSelector, find_instrument_symbol},
        models::BinanceErrorResponse,
        parse::{
            format_spot_order_price, get_currency, parse_fill_report_sbe,
            parse_klines_into_binance_bars, parse_new_order_response_sbe,
            parse_order_status_report_sbe, parse_spot_instrument_json_with_fees,
            parse_spot_instrument_sbe_with_fees, parse_spot_trades_sbe_with_ts_init,
            should_warn_on_instrument_parse_error,
        },
        symbol::format_instrument_id,
        urls::get_http_base_url,
    },
    config::BinanceInstrumentProviderConfig,
    spot::{
        enums::{
            BinanceCancelReplaceMode, BinanceOrderResponseType, BinanceSpotOrderType,
            order_type_to_binance_spot, time_in_force_to_binance_spot,
        },
        sbe::{
            generated::symbol_status::SymbolStatus,
            spot::{
                ReadBuf, SBE_SCHEMA_ID, SBE_SCHEMA_VERSION,
                contingency_type::ContingencyType as SbeContingencyType,
                error_response_codec::{self, ErrorResponseDecoder},
                list_order_status::ListOrderStatus as SbeListOrderStatus,
                list_status_type::ListStatusType as SbeListStatusType,
                message_header_codec::MessageHeaderDecoder,
                order_side::OrderSide as SbeOrderSide,
                order_status::OrderStatus as SbeOrderStatus,
                order_type::OrderType as SbeOrderType,
                self_trade_prevention_mode::SelfTradePreventionMode as SbeSelfTradePreventionMode,
                time_in_force::TimeInForce as SbeTimeInForce,
            },
        },
    },
};

/// SBE schema header value (`X-MBX-SBE`) sent on Spot API requests.
///
/// Requests the current `3:5` schema. The decoder accepts any version within schema ID `3`
/// (see `parse::MessageHeader::validate`), so compatible responses continue to decode.
pub const SBE_SCHEMA_HEADER: &str = "3:5";

use crate::common::consts::{
    BINANCE_SAPI_PATH as SAPI_PATH, BINANCE_SPOT_API_PATH as SPOT_API_PATH,
};

/// Global rate limit key.
const BINANCE_GLOBAL_RATE_KEY: &str = "binance:spot:global";

/// Orders rate limit key prefix.
const BINANCE_ORDERS_RATE_KEY: &str = "binance:spot:orders";

struct RateLimitConfig {
    default_quota: Option<Quota>,
    keyed_quotas: Vec<(String, Quota)>,
    order_keys: Vec<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotAccountJson {
    #[serde(default)]
    maker_commission: i64,
    #[serde(default)]
    taker_commission: i64,
    #[serde(default)]
    buyer_commission: i64,
    #[serde(default)]
    seller_commission: i64,
    #[serde(default)]
    commission_rates: Option<SpotCommissionRatesJson>,
    can_trade: bool,
    can_withdraw: bool,
    can_deposit: bool,
    #[serde(default)]
    require_self_trade_prevention: bool,
    #[serde(default)]
    prevent_sor: bool,
    update_time: i64,
    account_type: String,
    balances: Vec<SpotBalanceJson>,
}

#[derive(Debug, Deserialize)]
struct SpotCommissionRatesJson {
    maker: String,
    taker: String,
    buyer: String,
    seller: String,
}

#[derive(Debug, Deserialize)]
struct SpotBalanceJson {
    asset: String,
    free: String,
    locked: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotOrderJson {
    symbol: String,
    order_id: i64,
    #[serde(default)]
    order_list_id: Option<i64>,
    client_order_id: String,
    #[serde(default)]
    orig_client_order_id: String,
    #[serde(default)]
    transact_time: i64,
    #[serde(default)]
    price: String,
    #[serde(default)]
    orig_qty: String,
    #[serde(default)]
    executed_qty: String,
    #[serde(default, rename = "cummulativeQuoteQty")]
    cummulative_quote_qty: String,
    status: BinanceOrderStatus,
    time_in_force: BinanceTimeInForce,
    #[serde(rename = "type")]
    order_type: BinanceSpotOrderType,
    side: BinanceSide,
    #[serde(default)]
    stop_price: String,
    #[serde(default)]
    iceberg_qty: String,
    #[serde(default)]
    time: i64,
    #[serde(default)]
    update_time: i64,
    #[serde(default)]
    is_working: bool,
    #[serde(default)]
    working_time: Option<i64>,
    #[serde(default)]
    orig_quote_order_qty: String,
    #[serde(default)]
    self_trade_prevention_mode: Option<BinanceSelfTradePreventionMode>,
    #[serde(default)]
    fills: Vec<SpotOrderFillJson>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotCancelOrderListJson {
    order_list_id: i64,
    contingency_type: String,
    list_status_type: String,
    list_order_status: String,
    list_client_order_id: String,
    transaction_time: i64,
    symbol: String,
    orders: Vec<OrderListOrder>,
    order_reports: Vec<SpotOrderJson>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotCancelReplaceJson {
    new_order_response: SpotOrderJson,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotOrderFillJson {
    price: String,
    qty: String,
    commission: String,
    commission_asset: String,
    #[serde(default)]
    trade_id: Option<i64>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotAccountTradeJson {
    symbol: String,
    id: i64,
    order_id: i64,
    #[serde(default)]
    order_list_id: Option<i64>,
    price: String,
    qty: String,
    quote_qty: String,
    commission: String,
    commission_asset: String,
    time: i64,
    is_buyer: bool,
    is_maker: bool,
    is_best_match: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotDepthJson {
    last_update_id: i64,
    bids: Vec<[String; 2]>,
    asks: Vec<[String; 2]>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotTradeJson {
    id: i64,
    price: String,
    qty: String,
    quote_qty: String,
    time: i64,
    is_buyer_maker: bool,
    is_best_match: bool,
}

#[derive(Debug, Deserialize)]
struct SpotAggTradeJson {
    #[serde(rename = "a")]
    id: i64,
    #[serde(rename = "p")]
    price: String,
    #[serde(rename = "q")]
    qty: String,
    #[serde(rename = "f")]
    first_trade_id: i64,
    #[serde(rename = "l")]
    last_trade_id: i64,
    #[serde(rename = "T")]
    time: i64,
    #[serde(rename = "m")]
    is_buyer_maker: bool,
    #[serde(rename = "M")]
    is_best_match: bool,
}

type SpotKlineJson = (
    i64,
    String,
    String,
    String,
    String,
    String,
    i64,
    String,
    i64,
    String,
    String,
    String,
);

/// Low-level HTTP client for Binance Spot REST API with SBE encoding.
///
/// Handles:
/// - Base URL resolution by environment.
/// - Ed25519 or HMAC-SHA256 signing for private endpoints.
/// - Rate limiting using Spot API quotas.
/// - SBE decoding to Binance-specific response types.
///
/// Methods are named to match Binance API endpoints and return
/// venue-specific types (decoded from SBE).
#[derive(Clone, Debug)]
pub struct BinanceRawSpotHttpClient {
    retry_manager: Arc<RetryManager<BinanceSpotHttpError>>,
    client: HttpClient,
    base_url: String,
    credential: Option<SigningCredential>,
    recv_window: Option<u64>,
    order_rate_keys: Vec<String>,
    json_responses: bool,
    depth_limit_max: u32,
    backoff: BinanceHttpBackoff,
    command_order_quota: Option<bool>,
}

impl BinanceRawSpotHttpClient {
    /// Returns whether signed requests can be made.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.credential.is_some()
    }

    /// Creates a new Binance Spot raw HTTP client.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying [`HttpClient`] fails to build.
    pub fn new(
        environment: BinanceEnvironment,
        api_key: Option<String>,
        api_secret: Option<String>,
        base_url_override: Option<String>,
        recv_window: Option<u64>,
        timeout_secs: Option<u64>,
        proxy_url: Option<String>,
    ) -> BinanceSpotHttpResult<Self> {
        Self::new_with_json_responses(
            environment,
            api_key,
            api_secret,
            base_url_override,
            recv_window,
            timeout_secs,
            proxy_url,
            false,
        )
    }

    /// Creates a raw Spot client with JSON responses instead of Global SBE responses.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying [`HttpClient`] fails to build.
    #[expect(clippy::too_many_arguments)]
    pub fn new_with_json_responses(
        environment: BinanceEnvironment,
        api_key: Option<String>,
        api_secret: Option<String>,
        base_url_override: Option<String>,
        recv_window: Option<u64>,
        timeout_secs: Option<u64>,
        proxy_url: Option<String>,
        json_responses: bool,
    ) -> BinanceSpotHttpResult<Self> {
        let RateLimitConfig {
            default_quota,
            keyed_quotas,
            order_keys,
        } = Self::rate_limit_config();

        let credential = match (api_key, api_secret) {
            (Some(key), Some(secret)) => Some(SigningCredential::new(key, secret)),
            (None, None) => None,
            _ => return Err(BinanceSpotHttpError::MissingCredentials),
        };

        let backoff = BinanceHttpBackoff::new(
            BinanceProductType::Spot,
            environment,
            base_url_override.as_deref(),
            proxy_url.as_deref(),
            credential.as_ref(),
        );

        let base_url = base_url_override.unwrap_or_else(|| {
            get_http_base_url(BinanceProductType::Spot, environment).to_string()
        });

        let is_us = Url::parse(&base_url)
            .is_ok_and(|url| url.origin().ascii_serialization() == BINANCE_US_SPOT_HTTP_URL);

        let depth_limit_max = if is_us {
            BINANCE_US_SPOT_DEPTH_MAX
        } else {
            BINANCE_SPOT_DEPTH_MAX
        };

        let headers = Self::default_headers(&credential, json_responses);

        let client = HttpClient::builder()
            .redirect_policy(HttpRedirectPolicy::Reject)
            .headers(headers)
            .header_keys(vec![
                BINANCE_API_KEY_HEADER.to_string(),
                BINANCE_RETRY_AFTER_HEADER.to_string(),
            ])
            .keyed_quotas(keyed_quotas)
            .maybe_default_quota(default_quota)
            .maybe_timeout_secs(timeout_secs)
            .maybe_proxy_url(proxy_url)
            .build()?;

        Ok(Self {
            retry_manager: Arc::new(RetryManager::new(crate::common::http::retry_config())),
            client,
            base_url,
            credential,
            recv_window,
            order_rate_keys: order_keys,
            json_responses,
            depth_limit_max,
            backoff,
            command_order_quota: None,
        })
    }

    /// Returns the SBE schema ID.
    #[must_use]
    pub const fn schema_id() -> u16 {
        SBE_SCHEMA_ID
    }

    /// Returns the SBE schema version.
    #[must_use]
    pub const fn schema_version() -> u16 {
        SBE_SCHEMA_VERSION
    }

    /// Performs a GET request and returns raw response bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn get<P>(&self, path: &str, params: Option<&P>) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        self.request(Method::GET, path, params, false, false).await
    }

    /// Performs a signed GET request and returns raw response bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn get_signed<P>(
        &self,
        path: &str,
        params: Option<&P>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        self.request(Method::GET, path, params, true, false).await
    }

    /// Performs a signed GET request and requests a JSON response.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn get_signed_json<P>(
        &self,
        path: &str,
        params: Option<&P>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        self.request_with_extra_headers(
            Method::GET,
            path,
            params,
            true,
            false,
            Some(HashMap::from([(
                "Accept".to_string(),
                "application/json".to_string(),
            )])),
            None,
        )
        .await
    }

    /// Performs a signed POST request and returns raw response bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn post_signed<P>(
        &self,
        path: &str,
        params: Option<&P>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        self.request(Method::POST, path, params, true, true).await
    }

    /// Performs a signed POST request and requests a JSON response.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn post_signed_json<P>(
        &self,
        path: &str,
        params: Option<&P>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        self.request_with_extra_headers(
            Method::POST,
            path,
            params,
            true,
            true,
            Some(HashMap::from([(
                "Accept".to_string(),
                "application/json".to_string(),
            )])),
            None,
        )
        .await
    }

    /// Performs a signed DELETE request and returns raw response bytes.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn delete_signed<P>(
        &self,
        path: &str,
        params: Option<&P>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        self.request(Method::DELETE, path, params, true, false)
            .await
    }

    /// Performs a signed DELETE request and requests a JSON response.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn delete_signed_json<P>(
        &self,
        path: &str,
        params: Option<&P>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        self.request_with_extra_headers(
            Method::DELETE,
            path,
            params,
            true,
            false,
            Some(HashMap::from([(
                "Accept".to_string(),
                "application/json".to_string(),
            )])),
            None,
        )
        .await
    }

    async fn request<P>(
        &self,
        method: Method,
        path: &str,
        params: Option<&P>,
        signed: bool,
        use_order_quota: bool,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        self.request_with_extra_headers(method, path, params, signed, use_order_quota, None, None)
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "REST admission carries the snapshot reservation through read retries"
    )]
    async fn request_with_extra_headers<P>(
        &self,
        method: Method,
        path: &str,
        params: Option<&P>,
        signed: bool,
        use_order_quota: bool,
        extra_headers: Option<HashMap<String, String>>,
        snapshot: Option<&SnapshotAdmission>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        let operation = || {
            self.request_with_extra_headers_once(
                method.clone(),
                path,
                params,
                signed,
                use_order_quota,
                extra_headers.clone(),
                snapshot,
            )
        };

        if method != Method::GET {
            return operation().await;
        }

        self.retry_manager
            .invocation(
                path,
                operation,
                |e| self.command_order_quota.is_none() && e.is_retryable(),
                |e| match e {
                    RetryError::Canceled => {
                        BinanceSpotHttpError::Canceled("HTTP requests canceled".to_string())
                    }
                    RetryError::OperationTimeout { timeout_ms } => {
                        BinanceSpotHttpError::Timeout(format!("Request exceeded {timeout_ms}ms"))
                    }
                    RetryError::InvalidConfiguration { message } => {
                        BinanceSpotHttpError::ValidationError(message)
                    }
                    e @ RetryError::ElapsedBudgetExceeded { .. } => {
                        BinanceSpotHttpError::RetryBudgetExceeded(e.to_string())
                    }
                },
            )
            .retry_delay(&BinanceSpotHttpError::retry_after)
            .execute()
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "REST admission carries the snapshot reservation through read retries"
    )]
    async fn request_with_extra_headers_once<P>(
        &self,
        method: Method,
        path: &str,
        params: Option<&P>,
        signed: bool,
        use_order_quota: bool,
        extra_headers: Option<HashMap<String, String>>,
        snapshot: Option<&SnapshotAdmission>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        let mut query = params
            .map(serde_urlencoded::to_string)
            .transpose()
            .map_err(|e| BinanceSpotHttpError::ValidationError(e.to_string()))?
            .unwrap_or_default();

        let mut headers = extra_headers.unwrap_or_default();

        let credential = if signed {
            Some(
                self.credential
                    .as_ref()
                    .ok_or(BinanceSpotHttpError::MissingCredentials)?,
            )
        } else {
            None
        };

        let permit = match snapshot {
            Some(snapshot) => Some(snapshot.acquire().await),
            None => None,
        };

        let keys = self.rate_limit_keys(&method, path, &query, use_order_quota);

        if !self
            .backoff
            .admit(
                &self.client,
                keys,
                use_order_quota || self.command_order_quota.unwrap_or(false),
                method == Method::GET && self.command_order_quota.is_none(),
            )
            .await
            .map_err(|e| BinanceSpotHttpError::ValidationError(e.to_string()))?
        {
            return Err(BinanceSpotHttpError::RateLimitBlocked);
        }

        if let Some(permit) = permit {
            permit.commit();
        }

        if let Some(cred) = credential {
            if !query.is_empty() {
                query.push('&');
            }

            let timestamp = Timestamp::now().as_millisecond();
            query.push_str(&format!("timestamp={timestamp}"));

            if let Some(recv_window) = self.recv_window {
                query.push_str(&format!("&recvWindow={recv_window}"));
            }

            let signature = Self::percent_encode(&cred.sign(&query));
            query.push_str(&format!("&signature={signature}"));
            headers.insert(
                BINANCE_API_KEY_HEADER.to_string(),
                cred.api_key().to_string(),
            );
        }

        let url = self.build_url(path, &query);

        let response = self
            .client
            .request(
                method,
                url,
                None::<&HashMap<String, Vec<String>>>,
                Some(headers),
                None,
                None,
                None,
            )
            .await?;

        if !response.status.is_success() {
            return self.parse_error_response(&response);
        }

        Ok(response.body.to_vec())
    }

    fn build_url(&self, path: &str, query: &str) -> String {
        let normalized_path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };

        let mut url = if normalized_path.starts_with(&format!("{SAPI_PATH}/")) {
            format!("{}{normalized_path}", self.base_url)
        } else {
            format!("{}{}{}", self.base_url, SPOT_API_PATH, normalized_path)
        };

        if !query.is_empty() {
            url.push('?');
            url.push_str(query);
        }
        url
    }

    fn rate_limit_keys(
        &self,
        method: &Method,
        path: &str,
        query: &str,
        use_orders: bool,
    ) -> BinanceHttpRateLimitKeys {
        let weight = request_weight_spot(method, path, query, self.depth_limit_max);

        BinanceHttpRateLimitKeys::new(
            BINANCE_GLOBAL_RATE_KEY,
            weight,
            &self.order_rate_keys,
            u32::from(use_orders),
        )
    }

    fn parse_error_response<T>(&self, response: &HttpResponse) -> BinanceSpotHttpResult<T> {
        let status = response.status.as_u16();
        let body = &response.body;
        let retry_after = crate::common::http::retry_after(&response.headers, Timestamp::now());

        // Binance may return JSON errors even when SBE was requested
        if let Ok(body_str) = std::str::from_utf8(body)
            && let Ok(err) = serde_json::from_str::<BinanceErrorResponse>(body_str)
        {
            self.backoff.observe(status, Some(err.code), retry_after);
            return Err(BinanceSpotHttpError::BinanceError {
                code: err.code,
                message: err.msg,
                status,
                retry_after,
            });
        }

        // Try to decode SBE error response
        if let Some((code, message)) = Self::try_decode_sbe_error(body) {
            self.backoff
                .observe(status, Some(i64::from(code)), retry_after);
            return Err(BinanceSpotHttpError::BinanceError {
                code: code.into(),
                message,
                status,
                retry_after,
            });
        }

        self.backoff.observe(status, None, retry_after);
        Err(BinanceSpotHttpError::UnexpectedStatus {
            status,
            body: hex::encode(body),
            retry_after,
        })
    }

    /// Attempts to decode an SBE error response.
    ///
    /// Returns Some((code, message)) if successfully decoded, None otherwise.
    fn try_decode_sbe_error(body: &[u8]) -> Option<(i16, String)> {
        const HEADER_LEN: usize = 8;
        if body.len() < HEADER_LEN + error_response_codec::SBE_BLOCK_LENGTH as usize {
            return None;
        }

        let buf = ReadBuf::new(body);

        // Decode message header
        let header = MessageHeaderDecoder::default().wrap(buf, 0);
        if header.template_id() != error_response_codec::SBE_TEMPLATE_ID {
            return None;
        }

        // Decode error response
        let mut decoder = ErrorResponseDecoder::default().header(header, 0);
        let code = decoder.code();

        // Decode the message string (VAR_DATA with 2-byte length prefix)
        let msg_coords = decoder.msg_decoder();
        let msg_bytes = decoder.msg_slice(msg_coords);
        let message = String::from_utf8_lossy(msg_bytes).into_owned();

        Some((code, message))
    }

    fn default_headers(
        credential: &Option<SigningCredential>,
        json_responses: bool,
    ) -> HashMap<String, String> {
        let mut headers: HashMap<String, String> =
            create_standard_nautilus_headers().into_iter().collect();

        if json_responses {
            headers.insert("Accept".to_string(), "application/json".to_string());
        } else {
            headers.insert("Accept".to_string(), "application/sbe".to_string());
            headers.insert("X-MBX-SBE".to_string(), SBE_SCHEMA_HEADER.to_string());
        }

        if let Some(cred) = credential {
            headers.insert(
                BINANCE_API_KEY_HEADER.to_string(),
                cred.api_key().to_string(),
            );
        }
        headers
    }

    fn rate_limit_config() -> RateLimitConfig {
        let quotas = BINANCE_SPOT_RATE_LIMITS;
        let mut keyed = Vec::new();
        let mut order_keys = Vec::new();
        let mut default = None;

        for quota in quotas {
            if let Some(q) = Self::quota_from(quota) {
                match quota.rate_limit_type {
                    BinanceRateLimitType::RequestWeight if default.is_none() => {
                        default = Some(q);
                    }
                    BinanceRateLimitType::Orders => {
                        let key = format!("{}:{:?}", BINANCE_ORDERS_RATE_KEY, quota.interval);
                        order_keys.push(key.clone());
                        keyed.push((key, q));
                    }
                    _ => {}
                }
            }
        }

        let default_quota = default.unwrap_or_else(|| {
            Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant")
        });

        keyed.push((BINANCE_GLOBAL_RATE_KEY.to_string(), default_quota));

        RateLimitConfig {
            default_quota: Some(default_quota),
            keyed_quotas: keyed,
            order_keys,
        }
    }

    fn quota_from(quota: &BinanceRateLimitQuota) -> Option<Quota> {
        let burst = NonZeroU32::new(quota.limit)?;
        match quota.interval {
            BinanceRateLimitInterval::Second => Quota::per_second(burst),
            BinanceRateLimitInterval::Minute => Some(Quota::per_minute(burst)),
            BinanceRateLimitInterval::Day => {
                Quota::with_period(std::time::Duration::from_secs(SECONDS_IN_DAY))
                    .map(|q| q.allow_burst(burst))
            }
            BinanceRateLimitInterval::Unknown => None,
        }
    }

    /// Tests connectivity to the API.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn ping(&self) -> BinanceSpotHttpResult<()> {
        let bytes = self.get("ping", None::<&()>).await?;
        parse::decode_ping(&bytes)?;
        Ok(())
    }

    /// Returns the server time in **microseconds** since epoch.
    ///
    /// Note: SBE provides microsecond precision vs JSON's milliseconds.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn server_time(&self) -> BinanceSpotHttpResult<i64> {
        if self.json_responses {
            #[derive(Deserialize)]
            #[serde(rename_all = "camelCase")]
            struct ServerTimeJson {
                server_time: i64,
            }

            let bytes = self.get_json("time", None::<&()>).await?;
            let response: ServerTimeJson = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            return millis_to_micros(response.server_time);
        }

        let bytes = self.get("time", None::<&()>).await?;
        let timestamp = parse::decode_server_time(&bytes)?;
        Ok(timestamp)
    }

    /// Returns exchange information including trading symbols.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn exchange_info(
        &self,
    ) -> BinanceSpotHttpResult<super::models::BinanceExchangeInfoSbe> {
        let bytes = self.get("exchangeInfo", None::<&()>).await?;
        let info = parse::decode_exchange_info(&bytes)?;
        Ok(info)
    }

    /// Returns JSON exchange information for endpoints that do not support SBE.
    ///
    /// # Errors
    ///
    /// Returns an error if the request or JSON decode fails.
    pub async fn exchange_info_json(&self) -> BinanceSpotHttpResult<BinanceExchangeInfoJson> {
        let bytes = self.get_json("exchangeInfo", None::<&()>).await?;
        serde_json::from_slice(&bytes).map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))
    }

    /// Returns order book depth for a symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn depth(&self, params: &DepthParams) -> BinanceSpotHttpResult<BinanceDepth> {
        self.depth_with_admission(params, None).await
    }

    pub(crate) async fn depth_paced(
        &self,
        params: &DepthParams,
        permit: SnapshotPermit,
    ) -> BinanceSpotHttpResult<BinanceDepth> {
        self.depth_with_admission(params, Some(&SnapshotAdmission::new(permit)))
            .await
    }

    async fn depth_with_admission(
        &self,
        params: &DepthParams,
        snapshot: Option<&SnapshotAdmission>,
    ) -> BinanceSpotHttpResult<BinanceDepth> {
        let headers = self
            .json_responses
            .then(|| HashMap::from([("Accept".to_string(), "application/json".to_string())]));
        let bytes = self
            .request_with_extra_headers(
                Method::GET,
                "depth",
                Some(params),
                false,
                false,
                headers,
                snapshot,
            )
            .await?;

        if self.json_responses {
            let response: SpotDepthJson = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            spot_depth_from_json(response)
        } else {
            Ok(parse::decode_depth(&bytes)?)
        }
    }

    /// Returns recent trades for a symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn trades(
        &self,
        symbol: &str,
        limit: Option<u32>,
    ) -> BinanceSpotHttpResult<BinanceTrades> {
        let params = TradesParams {
            symbol: symbol.to_string(),
            limit,
        };

        if self.json_responses {
            let bytes = self.get_json("trades", Some(&params)).await?;
            let response: Vec<SpotTradeJson> = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            spot_trades_from_json(response)
        } else {
            let bytes = self.get("trades", Some(&params)).await?;
            Ok(parse::decode_trades(&bytes)?)
        }
    }

    /// Returns aggregate trades for a symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the bounds are invalid or the request cannot be decoded.
    pub async fn agg_trades(
        &self,
        params: &AggTradesParams,
    ) -> BinanceSpotHttpResult<BinanceAggTrades> {
        if params
            .limit
            .is_some_and(|limit| limit > BINANCE_TRADE_LIMIT_MAX)
        {
            return Err(BinanceSpotHttpError::ValidationError(format!(
                "aggregate trade limit must not exceed {BINANCE_TRADE_LIMIT_MAX}"
            )));
        }

        if matches!((params.start_time, params.end_time), (Some(start), Some(end)) if start > end) {
            return Err(BinanceSpotHttpError::ValidationError(
                "aggregate trade startTime must not exceed endTime".to_string(),
            ));
        }

        if self.json_responses {
            let bytes = self.get_json("aggTrades", Some(params)).await?;
            let response: Vec<SpotAggTradeJson> = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            spot_agg_trades_from_json(response)
        } else {
            let bytes = self.get("aggTrades", Some(params)).await?;
            Ok(parse::decode_agg_trades(&bytes)?)
        }
    }

    /// Returns kline (candlestick) data for a symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be decoded.
    pub async fn klines(
        &self,
        symbol: &str,
        interval: &str,
        start_time: Option<i64>,
        end_time: Option<i64>,
        limit: Option<u32>,
    ) -> BinanceSpotHttpResult<BinanceKlines> {
        let (klines, error) = self
            .klines_with_partial(symbol, interval, start_time, end_time, limit)
            .await?;

        match error {
            Some(e) => Err(e),
            None => Ok(klines),
        }
    }

    async fn klines_with_partial(
        &self,
        symbol: &str,
        interval: &str,
        start_time: Option<i64>,
        end_time: Option<i64>,
        limit: Option<u32>,
    ) -> BinanceSpotHttpResult<(BinanceKlines, Option<BinanceSpotHttpError>)> {
        let params = KlinesParams {
            symbol: symbol.to_string(),
            interval: interval.to_string(),
            start_time,
            end_time,
            time_zone: None,
            limit,
        };

        if self.json_responses {
            let bytes = self.get_json("klines", Some(&params)).await?;
            let response: Vec<SpotKlineJson> = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            spot_klines_from_json(response)
        } else {
            let bytes = self.get("klines", Some(&params)).await?;
            let klines = parse::decode_klines(&bytes)?;
            Ok((klines, None))
        }
    }

    /// Performs a public GET request that returns JSON.
    async fn get_json<P>(&self, path: &str, params: Option<&P>) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        self.request_with_extra_headers(
            Method::GET,
            path,
            params,
            false,
            false,
            Some(HashMap::from([(
                "Accept".to_string(),
                "application/json".to_string(),
            )])),
            None,
        )
        .await
    }

    /// Returns 24-hour ticker price change statistics.
    ///
    /// If `symbol` is None, returns statistics for all symbols.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn ticker_24hr(
        &self,
        symbol: Option<&str>,
    ) -> BinanceSpotHttpResult<Vec<Ticker24hr>> {
        let params = symbol.map(TickerParams::for_symbol);
        let bytes = self.get_json("ticker/24hr", params.as_ref()).await?;

        // Single symbol returns object, multiple returns array
        if symbol.is_some() {
            let ticker: Ticker24hr = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            Ok(vec![ticker])
        } else {
            let tickers: Vec<Ticker24hr> = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            Ok(tickers)
        }
    }

    /// Returns latest price for a symbol or all symbols.
    ///
    /// If `symbol` is None, returns prices for all symbols.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn ticker_price(
        &self,
        symbol: Option<&str>,
    ) -> BinanceSpotHttpResult<Vec<TickerPrice>> {
        let params = symbol.map(TickerParams::for_symbol);
        let bytes = self.get_json("ticker/price", params.as_ref()).await?;

        // Single symbol returns object, multiple returns array
        if symbol.is_some() {
            let ticker: TickerPrice = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            Ok(vec![ticker])
        } else {
            let tickers: Vec<TickerPrice> = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            Ok(tickers)
        }
    }

    /// Returns best bid/ask price for a symbol or all symbols.
    ///
    /// If `symbol` is None, returns book ticker for all symbols.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn ticker_book(
        &self,
        symbol: Option<&str>,
    ) -> BinanceSpotHttpResult<Vec<BookTicker>> {
        let params = symbol.map(TickerParams::for_symbol);
        let bytes = self.get_json("ticker/bookTicker", params.as_ref()).await?;

        // Single symbol returns object, multiple returns array
        if symbol.is_some() {
            let ticker: BookTicker = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            Ok(vec![ticker])
        } else {
            let tickers: Vec<BookTicker> = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            Ok(tickers)
        }
    }

    /// Returns current average price for a symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn avg_price(&self, symbol: &str) -> BinanceSpotHttpResult<AvgPrice> {
        let params = AvgPriceParams::new(symbol);
        let bytes = self.get_json("avgPrice", Some(&params)).await?;

        let avg_price: AvgPrice = serde_json::from_slice(&bytes)
            .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
        Ok(avg_price)
    }

    /// Returns trading fee rates for symbols.
    ///
    /// If `symbol` is None, returns fee rates for all symbols.
    /// Uses SAPI endpoint (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn get_trade_fee(
        &self,
        symbol: Option<&str>,
    ) -> BinanceSpotHttpResult<Vec<TradeFee>> {
        let params = symbol.map(TradeFeeParams::for_symbol);
        let bytes = self
            .get_signed_sapi("asset/tradeFee", params.as_ref())
            .await?;

        let fees: Vec<TradeFee> = serde_json::from_slice(&bytes)
            .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
        Ok(fees)
    }

    /// Performs a signed GET request to SAPI endpoints (returns JSON).
    async fn get_signed_sapi<P>(
        &self,
        path: &str,
        params: Option<&P>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        let path = format!("{SAPI_PATH}/{}", path.trim_start_matches('/'));
        self.request(Method::GET, &path, params, true, false).await
    }

    /// Percent-encodes a string for use in URL query parameters.
    fn percent_encode(input: &str) -> String {
        let mut result = String::with_capacity(input.len() * 3);
        for byte in input.bytes() {
            match byte {
                // Unreserved characters (RFC 3986)
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                    result.push(byte as char);
                }
                _ => {
                    result.push('%');
                    result.push_str(&format!("{byte:02X}"));
                }
            }
        }
        result
    }

    /// Submits multiple orders in a single request (up to 5 orders).
    ///
    /// Each order in the batch is processed independently. The response contains
    /// the result for each order, which can be either a success or an error.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the request fails, or JSON parsing fails.
    /// Individual order failures are returned in the response array as `BatchOrderResult::Error`.
    pub async fn batch_submit_orders(
        &self,
        orders: &[BatchOrderItem],
    ) -> BinanceSpotHttpResult<Vec<BatchOrderResult>> {
        if orders.is_empty() {
            return Ok(Vec::new());
        }

        if orders.len() > 5 {
            return Err(BinanceSpotHttpError::ValidationError(
                "Batch order limit is 5 orders maximum".to_string(),
            ));
        }

        let batch_json = serde_json::to_string(orders)
            .map_err(|e| BinanceSpotHttpError::ValidationError(e.to_string()))?;

        let bytes = self
            .batch_request(Method::POST, "batchOrders", &batch_json)
            .await?;

        let results: Vec<BatchOrderResult> = serde_json::from_slice(&bytes)
            .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;

        Ok(results)
    }

    /// Cancels multiple orders in a single request (up to 5 orders).
    ///
    /// Each cancel in the batch is processed independently. The response contains
    /// the result for each cancel, which can be either a success or an error.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the request fails, or JSON parsing fails.
    /// Individual cancel failures are returned in the response array as `BatchCancelResult::Error`.
    pub async fn batch_cancel_orders(
        &self,
        cancels: &[BatchCancelItem],
    ) -> BinanceSpotHttpResult<Vec<BatchCancelResult>> {
        if cancels.is_empty() {
            return Ok(Vec::new());
        }

        if cancels.len() > 5 {
            return Err(BinanceSpotHttpError::ValidationError(
                "Batch cancel limit is 5 orders maximum".to_string(),
            ));
        }

        let batch_json = serde_json::to_string(cancels)
            .map_err(|e| BinanceSpotHttpError::ValidationError(e.to_string()))?;

        let bytes = self
            .batch_request(Method::DELETE, "batchOrders", &batch_json)
            .await?;

        let results: Vec<BatchCancelResult> = serde_json::from_slice(&bytes)
            .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;

        Ok(results)
    }

    /// Performs a signed batch request with the batchOrders parameter.
    async fn batch_request(
        &self,
        method: Method,
        path: &str,
        batch_json: &str,
    ) -> BinanceSpotHttpResult<Vec<u8>> {
        let cred = self
            .credential
            .as_ref()
            .ok_or(BinanceSpotHttpError::MissingCredentials)?;

        let encoded_batch = Self::percent_encode(batch_json);
        let use_order_quota = method == Method::POST;
        let keys = self.rate_limit_keys(&method, path, "", use_order_quota);

        if !self
            .backoff
            .admit(&self.client, keys, use_order_quota, false)
            .await
            .map_err(|e| BinanceSpotHttpError::ValidationError(e.to_string()))?
        {
            return Err(BinanceSpotHttpError::RateLimitBlocked);
        }

        let timestamp = Timestamp::now().as_millisecond();
        let mut query = format!("batchOrders={encoded_batch}&timestamp={timestamp}");

        if let Some(recv_window) = self.recv_window {
            query.push_str(&format!("&recvWindow={recv_window}"));
        }

        let signature = Self::percent_encode(&cred.sign(&query));
        query.push_str(&format!("&signature={signature}"));

        let url = self.build_url(path, &query);

        let mut headers = HashMap::new();
        headers.insert(
            BINANCE_API_KEY_HEADER.to_string(),
            cred.api_key().to_string(),
        );

        let response = self
            .client
            .request(
                method,
                url,
                None::<&HashMap<String, Vec<String>>>,
                Some(headers),
                None,
                None,
                None,
            )
            .await?;

        if !response.status.is_success() {
            return self.parse_error_response(&response);
        }

        Ok(response.body.to_vec())
    }

    /// Returns account information including balances.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn account(
        &self,
        params: &AccountInfoParams,
    ) -> BinanceSpotHttpResult<BinanceAccountInfo> {
        if self.json_responses {
            let bytes = self.get_signed_json("account", Some(params)).await?;
            let response: SpotAccountJson = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            spot_account_from_json(response)
        } else {
            let bytes = self.get_signed("account", Some(params)).await?;
            Ok(parse::decode_account(&bytes)?)
        }
    }

    /// Returns account-specific commission rates for one symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the request fails, or JSON is malformed.
    pub async fn account_commission(
        &self,
        symbol: &str,
    ) -> BinanceSpotHttpResult<BinanceAccountCommission> {
        let params = AccountCommissionParams::new(symbol);
        let bytes = self
            .get_signed_json("account/commission", Some(&params))
            .await?;
        serde_json::from_slice(&bytes).map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))
    }

    /// Returns the minimal JSON account commission view used by Binance US.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the request fails, or JSON is malformed.
    pub async fn account_rates_json(&self) -> BinanceSpotHttpResult<BinanceAccountRatesJson> {
        let params = AccountInfoParams::default();
        let bytes = self.get_signed_json("account", Some(&params)).await?;
        serde_json::from_slice(&bytes).map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))
    }

    /// Returns account trade history for a symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn account_trades(
        &self,
        symbol: &str,
        order_id: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        limit: Option<u32>,
    ) -> BinanceSpotHttpResult<Vec<BinanceAccountTrade>> {
        self.account_trades_with_cursor(symbol, order_id, start_time, end_time, None, limit)
            .await
    }

    async fn account_trades_with_cursor(
        &self,
        symbol: &str,
        order_id: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        from_id: Option<i64>,
        limit: Option<u32>,
    ) -> BinanceSpotHttpResult<Vec<BinanceAccountTrade>> {
        let params = AccountTradesParams {
            symbol: symbol.to_string(),
            order_id,
            start_time,
            end_time,
            from_id,
            limit,
        };

        if self.json_responses {
            let bytes = self.get_signed_json("myTrades", Some(&params)).await?;
            let response: Vec<SpotAccountTradeJson> = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            response
                .into_iter()
                .map(spot_account_trade_from_json)
                .collect()
        } else {
            let bytes = self.get_signed("myTrades", Some(&params)).await?;
            Ok(parse::decode_account_trades(&bytes)?)
        }
    }

    /// Queries an order's status.
    ///
    /// Either `order_id` or `client_order_id` must be provided.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn query_order(
        &self,
        symbol: &str,
        order_id: Option<i64>,
        client_order_id: Option<&str>,
    ) -> BinanceSpotHttpResult<BinanceOrderResponse> {
        let Some(legacy) = client_order_id
            .and_then(|id| legacy_client_order_id(id, BINANCE_NAUTILUS_SPOT_BROKER_ID))
        else {
            return self
                .query_order_exact(symbol, order_id, client_order_id)
                .await;
        };

        if order_id.is_some() {
            return self.query_order_exact(symbol, order_id, None).await;
        }

        let current = self.query_order_exact(symbol, None, client_order_id).await;
        if let Err(e) = &current
            && !matches!(
                e,
                BinanceSpotHttpError::BinanceError {
                    code: BINANCE_NO_SUCH_ORDER_CODE,
                    ..
                }
            )
        {
            return current;
        }

        let historical = self.query_order_exact(symbol, None, Some(&legacy)).await;
        match (current, historical) {
            (Ok(current), Ok(historical)) if current.order_id != historical.order_id => {
                Err(BinanceSpotHttpError::ValidationError(
                    "Ambiguous historical client order ID".to_string(),
                ))
            }
            (Ok(current), Ok(_)) => Ok(current),
            (
                Ok(current),
                Err(BinanceSpotHttpError::BinanceError {
                    code: BINANCE_NO_SUCH_ORDER_CODE,
                    ..
                }),
            ) => Ok(current),
            (Err(_), Ok(historical)) => Ok(historical),
            (_, Err(e)) => Err(e),
        }
    }

    pub(in crate::spot) async fn query_order_exact(
        &self,
        symbol: &str,
        order_id: Option<i64>,
        client_order_id: Option<&str>,
    ) -> BinanceSpotHttpResult<BinanceOrderResponse> {
        let params = QueryOrderParams {
            symbol: symbol.to_string(),
            order_id,
            orig_client_order_id: client_order_id.map(|s| s.to_string()),
        };

        if self.json_responses {
            let bytes = self.get_signed_json("order", Some(&params)).await?;
            let response: SpotOrderJson = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            spot_order_from_json(response)
        } else {
            let bytes = self.get_signed("order", Some(&params)).await?;
            Ok(parse::decode_order(&bytes)?)
        }
    }

    /// Returns all open orders for a symbol or all symbols.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn open_orders(
        &self,
        symbol: Option<&str>,
    ) -> BinanceSpotHttpResult<Vec<BinanceOrderResponse>> {
        let params = OpenOrdersParams {
            symbol: symbol.map(|s| s.to_string()),
        };

        if self.json_responses {
            let bytes = self.get_signed_json("openOrders", Some(&params)).await?;
            let response: Vec<SpotOrderJson> = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            response.into_iter().map(spot_order_from_json).collect()
        } else {
            let bytes = self.get_signed("openOrders", Some(&params)).await?;
            Ok(parse::decode_orders(&bytes)?)
        }
    }

    /// Returns all orders (including closed) for a symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn all_orders(
        &self,
        symbol: &str,
        start_time: Option<i64>,
        end_time: Option<i64>,
        limit: Option<u32>,
    ) -> BinanceSpotHttpResult<Vec<BinanceOrderResponse>> {
        self.all_orders_with_cursor(symbol, None, start_time, end_time, limit)
            .await
    }

    pub(in crate::spot) async fn all_orders_with_cursor(
        &self,
        symbol: &str,
        order_id: Option<i64>,
        start_time: Option<i64>,
        end_time: Option<i64>,
        limit: Option<u32>,
    ) -> BinanceSpotHttpResult<Vec<BinanceOrderResponse>> {
        let params = AllOrdersParams {
            symbol: symbol.to_string(),
            order_id,
            start_time,
            end_time,
            limit,
        };

        if self.json_responses {
            let bytes = self.get_signed_json("allOrders", Some(&params)).await?;
            let response: Vec<SpotOrderJson> = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            response.into_iter().map(spot_order_from_json).collect()
        } else {
            let bytes = self.get_signed("allOrders", Some(&params)).await?;
            Ok(parse::decode_orders(&bytes)?)
        }
    }

    /// Performs a signed POST request for order operations.
    async fn post_order<P>(&self, path: &str, params: Option<&P>) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        if self.json_responses {
            self.post_signed_json(path, params).await
        } else {
            self.post_signed(path, params).await
        }
    }

    /// Performs a signed DELETE request for cancel operations.
    async fn delete_order<P>(
        &self,
        path: &str,
        params: Option<&P>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        if self.json_responses {
            self.delete_signed_json(path, params).await
        } else {
            self.delete_signed(path, params).await
        }
    }

    /// Creates a new order.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn new_order(
        &self,
        symbol: &str,
        side: BinanceSide,
        order_type: BinanceSpotOrderType,
        time_in_force: Option<BinanceTimeInForce>,
        quantity: Option<&str>,
        price: Option<&str>,
        client_order_id: Option<&str>,
        stop_price: Option<&str>,
    ) -> BinanceSpotHttpResult<BinanceNewOrderResponse> {
        let params = NewOrderParams {
            symbol: symbol.to_string(),
            side,
            order_type,
            time_in_force,
            quantity: quantity.map(|s| s.to_string()),
            quote_order_qty: None,
            price: price.map(|s| s.to_string()),
            new_client_order_id: client_order_id.map(|s| s.to_string()),
            stop_price: stop_price.map(|s| s.to_string()),
            trailing_delta: None,
            iceberg_qty: None,
            new_order_resp_type: Some(BinanceOrderResponseType::Full),
            self_trade_prevention_mode: None,
            strategy_id: None,
            strategy_type: None,
        };

        self.place_order(&params).await
    }

    /// Creates a new order with full parameter support.
    ///
    /// Extends [`new_order`](Self::new_order) with `quote_order_qty` (for market
    /// orders denominated in quote currency) and `iceberg_qty` (display
    /// quantity for iceberg orders).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn new_order_full(
        &self,
        symbol: &str,
        side: BinanceSide,
        order_type: BinanceSpotOrderType,
        time_in_force: Option<BinanceTimeInForce>,
        quantity: Option<&str>,
        quote_order_qty: Option<&str>,
        price: Option<&str>,
        client_order_id: Option<&str>,
        stop_price: Option<&str>,
        iceberg_qty: Option<&str>,
    ) -> BinanceSpotHttpResult<BinanceNewOrderResponse> {
        let params = NewOrderParams {
            symbol: symbol.to_string(),
            side,
            order_type,
            time_in_force,
            quantity: quantity.map(|s| s.to_string()),
            quote_order_qty: quote_order_qty.map(|s| s.to_string()),
            price: price.map(|s| s.to_string()),
            new_client_order_id: client_order_id.map(|s| s.to_string()),
            stop_price: stop_price.map(|s| s.to_string()),
            trailing_delta: None,
            iceberg_qty: iceberg_qty.map(|s| s.to_string()),
            new_order_resp_type: Some(BinanceOrderResponseType::Full),
            self_trade_prevention_mode: None,
            strategy_id: None,
            strategy_type: None,
        };

        self.place_order(&params).await
    }

    pub(crate) async fn place_order(
        &self,
        params: &NewOrderParams,
    ) -> BinanceSpotHttpResult<BinanceNewOrderResponse> {
        let bytes = self.post_order("order", Some(params)).await?;
        self.decode_new_order_response(&bytes)
    }

    /// Creates a new OCO order list.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or JSON decoding fails.
    pub async fn new_oco_order_list(
        &self,
        params: &NewOcoOrderListParams,
    ) -> BinanceSpotHttpResult<NewOcoOrderListResponse> {
        let bytes = self.post_signed_json("orderList/oco", Some(params)).await?;
        serde_json::from_slice(&bytes).map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))
    }

    /// Cancels an existing order and places a new order atomically.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn cancel_replace_order(
        &self,
        symbol: &str,
        side: BinanceSide,
        order_type: BinanceSpotOrderType,
        time_in_force: Option<BinanceTimeInForce>,
        quantity: Option<&str>,
        price: Option<&str>,
        cancel_order_id: Option<i64>,
        cancel_client_order_id: Option<&str>,
        cancel_new_client_order_id: Option<&str>,
        new_client_order_id: Option<&str>,
    ) -> BinanceSpotHttpResult<BinanceNewOrderResponse> {
        let mut params = CancelReplaceOrderParams {
            symbol: symbol.to_string(),
            side,
            order_type,
            cancel_replace_mode: BinanceCancelReplaceMode::StopOnFailure,
            time_in_force,
            quantity: quantity.map(|s| s.to_string()),
            quote_order_qty: None,
            price: price.map(|s| s.to_string()),
            cancel_order_id,
            cancel_orig_client_order_id: cancel_client_order_id.map(|s| s.to_string()),
            cancel_new_client_order_id: cancel_new_client_order_id.map(|s| s.to_string()),
            new_client_order_id: new_client_order_id.map(|s| s.to_string()),
            stop_price: None,
            trailing_delta: None,
            iceberg_qty: None,
            new_order_resp_type: Some(BinanceOrderResponseType::Full),
            self_trade_prevention_mode: None,
        };

        self.resolve_cancel_replace(&mut params).await?;
        let bytes = self
            .post_order("order/cancelReplace", Some(&params))
            .await?;

        if self.json_responses {
            let response: SpotCancelReplaceJson = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            spot_new_order_from_json(response.new_order_response)
        } else {
            Ok(parse::decode_cancel_replace(&bytes)?)
        }
    }

    pub(crate) async fn resolve_cancel_replace(
        &self,
        params: &mut CancelReplaceOrderParams,
    ) -> BinanceSpotHttpResult<()> {
        let replacement = params
            .new_client_order_id
            .as_deref()
            .and_then(|id| legacy_client_order_id(id, BINANCE_NAUTILUS_SPOT_BROKER_ID));
        let historical = params
            .cancel_orig_client_order_id
            .as_deref()
            .and_then(|id| legacy_client_order_id(id, BINANCE_NAUTILUS_SPOT_BROKER_ID));

        if replacement.is_none() && historical.is_none() {
            return Ok(());
        }

        let order = self
            .for_command(true)
            .query_order(
                &params.symbol,
                params.cancel_order_id,
                params.cancel_orig_client_order_id.as_deref(),
            )
            .await
            .map_err(|e| {
                BinanceSpotHttpError::ValidationError(format!(
                    "Cancel-replace identity lookup failed before submission: {e}"
                ))
            })?;

        params.cancel_order_id = Some(order.order_id);
        params.cancel_orig_client_order_id = None;

        if let Some(replacement) = replacement {
            let original =
                decode_client_order_id(&order.client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID)
                    .map_err(|e| BinanceSpotHttpError::ValidationError(e.to_string()))?;

            if original.as_str() == replacement {
                // Changing the wire ID would make later lookups ambiguous
                params.new_client_order_id = Some(order.client_order_id);
            }
        }

        Ok(())
    }

    /// Cancels an existing order.
    ///
    /// Either `order_id` or `client_order_id` must be provided.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn cancel_order(
        &self,
        symbol: &str,
        order_id: Option<i64>,
        client_order_id: Option<&str>,
    ) -> BinanceSpotHttpResult<BinanceCancelOrderResponse> {
        let (order, _) = self
            .cancel_order_responses(symbol, order_id, client_order_id)
            .await?;
        Ok(order)
    }

    async fn cancel_order_responses(
        &self,
        symbol: &str,
        order_id: Option<i64>,
        client_order_id: Option<&str>,
    ) -> BinanceSpotHttpResult<(
        BinanceCancelOrderResponse,
        Option<BinanceCancelOrderListResponse>,
    )> {
        let mut params = match (order_id, client_order_id) {
            (Some(id), _) => CancelOrderParams::by_order_id(symbol, id),
            (None, Some(id)) => CancelOrderParams::by_client_order_id(symbol, id.to_string()),
            (None, None) => {
                return Err(BinanceSpotHttpError::ValidationError(
                    "Either order_id or client_order_id must be provided".to_string(),
                ));
            }
        };

        let resolved_client_id = self.resolve_cancel_order(&mut params).await?;
        self.cancel_order_with_params(&params, resolved_client_id.as_deref())
            .await
    }

    pub(in crate::spot) async fn cancel_order_with_params(
        &self,
        params: &CancelOrderParams,
        resolved_client_id: Option<&str>,
    ) -> BinanceSpotHttpResult<(
        BinanceCancelOrderResponse,
        Option<BinanceCancelOrderListResponse>,
    )> {
        let bytes = self.delete_order("order", Some(params)).await?;
        let response = if self.json_responses {
            let response = serde_json::from_slice(&bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            spot_cancel_order_or_list_from_json(response)?
        } else {
            parse::decode_cancel_order_or_list(&bytes)?
        };

        match response {
            BinanceCancelOpenOrdersResponse::Order(response) => Ok((response, None)),
            BinanceCancelOpenOrdersResponse::OrderList(response) => {
                let child = canceled_list_child(&response, params, resolved_client_id)?.clone();
                Ok((child, Some(response)))
            }
        }
    }

    pub(crate) async fn resolve_cancel_order(
        &self,
        params: &mut CancelOrderParams,
    ) -> BinanceSpotHttpResult<Option<String>> {
        let Some((id, legacy)) = params.orig_client_order_id.as_deref().and_then(|id| {
            legacy_client_order_id(id, BINANCE_NAUTILUS_SPOT_BROKER_ID).map(|legacy| (id, legacy))
        }) else {
            return Ok(None);
        };

        let resolved_client_id = if params.order_id.is_none() {
            let order = self
                .for_command(false)
                .query_order(&params.symbol, None, Some(id))
                .await
                .map_err(|e| {
                    BinanceSpotHttpError::ValidationError(format!(
                        "Cancel identity lookup failed before submission: {e}"
                    ))
                })?;

            if order.symbol != params.symbol
                || (order.client_order_id != id && order.client_order_id != legacy)
                || order.order_id < 0
            {
                return Err(BinanceSpotHttpError::ValidationError(
                    "Cancel identity lookup returned a different order".to_string(),
                ));
            }

            params.order_id = Some(order.order_id);
            Some(order.client_order_id)
        } else {
            params.orig_client_order_id.take()
        };

        params.orig_client_order_id = None;
        Ok(resolved_client_id)
    }

    pub(in crate::spot) fn for_command(&self, use_order_quota: bool) -> Self {
        Self {
            command_order_quota: Some(use_order_quota),
            ..self.clone()
        }
    }

    /// Cancels all open orders for a symbol.
    ///
    /// Returns one response per ordinary order and order-list child.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn cancel_open_orders(
        &self,
        symbol: &str,
    ) -> BinanceSpotHttpResult<Vec<BinanceCancelOrderResponse>> {
        Ok(self
            .cancel_open_order_responses(symbol)
            .await?
            .into_iter()
            .flat_map(|response| match response {
                BinanceCancelOpenOrdersResponse::Order(response) => vec![response],
                BinanceCancelOpenOrdersResponse::OrderList(response) => response.order_reports,
            })
            .collect())
    }

    /// Cancels all open orders for a symbol and preserves order-list responses.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn cancel_open_order_responses(
        &self,
        symbol: &str,
    ) -> BinanceSpotHttpResult<Vec<BinanceCancelOpenOrdersResponse>> {
        let params = CancelOpenOrdersParams::new(symbol.to_string());
        let bytes = self.delete_order("openOrders", Some(&params)).await?;
        if self.json_responses {
            spot_cancel_open_orders_from_json(&bytes)
        } else {
            Ok(parse::decode_cancel_open_orders(&bytes)?)
        }
    }

    fn decode_new_order_response(
        &self,
        bytes: &[u8],
    ) -> BinanceSpotHttpResult<BinanceNewOrderResponse> {
        if self.json_responses {
            let response: SpotOrderJson = serde_json::from_slice(bytes)
                .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
            spot_new_order_from_json(response)
        } else {
            Ok(parse::decode_new_order_full(bytes)?)
        }
    }

    /// Performs an API-key authenticated request (no signature) that returns JSON.
    async fn request_with_api_key<P>(
        &self,
        method: Method,
        path: &str,
        params: Option<&P>,
    ) -> BinanceSpotHttpResult<Vec<u8>>
    where
        P: Serialize + ?Sized,
    {
        let cred = self
            .credential
            .as_ref()
            .ok_or(BinanceSpotHttpError::MissingCredentials)?;

        let keys = BinanceHttpRateLimitKeys::new(BINANCE_GLOBAL_RATE_KEY, 1, &[], 0);

        if !self
            .backoff
            .admit(
                &self.client,
                keys,
                false,
                method == Method::GET && self.command_order_quota.is_none(),
            )
            .await
            .map_err(|e| BinanceSpotHttpError::ValidationError(e.to_string()))?
        {
            return Err(BinanceSpotHttpError::RateLimitBlocked);
        }

        let query = params
            .map(serde_urlencoded::to_string)
            .transpose()
            .map_err(|e| BinanceSpotHttpError::ValidationError(e.to_string()))?
            .unwrap_or_default();

        let url = self.build_url(path, &query);

        let mut headers = HashMap::new();
        headers.insert(
            BINANCE_API_KEY_HEADER.to_string(),
            cred.api_key().to_string(),
        );

        let response = self
            .client
            .request(
                method,
                url,
                None::<&HashMap<String, Vec<String>>>,
                Some(headers),
                None,
                None,
                None,
            )
            .await?;

        if !response.status.is_success() {
            return self.parse_error_response(&response);
        }

        Ok(response.body.to_vec())
    }

    /// Creates a new listen key for the user data stream.
    ///
    /// Listen keys are valid for 60 minutes. Use `extend_listen_key` to keep
    /// the stream alive.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn create_listen_key(&self) -> BinanceSpotHttpResult<ListenKeyResponse> {
        let bytes = self
            .request_with_api_key(Method::POST, "userDataStream", None::<&()>)
            .await?;

        let response: ListenKeyResponse = serde_json::from_slice(&bytes)
            .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;

        Ok(response)
    }

    /// Extends the validity of a listen key by 60 minutes.
    ///
    /// Should be called periodically to keep the user data stream alive.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn extend_listen_key(&self, listen_key: &str) -> BinanceSpotHttpResult<()> {
        let params = ListenKeyParams::new(listen_key);
        self.request_with_api_key(Method::PUT, "userDataStream", Some(&params))
            .await?;
        Ok(())
    }

    /// Closes a listen key, terminating the user data stream.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing or the request fails.
    pub async fn close_listen_key(&self, listen_key: &str) -> BinanceSpotHttpResult<()> {
        let params = ListenKeyParams::new(listen_key);
        self.request_with_api_key(Method::DELETE, "userDataStream", Some(&params))
            .await?;
        Ok(())
    }
}

fn spot_depth_from_json(response: SpotDepthJson) -> BinanceSpotHttpResult<BinanceDepth> {
    let price_scale = decimal_common_scale(
        response
            .bids
            .iter()
            .chain(&response.asks)
            .map(|level| level[0].as_str()),
    )?;
    let qty_scale = decimal_common_scale(
        response
            .bids
            .iter()
            .chain(&response.asks)
            .map(|level| level[1].as_str()),
    )?;
    let parse_levels = |levels: Vec<[String; 2]>| {
        levels
            .into_iter()
            .map(|level| {
                Ok(BinancePriceLevel {
                    price_mantissa: decimal_mantissa(&level[0], price_scale)?,
                    qty_mantissa: decimal_mantissa(&level[1], qty_scale)?,
                })
            })
            .collect::<BinanceSpotHttpResult<Vec<_>>>()
    };

    Ok(BinanceDepth {
        last_update_id: response.last_update_id,
        price_exponent: decimal_exponent(price_scale)?,
        qty_exponent: decimal_exponent(qty_scale)?,
        bids: parse_levels(response.bids)?,
        asks: parse_levels(response.asks)?,
    })
}

fn spot_trades_from_json(response: Vec<SpotTradeJson>) -> BinanceSpotHttpResult<BinanceTrades> {
    let price_scale = decimal_common_scale(
        response
            .iter()
            .flat_map(|trade| [trade.price.as_str(), trade.quote_qty.as_str()]),
    )?;
    let qty_scale = decimal_common_scale(response.iter().map(|trade| trade.qty.as_str()))?;
    let trades = response
        .into_iter()
        .map(|trade| {
            Ok(BinanceTrade {
                id: trade.id,
                price_mantissa: decimal_mantissa(&trade.price, price_scale)?,
                qty_mantissa: decimal_mantissa(&trade.qty, qty_scale)?,
                quote_qty_mantissa: decimal_mantissa(&trade.quote_qty, price_scale)?,
                time: millis_to_micros(trade.time)?,
                is_buyer_maker: trade.is_buyer_maker,
                is_best_match: trade.is_best_match,
            })
        })
        .collect::<BinanceSpotHttpResult<Vec<_>>>()?;

    Ok(BinanceTrades {
        price_exponent: decimal_exponent(price_scale)?,
        qty_exponent: decimal_exponent(qty_scale)?,
        trades,
    })
}

fn spot_agg_trades_from_json(
    response: Vec<SpotAggTradeJson>,
) -> BinanceSpotHttpResult<BinanceAggTrades> {
    let price_scale = decimal_common_scale(response.iter().map(|trade| trade.price.as_str()))?;
    let qty_scale = decimal_common_scale(response.iter().map(|trade| trade.qty.as_str()))?;
    let trades = response
        .into_iter()
        .map(|trade| {
            Ok(BinanceAggTrade {
                id: trade.id,
                price_mantissa: decimal_mantissa(&trade.price, price_scale)?,
                qty_mantissa: decimal_mantissa(&trade.qty, qty_scale)?,
                first_trade_id: trade.first_trade_id,
                last_trade_id: trade.last_trade_id,
                time: millis_to_micros(trade.time)?,
                is_buyer_maker: trade.is_buyer_maker,
                is_best_match: trade.is_best_match,
            })
        })
        .collect::<BinanceSpotHttpResult<Vec<_>>>()?;

    Ok(BinanceAggTrades {
        price_exponent: decimal_exponent(price_scale)?,
        qty_exponent: decimal_exponent(qty_scale)?,
        trades,
    })
}

fn spot_klines_from_json(
    response: Vec<SpotKlineJson>,
) -> BinanceSpotHttpResult<(BinanceKlines, Option<BinanceSpotHttpError>)> {
    let mut price_scale = 0;
    let mut qty_scale = 0;
    let mut valid_rows = 0;

    // Preserve batch scales for the rows before the first invalid decimal
    let scale_error = response
        .iter()
        .try_for_each(|kline| {
            let prices = decimal_common_scale([
                kline.1.as_str(),
                kline.2.as_str(),
                kline.3.as_str(),
                kline.4.as_str(),
                kline.7.as_str(),
                kline.10.as_str(),
            ])?;
            let quantities = decimal_common_scale([kline.5.as_str(), kline.9.as_str()])?;
            price_scale = price_scale.max(prices);
            qty_scale = qty_scale.max(quantities);
            valid_rows += 1;
            Ok(())
        })
        .err();

    let mut klines = Vec::with_capacity(valid_rows);

    let error = response
        .into_iter()
        .take(valid_rows)
        .try_for_each(|kline| {
            let volume = decimal_i128_bytes(&kline.5, qty_scale)?;
            let quote_volume = decimal_i128_bytes(&kline.7, price_scale)?;
            let taker_buy_base_volume = decimal_i128_bytes(&kline.9, qty_scale)?;
            let taker_buy_quote_volume = decimal_i128_bytes(&kline.10, price_scale)?;

            let kline = BinanceKline {
                open_time: millis_to_micros(kline.0)?,
                open_price: decimal_mantissa(&kline.1, price_scale)?,
                high_price: decimal_mantissa(&kline.2, price_scale)?,
                low_price: decimal_mantissa(&kline.3, price_scale)?,
                close_price: decimal_mantissa(&kline.4, price_scale)?,
                volume,
                close_time: millis_to_micros(kline.6)?,
                quote_volume,
                num_trades: kline.8,
                taker_buy_base_volume,
                taker_buy_quote_volume,
            };

            klines.push(kline);
            Ok(())
        })
        .err()
        .or(scale_error);

    let klines = BinanceKlines {
        price_exponent: decimal_exponent(price_scale)?,
        qty_exponent: decimal_exponent(qty_scale)?,
        klines,
    };

    Ok((klines, error))
}

fn decimal_i128_bytes(value: &str, scale: u32) -> BinanceSpotHttpResult<[u8; 16]> {
    let mut decimal = Decimal::from_str_exact(value)
        .map_err(|e| BinanceSpotHttpError::ResponseParseError(e.to_string()))?;
    decimal.rescale(scale);
    Ok(decimal.mantissa().to_le_bytes())
}

fn spot_account_from_json(response: SpotAccountJson) -> BinanceSpotHttpResult<BinanceAccountInfo> {
    let commission_rates = response.commission_rates.map_or_else(
        || {
            [
                Decimal::new(response.maker_commission, 4).to_string(),
                Decimal::new(response.taker_commission, 4).to_string(),
                Decimal::new(response.buyer_commission, 4).to_string(),
                Decimal::new(response.seller_commission, 4).to_string(),
            ]
        },
        |rates| [rates.maker, rates.taker, rates.buyer, rates.seller],
    );
    let commission_scale = decimal_common_scale(commission_rates.iter().map(String::as_str))?;
    let balances = response
        .balances
        .into_iter()
        .map(|balance| {
            let scale = decimal_common_scale([balance.free.as_str(), balance.locked.as_str()])?;
            Ok(BinanceBalance {
                asset: balance.asset,
                free_mantissa: decimal_mantissa(&balance.free, scale)?,
                locked_mantissa: decimal_mantissa(&balance.locked, scale)?,
                exponent: decimal_exponent(scale)?,
            })
        })
        .collect::<BinanceSpotHttpResult<Vec<_>>>()?;

    Ok(BinanceAccountInfo {
        commission_exponent: decimal_exponent(commission_scale)?,
        maker_commission_mantissa: decimal_mantissa(&commission_rates[0], commission_scale)?,
        taker_commission_mantissa: decimal_mantissa(&commission_rates[1], commission_scale)?,
        buyer_commission_mantissa: decimal_mantissa(&commission_rates[2], commission_scale)?,
        seller_commission_mantissa: decimal_mantissa(&commission_rates[3], commission_scale)?,
        can_trade: response.can_trade,
        can_withdraw: response.can_withdraw,
        can_deposit: response.can_deposit,
        require_self_trade_prevention: response.require_self_trade_prevention,
        prevent_sor: response.prevent_sor,
        update_time: millis_to_micros(response.update_time)?,
        account_type: response.account_type,
        balances,
    })
}

fn spot_new_order_from_json(
    response: SpotOrderJson,
) -> BinanceSpotHttpResult<BinanceNewOrderResponse> {
    let (price_scale, qty_scale) = spot_order_scales(&response)?;
    let fills = response
        .fills
        .iter()
        .map(|fill| {
            let commission_scale = decimal_common_scale([fill.commission.as_str()])?;
            Ok(BinanceOrderFill {
                price_mantissa: decimal_mantissa(&fill.price, price_scale)?,
                qty_mantissa: decimal_mantissa(&fill.qty, qty_scale)?,
                commission_mantissa: decimal_mantissa(&fill.commission, commission_scale)?,
                commission_exponent: decimal_exponent(commission_scale)?,
                commission_asset: fill.commission_asset.clone(),
                trade_id: fill.trade_id,
            })
        })
        .collect::<BinanceSpotHttpResult<Vec<_>>>()?;

    Ok(BinanceNewOrderResponse {
        price_exponent: decimal_exponent(price_scale)?,
        qty_exponent: decimal_exponent(qty_scale)?,
        order_id: response.order_id,
        order_list_id: valid_order_list_id(response.order_list_id),
        transact_time: millis_to_micros(response.transact_time)?,
        price_mantissa: decimal_mantissa(&response.price, price_scale)?,
        orig_qty_mantissa: decimal_mantissa(&response.orig_qty, qty_scale)?,
        executed_qty_mantissa: decimal_mantissa(&response.executed_qty, qty_scale)?,
        cummulative_quote_qty_mantissa: decimal_mantissa(
            &response.cummulative_quote_qty,
            price_scale + qty_scale,
        )?,
        status: spot_sbe_order_status(response.status),
        time_in_force: spot_sbe_time_in_force(response.time_in_force),
        order_type: spot_sbe_order_type(response.order_type),
        side: spot_sbe_order_side(response.side),
        stop_price_mantissa: decimal_optional_mantissa(&response.stop_price, price_scale)?,
        working_time: response.working_time.map(millis_to_micros).transpose()?,
        self_trade_prevention_mode: spot_sbe_stp(response.self_trade_prevention_mode),
        client_order_id: response.client_order_id,
        symbol: response.symbol,
        fills,
        expiry_reason: None,
    })
}

fn spot_cancel_order_from_json(
    response: SpotOrderJson,
) -> BinanceSpotHttpResult<BinanceCancelOrderResponse> {
    let (price_scale, qty_scale) = spot_order_scales(&response)?;
    Ok(BinanceCancelOrderResponse {
        price_exponent: decimal_exponent(price_scale)?,
        qty_exponent: decimal_exponent(qty_scale)?,
        order_id: response.order_id,
        order_list_id: valid_order_list_id(response.order_list_id),
        transact_time: millis_to_micros(response.transact_time)?,
        price_mantissa: decimal_mantissa(&response.price, price_scale)?,
        orig_qty_mantissa: decimal_mantissa(&response.orig_qty, qty_scale)?,
        executed_qty_mantissa: decimal_mantissa(&response.executed_qty, qty_scale)?,
        cummulative_quote_qty_mantissa: decimal_mantissa(
            &response.cummulative_quote_qty,
            price_scale + qty_scale,
        )?,
        status: spot_sbe_order_status(response.status),
        time_in_force: spot_sbe_time_in_force(response.time_in_force),
        order_type: spot_sbe_order_type(response.order_type),
        side: spot_sbe_order_side(response.side),
        self_trade_prevention_mode: spot_sbe_stp(response.self_trade_prevention_mode),
        client_order_id: response.client_order_id,
        orig_client_order_id: response.orig_client_order_id,
        symbol: response.symbol,
    })
}

fn spot_cancel_open_orders_from_json(
    bytes: &[u8],
) -> BinanceSpotHttpResult<Vec<BinanceCancelOpenOrdersResponse>> {
    let responses: Vec<Value> = serde_json::from_slice(bytes)
        .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;

    responses
        .into_iter()
        .map(spot_cancel_order_or_list_from_json)
        .collect()
}

fn spot_cancel_order_or_list_from_json(
    response: Value,
) -> BinanceSpotHttpResult<BinanceCancelOpenOrdersResponse> {
    if response.get("orders").is_some() || response.get("orderReports").is_some() {
        let response = serde_json::from_value(response)
            .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
        spot_cancel_order_list_from_json(response).map(BinanceCancelOpenOrdersResponse::OrderList)
    } else {
        let response = serde_json::from_value(response)
            .map_err(|e| BinanceSpotHttpError::JsonError(e.to_string()))?;
        spot_cancel_order_from_json(response).map(BinanceCancelOpenOrdersResponse::Order)
    }
}

pub(in crate::spot) fn canceled_list_child<'a>(
    response: &'a BinanceCancelOrderListResponse,
    params: &CancelOrderParams,
    resolved_client_id: Option<&str>,
) -> BinanceSpotHttpResult<&'a BinanceCancelOrderResponse> {
    let mismatch = || {
        BinanceSpotHttpError::ResponseParseError(format!(
            "Order list {} did not identify one canceled child for the request",
            response.order_list_id,
        ))
    };

    if response.symbol != params.symbol {
        return Err(mismatch());
    }

    let client_id = resolved_client_id.or(params.orig_client_order_id.as_deref());

    let mut members = response.orders.iter().filter(|order| {
        order.symbol == response.symbol
            && params.order_id.is_none_or(|id| order.order_id == id)
            && client_id.is_none_or(|id| order.client_order_id == id)
    });

    let member = match (members.next(), members.next()) {
        (Some(member), None) => member,
        _ => return Err(mismatch()),
    };

    let mut reports = response.order_reports.iter().filter(|report| {
        report.symbol == member.symbol
            && report.order_id == member.order_id
            && report.orig_client_order_id == member.client_order_id
            && report.order_list_id == Some(response.order_list_id)
            && report.status == SbeOrderStatus::Canceled
    });

    match (reports.next(), reports.next()) {
        (Some(report), None) => Ok(report),
        _ => Err(mismatch()),
    }
}

fn spot_cancel_order_list_from_json(
    response: SpotCancelOrderListJson,
) -> BinanceSpotHttpResult<BinanceCancelOrderListResponse> {
    let contingency_type = match response.contingency_type.as_str() {
        "OCO" => SbeContingencyType::Oco,
        "OTO" => SbeContingencyType::Oto,
        _ => {
            return Err(BinanceSpotHttpError::ResponseParseError(format!(
                "unknown order-list contingency type: {}",
                response.contingency_type
            )));
        }
    };
    let list_status_type = match response.list_status_type.as_str() {
        "RESPONSE" => SbeListStatusType::Response,
        "EXEC_STARTED" => SbeListStatusType::ExecStarted,
        "ALL_DONE" => SbeListStatusType::AllDone,
        "UPDATED" => SbeListStatusType::Updated,
        _ => {
            return Err(BinanceSpotHttpError::ResponseParseError(format!(
                "unknown order-list status type: {}",
                response.list_status_type
            )));
        }
    };
    let list_order_status = match response.list_order_status.as_str() {
        "CANCELING" => SbeListOrderStatus::Canceling,
        "EXECUTING" => SbeListOrderStatus::Executing,
        "ALL_DONE" => SbeListOrderStatus::AllDone,
        "REJECT" => SbeListOrderStatus::Reject,
        _ => {
            return Err(BinanceSpotHttpError::ResponseParseError(format!(
                "unknown aggregate order-list status: {}",
                response.list_order_status
            )));
        }
    };
    let order_reports = response
        .order_reports
        .into_iter()
        .map(spot_cancel_order_from_json)
        .collect::<BinanceSpotHttpResult<Vec<_>>>()?;

    Ok(BinanceCancelOrderListResponse {
        order_list_id: response.order_list_id,
        contingency_type,
        list_status_type,
        list_order_status,
        transaction_time: millis_to_micros(response.transaction_time)?,
        list_client_order_id: response.list_client_order_id,
        symbol: response.symbol,
        orders: response
            .orders
            .into_iter()
            .map(|order| super::models::BinanceCancelOrderListOrder {
                symbol: order.symbol,
                order_id: order.order_id,
                client_order_id: order.client_order_id,
            })
            .collect(),
        order_reports,
    })
}

fn spot_order_from_json(response: SpotOrderJson) -> BinanceSpotHttpResult<BinanceOrderResponse> {
    let (price_scale, qty_scale) = spot_order_scales(&response)?;
    Ok(BinanceOrderResponse {
        price_exponent: decimal_exponent(price_scale)?,
        qty_exponent: decimal_exponent(qty_scale)?,
        order_id: response.order_id,
        order_list_id: valid_order_list_id(response.order_list_id),
        price_mantissa: decimal_mantissa(&response.price, price_scale)?,
        orig_qty_mantissa: decimal_mantissa(&response.orig_qty, qty_scale)?,
        executed_qty_mantissa: decimal_mantissa(&response.executed_qty, qty_scale)?,
        cummulative_quote_qty_mantissa: decimal_mantissa(
            &response.cummulative_quote_qty,
            price_scale + qty_scale,
        )?,
        status: spot_sbe_order_status(response.status),
        time_in_force: spot_sbe_time_in_force(response.time_in_force),
        order_type: spot_sbe_order_type(response.order_type),
        side: spot_sbe_order_side(response.side),
        stop_price_mantissa: decimal_optional_mantissa(&response.stop_price, price_scale)?,
        iceberg_qty_mantissa: decimal_optional_mantissa(&response.iceberg_qty, qty_scale)?,
        time: millis_to_micros(response.time)?,
        update_time: millis_to_micros(response.update_time)?,
        is_working: response.is_working,
        working_time: response.working_time.map(millis_to_micros).transpose()?,
        orig_quote_order_qty_mantissa: decimal_mantissa(
            &response.orig_quote_order_qty,
            price_scale + qty_scale,
        )?,
        self_trade_prevention_mode: spot_sbe_stp(response.self_trade_prevention_mode),
        client_order_id: response.client_order_id,
        symbol: response.symbol,
        expiry_reason: None,
    })
}

fn spot_account_trade_from_json(
    response: SpotAccountTradeJson,
) -> BinanceSpotHttpResult<BinanceAccountTrade> {
    let price_scale = decimal_common_scale([response.price.as_str()])?;
    let qty_scale = decimal_common_scale([response.qty.as_str()])?;
    let commission_scale = decimal_common_scale([response.commission.as_str()])?;
    Ok(BinanceAccountTrade {
        price_exponent: decimal_exponent(price_scale)?,
        qty_exponent: decimal_exponent(qty_scale)?,
        commission_exponent: decimal_exponent(commission_scale)?,
        id: response.id,
        order_id: response.order_id,
        order_list_id: valid_order_list_id(response.order_list_id),
        price_mantissa: decimal_mantissa(&response.price, price_scale)?,
        qty_mantissa: decimal_mantissa(&response.qty, qty_scale)?,
        quote_qty_mantissa: decimal_mantissa(&response.quote_qty, price_scale + qty_scale)?,
        commission_mantissa: decimal_mantissa(&response.commission, commission_scale)?,
        time: millis_to_micros(response.time)?,
        is_buyer: response.is_buyer,
        is_maker: response.is_maker,
        is_best_match: response.is_best_match,
        symbol: response.symbol,
        commission_asset: response.commission_asset,
    })
}

fn spot_order_scales(response: &SpotOrderJson) -> BinanceSpotHttpResult<(u32, u32)> {
    let price_scale = decimal_common_scale(
        [response.price.as_str(), response.stop_price.as_str()]
            .into_iter()
            .chain(response.fills.iter().map(|fill| fill.price.as_str())),
    )?;
    let qty_scale = decimal_common_scale(
        [
            response.orig_qty.as_str(),
            response.executed_qty.as_str(),
            response.iceberg_qty.as_str(),
        ]
        .into_iter()
        .chain(response.fills.iter().map(|fill| fill.qty.as_str())),
    )?;
    Ok((price_scale, qty_scale))
}

fn decimal_common_scale<'a>(
    values: impl IntoIterator<Item = &'a str>,
) -> BinanceSpotHttpResult<u32> {
    values
        .into_iter()
        .filter(|value| !value.is_empty())
        .try_fold(0, |scale, value| {
            let decimal = Decimal::from_str_exact(value)
                .map_err(|e| BinanceSpotHttpError::ResponseParseError(e.to_string()))?;
            Ok(scale.max(decimal.scale()))
        })
}

fn decimal_mantissa(value: &str, scale: u32) -> BinanceSpotHttpResult<i64> {
    if value.is_empty() {
        return Ok(0);
    }
    let mut decimal = Decimal::from_str_exact(value)
        .map_err(|e| BinanceSpotHttpError::ResponseParseError(e.to_string()))?;
    decimal.rescale(scale);
    i64::try_from(decimal.mantissa()).map_err(|_| {
        BinanceSpotHttpError::ResponseParseError(format!(
            "decimal mantissa is outside i64 range: {value}"
        ))
    })
}

fn decimal_optional_mantissa(value: &str, scale: u32) -> BinanceSpotHttpResult<Option<i64>> {
    let mantissa = decimal_mantissa(value, scale)?;
    Ok((mantissa != 0).then_some(mantissa))
}

fn decimal_exponent(scale: u32) -> BinanceSpotHttpResult<i8> {
    i8::try_from(scale)
        .map(|scale| -scale)
        .map_err(|_| BinanceSpotHttpError::ResponseParseError("decimal scale exceeds i8".into()))
}

fn millis_to_micros(timestamp: i64) -> BinanceSpotHttpResult<i64> {
    timestamp.checked_mul(1_000).ok_or_else(|| {
        BinanceSpotHttpError::ResponseParseError(format!(
            "timestamp overflows microseconds: {timestamp}"
        ))
    })
}

fn valid_order_list_id(order_list_id: Option<i64>) -> Option<i64> {
    order_list_id.filter(|value| *value >= 0)
}

const fn spot_sbe_order_status(status: BinanceOrderStatus) -> SbeOrderStatus {
    match status {
        BinanceOrderStatus::New => SbeOrderStatus::New,
        BinanceOrderStatus::PendingNew => SbeOrderStatus::PendingNew,
        BinanceOrderStatus::PartiallyFilled => SbeOrderStatus::PartiallyFilled,
        BinanceOrderStatus::Filled => SbeOrderStatus::Filled,
        BinanceOrderStatus::Canceled => SbeOrderStatus::Canceled,
        BinanceOrderStatus::PendingCancel => SbeOrderStatus::PendingCancel,
        BinanceOrderStatus::Rejected => SbeOrderStatus::Rejected,
        BinanceOrderStatus::Expired => SbeOrderStatus::Expired,
        BinanceOrderStatus::ExpiredInMatch => SbeOrderStatus::ExpiredInMatch,
        BinanceOrderStatus::NewInsurance
        | BinanceOrderStatus::NewAdl
        | BinanceOrderStatus::Unknown => SbeOrderStatus::Unknown,
    }
}

const fn spot_sbe_time_in_force(time_in_force: BinanceTimeInForce) -> SbeTimeInForce {
    match time_in_force {
        BinanceTimeInForce::Gtc => SbeTimeInForce::Gtc,
        BinanceTimeInForce::Ioc => SbeTimeInForce::Ioc,
        BinanceTimeInForce::Fok => SbeTimeInForce::Fok,
        BinanceTimeInForce::GteGtc
        | BinanceTimeInForce::Gtx
        | BinanceTimeInForce::Gtd
        | BinanceTimeInForce::Rpi
        | BinanceTimeInForce::Unknown => SbeTimeInForce::NonRepresentable,
    }
}

const fn spot_sbe_order_type(order_type: BinanceSpotOrderType) -> SbeOrderType {
    match order_type {
        BinanceSpotOrderType::Market => SbeOrderType::Market,
        BinanceSpotOrderType::Limit => SbeOrderType::Limit,
        BinanceSpotOrderType::StopLoss => SbeOrderType::StopLoss,
        BinanceSpotOrderType::StopLossLimit => SbeOrderType::StopLossLimit,
        BinanceSpotOrderType::TakeProfit => SbeOrderType::TakeProfit,
        BinanceSpotOrderType::TakeProfitLimit => SbeOrderType::TakeProfitLimit,
        BinanceSpotOrderType::LimitMaker => SbeOrderType::LimitMaker,
        BinanceSpotOrderType::Unknown => SbeOrderType::NonRepresentable,
    }
}

const fn spot_sbe_order_side(side: BinanceSide) -> SbeOrderSide {
    match side {
        BinanceSide::Buy => SbeOrderSide::Buy,
        BinanceSide::Sell => SbeOrderSide::Sell,
    }
}

fn spot_sbe_stp(mode: Option<BinanceSelfTradePreventionMode>) -> SbeSelfTradePreventionMode {
    match mode.unwrap_or(BinanceSelfTradePreventionMode::None) {
        BinanceSelfTradePreventionMode::None => SbeSelfTradePreventionMode::None,
        BinanceSelfTradePreventionMode::ExpireMaker => SbeSelfTradePreventionMode::ExpireMaker,
        BinanceSelfTradePreventionMode::ExpireTaker => SbeSelfTradePreventionMode::ExpireTaker,
        BinanceSelfTradePreventionMode::ExpireBoth => SbeSelfTradePreventionMode::ExpireBoth,
        BinanceSelfTradePreventionMode::Decrement => SbeSelfTradePreventionMode::Decrement,
        BinanceSelfTradePreventionMode::Transfer => SbeSelfTradePreventionMode::Transfer,
        BinanceSelfTradePreventionMode::Unknown => SbeSelfTradePreventionMode::NonRepresentable,
    }
}

/// High-level HTTP client for Binance Spot API.
///
/// Wraps [`BinanceRawSpotHttpClient`] and provides domain-level methods:
/// - Simple types (ping, `server_time`): Pass through from raw client.
/// - Complex types (instruments, orders): Transform to Nautilus domain types.
pub struct BinanceSpotHttpClient {
    inner: Arc<BinanceRawSpotHttpClient>,
    clock: &'static AtomicTime,
    instruments_cache: Arc<RwLock<AHashMap<Ustr, InstrumentAny>>>,
}

impl Clone for BinanceSpotHttpClient {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            clock: self.clock,
            instruments_cache: self.instruments_cache.clone(),
        }
    }
}

impl Debug for BinanceSpotHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BinanceSpotHttpClient))
            .field("inner", &self.inner)
            .field("instruments_cached", &self.instruments_cache.read().len())
            .finish()
    }
}

impl BinanceSpotHttpClient {
    /// Creates a new Binance Spot HTTP client.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn new(
        environment: BinanceEnvironment,
        clock: &'static AtomicTime,
        api_key: Option<String>,
        api_secret: Option<String>,
        base_url_override: Option<String>,
        recv_window: Option<u64>,
        timeout_secs: Option<u64>,
        proxy_url: Option<String>,
    ) -> BinanceSpotHttpResult<Self> {
        Self::new_with_json_responses(
            environment,
            clock,
            api_key,
            api_secret,
            base_url_override,
            recv_window,
            timeout_secs,
            proxy_url,
            false,
        )
    }

    pub(crate) fn with_retry_config(mut self, config: RetryConfig) -> Self {
        Arc::make_mut(&mut self.inner).retry_manager = Arc::new(RetryManager::new(config));
        self
    }

    pub(crate) fn with_us_depth_limit(mut self, us: bool) -> Self {
        if us {
            Arc::make_mut(&mut self.inner).depth_limit_max = BINANCE_US_SPOT_DEPTH_MAX;
        }

        self
    }

    /// Creates a Spot client for an endpoint that returns JSON REST payloads.
    ///
    /// # Errors
    ///
    /// Returns an error if the underlying HTTP client cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn new_with_json_responses(
        environment: BinanceEnvironment,
        clock: &'static AtomicTime,
        api_key: Option<String>,
        api_secret: Option<String>,
        base_url_override: Option<String>,
        recv_window: Option<u64>,
        timeout_secs: Option<u64>,
        proxy_url: Option<String>,
        json_responses: bool,
    ) -> BinanceSpotHttpResult<Self> {
        let inner = BinanceRawSpotHttpClient::new_with_json_responses(
            environment,
            api_key,
            api_secret,
            base_url_override,
            recv_window,
            timeout_secs,
            proxy_url,
            json_responses,
        )?;

        Ok(Self {
            inner: Arc::new(inner),
            clock,
            instruments_cache: Arc::default(),
        })
    }

    /// Returns a reference to the inner raw client.
    #[must_use]
    pub fn inner(&self) -> &BinanceRawSpotHttpClient {
        &self.inner
    }

    /// Returns whether signed requests can be made.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        self.inner.has_credentials()
    }

    /// Returns the SBE schema ID.
    #[must_use]
    pub const fn schema_id() -> u16 {
        SBE_SCHEMA_ID
    }

    /// Returns the SBE schema version.
    #[must_use]
    pub const fn schema_version() -> u16 {
        SBE_SCHEMA_VERSION
    }

    /// Generates a timestamp for initialization.
    fn generate_ts_init(&self) -> UnixNanos {
        self.clock.get_time_ns()
    }

    fn command_validation_error(message: impl Into<String>) -> anyhow::Error {
        anyhow::anyhow!(BinanceSpotHttpError::ValidationError(message.into()))
    }

    fn response_parse_error(message: impl Into<String>) -> anyhow::Error {
        anyhow::anyhow!(BinanceSpotHttpError::ResponseParseError(message.into()))
    }

    /// Retrieves an instrument from the cache.
    fn instrument_from_cache(&self, symbol: Ustr) -> anyhow::Result<InstrumentAny> {
        self.get_instrument(&symbol)
            .ok_or_else(|| anyhow::anyhow!("Instrument {symbol} not in cache"))
    }

    /// Caches multiple instruments.
    pub fn cache_instruments(&self, instruments: Vec<InstrumentAny>) {
        self.instruments_cache.write().extend(
            instruments
                .into_iter()
                .map(|instrument| (instrument.raw_symbol().inner(), instrument)),
        );
    }

    /// Replaces the complete instrument cache.
    pub fn replace_instruments(&self, instruments: &[InstrumentAny]) {
        let cache = instruments
            .iter()
            .map(|instrument| (instrument.raw_symbol().inner(), instrument.clone()))
            .collect();
        *self.instruments_cache.write() = cache;
    }

    /// Caches a single instrument.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        self.instruments_cache
            .write()
            .insert(instrument.raw_symbol().inner(), instrument);
    }

    pub(crate) fn cache_execution_instrument(&self, instrument: InstrumentAny) {
        let symbol = instrument.raw_symbol().inner();
        let mut cache = self.instruments_cache.write();
        if cache
            .get(&symbol)
            .is_none_or(|cached| cached.ts_init() <= instrument.ts_init())
        {
            cache.insert(symbol, instrument);
        }
    }

    /// Gets an instrument from the cache by symbol.
    #[must_use]
    pub fn get_instrument(&self, symbol: &Ustr) -> Option<InstrumentAny> {
        self.instruments_cache.read().get(symbol).cloned()
    }

    pub(crate) fn instrument_ids_reconciliation(&self) -> Vec<InstrumentId> {
        self.instruments_cache
            .read()
            .values()
            .map(|instrument| instrument.id())
            .collect()
    }

    /// Tests connectivity to the API.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn ping(&self) -> BinanceSpotHttpResult<()> {
        self.inner.ping().await
    }

    /// Returns the server time in **microseconds** since epoch.
    ///
    /// Note: SBE provides microsecond precision vs JSON's milliseconds.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn server_time(&self) -> BinanceSpotHttpResult<i64> {
        self.inner.server_time().await
    }

    /// Returns exchange information including trading symbols.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn exchange_info(
        &self,
    ) -> BinanceSpotHttpResult<super::models::BinanceExchangeInfoSbe> {
        self.inner.exchange_info().await
    }

    /// Returns a fresh status snapshot for Global or US Spot symbols.
    ///
    /// # Errors
    ///
    /// Returns an error if exchange info cannot be requested or decoded.
    pub async fn request_symbol_statuses(
        &self,
        us: bool,
    ) -> BinanceSpotHttpResult<AHashMap<InstrumentId, MarketStatusAction>> {
        if us {
            let info = self.inner.exchange_info_json().await?;
            Ok(info.symbols.iter().map(spot_json_symbol_status).collect())
        } else {
            let info = self.exchange_info().await?;
            Ok(info.symbols.iter().map(spot_sbe_symbol_status).collect())
        }
    }

    /// Requests Nautilus instruments for all trading symbols.
    ///
    /// Fetches exchange info via SBE and parses each symbol into a `CurrencyPair`.
    /// Non-trading symbols are skipped with a debug log.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn request_instruments(&self) -> BinanceSpotHttpResult<Vec<InstrumentAny>> {
        self.request_instruments_with_config(&BinanceInstrumentProviderConfig::default(), false)
            .await
    }

    /// Requests configured Nautilus instruments.
    ///
    /// Non-trading symbols are skipped with a debug log unless explicitly
    /// selected via `load_ids` or the `symbols` filter.
    ///
    /// # Errors
    ///
    /// Returns an error if configuration, exchange info, or required parsing fails.
    pub async fn request_instruments_with_config(
        &self,
        config: &BinanceInstrumentProviderConfig,
        us: bool,
    ) -> BinanceSpotHttpResult<Vec<InstrumentAny>> {
        self.load_instruments(config, us, None, None, true)
            .await
            .map(|(instruments, _)| instruments)
    }

    pub(crate) async fn request_instruments_with_statuses(
        &self,
        config: &BinanceInstrumentProviderConfig,
        us: bool,
        previous: &AHashMap<InstrumentId, InstrumentAny>,
        publication: (
            &parking_lot::Mutex<()>,
            &tokio_util::sync::CancellationToken,
        ),
    ) -> BinanceSpotHttpResult<(
        Vec<InstrumentAny>,
        AHashMap<InstrumentId, MarketStatusAction>,
    )> {
        self.load_instruments(config, us, Some(previous), Some(publication), true)
            .await
    }

    pub(crate) async fn request_instruments_in_generation(
        &self,
        config: &BinanceInstrumentProviderConfig,
        us: bool,
        publish_lock: &parking_lot::Mutex<()>,
        cancel: &tokio_util::sync::CancellationToken,
        apply_cache: bool,
    ) -> BinanceSpotHttpResult<Vec<InstrumentAny>> {
        self.load_instruments(config, us, None, Some((publish_lock, cancel)), apply_cache)
            .await
            .map(|(instruments, _)| instruments)
    }

    pub(crate) async fn fetch_instrument(
        &self,
        config: &BinanceInstrumentProviderConfig,
        us: bool,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        let selector = BinanceInstrumentSelector::new(config, BinanceProductType::Spot)?;
        let ts_init = self.generate_ts_init();
        let raw_symbol = instrument_id.symbol.as_str();

        let instrument = if us {
            let info = self.inner.exchange_info_json().await?;

            let symbol = find_instrument_symbol(info.symbols, instrument_id, raw_symbol, |s| {
                s.symbol.as_str()
            })?;

            selector.validate_venue_filters(
                instrument_id,
                &symbol.symbol,
                &symbol.base_asset,
                &symbol.quote_asset,
                None,
            )?;
            parse_spot_instrument_json_with_fees(&symbol, ts_init, ts_init)?
        } else {
            let info = self.exchange_info().await?;

            let symbol = find_instrument_symbol(info.symbols, instrument_id, raw_symbol, |s| {
                s.symbol.as_str()
            })?;

            selector.validate_venue_filters(
                instrument_id,
                &symbol.symbol,
                &symbol.base_asset,
                &symbol.quote_asset,
                None,
            )?;
            parse_spot_instrument_sbe_with_fees(&symbol, ts_init, ts_init)?
        };

        anyhow::ensure!(
            instrument.id() == instrument_id,
            "Parsed Binance Spot instrument {} does not match requested ID {instrument_id}",
            instrument.id()
        );
        Ok(instrument)
    }

    async fn load_instruments(
        &self,
        config: &BinanceInstrumentProviderConfig,
        us: bool,
        previous: Option<&AHashMap<InstrumentId, InstrumentAny>>,
        publication: Option<(
            &parking_lot::Mutex<()>,
            &tokio_util::sync::CancellationToken,
        )>,
        apply_cache: bool,
    ) -> BinanceSpotHttpResult<(
        Vec<InstrumentAny>,
        AHashMap<InstrumentId, MarketStatusAction>,
    )> {
        let selector = BinanceInstrumentSelector::new(config, BinanceProductType::Spot)
            .map_err(|e| BinanceSpotHttpError::ValidationError(e.to_string()))?;
        let ts_init = self.generate_ts_init();

        let mut statuses = AHashMap::new();

        let mut instruments = if us {
            if config.query_commission_rates {
                if config.log_warnings {
                    log::warn!("query_commission_rates does not copy commission onto instruments");
                } else {
                    log::debug!("query_commission_rates does not copy commission onto instruments");
                }
            }
            let info = self.inner.exchange_info_json().await?;
            if previous.is_some() {
                statuses.extend(info.symbols.iter().map(spot_json_symbol_status));
            }

            let mut instruments = Vec::with_capacity(info.symbols.len());
            for symbol in &info.symbols {
                let instrument_id =
                    InstrumentId::new(Symbol::from(symbol.symbol.as_str()), *BINANCE_VENUE);

                if !selector.includes(
                    instrument_id,
                    &symbol.symbol,
                    &symbol.base_asset,
                    &symbol.quote_asset,
                    None,
                ) {
                    continue;
                }

                match parse_spot_instrument_json_with_fees(symbol, ts_init, ts_init) {
                    Ok(instrument) => instruments.push(instrument),
                    Err(e) => log_instrument_parse_error(
                        config,
                        &selector,
                        instrument_id,
                        &symbol.symbol,
                        &e,
                    ),
                }
            }
            instruments
        } else {
            let info = self.exchange_info().await?;
            if previous.is_some() {
                statuses.extend(info.symbols.iter().map(spot_sbe_symbol_status));
            }

            let mut instruments = Vec::with_capacity(info.symbols.len());
            for symbol in &info.symbols {
                let instrument_id =
                    InstrumentId::new(Symbol::from(symbol.symbol.as_str()), *BINANCE_VENUE);

                if !selector.includes(
                    instrument_id,
                    &symbol.symbol,
                    &symbol.base_asset,
                    &symbol.quote_asset,
                    None,
                ) {
                    continue;
                }

                match parse_spot_instrument_sbe_with_fees(symbol, ts_init, ts_init) {
                    Ok(instrument) => instruments.push(instrument),
                    Err(e) => log_instrument_parse_error(
                        config,
                        &selector,
                        instrument_id,
                        &symbol.symbol,
                        &e,
                    ),
                }
            }
            instruments
        };

        if let Some(previous) = previous {
            instruments.extend(
                previous
                    .values()
                    .filter(|instrument| {
                        statuses
                            .get(&instrument.id())
                            .is_some_and(|action| *action != MarketStatusAction::Trading)
                    })
                    .cloned(),
            );
        }

        instruments.shrink_to_fit();
        let _guard = publication.map(|(lock, _)| lock.lock());
        if publication.is_some_and(|(_, cancel)| cancel.is_cancelled()) {
            return Err(BinanceSpotHttpError::ValidationError(
                "Instrument request cancelled".to_string(),
            ));
        }

        if apply_cache {
            let replace = previous.is_some() || publication.is_none();
            self.cache_instruments_from_request(&instruments, ts_init, replace);
        }

        log::debug!("Loaded spot instruments: count={}", instruments.len());
        Ok((instruments, statuses))
    }

    fn cache_instruments_from_request(
        &self,
        instruments: &[InstrumentAny],
        requested_at: UnixNanos,
        replace: bool,
    ) {
        let mut cache = self.instruments_cache.write();
        if replace {
            cache.retain(|_, instrument| instrument.ts_init() > requested_at);
        }

        for instrument in instruments {
            let symbol = instrument.raw_symbol().inner();
            if cache
                .get(&symbol)
                .is_none_or(|cached| cached.ts_init() <= requested_at)
            {
                cache.insert(symbol, instrument.clone());
            }
        }
    }

    pub(crate) fn cache_requested_instrument(&self, instrument: &InstrumentAny) {
        self.cache_instruments_from_request(
            std::slice::from_ref(instrument),
            instrument.ts_init(),
            false,
        );
    }

    /// Requests recent trades for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, the instrument is not cached,
    /// or trade parsing fails.
    pub async fn request_trades(
        &self,
        instrument_id: InstrumentId,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<TradeTick>> {
        let symbol = instrument_id.symbol.inner();
        let instrument = self.instrument_from_cache_by_id(instrument_id)?;

        let trades = self
            .inner
            .trades(symbol.as_str(), limit)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        parse_spot_trades_sbe_with_ts_init(&trades, &instrument, None)
    }

    /// Requests bounded aggregate trades for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, the instrument is not cached, or parsing fails.
    pub async fn request_agg_trades(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<TradeTick>> {
        let symbol = instrument_id.symbol.inner();
        let instrument = self.instrument_from_cache_by_id(instrument_id)?;
        let params = AggTradesParams {
            symbol: symbol.to_string(),
            from_id: None,
            start_time: start.map(|dt| dt.as_millisecond()),
            end_time: end.map(|dt| dt.as_millisecond()),
            limit,
        };
        let response = self.inner.agg_trades(&params).await?;
        let trades = BinanceTrades {
            price_exponent: response.price_exponent,
            qty_exponent: response.qty_exponent,
            trades: response
                .trades
                .into_iter()
                .map(|trade| super::models::BinanceTrade {
                    id: trade.id,
                    price_mantissa: trade.price_mantissa,
                    qty_mantissa: trade.qty_mantissa,
                    quote_qty_mantissa: 0,
                    time: trade.time,
                    is_buyer_maker: trade.is_buyer_maker,
                    is_best_match: trade.is_best_match,
                })
                .collect(),
        };

        parse_spot_trades_sbe_with_ts_init(&trades, &instrument, None)
    }

    /// Requests bar (kline/candlestick) data.
    ///
    /// # Errors
    ///
    /// Returns an error if the bar type is not supported, instrument is not cached,
    /// or the request fails.
    pub async fn request_binance_bars(
        &self,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<BinanceBar>> {
        self.request_bar_batch(bar_type, start, end, limit)
            .await?
            .project(
                datetime_to_unix_nanos(start),
                datetime_to_unix_nanos(end),
                |bar, _| bar,
            )
            .into_result()
    }

    pub(crate) async fn request_bar_batch(
        &self,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<BinanceBarBatch<BinanceBar>> {
        anyhow::ensure!(
            bar_type.aggregation_source() == AggregationSource::External,
            "Only EXTERNAL aggregation is supported"
        );

        let spec = bar_type.spec();
        anyhow::ensure!(
            !matches!(spec.price_type, PriceType::Mark | PriceType::Index),
            "Binance Spot trade klines do not support {} bars",
            spec.price_type
        );

        let step = spec.step.get();
        let interval = match spec.aggregation {
            BarAggregation::Second if step == 1 => "1s".to_string(),
            BarAggregation::Second => {
                anyhow::bail!("Binance Spot supports only the 1s kline interval")
            }
            BarAggregation::Minute => format!("{step}m"),
            BarAggregation::Hour => format!("{step}h"),
            BarAggregation::Day => format!("{step}d"),
            BarAggregation::Week => format!("{step}w"),
            BarAggregation::Month => format!("{step}M"),
            a => anyhow::bail!("Binance does not support {a:?} aggregation"),
        };

        let instrument_id = bar_type.instrument_id();
        let symbol = instrument_id.symbol;
        let instrument = self.instrument_from_cache_by_id(instrument_id)?;
        let (klines, conversion_error) = self
            .inner
            .klines_with_partial(
                symbol.as_str(),
                &interval,
                start.map(|dt| dt.as_millisecond()),
                end.map(|dt| dt.as_millisecond()),
                limit,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let mut bars = Vec::with_capacity(klines.klines.len());
        let error = parse_klines_into_binance_bars(
            &klines,
            bar_type,
            &instrument,
            UnixNanos::default(),
            &mut bars,
        )
        .err()
        .or_else(|| conversion_error.map(anyhow::Error::new));

        let close_tick = if self.inner.json_responses {
            DurationNanos::from_millis(1)
        } else {
            DurationNanos::from_micros(1)
        };

        let now = self.clock.get_time_ns();
        bars.retain_mut(|bar| bar.set_close_boundary(close_tick, now));

        Ok(BinanceBarBatch { bars, error })
    }

    /// Requests core bars for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the bar type is unsupported or the request fails.
    pub async fn request_bars(
        &self,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<Bar>> {
        self.request_bar_batch(bar_type, start, end, limit)
            .await?
            .project(
                datetime_to_unix_nanos(start),
                datetime_to_unix_nanos(end),
                |_, bar| bar,
            )
            .into_result()
    }

    /// Requests an explicit L2 order-book snapshot.
    ///
    /// An omitted depth uses the venue default of 100 levels per side. The valid depth range
    /// is `[1, 7500]`, or `[1, 5000]` with the Binance US REST base URL.
    ///
    /// # Errors
    ///
    /// Returns an error if the depth is invalid, the instrument is missing, the request fails, or a
    /// level is invalid.
    pub async fn request_book_snapshot(
        &self,
        instrument_id: InstrumentId,
        depth: Option<u32>,
    ) -> anyhow::Result<OrderBook> {
        let depth = self.validate_book_snapshot_depth(depth.map(u64::from))?;
        self.request_book_snapshot_with_permit(instrument_id, depth, None)
            .await
    }

    pub(crate) fn validate_book_snapshot_depth(
        &self,
        depth: Option<u64>,
    ) -> anyhow::Result<Option<u32>> {
        let limit = self.inner.depth_limit_max;
        anyhow::ensure!(
            depth.is_none_or(|value| (1..=u64::from(limit)).contains(&value)),
            "Binance Spot order-book depth must be between 1 and {limit}"
        );
        Ok(depth.map(|value| value as u32))
    }

    pub(crate) async fn request_book_snapshot_with_permit(
        &self,
        instrument_id: InstrumentId,
        depth: Option<u32>,
        permit: Option<SnapshotPermit>,
    ) -> anyhow::Result<OrderBook> {
        let instrument = self.instrument_from_cache_by_id(instrument_id)?;

        let params = DepthParams {
            symbol: instrument_id.symbol.to_string(),
            limit: depth,
        };

        let snapshot = match permit {
            Some(permit) => self.inner.depth_paced(&params, permit).await?,
            None => self.inner.depth(&params).await?,
        };

        let ts_event = self.generate_ts_init();
        Self::parse_book_snapshot_response(instrument_id, &instrument, &snapshot, ts_event)
    }

    fn parse_book_snapshot_response(
        instrument_id: InstrumentId,
        instrument: &InstrumentAny,
        snapshot: &BinanceDepth,
        ts_event: UnixNanos,
    ) -> anyhow::Result<OrderBook> {
        let sequence = u64::try_from(snapshot.last_update_id)
            .map_err(|_| anyhow::anyhow!("invalid negative order-book update ID"))?;
        let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
        let mut add_level = |level: &super::models::BinancePriceLevel,
                             side: OrderSide,
                             order_id: usize,
                             name: &str|
         -> anyhow::Result<()> {
            let price = Price::from_mantissa_exponent_checked(
                level.price_mantissa,
                snapshot.price_exponent,
                instrument.price_precision(),
            )
            .map_err(|e| anyhow::anyhow!("invalid {name} price: {e}"))?;
            anyhow::ensure!(price.is_positive(), "invalid non-positive {name} price");
            let qty_mantissa = u64::try_from(level.qty_mantissa)
                .map_err(|_| anyhow::anyhow!("invalid negative {name} quantity"))?;
            let quantity = Quantity::from_mantissa_exponent_checked(
                qty_mantissa,
                snapshot.qty_exponent,
                instrument.size_precision(),
            )
            .map_err(|e| anyhow::anyhow!("invalid {name} quantity: {e}"))?;
            anyhow::ensure!(
                quantity.is_positive(),
                "invalid non-positive {name} quantity"
            );
            let order = BookOrder::new(
                side,
                price,
                quantity,
                u64::try_from(order_id)
                    .map_err(|_| anyhow::anyhow!("order-book level index overflow"))?,
            );
            book.add(order, 0, sequence, ts_event);
            Ok(())
        };

        for (index, level) in snapshot.bids.iter().enumerate() {
            add_level(level, OrderSide::Buy, index, "bid")?;
        }
        let bid_count = snapshot.bids.len();
        for (index, level) in snapshot.asks.iter().enumerate() {
            let order_id = bid_count
                .checked_add(index)
                .ok_or_else(|| anyhow::anyhow!("order-book level index overflow"))?;
            add_level(level, OrderSide::Sell, order_id, "ask")?;
        }
        Ok(book)
    }

    fn instrument_from_cache_by_id(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        self.get_instrument(&instrument_id.symbol.inner())
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id).into())
    }

    /// Requests the account state with Nautilus types.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, SBE decoding fails, or a balance cannot be converted
    /// to a decimal or money amount.
    pub async fn request_account_state(
        &self,
        account_id: AccountId,
    ) -> anyhow::Result<AccountState> {
        let ts_init = self.clock.get_time_ns();
        let params = AccountInfoParams::default();
        let account_info = self.inner.account(&params).await?;
        account_info.to_account_state(account_id, ts_init)
    }

    /// Requests the status of a specific order.
    ///
    /// Either `venue_order_id` or `client_order_id` must be provided.
    ///
    /// # Errors
    ///
    /// Returns an error if neither identifier is provided, the request fails for any
    /// reason other than a missing order, instrument is not cached, or parsing fails.
    pub async fn request_order_status_report(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        self.request_order_status_report_with_list_id(
            account_id,
            instrument_id,
            venue_order_id,
            client_order_id,
        )
        .await
        .map(|report| report.map(|(report, _)| report))
    }

    pub(crate) async fn request_order_status_report_with_list_id(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<Option<(OrderStatusReport, Option<i64>)>> {
        anyhow::ensure!(
            venue_order_id.is_some() || client_order_id.is_some(),
            "Either venue_order_id or client_order_id must be provided"
        );

        let order_id = venue_order_id
            .map(|id| id.inner().parse::<i64>())
            .transpose()
            .map_err(|_| anyhow::anyhow!("Invalid venue order ID"))?;

        let client_id_str =
            client_order_id.map(|id| encode_broker_id(&id, BINANCE_NAUTILUS_SPOT_BROKER_ID));

        self.request_order_status_by_ids(
            account_id,
            instrument_id,
            order_id,
            client_id_str.as_deref(),
            false,
        )
        .await
    }

    pub(in crate::spot) async fn request_order_status_by_wire_id(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        wire_id: &str,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        self.request_order_status_by_ids(account_id, instrument_id, None, Some(wire_id), true)
            .await
            .map(|report| report.map(|(report, _)| report))
    }

    async fn request_order_status_by_ids(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        order_id: Option<i64>,
        client_order_id: Option<&str>,
        exact_client_order_id: bool,
    ) -> anyhow::Result<Option<(OrderStatusReport, Option<i64>)>> {
        let symbol = instrument_id.symbol.inner();
        let instrument = self.instrument_from_cache(symbol)?;
        let ts_init = self.generate_ts_init();

        let result = if exact_client_order_id {
            self.inner
                .query_order_exact(symbol.as_str(), order_id, client_order_id)
                .await
        } else {
            self.inner
                .query_order(symbol.as_str(), order_id, client_order_id)
                .await
        };

        let order = match result {
            Ok(order) => order,
            Err(e) if Self::is_no_such_order_error(&e) => {
                log::debug!("Binance Spot order not found: instrument_id={instrument_id}");
                return Ok(None);
            }
            Err(e) => anyhow::bail!(e),
        };

        anyhow::ensure!(
            order.symbol == symbol.as_str(),
            "Order status symbol mismatch"
        );
        anyhow::ensure!(
            !exact_client_order_id || client_order_id == Some(order.client_order_id.as_str()),
            "Order status client order ID mismatch"
        );

        parse_order_status_report_sbe(
            &order,
            account_id,
            &instrument,
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
            ts_init,
        )
        .map(|report| Some((report, order.order_list_id)))
    }

    pub(in crate::spot) const fn is_no_such_order_error(error: &BinanceSpotHttpError) -> bool {
        matches!(
            error,
            BinanceSpotHttpError::BinanceError { code, .. } if *code == BINANCE_NO_SUCH_ORDER_CODE
        )
    }

    /// Requests order status reports.
    ///
    /// When `open_only` is true, returns only open orders (`instrument_id` optional).
    /// When `open_only` is false, returns order history (`instrument_id` required).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, any order's instrument is not cached,
    /// or parsing fails.
    pub async fn request_order_status_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        open_only: bool,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        self.request_order_status_reports_scoped(
            account_id,
            instrument_id,
            start,
            end,
            open_only,
            limit,
            None,
        )
        .await
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_order_status_reports_scoped(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        open_only: bool,
        limit: Option<u32>,
        provider: Option<&BinanceInstrumentProviderConfig>,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        if instrument_id.is_some_and(|id| provider.is_some_and(|provider| provider.excludes(id))) {
            log::debug!("Dropping out-of-scope Binance Spot order request for {instrument_id:?}");
            return Ok(Vec::new());
        }
        let ts_init = self.generate_ts_init();
        let symbol = instrument_id.map(|id| id.symbol.to_string());

        let orders = if open_only {
            self.inner
                .open_orders(symbol.as_deref())
                .await
                .map_err(|e| anyhow::anyhow!(e))?
        } else {
            let symbol = symbol
                .ok_or_else(|| anyhow::anyhow!("instrument_id is required when open_only=false"))?;
            self.inner
                .all_orders(
                    &symbol,
                    start.map(|dt| dt.as_millisecond()),
                    end.map(|dt| dt.as_millisecond()),
                    limit,
                )
                .await
                .map_err(|e| anyhow::anyhow!(e))?
        };

        let mut instruments = AHashMap::new();

        orders
            .iter()
            .filter(|order| {
                let id = format_instrument_id(&Ustr::from(&order.symbol), BinanceProductType::Spot);
                if provider.is_some_and(|provider| provider.excludes(id)) {
                    log::debug!("Dropping out-of-scope Binance Spot order for {id}");
                    false
                } else {
                    true
                }
            })
            .map(|order| {
                let symbol = Ustr::from(&order.symbol);
                let instrument = match instruments.entry(symbol) {
                    HashMapEntry::Occupied(entry) => entry.into_mut(),
                    HashMapEntry::Vacant(entry) => {
                        entry.insert(self.instrument_from_cache(symbol)?)
                    }
                };

                parse_order_status_report_sbe(
                    order,
                    account_id,
                    instrument,
                    BINANCE_NAUTILUS_SPOT_BROKER_ID,
                    ts_init,
                )
            })
            .collect()
    }

    pub(crate) async fn request_order_history(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        start: Option<UnixNanos>,
        end: UnixNanos,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        const PAGE_LIMIT: u32 = 1_000;
        const MAX_INTERVAL_MS: i64 = SECONDS_IN_DAY as i64 * 1_000;

        let instrument = self.instrument_from_cache(instrument_id.symbol.inner())?;
        let end_ms = end.as_i64() / NANOSECONDS_IN_MILLISECOND as i64;
        let mut window_start = start.map(|time| time.as_i64() / NANOSECONDS_IN_MILLISECOND as i64);
        let mut reports = IndexMap::new();

        loop {
            let window_end = window_start.map_or(end_ms, |start_ms| {
                start_ms.saturating_add(MAX_INTERVAL_MS - 1).min(end_ms)
            });

            let mut order_id = window_start.is_none().then_some(0);
            let window_end_micros = window_end
                .saturating_add(1)
                .saturating_mul((NANOSECONDS_IN_MILLISECOND / NANOSECONDS_IN_MICROSECOND) as i64)
                .saturating_sub(1);

            loop {
                let orders = self
                    .inner
                    .all_orders_with_cursor(
                        instrument_id.symbol.as_str(),
                        order_id,
                        window_start.filter(|_| order_id.is_none()),
                        order_id.is_none().then_some(window_end),
                        Some(PAGE_LIMIT),
                    )
                    .await?;
                let page_len = orders.len();

                let Some(last_id) = orders.iter().map(|order| order.order_id).max() else {
                    break;
                };

                let past_end = orders.iter().any(|order| order.time > window_end_micros);
                for order in orders
                    .into_iter()
                    .filter(|order| order.time <= window_end_micros)
                {
                    let Entry::Vacant(entry) = reports.entry(order.order_id) else {
                        continue;
                    };

                    let report = parse_order_status_report_sbe(
                        &order,
                        account_id,
                        &instrument,
                        BINANCE_NAUTILUS_SPOT_BROKER_ID,
                        end,
                    )?;
                    entry.insert(report);
                }

                if page_len < PAGE_LIMIT as usize || past_end {
                    break;
                }

                let next_id = last_id
                    .checked_add(1)
                    .context("Binance Spot order ID overflow during pagination")?;
                anyhow::ensure!(
                    next_id > order_id.unwrap_or_default(),
                    "Binance Spot order history pagination made no progress"
                );
                order_id = Some(next_id);
            }

            if window_start.is_none() || window_end >= end_ms {
                break;
            }

            window_start = Some(window_end + 1);
        }

        Ok(reports.into_values().collect())
    }

    /// Requests fill reports (trade history) for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, any trade's instrument is not cached,
    /// or parsing fails.
    pub async fn request_fill_reports(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<FillReport>> {
        self.request_fill_reports_with_cursor(
            account_id,
            instrument_id,
            venue_order_id,
            start,
            end,
            None,
            limit,
        )
        .await
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_fill_reports_with_cursor(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        from_id: Option<i64>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<FillReport>> {
        let ts_init = self.generate_ts_init();
        let symbol = instrument_id.symbol.inner();

        let order_id = venue_order_id
            .map(|id| id.inner().parse::<i64>())
            .transpose()
            .map_err(|_| anyhow::anyhow!("Invalid venue order ID"))?;

        let trades = self
            .inner
            .account_trades_with_cursor(
                symbol.as_str(),
                order_id,
                start.map(|dt| dt.as_millisecond()),
                end.map(|dt| dt.as_millisecond()),
                from_id,
                limit,
            )
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        trades
            .iter()
            .map(|trade| {
                let symbol = Ustr::from(&trade.symbol);
                let instrument = self.instrument_from_cache(symbol)?;
                let commission_currency = get_currency(&trade.commission_asset);
                parse_fill_report_sbe(trade, account_id, &instrument, commission_currency, ts_init)
            })
            .collect()
    }

    /// Submits a new order to the venue.
    ///
    /// Converts Nautilus domain types to Binance-specific parameters
    /// and returns an `OrderStatusReport`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not cached.
    /// - The order type or time-in-force is unsupported.
    /// - Stop orders are submitted without a trigger price.
    /// - The request fails or SBE decoding fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn submit_order(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        time_in_force: TimeInForce,
        price: Option<Price>,
        trigger_price: Option<Price>,
        post_only: bool,
        quote_quantity: bool,
        display_qty: Option<Quantity>,
        use_gtd: bool,
    ) -> anyhow::Result<OrderStatusReport> {
        let symbol = instrument_id.symbol.inner();
        let instrument = self
            .instrument_from_cache(symbol)
            .map_err(|e| Self::command_validation_error(e.to_string()))?;
        let ts_init = self.generate_ts_init();

        let binance_side = BinanceSide::try_from(order_side)
            .map_err(|e| Self::command_validation_error(e.to_string()))?;
        let binance_order_type = order_type_to_binance_spot(order_type, post_only)
            .map_err(|e| Self::command_validation_error(e.to_string()))?;

        // Validate trigger price for conditional orders
        let requires_trigger = matches!(
            order_type,
            OrderType::StopMarket
                | OrderType::StopLimit
                | OrderType::MarketIfTouched
                | OrderType::LimitIfTouched
        );

        if requires_trigger && trigger_price.is_none() {
            return Err(Self::command_validation_error(
                "Conditional orders require a trigger price",
            ));
        }

        // Validate price for order types that require it
        let requires_price = matches!(
            binance_order_type,
            BinanceSpotOrderType::Limit
                | BinanceSpotOrderType::StopLossLimit
                | BinanceSpotOrderType::TakeProfitLimit
                | BinanceSpotOrderType::LimitMaker
        );

        if requires_price && price.is_none() {
            return Err(Self::command_validation_error(format!(
                "{binance_order_type:?} orders require a price"
            )));
        }

        // Only send TIF for order types that support it
        let supports_tif = matches!(
            binance_order_type,
            BinanceSpotOrderType::Limit
                | BinanceSpotOrderType::StopLossLimit
                | BinanceSpotOrderType::TakeProfitLimit
        );
        let binance_tif = if supports_tif {
            Some(
                time_in_force_to_binance_spot(time_in_force, use_gtd)
                    .map_err(|e| Self::command_validation_error(e.to_string()))?,
            )
        } else {
            None
        };

        let qty_str = quantity.to_string();
        let price_str = price.map(|p| format_spot_order_price(p, &instrument));
        let stop_price_str = trigger_price.map(|p| format_spot_order_price(p, &instrument));
        let iceberg_qty_str = display_qty
            .filter(|qty| *qty < quantity)
            .map(|qty| qty.to_string());
        let client_id_str = encode_broker_id(&client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID);

        if quote_quantity && binance_order_type != BinanceSpotOrderType::Market {
            return Err(Self::command_validation_error(
                "quoteOrderQty is only supported for MARKET orders",
            ));
        }

        let (base_qty, quote_qty) = if quote_quantity {
            (None, Some(qty_str.as_str()))
        } else {
            (Some(qty_str.as_str()), None)
        };

        let response = self
            .inner
            .new_order_full(
                symbol.as_str(),
                binance_side,
                binance_order_type,
                binance_tif,
                base_qty,
                quote_qty,
                price_str.as_deref(),
                Some(&client_id_str),
                stop_price_str.as_deref(),
                iceberg_qty_str.as_deref(),
            )
            .await?;

        parse_new_order_response_sbe(
            &response,
            account_id,
            &instrument,
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
            ts_init,
        )
        .map_err(|e| Self::response_parse_error(e.to_string()))
    }

    /// Submits multiple orders in a single batch request.
    ///
    /// Binance limits batch submit to 5 orders maximum.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or JSON parsing fails.
    pub async fn submit_order_list(
        &self,
        orders: &[BatchOrderItem],
    ) -> BinanceSpotHttpResult<Vec<BatchOrderResult>> {
        self.inner.batch_submit_orders(orders).await
    }

    /// Submits a Spot OCO order list.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or JSON parsing fails.
    pub async fn submit_oco_order_list(
        &self,
        params: &NewOcoOrderListParams,
    ) -> BinanceSpotHttpResult<NewOcoOrderListResponse> {
        self.inner.new_oco_order_list(params).await
    }

    /// Modifies an existing order (cancel and replace atomically).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not cached.
    /// - The order type or time-in-force is unsupported.
    /// - The request fails or SBE decoding fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn modify_order(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        time_in_force: TimeInForce,
        price: Option<Price>,
        use_gtd: bool,
        cancel_new_client_order_id: &str,
    ) -> anyhow::Result<OrderStatusReport> {
        let symbol = instrument_id.symbol.inner();
        let instrument = self
            .instrument_from_cache(symbol)
            .map_err(|e| Self::command_validation_error(e.to_string()))?;
        let ts_init = self.generate_ts_init();

        let binance_side = BinanceSide::try_from(order_side)
            .map_err(|e| Self::command_validation_error(e.to_string()))?;
        let binance_order_type = order_type_to_binance_spot(order_type, false)
            .map_err(|e| Self::command_validation_error(e.to_string()))?;
        let binance_tif = time_in_force_to_binance_spot(time_in_force, use_gtd)
            .map_err(|e| Self::command_validation_error(e.to_string()))?;

        let cancel_order_id: i64 = venue_order_id.inner().parse().map_err(|_| {
            Self::command_validation_error(format!("Invalid venue order ID: {venue_order_id}"))
        })?;

        let qty_str = quantity.to_string();
        let price_str = price.map(|p| p.to_string());
        let client_id_str = encode_broker_id(&client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID);

        let response = self
            .inner
            .cancel_replace_order(
                symbol.as_str(),
                binance_side,
                binance_order_type,
                Some(binance_tif),
                Some(&qty_str),
                price_str.as_deref(),
                Some(cancel_order_id),
                None,
                Some(cancel_new_client_order_id),
                Some(&client_id_str),
            )
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        parse_new_order_response_sbe(
            &response,
            account_id,
            &instrument,
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
            ts_init,
        )
        .map_err(|e| Self::response_parse_error(e.to_string()))
    }

    /// Cancels an existing order on the venue.
    ///
    /// Either `venue_order_id` or `client_order_id` must be provided.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn cancel_order(
        &self,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<VenueOrderId> {
        let (response, _) = self
            .cancel_order_responses(instrument_id, venue_order_id, client_order_id)
            .await?;
        Ok(VenueOrderId::new(response.order_id.to_string()))
    }

    pub(crate) async fn cancel_order_responses(
        &self,
        instrument_id: InstrumentId,
        venue_order_id: Option<VenueOrderId>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<(
        BinanceCancelOrderResponse,
        Option<BinanceCancelOrderListResponse>,
    )> {
        let symbol = instrument_id.symbol.inner();

        let order_id = match venue_order_id {
            Some(venue_order_id) => match venue_order_id.inner().parse::<i64>() {
                Ok(order_id) => Some(order_id),
                Err(e) if client_order_id.is_some() => {
                    log::warn!(
                        "Unable to parse venue_order_id {venue_order_id} for cancel, canceling by client_order_id: {e}"
                    );
                    None
                }
                Err(e) => {
                    return Err(Self::command_validation_error(format!(
                        "Invalid venue order ID: {e}"
                    )));
                }
            },
            None => None,
        };

        let client_id_str =
            client_order_id.map(|id| encode_broker_id(&id, BINANCE_NAUTILUS_SPOT_BROKER_ID));

        let (response, order_list) = self
            .inner
            .cancel_order_responses(symbol.as_str(), order_id, client_id_str.as_deref())
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        Ok((response, order_list))
    }

    /// Cancels multiple orders in a single batch request.
    ///
    /// Binance limits batch cancel to 5 orders maximum.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or JSON parsing fails.
    pub async fn batch_cancel_orders(
        &self,
        cancels: &[BatchCancelItem],
    ) -> BinanceSpotHttpResult<Vec<BatchCancelResult>> {
        self.inner.batch_cancel_orders(cancels).await
    }

    /// Cancels all open orders for a symbol.
    ///
    /// Returns the venue order IDs of all canceled orders.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or SBE decoding fails.
    pub async fn cancel_all_orders(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Vec<(VenueOrderId, ClientOrderId)>> {
        let responses = self.cancel_all_order_responses(instrument_id).await?;

        responses
            .into_iter()
            .flat_map(|response| match response {
                BinanceCancelOpenOrdersResponse::Order(response) => vec![response],
                BinanceCancelOpenOrdersResponse::OrderList(response) => response.order_reports,
            })
            .map(|response| {
                Ok((
                    VenueOrderId::new(response.order_id.to_string()),
                    decode_client_order_id(
                        &response.orig_client_order_id,
                        BINANCE_NAUTILUS_SPOT_BROKER_ID,
                    )?,
                ))
            })
            .collect()
    }

    /// Cancels all open orders and preserves the venue response shape.
    ///
    /// # Errors
    ///
    /// Returns an error if the request or response decoding fails.
    pub(crate) async fn cancel_all_order_responses(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Vec<BinanceCancelOpenOrdersResponse>> {
        let symbol = instrument_id.symbol.inner();

        let responses = self
            .inner
            .cancel_open_order_responses(symbol.as_str())
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        Ok(responses)
    }
}

fn spot_json_symbol_status(symbol: &BinanceSymbolJson) -> (InstrumentId, MarketStatusAction) {
    let id = InstrumentId::new(Symbol::from(symbol.symbol.as_str()), *BINANCE_VENUE);
    (id, spot_json_market_status(&symbol.status))
}

fn spot_sbe_symbol_status(symbol: &BinanceSymbolSbe) -> (InstrumentId, MarketStatusAction) {
    let id = InstrumentId::new(Symbol::from(symbol.symbol.as_str()), *BINANCE_VENUE);

    (
        id,
        MarketStatusAction::from(SymbolStatus::from(symbol.status)),
    )
}

fn spot_json_market_status(status: &str) -> MarketStatusAction {
    match status {
        "TRADING" => MarketStatusAction::Trading,
        "BREAK" => MarketStatusAction::Pause,
        _ => MarketStatusAction::NotAvailableForTrading,
    }
}

fn log_instrument_parse_error(
    config: &BinanceInstrumentProviderConfig,
    selector: &BinanceInstrumentSelector,
    instrument_id: InstrumentId,
    symbol: &str,
    error: &anyhow::Error,
) {
    let explicit = selector.is_explicit(instrument_id, symbol);
    if should_warn_on_instrument_parse_error(config.log_warnings, explicit, error) {
        log::warn!("Skipping Binance Spot instrument {symbol}: {error}");
    } else {
        log::debug!("Skipping Binance Spot instrument {symbol}: {error}");
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::atomic::{AtomicUsize, Ordering},
        time::Duration,
    };

    use axum::{
        Router,
        http::{Method, StatusCode},
        response::IntoResponse,
        routing::any,
    };
    use nautilus_model::instruments::stubs::currency_pair_btcusdt;
    use nautilus_network::ratelimiter::{RateLimiter, clock::MonotonicClock};
    use nautilus_testkit::http::assert_http_redirect_rejected;
    use parking_lot::Mutex;
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    #[rstest]
    #[case("MARK")]
    #[case("INDEX")]
    #[tokio::test]
    async fn test_request_bars_rejects_reference_candles(#[case] price_type: &str) {
        let client = BinanceSpotHttpClient::new(
            BinanceEnvironment::Live,
            nautilus_core::time::get_atomic_clock_realtime(),
            None,
            None,
            Some("http://127.0.0.1:1".to_string()),
            None,
            Some(1),
            None,
        )
        .unwrap();
        let error = client
            .request_bars(
                BarType::from(format!("BTCUSDT.BINANCE-1-MINUTE-{price_type}-EXTERNAL").as_str()),
                None,
                None,
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Binance Spot trade klines do not support {price_type} bars")
        );
    }
    use crate::spot::http::models::BinancePriceLevel;

    #[rstest]
    #[case::changed(false)]
    #[case::unchanged(true)]
    fn test_spot_snapshot_keeps_definitions_received_during_fetch(
        #[case] same_tick: bool,
        #[values(false, true)] replace: bool,
        #[values(5, 30)] eth_ts: u64,
    ) {
        let client = BinanceSpotHttpClient::new(
            BinanceEnvironment::Live,
            nautilus_core::time::get_atomic_clock_realtime(),
            None,
            None,
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let mut btc = currency_pair_btcusdt();
        let mut eth = nautilus_model::instruments::stubs::currency_pair_ethusdt();
        let requested_at = UnixNanos::from(10);
        btc.ts_init = requested_at;
        let snapshot = [InstrumentAny::from(btc.clone())];

        btc.ts_init = UnixNanos::from(20);
        btc.price_increment = Price::from("0.001");
        btc.price_precision = 3;
        if same_tick {
            let mut previous = btc.clone();
            previous.ts_init = UnixNanos::from(5);
            client.cache_execution_instrument(previous.into());
        }

        client.cache_execution_instrument(btc.clone().into());
        eth.ts_init = UnixNanos::from(eth_ts);
        client.cache_execution_instrument(eth.clone().into());

        client.cache_instruments_from_request(&snapshot, requested_at, replace);

        let cached_btc = client.get_instrument(&btc.raw_symbol.inner()).unwrap();
        let cached_eth = client.get_instrument(&eth.raw_symbol.inner());
        assert_eq!(cached_btc.ts_init(), UnixNanos::from(20));
        assert_eq!(cached_btc.price_increment(), Price::from("0.001"));
        assert_eq!(
            cached_eth.map(|row| (row.id(), row.ts_init())),
            (!replace || eth.ts_init > requested_at).then_some((eth.id, eth.ts_init)),
        );
    }

    #[tokio::test]
    async fn test_weighted_concurrent_clients_share_atomic_quota() {
        let requests = Arc::new(AtomicUsize::new(0));
        let captured = requests.clone();
        let response = include_str!("../../../test_data/spot/http_json/server_time_response.json");

        let app = Router::new().fallback(any(move || {
            let captured = captured.clone();
            async move {
                captured.fetch_add(1, Ordering::Relaxed);
                response
            }
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let quota = Quota::with_period(Duration::from_secs(3600))
            .unwrap()
            .allow_burst(NonZeroU32::new(30).unwrap());

        let limiter = Arc::new(RateLimiter::new_with_quota(
            None,
            vec![(Ustr::from(BINANCE_GLOBAL_RATE_KEY), quota)],
        ));
        let mut client = BinanceRawSpotHttpClient::new(
            BinanceEnvironment::Live,
            Some("key".into()),
            Some("secret".into()),
            Some(url.clone()),
            None,
            None,
            None,
        )
        .unwrap()
        .for_command(false);
        client.client = HttpClient::builder()
            .rate_limiters(vec![limiter.clone()])
            .build()
            .unwrap();
        let other = client.clone();

        let (first, second) = tokio::join!(
            async { client.get("exchangeInfo", None::<&()>).await },
            async { other.get("exchangeInfo", None::<&()>).await }
        );
        let successes = usize::from(first.is_ok()) + usize::from(second.is_ok());
        let blocked = usize::from(matches!(first, Err(BinanceSpotHttpError::RateLimitBlocked)))
            + usize::from(matches!(
                second,
                Err(BinanceSpotHttpError::RateLimitBlocked)
            ));
        let mut remaining = 0;
        while limiter
            .check_key(&Ustr::from(BINANCE_GLOBAL_RATE_KEY))
            .is_ok()
        {
            remaining += 1;
        }

        server.abort();

        assert_eq!(successes, 1);
        assert_eq!(blocked, 1);
        assert_eq!(remaining, 10);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_weighted_history_pages_consume_each_page() {
        let cursors = Arc::new(Mutex::new(Vec::new()));
        let captured = cursors.clone();
        let response = include_str!("../../../test_data/spot/http_json/server_time_response.json");

        let app = Router::new().fallback(any(move |uri: axum::http::Uri| {
            let captured = captured.clone();
            async move {
                let query: AHashMap<String, String> =
                    serde_urlencoded::from_str(uri.query().unwrap()).unwrap();
                captured.lock().push(query["fromId"].clone());
                response
            }
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let quota = Quota::with_period(Duration::from_secs(3600))
            .unwrap()
            .allow_burst(NonZeroU32::new(40).unwrap());

        let limiter = Arc::new(RateLimiter::new_with_quota(
            None,
            vec![(Ustr::from(BINANCE_GLOBAL_RATE_KEY), quota)],
        ));
        let mut client = BinanceRawSpotHttpClient::new(
            BinanceEnvironment::Live,
            Some("key".into()),
            Some("secret".into()),
            Some(url.clone()),
            None,
            None,
            None,
        )
        .unwrap()
        .for_command(false);
        client.client = HttpClient::builder()
            .rate_limiters(vec![limiter.clone()])
            .build()
            .unwrap();
        let mut responses = Vec::new();

        for from_id in [1, 101] {
            let params = [
                ("symbol", "BTCUSDT".to_string()),
                ("fromId", from_id.to_string()),
            ];
            responses.push(
                client
                    .get_signed_json("myTrades", Some(&params))
                    .await
                    .unwrap(),
            );
        }

        let exhausted = limiter
            .check_key(&Ustr::from(BINANCE_GLOBAL_RATE_KEY))
            .is_err();
        server.abort();

        assert_eq!(responses, vec![response.as_bytes().to_vec(); 2]);
        assert_eq!(*cursors.lock(), ["1", "101"]);
        assert!(exhausted);
    }

    #[rstest]
    #[case("time", 1)]
    #[case("exchangeInfo", 20)]
    #[tokio::test]
    async fn test_weighted_request_consumes_endpoint_cost(#[case] path: &str, #[case] weight: u32) {
        let requests = Arc::new(AtomicUsize::new(0));
        let captured = requests.clone();
        let response = include_str!("../../../test_data/spot/http_json/server_time_response.json");

        let app = Router::new().fallback(any(move || {
            let captured = captured.clone();
            async move {
                captured.fetch_add(1, Ordering::Relaxed);
                response
            }
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let quota = Quota::with_period(Duration::from_secs(3600))
            .unwrap()
            .allow_burst(NonZeroU32::new(weight).unwrap());

        let limiter = Arc::new(RateLimiter::<Ustr, MonotonicClock>::new_with_quota(
            None,
            vec![(Ustr::from(BINANCE_GLOBAL_RATE_KEY), quota)],
        ));
        let mut client = BinanceRawSpotHttpClient::new(
            BinanceEnvironment::Live,
            None,
            None,
            Some(url),
            None,
            None,
            None,
        )
        .unwrap()
        .for_command(false);
        client.client = HttpClient::builder()
            .rate_limiters(vec![limiter.clone()])
            .build()
            .unwrap();

        let first = client.get(path, None::<&()>).await;
        let blocked = client.get("time", None::<&()>).await;
        let exhausted = limiter
            .check_key(&Ustr::from(BINANCE_GLOBAL_RATE_KEY))
            .is_err();
        server.abort();

        assert_eq!(first.unwrap(), response.as_bytes());
        assert!(matches!(
            blocked,
            Err(BinanceSpotHttpError::RateLimitBlocked)
        ));
        assert!(exhausted);
        assert_eq!(requests.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_weighted_read_retry_consumes_each_attempt() {
        let requests = Arc::new(AtomicUsize::new(0));
        let captured = requests.clone();
        let response = include_str!("../../../test_data/spot/http_json/server_time_response.json");

        let app = Router::new().fallback(any(move || {
            let captured = captured.clone();
            async move {
                if captured.fetch_add(1, Ordering::Relaxed) == 0 {
                    (StatusCode::SERVICE_UNAVAILABLE, "retry").into_response()
                } else {
                    (StatusCode::OK, response).into_response()
                }
            }
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let quota = Quota::with_period(Duration::from_secs(3600))
            .unwrap()
            .allow_burst(NonZeroU32::new(40).unwrap());

        let limiter = Arc::new(RateLimiter::<Ustr, MonotonicClock>::new_with_quota(
            None,
            vec![(Ustr::from(BINANCE_GLOBAL_RATE_KEY), quota)],
        ));
        let mut client = BinanceRawSpotHttpClient::new(
            BinanceEnvironment::Live,
            None,
            None,
            Some(url),
            None,
            None,
            None,
        )
        .unwrap();
        client.client = HttpClient::builder()
            .rate_limiters(vec![limiter.clone()])
            .build()
            .unwrap();

        client.retry_manager = Arc::new(RetryManager::new(RetryConfig {
            max_retries: 1,
            initial_delay_ms: 1,
            max_delay_ms: 1,
            jitter_ms: 0,
            ..crate::common::http::retry_config()
        }));

        let path = "exchangeInfo";
        let result = client.get(path, None::<&()>).await;
        let exhausted = limiter
            .check_key(&Ustr::from(BINANCE_GLOBAL_RATE_KEY))
            .is_err();
        server.abort();

        assert_eq!(result.unwrap(), response.as_bytes());
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        assert!(exhausted);
    }

    #[rstest]
    #[case::venue_id(Some(21), None, None, Some(21))]
    #[case::original_client_id(None, Some("CwOOIPHSmYywx6jZX77TdL"), None, Some(20))]
    #[case::missing_venue_id(Some(22), None, None, None)]
    #[case::cancel_client_id(None, Some("pXLV6Hz6mprAcVYpVMTGgx"), None, None)]
    #[case::duplicate_child(Some(21), None, Some("duplicate"), None)]
    #[case::conflicting_member(None, Some("CwOOIPHSmYywx6jZX77TdL"), Some("conflict"), None)]
    #[case::ambiguous_member(None, Some("CwOOIPHSmYywx6jZX77TdL"), Some("ambiguous"), None)]
    #[tokio::test]
    async fn test_cancel_order_matches_unique_canceled_list_child(
        #[case] order_id: Option<i64>,
        #[case] client_id: Option<&str>,
        #[case] alteration: Option<&str>,
        #[case] expected_id: Option<i64>,
    ) {
        let fixture =
            include_str!("../../../test_data/spot/http_json/cancel_open_orders_response.json");
        let responses: Vec<Value> = serde_json::from_str(fixture).unwrap();
        let mut list = responses[2].clone();

        match alteration {
            Some("duplicate") => {
                let reports = list["orderReports"].as_array_mut().unwrap();
                reports.push(reports[1].clone());
            }
            Some("conflict" | "ambiguous") => {
                let claimed_id = list["orderReports"][0]["origClientOrderId"].clone();
                list["orderReports"][0]["origClientOrderId"] = serde_json::json!("other-child");
                list["orderReports"][1]["origClientOrderId"] = claimed_id.clone();
                if alteration == Some("ambiguous") {
                    list["orders"][1]["clientOrderId"] = claimed_id;
                }
            }
            None => {}
            Some(other) => panic!("Unexpected fixture alteration {other}"),
        }

        let app = Router::new().route(
            "/api/v3/order",
            axum::routing::delete(move || async move { axum::Json(list) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BinanceRawSpotHttpClient::new_with_json_responses(
            BinanceEnvironment::Live,
            Some("key".into()),
            Some("secret".into()),
            Some(url),
            None,
            None,
            None,
            true,
        )
        .unwrap();

        let result = client.cancel_order("BTCUSDT", order_id, client_id).await;
        server.abort();

        if let Some(expected_id) = expected_id {
            let child = result.unwrap();

            let expected_client_id = match expected_id {
                20 => "CwOOIPHSmYywx6jZX77TdL",
                21 => "461cPg51vQjV3zIMOXNz39",
                _ => panic!("Unexpected fixture order ID {expected_id}"),
            };

            assert_eq!(child.order_id, expected_id);
            assert_eq!(child.order_list_id, Some(1929));
            assert_eq!(child.orig_client_order_id, expected_client_id);
            assert_eq!(child.status, SbeOrderStatus::Canceled);
        } else {
            assert!(matches!(
                result,
                Err(BinanceSpotHttpError::ResponseParseError(message))
                    if message == "Order list 1929 did not identify one canceled child for the request"
            ));
        }
    }

    #[rstest]
    #[case::matching_wire_identity(true, false)]
    #[case::different_wire_identity(false, false)]
    #[case::mismatched_lookup(false, true)]
    #[tokio::test]
    async fn test_cancel_list_child_after_historical_lookup_keeps_wire_identity(
        #[case] matches: bool,
        #[case] bad_lookup: bool,
    ) {
        let legacy = "O-20260922-160119-V2-000-8";
        let client_order_id = encode_broker_id(
            &ClientOrderId::from(legacy),
            BINANCE_NAUTILUS_SPOT_BROKER_ID,
        );
        assert_eq!(
            legacy_client_order_id(&client_order_id, BINANCE_NAUTILUS_SPOT_BROKER_ID).as_deref(),
            Some(legacy)
        );
        let mut order: Value = serde_json::from_str(include_str!(
            "../../../test_data/spot/http_json/order_response.json"
        ))
        .unwrap();
        order["symbol"] = serde_json::json!("BTCUSDT");
        order["orderId"] = serde_json::json!(21);
        order["clientOrderId"] = serde_json::json!(if bad_lookup { "wrong-child" } else { legacy });
        let fixture =
            include_str!("../../../test_data/spot/http_json/cancel_open_orders_response.json");
        let responses: Vec<Value> = serde_json::from_str(fixture).unwrap();
        let mut list = responses[2].clone();
        if matches {
            list["orders"][1]["clientOrderId"] = serde_json::json!(legacy);
            list["orderReports"][1]["origClientOrderId"] = serde_json::json!(legacy);
        }

        let app = Router::new().route(
            "/api/v3/order",
            axum::routing::get(move |axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>| {
                let order = order.clone();

                async move {
                    if query.get("origClientOrderId").map(String::as_str) == Some(legacy) {
                        (axum::http::StatusCode::OK, axum::Json(order))
                    } else {
                        (axum::http::StatusCode::BAD_REQUEST, axum::Json(serde_json::json!({"code": -2013, "msg": "Order does not exist."})))
                    }
                }
            }).delete(move |axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>| async move {
                assert!(!bad_lookup, "Mismatched lookup must not send a DELETE");
                assert_eq!(query.get("orderId").map(String::as_str), Some("21"));
                assert!(!query.contains_key("origClientOrderId"));
                axum::Json(list)
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = BinanceRawSpotHttpClient::new_with_json_responses(
            BinanceEnvironment::Live,
            Some("key".into()),
            Some("secret".into()),
            Some(url),
            None,
            None,
            None,
            true,
        )
        .unwrap();

        let result = client
            .cancel_order("BTCUSDT", None, Some(&client_order_id))
            .await;
        server.abort();

        if bad_lookup {
            assert!(matches!(result,
                Err(BinanceSpotHttpError::ValidationError(message))
                    if message == "Cancel identity lookup returned a different order"));
        } else if matches {
            let report = result.unwrap();
            assert_eq!(
                (report.order_id, report.orig_client_order_id.as_str()),
                (21, legacy)
            );
        } else {
            assert!(matches!(result,
                Err(BinanceSpotHttpError::ResponseParseError(message))
                    if message == "Order list 1929 did not identify one canceled child for the request"));
        }
    }

    #[rstest]
    #[tokio::test]
    async fn test_cancel_bypasses_exhausted_order_bucket() {
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let app = Router::new().fallback(any(move |method: Method| {
            let captured = captured.clone();
            async move {
                captured.lock().push(method.clone());

                let body = if method == Method::DELETE {
                    include_str!("../../../test_data/spot/http_json/cancel_order_response.json")
                        .to_string()
                } else {
                    "{}".into()
                };

                (StatusCode::OK, body).into_response()
            }
        }));

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let mut client = BinanceRawSpotHttpClient::new_with_json_responses(
            BinanceEnvironment::Live,
            Some("key".into()),
            Some("secret".into()),
            Some(url),
            None,
            None,
            None,
            true,
        )
        .unwrap();
        client.client = HttpClient::builder()
            .keyed_quotas(
                client
                    .order_rate_keys
                    .iter()
                    .map(|key| {
                        (
                            key.clone(),
                            Quota::per_minute(std::num::NonZeroU32::MIN)
                                .allow_burst(std::num::NonZeroU32::MIN),
                        )
                    })
                    .collect(),
            )
            .build()
            .unwrap();

        let first = client.post_signed("order", None::<&()>).await;
        let blocked = client.post_signed("order", None::<&()>).await;
        let cancel = tokio::time::timeout(Duration::from_millis(250), async {
            client.cancel_order("LTCBTC", Some(4), None).await
        })
        .await
        .unwrap();

        server.abort();

        assert!(first.is_ok());
        assert!(matches!(
            blocked,
            Err(BinanceSpotHttpError::RateLimitBlocked)
        ));
        assert_eq!(cancel.unwrap().order_id, 4);
        assert_eq!(*requests.lock(), [Method::POST, Method::DELETE]);
    }

    #[tokio::test]
    async fn test_authenticated_client_rejects_redirects() {
        let client = BinanceRawSpotHttpClient::new(
            BinanceEnvironment::Testnet,
            Some("key".into()),
            Some("secret".into()),
            None,
            None,
            Some(3),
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
    fn test_schema_constants() {
        assert_eq!(BinanceRawSpotHttpClient::schema_id(), 3);
        assert_eq!(BinanceRawSpotHttpClient::schema_version(), 5);
        assert_eq!(BinanceSpotHttpClient::schema_id(), 3);
        assert_eq!(BinanceSpotHttpClient::schema_version(), 5);
    }

    #[rstest]
    fn test_sbe_schema_header() {
        assert_eq!(SBE_SCHEMA_HEADER, "3:5");
    }

    #[rstest]
    #[case::zero(None, 0, 7500, 5)]
    #[case::over_global_max(None, 7501, 7500, 500)]
    #[case::over_us_max(Some(BINANCE_US_SPOT_HTTP_URL), 5001, 5000, 250)]
    #[case::us_default_port(Some("https://api.binance.us:443"), 5001, 5000, 250)]
    #[case::us_lookalike_host(Some("https://api.binance.us.example.org"), 7501, 7500, 500)]
    #[tokio::test]
    async fn test_request_book_snapshot_rejects_invalid_depth(
        #[case] base_url: Option<&str>,
        #[case] depth: u32,
        #[case] max: u32,
        #[case] weight: usize,
    ) {
        let client = BinanceSpotHttpClient::new(
            BinanceEnvironment::Live,
            nautilus_core::time::get_atomic_clock_realtime(),
            None,
            None,
            base_url.map(str::to_owned),
            None,
            None,
            None,
        )
        .unwrap();
        let result = client
            .request_book_snapshot(InstrumentId::from("BTCUSDT.BINANCE"), Some(depth))
            .await;
        let admission = client.inner.rate_limit_keys(
            &Method::GET,
            "depth",
            &format!("symbol=BTCUSDT&limit={depth}"),
            false,
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            format!("Binance Spot order-book depth must be between 1 and {max}")
        );
        assert_eq!(admission.pacing.len(), weight);
    }

    #[rstest]
    fn test_parse_book_snapshot_response_rejects_negative_update_id() {
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let snapshot = BinanceDepth {
            last_update_id: -1,
            price_exponent: -2,
            qty_exponent: -5,
            bids: vec![],
            asks: vec![],
        };

        let error = BinanceSpotHttpClient::parse_book_snapshot_response(
            InstrumentId::from("BTCUSDT.BINANCE"),
            &instrument,
            &snapshot,
            UnixNanos::from(1_700_000_000_000_000_001_u64),
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "invalid negative order-book update ID");
    }

    #[rstest]
    fn test_parse_book_snapshot_response_rejects_negative_quantity() {
        let instrument = InstrumentAny::CurrencyPair(currency_pair_btcusdt());
        let snapshot = BinanceDepth {
            last_update_id: 12345,
            price_exponent: -2,
            qty_exponent: -5,
            bids: vec![BinancePriceLevel {
                price_mantissa: 4_200_001,
                qty_mantissa: -1,
            }],
            asks: vec![],
        };

        let error = BinanceSpotHttpClient::parse_book_snapshot_response(
            InstrumentId::from("BTCUSDT.BINANCE"),
            &instrument,
            &snapshot,
            UnixNanos::from(1_700_000_000_000_000_001_u64),
        )
        .unwrap_err();

        assert_eq!(error.to_string(), "invalid negative bid quantity");
    }

    #[rstest]
    fn test_parse_book_snapshot_response_keeps_prices_finer_than_tick_separate() {
        let symbol = serde_json::from_str(include_str!(
            "../../../test_data/spot/http_json/notional_min.json"
        ))
        .unwrap();
        let ts = UnixNanos::from(1_700_000_000_000_000_001_u64);
        let instrument = parse_spot_instrument_json_with_fees(&symbol, ts, ts).unwrap();
        let level = |price_mantissa, qty_mantissa| BinancePriceLevel {
            price_mantissa,
            qty_mantissa,
        };
        let snapshot = BinanceDepth {
            last_update_id: 12345,
            price_exponent: -3,
            qty_exponent: -1,
            bids: vec![level(100_000, 50), level(99_997, 1)],
            asks: vec![level(100_010, 30), level(100_013, 2)],
        };

        let book = BinanceSpotHttpClient::parse_book_snapshot_response(
            instrument.id(),
            &instrument,
            &snapshot,
            ts,
        )
        .unwrap();

        assert_eq!(
            (book.bids_as_map(None), book.asks_as_map(None)),
            (
                [(dec!(100), dec!(5)), (dec!(99.997), dec!(0.1))].into(),
                [(dec!(100.01), dec!(3)), (dec!(100.013), dec!(0.2))].into(),
            )
        );
    }

    #[rstest]
    fn test_default_headers_include_sbe() {
        let headers = BinanceRawSpotHttpClient::default_headers(&None, false);

        assert_eq!(headers.get("Accept"), Some(&"application/sbe".to_string()));
        assert_eq!(headers.get("X-MBX-SBE"), Some(&"3:5".to_string()));
    }

    #[rstest]
    fn test_json_headers_exclude_sbe() {
        let headers = BinanceRawSpotHttpClient::default_headers(&None, true);

        assert_eq!(headers.get("Accept"), Some(&"application/json".to_string()));
        assert_eq!(headers.get("X-MBX-SBE"), None);
    }

    #[rstest]
    fn test_spot_cancel_open_orders_from_json_decodes_mixed_results() {
        let bytes = serde_json::to_vec(&serde_json::json!([
            {
                "symbol": "BTCUSDT",
                "orderId": 11,
                "orderListId": -1,
                "clientOrderId": "cancel-11",
                "origClientOrderId": "orig-11",
                "transactTime": 1_734_300_000_000_i64,
                "price": "100.00",
                "origQty": "1.000",
                "executedQty": "0.000",
                "cummulativeQuoteQty": "0.00",
                "status": "CANCELED",
                "timeInForce": "GTC",
                "type": "LIMIT",
                "side": "SELL"
            },
            {
                "orderListId": 44,
                "contingencyType": "OCO",
                "listStatusType": "ALL_DONE",
                "listOrderStatus": "ALL_DONE",
                "listClientOrderId": "list-44",
                "transactionTime": 1_734_300_000_000_i64,
                "symbol": "BTCUSDT",
                "orders": [
                    {"symbol": "BTCUSDT", "orderId": 21, "clientOrderId": "orig-21"},
                    {"symbol": "BTCUSDT", "orderId": 22, "clientOrderId": "orig-22"}
                ],
                "orderReports": [
                    {
                        "symbol": "BTCUSDT",
                        "orderId": 21,
                        "orderListId": 44,
                        "clientOrderId": "cancel-list",
                        "origClientOrderId": "orig-21",
                        "transactTime": 1_734_300_000_000_i64,
                        "price": "101.00",
                        "origQty": "1.000",
                        "executedQty": "0.000",
                        "cummulativeQuoteQty": "0.00",
                        "status": "CANCELED",
                        "timeInForce": "GTC",
                        "type": "LIMIT_MAKER",
                        "side": "SELL"
                    },
                    {
                        "symbol": "BTCUSDT",
                        "orderId": 22,
                        "orderListId": 44,
                        "clientOrderId": "cancel-list",
                        "origClientOrderId": "orig-22",
                        "transactTime": 1_734_300_000_000_i64,
                        "price": "99.00",
                        "origQty": "1.000",
                        "executedQty": "0.000",
                        "cummulativeQuoteQty": "0.00",
                        "status": "CANCELED",
                        "timeInForce": "GTC",
                        "type": "STOP_LOSS_LIMIT",
                        "side": "SELL"
                    }
                ]
            }
        ]))
        .unwrap();

        let responses = spot_cancel_open_orders_from_json(&bytes).unwrap();

        assert_eq!(responses.len(), 2);
        assert!(matches!(
            &responses[0],
            BinanceCancelOpenOrdersResponse::Order(order) if order.order_id == 11
        ));
        let BinanceCancelOpenOrdersResponse::OrderList(order_list) = &responses[1] else {
            panic!("Expected JSON order-list result");
        };
        assert_eq!(order_list.order_list_id, 44);
        assert_eq!(order_list.transaction_time, 1_734_300_000_000_000);
        assert_eq!(order_list.orders.len(), 2);
        assert_eq!(order_list.order_reports.len(), 2);
        assert_eq!(order_list.order_reports[0].orig_client_order_id, "orig-21");
        assert_eq!(order_list.order_reports[1].orig_client_order_id, "orig-22");
    }

    #[rstest]
    fn test_spot_cancel_open_orders_from_json_rejects_partial_order_list_shape() {
        let bytes = br#"[{"orders": []}]"#;

        let error = spot_cancel_open_orders_from_json(bytes).unwrap_err();

        assert!(matches!(error, BinanceSpotHttpError::JsonError(_)));
    }

    #[rstest]
    fn test_spot_trades_from_json_preserves_all_fields() {
        let response: Vec<SpotTradeJson> = serde_json::from_value(serde_json::json!([{
            "id": 17,
            "price": "123.45",
            "qty": "0.06789",
            "quoteQty": "8.3810205",
            "time": 1_700_000_000_123_i64,
            "isBuyerMaker": true,
            "isBestMatch": false
        }]))
        .unwrap();

        let parsed = spot_trades_from_json(response).unwrap();

        assert_eq!(parsed.price_exponent, -7);
        assert_eq!(parsed.qty_exponent, -5);
        assert_eq!(parsed.trades.len(), 1);
        assert_eq!(parsed.trades[0].id, 17);
        assert_eq!(parsed.trades[0].price_mantissa, 1_234_500_000);
        assert_eq!(parsed.trades[0].qty_mantissa, 6_789);
        assert_eq!(parsed.trades[0].quote_qty_mantissa, 83_810_205);
        assert_eq!(parsed.trades[0].time, 1_700_000_000_123_000);
        assert!(parsed.trades[0].is_buyer_maker);
        assert!(!parsed.trades[0].is_best_match);
    }

    #[rstest]
    fn test_spot_agg_trades_from_json_preserves_all_fields() {
        let response: Vec<SpotAggTradeJson> = serde_json::from_value(serde_json::json!([{
            "a": 21,
            "p": "432.10",
            "q": "1.234",
            "f": 31,
            "l": 32,
            "T": 1_700_000_000_456_i64,
            "m": false,
            "M": true
        }]))
        .unwrap();

        let parsed = spot_agg_trades_from_json(response).unwrap();

        assert_eq!(parsed.price_exponent, -2);
        assert_eq!(parsed.qty_exponent, -3);
        assert_eq!(parsed.trades.len(), 1);
        assert_eq!(parsed.trades[0].id, 21);
        assert_eq!(parsed.trades[0].price_mantissa, 43_210);
        assert_eq!(parsed.trades[0].qty_mantissa, 1_234);
        assert_eq!(parsed.trades[0].first_trade_id, 31);
        assert_eq!(parsed.trades[0].last_trade_id, 32);
        assert_eq!(parsed.trades[0].time, 1_700_000_000_456_000);
        assert!(!parsed.trades[0].is_buyer_maker);
        assert!(parsed.trades[0].is_best_match);
    }

    #[rstest]
    fn test_spot_klines_from_json_preserves_all_fields() {
        let response: Vec<SpotKlineJson> = serde_json::from_value(serde_json::json!([[
            1_700_000_000_000_i64,
            "10.10",
            "11.20",
            "9.30",
            "10.40",
            "12.345",
            1_700_000_059_999_i64,
            "128.765",
            37,
            "5.432",
            "56.789",
            "0"
        ]]))
        .unwrap();

        let (parsed, error) = spot_klines_from_json(response).unwrap();
        let kline = &parsed.klines[0];

        assert!(error.is_none());
        assert_eq!(parsed.price_exponent, -3);
        assert_eq!(parsed.qty_exponent, -3);
        assert_eq!(parsed.klines.len(), 1);
        assert_eq!(kline.open_time, 1_700_000_000_000_000);
        assert_eq!(kline.open_price, 10_100);
        assert_eq!(kline.high_price, 11_200);
        assert_eq!(kline.low_price, 9_300);
        assert_eq!(kline.close_price, 10_400);
        assert_eq!(i128::from_le_bytes(kline.volume), 12_345);
        assert_eq!(kline.close_time, 1_700_000_059_999_000);
        assert_eq!(i128::from_le_bytes(kline.quote_volume), 128_765);
        assert_eq!(kline.num_trades, 37);
        assert_eq!(i128::from_le_bytes(kline.taker_buy_base_volume), 5_432);
        assert_eq!(i128::from_le_bytes(kline.taker_buy_quote_volume), 56_789);
    }

    #[rstest]
    fn test_spot_account_from_json_preserves_all_fields() {
        let response: SpotAccountJson = serde_json::from_value(serde_json::json!({
            "commissionRates": {
                "maker": "0.0008",
                "taker": "0.0011",
                "buyer": "0.0002",
                "seller": "0.0003"
            },
            "canTrade": true,
            "canWithdraw": false,
            "canDeposit": true,
            "requireSelfTradePrevention": true,
            "preventSor": false,
            "updateTime": 1_700_000_000_789_i64,
            "accountType": "SPOT",
            "balances": [{"asset": "USD", "free": "123.45", "locked": "6.789"}]
        }))
        .unwrap();

        let account = spot_account_from_json(response).unwrap();

        assert_eq!(account.commission_exponent, -4);
        assert_eq!(account.maker_commission_mantissa, 8);
        assert_eq!(account.taker_commission_mantissa, 11);
        assert_eq!(account.buyer_commission_mantissa, 2);
        assert_eq!(account.seller_commission_mantissa, 3);
        assert!(account.can_trade);
        assert!(!account.can_withdraw);
        assert!(account.can_deposit);
        assert!(account.require_self_trade_prevention);
        assert!(!account.prevent_sor);
        assert_eq!(account.update_time, 1_700_000_000_789_000);
        assert_eq!(account.account_type, "SPOT");
        assert_eq!(account.balances.len(), 1);
        assert_eq!(account.balances[0].asset, "USD");
        assert_eq!(account.balances[0].free_mantissa, 123_450);
        assert_eq!(account.balances[0].locked_mantissa, 6_789);
        assert_eq!(account.balances[0].exponent, -3);
    }

    #[rstest]
    fn test_spot_cancel_replace_json_uses_nested_new_order_response() {
        let response: SpotCancelReplaceJson = serde_json::from_value(serde_json::json!({
            "cancelResult": "SUCCESS",
            "newOrderResult": "SUCCESS",
            "cancelResponse": {},
            "newOrderResponse": {
                "symbol": "ETHUSD",
                "orderId": 101,
                "orderListId": -1,
                "clientOrderId": "new-order",
                "transactTime": 1_700_000_000_123_i64,
                "price": "12.34",
                "origQty": "5.678",
                "executedQty": "1.234",
                "cummulativeQuoteQty": "15.22756",
                "status": "PARTIALLY_FILLED",
                "timeInForce": "GTC",
                "type": "LIMIT",
                "side": "BUY",
                "stopPrice": "11.11",
                "workingTime": 1_700_000_000_124_i64,
                "selfTradePreventionMode": "EXPIRE_MAKER",
                "fills": [{
                    "price": "12.34",
                    "qty": "1.234",
                    "commission": "0.001234",
                    "commissionAsset": "USD",
                    "tradeId": 44
                }]
            }
        }))
        .unwrap();

        let order = spot_new_order_from_json(response.new_order_response).unwrap();

        assert_eq!(order.price_exponent, -2);
        assert_eq!(order.qty_exponent, -3);
        assert_eq!(order.order_id, 101);
        assert_eq!(order.order_list_id, None);
        assert_eq!(order.transact_time, 1_700_000_000_123_000);
        assert_eq!(order.price_mantissa, 1_234);
        assert_eq!(order.orig_qty_mantissa, 5_678);
        assert_eq!(order.executed_qty_mantissa, 1_234);
        assert_eq!(order.cummulative_quote_qty_mantissa, 1_522_756);
        assert_eq!(order.status, SbeOrderStatus::PartiallyFilled);
        assert_eq!(order.time_in_force, SbeTimeInForce::Gtc);
        assert_eq!(order.order_type, SbeOrderType::Limit);
        assert_eq!(order.side, SbeOrderSide::Buy);
        assert_eq!(order.stop_price_mantissa, Some(1_111));
        assert_eq!(order.working_time, Some(1_700_000_000_124_000));
        assert_eq!(
            order.self_trade_prevention_mode,
            SbeSelfTradePreventionMode::ExpireMaker
        );
        assert_eq!(order.client_order_id, "new-order");
        assert_eq!(order.symbol, "ETHUSD");
        assert_eq!(order.fills.len(), 1);
        assert_eq!(order.fills[0].price_mantissa, 1_234);
        assert_eq!(order.fills[0].qty_mantissa, 1_234);
        assert_eq!(order.fills[0].commission_mantissa, 1_234);
        assert_eq!(order.fills[0].commission_exponent, -6);
        assert_eq!(order.fills[0].commission_asset, "USD");
        assert_eq!(order.fills[0].trade_id, Some(44));
        assert_eq!(order.expiry_reason, None);
    }

    #[rstest]
    fn test_rate_limit_config() {
        let config = BinanceRawSpotHttpClient::rate_limit_config();

        assert!(config.default_quota.is_some());
        // Spot has 2 ORDERS quotas (SECOND and DAY)
        assert_eq!(config.order_keys.len(), 2);
    }

    #[rstest]
    fn test_quota_from_unknown_interval_returns_none() {
        let quota = BinanceRateLimitQuota {
            rate_limit_type: BinanceRateLimitType::Orders,
            interval: BinanceRateLimitInterval::Unknown,
            interval_num: 1,
            limit: 10,
        };

        assert!(BinanceRawSpotHttpClient::quota_from(&quota).is_none());
    }

    fn create_test_raw_client() -> BinanceRawSpotHttpClient {
        BinanceRawSpotHttpClient::new(
            BinanceEnvironment::Live,
            None,
            None,
            Some("http://127.0.0.1:1".to_string()),
            None,
            Some(1),
            None,
        )
        .unwrap()
    }

    #[rstest]
    #[case::limit(
        AggTradesParams {
            symbol: "BTCUSDT".to_string(),
            from_id: None,
            start_time: None,
            end_time: None,
            limit: Some(1001),
        },
        "Validation error: aggregate trade limit must not exceed 1000"
    )]
    #[case::bounds(
        AggTradesParams {
            symbol: "BTCUSDT".to_string(),
            from_id: None,
            start_time: Some(2000),
            end_time: Some(1000),
            limit: Some(1000),
        },
        "Validation error: aggregate trade startTime must not exceed endTime"
    )]
    #[tokio::test]
    async fn test_agg_trades_rejects_invalid_bounds(
        #[case] params: AggTradesParams,
        #[case] expected: &str,
    ) {
        let error = create_test_raw_client()
            .agg_trades(&params)
            .await
            .unwrap_err();

        assert_eq!(error.to_string(), expected);
    }
}
