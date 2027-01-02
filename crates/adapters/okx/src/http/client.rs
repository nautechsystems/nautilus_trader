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

//! Provides an ergonomic wrapper around the **OKX v5 REST API** -
//! <https://www.okx.com/docs-v5/en/>.
//!
//! The core type exported by this module is [`OKXHttpClient`].  It offers an
//! interface to all exchange endpoints currently required by NautilusTrader.
//!
//! Key responsibilities handled internally:
//! • Request signing and header composition for private routes (HMAC-SHA256).
//! • Rate-limiting based on the public OKX specification.
//! • Deserialization of JSON payloads into domain models.
//! • Conversion of raw exchange errors into the rich [`OKXHttpError`] enum.
//!
//! # Official Documentation
//!
//! | Endpoint                 | Reference                                              |
//! |--------------------------|--------------------------------------------------------|
//! | Market data              | <https://www.okx.com/docs-v5/en/#rest-api-market-data> |
//! | Account & positions      | <https://www.okx.com/docs-v5/en/#rest-api-account>     |
//! | Funding & asset balances | <https://www.okx.com/docs-v5/en/#rest-api-funding>     |

use std::{
    collections::HashMap,
    fmt::Debug,
    num::NonZeroU32,
    str::FromStr,
    sync::{
        Arc, LazyLock, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use indexmap::IndexMap;
use jiff::Timestamp;
use nautilus_common::{cache::InstrumentLookupError, live::dst::time};
use nautilus_core::{
    AtomicMap, AtomicTime, Params, UnixNanos, datetime::NANOSECONDS_IN_MILLISECOND,
    env::get_or_env_var, string::secret::REDACTED, time::get_atomic_clock_realtime,
};
use nautilus_model::{
    data::{
        self, Bar, BarType, BookOrder, FundingRateUpdate, IndexPriceUpdate, MarkPriceUpdate,
        OrderBookDelta, OrderBookDeltas, TradeTick,
        bar::{get_bar_interval_ns, get_time_bar_bounds},
    },
    enums::{
        AccountType, AggregationSource, BarAggregation, BookAction, BookType, OrderSide,
        OrderStatus, OrderType, PositionSide, PriceType, RecordFlag, TimeInForce, TriggerType,
    },
    events::{AccountState, account::state::BALANCES_SNAPSHOT_COMPLETE_INFO_KEY},
    identifiers::{AccountId, ClientOrderId, InstrumentId, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    orderbook::OrderBook,
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{Currency, Price, Quantity},
};
use nautilus_network::{
    http::{
        HttpClient, HttpRedirectPolicy, HttpResponse, Method, StatusCode,
        create_standard_nautilus_headers, parse_retry_after,
    },
    ratelimiter::quota::Quota,
    retry::{RetryConfig, RetryError, RetryManager},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::value::RawValue;
use thiserror::Error;
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    error::OKXHttpError,
    models::{
        OKXAccount, OKXAccountBill, OKXAccountConfiguration, OKXAmendAlgoOrderRequest,
        OKXAmendAlgoOrderResponse, OKXAmendOrderRequest, OKXAttachAlgoOrdRequest,
        OKXCancelAlgoOrderRequest, OKXCancelAlgoOrderResponse, OKXCancelAllSpreadOrdersRequest,
        OKXCancelOrderRequest, OKXCancelOrderResponse, OKXCancelSpreadOrderRequest,
        OKXDeltaHedgeCurrency, OKXEventContractEvent, OKXEventContractMarket,
        OKXEventContractSeries, OKXFeeRate, OKXFundingRateHistory, OKXIndexTicker, OKXMarkPrice,
        OKXOptionSummary, OKXOrderAlgo, OKXOrderBookSnapshot, OKXOrderHistory,
        OKXPlaceAlgoOrderAck, OKXPlaceAlgoOrderEnvelope, OKXPlaceAlgoOrderRequest,
        OKXPlaceAlgoOrderResponse, OKXPlaceOrderRequest, OKXPlaceOrderResponse,
        OKXPlaceSpreadOrderRequest, OKXPosition, OKXPositionHistory, OKXPositionTier,
        OKXPriceLimit, OKXRpiOrderBookSnapshot, OKXServerTime, OKXSpread, OKXSpreadOrder,
        OKXSpreadTrade, OKXTransactionDetail, OKXTransactionDetailWithFillTime,
    },
    query::{
        ActivateFeatureParams, GetAccountBillsParams, GetAlgoOrderParams,
        GetAlgoOrderParamsBuilder, GetAlgoOrdersParams, GetAlgoOrdersParamsBuilder,
        GetCandlesticksParams, GetCandlesticksParamsBuilder, GetDeltaHedgeCurrenciesParams,
        GetEventContractEventsParams, GetEventContractMarketsParams, GetEventContractSeriesParams,
        GetFundingRateHistoryParams, GetIndexTickerParams, GetIndexTickerParamsBuilder,
        GetInstrumentsParams, GetInstrumentsParamsBuilder, GetMarkPriceParams,
        GetMarkPriceParamsBuilder, GetOptionSummaryParams, GetOrderBookParams,
        GetOrderHistoryParams, GetOrderHistoryParamsBuilder, GetOrderListParams,
        GetOrderListParamsBuilder, GetOrderParams, GetOrderParamsBuilder, GetPositionTiersParams,
        GetPositionsHistoryParams, GetPositionsParams, GetPositionsParamsBuilder,
        GetPriceLimitParams, GetPriceLimitParamsBuilder, GetRpiOrderBookParams,
        GetSpreadOrderParams, GetSpreadOrderParamsBuilder, GetSpreadOrdersParams,
        GetSpreadOrdersParamsBuilder, GetSpreadTradesParams, GetSpreadTradesParamsBuilder,
        GetSpreadsParams, GetTradeFeeParams, GetTradesParams, GetTradesParamsBuilder,
        GetTransactionDetailsParams, GetTransactionDetailsParamsBuilder, SetPositionModeParams,
        SetPositionModeParamsBuilder,
    },
};
use crate::{
    common::{
        consts::{
            OKX_FIELD_SCODE, OKX_FIELD_SMSG, OKX_HTTP_CANCEL_BATCH_SIZE, OKX_HTTP_URL,
            OKX_NAUTILUS_BROKER_ID, OKX_POST_ONLY_CANCEL_REASON, OKX_POST_ONLY_CANCEL_SOURCE,
            OKX_SUPPORTED_ORDER_TYPES, instrument_family_in_scope, okx_algo_target_currency,
            okx_market_target_currency, okx_reduce_only_wire_value,
            spot_trade_quote_ccy_wire_value, validate_algo_trigger_type,
            validate_order_time_in_force, validate_regular_order_params,
        },
        credential::Credential,
        enums::{
            OKXAdvanceOrderType, OKXAlgoOrderStatus, OKXAlgoOrderType, OKXEnvironment,
            OKXInstrumentStatus, OKXInstrumentType, OKXMarginMode, OKXOrderStatus, OKXOrderType,
            OKXPositionMode, OKXPositionSide, OKXSide, OKXSpreadTradeState, OKXTradeMode,
            OKXTriggerType, conditional_order_to_algo_type,
        },
        models::OKXInstrument,
        parse::{
            INST_ID_CODE_INFO_KEY, TRADE_QUOTE_CCY_LIST_INFO_KEY, extract_inst_family,
            is_okx_spread_symbol, is_order_status_report_more_advanced,
            merge_event_series_definition, okx_instrument_type, okx_instrument_type_from_symbol,
            parse_account_state_with_completeness, parse_base_quote_from_symbol, parse_candlestick,
            parse_fill_report, parse_funding_rate, parse_index_price_update, parse_instrument_any,
            parse_instrument_id, parse_mark_price_update, parse_millisecond_timestamp,
            parse_order_status_report, parse_position_status_report, parse_price, parse_quantity,
            parse_spot_position_quantity, parse_spread_fill_report, parse_spread_instrument,
            parse_spread_order_status_report, parse_trade_tick, prefer_rpi_response_fields,
        },
    },
    http::models::{OKXCandlestick, OKXTrade},
    websocket::{messages::OKXAlgoOrderMsg, parse::parse_algo_order_status_report},
};

const OKX_SUCCESS_CODE: &str = "0";
const OKX_PARTIAL_SUCCESS_CODE: &str = "2";
const RETRY_AFTER_HEADER: &str = "Retry-After";
const OKX_DELTA_HEDGE_CURRENCIES_PATH: &str = "/api/v5/public/delta-hedge-currencies";

#[derive(Debug, Error)]
#[error("Failed to parse instrument {symbol}: {source}")]
pub(crate) struct OKXInstrumentDefinitionError {
    symbol: String,
    #[source]
    source: anyhow::Error,
}

impl OKXInstrumentDefinitionError {
    fn new(symbol: &str, source: anyhow::Error) -> Self {
        Self {
            symbol: symbol.to_string(),
            source,
        }
    }

    fn unexpected_id(requested: InstrumentId, received: InstrumentId) -> Self {
        Self::new(
            requested.symbol.as_str(),
            anyhow::anyhow!("expected instrument {requested}, received {received}"),
        )
    }
}

pub(crate) struct InstrumentMetadata {
    pub(crate) symbol: Ustr,
    pub(crate) ts_init: UnixNanos,
    code: Option<u64>,
    currencies: Vec<Ustr>,
}

impl InstrumentMetadata {
    pub(crate) fn new(row: &OKXInstrument, ts_init: UnixNanos) -> Option<Self> {
        (row.inst_id_code.is_some() || !row.trade_quote_ccy_list.is_empty()).then(|| Self {
            symbol: row.inst_id,
            ts_init,
            code: row.inst_id_code,
            currencies: row.trade_quote_ccy_list.clone(),
        })
    }
}

pub(crate) fn parse_instrument_batch(
    rows: &[OKXInstrument],
    ts_init: UnixNanos,
    mut on_instrument: impl FnMut(&OKXInstrument, InstrumentAny),
) -> Vec<String> {
    let mut failures = Vec::new();

    for row in rows {
        if row.state == OKXInstrumentStatus::Preopen {
            continue;
        }

        match parse_instrument_any(row, None, None, ts_init) {
            Ok(Some(instrument)) => on_instrument(row, instrument),
            Ok(None) => {}
            Err(e) => failures.push(format!("Failed to parse instrument {}: {e}", row.inst_id)),
        }
    }

    failures
}

fn unmatched_instrument_error(requested: InstrumentId, received: Option<Ustr>) -> anyhow::Error {
    match received {
        Some(symbol) => {
            OKXInstrumentDefinitionError::unexpected_id(requested, parse_instrument_id(symbol))
                .into()
        }
        None => InstrumentLookupError::not_found(requested).into(),
    }
}

#[derive(Debug, Error)]
#[error("Failed to parse active order report: {0}")]
pub(crate) struct OKXActiveOrderReportError(#[source] anyhow::Error);

#[derive(Debug, Error)]
#[error("Could not resolve OKX chase trigger status for {0:?}")]
pub(crate) struct OKXUnresolvedChaseOrderError(Option<InstrumentId>);

#[derive(Debug, Error)]
#[error("Failed to fetch pending algo order reports: {source}")]
pub(crate) struct OKXPendingAlgoOrderReportsError {
    #[source]
    source: anyhow::Error,
}

impl OKXPendingAlgoOrderReportsError {
    fn new(source: anyhow::Error) -> Self {
        Self { source }
    }
}

// OKX omits `data` from gateway errors such as authentication failures
#[derive(Deserialize)]
struct OKXErrorEnvelope {
    code: String,
    msg: String,
}

fn resolve_okx_error_code(response_body: &[u8], envelope_code: &str) -> String {
    if let Ok(payload) = serde_json::from_slice::<serde_json::Value>(response_body)
        && let Some(s_code) = payload
            .get("data")
            .and_then(serde_json::Value::as_array)
            .and_then(|items| items.first())
            .and_then(|item| item.get(OKX_FIELD_SCODE))
            .and_then(serde_json::Value::as_str)
    {
        let s_code = s_code.trim();
        if !s_code.is_empty() {
            return s_code.to_string();
        }
    }

    envelope_code.to_string()
}

fn resolve_okx_error_message(response_body: &[u8], top_level_msg: &str) -> String {
    let message = top_level_msg.trim();
    let is_generic_top_level = message.eq_ignore_ascii_case("All operations failed");
    if !message.is_empty() && !is_generic_top_level {
        return message.to_string();
    }

    if let Ok(payload) = serde_json::from_slice::<serde_json::Value>(response_body)
        && let Some(first_item) = payload
            .get("data")
            .and_then(serde_json::Value::as_array)
            .and_then(|items| items.first())
    {
        if let Some(s_msg) = first_item
            .get(OKX_FIELD_SMSG)
            .and_then(serde_json::Value::as_str)
        {
            let s_msg = s_msg.trim();
            if !s_msg.is_empty() {
                return s_msg.to_string();
            }
        }

        if let Some(s_code) = first_item
            .get(OKX_FIELD_SCODE)
            .and_then(serde_json::Value::as_str)
        {
            let s_code = s_code.trim();
            if !s_code.is_empty() {
                return s_code.to_string();
            }
        }
    }

    String::new()
}

fn deserialize_okx_response<T: DeserializeOwned>(
    response_body: &[u8],
) -> Result<OKXResponse<T>, OKXHttpError> {
    if response_body.is_empty() {
        return Err(OKXHttpError::EmptyResponse);
    }

    let contains_legacy_rpi_name = [br#""elp""#.as_slice(), br#""elpMaker""#.as_slice()]
        .iter()
        .any(|name| {
            response_body
                .windows(name.len())
                .any(|window| window == *name)
        });

    if !contains_legacy_rpi_name {
        return serde_json::from_slice(response_body)
            .map_err(|e| classify_response_decode_error(&e));
    }

    let mut value: serde_json::Value =
        serde_json::from_slice(response_body).map_err(|e| classify_response_decode_error(&e))?;
    prefer_rpi_response_fields(&mut value);
    serde_json::from_value(value).map_err(|e| classify_response_decode_error(&e))
}

fn decode_okx_response<T: DeserializeOwned>(
    resp: &HttpResponse,
    retry_after: Option<Duration>,
    accepts_partial_success: bool,
) -> Result<Vec<T>, OKXHttpError> {
    if resp.status.is_success() {
        let okx_response: OKXResponse<T> = deserialize_okx_response(&resp.body)?;
        if okx_response.code != OKX_SUCCESS_CODE
            && !(accepts_partial_success && okx_response.code == OKX_PARTIAL_SUCCESS_CODE)
        {
            let error_code = resolve_okx_error_code(&resp.body, &okx_response.code);
            let message = resolve_okx_error_message(&resp.body, &okx_response.msg);
            return Err(OKXHttpError::from_venue_response(
                error_code,
                message,
                retry_after,
            ));
        }

        Ok(okx_response.data)
    } else {
        let status =
            StatusCode::from_u16(resp.status.as_u16()).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let error_body = String::from_utf8_lossy(&resp.body);

        if status == StatusCode::NOT_FOUND {
            log::debug!("HTTP 404 with body: {error_body}");
        } else {
            log::debug!(
                "HTTP error {} with body: {error_body}",
                resp.status.as_str()
            );
        }

        if let Ok(envelope) = serde_json::from_slice::<OKXErrorEnvelope>(&resp.body) {
            let error_code = resolve_okx_error_code(&resp.body, &envelope.code);
            let message = resolve_okx_error_message(&resp.body, &envelope.msg);
            return Err(OKXHttpError::from_venue_response(
                error_code,
                message,
                retry_after,
            ));
        }

        Err(unstructured_http_error(status, &error_body, retry_after))
    }
}

fn unstructured_http_error(
    status: StatusCode,
    body: &str,
    retry_after: Option<Duration>,
) -> OKXHttpError {
    if status.as_u16() >= 500 || status == StatusCode::TOO_MANY_REQUESTS {
        OKXHttpError::RetryableStatus {
            status,
            body: body.to_owned(),
            retry_after,
        }
    } else {
        OKXHttpError::UnexpectedStatus {
            status,
            body: body.to_owned(),
        }
    }
}

fn classify_response_decode_error(error: &serde_json::Error) -> OKXHttpError {
    if error.is_data() {
        OKXHttpError::ResponseDecoding(error.to_string())
    } else {
        OKXHttpError::MalformedResponse(error.to_string())
    }
}

fn retry_after(headers: &HashMap<String, String>, now: Timestamp) -> Option<Duration> {
    let value = headers.get(RETRY_AFTER_HEADER)?;
    let delay = parse_retry_after(value, now);
    if delay.is_none() {
        log::warn!("Invalid OKX response header {RETRY_AFTER_HEADER}={value:?}");
    }

    delay
}

/// Default OKX REST API rate limit: 500 requests per 2 seconds.
///
/// - Sub-account order limit: 1000 requests per 2 seconds.
/// - Account balance: 10 requests per 2 seconds.
/// - Account instruments: 20 requests per 2 seconds.
///
/// We use a conservative 250 requests per second (500 per 2 seconds) as a general limit
/// that should accommodate most use cases while respecting OKX's documented limits.
pub static OKX_REST_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(250).expect("non-zero")).expect("valid constant")
});

const OKX_HISTORY_TRADES: &str = "/api/v5/market/history-trades";
const OKX_CANDLES: &str = "/api/v5/market/candles";
const OKX_HISTORY_CANDLES: &str = "/api/v5/market/history-candles";
const OKX_FUNDING_RATE_HISTORY: &str = "/api/v5/public/funding-rate-history";
const OKX_GLOBAL_RATE_KEY: &str = "okx:global";

const OKX_HTTP_CANCEL_BATCHES_PER_WINDOW: usize = 300 / OKX_HTTP_CANCEL_BATCH_SIZE;
const OKX_HTTP_CANCEL_WINDOW: Duration = Duration::from_secs(2);

// OKX returns at most 100 records per page for order, fill, and algo endpoints
const OKX_PAGE_SIZE: usize = 100;

// Safety cap on paginated reconciliation fetches to avoid unbounded loops
const MAX_RECONCILIATION_PAGES: usize = 50;
const MAX_CHASE_DETAIL_LOOKUPS: usize = 100;

#[derive(Clone, Copy, Debug)]
pub(crate) struct ReportInstrumentScope<'a> {
    pub instrument_types: &'a [OKXInstrumentType],
    pub load_spreads: bool,
    pub margin_mode: Option<OKXMarginMode>,
}

impl ReportInstrumentScope<'_> {
    pub(crate) fn validate_position_margin(&self, position: &OKXPosition) -> anyhow::Result<()> {
        if let Some(expected) = self.margin_mode
            && matches!(
                position.inst_type,
                OKXInstrumentType::Swap | OKXInstrumentType::Futures
            )
            && matches!(
                position.pos_side,
                OKXPositionSide::Long | OKXPositionSide::Short
            )
            && position.mgn_mode != expected
            && !Decimal::from_str(&position.pos)?.is_zero()
        {
            anyhow::bail!(
                "OKX long/short position {} uses margin mode {}, expected {expected}; mixed margin modes are not supported",
                position.inst_id,
                position.mgn_mode,
            );
        }

        Ok(())
    }
}

#[derive(Debug)]
pub(crate) struct ReportSweep<T> {
    pub reports: Vec<T>,
    pub complete: bool,
}

pub(crate) struct RegularOrderReportSweep {
    pub reports: Vec<OrderStatusReport>,
    pub complete: bool,
    regular_by_algo_id: AHashMap<VenueOrderId, RegularAlgoOrderLink>,
}

struct RegularAlgoOrderLink {
    venue_order_id: Option<VenueOrderId>,
    has_open_order: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum FillHistory {
    Recent,
    Extended,
}

#[derive(Debug)]
pub(crate) struct AlgoOrderReportSweep {
    pub reports: Vec<OrderStatusReport>,
    pub complete: bool,
    pub ambiguous_triggered_child_ids: AHashSet<VenueOrderId>,
    pub chase_orders: AHashMap<ClientOrderId, ChaseOrderLink>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ChaseOrderLink {
    pub instrument_id: InstrumentId,
    pub parent: VenueOrderId,
    pub chase: Option<VenueOrderId>,
    pub regular: Option<VenueOrderId>,
}

struct PageSweep<T> {
    items: Vec<T>,
    complete: bool,
}

impl<T> PageSweep<T> {
    fn from_pages(items: Vec<T>, exhausted: bool) -> Self {
        Self {
            complete: !exhausted,
            items,
        }
    }
}

enum InstrumentResolution {
    Found(Box<InstrumentAny>),
    Skip,
    Incomplete,
}

/// Represents an OKX HTTP response.
#[derive(Debug, Serialize, Deserialize)]
pub struct OKXResponse<T> {
    /// The OKX response code, which is `"0"` for success.
    pub code: String,
    /// A message string which can be informational or describe an error cause.
    pub msg: String,
    /// The typed data returned by the OKX endpoint.
    pub data: Vec<T>,
}

/// Provides a raw HTTP client for interacting with the [OKX](https://okx.com) REST API.
///
/// This client wraps the underlying [`HttpClient`] to handle functionality
/// specific to OKX, such as request signing (for authenticated endpoints),
/// forming request URLs, and deserializing responses into OKX specific data models.
pub struct OKXRawHttpClient {
    clock: &'static AtomicTime,
    base_url: String,
    client: HttpClient,
    credential: Option<Credential>,
    retry_manager: RetryManager<OKXHttpError>,
    cancellation_token: CancellationToken,
    environment: OKXEnvironment,
}

impl Default for OKXRawHttpClient {
    fn default() -> Self {
        Self::new(None, 60, 3, 1000, 10_000, OKXEnvironment::Live, None)
            .expect("Failed to create default OKXRawHttpClient")
    }
}

impl Debug for OKXRawHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let credential = self.credential.as_ref().map(|_| REDACTED);
        f.debug_struct(stringify!(OKXRawHttpClient))
            .field("base_url", &self.base_url)
            .field("credential", &credential)
            .finish_non_exhaustive()
    }
}

impl OKXRawHttpClient {
    fn rate_limiter_quotas() -> Vec<(String, Quota)> {
        vec![
            (OKX_GLOBAL_RATE_KEY.to_string(), *OKX_REST_QUOTA),
            (
                "okx:/api/v5/account/config".to_string(),
                Quota::per_second(NonZeroU32::new(2).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/account/set-position-mode".to_string(),
                Quota::per_second(NonZeroU32::new(2).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/account/activate-feature".to_string(),
                Quota::per_second(NonZeroU32::new(2).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/account/balance".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/account/bills".to_string(),
                Quota::with_period(Duration::from_millis(200)).expect("valid constant"),
            ),
            (
                "okx:/api/v5/account/bills-archive".to_string(),
                Quota::with_period(Duration::from_millis(400)).expect("valid constant"),
            ),
            (
                "okx:/api/v5/account/trade-fee".to_string(),
                Quota::per_second(NonZeroU32::new(2).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/account/instruments".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/account/positions".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/account/positions-history".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/instruments".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/position-tiers".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/event-contract/series".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/event-contract/events".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/event-contract/markets".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/opt-summary".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/time".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/mark-price".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/price-limit".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                format!("okx:{OKX_DELTA_HEDGE_CURRENCIES_PATH}"),
                Quota::with_period(Duration::from_millis(100)).expect("valid constant"),
            ),
            (
                "okx:/api/v5/sprd/spreads".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/sprd/order".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/sprd/cancel-order".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/sprd/mass-cancel".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/sprd/orders-pending".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/sprd/orders-history".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/sprd/trades".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/market/index-tickers".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/market/books".to_string(),
                Quota::per_second(NonZeroU32::new(20).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/market/books-rpi".to_string(),
                Quota::per_second(NonZeroU32::new(20).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/market/candles".to_string(),
                Quota::per_second(NonZeroU32::new(20).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/market/history-candles".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/market/history-trades".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/public/funding-rate-history".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/order".to_string(),
                Quota::per_second(NonZeroU32::new(30).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/batch-orders".to_string(),
                Quota::per_second(NonZeroU32::new(7).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/amend-order".to_string(),
                Quota::per_second(NonZeroU32::new(30).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/amend-batch-orders".to_string(),
                Quota::per_second(NonZeroU32::new(7).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/cancel-batch-orders".to_string(),
                Quota::per_second(NonZeroU32::new(7).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/orders-pending".to_string(),
                Quota::per_second(NonZeroU32::new(30).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/orders-history".to_string(),
                Quota::per_second(NonZeroU32::new(20).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/fills".to_string(),
                Quota::per_second(NonZeroU32::new(30).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/fills-history".to_string(),
                Quota::per_second(NonZeroU32::new(5).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/order-algo".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/cancel-algos".to_string(),
                Quota::per_second(NonZeroU32::new(1).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/cancel-advance-algos".to_string(),
                Quota::per_second(NonZeroU32::new(1).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/amend-algos".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/orders-algo-pending".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
            (
                "okx:/api/v5/trade/orders-algo-history".to_string(),
                Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant"),
            ),
        ]
    }

    fn rate_limit_keys(endpoint: &str) -> Vec<Ustr> {
        let normalized = endpoint.split('?').next().unwrap_or(endpoint);
        let route = format!("okx:{normalized}");

        vec![Ustr::from(OKX_GLOBAL_RATE_KEY), Ustr::from(route.as_str())]
    }

    /// Cancel all pending HTTP requests.
    pub fn cancel_all_requests(&self) {
        self.cancellation_token.cancel();
    }

    /// Get the cancellation token for this client.
    pub fn cancellation_token(&self) -> &CancellationToken {
        &self.cancellation_token
    }

    /// Creates a new [`OKXHttpClient`] using the default OKX HTTP URL,
    /// optionally overridden with a custom base URL.
    ///
    /// This version of the client has **no credentials**, so it can only
    /// call publicly accessible endpoints.
    ///
    /// # Errors
    ///
    /// Returns an error if retry delays are invalid or the HTTP transport cannot be created.
    pub fn new(
        base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        environment: OKXEnvironment,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        crate::config::validate_retry_delays(retry_delay_ms, retry_delay_max_ms)?;

        let retry_config = RetryConfig {
            max_retries,
            initial_delay_ms: retry_delay_ms,
            max_delay_ms: retry_delay_max_ms,
            backoff_factor: 2.0,
            jitter_ms: 1000,
            operation_timeout_ms: Some(timeout_secs.saturating_mul(1_000)),
            immediate_first: false,
            max_elapsed_ms: Some(timeout_secs.saturating_mul(1_000).max(180_000)),
        };

        let retry_manager = RetryManager::new(retry_config);

        Ok(Self {
            clock: get_atomic_clock_realtime(),
            base_url: base_url.unwrap_or(OKX_HTTP_URL.to_string()),
            client: HttpClient::builder()
                .headers(Self::default_headers(environment))
                .header_keys(vec![RETRY_AFTER_HEADER.to_string()])
                .keyed_quotas(Self::rate_limiter_quotas())
                .default_quota(*OKX_REST_QUOTA)
                .timeout_secs(timeout_secs)
                .maybe_proxy_url(proxy_url)
                .build()
                .map_err(|e| {
                    OKXHttpError::ValidationError(format!("Failed to create HTTP client: {e}"))
                })?,
            credential: None,
            retry_manager,
            cancellation_token: CancellationToken::new(),
            environment,
        })
    }

    /// Creates a new [`OKXHttpClient`] configured with credentials
    /// for authenticated requests, optionally using a custom base URL.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Retry delays are invalid.
    /// - A credential is blank.
    /// - The HTTP transport cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn with_credentials(
        api_key: String,
        api_secret: String,
        api_passphrase: String,
        base_url: String,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        environment: OKXEnvironment,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        crate::config::validate_retry_delays(retry_delay_ms, retry_delay_max_ms)?;
        let credential = Credential::try_new(api_key, api_secret, api_passphrase)?;

        let retry_config = RetryConfig {
            max_retries,
            initial_delay_ms: retry_delay_ms,
            max_delay_ms: retry_delay_max_ms,
            backoff_factor: 2.0,
            jitter_ms: 1000,
            operation_timeout_ms: Some(timeout_secs.saturating_mul(1_000)),
            immediate_first: false,
            max_elapsed_ms: Some(timeout_secs.saturating_mul(1_000).max(180_000)),
        };

        let retry_manager = RetryManager::new(retry_config);

        Ok(Self {
            clock: get_atomic_clock_realtime(),
            base_url,
            client: HttpClient::builder()
                .redirect_policy(HttpRedirectPolicy::Reject)
                .headers(Self::default_headers(environment))
                .header_keys(vec![RETRY_AFTER_HEADER.to_string()])
                .keyed_quotas(Self::rate_limiter_quotas())
                .default_quota(*OKX_REST_QUOTA)
                .timeout_secs(timeout_secs)
                .maybe_proxy_url(proxy_url)
                .build()
                .map_err(|e| {
                    OKXHttpError::ValidationError(format!("Failed to create HTTP client: {e}"))
                })?,
            credential: Some(credential),
            retry_manager,
            cancellation_token: CancellationToken::new(),
            environment,
        })
    }

    /// Builds the default headers to include with each request (e.g., `User-Agent`).
    fn default_headers(environment: OKXEnvironment) -> HashMap<String, String> {
        let mut headers: HashMap<String, String> =
            create_standard_nautilus_headers().into_iter().collect();

        if environment == OKXEnvironment::Demo {
            headers.insert("x-simulated-trading".to_string(), "1".to_string());
        }

        headers
    }

    /// Signs an OKX request with timestamp, API key, passphrase, and signature.
    ///
    /// # Errors
    ///
    /// Returns an error if no credentials are set but the request requires authentication.
    fn sign_request(
        &self,
        method: &Method,
        path: &str,
        body: Option<&[u8]>,
        now: Timestamp,
    ) -> Result<HashMap<String, String>, OKXHttpError> {
        let credential = match self.credential.as_ref() {
            Some(c) => c,
            None => return Err(OKXHttpError::MissingCredentials),
        };

        let api_key = credential.api_key().to_string();
        let api_passphrase = credential.api_passphrase().to_string();

        // OKX requires milliseconds in the timestamp (ISO 8601 with milliseconds)
        let timestamp = format!("{now:.3}");
        let signature = credential.sign_bytes(&timestamp, method.as_str(), path, body);

        let mut headers = HashMap::new();
        headers.insert("OK-ACCESS-KEY".to_string(), api_key);
        headers.insert("OK-ACCESS-PASSPHRASE".to_string(), api_passphrase);
        headers.insert("OK-ACCESS-TIMESTAMP".to_string(), timestamp);
        headers.insert("OK-ACCESS-SIGN".to_string(), signature);

        Ok(headers)
    }

    /// Sends an HTTP request to OKX and parses the response into `Vec<T>`.
    ///
    /// Internally, this method handles:
    /// - Building the URL from `base_url` + `path`.
    /// - Optionally signing the request.
    /// - Deserializing JSON responses into typed models, or returning a [`OKXHttpError`].
    /// - Retrying with exponential backoff on transient errors.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The HTTP request fails.
    /// - Authentication is required but credentials are missing.
    /// - The response cannot be deserialized into the expected type.
    /// - The OKX API returns an error response.
    async fn send_request<T: DeserializeOwned, P: Serialize>(
        &self,
        method: Method,
        path: &str,
        params: Option<&P>,
        body: Option<Vec<u8>>,
        authenticate: bool,
    ) -> Result<Vec<T>, OKXHttpError> {
        let accepts_partial_success = matches!(
            path,
            "/api/v5/trade/batch-orders"
                | "/api/v5/trade/amend-batch-orders"
                | "/api/v5/trade/cancel-batch-orders"
        );

        self.send_request_decoded(
            method,
            path,
            params,
            body,
            authenticate,
            |response, retry_after| {
                decode_okx_response(response, retry_after, accepts_partial_success)
            },
        )
        .await
    }

    async fn send_request_decoded<T, P: Serialize>(
        &self,
        method: Method,
        path: &str,
        params: Option<&P>,
        body: Option<Vec<u8>>,
        authenticate: bool,
        decode: impl Fn(&HttpResponse, Option<Duration>) -> Result<T, OKXHttpError> + Copy,
    ) -> Result<T, OKXHttpError> {
        let query_string = params
            .map(serde_urlencoded::to_string)
            .transpose()
            .map_err(|e| {
                OKXHttpError::RequestSerialization(format!("Failed to serialize params: {e}"))
            })?
            .unwrap_or_default();

        let full_path = if query_string.is_empty() {
            path.to_string()
        } else {
            format!("{path}?{query_string}")
        };

        let url = format!("{}{full_path}", self.base_url);
        // Pre-compute rate limit keys once outside the retry closure
        let rate_keys: Vec<String> = Self::rate_limit_keys(path)
            .into_iter()
            .map(|k| k.to_string())
            .collect();

        let operation = || {
            let url = url.clone();
            let method = method.clone();
            let body = body.clone();
            let rate_keys = rate_keys.clone();
            let full_path = full_path.clone();

            async move {
                let mut headers = if authenticate {
                    let now = self.clock.get_time_ns().to_datetime_utc();
                    self.sign_request(&method, &full_path, body.as_deref(), now)?
                } else {
                    HashMap::new()
                };

                // Always set Content-Type header when body is present
                if body.is_some() {
                    headers.insert("Content-Type".to_string(), "application/json".to_string());
                }

                let resp = self
                    .client
                    .request_with_params::<()>(
                        method.clone(),
                        url,
                        None,
                        Some(headers),
                        body,
                        None,
                        Some(rate_keys),
                    )
                    .await?;

                log::trace!("Response: {resp:?}");
                let now = self.clock.get_time_ns().to_datetime_utc();
                let retry_after = retry_after(&resp.headers, now);

                decode(&resp, retry_after)
            }
        };

        // Retry strategy based on OKX error responses and HTTP status codes:
        //
        // 1. Network errors: always retry (transient connection issues)
        // 2. Undecoded HTTP 5xx/429: server errors and rate limiting should be retried
        // 3. OKX specific retryable error codes (defined in common::consts)
        //
        // Note: OKX returns many permanent errors which should NOT be retried
        // (e.g., "Invalid instrument", "Insufficient balance", "Invalid API Key")
        //
        // Submit POSTs are exempt: OKX rejects a duplicate `clOrdId` only while
        // the first order rests open, so an attempt whose response was lost can
        // already have filled and freed the client order ID. Retrying could then
        // place a second live order, so submits are sent once and an ambiguous
        // outcome is left for stream updates and reconciliation to resolve.
        // Amendments also run once: a retry can reject after an earlier
        // attempt applied and the order filled or triggered.
        // Cancel retries can reject after the first attempt applied, obscuring its outcome.
        let is_order_mutation = method == Method::POST
            && matches!(
                path,
                "/api/v5/trade/order"
                    | "/api/v5/trade/batch-orders"
                    | "/api/v5/trade/order-algo"
                    | "/api/v5/trade/amend-order"
                    | "/api/v5/trade/amend-batch-orders"
                    | "/api/v5/trade/amend-algos"
                    | "/api/v5/trade/cancel-batch-orders"
                    | "/api/v5/trade/cancel-algos"
                    | "/api/v5/trade/cancel-advance-algos"
                    | "/api/v5/sprd/order"
                    | "/api/v5/sprd/cancel-order"
                    | "/api/v5/sprd/mass-cancel"
            );
        let should_retry = |error: &OKXHttpError| !is_order_mutation && error.is_retryable();

        let create_error = |error: RetryError| -> OKXHttpError {
            match error {
                RetryError::Canceled => {
                    OKXHttpError::Canceled("Adapter disconnecting or shutting down".to_string())
                }
                RetryError::OperationTimeout { timeout_ms } => {
                    OKXHttpError::OperationTimeout { timeout_ms }
                }
                RetryError::InvalidConfiguration { message } => {
                    OKXHttpError::ValidationError(message)
                }
                error @ RetryError::ElapsedBudgetExceeded { .. } => {
                    OKXHttpError::RetryBudgetExceeded(error.to_string())
                }
            }
        };

        self.retry_manager
            .invocation(path, operation, should_retry, create_error)
            .retry_delay(&OKXHttpError::retry_after)
            .cancellation_token(&self.cancellation_token)
            .execute()
            .await
    }

    /// Sets the position mode for an account.
    ///
    /// # Errors
    ///
    /// Returns an error if JSON serialization of `params` fails, if the HTTP
    /// request fails, or if the response body cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-set-position-mode>
    pub async fn set_position_mode(
        &self,
        params: SetPositionModeParams,
    ) -> Result<Vec<serde_json::Value>, OKXHttpError> {
        let path = "/api/v5/account/set-position-mode";
        let body = serde_json::to_vec(&params)?;
        self.send_request::<_, ()>(Method::POST, path, None, Some(body), true)
            .await
    }

    /// Activates an account feature such as USDC order book trading.
    ///
    /// This method does not run implicitly. Call it only after order placement
    /// returns error code `54109`. Activation is shared between a master account and
    /// its sub-accounts, so one successful call covers all of them. Error code
    /// `51773` means the account does not support activation, not that USDC trading
    /// is unavailable.
    ///
    /// # Errors
    ///
    /// Returns an error if JSON serialization of `params` fails, if the HTTP
    /// request fails, or if the response body cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/log_en/#upcoming-changes-okx-to-migrate-usd-spot-trading-pairs-new-endpoint-activate-usdc-trading>
    pub async fn activate_feature(
        &self,
        params: ActivateFeatureParams,
    ) -> Result<Vec<serde_json::Value>, OKXHttpError> {
        let path = "/api/v5/account/activate-feature";
        let body = serde_json::to_vec(&params)?;
        self.send_request::<_, ()>(Method::POST, path, None, Some(body), true)
            .await
    }

    /// Requests position tiers information, maximum leverage depends on your borrowings and margin ratio.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails, authentication is rejected
    /// or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-position-tiers>
    pub async fn get_position_tiers(
        &self,
        params: GetPositionTiersParams,
    ) -> Result<Vec<OKXPositionTier>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/public/position-tiers",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests a list of instruments with open contracts.
    ///
    /// # Errors
    ///
    /// Returns an error if JSON serialization of `params` fails, if the HTTP
    /// request fails, or if the response body cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-instruments>
    pub async fn get_instruments(
        &self,
        params: GetInstrumentsParams,
    ) -> Result<Vec<OKXInstrument>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/public/instruments",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests account instrument configuration and trading permissions.
    ///
    /// # Errors
    ///
    /// Returns an error if authentication fails, the HTTP request fails, or the
    /// response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-instruments>
    pub async fn get_account_instruments(
        &self,
        params: GetInstrumentsParams,
    ) -> Result<Vec<OKXInstrument>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/account/instruments",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests a list of spread trading instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or if the response body cannot
    /// be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#spread-trading-rest-api-get-spreads-public>
    pub async fn get_spreads(
        &self,
        params: GetSpreadsParams,
    ) -> Result<Vec<OKXSpread>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/sprd/spreads",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Places a spread order.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#spread-trading-rest-api-post-place-order>
    pub async fn place_spread_order(
        &self,
        request: OKXPlaceSpreadOrderRequest,
    ) -> Result<Vec<OKXPlaceOrderResponse>, OKXHttpError> {
        let request = OKXPlaceSpreadOrderRequest {
            tag: Some(OKX_NAUTILUS_BROKER_ID.to_string()),
            ..request
        };

        let body = serde_json::to_vec(&request)?;

        self.send_request(
            Method::POST,
            "/api/v5/sprd/order",
            None::<&()>,
            Some(body),
            true,
        )
        .await
    }

    /// Cancels a spread order.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#spread-trading-rest-api-post-cancel-order>
    pub async fn cancel_spread_order(
        &self,
        request: OKXCancelSpreadOrderRequest,
    ) -> Result<Vec<OKXCancelOrderResponse>, OKXHttpError> {
        let body = serde_json::to_vec(&request)?;

        self.send_request(
            Method::POST,
            "/api/v5/sprd/cancel-order",
            None::<&()>,
            Some(body),
            true,
        )
        .await
    }

    /// Cancels all orders for a spread.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#spread-trading-rest-api-post-mass-cancel>
    pub async fn cancel_all_spread_orders(
        &self,
        request: OKXCancelAllSpreadOrdersRequest,
    ) -> Result<Vec<OKXCancelOrderResponse>, OKXHttpError> {
        let body = serde_json::to_vec(&request)?;

        self.send_request(
            Method::POST,
            "/api/v5/sprd/mass-cancel",
            None::<&()>,
            Some(body),
            true,
        )
        .await
    }

    /// Requests spread order details.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#spread-trading-rest-api-get-order-details>
    pub async fn get_spread_order(
        &self,
        params: GetSpreadOrderParams,
    ) -> Result<Vec<OKXSpreadOrder>, OKXHttpError> {
        self.send_request(Method::GET, "/api/v5/sprd/order", Some(&params), None, true)
            .await
    }

    /// Requests pending spread orders.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#spread-trading-rest-api-get-active-orders>
    pub async fn get_spread_orders_pending(
        &self,
        params: GetSpreadOrdersParams,
    ) -> Result<Vec<OKXSpreadOrder>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/sprd/orders-pending",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests historical spread orders.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#spread-trading-rest-api-get-orders-history-last-3-months>
    pub async fn get_spread_orders_history(
        &self,
        params: GetSpreadOrdersParams,
    ) -> Result<Vec<OKXSpreadOrder>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/sprd/orders-history",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests spread trades.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#spread-trading-rest-api-get-trades-last-7-days>
    pub async fn get_spread_trades(
        &self,
        params: GetSpreadTradesParams,
    ) -> Result<Vec<OKXSpreadTrade>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/sprd/trades",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests OKX event contract series.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-series>.
    pub async fn get_event_contract_series(
        &self,
        params: GetEventContractSeriesParams,
    ) -> Result<Vec<OKXEventContractSeries>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/public/event-contract/series",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests OKX event contract events for a series.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-events>.
    pub async fn get_event_contract_events(
        &self,
        params: GetEventContractEventsParams,
    ) -> Result<Vec<OKXEventContractEvent>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/public/event-contract/events",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests OKX event contract markets for a series.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-markets>.
    pub async fn get_event_contract_markets(
        &self,
        params: GetEventContractMarketsParams,
    ) -> Result<Vec<OKXEventContractMarket>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/public/event-contract/markets",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests option market data for an instrument family.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be deserialized.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-option-market-data>
    pub async fn get_option_summary(
        &self,
        params: GetOptionSummaryParams,
    ) -> Result<Vec<OKXOptionSummary>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/public/opt-summary",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests the current server time from OKX.
    ///
    /// Retrieves the OKX system time in Unix timestamp (milliseconds). This is useful for
    /// synchronizing local clocks with the exchange server and logging time drift.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or if the response body
    /// cannot be parsed into [`OKXServerTime`].
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-system-time>
    pub async fn get_server_time(&self) -> Result<u64, OKXHttpError> {
        let response: Vec<OKXServerTime> = self
            .send_request::<_, ()>(Method::GET, "/api/v5/public/time", None, None, false)
            .await?;
        response
            .first()
            .map(|t| t.ts)
            .ok_or(OKXHttpError::EmptyResponse)
    }

    /// Requests a mark price.
    ///
    /// We set the mark price based on the SPOT index and at a reasonable basis to prevent individual
    /// users from manipulating the market and causing the contract price to fluctuate.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or if the response body
    /// cannot be parsed into [`OKXMarkPrice`].
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-mark-price>
    pub async fn get_mark_price(
        &self,
        params: GetMarkPriceParams,
    ) -> Result<Vec<OKXMarkPrice>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/public/mark-price",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests the current price limits for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or if the response body
    /// cannot be parsed into [`OKXPriceLimit`].
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-limit-price>
    pub async fn get_price_limit(
        &self,
        params: GetPriceLimitParams,
    ) -> Result<Vec<OKXPriceLimit>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/public/price-limit",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests the latest index price.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-index-tickers>
    pub async fn get_index_tickers(
        &self,
        params: GetIndexTickerParams,
    ) -> Result<Vec<OKXIndexTicker>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/market/index-tickers",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests trades history.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-trades-history>
    pub async fn get_history_trades(
        &self,
        params: GetTradesParams,
    ) -> Result<Vec<OKXTrade>, OKXHttpError> {
        self.send_request(Method::GET, OKX_HISTORY_TRADES, Some(&params), None, false)
            .await
    }

    /// Requests order book snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-order-book>
    pub async fn get_order_book(
        &self,
        params: GetOrderBookParams,
    ) -> Result<Vec<OKXOrderBookSnapshot>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/market/books",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests a Retail Price Improvement order book snapshot.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-rpi-order-book>
    pub async fn get_rpi_order_book(
        &self,
        params: GetRpiOrderBookParams,
    ) -> Result<Vec<OKXRpiOrderBookSnapshot>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/market/books-rpi",
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests funding rate history.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-funding-rate-history>
    pub async fn get_funding_rate_history(
        &self,
        params: GetFundingRateHistoryParams,
    ) -> Result<Vec<OKXFundingRateHistory>, OKXHttpError> {
        self.send_request(
            Method::GET,
            OKX_FUNDING_RATE_HISTORY,
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests recent candlestick data.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-candlesticks>
    pub async fn get_candles(
        &self,
        params: GetCandlesticksParams,
    ) -> Result<Vec<OKXCandlestick>, OKXHttpError> {
        self.send_request(Method::GET, OKX_CANDLES, Some(&params), None, false)
            .await
    }

    /// Requests historical candlestick data.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-market-data-get-candlesticks-history>
    pub async fn get_history_candles(
        &self,
        params: GetCandlesticksParams,
    ) -> Result<Vec<OKXCandlestick>, OKXHttpError> {
        self.send_request(Method::GET, OKX_HISTORY_CANDLES, Some(&params), None, false)
            .await
    }

    /// Requests currencies that share an underlying asset.
    ///
    /// Omit the currency filter to retrieve the full mapping.
    ///
    /// # Errors
    ///
    /// Returns an error if the client fails to retrieve a valid mapping from OKX.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#public-data-rest-api-get-delta-hedge-currencies>
    pub async fn get_delta_hedge_currencies(
        &self,
        params: GetDeltaHedgeCurrenciesParams,
    ) -> Result<Vec<OKXDeltaHedgeCurrency>, OKXHttpError> {
        self.send_request(
            Method::GET,
            OKX_DELTA_HEDGE_CURRENCIES_PATH,
            Some(&params),
            None,
            false,
        )
        .await
    }

    /// Requests the authenticated account's configuration.
    ///
    /// Returns the response data array, which is empty if OKX returns no configuration.
    /// This query exposes exchange configuration without applying account or permission policy.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the request fails, OKX returns an error,
    /// or required configuration fields are missing or invalid.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-account-configuration>
    pub async fn get_account_configuration(
        &self,
    ) -> Result<Vec<OKXAccountConfiguration>, OKXHttpError> {
        let path = "/api/v5/account/config";
        self.send_request::<_, ()>(Method::GET, path, None, None, true)
            .await
    }

    /// Requests a list of assets (with non-zero balance), remaining balance, and available amount
    /// in the trading account.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-balance>
    pub async fn get_balance(&self) -> Result<Vec<OKXAccount>, OKXHttpError> {
        let path = "/api/v5/account/balance";
        self.send_request::<_, ()>(Method::GET, path, None, None, true)
            .await
    }

    /// Requests one page of trading-account bills from the last seven days.
    ///
    /// Returns bills in venue order (most recent first), including non-trade balance changes.
    /// Pagination and historical coverage remain the caller's responsibility.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the request fails, OKX returns an error,
    /// or the response cannot be decoded.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-bills-details-last-7-days>
    pub async fn get_account_bills(
        &self,
        params: GetAccountBillsParams,
    ) -> Result<Vec<OKXAccountBill>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/account/bills",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests one page of trading-account bills from the last three months.
    ///
    /// Returns bills in venue order (most recent first), including non-trade balance changes.
    /// Pagination and historical coverage remain the caller's responsibility.
    ///
    /// # Errors
    ///
    /// Returns an error if credentials are missing, the request fails, OKX returns an error,
    /// or the response cannot be decoded.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-bills-details-last-3-months>
    pub async fn get_account_bills_archive(
        &self,
        params: GetAccountBillsParams,
    ) -> Result<Vec<OKXAccountBill>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/account/bills-archive",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests fee rates for the account.
    ///
    /// Returns fee rates for the specified instrument type and the user's VIP level.
    /// Incentive-program rates require `inst_id` for SPOT/MARGIN or `inst_family` for
    /// FUTURES/SWAP/OPTION; a `group_id` query alone does not provide equivalent rates.
    /// Fee selection remains with the caller. The endpoint does not reflect zero-fee promotions.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-fee-rates>
    pub async fn get_trade_fee(
        &self,
        params: GetTradeFeeParams,
    ) -> Result<Vec<OKXFeeRate>, OKXHttpError> {
        if params.group_id.is_some() && (params.inst_id.is_some() || params.inst_family.is_some()) {
            return Err(OKXHttpError::ValidationError(
                "group_id cannot be combined with inst_id or inst_family".to_string(),
            ));
        }

        self.send_request(
            Method::GET,
            "/api/v5/account/trade-fee",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Retrieves a single order's details.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-order>
    pub async fn get_order(
        &self,
        params: GetOrderParams,
    ) -> Result<Vec<OKXOrderHistory>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/trade/order",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Retrieves a single algo order's details.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-get-algo-order-details>
    pub async fn get_algo_order(
        &self,
        params: GetAlgoOrderParams,
    ) -> Result<Vec<OKXOrderAlgo>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/trade/order-algo",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests order list (pending orders).
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-order-list>
    pub async fn get_orders_pending(
        &self,
        params: GetOrderListParams,
    ) -> Result<Vec<OKXOrderHistory>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/trade/orders-pending",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests historical order records.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-orders-history>
    pub async fn get_orders_history(
        &self,
        params: GetOrderHistoryParams,
    ) -> Result<Vec<OKXOrderHistory>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/trade/orders-history",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests pending algo orders.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn get_order_algo_pending(
        &self,
        params: GetAlgoOrdersParams,
    ) -> Result<Vec<OKXOrderAlgo>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/trade/orders-algo-pending",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests historical algo orders.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn get_order_algo_history(
        &self,
        params: GetAlgoOrdersParams,
    ) -> Result<Vec<OKXOrderAlgo>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/trade/orders-algo-history",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests transaction details (fills) for the given parameters.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-transaction-details-last-3-days>
    pub async fn get_fills(
        &self,
        params: GetTransactionDetailsParams,
    ) -> Result<Vec<OKXTransactionDetail>, OKXHttpError> {
        self.get_transaction_details(&params, FillHistory::Recent)
            .await
    }

    /// Requests transaction details (fills) from the extended history.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-transaction-details-last-3-months>
    pub async fn get_fills_history(
        &self,
        params: GetTransactionDetailsParams,
    ) -> Result<Vec<OKXTransactionDetail>, OKXHttpError> {
        self.get_transaction_details(&params, FillHistory::Extended)
            .await
    }

    async fn get_transaction_details<T: DeserializeOwned>(
        &self,
        params: &GetTransactionDetailsParams,
        history: FillHistory,
    ) -> Result<Vec<T>, OKXHttpError> {
        let path = match history {
            FillHistory::Recent => "/api/v5/trade/fills",
            FillHistory::Extended => "/api/v5/trade/fills-history",
        };

        self.send_request(Method::GET, path, Some(params), None, true)
            .await
    }

    /// Requests information on your positions. When the account is in net mode, net positions will
    /// be displayed, and when the account is in long/short mode, long or short positions will be
    /// displayed. Returns in reverse chronological order using ctime.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-positions>
    pub async fn get_positions(
        &self,
        params: GetPositionsParams,
    ) -> Result<Vec<OKXPosition>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/account/positions",
            Some(&params),
            None,
            true,
        )
        .await
    }

    /// Requests closed or historical position data.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-positions-history>
    pub async fn get_positions_history(
        &self,
        params: GetPositionsHistoryParams,
    ) -> Result<Vec<OKXPositionHistory>, OKXHttpError> {
        self.send_request(
            Method::GET,
            "/api/v5/account/positions-history",
            Some(&params),
            None,
            true,
        )
        .await
    }
}

/// Whether a paginated history request covered its whole window.
///
/// The data client reports a [`Complete`](Self::Complete) request as a completed response
/// envelope, which lets the data engine write the window back to a catalog.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OKXHistoryCoverage {
    /// The pagination reached the start of the requested window.
    Complete,
    /// The page cap stopped the pagination before the start of the window.
    Truncated,
    /// The window cannot be confirmed: no start was given, a limit ended the request,
    /// or OKX returned nothing older before the start.
    Unverified,
}

#[derive(Clone, Debug)]
struct TradeQuoteCurrencyList {
    currencies: Vec<Ustr>,
    account_specific: bool,
}

/// Provides a higher-level HTTP client for the [OKX](https://okx.com) REST API.
///
/// This client wraps the underlying `OKXHttpInnerClient` to handle conversions
/// into the Nautilus domain model.
#[derive(Debug)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.okx", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.okx")
)]
pub struct OKXHttpClient {
    pub(crate) inner: Arc<OKXRawHttpClient>,
    pub(crate) instruments_cache: Arc<AtomicMap<Ustr, InstrumentAny>>,
    inst_id_codes: Arc<AtomicMap<Ustr, u64>>,
    trade_quote_ccy_lists: Arc<AtomicMap<Ustr, TradeQuoteCurrencyList>>,
    spot_trade_quote_ccy: Arc<Mutex<Option<Ustr>>>,
    cache_initialized: AtomicBool,
}

impl Clone for OKXHttpClient {
    fn clone(&self) -> Self {
        let cache_initialized = AtomicBool::new(false);

        let is_initialized = self.cache_initialized.load(Ordering::Acquire);
        if is_initialized {
            cache_initialized.store(true, Ordering::Release);
        }

        Self {
            inner: self.inner.clone(),
            instruments_cache: self.instruments_cache.clone(),
            inst_id_codes: self.inst_id_codes.clone(),
            trade_quote_ccy_lists: self.trade_quote_ccy_lists.clone(),
            spot_trade_quote_ccy: self.spot_trade_quote_ccy.clone(),
            cache_initialized,
        }
    }
}

impl Default for OKXHttpClient {
    fn default() -> Self {
        Self::new(None, 60, 3, 1000, 10_000, OKXEnvironment::Live, None)
            .expect("Failed to create default OKXHttpClient")
    }
}

impl OKXHttpClient {
    /// Creates a new [`OKXHttpClient`] using the default OKX HTTP URL,
    /// optionally overridden with a custom base url.
    ///
    /// This version of the client has **no credentials**, so it can only
    /// call publicly accessible endpoints.
    ///
    /// # Errors
    ///
    /// Returns an error if retry delays are invalid or the HTTP transport cannot be created.
    pub fn new(
        base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        environment: OKXEnvironment,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        crate::config::validate_retry_delays(retry_delay_ms, retry_delay_max_ms)?;
        Ok(Self {
            inner: Arc::new(OKXRawHttpClient::new(
                base_url,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                environment,
                proxy_url,
            )?),
            instruments_cache: Arc::new(AtomicMap::new()),
            inst_id_codes: Arc::new(AtomicMap::new()),
            trade_quote_ccy_lists: Arc::new(AtomicMap::new()),
            spot_trade_quote_ccy: Arc::new(Mutex::new(None)),
            cache_initialized: AtomicBool::new(false),
        })
    }

    /// Generates a timestamp for initialization.
    fn generate_ts_init(&self) -> UnixNanos {
        self.inner.clock.get_time_ns()
    }

    /// Creates a new authenticated [`OKXHttpClient`] using environment variables and
    /// the default OKX HTTP base url.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub fn from_env() -> anyhow::Result<Self> {
        Self::with_credentials(
            None,
            None,
            None,
            None,
            60,
            3,
            1000,
            10_000,
            OKXEnvironment::Live,
            None,
        )
    }

    /// Creates a new [`OKXHttpClient`] configured with credentials
    /// for authenticated requests, optionally using a custom base url.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Retry delays are invalid.
    /// - A required credential environment variable is missing or contains invalid Unicode.
    /// - A credential is blank.
    /// - The HTTP transport cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn with_credentials(
        api_key: Option<String>,
        api_secret: Option<String>,
        api_passphrase: Option<String>,
        base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        environment: OKXEnvironment,
        proxy_url: Option<String>,
    ) -> anyhow::Result<Self> {
        crate::config::validate_retry_delays(retry_delay_ms, retry_delay_max_ms)?;
        let api_key = get_or_env_var(api_key, "OKX_API_KEY")?;
        let api_secret = get_or_env_var(api_secret, "OKX_API_SECRET")?;
        let api_passphrase = get_or_env_var(api_passphrase, "OKX_API_PASSPHRASE")?;
        let base_url = base_url.unwrap_or(OKX_HTTP_URL.to_string());

        Ok(Self {
            inner: Arc::new(OKXRawHttpClient::with_credentials(
                api_key,
                api_secret,
                api_passphrase,
                base_url,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                environment,
                proxy_url,
            )?),
            instruments_cache: Arc::new(AtomicMap::new()),
            inst_id_codes: Arc::new(AtomicMap::new()),
            trade_quote_ccy_lists: Arc::new(AtomicMap::new()),
            spot_trade_quote_ccy: Arc::new(Mutex::new(None)),
            cache_initialized: AtomicBool::new(false),
        })
    }

    /// Retrieves an instrument from the cache.
    ///
    /// # Errors
    ///
    /// Returns an error if the instrument is not found in the cache.
    fn instrument_from_cache(&self, symbol: Ustr) -> anyhow::Result<InstrumentAny> {
        self.instruments_cache
            .get_cloned(&symbol)
            .ok_or_else(|| anyhow::anyhow!("Instrument {symbol} not in cache"))
    }

    fn instrument_from_cache_by_id(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        self.instruments_cache
            .get_cloned(&instrument_id.symbol.inner())
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id).into())
    }

    /// Cancel all pending HTTP requests.
    pub fn cancel_all_requests(&self) {
        self.inner.cancel_all_requests();
    }

    /// Get the cancellation token for this client.
    pub fn cancellation_token(&self) -> &CancellationToken {
        self.inner.cancellation_token()
    }

    /// Requests order list (pending orders).
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn get_orders_pending(
        &self,
        params: GetOrderListParams,
    ) -> Result<Vec<OKXOrderHistory>, OKXHttpError> {
        self.inner.get_orders_pending(params).await
    }

    /// Requests pending algo orders.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn get_order_algo_pending(
        &self,
        params: GetAlgoOrdersParams,
    ) -> Result<Vec<OKXOrderAlgo>, OKXHttpError> {
        self.inner.get_order_algo_pending(params).await
    }

    /// Requests information on current account positions.
    ///
    /// # Errors
    ///
    /// Returns an error if the operation fails.
    pub async fn get_positions(
        &self,
        params: GetPositionsParams,
    ) -> Result<Vec<OKXPosition>, OKXHttpError> {
        self.inner.get_positions(params).await
    }

    /// Returns the base url being used by the client.
    pub fn base_url(&self) -> &str {
        self.inner.base_url.as_str()
    }

    /// Returns the public API key being used by the client.
    pub fn api_key(&self) -> Option<&str> {
        self.inner.credential.as_ref().map(Credential::api_key)
    }

    /// Returns a masked version of the API key for logging purposes.
    #[must_use]
    pub fn api_key_masked(&self) -> Option<String> {
        self.inner
            .credential
            .as_ref()
            .map(Credential::api_key_masked)
    }

    /// Returns whether the client is configured for demo trading.
    #[must_use]
    pub fn is_demo(&self) -> bool {
        self.inner.environment == OKXEnvironment::Demo
    }

    /// Requests the current server time from OKX.
    ///
    /// Returns the OKX system time as a Unix timestamp in milliseconds.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or if the response cannot be parsed.
    pub async fn get_server_time(&self) -> Result<u64, OKXHttpError> {
        self.inner.get_server_time().await
    }

    /// Checks if the client is initialized.
    ///
    /// The client is considered initialized if any instruments have been cached from the venue.
    #[must_use]
    pub fn is_initialized(&self) -> bool {
        self.cache_initialized.load(Ordering::Acquire)
    }

    /// Returns a snapshot of all instrument symbols currently held in the
    /// internal cache.
    #[must_use]
    pub fn get_cached_symbols(&self) -> Vec<String> {
        self.instruments_cache
            .load()
            .keys()
            .map(ToString::to_string)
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

    /// Caches a single instrument.
    ///
    /// Any existing instrument with the same symbol will be replaced.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        self.instruments_cache
            .insert(instrument.raw_symbol().inner(), instrument);
        self.cache_initialized.store(true, Ordering::Release);
    }

    /// Gets an instrument from the cache by symbol.
    pub fn get_instrument(&self, symbol: &Ustr) -> Option<InstrumentAny> {
        self.instruments_cache.get_cloned(symbol)
    }

    pub(crate) fn inst_id_code(&self, symbol: &Ustr) -> Option<u64> {
        self.instruments_cache
            .load()
            .get(symbol)
            .and_then(Instrument::info)
            .and_then(|info| info.get_u64(INST_ID_CODE_INFO_KEY))
            .or_else(|| self.inst_id_codes.get_cloned(symbol))
    }

    pub(crate) fn trade_quote_ccy_list(&self, symbol: &Ustr) -> Option<Vec<Ustr>> {
        Self::quote_currencies(
            self.instruments_cache.load().get(symbol),
            self.trade_quote_ccy_lists.load().get(symbol),
        )
    }

    fn quote_currencies(
        instrument: Option<&InstrumentAny>,
        fallback: Option<&TradeQuoteCurrencyList>,
    ) -> Option<Vec<Ustr>> {
        if let Some(list) = fallback.filter(|list| list.account_specific) {
            return Some(list.currencies.clone());
        }

        instrument
            .and_then(Instrument::info)
            .and_then(|info| info.get(TRADE_QUOTE_CCY_LIST_INFO_KEY))
            .and_then(|value| Vec::<Ustr>::deserialize(value).ok())
            .filter(|currencies| !currencies.is_empty())
            .or_else(|| fallback.map(|list| list.currencies.clone()))
    }

    pub(crate) fn is_spread(&self, instrument_id: InstrumentId) -> bool {
        self.instruments_cache
            .load()
            .get(&instrument_id.symbol.inner())
            .map_or_else(
                || is_okx_spread_symbol(instrument_id.symbol.as_str()),
                InstrumentAny::is_spread,
            )
    }

    pub(crate) fn is_event_contract(&self, instrument_id: InstrumentId) -> bool {
        self.instruments_cache
            .load()
            .get(&instrument_id.symbol.inner())
            .map_or_else(
                || {
                    let symbol = instrument_id.symbol.as_str();
                    okx_instrument_type_from_symbol(symbol) == OKXInstrumentType::Events
                        && !is_okx_spread_symbol(symbol)
                },
                |instrument| matches!(instrument, InstrumentAny::BinaryOption(_)),
            )
    }

    /// Sets the optional SPOT `tradeQuoteCcy` override for subsequent order placement.
    pub fn set_spot_trade_quote_ccy(&self, ccy: Option<String>) {
        *self
            .spot_trade_quote_ccy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            ccy.map(|value| Ustr::from(value.as_str()));
    }

    /// Caches `tradeQuoteCcyList` values keyed by instrument ID.
    pub fn cache_trade_quote_ccy_lists(
        &self,
        mappings: impl IntoIterator<Item = (Ustr, Vec<Ustr>)>,
    ) {
        self.apply_trade_quote_ccy_lists(mappings, true);
    }

    fn apply_trade_quote_ccy_lists(
        &self,
        mappings: impl IntoIterator<Item = (Ustr, Vec<Ustr>)>,
        account_specific: bool,
    ) {
        let entries: Vec<_> = mappings.into_iter().collect();
        self.trade_quote_ccy_lists.rcu(|m| {
            for (inst_id, currencies) in &entries {
                if account_specific || m.get(inst_id).is_none_or(|list| !list.account_specific) {
                    m.insert(
                        *inst_id,
                        TradeQuoteCurrencyList {
                            currencies: currencies.clone(),
                            account_specific,
                        },
                    );
                }
            }
        });
    }

    /// Returns a snapshot of cached `tradeQuoteCcyList` values.
    #[must_use]
    pub fn trade_quote_ccy_lists_snapshot(&self) -> Vec<(Ustr, Vec<Ustr>)> {
        let instruments = self.instruments_cache.load();
        let fallback = self.trade_quote_ccy_lists.load();
        let symbols: AHashSet<_> = instruments.keys().chain(fallback.keys()).copied().collect();
        symbols
            .into_iter()
            .filter_map(|symbol| {
                Self::quote_currencies(instruments.get(&symbol), fallback.get(&symbol))
                    .map(|currencies| (symbol, currencies))
            })
            .collect()
    }

    fn resolve_spot_trade_quote_ccy(
        &self,
        instrument_type: OKXInstrumentType,
        inst_id: Ustr,
    ) -> Result<Option<Ustr>, OKXHttpError> {
        let configured = *self
            .spot_trade_quote_ccy
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let available = self.trade_quote_ccy_list(&inst_id).unwrap_or_default();
        spot_trade_quote_ccy_wire_value(
            instrument_type,
            configured.as_ref().map(Ustr::as_str),
            &available,
        )
        .map_err(OKXHttpError::ValidationError)
    }

    /// Requests the account state for the `account_id` from OKX.
    ///
    /// Pass the execution client's configured account type; the OKX balance payload carries
    /// no account-mode field.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or no account state is returned.
    pub async fn request_account_state(
        &self,
        account_id: AccountId,
        account_type: AccountType,
    ) -> anyhow::Result<AccountState> {
        let resp = self
            .inner
            .get_balance()
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let ts_init = self.generate_ts_init();
        let raw = resp
            .first()
            .ok_or_else(|| anyhow::anyhow!("No account state returned from OKX"))?;
        let (account_state, balances_complete) =
            parse_account_state_with_completeness(raw, account_id, account_type, ts_init);

        // Only a fully parsed, unfiltered REST response authoritatively zeros omitted currencies
        let info = balances_complete.then(|| {
            Params::new(IndexMap::from([(
                BALANCES_SNAPSHOT_COMPLETE_INFO_KEY.to_string(),
                serde_json::Value::Bool(true),
            )]))
        });

        let account_state = account_state.with_info(info);

        Ok(account_state)
    }

    /// Sets the position mode for the account.
    ///
    /// Defaults to `NetMode` if no position mode is provided.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the position mode cannot be set.
    ///
    /// # Note
    ///
    /// This endpoint only works for accounts with derivatives trading enabled.
    /// If the account only has spot trading, this will return an error.
    pub async fn set_position_mode(&self, position_mode: OKXPositionMode) -> anyhow::Result<()> {
        let mut params = SetPositionModeParamsBuilder::default();
        params.pos_mode(position_mode);
        let params = params.build().map_err(|e| anyhow::anyhow!(e))?;
        match self.inner.set_position_mode(params).await {
            Ok(_) => Ok(()),
            Err(e) => {
                if let OKXHttpError::OkxError {
                    error_code,
                    message,
                } = &e
                    && error_code == "50115"
                {
                    log::warn!(
                        "Account does not support position mode setting (derivatives trading not enabled): {message}"
                    );
                    return Ok(()); // Gracefully handle this case
                }

                anyhow::bail!(e)
            }
        }
    }

    /// Activates an account feature such as USDC order book trading.
    ///
    /// This does not run at client start. Call it only after OKX rejects a
    /// `Crypto-USDC` order with error code `54109`. Activation is shared between a
    /// master account and its sub-accounts, so one successful call covers all of
    /// them. Error code `51773` means the account does not support activation, not
    /// that USDC trading is unavailable; a successful order confirms the account can
    /// trade the instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/log_en/#upcoming-changes-okx-to-migrate-usd-spot-trading-pairs-new-endpoint-activate-usdc-trading>
    pub async fn activate_feature(&self, feature: &str) -> anyhow::Result<()> {
        let params = ActivateFeatureParams {
            feature: feature.to_string(),
        };

        self.inner
            .activate_feature(params)
            .await
            .map(|_| ())
            .map_err(Into::into)
    }

    /// Refreshes cached `tradeQuoteCcyList` values from private instruments.
    ///
    /// # Errors
    ///
    /// Returns an error if the authenticated instruments request fails.
    pub async fn refresh_account_trade_quote_ccy_lists(
        &self,
        instrument_type: OKXInstrumentType,
        instrument_family: Option<String>,
    ) -> anyhow::Result<()> {
        let mut params = GetInstrumentsParamsBuilder::default();
        params.inst_type(instrument_type);
        if let Some(family) = instrument_family {
            params.inst_family(family);
        }

        let params = params.build().map_err(|e| anyhow::anyhow!(e))?;
        let instruments = self
            .inner
            .get_account_instruments(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        self.cache_trade_quote_ccy_lists(
            instruments
                .iter()
                .filter(|instrument| !instrument.trade_quote_ccy_list.is_empty())
                .map(|instrument| (instrument.inst_id, instrument.trade_quote_ccy_list.clone())),
        );

        Ok(())
    }

    /// Requests all instruments for the `instrument_type` from OKX.
    ///
    /// Option requests require `instrument_family` (OKX `instFamily`), for example `BTC-USD`.
    /// A definition that fails to parse is logged and left out.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The `instrument_type` is option and `instrument_family` is missing.
    /// - The HTTP request fails.
    ///
    /// # Returns
    ///
    /// A tuple containing:
    /// - `Vec<InstrumentAny>`: The parsed instruments
    /// - `Vec<(Ustr, u64)>`: Mappings of `inst_id` to `inst_id_code` for WebSocket order operations
    pub async fn request_instruments(
        &self,
        instrument_type: OKXInstrumentType,
        instrument_family: Option<String>,
    ) -> anyhow::Result<(Vec<InstrumentAny>, Vec<(Ustr, u64)>)> {
        let ts_init = self.generate_ts_init();
        let mut rows = Vec::new();
        self.fetch_instrument_batches(instrument_type, instrument_family, |mut batch| {
            rows.append(&mut batch);
        })
        .await?;

        let mut instruments = Vec::new();
        let parse_failures =
            parse_instrument_batch(&rows, ts_init, |_, instrument| instruments.push(instrument));
        let inst_id_codes: Vec<_> = rows
            .iter()
            .filter_map(|row| row.inst_id_code.map(|code| (row.inst_id, code)))
            .collect();
        self.apply_trade_quote_ccy_lists(
            rows.iter()
                .filter(|row| !row.trade_quote_ccy_list.is_empty())
                .map(|row| (row.inst_id, row.trade_quote_ccy_list.clone())),
            false,
        );
        self.inst_id_codes
            .rcu(|codes| codes.extend(inst_id_codes.iter().copied()));

        for failure in parse_failures {
            log::warn!("{failure}");
        }

        Ok((instruments, inst_id_codes))
    }

    pub(crate) async fn fetch_instrument_batches(
        &self,
        instrument_type: OKXInstrumentType,
        instrument_family: Option<String>,
        mut on_batch: impl FnMut(Vec<OKXInstrument>),
    ) -> anyhow::Result<()> {
        if instrument_type == OKXInstrumentType::Option && instrument_family.is_none() {
            anyhow::bail!(
                "option instruments require instrument_family (OKX instFamily), for example BTC-USD"
            );
        }

        if instrument_type == OKXInstrumentType::Events {
            let series_ids = if let Some(series_id) = instrument_family {
                vec![series_id]
            } else {
                self.inner
                    .get_event_contract_series(GetEventContractSeriesParams::default())
                    .await
                    .map_err(|e| anyhow::anyhow!(e))?
                    .into_iter()
                    .map(|series| series.series_id)
                    .collect()
            };

            for series_id in series_ids {
                let mut params = GetInstrumentsParamsBuilder::default();
                params.inst_type(OKXInstrumentType::Events);
                params.series_id(series_id);
                let params = params.build().map_err(|e| anyhow::anyhow!(e))?;
                let batch = self
                    .inner
                    .get_instruments(params)
                    .await
                    .map_err(|e| anyhow::anyhow!(e))?;
                on_batch(batch);
            }
        } else {
            let mut params = GetInstrumentsParamsBuilder::default();
            params.inst_type(instrument_type);

            if let Some(family) = instrument_family {
                params.inst_family(family);
            }

            let params = params.build().map_err(|e| anyhow::anyhow!(e))?;

            let batch = self
                .inner
                .get_instruments(params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            on_batch(batch);
        }

        Ok(())
    }

    /// Requests spread instruments from OKX.
    ///
    /// A definition that fails to parse is logged and left out.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails.
    pub async fn request_spread_instruments(
        &self,
        params: GetSpreadsParams,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        let (instruments, parse_failures) = self
            .request_spread_instruments_with_parse_failures(params)
            .await?;

        for failure in parse_failures {
            log::warn!("{failure}");
        }

        Ok(instruments)
    }

    pub(crate) async fn request_spread_instruments_with_parse_failures(
        &self,
        params: GetSpreadsParams,
    ) -> anyhow::Result<(Vec<InstrumentAny>, Vec<String>)> {
        let ts_init = self.generate_ts_init();
        let resp = self
            .inner
            .get_spreads(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let mut instruments = Vec::new();
        let mut parse_failures = Vec::new();

        for spread in &resp {
            match parse_spread_instrument(spread, None, None, ts_init) {
                Ok(instrument) => instruments.push(instrument),
                Err(e) => {
                    parse_failures.push(format!("Failed to parse spread {}: {e}", spread.sprd_id));
                }
            }
        }

        Ok((instruments, parse_failures))
    }

    /// Requests a single instrument by `instrument_id` from OKX.
    ///
    /// Fetches the instrument from the API, caches it, and returns it.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The API request fails.
    /// - The instrument is not found.
    /// - Failed to parse instrument data.
    pub async fn request_instrument(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        let instrument = self
            .fetch_instrument(instrument_id, None, None, |_, row| {
                self.cache_instrument_metadata(row);
            })
            .await?;

        Ok(self.cache_latest_instrument_with(&instrument, merge_event_series_definition))
    }

    pub(crate) fn cache_latest_instrument(&self, instrument: &InstrumentAny) -> InstrumentAny {
        self.cache_latest_instrument_with(instrument, |_, _| {})
    }

    fn cache_latest_instrument_with(
        &self,
        instrument: &InstrumentAny,
        merge: impl Fn(&mut InstrumentAny, &InstrumentAny),
    ) -> InstrumentAny {
        let symbol = instrument.raw_symbol().inner();
        let mut current = instrument.clone();
        self.instruments_cache.rcu(|cache| {
            let cached = cache.entry(symbol).or_insert_with(|| instrument.clone());
            if cached.ts_init() <= instrument.ts_init() {
                let mut update = instrument.clone();
                merge(&mut update, cached);
                *cached = update;
            }

            current = cached.clone();
        });

        self.cache_initialized.store(true, Ordering::Release);
        current
    }

    pub(crate) async fn fetch_instrument(
        &self,
        instrument_id: InstrumentId,
        requested_type: Option<OKXInstrumentType>,
        instrument_families: Option<&[String]>,
        on_metadata: impl FnOnce(UnixNanos, &OKXInstrument),
    ) -> anyhow::Result<InstrumentAny> {
        let symbol = instrument_id.symbol.as_str();
        if self.is_spread(instrument_id) {
            return self.request_spread_instrument(instrument_id).await;
        }

        let instrument_type =
            requested_type.unwrap_or_else(|| okx_instrument_type_from_symbol(symbol));
        let ts_init = self.generate_ts_init();

        let raw_inst = if instrument_type == OKXInstrumentType::Events {
            if let Some(series_ids) = instrument_families.filter(|series| !series.is_empty()) {
                self.fetch_event_instrument_in_series(instrument_id, series_ids)
                    .await?
            } else {
                self.fetch_event_instrument(instrument_id).await?
            }
        } else {
            let mut params = GetInstrumentsParamsBuilder::default();
            params.inst_type(instrument_type);
            params.inst_id(symbol);
            if instrument_type == OKXInstrumentType::Option {
                params.inst_family(extract_inst_family(symbol)?.to_string());
            }

            let params = params.build().map_err(|e| anyhow::anyhow!(e))?;

            let instruments = self
                .inner
                .get_instruments(params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;
            let first_symbol = instruments.first().map(|inst| inst.inst_id);
            instruments
                .into_iter()
                .find(|inst| parse_instrument_id(inst.inst_id) == instrument_id)
                .ok_or_else(|| unmatched_instrument_error(instrument_id, first_symbol))?
        };

        if matches!(
            requested_type,
            Some(OKXInstrumentType::Spot | OKXInstrumentType::Margin)
        ) && raw_inst.inst_type != instrument_type
        {
            return Err(OKXInstrumentDefinitionError::new(
                symbol,
                anyhow::anyhow!(
                    "expected instrument type {instrument_type:?} for {instrument_id}, received {:?}",
                    raw_inst.inst_type
                ),
            )
            .into());
        }

        anyhow::ensure!(
            instrument_family_in_scope(&raw_inst, instrument_families),
            "Instrument {instrument_id} filtered out by instrument_families config"
        );

        on_metadata(ts_init, &raw_inst);

        // Skip pre-open instruments which have incomplete/empty field values
        if raw_inst.state == OKXInstrumentStatus::Preopen {
            return Err(OKXInstrumentDefinitionError::new(
                symbol,
                anyhow::anyhow!("instrument is in pre-open state"),
            )
            .into());
        }

        let Some(instrument) = parse_instrument_any(&raw_inst, None, None, ts_init)
            .map_err(|e| OKXInstrumentDefinitionError::new(symbol, e))?
        else {
            return Err(OKXInstrumentDefinitionError::new(
                symbol,
                anyhow::anyhow!("unsupported instrument type"),
            )
            .into());
        };

        Ok(instrument)
    }

    fn cache_instrument_metadata(&self, instrument: &OKXInstrument) {
        if !instrument.trade_quote_ccy_list.is_empty() {
            self.apply_trade_quote_ccy_lists(
                [(instrument.inst_id, instrument.trade_quote_ccy_list.clone())],
                false,
            );
        }

        if let Some(code) = instrument.inst_id_code {
            self.inst_id_codes.insert(instrument.inst_id, code);
        }
    }

    pub(crate) fn cache_requested_instrument_metadata(
        &self,
        entries: impl Iterator<Item = InstrumentMetadata>,
    ) {
        let mut codes = Vec::new();
        let mut currencies = Vec::new();

        for entry in entries {
            if let Some(code) = entry.code {
                codes.push((entry.symbol, code));
            }

            if !entry.currencies.is_empty() {
                currencies.push((entry.symbol, entry.currencies));
            }
        }

        if !currencies.is_empty() {
            self.apply_trade_quote_ccy_lists(currencies, false);
        }

        if !codes.is_empty() {
            self.inst_id_codes
                .rcu(|map| map.extend(codes.iter().copied()));
        }
    }

    async fn fetch_event_instrument(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<OKXInstrument> {
        let series = self
            .inner
            .get_event_contract_series(GetEventContractSeriesParams::default())
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let mut first_symbol = None;

        for series in series {
            let mut params = GetInstrumentsParamsBuilder::default();
            params.inst_type(OKXInstrumentType::Events);
            params.series_id(series.series_id);
            params.inst_id(instrument_id.symbol.as_str());
            let params = params.build().map_err(|e| anyhow::anyhow!(e))?;

            let instruments = self
                .inner
                .get_instruments(params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            first_symbol = first_symbol.or_else(|| instruments.first().map(|inst| inst.inst_id));

            if let Some(instrument) = instruments
                .into_iter()
                .find(|inst| parse_instrument_id(inst.inst_id) == instrument_id)
            {
                return Ok(instrument);
            }
        }

        Err(unmatched_instrument_error(instrument_id, first_symbol))
    }

    async fn fetch_event_instrument_in_series(
        &self,
        instrument_id: InstrumentId,
        series_ids: &[String],
    ) -> anyhow::Result<OKXInstrument> {
        for series_id in series_ids {
            // A single-ID EVENTS response can omit seriesId even when a series is specified
            let params = GetInstrumentsParams {
                inst_type: OKXInstrumentType::Events,
                series_id: Some(series_id.clone()),
                ..Default::default()
            };

            let definitions = self.inner.get_instruments(params).await?;
            if let Some(definition) = definitions.into_iter().find(|definition| {
                parse_instrument_id(definition.inst_id) == instrument_id
                    && definition.inst_type == OKXInstrumentType::Events
                    && instrument_family_in_scope(definition, Some(std::slice::from_ref(series_id)))
            }) {
                return Ok(definition);
            }
        }

        anyhow::bail!("Instrument {instrument_id} not found in configured event series")
    }

    async fn request_spread_instrument(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        let symbol = instrument_id.symbol.as_str();
        let ts_init = self.generate_ts_init();

        let resp = self
            .inner
            .get_spreads(GetSpreadsParams {
                sprd_id: Some(symbol.to_string()),
                ..Default::default()
            })
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let first = resp
            .first()
            .ok_or_else(|| anyhow::anyhow!("Spread instrument {symbol} not found"))?;

        let raw_spread = resp
            .iter()
            .find(|spread| parse_instrument_id(spread.sprd_id) == instrument_id)
            .ok_or_else(|| {
                OKXInstrumentDefinitionError::unexpected_id(
                    instrument_id,
                    parse_instrument_id(first.sprd_id),
                )
            })?;

        parse_spread_instrument(raw_spread, None, None, ts_init)
            .map_err(|e| OKXInstrumentDefinitionError::new(symbol, e).into())
    }

    /// Requests event contract series metadata from OKX.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be deserialized.
    pub async fn request_event_contract_series(
        &self,
        params: GetEventContractSeriesParams,
    ) -> Result<Vec<OKXEventContractSeries>, OKXHttpError> {
        self.inner.get_event_contract_series(params).await
    }

    /// Requests event metadata for an event contract series from OKX.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be deserialized.
    pub async fn request_event_contract_events(
        &self,
        params: GetEventContractEventsParams,
    ) -> Result<Vec<OKXEventContractEvent>, OKXHttpError> {
        self.inner.get_event_contract_events(params).await
    }

    /// Requests event contract market metadata from OKX.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or the response cannot be deserialized.
    pub async fn request_event_contract_markets(
        &self,
        params: GetEventContractMarketsParams,
    ) -> Result<Vec<OKXEventContractMarket>, OKXHttpError> {
        self.inner.get_event_contract_markets(params).await
    }

    /// Requests the reference price for an OKX option-chain bootstrap.
    ///
    /// Returns `Ok(None)` if no option matches or the forward price is empty or non-positive.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The option symbol is invalid.
    /// - The option summary request or response decoding fails.
    /// - The matching option's non-empty `fwdPx` fails decimal parsing.
    /// - The positive forward price exceeds the range of [`Price`].
    pub(crate) async fn request_option_chain_reference_price(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Option<Price>> {
        let symbol = instrument_id.symbol.inner().as_str();
        let inst_family = extract_inst_family(symbol)?.to_string();
        let exp_time = Self::option_summary_exp_time(symbol)?;

        let summaries = self
            .inner
            .get_option_summary(GetOptionSummaryParams {
                inst_family,
                exp_time,
            })
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        for summary in summaries {
            if summary.inst_type != OKXInstrumentType::Option || summary.inst_id != symbol {
                continue;
            }

            if summary.fwd_px.is_empty() {
                return Ok(None);
            }

            let invalid_price = || format!("invalid fwdPx for {instrument_id}");
            let decimal = Decimal::from_str(&summary.fwd_px).with_context(invalid_price)?;
            if decimal <= Decimal::ZERO {
                return Ok(None);
            }

            return Price::from_decimal(decimal)
                .map(Some)
                .with_context(invalid_price);
        }

        Ok(None)
    }

    /// Requests the latest mark price for the `instrument_type` from OKX.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or no mark price is returned.
    pub async fn request_mark_price(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<MarkPriceUpdate> {
        let inst = self.instrument_from_cache(instrument_id.symbol.inner())?;
        let mut params = GetMarkPriceParamsBuilder::default();
        params.inst_type(okx_instrument_type(&inst)?);
        params.inst_id(instrument_id.symbol.inner());
        let params = params.build().map_err(|e| anyhow::anyhow!(e))?;

        let resp = self
            .inner
            .get_mark_price(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let raw = resp
            .first()
            .ok_or_else(|| anyhow::anyhow!("No mark price returned from OKX"))?;
        let ts_init = self.generate_ts_init();

        let mark_price =
            parse_mark_price_update(raw, instrument_id, inst.price_precision(), ts_init)
                .map_err(|e| anyhow::anyhow!(e))?;
        Ok(mark_price)
    }

    /// Requests the current price limits for the `instrument_id` from OKX.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or no price limit is returned.
    pub async fn request_price_limit(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<OKXPriceLimit> {
        let mut params = GetPriceLimitParamsBuilder::default();
        params.inst_id(instrument_id.symbol.inner());
        let params = params.build().map_err(|e| anyhow::anyhow!(e))?;

        let resp = self
            .inner
            .get_price_limit(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        resp.first()
            .cloned()
            .ok_or_else(|| anyhow::anyhow!("No price limit returned from OKX"))
    }

    fn option_summary_exp_time(symbol: &str) -> anyhow::Result<Option<String>> {
        let parts: Vec<&str> = symbol.split('-').collect();
        anyhow::ensure!(
            parts.len() >= 5,
            "Expected OKX option symbol with expiry, received {symbol}"
        );
        Ok(Some(parts[2].to_string()))
    }

    /// Requests the latest index price for the `instrument_id` from OKX.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or no index price is returned.
    pub async fn request_index_price(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<IndexPriceUpdate> {
        // Index tickers endpoint requires base pair format (e.g., BTC-USDT)
        let symbol = instrument_id.symbol.inner();
        let (base, quote) = parse_base_quote_from_symbol(symbol.as_str())?;
        let inst_id = format!("{base}-{quote}");

        let mut params = GetIndexTickerParamsBuilder::default();
        params.inst_id(Ustr::from(&inst_id));
        let params = params.build().map_err(|e| anyhow::anyhow!(e))?;

        let resp = self
            .inner
            .get_index_tickers(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let raw = resp
            .first()
            .ok_or_else(|| anyhow::anyhow!("No index price returned from OKX"))?;
        let inst = self.instrument_from_cache(instrument_id.symbol.inner())?;
        let ts_init = self.generate_ts_init();

        let index_price =
            parse_index_price_update(raw, instrument_id, inst.price_precision(), ts_init)
                .map_err(|e| anyhow::anyhow!(e))?;
        Ok(index_price)
    }

    /// Requests an order book snapshot for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or book parsing fails.
    pub async fn request_book_snapshot(
        &self,
        instrument_id: InstrumentId,
        depth: Option<u32>,
    ) -> anyhow::Result<OrderBook> {
        let inst = self.instrument_from_cache_by_id(instrument_id)?;
        let price_precision = inst.price_precision();
        let size_precision = inst.size_precision();

        let params = GetOrderBookParams {
            inst_id: instrument_id.symbol.to_string(),
            sz: depth,
        };

        let resp = self
            .inner
            .get_order_book(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let snapshot = resp
            .first()
            .ok_or_else(|| anyhow::anyhow!("No order book returned from OKX"))?;

        let ts_event = parse_millisecond_timestamp(snapshot.ts);
        let mut book = new_snapshot_book(instrument_id, snapshot.seq_id, ts_event);

        for (i, level) in snapshot.bids.iter().enumerate() {
            let price = parse_price(&level.0, price_precision)?;
            let size = parse_quantity(&level.1, size_precision)?;
            let order = BookOrder::new(OrderSide::Buy, price, size, i as u64);
            book.add(order, 0, snapshot.seq_id, ts_event);
        }

        let bids_len = snapshot.bids.len();

        for (i, level) in snapshot.asks.iter().enumerate() {
            let price = parse_price(&level.0, price_precision)?;
            let size = parse_quantity(&level.1, size_precision)?;
            let order = BookOrder::new(OrderSide::Sell, price, size, (bids_len + i) as u64);
            book.add(order, 0, snapshot.seq_id, ts_event);
        }

        log::debug!(
            "Fetched order book for {} with {} bids and {} asks",
            instrument_id,
            snapshot.bids.len(),
            snapshot.asks.len(),
        );

        Ok(book)
    }

    /// Requests an RPI order book snapshot for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or book parsing fails.
    pub async fn request_rpi_book_snapshot(
        &self,
        instrument_id: InstrumentId,
        depth: Option<u32>,
    ) -> anyhow::Result<OrderBook> {
        let inst = self.instrument_from_cache_by_id(instrument_id)?;
        let price_precision = inst.price_precision();
        let size_precision = inst.size_precision();

        let params = GetRpiOrderBookParams {
            inst_id: instrument_id.symbol.to_string(),
            sz: depth,
        };

        let resp = self
            .inner
            .get_rpi_order_book(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        let snapshot = resp
            .first()
            .ok_or_else(|| anyhow::anyhow!("No RPI order book returned from OKX"))?;
        let ts_event = parse_millisecond_timestamp(snapshot.ts);
        let mut book = new_snapshot_book(instrument_id, snapshot.seq_id, ts_event);

        for (i, level) in snapshot.bids.iter().enumerate() {
            let price = Price::from_decimal_dp(level.0, price_precision)?;
            let size = Quantity::from_decimal_dp(level.1, size_precision)?;
            let order = BookOrder::new(OrderSide::Buy, price, size, i as u64);
            book.add(order, 0, snapshot.seq_id, ts_event);
        }

        let bids_len = snapshot.bids.len();

        for (i, level) in snapshot.asks.iter().enumerate() {
            let price = Price::from_decimal_dp(level.0, price_precision)?;
            let size = Quantity::from_decimal_dp(level.1, size_precision)?;
            let index = (bids_len + i) as u64;
            let order = BookOrder::new(OrderSide::Sell, price, size, index);
            book.add(order, 0, snapshot.seq_id, ts_event);
        }

        log::debug!(
            "Fetched RPI order book for {} with {} bids and {} asks",
            instrument_id,
            snapshot.bids.len(),
            snapshot.asks.len(),
        );

        Ok(book)
    }

    /// Requests an order book snapshot as `OrderBookDeltas` for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or parsing fails.
    pub async fn request_orderbook_snapshot(
        &self,
        instrument_id: InstrumentId,
        depth: Option<u32>,
    ) -> anyhow::Result<OrderBookDeltas> {
        let inst = self.instrument_from_cache_by_id(instrument_id)?;
        let price_precision = inst.price_precision();
        let size_precision = inst.size_precision();

        let params = GetOrderBookParams {
            inst_id: instrument_id.symbol.to_string(),
            sz: depth,
        };

        let resp = self
            .inner
            .get_order_book(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let snapshot = resp
            .first()
            .ok_or_else(|| anyhow::anyhow!("No order book returned from OKX"))?;

        let ts_event = parse_millisecond_timestamp(snapshot.ts);
        let total_levels = snapshot.bids.len() + snapshot.asks.len();
        let mut deltas = Vec::with_capacity(total_levels + 1);

        let mut clear = OrderBookDelta::clear(instrument_id, snapshot.seq_id, ts_event, ts_event);
        if total_levels == 0 {
            clear.flags |= RecordFlag::F_LAST as u8;
        }

        deltas.push(clear);

        let mut processed = 0_usize;

        for (i, level) in snapshot.bids.iter().enumerate() {
            let price = parse_price(&level.0, price_precision)?;
            let size = parse_quantity(&level.1, size_precision)?;
            let order = BookOrder::new(OrderSide::Buy, price, size, i as u64);
            processed += 1;
            let mut flags = RecordFlag::F_SNAPSHOT as u8;
            if processed == total_levels {
                flags |= RecordFlag::F_LAST as u8;
            }

            deltas.push(OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                order,
                flags,
                snapshot.seq_id,
                ts_event,
                ts_event,
            ));
        }

        let bids_len = snapshot.bids.len();

        for (i, level) in snapshot.asks.iter().enumerate() {
            let price = parse_price(&level.0, price_precision)?;
            let size = parse_quantity(&level.1, size_precision)?;
            let order = BookOrder::new(OrderSide::Sell, price, size, (bids_len + i) as u64);
            processed += 1;
            let mut flags = RecordFlag::F_SNAPSHOT as u8;
            if processed == total_levels {
                flags |= RecordFlag::F_LAST as u8;
            }

            deltas.push(OrderBookDelta::new(
                instrument_id,
                BookAction::Add,
                order,
                flags,
                snapshot.seq_id,
                ts_event,
                ts_event,
            ));
        }

        log::debug!(
            "Fetched order book snapshot for {} with {} bids and {} asks",
            instrument_id,
            snapshot.bids.len(),
            snapshot.asks.len(),
        );

        OrderBookDeltas::new_checked(instrument_id, deltas)
            .context("failed to assemble OrderBookDeltas from OKX snapshot")
    }

    /// Requests historical funding rates for the `instrument_id`.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or parsing fails.
    pub async fn request_funding_rates(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<FundingRateUpdate>> {
        self.request_funding_rates_with_coverage(instrument_id, start, end, limit)
            .await
            .map(|(rates, _)| rates)
    }

    /// Requests funding rates like [`Self::request_funding_rates`] and reports whether the
    /// single page covered the window down to `start`: the page is not full and its oldest
    /// record is within one funding interval of `start`. A full page that ends after `start`
    /// is truncated.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or parsing fails.
    pub async fn request_funding_rates_with_coverage(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<(Vec<FundingRateUpdate>, OKXHistoryCoverage)> {
        let mut history = History::standalone();
        let coverage = self
            .collect_funding_rates(instrument_id, start, end, limit, &mut history)
            .await?;
        Ok((history.finish(None), coverage))
    }

    pub(crate) async fn collect_funding_rates(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
        history: &mut History<FundingRateUpdate>,
    ) -> anyhow::Result<OKXHistoryCoverage> {
        // OKX returns at most 400 records a page, which is also its default when no limit is set
        const OKX_FUNDING_PAGE_SIZE: usize = 400;

        let mut params = GetFundingRateHistoryParams {
            inst_id: instrument_id.symbol.to_string(),
            ..Default::default()
        };

        // OKX uses "before" for newer-than and "after" for older-than, both exclusive, so widen
        // each bound by 1 ms to keep records that fall exactly on the window bounds
        if let Some(start) = start {
            params.before = Some(start.as_millisecond().saturating_sub(1).max(0).to_string());
        }

        if let Some(end) = end {
            params.after = Some(end.as_millisecond().saturating_add(1).to_string());
        }

        params.limit = limit;

        let page = history
            .page(&self.inner, OKX_FUNDING_RATE_HISTORY, &params)
            .await?;
        let result = history.append_funding_rates(page, instrument_id);
        let rates = &mut history.rows;
        let coverage = match (start, rates.last()) {
            (Some(start), Some(oldest)) if limit.is_none() => {
                let start_ns = start.as_nanosecond();
                let oldest_ns = i128::from(oldest.ts_event.as_u64());
                if rates.len() >= OKX_FUNDING_PAGE_SIZE && oldest_ns > start_ns {
                    OKXHistoryCoverage::Truncated
                } else if let Some(interval_mins) =
                    rates.iter().rev().nth(1).and_then(|rate| rate.interval)
                    && oldest_ns < start_ns + i128::from(interval_mins) * 60_000_000_000
                {
                    OKXHistoryCoverage::Complete
                } else {
                    OKXHistoryCoverage::Unverified
                }
            }
            _ => OKXHistoryCoverage::Unverified,
        };

        // A start with sub-millisecond precision lets the settlement just before it through the
        // widened lower bound. That record shows the page reached the start, so it is dropped
        // only after the coverage check above
        let start_ns = start.map(Timestamp::as_nanosecond);
        let end_ns = end.map(Timestamp::as_nanosecond);
        rates.retain(|rate| {
            let ts = i128::from(rate.ts_event.as_u64());
            start_ns.is_none_or(|s| ts >= s) && end_ns.is_none_or(|e| ts <= e)
        });

        result?;
        log::debug!(
            "Fetched {} funding rates for {}",
            rates.len(),
            instrument_id
        );
        Ok(coverage)
    }

    /// Requests trades for the `instrument_id` and `start` -> `end` time range.
    ///
    /// Each trade uses its own time as `ts_init`, since the data engine trims responses to the
    /// requested window on `ts_init`.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or trade parsing fails.
    pub async fn request_trades(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<TradeTick>> {
        self.request_trades_with_coverage(instrument_id, start, end, limit)
            .await
            .map(|(trades, _)| trades)
    }

    /// Requests trades like [`Self::request_trades`] and reports whether the backward
    /// pagination covered the window down to `start`.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP request fails or trade parsing fails.
    pub async fn request_trades_with_coverage(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<(Vec<TradeTick>, OKXHistoryCoverage)> {
        let mut history = History::standalone();
        let coverage = self
            .collect_trades(instrument_id, start, end, limit, &mut history)
            .await?;
        Ok((history.finish(limit), coverage))
    }

    pub(crate) async fn collect_trades(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
        history: &mut History<TradeTick>,
    ) -> anyhow::Result<OKXHistoryCoverage> {
        const MAX_PAGES: usize = 500;

        self.request_trades_paged(instrument_id, start, end, limit, MAX_PAGES, history)
            .await
    }

    async fn request_trades_paged(
        &self,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
        max_pages: usize,
        history: &mut History<TradeTick>,
    ) -> anyhow::Result<OKXHistoryCoverage> {
        const OKX_TRADES_MAX_LIMIT: u32 = 100;
        const MAX_CONSECUTIVE_EMPTY: usize = 3;

        let limit = limit.filter(|&limit| limit > 0);

        if let (Some(s), Some(e)) = (start, end) {
            anyhow::ensure!(s <= e, "Invalid time range: start={s:?} end={e:?}");
        }

        let now = self.inner.clock.get_time_ns().to_datetime_utc();

        if start.is_some_and(|s| s > now) {
            return Ok(OKXHistoryCoverage::Unverified);
        }

        let end = end.map(|end| end.min(now));
        let latest =
            start.is_none() && end.is_none() && limit.is_none_or(|n| n <= OKX_TRADES_MAX_LIMIT);

        let effective_limit = limit.unwrap_or(if start.is_some() {
            u32::MAX
        } else {
            OKX_TRADES_MAX_LIMIT
        }) as usize;

        let start_ns = start.map(Timestamp::as_nanosecond);
        let end_ns = end.map(Timestamp::as_nanosecond);
        let inst = self.instrument_from_cache_by_id(instrument_id)?;
        let price_precision = inst.price_precision();
        let size_precision = inst.size_precision();
        let mut cursor: Option<String> = None;
        let mut seen = AHashSet::new();
        let mut empty_pages = 0;
        let mut unverified = false;

        for _ in 0..max_pages {
            let remaining = effective_limit.saturating_sub(history.rows.len());
            let page_cap = remaining.min(OKX_TRADES_MAX_LIMIT as usize) as u32;
            let mut builder = GetTradesParamsBuilder::default();
            builder
                .inst_id(instrument_id.symbol.inner())
                .limit(page_cap);

            if !latest {
                builder.pagination_type(1);
            }

            if let Some(id) = &cursor {
                builder.after(id.clone());
            }

            let params = builder.build()?;
            let HistoryPage {
                rows: raw,
                mut error,
                ..
            } = history
                .page::<OKXTrade, _>(&self.inner, OKX_HISTORY_TRADES, &params)
                .await?;
            let before = history.rows.len();
            let mut crossed_start = false;

            for r in &raw {
                let timestamp = i128::from(r.ts) * i128::from(NANOSECONDS_IN_MILLISECOND);
                let too_early = start_ns.is_some_and(|bound| timestamp < bound);
                let too_late = end_ns.is_some_and(|bound| timestamp > bound);

                let result = validate_history_row(
                    "trade",
                    r.ts,
                    r.inst_id,
                    history.data_request.then_some(instrument_id),
                )
                .and_then(|ts| {
                    parse_trade_tick(r, instrument_id, price_precision, size_precision, ts)
                });

                match result {
                    Ok(_) if too_late => {}
                    Ok(_) if too_early => {
                        crossed_start = true;

                        if !history.data_request {
                            break;
                        }
                    }
                    Ok(trade) => {
                        unverified |= crossed_start;

                        if latest || seen.insert((trade.trade_id, trade.ts_event)) {
                            history.rows.push(trade);
                        }
                    }
                    Err(e) if history.data_request && (r.ts == 0 || (!too_early && !too_late)) => {
                        error.get_or_insert(e);
                    }
                    Err(e) => {
                        unverified = true;
                        log::error!("Skipping invalid OKX trade: {e:#}");
                    }
                }
            }

            if let Some(e) = error {
                return Err(e);
            }

            if crossed_start && !unverified {
                return Ok(OKXHistoryCoverage::Complete);
            }

            if latest || raw.is_empty() || crossed_start || history.rows.len() >= effective_limit {
                return Ok(OKXHistoryCoverage::Unverified);
            }

            // Prefer the oldest unique trade, falling back to the last raw ID on a filtered page
            let next = if history.rows.len() == before {
                if before > 0 {
                    empty_pages += 1;

                    if empty_pages >= MAX_CONSECUTIVE_EMPTY {
                        return Ok(OKXHistoryCoverage::Unverified);
                    }
                }

                raw.last().map(|r| r.trade_id.to_string())
            } else {
                empty_pages = 0;
                history.rows.last().map(|trade| trade.trade_id.to_string())
            };

            if next == cursor || next.is_none() {
                return Ok(OKXHistoryCoverage::Unverified);
            }

            cursor = next;
            time::sleep(time::Duration::from_millis(50)).await;
        }

        log::warn!("Hit page limit of {max_pages}");
        Ok(OKXHistoryCoverage::Truncated)
    }

    /// Requests historical bars for the given bar type and time range.
    ///
    /// The aggregation source must be `EXTERNAL`. A `start` after `end` is an error, and equal
    /// bounds select the bar that closes then.
    /// Returns bars sorted oldest to newest.
    /// Each bar uses the candle open time as `ts_event` and its close time as `ts_init`.
    /// Requests without an end may include an unconfirmed candle with a future `ts_init`.
    /// With bounds, candle close times (`ts_init`) are within `[start, end]`, the window the data
    /// engine trims responses to, so the first candle may open before `start`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    ///
    /// # Endpoint Selection
    ///
    /// Normal pagination selects between endpoints with different limits:
    /// - Regular endpoint (`/api/v5/market/candles`): ≤ 300 rows/call, ≤ 40 req/2s
    ///   - Used when the pagination cursor is less than two hours old
    /// - History endpoint (`/api/v5/market/history-candles`): ≤ 100 rows/call, ≤ 20 req/2s
    ///   - Used when the pagination cursor is at least two hours old
    ///
    /// Cursor age uses the clock time captured when the request starts. Empty-page fallbacks
    /// can select a different endpoint.
    ///
    /// # Supported Aggregations
    ///
    /// Maps to OKX bar query parameter:
    /// - `Second` → `{n}s`
    /// - `Minute` → `{n}m`
    /// - `Hour` → `{n}H`
    /// - `Day` → `{n}D`
    /// - `Week` → `{n}W`
    /// - `Month` → `{n}M`
    ///
    /// # Pagination
    ///
    /// - Range requests use exclusive `after` and `before` cursors, setting `before` one bar before
    ///   the floored start (two for months) so the first candle that closes at or after the start
    ///   is included
    /// - Pages backwards from end time (or now) to start time
    /// - Stops when: limit reached, time window covered, or API returns empty
    /// - Rate limit safety: ≥ 50ms between requests
    ///
    /// # References
    ///
    /// - <https://tr.okx.com/docs-v5/en/#order-book-trading-market-data-get-candlesticks>
    /// - <https://tr.okx.com/docs-v5/en/#order-book-trading-market-data-get-candlesticks-history>
    pub async fn request_bars(
        &self,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<Bar>> {
        self.request_bars_with_coverage(bar_type, start, end, limit)
            .await
            .map(|(bars, _)| bars)
    }

    /// Requests bars like [`Self::request_bars`] and reports whether the pagination
    /// covered the window down to `start`: the oldest bar returned closes in the first
    /// bar slot at or after `start`. A window is never reported as covered when a limit ended
    /// the request, when it holds a candle OKX has not confirmed, or for months, since month
    /// lengths vary.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_bars_with_coverage(
        &self,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<(Vec<Bar>, OKXHistoryCoverage)> {
        let mut history = History::standalone();
        let coverage = self
            .collect_bars(bar_type, start, end, limit, &mut history)
            .await?;
        Ok((history.finish(limit), coverage))
    }

    pub(crate) async fn collect_bars(
        &self,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
        history: &mut History<Bar>,
    ) -> anyhow::Result<OKXHistoryCoverage> {
        const MAX_PAGES_SOFT: usize = 500;

        self.request_bars_paged(bar_type, start, end, limit, MAX_PAGES_SOFT, history)
            .await
    }

    async fn request_bars_paged(
        &self,
        bar_type: BarType,
        start: Option<Timestamp>,
        mut end: Option<Timestamp>,
        limit: Option<u32>,
        max_pages: usize,
        history: &mut History<Bar>,
    ) -> anyhow::Result<OKXHistoryCoverage> {
        const HISTORY_SPLIT_DAYS: i64 = 100;
        const HISTORY_PAGE_CAP: usize = 100;
        const MAX_PROGRESSLESS_LOOPS: u8 = 3;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        enum Mode {
            Latest,
            Backward,
            Range,
        }

        let limit = limit.filter(|&limit| limit > 0);

        anyhow::ensure!(
            bar_type.aggregation_source() == AggregationSource::External,
            "Only EXTERNAL aggregation is supported"
        );
        let price_type = bar_type.spec().price_type;
        anyhow::ensure!(
            !matches!(price_type, PriceType::Mark | PriceType::Index),
            "OKX historical candles do not support {price_type} bars"
        );

        if let (Some(s), Some(e)) = (start, end) {
            anyhow::ensure!(s <= e, "Invalid time range: start={s:?} end={e:?}");
        }

        let now = self.inner.clock.get_time_ns().to_datetime_utc();

        if let Some(s) = start
            && s > now
        {
            return Ok(OKXHistoryCoverage::Unverified);
        }

        if let Some(e) = end
            && e > now
        {
            end = Some(now);
        }

        let spec = bar_type.spec();
        let step = spec.step.get();

        let bar_param = match spec.aggregation {
            BarAggregation::Second => format!("{step}s"),
            BarAggregation::Minute => format!("{step}m"),
            BarAggregation::Hour => format!("{step}H"),
            BarAggregation::Day => format!("{step}D"),
            BarAggregation::Week => format!("{step}W"),
            BarAggregation::Month => format!("{step}M"),
            a => anyhow::bail!("OKX does not support {a:?} aggregation"),
        };

        let slot_ms: i64 = match spec.aggregation {
            BarAggregation::Second => (step as i64) * 1_000,
            BarAggregation::Minute => (step as i64) * 60_000,
            BarAggregation::Hour => (step as i64) * 3_600_000,
            BarAggregation::Day => (step as i64) * 86_400_000,
            BarAggregation::Week => (step as i64) * 7 * 86_400_000,
            BarAggregation::Month => (step as i64) * 30 * 86_400_000,
            _ => unreachable!("Unsupported aggregation should have been caught above"),
        };

        let slot_ns: i64 = slot_ms * 1_000_000;

        let mode = match (start, end) {
            (None, None) => Mode::Latest,
            (Some(_), None) | (None, Some(_)) => Mode::Backward,
            (Some(_), Some(_)) => Mode::Range,
        };

        let start_ns = start.and_then(|s| i64::try_from(s.as_nanosecond()).ok());
        let end_ns = end.and_then(|e| i64::try_from(e.as_nanosecond()).ok());

        // Floor start to bar boundaries for cleaner API requests, then step back one bar: OKX
        // filters candles by open time, while the window is defined on the close (`ts_init`),
        // so the bar that closes at or just after the start opens before it. The month slot is
        // an approximate 30 days, so months step back two slots to cover 31-day months
        let is_month = spec.aggregation == BarAggregation::Month;
        let lookback_ms = if is_month { 2 * slot_ms } else { slot_ms };

        // The shortest bar length: the earliest bar in the window closes within it of the start
        let min_slot_ns = if is_month {
            (step as i64) * 28 * 86_400_000 * 1_000_000
        } else {
            slot_ns
        };

        let start_ms = start.map(|s| {
            let ms = s.as_millisecond();
            if slot_ms > 0 {
                ((ms / slot_ms) * slot_ms)
                    .saturating_sub(lookback_ms)
                    .max(0)
            } else {
                ms
            }
        });

        let end_ms = end.map(Timestamp::as_millisecond);
        let now_ms = now.as_millisecond();

        let instrument_id = bar_type.instrument_id();
        let symbol = instrument_id.symbol;
        let inst = self.instrument_from_cache_by_id(instrument_id)?;

        let mut pages = 0_usize;

        // IMPORTANT: OKX API has COUNTER-INTUITIVE semantics (same for bars and trades):
        // - after=X returns records with timestamp < X (upper bound, despite the name!)
        // - before=X returns records with timestamp > X (lower bound, despite the name!)
        // For Range [start, end], use: before=start (lower bound), after=end (upper bound)
        let mut after_ms: Option<i64> = match mode {
            Mode::Range => end_ms.or(Some(now_ms)), // Upper bound: bars < end
            _ => None,
        };

        let one_second = bar_param == "1s";
        let cutoff_ms = now_ms.saturating_sub(slot_ms.max(60_000));
        let buffered_cursor = |ms: i64| ms.saturating_sub(1).min(cutoff_ms);

        let recent_end = end.filter(|e| e.as_millisecond() > cutoff_ms);
        let mut before_ms = match (mode, recent_end) {
            (Mode::Backward, Some(end)) if is_month => {
                let (_, open, _) = get_monthly_bar_bounds(end, &bar_type);
                Some(open.as_millisecond())
            }
            // For recent one-second bars, exclude opens at or after the last eligible close
            (Mode::Backward, Some(end)) if one_second => {
                let ms = end.as_millisecond();
                Some((ms / slot_ms * slot_ms).saturating_sub(1))
            }
            (Mode::Backward, _) => end_ms.map(buffered_cursor),
            (Mode::Range, _) => start_ms.map(buffered_cursor),
            (Mode::Latest, _) => None,
        };

        let bounded_seconds = mode != Mode::Latest
            && one_second
            && matches!(
                inst,
                InstrumentAny::CurrencyPair(_)
                    | InstrumentAny::CryptoPerpetual(_)
                    | InstrumentAny::CryptoFuture(_)
            );
        let mut history_only = false;
        let mut progressless_loops = 0_u8;
        let mut truncated = false;
        let mut unverified = AHashSet::new();

        loop {
            if pages >= max_pages {
                log::warn!("Hit page limit of {max_pages}");
                truncated = true;
                break;
            }

            // History can lag behind recent candles, and the recent endpoint has limited depth
            let pivot_ms = after_ms.or(before_ms).unwrap_or(now_ms);
            let age_ms = now_ms.saturating_sub(pivot_ms);
            let age_hours = age_ms / (60 * 60 * 1000);
            let using_history = history_only || age_hours > 1;
            let page_ceiling = if using_history { HISTORY_PAGE_CAP } else { 300 };

            let remaining = limit.map_or(page_ceiling, |l| {
                (l as usize).saturating_sub(history.rows.len())
            });

            let page_cap = remaining.min(page_ceiling);

            let mut p = GetCandlesticksParamsBuilder::default();
            p.inst_id(symbol.as_str())
                .bar(&bar_param)
                .limit(page_cap as u32);

            match mode {
                Mode::Backward => {
                    if let Some(b) = before_ms {
                        p.after_ms(b);
                    }
                }
                Mode::Latest | Mode::Range => {
                    if let Some(a) = after_ms {
                        p.after_ms(a);
                    }

                    if let Some(b) = before_ms {
                        p.before_ms(b);
                    }
                }
            }

            let mut params = p.build()?;

            let path = if using_history {
                OKX_HISTORY_CANDLES
            } else {
                OKX_CANDLES
            };

            let mut page = history.page(&self.inner, path, &params).await?;

            // The latest 1,440 one-second candles span only 24 minutes
            if page.rows.is_empty() && bounded_seconds && !using_history {
                history_only = true;
                continue;
            }

            if page.rows.is_empty() {
                if !matches!(mode, Mode::Latest) || using_history {
                    break;
                }

                if after_ms.is_none() {
                    params.limit = Some(page_cap.min(HISTORY_PAGE_CAP) as u32);
                }

                page = history
                    .page(&self.inner, OKX_HISTORY_CANDLES, &params)
                    .await?;

                if page.rows.is_empty() {
                    progressless_loops = progressless_loops.saturating_add(1);
                    if after_ms.is_none() || progressless_loops >= MAX_PROGRESSLESS_LOOPS {
                        break;
                    }

                    continue;
                }
            }

            pages += 1;

            let previous_len = history.rows.len();
            let page_oldest_ms =
                history.append_bars(page, bar_type, &inst, (start_ns, end_ns), &mut unverified)?;

            if history.rows.len() == previous_len {
                // An unaligned end can exclude the newest candle by its close time
                match mode {
                    Mode::Range => after_ms = page_oldest_ms,
                    Mode::Backward => before_ms = page_oldest_ms,
                    Mode::Latest => {}
                }

                progressless_loops = progressless_loops.saturating_add(1);
                if progressless_loops >= MAX_PROGRESSLESS_LOOPS {
                    break;
                }
            } else {
                progressless_loops = 0;

                match mode {
                    Mode::Latest | Mode::Range => after_ms = page_oldest_ms,
                    Mode::Backward => before_ms = page_oldest_ms.map(|ms| ms.saturating_sub(1)),
                }
            }

            if limit.is_some_and(|lim| history.rows.len() >= lim as usize) {
                break;
            }

            // The earliest bar in the window closes within one bar of the start
            if let Some(sns) = start_ns
                && let Some(oldest) = history.rows.last()
                && oldest.ts_init.as_i64() < sns.saturating_add(min_slot_ns)
            {
                break;
            }

            time::sleep(time::Duration::from_millis(50)).await;
        }

        if history.rows.is_empty() && matches!(mode, Mode::Range) {
            let pivot = end_ms.unwrap_or(now_ms.saturating_sub(1));
            let hist = (now_ms.saturating_sub(pivot)) / (24 * 60 * 60 * 1000) > HISTORY_SPLIT_DAYS;
            let mut p = GetCandlesticksParamsBuilder::default();
            p.inst_id(symbol.as_str())
                .bar(&bar_param)
                .limit(300)
                .before_ms(pivot);
            let params = p.build().map_err(anyhow::Error::new)?;

            let path = if hist {
                OKX_HISTORY_CANDLES
            } else {
                OKX_CANDLES
            };

            let page = history.page(&self.inner, path, &params).await?;
            history.append_bars(page, bar_type, &inst, (start_ns, end_ns), &mut unverified)?;
        }

        let out = &history.rows;
        let limited = limit.is_some_and(|lim| out.len() >= lim as usize);

        let coverage = if truncated {
            OKXHistoryCoverage::Truncated
        } else if !limited
            && !is_month
            && !out.iter().any(|bar| unverified.contains(&bar.ts_event))
            && let (Some(sns), Some(first)) = (start_ns, out.last())
            && first.ts_init.as_i64() < sns.saturating_add(slot_ns)
        {
            OKXHistoryCoverage::Complete
        } else {
            OKXHistoryCoverage::Unverified
        };

        Ok(coverage)
    }

    /// Requests historical order status reports for the given parameters.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    ///
    /// # References
    ///
    /// - <https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-order-history-last-7-days>.
    /// - <https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-order-history-last-3-months>.
    #[expect(clippy::too_many_arguments)]
    pub async fn request_order_status_reports(
        &self,
        account_id: AccountId,
        instrument_type: Option<OKXInstrumentType>,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        open_only: bool,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        Ok(self
            .request_order_status_reports_scoped(
                account_id,
                instrument_type,
                instrument_id,
                start,
                end,
                open_only,
                limit,
                false,
                None,
                None,
            )
            .await?
            .reports)
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_order_status_reports_scoped(
        &self,
        account_id: AccountId,
        instrument_type: Option<OKXInstrumentType>,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        open_only: bool,
        limit: Option<u32>,
        allow_history_failure: bool,
        scope: Option<ReportInstrumentScope<'_>>,
        max_history_pages: Option<u32>,
    ) -> anyhow::Result<RegularOrderReportSweep> {
        if instrument_id.as_ref().is_some_and(|id| self.is_spread(*id))
            || (instrument_id.is_none() && instrument_type.is_none())
        {
            let sweep = self
                .request_spread_order_status_reports_scoped(
                    account_id,
                    instrument_id,
                    start,
                    end,
                    open_only,
                    limit,
                    allow_history_failure,
                    scope,
                    max_history_pages,
                )
                .await?;
            return Ok(RegularOrderReportSweep {
                reports: sweep.reports,
                complete: sweep.complete,
                regular_by_algo_id: AHashMap::new(),
            });
        }

        let instrument_type = if let Some(instrument_type) = instrument_type {
            instrument_type
        } else {
            let instrument_id = instrument_id.ok_or_else(|| {
                anyhow::anyhow!("Instrument ID required if `instrument_type` not provided")
            })?;

            let instrument = self.resolve_instrument(instrument_id).await?;

            okx_instrument_type(&instrument)?
        };

        let mut history_base = GetOrderHistoryParamsBuilder::default();
        history_base.inst_type(instrument_type);
        if let Some(instrument_id) = instrument_id.as_ref() {
            history_base.inst_id(instrument_id.symbol.inner().to_string());
        }

        let history_base = history_base.build().map_err(|e| anyhow::anyhow!(e))?;

        let mut pending_base = GetOrderListParamsBuilder::default();
        pending_base.inst_type(instrument_type);
        if let Some(instrument_id) = instrument_id.as_ref() {
            pending_base.inst_id(instrument_id.symbol.inner().to_string());
        }

        let pending_base = pending_base.build().map_err(|e| anyhow::anyhow!(e))?;

        let (pending, history) = if open_only {
            (
                self.paginate_orders_pending(&pending_base, limit).await?,
                None,
            )
        } else {
            let (history, pending) = Box::pin(async {
                tokio::join!(
                    self.paginate_orders_history(
                        &history_base,
                        limit,
                        reconciliation_history_page_limit(max_history_pages),
                    ),
                    self.paginate_orders_pending(&pending_base, limit),
                )
            })
            .await;

            (pending?, Some(history))
        };

        anyhow::ensure!(
            pending.complete,
            "Pending orders did not establish complete coverage"
        );

        let (history, mut complete) = match history {
            Some(Ok(history)) => (history.items, history.complete),
            Some(Err(e)) if !allow_history_failure => return Err(e),
            Some(Err(e)) => {
                log::warn!("Failed to fetch order history: {e}");
                (Vec::new(), false)
            }
            None => (Vec::new(), true),
        };

        let capacity = pending.items.len() + history.len();
        let orders = pending
            .items
            .into_iter()
            .map(|order| (order, true))
            .chain(history.into_iter().map(|order| (order, false)));

        // Prepare time range filter
        let start_ns = start.map(UnixNanos::from);
        let end_ns = end.map(UnixNanos::from);

        let ts_init = self.generate_ts_init();
        let mut reports = Vec::with_capacity(capacity);
        let mut regular_by_algo_id = AHashMap::new();

        // Use a seen filter in case pending orders are within the histories "2hr reserve window"
        let mut seen: AHashSet<String> = AHashSet::new();

        for (order, from_pending_source) in orders {
            let active = is_open_okx_order(order.state, from_pending_source);
            // Open orders are authoritative regardless of age; only closed history respects the window.
            if report_ts_outside_window(order.u_time, start_ns, end_ns) && !active {
                continue;
            }

            record_regular_algo_order(&mut regular_by_algo_id, &order, active);
            let seen_key = [
                Some(order.cl_ord_id.as_str()),
                order.algo_cl_ord_id.as_ref().map(Ustr::as_str),
                order.algo_id.as_ref().map(Ustr::as_str),
                Some(order.ord_id.as_str()),
            ]
            .into_iter()
            .flatten()
            .find(|value| !value.is_empty())
            .unwrap_or_default()
            .to_string();

            if !seen.insert(seen_key) {
                continue; // Reserved pending already reported
            }

            let inst = match self
                .resolve_report_instrument(order.inst_id, order.inst_type, false, active, scope)
                .await?
            {
                InstrumentResolution::Found(inst) => inst,
                InstrumentResolution::Skip => continue,
                InstrumentResolution::Incomplete => {
                    complete = false;
                    continue;
                }
            };

            let mut report = match parse_order_status_report(
                &order,
                account_id,
                inst.id(),
                inst.price_precision(),
                inst.size_precision(),
                ts_init,
            ) {
                Ok(report) => report,
                Err(e) if active => return Err(e),
                Err(e) => {
                    log::warn!("Failed to parse order status report: {e}");
                    complete = false;
                    continue;
                }
            };

            apply_post_only_rejection(&order, &mut report);
            reports.push(report);
        }

        Ok(RegularOrderReportSweep {
            reports,
            complete,
            regular_by_algo_id,
        })
    }

    /// Requests a regular order status report by client order identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the report cannot be parsed.
    pub async fn request_order_status_report(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        self.request_order_status_report_by_identifier(
            account_id,
            instrument_id,
            Some(client_order_id),
            None,
        )
        .await
    }

    pub(crate) async fn request_order_status_report_by_venue_order_id(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        venue_order_id: VenueOrderId,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        self.request_order_status_report_by_identifier(
            account_id,
            instrument_id,
            None,
            Some(venue_order_id),
        )
        .await
    }

    async fn request_order_status_report_by_identifier(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let instrument = self.instrument_from_cache(instrument_id.symbol.inner())?;
        let mut params_builder = GetOrderParamsBuilder::default();
        params_builder.inst_id(instrument_id.symbol.inner().to_string());

        match (client_order_id, venue_order_id) {
            (Some(client_order_id), None) => {
                params_builder.cl_ord_id(client_order_id.as_str().to_string());
            }
            (None, Some(venue_order_id)) => {
                params_builder.ord_id(venue_order_id.as_str().to_string());
            }
            _ => anyhow::bail!(
                "Exactly one of client_order_id or venue_order_id is required for an order detail request"
            ),
        }

        let params = params_builder
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build order detail params: {e}"))?;

        let orders = match self.inner.get_order(params).await {
            Ok(orders) => orders,
            Err(e) if e.is_order_not_found() => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        let order = match orders.as_slice() {
            [] => return Ok(None),
            [order] => order,
            _ => anyhow::bail!(
                "Order detail returned {} records for one identifier",
                orders.len(),
            ),
        };

        if order.inst_id.as_str() != instrument_id.symbol.inner() {
            anyhow::bail!(
                "Order detail instrument mismatch for {instrument_id}: returned {}",
                order.inst_id,
            );
        }

        if let Some(venue_order_id) = venue_order_id
            && order.ord_id.as_str() != venue_order_id.as_str()
        {
            anyhow::bail!(
                "Order detail venue order ID mismatch for {venue_order_id}: returned {}",
                order.ord_id,
            );
        }

        let ts_init = self.generate_ts_init();

        let mut report = parse_order_status_report(
            order,
            account_id,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            ts_init,
        )
        .map_err(|e| {
            if is_open_okx_order(order.state, false) {
                OKXActiveOrderReportError(e).into()
            } else {
                e
            }
        })?;

        apply_post_only_rejection(order, &mut report);

        Ok(Some(report))
    }

    /// Requests spread order status reports for the given parameters.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_spread_order_status_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        open_only: bool,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        Ok(self
            .request_spread_order_status_reports_scoped(
                account_id,
                instrument_id,
                start,
                end,
                open_only,
                limit,
                false,
                None,
                None,
            )
            .await?
            .reports)
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_spread_order_status_reports_scoped(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        open_only: bool,
        limit: Option<u32>,
        allow_history_failure: bool,
        scope: Option<ReportInstrumentScope<'_>>,
        max_history_pages: Option<u32>,
    ) -> anyhow::Result<ReportSweep<OrderStatusReport>> {
        let mut pending_builder = GetSpreadOrdersParamsBuilder::default();
        let mut history_builder = GetSpreadOrdersParamsBuilder::default();

        if let Some(instrument_id) = instrument_id.as_ref() {
            let sprd_id = instrument_id.symbol.inner().to_string();
            pending_builder.sprd_id(sprd_id.clone());
            history_builder.sprd_id(sprd_id);
        }

        if let Some(start) = start {
            history_builder.begin(start.as_millisecond().to_string());
        }

        if let Some(end) = end {
            history_builder.end(end.as_millisecond().to_string());
        }

        if let Some(limit) = spread_page_limit(limit) {
            pending_builder.limit(limit);
            history_builder.limit(limit);
        }

        let pending_base = pending_builder.build().map_err(|e| anyhow::anyhow!(e))?;
        let history_base = history_builder.build().map_err(|e| anyhow::anyhow!(e))?;

        let (pending, history) = if open_only {
            (
                self.paginate_spread_orders_pending(&pending_base, limit)
                    .await?,
                None,
            )
        } else {
            let (history, pending) = Box::pin(async {
                tokio::join!(
                    self.paginate_spread_orders_history(
                        &history_base,
                        limit,
                        reconciliation_history_page_limit(max_history_pages),
                    ),
                    self.paginate_spread_orders_pending(&pending_base, limit),
                )
            })
            .await;

            (pending?, Some(history))
        };

        anyhow::ensure!(
            pending.complete,
            "Pending spread orders did not establish complete coverage"
        );

        let (history, mut complete) = match history {
            Some(Ok(history)) => (history.items, history.complete),
            Some(Err(e)) if !allow_history_failure => return Err(e),
            Some(Err(e)) => {
                log::warn!("Failed to fetch spread order history: {e}");
                (Vec::new(), false)
            }
            None => (Vec::new(), true),
        };

        let capacity = pending.items.len() + history.len();
        let orders = pending
            .items
            .into_iter()
            .map(|order| (order, true))
            .chain(history.into_iter().map(|order| (order, false)));

        let start_ns = start.map(UnixNanos::from);
        let end_ns = end.map(UnixNanos::from);
        let ts_init = self.generate_ts_init();
        let mut reports = Vec::with_capacity(capacity);
        let mut seen: AHashSet<String> = AHashSet::new();

        for (order, from_pending_source) in orders {
            let active = is_open_okx_order(order.state, from_pending_source);
            let seen_key = if order.cl_ord_id.is_empty() {
                order.ord_id.as_str().to_string()
            } else {
                order.cl_ord_id.as_str().to_string()
            };

            if !seen.insert(seen_key) {
                continue;
            }

            // Open spread orders are authoritative regardless of age; only
            // closed history respects the report window.
            let ts_last = order
                .u_time
                .or(order.c_time)
                .map_or(ts_init, parse_millisecond_timestamp);

            if !active
                && (start_ns.is_some_and(|start| ts_last < start)
                    || end_ns.is_some_and(|end| ts_last > end))
            {
                continue;
            }

            let inst = match self
                .resolve_report_instrument(
                    order.sprd_id,
                    OKXInstrumentType::Any,
                    true,
                    active,
                    scope,
                )
                .await?
            {
                InstrumentResolution::Found(inst) => inst,
                InstrumentResolution::Skip => continue,
                InstrumentResolution::Incomplete => {
                    complete = false;
                    continue;
                }
            };

            let report = match parse_spread_order_status_report(
                &order,
                account_id,
                inst.id(),
                inst.price_precision(),
                inst.size_precision(),
                ts_init,
            ) {
                Ok(report) => report,
                Err(e) if active => return Err(e),
                Err(e) => {
                    log::warn!("Failed to parse spread order status report: {e}");
                    complete = false;
                    continue;
                }
            };

            reports.push(report);
        }

        Ok(ReportSweep { reports, complete })
    }

    async fn paginate_spread_orders_history(
        &self,
        base: &GetSpreadOrdersParams,
        limit: Option<u32>,
        max_pages: usize,
    ) -> anyhow::Result<PageSweep<OKXSpreadOrder>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut exhausted = true;

        for _ in 0..max_pages {
            let mut params = base.clone();
            params.end_id = cursor.take();

            let page = self
                .inner
                .get_spread_orders_history(params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            let page_len = page.len();
            cursor = page.last().map(|o| o.ord_id.to_string());
            all.extend(page);

            if page_len < OKX_PAGE_SIZE {
                exhausted = false;
                break;
            }

            if let Some(lim) = limit
                && all.len() >= lim as usize
            {
                exhausted = false;
                break;
            }
        }

        if exhausted && !all.is_empty() {
            log::warn!(
                "Spread order history pagination hit {max_pages} page cap, \
                 results may be truncated ({} records)",
                all.len()
            );
        }

        if let Some(lim) = limit {
            all.truncate(lim as usize);
        }

        Ok(PageSweep::from_pages(all, exhausted))
    }

    async fn paginate_spread_orders_pending(
        &self,
        base: &GetSpreadOrdersParams,
        limit: Option<u32>,
    ) -> anyhow::Result<PageSweep<OKXSpreadOrder>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut exhausted = true;

        for _ in 0..MAX_RECONCILIATION_PAGES {
            let mut params = base.clone();
            params.end_id = cursor.take();

            let page = self
                .inner
                .get_spread_orders_pending(params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            let page_len = page.len();
            cursor = page.last().map(|o| o.ord_id.to_string());
            all.extend(page);

            if page_len < OKX_PAGE_SIZE {
                exhausted = false;
                break;
            }

            if let Some(lim) = limit
                && all.len() >= lim as usize
            {
                exhausted = false;
                break;
            }
        }

        if exhausted && !all.is_empty() {
            log::warn!(
                "Pending spread orders pagination hit {MAX_RECONCILIATION_PAGES} page cap, \
                 results may be truncated ({} records)",
                all.len()
            );
        }

        if let Some(lim) = limit {
            all.truncate(lim as usize);
        }

        Ok(PageSweep::from_pages(all, exhausted))
    }

    // Paginates through order history using `ord_id` as the cursor
    async fn paginate_orders_history(
        &self,
        base: &GetOrderHistoryParams,
        limit: Option<u32>,
        max_pages: usize,
    ) -> anyhow::Result<PageSweep<OKXOrderHistory>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut exhausted = true;

        for _ in 0..max_pages {
            let mut params = base.clone();
            params.after = cursor.take();

            let page = self
                .inner
                .get_orders_history(params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            let page_len = page.len();
            cursor = page.last().map(|o| o.ord_id.to_string());
            all.extend(page);

            if page_len < OKX_PAGE_SIZE {
                exhausted = false;
                break;
            }

            if let Some(lim) = limit
                && all.len() >= lim as usize
            {
                exhausted = false;
                break;
            }
        }

        if exhausted && !all.is_empty() {
            log::warn!(
                "Order history pagination hit {max_pages} page cap, \
                 results may be truncated ({} records)",
                all.len()
            );
        }

        if let Some(lim) = limit {
            all.truncate(lim as usize);
        }

        Ok(PageSweep::from_pages(all, exhausted))
    }

    // Paginates through pending orders using `ord_id` as the cursor
    async fn paginate_orders_pending(
        &self,
        base: &GetOrderListParams,
        limit: Option<u32>,
    ) -> anyhow::Result<PageSweep<OKXOrderHistory>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut exhausted = true;

        for _ in 0..MAX_RECONCILIATION_PAGES {
            let mut params = base.clone();
            params.after = cursor.take();

            let page = self
                .inner
                .get_orders_pending(params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            let page_len = page.len();
            cursor = page.last().map(|o| o.ord_id.to_string());
            all.extend(page);

            if page_len < OKX_PAGE_SIZE {
                exhausted = false;
                break;
            }

            if let Some(lim) = limit
                && all.len() >= lim as usize
            {
                exhausted = false;
                break;
            }
        }

        if exhausted && !all.is_empty() {
            log::warn!(
                "Pending orders pagination hit {MAX_RECONCILIATION_PAGES} page cap, \
                 results may be truncated ({} records)",
                all.len()
            );
        }

        if let Some(lim) = limit {
            all.truncate(lim as usize);
        }

        Ok(PageSweep::from_pages(all, exhausted))
    }

    // Paginates through transaction details (fills) using `bill_id` as the cursor
    async fn paginate_fills(
        &self,
        base: &GetTransactionDetailsParams,
        limit: Option<u32>,
        history: FillHistory,
        max_pages: usize,
    ) -> anyhow::Result<PageSweep<OKXTransactionDetailWithFillTime>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut exhausted = true;

        for _ in 0..max_pages {
            let mut params = base.clone();
            params.after = cursor.take();
            let page: Vec<OKXTransactionDetailWithFillTime> =
                self.inner.get_transaction_details(&params, history).await?;

            let page_len = page.len();
            cursor = page.last().map(|row| row.detail.bill_id.to_string());
            all.extend(page);

            if page_len < OKX_PAGE_SIZE {
                exhausted = false;
                break;
            }

            if let Some(lim) = limit
                && all.len() >= lim as usize
            {
                exhausted = false;
                break;
            }
        }

        if exhausted && !all.is_empty() {
            log::warn!(
                "Fill pagination hit {max_pages} page cap, \
                 results may be truncated ({} records)",
                all.len()
            );
        }

        if let Some(lim) = limit {
            all.truncate(lim as usize);
        }

        Ok(PageSweep::from_pages(all, exhausted))
    }

    // Paginates through pending algo orders using `algo_id` as the cursor
    async fn paginate_algo_pending(
        &self,
        base: &GetAlgoOrdersParams,
        limit: Option<usize>,
        require_complete_active_coverage: bool,
    ) -> anyhow::Result<PageSweep<OKXOrderAlgo>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut exhausted = true;

        for _ in 0..MAX_RECONCILIATION_PAGES {
            let mut params = base.clone();
            params.after = cursor.take();

            let page = match self.inner.get_order_algo_pending(params).await {
                Ok(result) => result,
                Err(OKXHttpError::UnexpectedStatus { status, .. })
                    if status == StatusCode::NOT_FOUND && !require_complete_active_coverage =>
                {
                    exhausted = false;
                    break;
                }
                Err(e) => return Err(e.into()),
            };

            let page_len = page.len();
            cursor = page.last().map(|o| o.algo_id.clone());
            all.extend(page);

            if page_len < OKX_PAGE_SIZE {
                exhausted = false;
                break;
            }

            if let Some(lim) = limit
                && all.len() >= lim
            {
                exhausted = false;
                break;
            }
        }

        if exhausted && !all.is_empty() {
            log::warn!(
                "Algo pending pagination hit {MAX_RECONCILIATION_PAGES} page cap, \
                 results may be truncated ({} records)",
                all.len()
            );
        }

        Ok(PageSweep::from_pages(all, exhausted))
    }

    // Paginates through historical algo orders using `algo_id` as the cursor
    async fn paginate_algo_history(
        &self,
        base: &GetAlgoOrdersParams,
        limit: Option<usize>,
        require_complete_active_coverage: bool,
        max_pages: usize,
    ) -> anyhow::Result<PageSweep<OKXOrderAlgo>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut exhausted = true;

        for _ in 0..max_pages {
            let mut params = base.clone();
            params.after = cursor.take();

            let page = match self.inner.get_order_algo_history(params).await {
                Ok(result) => result,
                Err(OKXHttpError::UnexpectedStatus { status, .. })
                    if status == StatusCode::NOT_FOUND && !require_complete_active_coverage =>
                {
                    exhausted = false;
                    break;
                }
                Err(e) => return Err(e.into()),
            };

            let page_len = page.len();
            cursor = page.last().map(|o| o.algo_id.clone());
            all.extend(page);

            if page_len < OKX_PAGE_SIZE {
                exhausted = false;
                break;
            }

            if let Some(lim) = limit
                && all.len() >= lim
            {
                exhausted = false;
                break;
            }
        }

        if exhausted && !all.is_empty() {
            log::warn!(
                "Algo history pagination hit {max_pages} page cap, \
                 results may be truncated ({} records)",
                all.len()
            );
        }

        Ok(PageSweep::from_pages(all, exhausted))
    }

    /// Requests fill reports (transaction details) for the given parameters.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-trade-get-transaction-details-last-3-days>.
    pub async fn request_fill_reports(
        &self,
        account_id: AccountId,
        instrument_type: Option<OKXInstrumentType>,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<FillReport>> {
        Ok(self
            .request_fill_reports_scoped(
                account_id,
                instrument_type,
                instrument_id,
                start,
                end,
                limit,
                FillHistory::Recent,
                None,
                None,
            )
            .await?
            .reports)
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_fill_reports_scoped(
        &self,
        account_id: AccountId,
        instrument_type: Option<OKXInstrumentType>,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
        history: FillHistory,
        scope: Option<ReportInstrumentScope<'_>>,
        max_history_pages: Option<u32>,
    ) -> anyhow::Result<ReportSweep<FillReport>> {
        if instrument_id.as_ref().is_some_and(|id| self.is_spread(*id))
            || (instrument_id.is_none() && instrument_type.is_none())
        {
            return self
                .request_spread_fill_reports_scoped(
                    account_id,
                    instrument_id,
                    start,
                    end,
                    limit,
                    scope,
                    max_history_pages,
                )
                .await;
        }

        let mut params = GetTransactionDetailsParamsBuilder::default();

        let instrument_type = if let Some(instrument_type) = instrument_type {
            instrument_type
        } else {
            let instrument_id = instrument_id.ok_or_else(|| {
                anyhow::anyhow!("Instrument ID required if `instrument_type` not provided")
            })?;

            let instrument = self.resolve_instrument(instrument_id).await?;
            okx_instrument_type(&instrument)?
        };

        params.inst_type(instrument_type);

        if let Some(instrument_id) = instrument_id {
            let instrument = self.resolve_instrument(instrument_id).await?;
            let instrument_type = okx_instrument_type(&instrument)?;
            params.inst_type(instrument_type);
            params.inst_id(instrument_id.symbol.inner().to_string());
        }

        if let Some(start) = start {
            params.begin(start.as_millisecond().to_string());
        }

        if let Some(end) = end {
            params.end(end.as_millisecond().to_string());
        }

        let params = params.build().map_err(|e| anyhow::anyhow!(e))?;

        let sweep = self
            .paginate_fills(
                &params,
                limit,
                history,
                reconciliation_history_page_limit(max_history_pages),
            )
            .await?;
        self.parse_fill_reports(account_id, sweep, start, end, scope)
            .await
    }

    async fn parse_fill_reports(
        &self,
        account_id: AccountId,
        sweep: PageSweep<OKXTransactionDetailWithFillTime>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        scope: Option<ReportInstrumentScope<'_>>,
    ) -> anyhow::Result<ReportSweep<FillReport>> {
        let mut complete = sweep.complete;

        // Prepare time range filter
        let start_ns = start.map(UnixNanos::from);
        let end_ns = end.map(UnixNanos::from);

        let ts_init = self.generate_ts_init();
        let mut reports = Vec::with_capacity(sweep.items.len());

        for OKXTransactionDetailWithFillTime { detail, fill_time } in sweep.items {
            // Skip fills with zero or negative quantity (cancelled orders, etc)
            if detail.fill_sz.is_empty() {
                continue;
            }

            if !fill_quantity_is_positive(&detail.fill_sz).with_context(|| {
                format!(
                    "failed to parse fill quantity for instrument {}",
                    detail.inst_id
                )
            })? {
                continue;
            }

            // OKX applies begin and end to the record generation time
            if report_ts_outside_window(detail.ts, start_ns, end_ns) {
                continue;
            }

            let resolution = self
                .resolve_report_instrument(detail.inst_id, detail.inst_type, false, false, scope)
                .await?;

            if detail.ord_id.is_empty() && !matches!(resolution, InstrumentResolution::Skip) {
                log::warn!(
                    "Skipping fill without an order ID: instrument={}, trade_id={}",
                    detail.inst_id,
                    detail.trade_id,
                );
                complete = false;
                continue;
            }

            let inst = match resolution {
                InstrumentResolution::Found(inst) => inst,
                InstrumentResolution::Skip => continue,
                InstrumentResolution::Incomplete => {
                    complete = false;
                    continue;
                }
            };

            let mut report = parse_fill_report(
                &detail,
                account_id,
                inst.id(),
                inst.price_precision(),
                inst.size_precision(),
                ts_init,
            )
            .with_context(|| {
                format!(
                    "failed to parse fill report for instrument {}",
                    detail.inst_id
                )
            })?;

            if let Some(fill_time) = fill_time {
                report.ts_event = fill_time
                    .checked_mul(NANOSECONDS_IN_MILLISECOND)
                    .context("fill time exceeds Unix nanoseconds range")?
                    .into();
            }

            reports.push(report);
        }

        Ok(ReportSweep { reports, complete })
    }

    /// Requests spread fill reports for the given parameters.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_spread_fill_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<FillReport>> {
        Ok(self
            .request_spread_fill_reports_scoped(
                account_id,
                instrument_id,
                start,
                end,
                limit,
                None,
                None,
            )
            .await?
            .reports)
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_spread_fill_reports_scoped(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
        scope: Option<ReportInstrumentScope<'_>>,
        max_history_pages: Option<u32>,
    ) -> anyhow::Result<ReportSweep<FillReport>> {
        let mut builder = GetSpreadTradesParamsBuilder::default();

        if let Some(instrument_id) = instrument_id {
            self.resolve_instrument(instrument_id).await?;
            builder.sprd_id(instrument_id.symbol.inner().to_string());
        }

        if let Some(start) = start {
            builder.begin(start.as_millisecond().to_string());
        }

        if let Some(end) = end {
            builder.end(end.as_millisecond().to_string());
        }

        if let Some(limit) = spread_page_limit(limit) {
            builder.limit(limit);
        }

        let params = builder.build().map_err(|e| anyhow::anyhow!(e))?;
        let sweep = self
            .paginate_spread_fills(
                &params,
                limit,
                reconciliation_history_page_limit(max_history_pages),
            )
            .await?;
        let mut complete = sweep.complete;

        let start_ns = start.map(UnixNanos::from);
        let end_ns = end.map(UnixNanos::from);
        let ts_init = self.generate_ts_init();
        let mut reports = Vec::with_capacity(sweep.items.len());

        for detail in sweep.items {
            if detail.state == OKXSpreadTradeState::Rejected || detail.fill_sz.is_empty() {
                continue;
            }

            if !fill_quantity_is_positive(&detail.fill_sz).with_context(|| {
                format!(
                    "failed to parse spread fill quantity for instrument {}",
                    detail.sprd_id
                )
            })? {
                continue;
            }

            if report_ts_outside_window(detail.ts, start_ns, end_ns) {
                continue;
            }

            let inst = match self
                .resolve_report_instrument(
                    detail.sprd_id,
                    OKXInstrumentType::Any,
                    true,
                    false,
                    scope,
                )
                .await?
            {
                InstrumentResolution::Found(inst) => inst,
                InstrumentResolution::Skip => continue,
                InstrumentResolution::Incomplete => {
                    complete = false;
                    continue;
                }
            };

            let report = parse_spread_fill_report(
                &detail,
                account_id,
                inst.id(),
                inst.price_precision(),
                inst.size_precision(),
                ts_init,
            )
            .with_context(|| {
                format!(
                    "failed to parse spread fill report for instrument {}",
                    detail.sprd_id
                )
            })?;

            reports.push(report);
        }

        Ok(ReportSweep { reports, complete })
    }

    async fn paginate_spread_fills(
        &self,
        base: &GetSpreadTradesParams,
        limit: Option<u32>,
        max_pages: usize,
    ) -> anyhow::Result<PageSweep<OKXSpreadTrade>> {
        let mut all = Vec::new();
        let mut cursor: Option<String> = None;
        let mut exhausted = true;

        for _ in 0..max_pages {
            let mut params = base.clone();
            params.end_id = cursor.take();

            let page = self
                .inner
                .get_spread_trades(params)
                .await
                .map_err(|e| anyhow::anyhow!(e))?;

            let page_len = page.len();
            cursor = page.last().map(|o| o.trade_id.to_string());
            all.extend(page);

            if page_len < OKX_PAGE_SIZE {
                exhausted = false;
                break;
            }

            if let Some(lim) = limit
                && all.len() >= lim as usize
            {
                exhausted = false;
                break;
            }
        }

        if exhausted && !all.is_empty() {
            log::warn!(
                "Spread fill pagination hit {max_pages} page cap, \
                 results may be truncated ({} records)",
                all.len()
            );
        }

        if let Some(lim) = limit {
            all.truncate(lim as usize);
        }

        Ok(PageSweep::from_pages(all, exhausted))
    }

    /// Requests current position status reports for the given parameters.
    ///
    /// # Position Modes
    ///
    /// OKX supports two position modes, which affects how position data is returned:
    ///
    /// ## Net Mode (One-way)
    /// - `posSide` field will be `"net"`
    /// - `pos` field uses **signed quantities**:
    ///   - Positive value = Long position
    ///   - Negative value = Short position
    ///   - Zero = Flat/no position
    ///
    /// ## Long/Short Mode (Hedge/Dual-side)
    /// - `posSide` field will be `"long"` or `"short"`
    /// - `pos` field is **always positive** (use `posSide` to determine actual side)
    /// - Allows holding simultaneous long and short positions on the same instrument
    /// - Position IDs are suffixed with `-LONG` or `-SHORT` for uniqueness
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, a position cannot be parsed, or multiple
    /// nonzero positions map to the same hedge leg.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-positions>
    pub async fn request_position_status_reports(
        &self,
        account_id: AccountId,
        instrument_type: Option<OKXInstrumentType>,
        instrument_id: Option<InstrumentId>,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        Ok(self
            .request_position_status_reports_scoped(
                account_id,
                instrument_type,
                instrument_id,
                None,
            )
            .await?
            .reports)
    }

    pub(crate) async fn request_position_status_reports_scoped(
        &self,
        account_id: AccountId,
        instrument_type: Option<OKXInstrumentType>,
        instrument_id: Option<InstrumentId>,
        scope: Option<ReportInstrumentScope<'_>>,
    ) -> anyhow::Result<ReportSweep<PositionStatusReport>> {
        let mut params = GetPositionsParamsBuilder::default();

        let instrument_type = if let Some(instrument_type) = instrument_type {
            instrument_type
        } else {
            let instrument_id = instrument_id.ok_or_else(|| {
                anyhow::anyhow!("Instrument ID required if `instrument_type` not provided")
            })?;

            let instrument = self.resolve_instrument(instrument_id).await?;

            okx_instrument_type(&instrument)?
        };

        params.inst_type(instrument_type);

        instrument_id
            .as_ref()
            .map(|i| params.inst_id(i.symbol.inner()));

        let params = params.build().map_err(|e| anyhow::anyhow!(e))?;

        let resp = self
            .inner
            .get_positions(params)
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        let ts_init = self.generate_ts_init();
        let mut reports: Vec<PositionStatusReport> = Vec::with_capacity(resp.len());
        let mut position_ids = AHashMap::new();

        for position in resp {
            let inst = match self
                .resolve_report_instrument(position.inst_id, position.inst_type, false, true, scope)
                .await?
            {
                InstrumentResolution::Found(inst) => inst,
                InstrumentResolution::Skip => continue,
                InstrumentResolution::Incomplete => {
                    anyhow::bail!(
                        "Instrument {} missing from cache for position report",
                        position.inst_id
                    );
                }
            };

            if let Some(scope) = scope {
                scope.validate_position_margin(&position)?;
            }

            let report = parse_position_status_report(
                &position,
                account_id,
                inst.id(),
                inst.size_precision(),
                ts_init,
            )
            .with_context(|| {
                format!(
                    "failed to parse position status report for instrument {}",
                    position.inst_id
                )
            })?;

            if let Some(position_id) = report.venue_position_id {
                if let Some(index) = position_ids.get(&position_id).copied() {
                    if report.quantity.is_zero() {
                        continue;
                    }

                    let existing: &mut PositionStatusReport = &mut reports[index];
                    if existing.quantity.is_zero() {
                        *existing = report;
                        continue;
                    }

                    anyhow::bail!(
                        "Multiple OKX positions map to {position_id}; mixed margin modes are not supported"
                    );
                }

                position_ids.insert(position_id, reports.len());
            }

            reports.push(report);
        }

        Ok(ReportSweep {
            reports,
            complete: true,
        })
    }

    /// Requests spot position status reports derived from net wallet balances.
    ///
    /// Reports the signed base currency `cashBal` of each cached spot pair quoted in
    /// `quote_currency`, as `LONG` or `SHORT` according to its sign. A balance that rounds to
    /// zero is omitted from bulk requests and reported `FLAT` for a targeted request. A pair
    /// quoted in another currency gets no report.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails, the response contains no account, `cashBal` or `liab`
    /// cannot be parsed exactly, the balance sum overflows or loses precision, or the quantity
    /// cannot be represented.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-get-balance>
    pub async fn request_spot_position_reports(
        &self,
        account_id: AccountId,
        instrument_id: Option<InstrumentId>,
        quote_currency: Ustr,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let covered: Vec<(InstrumentId, Ustr, u8)> = {
            let cache = self.instruments_cache.load();
            let instruments: Vec<&InstrumentAny> = match instrument_id {
                Some(instrument_id) => cache
                    .get(&instrument_id.symbol.inner())
                    .into_iter()
                    .collect(),
                None => cache.values().collect(),
            };

            instruments
                .into_iter()
                .filter_map(|instrument| {
                    let base_currency = spot_position_base_currency(instrument, quote_currency)?;
                    Some((
                        instrument.id(),
                        base_currency.code,
                        instrument.size_precision(),
                    ))
                })
                .collect()
        };

        if covered.is_empty() {
            return Ok(Vec::new());
        }

        let accounts = self
            .inner
            .get_balance()
            .await
            .map_err(|e| anyhow::anyhow!(e))?;
        anyhow::ensure!(
            !accounts.is_empty(),
            "OKX balance response contained no account"
        );

        let ts_init = self.generate_ts_init();
        let mut reports = Vec::new();

        for (covered_id, base_code, size_precision) in covered {
            let (position_side, quantity) =
                parse_spot_position_quantity(&accounts, base_code, size_precision)?;

            if quantity.is_zero() && instrument_id.is_none() {
                continue;
            }

            reports.push(PositionStatusReport::new(
                account_id,
                covered_id,
                position_side,
                quantity,
                ts_init,
                ts_init,
                None,
                None,
                None,
            ));
        }

        Ok(reports)
    }

    /// Places a regular order via HTTP.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-place-order>
    pub async fn place_order(
        &self,
        request: OKXPlaceOrderRequest,
    ) -> Result<OKXPlaceOrderResponse, OKXHttpError> {
        let request = OKXPlaceOrderRequest {
            tag: Some(OKX_NAUTILUS_BROKER_ID.to_string()),
            ..request
        };

        let body = serde_json::to_vec(&request)?;

        let resp: Vec<OKXPlaceOrderResponse> = self
            .inner
            .send_request::<_, ()>(Method::POST, "/api/v5/trade/order", None, Some(body), true)
            .await?;

        resp.into_iter().next().ok_or(OKXHttpError::EmptyResponse)
    }

    /// Places multiple regular orders via HTTP.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn place_orders(
        &self,
        requests: Vec<OKXPlaceOrderRequest>,
    ) -> Result<Vec<OKXPlaceOrderResponse>, OKXHttpError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let requests: Vec<_> = requests
            .into_iter()
            .map(|request| OKXPlaceOrderRequest {
                tag: Some(OKX_NAUTILUS_BROKER_ID.to_string()),
                ..request
            })
            .collect();

        let body = serde_json::to_vec(&requests)?;
        self.inner
            .send_request::<_, ()>(
                Method::POST,
                "/api/v5/trade/batch-orders",
                None,
                Some(body),
                true,
            )
            .await
    }

    /// Amends a regular order via HTTP.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn amend_order(
        &self,
        request: OKXAmendOrderRequest,
    ) -> Result<OKXPlaceOrderResponse, OKXHttpError> {
        let body = serde_json::to_vec(&request)?;
        let resp: Vec<OKXPlaceOrderResponse> = self
            .inner
            .send_request::<_, ()>(
                Method::POST,
                "/api/v5/trade/amend-order",
                None,
                Some(body),
                true,
            )
            .await?;

        resp.into_iter().next().ok_or(OKXHttpError::EmptyResponse)
    }

    /// Amends multiple regular orders via HTTP.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn amend_orders(
        &self,
        requests: Vec<OKXAmendOrderRequest>,
    ) -> Result<Vec<OKXPlaceOrderResponse>, OKXHttpError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let body = serde_json::to_vec(&requests)?;
        self.inner
            .send_request::<_, ()>(
                Method::POST,
                "/api/v5/trade/amend-batch-orders",
                None,
                Some(body),
                true,
            )
            .await
    }

    /// Places a spread order via HTTP.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn place_spread_order(
        &self,
        request: OKXPlaceSpreadOrderRequest,
    ) -> Result<OKXPlaceOrderResponse, OKXHttpError> {
        let resp = self.inner.place_spread_order(request).await?;
        let item = resp.into_iter().next().ok_or(OKXHttpError::EmptyResponse)?;
        if let Some(ref code) = item.s_code
            && code != OKX_SUCCESS_CODE
        {
            let msg = item.s_msg.clone().unwrap_or_default();
            return Err(OKXHttpError::from_venue_response(code.clone(), msg, None));
        }

        Ok(item)
    }

    /// Cancels a spread order via HTTP.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn cancel_spread_order(
        &self,
        request: OKXCancelSpreadOrderRequest,
    ) -> Result<OKXCancelOrderResponse, OKXHttpError> {
        let resp = self.inner.cancel_spread_order(request).await?;
        let item = resp.into_iter().next().ok_or(OKXHttpError::EmptyResponse)?;
        if let Some(ref code) = item.s_code
            && code != OKX_SUCCESS_CODE
        {
            let msg = item.s_msg.clone().unwrap_or_default();
            return Err(OKXHttpError::from_venue_response(code.clone(), msg, None));
        }

        Ok(item)
    }

    /// Cancels all orders for a spread via HTTP.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn cancel_all_spread_orders(
        &self,
        spread_id: InstrumentId,
    ) -> Result<Vec<OKXCancelOrderResponse>, OKXHttpError> {
        let request = OKXCancelAllSpreadOrdersRequest {
            sprd_id: spread_id.symbol.as_str().to_string(),
        };

        self.inner.cancel_all_spread_orders(request).await
    }

    /// Cancels an order via HTTP, routing spread instruments to the spread endpoint.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or if no order identifier is supplied.
    pub async fn cancel_order(
        &self,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> Result<OKXCancelOrderResponse, OKXHttpError> {
        if client_order_id.is_none() && venue_order_id.is_none() {
            return Err(OKXHttpError::ValidationError(
                "Either `client_order_id` or `venue_order_id` is required".to_string(),
            ));
        }

        let ord_id = venue_order_id.as_ref().map(ToString::to_string);

        let cl_ord_id = if venue_order_id.is_none() {
            client_order_id.as_ref().map(|id| id.as_str().to_string())
        } else {
            None
        };

        if self.is_spread(instrument_id) {
            return self
                .cancel_spread_order(OKXCancelSpreadOrderRequest { ord_id, cl_ord_id })
                .await;
        }

        let request = OKXCancelOrderRequest {
            inst_id: instrument_id.symbol.as_str().to_string(),
            inst_id_code: None,
            ord_id,
            cl_ord_id,
        };

        let mut resp = self.cancel_orders(vec![request]).await?;
        let item = resp.pop().ok_or(OKXHttpError::EmptyResponse)?;
        if let Some(ref code) = item.s_code
            && code != OKX_SUCCESS_CODE
        {
            let msg = item.s_msg.clone().unwrap_or_default();
            return Err(OKXHttpError::from_venue_response(code.clone(), msg, None));
        }

        Ok(item)
    }

    /// Submits HTTP cancellation requests for pending regular or spread orders on an instrument.
    ///
    /// Routes spread instruments to [`Self::cancel_all_spread_orders`]. For other
    /// instruments, looks up the cached instrument and reads its pending regular orders
    /// in one paginated pass before sending sequential batches of up to 20.
    /// After each full group of 300 orders, waits two seconds from the last acknowledgment
    /// before sending the next batch.
    ///
    /// Returns per-order responses in batch response order, including rejected items
    /// from partially successful batches. Check each `s_code` for its request outcome
    /// and query order state to confirm cancellation.
    ///
    /// # Errors
    ///
    /// Returns an error if instrument validation or a request fails.
    ///
    /// Stops at the first request error and discards accumulated responses. Any batch
    /// already attempted, including the batch that returned the error, may have reached OKX.
    pub async fn cancel_all_orders(
        &self,
        instrument_id: InstrumentId,
    ) -> Result<Vec<OKXCancelOrderResponse>, OKXHttpError> {
        if self.is_spread(instrument_id) {
            return self.cancel_all_spread_orders(instrument_id).await;
        }

        let instrument = self
            .instrument_from_cache(instrument_id.symbol.inner())
            .map_err(|e| OKXHttpError::ValidationError(e.to_string()))?;
        let instrument_type = okx_instrument_type(&instrument)
            .map_err(|e| OKXHttpError::ValidationError(e.to_string()))?;

        let mut pending_base = GetOrderListParamsBuilder::default();
        pending_base.inst_type(instrument_type);
        pending_base.inst_id(instrument_id.symbol.inner().to_string());
        let pending_base = pending_base
            .build()
            .map_err(|e| OKXHttpError::ValidationError(e.to_string()))?;

        let pending = self
            .paginate_orders_pending(&pending_base, None)
            .await
            .map_err(|e| OKXHttpError::ValidationError(e.to_string()))?;

        let mut responses = Vec::with_capacity(pending.items.len());

        for (index, chunk) in pending.items.chunks(OKX_HTTP_CANCEL_BATCH_SIZE).enumerate() {
            if index > 0 && index.is_multiple_of(OKX_HTTP_CANCEL_BATCHES_PER_WINDOW) {
                tokio::select! {
                    biased;
                    () = self.cancellation_token().cancelled() => {}
                    () = time::sleep(OKX_HTTP_CANCEL_WINDOW) => {}
                }
            }

            let requests = chunk
                .iter()
                .map(|order| {
                    let has_venue_order_id = !order.ord_id.is_empty();

                    OKXCancelOrderRequest {
                        inst_id: order.inst_id.to_string(),
                        inst_id_code: None,
                        ord_id: has_venue_order_id.then(|| order.ord_id.to_string()),
                        cl_ord_id: (!has_venue_order_id && !order.cl_ord_id.is_empty())
                            .then(|| order.cl_ord_id.to_string()),
                    }
                })
                .collect();

            responses.extend(self.cancel_orders(requests).await?);
        }

        Ok(responses)
    }

    /// Cancels multiple regular orders via HTTP in a single request.
    ///
    /// Items with non-zero `sCode` are logged as warnings but do not
    /// fail the entire batch.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-trade-post-cancel-multiple-orders>
    pub async fn cancel_orders(
        &self,
        requests: Vec<OKXCancelOrderRequest>,
    ) -> Result<Vec<OKXCancelOrderResponse>, OKXHttpError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let body = serde_json::to_vec(&requests)?;

        let resp: Vec<OKXCancelOrderResponse> = self
            .inner
            .send_request::<_, ()>(
                Method::POST,
                "/api/v5/trade/cancel-batch-orders",
                None,
                Some(body),
                true,
            )
            .await?;

        for item in &resp {
            if let Some(ref code) = item.s_code
                && code != OKX_SUCCESS_CODE
            {
                let msg = item.s_msg.as_deref().unwrap_or("");
                log::warn!(
                    "Order cancel rejected: ord_id={} sCode={code} sMsg={msg}",
                    item.ord_id
                );
            }
        }

        Ok(resp)
    }

    /// Places an algo order via HTTP in a single attempt.
    ///
    /// OKX can accept the order despite a missing or invalid response or an unknown-outcome
    /// code such as `50004` or `51149`. If the request includes `algo_cl_ord_id`,
    /// [`Self::request_algo_order_status_report`] can look up the order before a retry.
    /// An inconclusive lookup leaves the outcome unknown.
    ///
    /// # Errors
    ///
    /// Returns an error if the request does not yield a valid success acknowledgment.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-post-place-algo-order>
    pub async fn place_algo_order(
        &self,
        request: OKXPlaceAlgoOrderRequest,
    ) -> Result<OKXPlaceAlgoOrderResponse, OKXHttpError> {
        let request = OKXPlaceAlgoOrderRequest {
            tag: Some(OKX_NAUTILUS_BROKER_ID.to_string()),
            ..request
        };

        let body = serde_json::to_vec(&request)?;

        self.inner
            .send_request_decoded::<_, ()>(
                Method::POST,
                "/api/v5/trade/order-algo",
                None,
                Some(body),
                true,
                |response, retry_after| {
                    decode_algo_order_ack(response, retry_after, request.algo_cl_ord_id.as_deref())
                },
            )
            .await
    }

    /// Cancels an algo order via HTTP.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-post-cancel-algo-order>
    pub async fn cancel_algo_order(
        &self,
        request: OKXCancelAlgoOrderRequest,
    ) -> Result<OKXCancelAlgoOrderResponse, OKXHttpError> {
        // OKX expects an array for cancel-algos endpoint
        // Serialize once to bytes to keep signing and sending identical
        let body = serde_json::to_vec(&[request])?;

        let resp: Vec<OKXCancelAlgoOrderResponse> = self
            .inner
            .send_request::<_, ()>(
                Method::POST,
                "/api/v5/trade/cancel-algos",
                None,
                Some(body),
                true,
            )
            .await?;

        let item = resp.into_iter().next().ok_or(OKXHttpError::EmptyResponse)?;
        if let Some(ref code) = item.s_code
            && code != "0"
        {
            let msg = item.s_msg.clone().unwrap_or_default();
            return Err(OKXHttpError::from_venue_response(code.clone(), msg, None));
        }

        Ok(item)
    }

    /// Cancels multiple algo orders via HTTP in a single request.
    ///
    /// Items with non-zero `sCode` are logged at debug level but do not
    /// fail the entire batch.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-post-cancel-algo-order>
    pub async fn cancel_algo_orders(
        &self,
        requests: Vec<OKXCancelAlgoOrderRequest>,
    ) -> Result<Vec<OKXCancelAlgoOrderResponse>, OKXHttpError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let body = serde_json::to_vec(&requests)?;

        let resp: Vec<OKXCancelAlgoOrderResponse> = self
            .inner
            .send_request::<_, ()>(
                Method::POST,
                "/api/v5/trade/cancel-algos",
                None,
                Some(body),
                true,
            )
            .await?;

        for item in &resp {
            if let Some(ref code) = item.s_code
                && code != "0"
            {
                let msg = item.s_msg.as_deref().unwrap_or("");
                log::debug!(
                    "Algo cancel rejected: algo_id={} sCode={code} sMsg={msg}",
                    item.algo_id
                );
            }
        }

        Ok(resp)
    }

    /// Cancels advance algo orders (trailing stop, iceberg, TWAP) via HTTP.
    ///
    /// These order types cannot use the standard `cancel-algos` endpoint.
    /// Items with non-zero `sCode` are logged at debug level.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-post-cancel-advance-algo-order>
    pub async fn cancel_advance_algo_orders(
        &self,
        requests: Vec<OKXCancelAlgoOrderRequest>,
    ) -> Result<Vec<OKXCancelAlgoOrderResponse>, OKXHttpError> {
        if requests.is_empty() {
            return Ok(Vec::new());
        }

        let body = serde_json::to_vec(&requests)?;

        let resp: Vec<OKXCancelAlgoOrderResponse> = self
            .inner
            .send_request::<_, ()>(
                Method::POST,
                "/api/v5/trade/cancel-advance-algos",
                None,
                Some(body),
                true,
            )
            .await?;

        for item in &resp {
            if let Some(ref code) = item.s_code
                && code != "0"
            {
                let msg = item.s_msg.as_deref().unwrap_or("");
                log::debug!(
                    "Advance algo cancel rejected: algo_id={} sCode={code} sMsg={msg}",
                    item.algo_id
                );
            }
        }

        Ok(resp)
    }

    /// Amends an algo order via HTTP.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    ///
    /// # References
    ///
    /// <https://www.okx.com/docs-v5/en/#order-book-trading-algo-trading-post-amend-algo-order>
    pub async fn amend_algo_order(
        &self,
        request: OKXAmendAlgoOrderRequest,
    ) -> Result<OKXAmendAlgoOrderResponse, OKXHttpError> {
        let body = serde_json::to_vec(&request)?;

        let resp: Vec<OKXAmendAlgoOrderResponse> = self
            .inner
            .send_request::<_, ()>(
                Method::POST,
                "/api/v5/trade/amend-algos",
                None,
                Some(body),
                true,
            )
            .await?;

        resp.into_iter().next().ok_or(OKXHttpError::EmptyResponse)
    }

    /// Amends an algo order using domain types.
    ///
    /// This is a convenience method that accepts Nautilus domain types
    /// and builds the appropriate OKX request structure internally.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn amend_algo_order_with_domain_types(
        &self,
        instrument_id: InstrumentId,
        algo_id: String,
        new_trigger_price: Option<Price>,
        new_sl_trigger_price: Option<Price>,
        new_limit_price: Option<Price>,
        new_quantity: Option<Quantity>,
        new_callback_ratio: Option<String>,
        new_callback_spread: Option<String>,
        new_activation_price: Option<Price>,
        new_tp_trigger_price: Option<Price>,
        new_tp_order_price: Option<String>,
        new_tp_trigger_px_type: Option<String>,
        new_sl_order_price: Option<String>,
        new_sl_trigger_px_type: Option<String>,
    ) -> Result<OKXAmendAlgoOrderResponse, OKXHttpError> {
        let request = OKXAmendAlgoOrderRequest {
            inst_id: instrument_id.symbol.as_str().to_string(),
            algo_id,
            algo_cl_ord_id: None,
            new_sz: new_quantity.map(|q| q.to_string()),
            new_trigger_px: new_trigger_price.map(|p| p.to_string()),
            new_trigger_px_type: None,
            new_tp_trigger_px: new_tp_trigger_price.map(|p| p.to_string()),
            new_tp_ord_px: new_tp_order_price,
            new_tp_trigger_px_type,
            new_sl_trigger_px: new_sl_trigger_price.map(|p| p.to_string()),
            new_sl_ord_px: new_sl_order_price,
            new_sl_trigger_px_type,
            new_order_px: new_limit_price.map(|p| p.to_string()),
            new_callback_ratio,
            new_callback_spread,
            new_active_px: new_activation_price.map(|p| p.to_string()),
            adv_chase_params: Vec::new(),
        };

        self.amend_algo_order(request).await
    }

    /// Places an algo order using domain types.
    ///
    /// This is a convenience method that accepts Nautilus domain types
    /// and builds the appropriate OKX request structure internally.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn place_order_with_domain_types(
        &self,
        instrument_id: InstrumentId,
        td_mode: OKXTradeMode,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        time_in_force: Option<TimeInForce>,
        price: Option<Price>,
        post_only: Option<bool>,
        reduce_only: Option<bool>,
        quote_quantity: Option<bool>,
        position_side: Option<PositionSide>,
        attach_algo_ords: Option<Vec<OKXAttachAlgoOrdRequest>>,
        px_usd: Option<String>,
        px_vol: Option<String>,
        outcome: Option<String>,
        slippage_pct: Option<String>,
        rpi: Option<bool>,
        rpi_taker_access: Option<bool>,
        rpi_px_round: Option<bool>,
    ) -> Result<OKXPlaceOrderResponse, OKXHttpError> {
        let rpi = rpi.unwrap_or(false);

        if self.is_spread(instrument_id) {
            if reduce_only.unwrap_or(false)
                || quote_quantity.unwrap_or(false)
                || attach_algo_ords
                    .as_ref()
                    .is_some_and(|orders| !orders.is_empty())
                || px_usd.is_some()
                || px_vol.is_some()
                || outcome.is_some()
                || slippage_pct.is_some()
                || rpi
                || rpi_taker_access.is_some()
                || rpi_px_round.is_some()
            {
                return Err(OKXHttpError::ValidationError(
                    "OKX spread orders do not support regular order extensions".to_string(),
                ));
            }

            return self
                .place_spread_order_with_domain_types(
                    instrument_id,
                    client_order_id,
                    order_side,
                    order_type,
                    quantity,
                    time_in_force,
                    price,
                    post_only,
                )
                .await;
        }

        if !OKX_SUPPORTED_ORDER_TYPES.contains(&order_type) {
            return Err(OKXHttpError::ValidationError(format!(
                "Unsupported order type: {order_type:?}",
            )));
        }

        if matches!(
            order_type,
            OrderType::StopMarket
                | OrderType::StopLimit
                | OrderType::MarketIfTouched
                | OrderType::LimitIfTouched
                | OrderType::TrailingStopMarket
        ) {
            return Err(OKXHttpError::ValidationError(
                "Conditional order types must use OKX algo order placement".to_string(),
            ));
        }

        validate_order_time_in_force(time_in_force).map_err(OKXHttpError::ValidationError)?;

        if !matches!(order_side, OrderSide::Buy | OrderSide::Sell) {
            return Err(OKXHttpError::ValidationError(
                "Invalid order side".to_string(),
            ));
        }

        let instrument = self
            .instrument_from_cache(instrument_id.symbol.inner())
            .map_err(|e| OKXHttpError::ValidationError(e.to_string()))?;
        let instrument_type = okx_instrument_type(&instrument)
            .map_err(|e| OKXHttpError::ValidationError(e.to_string()))?;

        // OKX options only support limit-style orders
        if instrument_type == OKXInstrumentType::Option
            && matches!(order_type, OrderType::Market | OrderType::MarketToLimit)
        {
            return Err(OKXHttpError::ValidationError(
                "Market orders are not supported for OKX options, use Limit orders instead"
                    .to_string(),
            ));
        }

        let side = OKXSide::from(order_side);

        let pos_side = position_side.map(Into::into).or({
            if matches!(
                instrument_type,
                OKXInstrumentType::Swap | OKXInstrumentType::Futures | OKXInstrumentType::Option
            ) {
                Some(OKXPositionSide::Net)
            } else {
                None
            }
        });

        let tgt_ccy =
            okx_market_target_currency(instrument_type, order_side, order_type, quote_quantity)
                .map_err(|e| OKXHttpError::ValidationError(e.to_string()))?;

        validate_regular_order_params(
            instrument_type,
            order_type,
            time_in_force,
            post_only.unwrap_or(false),
            rpi,
            outcome.as_deref(),
        )
        .map_err(OKXHttpError::ValidationError)?;

        let (ord_type, px) = if rpi {
            (OKXOrderType::Rpi, price)
        } else if post_only.unwrap_or(false) {
            (OKXOrderType::PostOnly, price)
        } else if let Some(tif) = time_in_force {
            match (order_type, tif) {
                (OrderType::Market, TimeInForce::Ioc) => {
                    // optimal_limit_ioc only works for SWAP/FUTURES
                    if matches!(
                        instrument_type,
                        OKXInstrumentType::Spot | OKXInstrumentType::Option
                    ) {
                        (OKXOrderType::Market, price)
                    } else {
                        (OKXOrderType::OptimalLimitIoc, price)
                    }
                }
                (OrderType::Limit, TimeInForce::Fok) => (OKXOrderType::Fok, price),
                (OrderType::Limit, TimeInForce::Ioc) => (OKXOrderType::Ioc, price),
                _ => (OKXOrderType::from(order_type), price),
            }
        } else {
            (OKXOrderType::from(order_type), price)
        };

        let reduce_only = if reduce_only == Some(true) || position_side.is_some() {
            okx_reduce_only_wire_value(
                instrument_type,
                td_mode,
                order_side,
                position_side,
                reduce_only,
            )
            .map_err(OKXHttpError::ValidationError)?
        } else {
            reduce_only
        };

        // For options: pxUsd/pxVol are mutually exclusive with px
        let (px, px_usd, px_vol) = if px_usd.is_some() {
            (None, px_usd, None)
        } else if px_vol.is_some() {
            (None, None, px_vol)
        } else {
            (px.map(|p| p.to_string()), None, None)
        };

        let trade_quote_ccy =
            self.resolve_spot_trade_quote_ccy(instrument_type, instrument_id.symbol.inner())?;

        let request = OKXPlaceOrderRequest {
            inst_id: instrument_id.symbol.as_str().to_string(),
            td_mode,
            ccy: None,
            cl_ord_id: Some(client_order_id.as_str().to_string()),
            tag: Some(OKX_NAUTILUS_BROKER_ID.to_string()),
            side,
            pos_side,
            ord_type,
            sz: quantity.to_string(),
            px,
            px_usd,
            px_vol,
            reduce_only,
            tgt_ccy,
            trade_quote_ccy,
            attach_algo_ords,
            outcome,
            slippage_pct,
            rpi_taker_access,
            rpi_px_round,
        };

        self.place_order(request).await
    }

    /// Places a spread order using domain types.
    ///
    /// # Errors
    ///
    /// Returns an error if the order cannot be represented by the OKX spread endpoint
    /// or if the request fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn place_spread_order_with_domain_types(
        &self,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        time_in_force: Option<TimeInForce>,
        price: Option<Price>,
        post_only: Option<bool>,
    ) -> Result<OKXPlaceOrderResponse, OKXHttpError> {
        if !self.is_spread(instrument_id) {
            return Err(OKXHttpError::ValidationError(format!(
                "Instrument is not an OKX spread: {instrument_id}",
            )));
        }

        if !matches!(order_side, OrderSide::Buy | OrderSide::Sell) {
            return Err(OKXHttpError::ValidationError(
                "Invalid order side".to_string(),
            ));
        }

        if !matches!(order_type, OrderType::Limit) {
            return Err(OKXHttpError::ValidationError(
                "OKX spread orders support Limit orders only".to_string(),
            ));
        }

        let ord_type = if post_only.unwrap_or(false) {
            OKXOrderType::PostOnly
        } else if matches!(time_in_force, Some(TimeInForce::Ioc)) {
            OKXOrderType::Ioc
        } else if matches!(time_in_force, Some(TimeInForce::Fok)) {
            return Err(OKXHttpError::ValidationError(
                "OKX spread orders do not support FOK time-in-force".to_string(),
            ));
        } else {
            OKXOrderType::Limit
        };

        let price = price.ok_or_else(|| {
            OKXHttpError::ValidationError("OKX spread orders require a limit price".to_string())
        })?;

        let request = OKXPlaceSpreadOrderRequest {
            sprd_id: instrument_id.symbol.as_str().to_string(),
            cl_ord_id: Some(client_order_id.as_str().to_string()),
            tag: Some(OKX_NAUTILUS_BROKER_ID.to_string()),
            side: OKXSide::from(order_side),
            ord_type,
            sz: quantity.to_string(),
            px: Some(price.to_string()),
        };

        self.place_spread_order(request).await
    }

    /// Places an algo order using domain types.
    ///
    /// Spot `StopMarket` and `MarketIfTouched` buys use `conditional` orders with explicit
    /// base (`quote_quantity=false`) or quote (`true`) sizing. Spot trailing buys require
    /// quote sizing. Other algo orders require base size or derivative contracts.
    /// Reduce-only stop and touched orders on swaps and futures use `conditional` orders when
    /// `position_side` is `None` (net mode). Amend `conditional` stops with `new_sl_*` and
    /// touched orders with `new_tp_*` in [`Self::amend_algo_order_with_domain_types`].
    ///
    /// Cash-spot triggers support last price only; cross/isolated feeds depend on the account mode
    /// and algo type.
    /// Trailing orders reject mark/index feeds.
    ///
    /// # Errors
    ///
    /// Returns an error if the quantity denomination or trigger feed is unsupported,
    /// required trigger terms are missing, or the request fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn place_algo_order_with_domain_types(
        &self,
        instrument_id: InstrumentId,
        td_mode: OKXTradeMode,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        quote_quantity: bool,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        limit_price: Option<Price>,
        reduce_only: Option<bool>,
        position_side: Option<PositionSide>,
        close_fraction: Option<String>,
        callback_ratio: Option<String>,
        callback_spread: Option<String>,
        activation_price: Option<Price>,
    ) -> Result<OKXPlaceAlgoOrderResponse, OKXHttpError> {
        let request = Self::algo_order_request(
            instrument_id,
            td_mode,
            client_order_id,
            order_side,
            order_type,
            quantity,
            quote_quantity,
            trigger_price,
            trigger_type,
            limit_price,
            reduce_only,
            position_side,
            close_fraction,
            callback_ratio,
            callback_spread,
            activation_price,
            None,
        )?;
        self.place_algo_order(request).await
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) fn algo_order_request(
        instrument_id: InstrumentId,
        td_mode: OKXTradeMode,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        quote_quantity: bool,
        trigger_price: Option<Price>,
        trigger_type: Option<TriggerType>,
        limit_price: Option<Price>,
        reduce_only: Option<bool>,
        position_side: Option<PositionSide>,
        close_fraction: Option<String>,
        callback_ratio: Option<String>,
        callback_spread: Option<String>,
        activation_price: Option<Price>,
        advance_ord_type: Option<OKXAdvanceOrderType>,
    ) -> Result<OKXPlaceAlgoOrderRequest, OKXHttpError> {
        if !matches!(order_side, OrderSide::Buy | OrderSide::Sell) {
            return Err(OKXHttpError::ValidationError(
                "Invalid order side".to_string(),
            ));
        }

        let okx_side = OKXSide::from(order_side);

        let instrument_type = okx_instrument_type_from_symbol(instrument_id.symbol.as_str());

        let tgt_ccy = okx_algo_target_currency(
            instrument_type,
            td_mode,
            order_side,
            order_type,
            quote_quantity,
        )
        .map_err(OKXHttpError::from_order_denial)?;

        validate_algo_trigger_type(instrument_type, td_mode, order_type, trigger_type)
            .map_err(OKXHttpError::ValidationError)?;

        let ccy = if instrument_type == OKXInstrumentType::Spot && td_mode != OKXTradeMode::Cash {
            let (_, quote) = parse_base_quote_from_symbol(instrument_id.symbol.as_str())
                .map_err(|e| OKXHttpError::ValidationError(e.to_string()))?;
            Some(quote.to_string())
        } else {
            None
        };

        let sized_reduce_only = reduce_only == Some(true)
            && position_side.is_none()
            && advance_ord_type.is_none()
            && matches!(
                instrument_type,
                OKXInstrumentType::Swap | OKXInstrumentType::Futures
            )
            && matches!(
                order_type,
                OrderType::StopMarket
                    | OrderType::StopLimit
                    | OrderType::MarketIfTouched
                    | OrderType::LimitIfTouched
            );
        let uses_conditional_leg =
            close_fraction.is_some() || tgt_ccy.is_some() || sized_reduce_only;

        let ord_type = if uses_conditional_leg {
            OKXAlgoOrderType::Conditional
        } else {
            conditional_order_to_algo_type(order_type)
                .map_err(|e| OKXHttpError::ValidationError(e.to_string()))?
        };

        let order_px = match order_type {
            OrderType::StopLimit | OrderType::LimitIfTouched => limit_price.map(|p| p.to_string()),
            OrderType::TrailingStopMarket => None,
            _ => Some("-1".to_string()),
        };

        let mut request = OKXPlaceAlgoOrderRequest {
            inst_id: instrument_id.symbol.as_str().to_string(),
            inst_id_code: None,
            td_mode,
            side: okx_side,
            ord_type,
            sz: Some(quantity.to_string()),
            algo_cl_ord_id: Some(client_order_id.as_str().to_string()),
            trigger_px: trigger_price.map(|p| p.to_string()),
            order_px,
            trigger_px_type: Some(trigger_type.map_or(OKXTriggerType::Last, Into::into)),
            sl_trigger_px: None,
            sl_ord_px: None,
            sl_trigger_px_type: None,
            tp_trigger_px: None,
            tp_ord_px: None,
            tp_trigger_px_type: None,
            tgt_ccy,
            pos_side: position_side.map(Into::into),
            close_position: None,
            tag: Some(OKX_NAUTILUS_BROKER_ID.to_string()),
            reduce_only,
            close_fraction,
            callback_ratio,
            callback_spread,
            active_px: activation_price.map(|p| p.to_string()),
            ccy,
            advance_ord_type,
            adv_chase_params: Vec::new(),
        };

        if uses_conditional_leg {
            Self::apply_conditional_algo_leg(&mut request, order_type)?;
        }

        if position_side.is_some() {
            request.reduce_only = okx_reduce_only_wire_value(
                instrument_type,
                td_mode,
                order_side,
                position_side,
                request.reduce_only,
            )
            .map_err(OKXHttpError::ValidationError)?;
        }

        Ok(request)
    }

    fn apply_conditional_algo_leg(
        request: &mut OKXPlaceAlgoOrderRequest,
        order_type: OrderType,
    ) -> Result<(), OKXHttpError> {
        if order_type == OrderType::TrailingStopMarket {
            return Err(OKXHttpError::ValidationError(
                "OKX close_fraction does not support TrailingStopMarket".to_string(),
            ));
        }

        let trigger_px = request.trigger_px.take().ok_or_else(|| {
            OKXHttpError::ValidationError(
                "OKX conditional orders require trigger_price".to_string(),
            )
        })?;

        let order_px = request.order_px.take().ok_or_else(|| {
            OKXHttpError::ValidationError(format!(
                "OKX {order_type:?} conditional orders require limit_price"
            ))
        })?;

        let trigger_px_type = request.trigger_px_type.take();

        match order_type {
            OrderType::StopMarket | OrderType::StopLimit => {
                request.sl_trigger_px = Some(trigger_px);
                request.sl_ord_px = Some(order_px);
                request.sl_trigger_px_type = trigger_px_type;
            }
            OrderType::MarketIfTouched | OrderType::LimitIfTouched => {
                request.tp_trigger_px = Some(trigger_px);
                request.tp_ord_px = Some(order_px);
                request.tp_trigger_px_type = trigger_px_type;
            }
            _ => {
                return Err(OKXHttpError::ValidationError(format!(
                    "OKX close_fraction is only supported for stop/touched conditional orders, received {order_type:?}"
                )));
            }
        }

        if request.close_fraction.is_some() {
            request.sz = None;
            request.pos_side = request.pos_side.or(Some(OKXPositionSide::Net));
            request.reduce_only = Some(true);
        }

        Ok(())
    }

    /// Cancels an algo order using domain types.
    ///
    /// This is a convenience method that accepts Nautilus domain types
    /// and builds the appropriate OKX request structure internally.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn cancel_algo_order_with_domain_types(
        &self,
        instrument_id: InstrumentId,
        algo_id: String,
    ) -> Result<OKXCancelAlgoOrderResponse, OKXHttpError> {
        let request = OKXCancelAlgoOrderRequest {
            inst_id: instrument_id.symbol.to_string(),
            inst_id_code: None,
            algo_id: Some(algo_id),
            algo_cl_ord_id: None,
        };

        self.cancel_algo_order(request).await
    }

    /// Requests algo order status reports.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    #[expect(clippy::too_many_arguments)]
    pub async fn request_algo_order_status_reports(
        &self,
        account_id: AccountId,
        instrument_type: Option<OKXInstrumentType>,
        instrument_id: Option<InstrumentId>,
        algo_id: Option<String>,
        algo_client_order_id: Option<ClientOrderId>,
        state: Option<OKXAlgoOrderStatus>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        Ok(self
            .request_algo_order_status_reports_sweep(
                account_id,
                instrument_type,
                instrument_id,
                algo_id,
                algo_client_order_id,
                state,
                limit,
                None,
                None,
                false,
                None,
                None,
            )
            .await?
            .reports)
    }

    pub(crate) async fn request_algo_parent(
        &self,
        parent: VenueOrderId,
    ) -> anyhow::Result<OKXOrderAlgo> {
        let rows = self
            .inner
            .get_algo_order(GetAlgoOrderParams {
                algo_id: Some(parent.to_string()),
                algo_cl_ord_id: None,
            })
            .await?;

        let [order] = <[_; 1]>::try_from(rows)
            .map_err(|_| anyhow::anyhow!("Expected one OKX algo parent"))?;
        anyhow::ensure!(
            order.algo_id == parent.as_str(),
            "OKX returned a different algo parent"
        );
        anyhow::ensure!(
            order.ord_id.is_empty()
                || order.ord_id_list.is_empty()
                || order.ord_id_list.contains(&order.ord_id),
            "OKX returned inconsistent algo child order IDs"
        );
        Ok(order)
    }

    pub(crate) async fn request_targeted_algo_order_status_reports(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        algo_id: Option<VenueOrderId>,
        client_order_id: Option<ClientOrderId>,
    ) -> anyhow::Result<AlgoOrderReportSweep> {
        self.request_algo_order_status_reports_sweep(
            account_id,
            None,
            Some(instrument_id),
            algo_id.map(|id| id.to_string()),
            client_order_id,
            None,
            Some(1),
            None,
            None,
            false,
            None,
            None,
        )
        .await
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_algo_order_status_reports_sweep(
        &self,
        account_id: AccountId,
        instrument_type: Option<OKXInstrumentType>,
        instrument_id: Option<InstrumentId>,
        algo_id: Option<String>,
        algo_client_order_id: Option<ClientOrderId>,
        state: Option<OKXAlgoOrderStatus>,
        limit: Option<u32>,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        require_complete_active_coverage: bool,
        max_history_pages: Option<u32>,
        regular_orders: Option<&RegularOrderReportSweep>,
    ) -> anyhow::Result<AlgoOrderReportSweep> {
        let mut instruments_cache: AHashMap<Ustr, InstrumentAny> = AHashMap::new();
        let mut ambiguous_triggered_child_ids = AHashSet::new();
        let mut chase_orders = AHashMap::new();
        let mut remaining_chase_recoveries = MAX_CHASE_DETAIL_LOOKUPS;
        let has_specific_lookup = algo_id.is_some() || algo_client_order_id.is_some();
        let start_ns = start.map(UnixNanos::from);
        let end_ns = end.map(UnixNanos::from);
        let mut complete = true;

        let inst_type = if let Some(inst_type) = instrument_type {
            inst_type
        } else if let Some(inst_id) = instrument_id {
            let instrument = self.resolve_instrument(inst_id).await?;

            let inst_type = okx_instrument_type(&instrument)?;
            instruments_cache.insert(inst_id.symbol.inner(), instrument);
            inst_type
        } else {
            anyhow::bail!("instrument_type or instrument_id required for algo order query")
        };

        let ts_init = self.generate_ts_init();
        let mut reports = Vec::new();
        let mut seen: AHashMap<(String, String), usize> = AHashMap::new();

        if has_specific_lookup {
            let mut params_builder = GetAlgoOrderParamsBuilder::default();
            if let Some(algo_id) = algo_id {
                params_builder.algo_id(algo_id);
            }

            if let Some(client_order_id) = algo_client_order_id {
                params_builder.algo_cl_ord_id(client_order_id.as_str().to_string());
            }

            let params = params_builder
                .build()
                .map_err(|e| anyhow::anyhow!(format!("Failed to build algo order params: {e}")))?;

            let mut orders = match self.inner.get_algo_order(params).await {
                Ok(orders) => orders,
                Err(e) if e.is_order_not_found() => {
                    return Ok(AlgoOrderReportSweep {
                        reports,
                        complete,
                        ambiguous_triggered_child_ids,
                        chase_orders,
                    });
                }
                Err(e) => return Err(e.into()),
            };

            if let Some(state) = state {
                orders.retain(|order| order.state == state);
            }

            self.resolve_close_fraction_sizes(&mut orders).await?;

            complete &= self
                .collect_algo_reports(
                    account_id,
                    &orders,
                    false,
                    &mut instruments_cache,
                    ts_init,
                    start_ns,
                    end_ns,
                    &mut seen,
                    &mut reports,
                    &mut ambiguous_triggered_child_ids,
                    &mut chase_orders,
                    &mut remaining_chase_recoveries,
                    regular_orders,
                )
                .await?;

            if !complete
                && orders
                    .iter()
                    .any(|order| order.advance_ord_type == Some(OKXAdvanceOrderType::Chase))
            {
                return Err(OKXUnresolvedChaseOrderError(instrument_id).into());
            }

            if let Some(limit) = limit {
                reports.truncate(limit as usize);
            }

            return Ok(AlgoOrderReportSweep {
                reports,
                complete,
                ambiguous_triggered_child_ids,
                chase_orders,
            });
        }

        let query_pending = state.is_none()
            || matches!(
                state,
                Some(OKXAlgoOrderStatus::Live | OKXAlgoOrderStatus::Pause)
            );

        let history_states: &[OKXAlgoOrderStatus] = match state {
            None => &[
                OKXAlgoOrderStatus::Effective,
                OKXAlgoOrderStatus::Canceled,
                OKXAlgoOrderStatus::OrderFailed,
            ],
            // An unrecognized state cannot be queried by name and matches nothing
            Some(OKXAlgoOrderStatus::Unknown) => &[],
            Some(OKXAlgoOrderStatus::Live | OKXAlgoOrderStatus::Pause) => &[],
            Some(
                OKXAlgoOrderStatus::Effective
                | OKXAlgoOrderStatus::OrderPlaced
                | OKXAlgoOrderStatus::PartiallyEffective
                | OKXAlgoOrderStatus::Filled,
            ) => &[OKXAlgoOrderStatus::Effective],
            Some(OKXAlgoOrderStatus::Canceled) => &[OKXAlgoOrderStatus::Canceled],
            Some(OKXAlgoOrderStatus::OrderFailed | OKXAlgoOrderStatus::PartiallyFailed) => {
                &[OKXAlgoOrderStatus::OrderFailed]
            }
        };

        for ord_type in [
            OKXAlgoOrderType::Oco,
            OKXAlgoOrderType::Conditional,
            OKXAlgoOrderType::Trigger,
            OKXAlgoOrderType::MoveOrderStop,
        ] {
            let mut params_builder = GetAlgoOrdersParamsBuilder::default();
            params_builder.inst_type(inst_type);
            params_builder.ord_type(ord_type);

            if let Some(inst_id) = instrument_id {
                params_builder.inst_id(inst_id.symbol.inner().to_string());
            }

            let mut params = params_builder
                .build()
                .map_err(|e| anyhow::anyhow!(format!("Failed to build algo order params: {e}")))?;

            if query_pending {
                let remaining = limit.map(|l| (l as usize).saturating_sub(reports.len()));

                let pending_sweep = match self
                    .paginate_algo_pending(&params, remaining, require_complete_active_coverage)
                    .await
                {
                    Ok(sweep) => sweep,
                    Err(e) if require_complete_active_coverage => {
                        return Err(OKXPendingAlgoOrderReportsError::new(e).into());
                    }
                    Err(e) => return Err(e),
                };

                if require_complete_active_coverage && !pending_sweep.complete {
                    return Err(OKXPendingAlgoOrderReportsError::new(anyhow::anyhow!(
                        "Pending {ord_type:?} algo order pagination for {inst_type:?} did not establish complete coverage"
                    ))
                    .into());
                }

                complete &= pending_sweep.complete;
                let mut pending = pending_sweep.items;
                if let Some(state) = state {
                    pending.retain(|order| order.state == state);
                }

                self.resolve_close_fraction_sizes(&mut pending)
                    .await
                    .map_err(OKXPendingAlgoOrderReportsError::new)?;

                let pending_reports_complete = match self
                    .collect_algo_reports(
                        account_id,
                        &pending,
                        require_complete_active_coverage,
                        &mut instruments_cache,
                        ts_init,
                        start_ns,
                        end_ns,
                        &mut seen,
                        &mut reports,
                        &mut ambiguous_triggered_child_ids,
                        &mut chase_orders,
                        &mut remaining_chase_recoveries,
                        regular_orders,
                    )
                    .await
                {
                    Ok(complete) => complete,
                    Err(e) if require_complete_active_coverage => {
                        return Err(OKXPendingAlgoOrderReportsError::new(e).into());
                    }
                    Err(e) => return Err(e),
                };

                if require_complete_active_coverage && !pending_reports_complete {
                    return Err(OKXPendingAlgoOrderReportsError::new(anyhow::anyhow!(
                        "Pending {ord_type:?} algo order reports for {inst_type:?} could not be completely converted"
                    ))
                    .into());
                }

                complete &= pending_reports_complete;

                if let Some(lim) = limit
                    && reports.len() >= lim as usize
                {
                    reports.truncate(lim as usize);
                    return Ok(AlgoOrderReportSweep {
                        reports,
                        complete,
                        ambiguous_triggered_child_ids,
                        chase_orders,
                    });
                }
            }

            for history_state in history_states {
                params.state = Some(*history_state);
                let remaining = limit.map(|l| (l as usize).saturating_sub(reports.len()));

                let history_sweep = match self
                    .paginate_algo_history(
                        &params,
                        remaining,
                        require_complete_active_coverage,
                        reconciliation_history_page_limit(max_history_pages),
                    )
                    .await
                {
                    Ok(sweep) => sweep,
                    Err(e) if require_complete_active_coverage => {
                        log::warn!(
                            "Failed to fetch {history_state:?} {ord_type:?} algo order history for {inst_type:?}: {e}"
                        );
                        complete = false;
                        continue;
                    }
                    Err(e) => return Err(e),
                };

                complete &= history_sweep.complete;
                let mut history = history_sweep.items;
                if let Some(state) = state {
                    history.retain(|order| order.state == state);
                }

                complete &= self
                    .collect_algo_reports(
                        account_id,
                        &history,
                        false,
                        &mut instruments_cache,
                        ts_init,
                        start_ns,
                        end_ns,
                        &mut seen,
                        &mut reports,
                        &mut ambiguous_triggered_child_ids,
                        &mut chase_orders,
                        &mut remaining_chase_recoveries,
                        regular_orders,
                    )
                    .await?;

                if let Some(lim) = limit
                    && reports.len() >= lim as usize
                {
                    reports.truncate(lim as usize);
                    return Ok(AlgoOrderReportSweep {
                        reports,
                        complete,
                        ambiguous_triggered_child_ids,
                        chase_orders,
                    });
                }
            }
        }

        Ok(AlgoOrderReportSweep {
            reports,
            complete,
            ambiguous_triggered_child_ids,
            chase_orders,
        })
    }

    /// Requests an algo order status report by client order identifier.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_algo_order_status_report(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        algo_client_order_id: ClientOrderId,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let reports = self
            .request_algo_order_status_reports(
                account_id,
                None,
                Some(instrument_id),
                None,
                Some(algo_client_order_id),
                None,
                Some(50_u32),
            )
            .await?;

        Ok(reports.into_iter().next())
    }

    /// Exposes raw HTTP client for testing purposes
    pub fn raw_client(&self) -> &Arc<OKXRawHttpClient> {
        &self.inner
    }

    /// Sets `sz` on open `closeFraction` algo orders from the positions they close.
    ///
    /// OKX omits `sz` when an algo order closes the whole position, and links the order to that
    /// position through `closeOrderAlgo` instead. Reconciliation needs a positive quantity to
    /// materialize the order, so the linked position size stands in for it.
    async fn resolve_close_fraction_sizes(
        &self,
        orders: &mut [OKXOrderAlgo],
    ) -> anyhow::Result<()> {
        let needs_size = |order: &OKXOrderAlgo| {
            order.sz.is_empty() && !order.close_fraction.is_empty() && is_open_okx_algo(order.state)
        };

        if !orders.iter().any(needs_size) {
            return Ok(());
        }

        let positions = self
            .inner
            .get_positions(GetPositionsParams::default())
            .await
            .map_err(|e| anyhow::anyhow!(e))?;

        for order in orders.iter_mut().filter(|order| needs_size(order)) {
            let position = positions.iter().find(|position| {
                position
                    .close_order_algo
                    .iter()
                    .any(|algo| algo.algo_id == order.algo_id)
            });

            let Some(position) = position else {
                log::warn!(
                    "No position links close-fraction algo order {}, quantity remains zero",
                    order.algo_id,
                );
                continue;
            };

            let size = Decimal::from_str(&position.pos).with_context(|| {
                format!("invalid position size for algo order {}", order.algo_id)
            })?;

            order.sz = size.abs().to_string();
        }

        Ok(())
    }

    #[expect(clippy::too_many_arguments)]
    async fn collect_algo_reports(
        &self,
        account_id: AccountId,
        orders: &[OKXOrderAlgo],
        from_pending_source: bool,
        instruments_cache: &mut AHashMap<Ustr, InstrumentAny>,
        ts_init: UnixNanos,
        start_ns: Option<UnixNanos>,
        end_ns: Option<UnixNanos>,
        seen: &mut AHashMap<(String, String), usize>,
        reports: &mut Vec<OrderStatusReport>,
        ambiguous_triggered_child_ids: &mut AHashSet<VenueOrderId>,
        chase_orders: &mut AHashMap<ClientOrderId, ChaseOrderLink>,
        remaining_chase_recoveries: &mut usize,
        regular_orders: Option<&RegularOrderReportSweep>,
    ) -> anyhow::Result<bool> {
        let mut complete = true;

        for order in orders {
            let key = (order.algo_id.clone(), order.algo_cl_ord_id.clone());

            let has_swept_open_child = order.advance_ord_type == Some(OKXAdvanceOrderType::Chase)
                && matches!(order.sub_algo_id_list.as_slice(), [chase_id] if !chase_id.is_empty()
                    && regular_orders.and_then(|sweep| sweep.regular_by_algo_id.get(&VenueOrderId::new(chase_id)))
                        .is_some_and(|link| link.has_open_order));

            let active = is_open_okx_algo(order.state) || has_swept_open_child;

            // An unknown pending state cannot establish that the order is terminal
            let may_be_open =
                active || (from_pending_source && order.state == OKXAlgoOrderStatus::Unknown);

            if !may_be_open && report_ts_outside_window(order.u_time, start_ns, end_ns) {
                continue;
            }

            let instrument = if let Some(instrument) = instruments_cache.get(&order.inst_id) {
                instrument.clone()
            } else {
                match self
                    .resolve_report_instrument(order.inst_id, order.inst_type, false, active, None)
                    .await?
                {
                    InstrumentResolution::Found(instrument) => {
                        instruments_cache.insert(order.inst_id, (*instrument).clone());
                        *instrument
                    }
                    _ if has_swept_open_child => anyhow::bail!(
                        "Could not resolve instrument for active OKX chase order {}",
                        order.algo_id,
                    ),
                    InstrumentResolution::Skip => continue,
                    InstrumentResolution::Incomplete => {
                        complete = false;
                        continue;
                    }
                }
            };

            let mut report = match parse_http_algo_order(order, account_id, &instrument, ts_init) {
                Ok(report) => report,
                Err(e) if has_swept_open_child || (!from_pending_source && active) => {
                    return Err(e);
                }
                Err(e) => {
                    log::warn!("Failed to parse algo order report: {e}");
                    complete = false;
                    continue;
                }
            };

            let resolved = self
                .apply_algo_report_links(
                    order,
                    &mut report,
                    ambiguous_triggered_child_ids,
                    chase_orders,
                    remaining_chase_recoveries,
                    regular_orders,
                )
                .await;
            anyhow::ensure!(
                resolved || !has_swept_open_child,
                "Could not resolve OKX chase ownership for algo order {}",
                order.algo_id,
            );
            complete &= resolved;

            match seen.get(&key).copied() {
                Some(index) if is_order_status_report_more_advanced(&report, &reports[index]) => {
                    reports[index] = report;
                }
                Some(_) => {}
                None => {
                    seen.insert(key, reports.len());
                    reports.push(report);
                }
            }
        }

        Ok(complete)
    }

    async fn apply_algo_report_links(
        &self,
        order: &OKXOrderAlgo,
        report: &mut OrderStatusReport,
        ambiguous_triggered_child_ids: &mut AHashSet<VenueOrderId>,
        chase_orders: &mut AHashMap<ClientOrderId, ChaseOrderLink>,
        remaining_chase_recoveries: &mut usize,
        regular_orders: Option<&RegularOrderReportSweep>,
    ) -> bool {
        if order.advance_ord_type == Some(OKXAdvanceOrderType::Chase)
            && let Some(client_order_id) = report.client_order_id
        {
            match Box::pin(self.recover_chase_report(
                order,
                report,
                remaining_chase_recoveries,
                regular_orders,
            ))
            .await
            {
                Ok(link) => {
                    chase_orders.insert(client_order_id, link);
                    return true;
                }
                Err(e) => {
                    log::warn!("Failed to recover OKX chase trigger {}: {e}", order.algo_id);

                    if report.order_status == OrderStatus::Triggered {
                        ambiguous_triggered_child_ids.insert(report.venue_order_id);
                    }

                    return false;
                }
            }
        }

        let ambiguous = order.ord_id_list.len() > 1
            || !order.sub_algo_id_list.is_empty()
            || matches!(order.ord_id_list.as_slice(), [id] if !order.ord_id.is_empty() && id != &order.ord_id);

        if ambiguous && report.order_status == OrderStatus::Triggered {
            log::warn!(
                "Algo order {} has ambiguous child order identifiers",
                order.algo_id
            );
            ambiguous_triggered_child_ids.insert(report.venue_order_id);
        }

        true
    }

    async fn recover_chase_report(
        &self,
        parent: &OKXOrderAlgo,
        report: &mut OrderStatusReport,
        remaining: &mut usize,
        regular_orders: Option<&RegularOrderReportSweep>,
    ) -> anyhow::Result<ChaseOrderLink> {
        let mut link = ChaseOrderLink {
            instrument_id: report.instrument_id,
            parent: VenueOrderId::new(&parent.algo_id),
            chase: None,
            regular: None,
        };

        if parent.sub_algo_id_list.is_empty() && report.order_status != OrderStatus::Triggered {
            return Ok(link);
        }

        let [chase_id] = parent.sub_algo_id_list.as_slice() else {
            anyhow::bail!("Expected a single spawned OKX chase algo ID");
        };

        anyhow::ensure!(!chase_id.is_empty(), "OKX returned an empty chase algo ID");
        anyhow::ensure!(*remaining > 0, "OKX chase lookup limit reached");
        *remaining -= 1;

        let chase_orders = self
            .inner
            .get_algo_order(GetAlgoOrderParams {
                algo_id: Some(chase_id.clone()),
                algo_cl_ord_id: None,
            })
            .await?;

        let [chase] = chase_orders.as_slice() else {
            anyhow::bail!("Expected one OKX chase order for {chase_id}");
        };

        anyhow::ensure!(
            chase.algo_id == *chase_id
                && chase.inst_id == parent.inst_id
                && chase.ord_type == OKXAlgoOrderType::Chase
                && chase.side == parent.side,
            "OKX chase order does not match trigger {}",
            parent.algo_id,
        );

        let chase_id = VenueOrderId::new(chase_id);
        link.chase = Some(chase_id);
        let mut regular_ids = chase
            .ord_id_list
            .iter()
            .map(String::as_str)
            .chain(std::iter::once(chase.ord_id.as_str()))
            .filter(|id| !id.is_empty());
        let regular_id = regular_ids.next();
        anyhow::ensure!(
            regular_ids.all(|id| Some(id) == regular_id),
            "OKX chase order has multiple regular order IDs"
        );

        let regular_id = if let Some(regular_id) = regular_id {
            Some(VenueOrderId::new(regular_id))
        } else if let Some(regular_orders) = regular_orders {
            // OKX may only surface the link on the regular order's algoId.
            linked_regular_order_id(&regular_orders.regular_by_algo_id, chase_id)?
        } else {
            self.lookup_chase_regular_order(chase, chase_id).await?
        };

        let chase_ts = parse_millisecond_timestamp(chase.u_time);

        if let Some(venue_order_id) = regular_id {
            let chase_closed = matches!(
                chase.state,
                OKXAlgoOrderStatus::Canceled
                    | OKXAlgoOrderStatus::OrderFailed
                    | OKXAlgoOrderStatus::Filled
            );

            let swept_report = regular_orders.and_then(|sweep| {
                sweep.reports.iter().find(|regular| {
                    regular.venue_order_id == venue_order_id
                        && regular.instrument_id == report.instrument_id
                        && regular.order_side == report.order_side
                })
            });

            let conflicting_snapshot = swept_report.is_some_and(|regular| {
                chase_closed && regular.order_status.is_open() && chase_ts > regular.ts_last
            });

            let regular_report =
                if let Some(regular_report) = swept_report.filter(|_| !conflicting_snapshot) {
                    regular_report.clone()
                } else {
                    self.request_order_status_report_by_venue_order_id(
                        report.account_id,
                        report.instrument_id,
                        venue_order_id,
                    )
                    .await?
                    .context("OKX chase regular order details are missing")?
                };

            anyhow::ensure!(
                !chase_closed || regular_report.order_status.is_closed(),
                "OKX chase {chase_id} is terminal but its regular order still reports as open",
            );

            link.regular = Some(venue_order_id);
            report.venue_order_id = venue_order_id;

            report.order_status = if regular_report.order_status == OrderStatus::Rejected {
                OrderStatus::Canceled
            } else {
                regular_report.order_status
            };

            report.quantity = regular_report.quantity;
            report.filled_qty = regular_report.filled_qty;
            report.avg_px = regular_report.avg_px;
            report.cancel_reason = regular_report.cancel_reason;
            report.ts_last = report.ts_last.max(regular_report.ts_last);
        } else {
            report.order_status = match chase.state {
                OKXAlgoOrderStatus::Live
                | OKXAlgoOrderStatus::Pause
                | OKXAlgoOrderStatus::OrderPlaced => OrderStatus::Accepted,
                OKXAlgoOrderStatus::Canceled | OKXAlgoOrderStatus::OrderFailed => {
                    OrderStatus::Canceled
                }
                status => {
                    anyhow::bail!("OKX chase order has state {status:?} without a regular order ID")
                }
            };

            report.venue_order_id = chase_id;
        }

        report.ts_last = report.ts_last.max(chase_ts);
        Ok(link)
    }

    async fn lookup_chase_regular_order(
        &self,
        order: &OKXOrderAlgo,
        chase_id: VenueOrderId,
    ) -> anyhow::Result<Option<VenueOrderId>> {
        let inst_id = order.inst_id.to_string();

        let pending_params = GetOrderListParams {
            inst_type: Some(order.inst_type),
            inst_id: Some(inst_id.clone()),
            ..Default::default()
        };

        let history_params = GetOrderHistoryParams {
            inst_type: order.inst_type,
            inst_id: Some(inst_id),
            ord_type: Some(OKXOrderType::PostOnly),
            ..Default::default()
        };

        let (pending, history) = Box::pin(async {
            tokio::try_join!(
                self.paginate_orders_pending(&pending_params, None),
                self.paginate_orders_history(&history_params, None, MAX_RECONCILIATION_PAGES),
            )
        })
        .await?;

        let mut regular_by_algo_id = AHashMap::new();

        for (orders, from_pending) in [(&pending.items, true), (&history.items, false)] {
            for regular in orders {
                let active = is_open_okx_order(regular.state, from_pending);
                record_regular_algo_order(&mut regular_by_algo_id, regular, active);
            }
        }

        anyhow::ensure!(
            pending.complete && history.complete,
            "OKX order pages did not establish a unique regular order for chase algo {chase_id}",
        );
        linked_regular_order_id(&regular_by_algo_id, chase_id)
    }

    pub(crate) async fn resolve_instrument(
        &self,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<InstrumentAny> {
        match self.instrument_from_cache(instrument_id.symbol.inner()) {
            Ok(instrument) => Ok(instrument),
            Err(_) => self.request_instrument(instrument_id).await,
        }
    }

    async fn resolve_report_instrument(
        &self,
        symbol: Ustr,
        inst_type: OKXInstrumentType,
        is_spread: bool,
        is_open_or_position: bool,
        scope: Option<ReportInstrumentScope<'_>>,
    ) -> anyhow::Result<InstrumentResolution> {
        if let Ok(instrument) = self.instrument_from_cache(symbol) {
            return Ok(InstrumentResolution::Found(Box::new(instrument)));
        }

        let in_scope = match scope {
            None => true,
            Some(scope) if is_spread => scope.load_spreads,
            Some(scope) => {
                scope.instrument_types.contains(&inst_type)
                    || scope.instrument_types.contains(&OKXInstrumentType::Any)
            }
        };

        if !in_scope {
            log::debug!("Skipping report for out-of-scope instrument: symbol={symbol}");
            return Ok(InstrumentResolution::Skip);
        }

        if !is_open_or_position {
            log::warn!("Instrument {symbol} missing from cache");
            return Ok(InstrumentResolution::Incomplete);
        }

        let instrument_id = format!("{symbol}.OKX")
            .parse::<InstrumentId>()
            .context("invalid report instrument symbol")?;

        let result = if is_spread {
            self.request_spread_instrument(instrument_id)
                .await
                .map(|instrument| self.cache_latest_instrument(&instrument))
        } else {
            self.request_instrument(instrument_id).await
        };

        result
            .map(|instrument| InstrumentResolution::Found(Box::new(instrument)))
            .with_context(|| format!("Instrument {symbol} missing from cache and recovery failed"))
    }

    pub(crate) async fn request_spread_order_status_report(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let instrument = self.instrument_from_cache(instrument_id.symbol.inner())?;
        let mut params_builder = GetSpreadOrderParamsBuilder::default();

        match (client_order_id, venue_order_id) {
            (Some(client_order_id), None) => {
                params_builder.cl_ord_id(client_order_id.as_str().to_string());
            }
            (None, Some(venue_order_id)) => {
                params_builder.ord_id(venue_order_id.as_str().to_string());
            }
            _ => anyhow::bail!(
                "Exactly one of client_order_id or venue_order_id is required for a spread order detail request"
            ),
        }

        let params = params_builder
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build spread order detail params: {e}"))?;

        let orders = match self.inner.get_spread_order(params).await {
            Ok(orders) => orders,
            Err(e) if e.is_order_not_found() => return Ok(None),
            Err(e) => return Err(e.into()),
        };

        let Some(order) = orders.into_iter().next() else {
            return Ok(None);
        };

        let ts_init = self.generate_ts_init();
        let report = parse_spread_order_status_report(
            &order,
            account_id,
            instrument.id(),
            instrument.price_precision(),
            instrument.size_precision(),
            ts_init,
        )?;

        Ok(Some(report))
    }
}

impl OKXPlaceAlgoOrderAck {
    fn into_response(
        self,
        client_order_id: Option<&str>,
        retry_after: Option<Duration>,
    ) -> Result<OKXPlaceAlgoOrderResponse, OKXHttpError> {
        if [self.algo_cl_ord_id.as_deref(), self.cl_ord_id.as_deref()]
            .into_iter()
            .flatten()
            .any(|echo| !echo.is_empty() && Some(echo) != client_order_id)
        {
            return Err(OKXHttpError::ResponseDecoding(
                "Invalid algo order acknowledgment: mismatched client order ID".into(),
            ));
        }

        let algo_id = self.algo_id.unwrap_or_default();
        if !algo_id.bytes().all(|byte| byte.is_ascii_digit())
            || (algo_id.is_empty() && self.s_code.as_deref() == Some(OKX_SUCCESS_CODE))
        {
            return Err(OKXHttpError::ResponseDecoding(
                "Invalid algo order acknowledgment: invalid algo order ID".into(),
            ));
        }

        match self.s_code.as_deref() {
            Some(OKX_SUCCESS_CODE) => {}
            Some(code)
                if !matches!(code, "1" | OKX_PARTIAL_SUCCESS_CODE)
                    && is_algo_order_error_code(code) =>
            {
                if !algo_id.is_empty() {
                    return Err(OKXHttpError::ResponseDecoding(
                        "Invalid algo order acknowledgment: rejection includes an algo order ID"
                            .into(),
                    ));
                }

                return Err(OKXHttpError::from_venue_response(
                    code.to_owned(),
                    self.s_msg.unwrap_or_default(),
                    retry_after,
                ));
            }
            _ => {
                return Err(OKXHttpError::ResponseDecoding(
                    "Invalid algo order acknowledgment: invalid result code".into(),
                ));
            }
        }

        Ok(OKXPlaceAlgoOrderResponse {
            algo_id,
            algo_cl_ord_id: self.algo_cl_ord_id,
            s_code: self.s_code,
            s_msg: self.s_msg,
            req_id: self.req_id,
        })
    }
}

fn decode_algo_order_ack(
    response: &HttpResponse,
    retry_after: Option<Duration>,
    client_order_id: Option<&str>,
) -> Result<OKXPlaceAlgoOrderResponse, OKXHttpError> {
    if !response.status.is_success() && serde_json::from_slice::<&RawValue>(&response.body).is_err()
    {
        let status = StatusCode::from_u16(response.status.as_u16())
            .unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        return Err(unstructured_http_error(
            status,
            &String::from_utf8_lossy(&response.body),
            retry_after,
        ));
    }

    let envelope: OKXPlaceAlgoOrderEnvelope<'_> = decode_algo_ack_object(&response.body)?;
    if envelope.code == OKX_PARTIAL_SUCCESS_CODE
        || (envelope.code != OKX_SUCCESS_CODE && !is_algo_order_error_code(&envelope.code))
    {
        return Err(OKXHttpError::ResponseDecoding(
            "Algo order acknowledgment has an invalid envelope code".into(),
        ));
    }

    let mut rows = envelope.data.unwrap_or_default().into_iter();

    let Some(row) = rows.next() else {
        if !matches!(envelope.code.as_str(), OKX_SUCCESS_CODE | "1") {
            return Err(OKXHttpError::from_venue_response(
                envelope.code,
                envelope.msg,
                retry_after,
            ));
        }

        return Err(OKXHttpError::EmptyResponse);
    };

    if rows.next().is_some() {
        return Err(OKXHttpError::ResponseDecoding(
            "Algo order acknowledgment has multiple result rows".into(),
        ));
    }

    let mut ack: OKXPlaceAlgoOrderAck = decode_algo_ack_object(row.get().as_bytes())?;
    let row_code = ack.s_code.as_deref();
    let conflicting = if row_code == Some(OKX_SUCCESS_CODE) {
        !response.status.is_success() || envelope.code != OKX_SUCCESS_CODE
    } else {
        !matches!(envelope.code.as_str(), OKX_SUCCESS_CODE | "1")
            && row_code != Some(envelope.code.as_str())
    };

    if conflicting {
        return Err(OKXHttpError::ResponseDecoding(
            "Algo order acknowledgment has conflicting result codes".into(),
        ));
    }

    let message = envelope.msg.trim();
    if envelope.code != OKX_SUCCESS_CODE
        && !message.is_empty()
        && !message.eq_ignore_ascii_case("All operations failed")
    {
        ack.s_msg = Some(message.to_owned());
    }

    ack.into_response(client_order_id, retry_after)
}

fn decode_algo_ack_object<'a, T: Deserialize<'a>>(body: &'a [u8]) -> Result<T, OKXHttpError> {
    if body.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
        return Err(OKXHttpError::ResponseDecoding(
            "Algo order acknowledgment must be a JSON object".into(),
        ));
    }

    serde_json::from_slice(body).map_err(|e| classify_response_decode_error(&e))
}

fn is_algo_order_error_code(code: &str) -> bool {
    matches!(code.as_bytes().first(), Some(b'1'..=b'9'))
        && code
            .split('_')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()))
}

fn new_snapshot_book(instrument_id: InstrumentId, sequence: u64, ts_event: UnixNanos) -> OrderBook {
    let mut book = OrderBook::new(instrument_id, BookType::L2_MBP);
    book.sequence = sequence;
    book.ts_last = ts_event;
    book
}

pub(crate) struct History<T> {
    rows: Vec<T>,
    data_request: bool,
}

#[derive(Deserialize)]
struct HistoryEnvelope<'a> {
    code: String,
    #[serde(borrow)]
    data: Vec<&'a RawValue>,
}

struct HistoryPage<T> {
    rows: Vec<T>,
    raw_len: usize,
    error: Option<anyhow::Error>,
}

impl<T: data::HasTsInit> History<T> {
    fn standalone() -> Self {
        Self {
            rows: Vec::new(),
            data_request: false,
        }
    }

    pub(crate) fn for_request() -> Self {
        Self {
            rows: Vec::new(),
            data_request: true,
        }
    }

    async fn page<R: DeserializeOwned, P: Serialize>(
        &self,
        client: &OKXRawHttpClient,
        path: &str,
        params: &P,
    ) -> anyhow::Result<HistoryPage<R>> {
        let recover = self.data_request;

        let page = client
            .send_request_decoded(
                Method::GET,
                path,
                Some(params),
                None,
                false,
                |response, retry_after| {
                    let decode_error = match decode_okx_response::<R>(response, retry_after, false)
                    {
                        Err(
                            e @ (OKXHttpError::ResponseDecoding(_)
                            | OKXHttpError::MalformedResponse(_)),
                        ) if recover && response.status.is_success() => e,
                        result => {
                            return result.map(|rows| HistoryPage {
                                raw_len: rows.len(),
                                rows,
                                error: None,
                            });
                        }
                    };

                    // Recover one complete success object even if its message or trailing bytes are malformed
                    let mut decoder = serde_json::Deserializer::from_slice(&response.body);

                    let Ok(page) = HistoryEnvelope::deserialize(&mut decoder) else {
                        return Err(decode_error);
                    };

                    if page.code != OKX_SUCCESS_CODE
                        || response.body.iter().find(|b| !b.is_ascii_whitespace()) != Some(&b'{')
                    {
                        return Err(decode_error);
                    }

                    let raw_len = page.data.len();
                    let rows: Vec<R> = page
                        .data
                        .into_iter()
                        .filter_map(|row| serde_json::from_str(row.get()).ok())
                        .collect();

                    if rows.is_empty() {
                        return Err(decode_error);
                    }

                    Ok(HistoryPage {
                        rows,
                        raw_len,
                        error: Some(anyhow::Error::new(decode_error)),
                    })
                },
            )
            .await?;

        Ok(page)
    }

    pub(crate) fn finish(&mut self, limit: Option<u32>) -> Vec<T> {
        let mut rows = std::mem::take(&mut self.rows);
        rows.reverse();

        if self.data_request {
            rows.sort_by_key(data::HasTsInit::ts_init);
        }

        if let Some(limit) = limit.filter(|&n| n > 0) {
            let excess = rows.len().saturating_sub(limit as usize);
            rows.drain(..excess);
        }

        rows
    }
}

fn validate_history_row(
    kind: &str,
    ms: u64,
    inst_id: Ustr,
    requested: Option<InstrumentId>,
) -> anyhow::Result<UnixNanos> {
    if let Some(id) = requested {
        anyhow::ensure!(
            inst_id == id.symbol.inner(),
            "unexpected {kind} instrument {inst_id} for {id}"
        );
        anyhow::ensure!(ms != 0, "invalid {kind} timestamp: {ms}");
    }

    let ns = ms
        .checked_mul(NANOSECONDS_IN_MILLISECOND)
        .and_then(|ns| i64::try_from(ns).ok())
        .with_context(|| format!("invalid {kind} timestamp: {ms}"))?;
    Ok(UnixNanos::from(ns as u64))
}

impl History<Bar> {
    fn append_bars(
        &mut self,
        page: HistoryPage<OKXCandlestick>,
        bar_type: BarType,
        instrument: &InstrumentAny,
        (start, end): (Option<i64>, Option<i64>),
        unverified: &mut AHashSet<UnixNanos>,
    ) -> anyhow::Result<Option<i64>> {
        let HistoryPage {
            rows: raw,
            mut error,
            ..
        } = page;
        let previous = self.rows.last().map(|bar| bar.ts_event);
        let price_precision = instrument.price_precision();
        let size_precision = instrument.size_precision();
        let mut oldest = None;

        for r in &raw {
            let bar = match parse_historical_candlestick(
                r,
                bar_type,
                price_precision,
                size_precision,
                self.data_request,
            ) {
                Ok(bar) => bar,
                Err(e) if self.data_request => {
                    error.get_or_insert(e);
                    continue;
                }
                Err(e) => return Err(e),
            };

            oldest = Some(bar.ts_event.as_i64() / 1_000_000);

            if r.8 != "1" {
                unverified.insert(bar.ts_event);
            }

            let ts = bar.ts_init.as_i64();

            if start.is_some_and(|bound| ts < bound) || end.is_some_and(|bound| ts > bound) {
                continue;
            }

            self.insert_bar(bar, previous, unverified);
        }

        if let Some(e) = error {
            return Err(e);
        }

        if let Some(first) = previous.filter(|_| self.data_request) {
            oldest = oldest.map(|t| t.min(first.as_i64() / 1_000_000));
        }

        Ok(oldest)
    }

    fn insert_bar(
        &mut self,
        bar: Bar,
        previous: Option<UnixNanos>,
        unverified: &mut AHashSet<UnixNanos>,
    ) {
        let cutoff = if self.data_request {
            self.rows.last().map(|bar| bar.ts_event)
        } else {
            previous
        };

        if cutoff.is_none_or(|first| bar.ts_event < first) {
            self.rows.push(bar);
        } else if self.data_request
            && let Err(i) = self
                .rows
                .binary_search_by(|row| bar.ts_event.cmp(&row.ts_event))
        {
            // Sorting a reordered reply must not turn a gap into proof of coverage
            unverified.insert(bar.ts_event);
            self.rows.insert(i, bar);
        }
    }
}

impl History<FundingRateUpdate> {
    fn append_funding_rates(
        &mut self,
        page: HistoryPage<OKXFundingRateHistory>,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<()> {
        let HistoryPage {
            mut rows,
            raw_len,
            mut error,
        } = page;
        // A lost row or an invalid timestamp makes the settlement sequence unreliable
        rows.retain(|row| {
            match validate_history_row(
                "funding",
                row.funding_time,
                row.inst_id,
                self.data_request.then_some(instrument_id),
            ) {
                Ok(_) => true,
                Err(e) => {
                    error.get_or_insert(e);
                    false
                }
            }
        });

        let ordered = rows.is_sorted_by(|a, b| a.funding_time >= b.funding_time);
        if !ordered {
            error.get_or_insert_with(|| {
                anyhow::anyhow!("funding interval negative, funding rates out of order")
            });
        }

        let infer_intervals = ordered && rows.len() == raw_len;
        self.rows.reserve(rows.len());

        for (i, row) in rows.iter().enumerate() {
            let interval = rows
                .get(i + 1)
                .filter(|_| infer_intervals)
                .map(|older| row.funding_time - older.funding_time);

            match parse_funding_rate(row, instrument_id, interval) {
                Ok(rate) => self.rows.push(rate),
                Err(e) if self.data_request => {
                    error.get_or_insert(e);

                    if interval.is_some()
                        && let Ok(rate) = parse_funding_rate(row, instrument_id, None)
                    {
                        self.rows.push(rate);
                    }
                }
                Err(e) => return Err(e),
            }
        }

        if let Some(e) = error {
            return Err(e);
        }

        Ok(())
    }
}

fn parse_historical_candlestick(
    raw: &OKXCandlestick,
    bar_type: BarType,
    price_precision: u8,
    size_precision: u8,
    data_request: bool,
) -> anyhow::Result<Bar> {
    let mut bar = parse_candlestick(
        raw,
        bar_type,
        price_precision,
        size_precision,
        UnixNanos::default(),
    )?;

    anyhow::ensure!(
        (!data_request || bar.ts_event.as_u64() != 0)
            && i64::try_from(bar.ts_event.as_u64()).is_ok(),
        "invalid candle timestamp: {}",
        raw.0
    );

    bar.ts_init = if bar_type.spec().aggregation == BarAggregation::Month {
        let (_, _, close) = get_monthly_bar_bounds(bar.ts_event.to_datetime_utc(), &bar_type);
        UnixNanos::from(close)
    } else {
        bar.ts_event
            .checked_add(get_bar_interval_ns(&bar_type))
            .context("invalid candle close time")?
    };

    i64::try_from(bar.ts_init.as_u64()).context("invalid candle close time")?;

    Ok(bar)
}

fn get_monthly_bar_bounds(
    timestamp: Timestamp,
    bar_type: &BarType,
) -> (Timestamp, Timestamp, Timestamp) {
    let time_zone = jiff::tz::TimeZone::fixed(jiff::tz::offset(8));
    get_time_bar_bounds(timestamp, bar_type, None, &time_zone, None)
}

fn apply_post_only_rejection(order: &OKXOrderHistory, report: &mut OrderStatusReport) {
    let post_only_rejected = order.state == OKXOrderStatus::Canceled
        && report.filled_qty.is_zero()
        && (order.cancel_source == OKX_POST_ONLY_CANCEL_SOURCE
            || order.cancel_source_reason.contains("POST_ONLY"));

    if !post_only_rejected {
        return;
    }

    report.order_status = OrderStatus::Rejected;
    report.post_only = true;

    let reason = if order.cancel_source_reason.is_empty() {
        OKX_POST_ONLY_CANCEL_REASON.to_string()
    } else {
        order.cancel_source_reason.clone()
    };

    report.cancel_reason = Some(reason);
}

fn is_open_okx_order(state: OKXOrderStatus, from_pending_source: bool) -> bool {
    matches!(
        state,
        OKXOrderStatus::Live | OKXOrderStatus::PartiallyFilled
    ) || (from_pending_source && state == OKXOrderStatus::Unknown)
}

fn fill_quantity_is_positive(value: &str) -> Result<bool, rust_decimal::Error> {
    Ok(Decimal::from_str(value)? > Decimal::ZERO)
}

fn report_ts_outside_window(
    timestamp_ms: u64,
    start_ns: Option<UnixNanos>,
    end_ns: Option<UnixNanos>,
) -> bool {
    if start_ns.is_none() && end_ns.is_none() {
        return false;
    }

    let ts = parse_millisecond_timestamp(timestamp_ms);
    start_ns.is_some_and(|start| ts < start) || end_ns.is_some_and(|end| ts > end)
}

fn is_open_okx_algo(state: OKXAlgoOrderStatus) -> bool {
    matches!(
        state,
        OKXAlgoOrderStatus::Live
            | OKXAlgoOrderStatus::Pause
            | OKXAlgoOrderStatus::OrderPlaced
            | OKXAlgoOrderStatus::PartiallyEffective
    )
}

fn spread_page_limit(limit: Option<u32>) -> Option<u32> {
    limit.map(|limit| limit.min(OKX_PAGE_SIZE as u32))
}

fn parse_http_algo_order(
    order: &OKXOrderAlgo,
    account_id: AccountId,
    instrument: &InstrumentAny,
    ts_init: UnixNanos,
) -> anyhow::Result<OrderStatusReport> {
    let ord_id = if order.ord_id.is_empty() {
        match order.ord_id_list.as_slice() {
            [child_order_id] => child_order_id.clone(),
            _ => String::new(),
        }
    } else {
        order.ord_id.clone()
    };

    let ord_px = if order.ord_px.is_empty() {
        "-1".to_string()
    } else {
        order.ord_px.clone()
    };

    let reduce_only = if order.reduce_only.is_empty() {
        "false".to_string()
    } else {
        order.reduce_only.clone()
    };

    let msg = OKXAlgoOrderMsg {
        algo_id: order.algo_id.clone(),
        algo_cl_ord_id: order.algo_cl_ord_id.clone(),
        cl_ord_id: order.cl_ord_id.clone(),
        ord_id,
        ord_id_list: order.ord_id_list.clone(),
        inst_id: order.inst_id,
        inst_type: order.inst_type,
        ord_type: order.ord_type,
        state: order.state,
        side: order.side,
        pos_side: order.pos_side,
        sz: order.sz.clone(),
        trigger_px: order.trigger_px.clone(),
        trigger_px_type: order.trigger_px_type.unwrap_or(OKXTriggerType::None),
        sl_trigger_px: order.sl_trigger_px.clone(),
        sl_ord_px: order.sl_ord_px.clone(),
        sl_trigger_px_type: order.sl_trigger_px_type.unwrap_or(OKXTriggerType::None),
        tp_trigger_px: order.tp_trigger_px.clone(),
        tp_ord_px: order.tp_ord_px.clone(),
        tp_trigger_px_type: order.tp_trigger_px_type.unwrap_or(OKXTriggerType::None),
        ord_px,
        td_mode: order.td_mode,
        lever: order.lever.clone(),
        reduce_only,
        close_fraction: order.close_fraction.clone(),
        actual_px: order.actual_px.clone(),
        actual_sz: order.actual_sz.clone(),
        notional_usd: order.notional_usd.clone(),
        c_time: order.c_time,
        u_time: order.u_time,
        trigger_time: order.trigger_time.clone(),
        fail_code: String::new(),
        tag: order.tag.clone(),
        callback_ratio: order.callback_ratio.clone(),
        callback_spread: order.callback_spread.clone(),
        active_px: order.active_px.clone(),
        ccy: None,
        tgt_ccy: None,
        fee: None,
        fee_ccy: None,
        advance_ord_type: order.advance_ord_type.clone(),
        adv_chase_params: order.adv_chase_params.clone(),
        sub_algo_id_list: order.sub_algo_id_list.clone(),
    };

    parse_algo_order_status_report(&msg, instrument, account_id, ts_init)
}

fn record_regular_algo_order(
    by_algo_id: &mut AHashMap<VenueOrderId, RegularAlgoOrderLink>,
    order: &OKXOrderHistory,
    active: bool,
) {
    if let Some(algo_id) = order.algo_id.filter(|id| !id.is_empty()) {
        let ord_id = VenueOrderId::new(order.ord_id);
        by_algo_id
            .entry(VenueOrderId::new(algo_id))
            .and_modify(|link| {
                if link.venue_order_id != Some(ord_id) {
                    link.venue_order_id = None;
                }

                link.has_open_order |= active;
            })
            .or_insert(RegularAlgoOrderLink {
                venue_order_id: Some(ord_id),
                has_open_order: active,
            });
    }
}

fn linked_regular_order_id(
    by_algo_id: &AHashMap<VenueOrderId, RegularAlgoOrderLink>,
    chase_id: VenueOrderId,
) -> anyhow::Result<Option<VenueOrderId>> {
    match by_algo_id.get(&chase_id).map(|link| link.venue_order_id) {
        Some(Some(id)) => Ok(Some(id)),
        None => Ok(None),
        Some(None) => anyhow::bail!("Multiple regular orders link to OKX chase algo {chase_id}"),
    }
}

fn reconciliation_history_page_limit(max_pages: Option<u32>) -> usize {
    max_pages.map_or(MAX_RECONCILIATION_PAGES, |pages| {
        (pages as usize).min(MAX_RECONCILIATION_PAGES)
    })
}

/// Returns the base currency whose cash balance a wallet-derived position report covers for
/// `instrument`, or `None` when the instrument is not a spot pair quoted in `quote_currency`.
fn spot_position_base_currency(
    instrument: &InstrumentAny,
    quote_currency: Ustr,
) -> Option<Currency> {
    if !matches!(instrument, InstrumentAny::CurrencyPair(_))
        || instrument.quote_currency().code != quote_currency
    {
        return None;
    }

    instrument.base_currency()
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, collections::HashMap, sync::Arc, time::Duration};

    use anyhow::Context;
    use axum::extract::Query;
    use jiff::SignedDuration;
    use nautilus_core::{AtomicTime, UnixNanos};
    use nautilus_model::{
        data::BarType,
        identifiers::{InstrumentId, Symbol},
        instruments::{
            CryptoFuture, CryptoFuturesSpread, Instrument, InstrumentAny,
            stubs::{crypto_future_btcusdt, crypto_futures_spread_btc_deribit},
        },
        types::Price,
    };
    use nautilus_network::http::{HttpResponse, HttpStatus, StatusCode};
    use rstest::rstest;
    use rust_decimal::Decimal;
    use serde::{Serialize, Serializer, ser::Error as _};

    use super::{
        GetCandlesticksParams, History, Method, OKX_GLOBAL_RATE_KEY, OKXEnvironment,
        OKXHistoryCoverage, OKXHttpClient, OKXHttpError, OKXInstrument,
        OKXInstrumentDefinitionError, OKXInstrumentType, OKXPlaceAlgoOrderAck, OKXRawHttpClient,
        Timestamp, Ustr, decode_algo_order_ack, deserialize_okx_response,
        merge_event_series_definition, parse_instrument_any, parse_retry_after,
        reconciliation_history_page_limit, resolve_okx_error_code, resolve_okx_error_message,
    };
    use crate::{common::testing::load_test_json, http::models::OKXFeeRate};

    #[rstest]
    #[case::accepted_correction(true, 2, "ETH-UPDOWN-5MIN")]
    #[case::mapping_only(false, 1, "BTC-UPDOWN-5MIN")]
    fn test_cache_requested_event_uses_current_identity(
        #[case] correction_accepted: bool,
        #[case] expected_attempts: usize,
        #[case] expected_series: &str,
    ) {
        let client = OKXHttpClient::new(
            Some("http://127.0.0.1:9".to_string()),
            5,
            0,
            1,
            1,
            OKXEnvironment::Live,
            None,
        )
        .unwrap();
        let payload: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_instruments_events.json")).unwrap();
        let original: OKXInstrument = serde_json::from_value(payload["data"][0].clone()).unwrap();

        let parse = |row: &OKXInstrument, ts_init| {
            parse_instrument_any(row, None, None, UnixNanos::from(ts_init))
                .unwrap()
                .unwrap()
        };

        client.cache_instrument(parse(&original, 10_u64));

        let mut wire = original.clone();
        wire.series_id = None;
        wire.inst_id_code = None;
        wire.tick_sz = "0.005".to_string();
        let pending = parse(&wire, 30_u64);

        let mut corrected = original;
        corrected.series_id = Some(Ustr::from("ETH-UPDOWN-5MIN"));
        corrected.inst_id_code = Some(631_645);
        let correction = parse(&corrected, 20_u64);
        let attempts = Cell::new(0);
        let returned = client.cache_latest_instrument_with(&pending, |update, cached| {
            if attempts.replace(attempts.get() + 1) == 0 {
                client.inst_id_codes.insert(corrected.inst_id, 631_645);

                if correction_accepted {
                    client.cache_latest_instrument(&correction);
                }
            }

            merge_event_series_definition(update, cached);
        });

        let cached = client.get_instrument(&corrected.inst_id).unwrap();

        let InstrumentAny::BinaryOption(option) = &returned else {
            panic!("expected event definition");
        };

        assert_eq!(attempts.get(), expected_attempts);
        assert_eq!(option.id, pending.id());
        assert_eq!(option.ts_init, UnixNanos::from(30));
        assert_eq!(option.price_increment, Price::from("0.005"));
        assert_eq!(option.description, Some(Ustr::from(expected_series)));
        let info = option.info().unwrap();
        assert_eq!(info.get_str("series_id"), Some(expected_series));
        assert_eq!(info.get_u64("inst_id_code"), None);
        assert!(cached.same_definition(&returned));
        assert_eq!(client.inst_id_code(&corrected.inst_id), Some(631_645));
    }

    #[rstest]
    #[case::missing(serde_json::json!({}), Some("A123"), None)]
    #[case::null(serde_json::json!({"algoClOrdId": null, "clOrdId": null}), Some("A123"), None)]
    #[case::empty(serde_json::json!({"algoClOrdId": "", "clOrdId": ""}), Some("A123"), Some(""))]
    #[case::both(serde_json::json!({"algoClOrdId": "A123", "clOrdId": "A123"}), Some("A123"), Some("A123"))]
    #[case::legacy(serde_json::json!({"algoClOrdId": "", "clOrdId": "A123"}), Some("A123"), Some(""))]
    #[case::no_request_id(serde_json::json!({"algoClOrdId": ""}), None, Some(""))]
    fn test_algo_submit_ack_accepts_optional_echoes(
        #[case] mut row: serde_json::Value,
        #[case] client_order_id: Option<&str>,
        #[case] expected_echo: Option<&str>,
    ) {
        let algo_id = "18446744073709551616";
        row["algoId"] = algo_id.into();
        row["sCode"] = "0".into();
        row["sMsg"] = "".into();
        row["reqId"] = "REQ456".into();

        let ack: OKXPlaceAlgoOrderAck = serde_json::from_value(row).unwrap();
        let response = ack.into_response(client_order_id, None).unwrap();

        assert_eq!(response.algo_id, algo_id);
        assert_eq!(response.algo_cl_ord_id.as_deref(), expected_echo);
        assert_eq!(response.s_code.as_deref(), Some("0"));
        assert_eq!(response.s_msg.as_deref(), Some(""));
        assert_eq!(response.req_id.as_deref(), Some("REQ456"));
    }

    #[rstest]
    #[case::missing_code("sCode", serde_json::Value::Null, Some("A123"), "invalid result code")]
    #[case::blank_code("sCode", "".into(), Some("A123"), "invalid result code")]
    #[case::padded_code("sCode", " 0 ".into(), Some("A123"), "invalid result code")]
    #[case::malformed_code("sCode", "error".into(), Some("A123"), "invalid result code")]
    #[case::missing_id(
        "algoId",
        serde_json::Value::Null,
        Some("A123"),
        "invalid algo order ID"
    )]
    #[case::unicode_id("algoId", "\u{ff17}\u{ff10}\u{ff10}\u{ff13}".into(), Some("A123"), "invalid algo order ID")]
    #[case::padded_id("algoId", "7003 ".into(), Some("A123"), "invalid algo order ID")]
    #[case::whitespace_echo("algoClOrdId", " ".into(), Some("A123"), "mismatched client order ID")]
    #[case::wrong_legacy_echo("clOrdId", "B456".into(), Some("A123"), "mismatched client order ID")]
    #[case::unexpected_echo("algoClOrdId", "B456".into(), None, "mismatched client order ID")]
    fn test_algo_submit_ack_rejects_invalid_evidence(
        #[case] field: &str,
        #[case] value: serde_json::Value,
        #[case] client_order_id: Option<&str>,
        #[case] expected: &str,
    ) {
        let mut row = serde_json::json!({"algoId": "7003", "sCode": "0", "clOrdId": ""});
        if let Some(client_order_id) = client_order_id {
            row["algoClOrdId"] = client_order_id.into();
        }

        row[field] = value;

        let ack: OKXPlaceAlgoOrderAck = serde_json::from_value(row).unwrap();
        assert!(matches!(
            ack.into_response(client_order_id, None),
            Err(OKXHttpError::ResponseDecoding(reason))
                if reason == format!("Invalid algo order acknowledgment: {expected}")
        ));
    }

    #[rstest]
    #[case::forbidden(StatusCode::FORBIDDEN, false)]
    #[case::throttled(StatusCode::TOO_MANY_REQUESTS, true)]
    #[case::bad_gateway(StatusCode::BAD_GATEWAY, true)]
    fn test_algo_submit_ack_preserves_unstructured_http_errors(
        #[case] status: StatusCode,
        #[case] retryable: bool,
    ) {
        let body = "<html>Gateway error</html>";
        let retry_after = Some(Duration::from_secs(7));

        let response = HttpResponse {
            status: HttpStatus::new(status),
            headers: HashMap::new(),
            body: body.into(),
        };

        let error = decode_algo_order_ack(&response, retry_after, Some("A123")).unwrap_err();

        if retryable {
            assert!(matches!(
                error,
                OKXHttpError::RetryableStatus { status: actual, body: response_body, retry_after: delay }
                    if actual == status && response_body == body && delay == retry_after
            ));
        } else {
            assert!(matches!(
                error,
                OKXHttpError::UnexpectedStatus { status: actual, body: response_body }
                    if actual == status && response_body == body
            ));
        }
    }

    #[rstest]
    #[case::null_data(
        r#"{"code":"50113","msg":"Invalid signature","data":null}"#,
        "50113",
        "Invalid signature"
    )]
    #[case::blank_message(
        r#"{"code":"1","msg":" ","data":[{"sCode":"51000","sMsg":"Invalid order"}]}"#,
        "51000",
        "Invalid order"
    )]
    fn test_algo_submit_ack_preserves_gateway_rejection(
        #[case] body: &'static str,
        #[case] code: &str,
        #[case] message: &str,
    ) {
        let response = HttpResponse {
            status: HttpStatus::new(StatusCode::BAD_REQUEST),
            headers: HashMap::new(),
            body: body.into(),
        };

        assert!(matches!(
            decode_algo_order_ack(&response, None, Some("A123")),
            Err(OKXHttpError::OkxError { error_code, message: actual })
                if error_code == code && actual == message
        ));
    }

    #[rstest]
    fn test_public_quote_currencies_refresh_until_account_override() {
        let client = OKXHttpClient::new(
            Some("http://127.0.0.1:1".into()),
            1,
            0,
            1,
            1,
            OKXEnvironment::Demo,
            None,
        )
        .unwrap();
        let symbol = Ustr::from("BTC-USD");
        let usd = Ustr::from("USD");
        let usdc = Ustr::from("USDC");
        let usdt = Ustr::from("USDT");

        client.apply_trade_quote_ccy_lists([(symbol, vec![usd])], false);
        client.apply_trade_quote_ccy_lists([(symbol, vec![usdc])], false);
        assert_eq!(client.trade_quote_ccy_list(&symbol), Some(vec![usdc]));

        client.cache_trade_quote_ccy_lists([(symbol, vec![usdt])]);
        client.apply_trade_quote_ccy_lists([(symbol, vec![usd])], false);
        assert_eq!(client.trade_quote_ccy_list(&symbol), Some(vec![usdt]));
    }

    #[rstest]
    #[case::empty("")]
    #[case::blank(" \t")]
    #[tokio::test]
    async fn test_current_report_rejects_invalid_instrument_symbol(#[case] symbol: &str) {
        let client = OKXHttpClient::new(
            Some("http://127.0.0.1:1".into()),
            1,
            0,
            1,
            1,
            OKXEnvironment::Demo,
            None,
        )
        .unwrap();

        let Err(e) = client
            .resolve_report_instrument(
                Ustr::from(symbol),
                OKXInstrumentType::Swap,
                false,
                true,
                None,
            )
            .await
        else {
            panic!("invalid active report symbol must fail");
        };

        assert_eq!(e.to_string(), "invalid report instrument symbol");
    }

    #[rstest]
    #[case::default(None, 50)]
    #[case::disabled(Some(0), 0)]
    #[case::below_cap(Some(49), 49)]
    #[case::at_cap(Some(50), 50)]
    #[case::above_cap(Some(51), 50)]
    #[case::maximum(Some(u32::MAX), 50)]
    fn test_reconciliation_history_page_limit(
        #[case] max_pages: Option<u32>,
        #[case] expected: usize,
    ) {
        assert_eq!(reconciliation_history_page_limit(max_pages), expected);
    }

    #[rstest]
    fn test_is_spread_prefers_cached_future(mut crypto_future_btcusdt: CryptoFuture) {
        let client = OKXHttpClient::default();
        let instrument_id = InstrumentId::from("BTC-USDT_BTC-USDT-SWAP.OKX");
        crypto_future_btcusdt.id = instrument_id;
        crypto_future_btcusdt.raw_symbol = instrument_id.symbol;
        let uncached = client.is_spread(instrument_id);

        client.cache_instrument(InstrumentAny::CryptoFuture(crypto_future_btcusdt));

        assert!(uncached);
        assert!(!client.is_spread(instrument_id));
    }

    #[rstest]
    fn test_is_spread_prefers_cached_spread(
        mut crypto_futures_spread_btc_deribit: CryptoFuturesSpread,
    ) {
        let client = OKXHttpClient::default();
        let instrument_id = InstrumentId::from("BTC-USD_UM_XPERP-310404.OKX");
        crypto_futures_spread_btc_deribit.id = instrument_id;
        crypto_futures_spread_btc_deribit.raw_symbol = Symbol::from("BTC-USD_UM_XPERP-310404");
        let uncached = client.is_spread(instrument_id);

        client.cache_instrument(InstrumentAny::CryptoFuturesSpread(
            crypto_futures_spread_btc_deribit,
        ));

        assert!(!uncached);
        assert!(client.is_spread(instrument_id));
    }

    struct UnserializableParams;

    impl Serialize for UnserializableParams {
        fn serialize<S>(&self, _serializer: S) -> Result<S::Ok, S::Error>
        where
            S: Serializer,
        {
            Err(S::Error::custom("intentional serialization failure"))
        }
    }

    #[rstest]
    fn test_instrument_definition_error_survives_anyhow_context_downcast() {
        let result: anyhow::Result<()> = Err(OKXInstrumentDefinitionError::new(
            "USDG-SGD",
            anyhow::anyhow!("`tick_sz` is empty"),
        )
        .into());

        let err = result.context("fetch instrument from API").unwrap_err();

        assert!(err.downcast_ref::<OKXInstrumentDefinitionError>().is_some());
    }

    #[rstest]
    fn test_resolve_okx_error_message_prefers_detailed_s_msg_over_generic_top_level() {
        let body = br#"{
            "code": "1",
            "msg": "All operations failed",
            "data": [
                {
                    "sCode": "51046",
                    "sMsg": "Test detailed failure"
                }
            ]
        }"#;

        assert_eq!(
            resolve_okx_error_message(body, "All operations failed"),
            "Test detailed failure",
        );
    }

    #[rstest]
    fn test_resolve_okx_error_code_prefers_item_s_code_over_envelope() {
        let body = br#"{
            "code": "1",
            "msg": "All operations failed",
            "data": [
                {
                    "sCode": "50013",
                    "sMsg": "System busy, please retry later"
                }
            ]
        }"#;

        assert_eq!(resolve_okx_error_code(body, "1"), "50013");
    }

    #[rstest]
    #[case("/api/v5/account/bills", 200)]
    #[case("/api/v5/account/bills-archive", 400)]
    #[case::delta_hedge_currencies("/api/v5/public/delta-hedge-currencies", 100)]
    fn test_request_quotas_without_bursts(#[case] endpoint: &str, #[case] interval_ms: u64) {
        let keys = OKXRawHttpClient::rate_limit_keys(&format!("{endpoint}?ccy=USDT"));
        assert_eq!(keys[0].as_str(), OKX_GLOBAL_RATE_KEY);
        assert_eq!(keys[1].as_str(), format!("okx:{endpoint}"));
        let quota = OKXRawHttpClient::rate_limiter_quotas()
            .into_iter()
            .find_map(|(key, quota)| (key == keys[1].as_str()).then_some(quota))
            .expect("endpoint quota");

        assert_eq!(quota.burst_size().get(), 1);
        assert_eq!(
            quota.replenish_interval(),
            Duration::from_millis(interval_ms)
        );
    }

    #[rstest]
    fn test_activate_feature_quota_fits_five_per_two_seconds() {
        let keys = OKXRawHttpClient::rate_limit_keys("/api/v5/account/activate-feature");
        let quota = OKXRawHttpClient::rate_limiter_quotas()
            .into_iter()
            .find_map(|(key, quota)| (key == keys[1].as_str()).then_some(quota))
            .expect("activate-feature quota");

        assert_eq!(quota.burst_size().get(), 2);
        assert_eq!(quota.replenish_interval(), Duration::from_millis(500));
    }

    #[rstest]
    fn test_rpi_response_fields_prefer_current_names_over_transition_aliases() {
        let response = br#"{
            "code": "0",
            "msg": "",
            "data": [{
                "level": "VIP1",
                "taker": "-0.0005",
                "maker": "-0.0002",
                "takerU": "-0.0005",
                "makerU": "-0.0002",
                "rpiMaker": "-0.00015",
                "elpMaker": "-0.00016",
                "instType": "SPOT",
                "category": "1",
                "ts": "1785406500000"
            }]
        }"#;

        let parsed = deserialize_okx_response::<OKXFeeRate>(response).unwrap();

        assert_eq!(parsed.data.len(), 1);
        assert_eq!(parsed.data[0].rpi_maker, Some(Decimal::new(-15, 5)));
    }

    #[rstest]
    fn test_parse_retry_after_supports_delay_seconds_and_http_date() {
        let now: Timestamp = "1994-11-06T08:49:36Z".parse().unwrap();

        assert_eq!(
            parse_retry_after("5", now),
            Some(std::time::Duration::from_secs(5))
        );
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:51:36 GMT", now),
            Some(std::time::Duration::from_secs(120))
        );
        assert_eq!(
            parse_retry_after("Sun, 06 Nov 1994 08:47:36 GMT", now),
            Some(std::time::Duration::ZERO)
        );
        assert_eq!(parse_retry_after("soon", now), None);
    }

    #[rstest]
    fn test_empty_response_is_distinct_from_malformed_json() {
        let empty = deserialize_okx_response::<serde_json::Value>(b"").unwrap_err();
        let malformed = deserialize_okx_response::<serde_json::Value>(b"{").unwrap_err();

        assert!(matches!(empty, OKXHttpError::EmptyResponse));
        assert!(matches!(malformed, OKXHttpError::MalformedResponse(_)));
    }

    #[rstest]
    #[tokio::test]
    async fn test_request_serialization_failure_is_typed_before_transport() {
        let client = OKXRawHttpClient::new(
            Some("http://127.0.0.1:1".to_string()),
            1,
            0,
            1,
            1,
            OKXEnvironment::Live,
            None,
        )
        .unwrap();

        let error = client
            .send_request::<serde_json::Value, _>(
                Method::GET,
                "/api/v5/test",
                Some(&UnserializableParams),
                None,
                false,
            )
            .await
            .unwrap_err();

        assert!(matches!(
            error,
            OKXHttpError::RequestSerialization(message)
                if message.contains("intentional serialization failure")
        ));
    }

    #[rstest]
    #[case("BTC-USD")]
    #[case("BTC-USD-241217")]
    #[case("BTC-USD-241217-92000")]
    fn test_option_summary_exp_time_rejects_short_symbol(#[case] symbol: &str) {
        let result = super::OKXHttpClient::option_summary_exp_time(symbol);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(
            err.contains("Expected OKX option symbol with expiry"),
            "unexpected error: {err}"
        );
    }

    #[rstest]
    fn test_option_summary_exp_time_extracts_expiry() {
        let result =
            super::OKXHttpClient::option_summary_exp_time("BTC-USD-241217-92000-C").unwrap();
        assert_eq!(result, Some("241217".to_string()));
    }

    fn spot_instruments() -> Vec<InstrumentAny> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("test_data")
            .join("http_get_instruments_spot.json");
        let response: super::OKXResponse<crate::common::models::OKXInstrument> =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        response
            .data
            .iter()
            .filter_map(|raw| {
                crate::common::parse::parse_instrument_any(raw, None, None, UnixNanos::default())
                    .ok()
                    .flatten()
            })
            .collect()
    }

    #[rstest]
    #[case::no_limit(false, None, OKXHistoryCoverage::Truncated)]
    #[case::limit_met_on_the_last_page(false, Some(300), OKXHistoryCoverage::Unverified)]
    #[case::latest_at_cap(true, Some(300), OKXHistoryCoverage::Unverified)]
    #[case::latest_over_cap(true, Some(301), OKXHistoryCoverage::Truncated)]
    #[tokio::test]
    async fn test_request_trades_paged_at_the_page_cap(
        #[case] latest: bool,
        #[case] limit: Option<u32>,
        #[case] expected: OKXHistoryCoverage,
    ) {
        let start = (!latest).then(|| Timestamp::now() - jiff::SignedDuration::from_hours(24));
        let now_ms = Timestamp::now().as_millisecond();

        let router = axum::Router::new().route(
            "/api/v5/market/history-trades",
            axum::routing::get(
                move |axum::extract::Query(params): axum::extract::Query<
                    HashMap<String, String>,
                >| async move {
                    let below = params
                        .get("after")
                        .and_then(|s| s.parse::<i64>().ok())
                        .unwrap_or(1_000_001);

                    let data: Vec<serde_json::Value> = (1..=100)
                        .map(|i| below - i)
                        .map(|id| {
                            serde_json::json!({
                                "instId": "BTC-USD",
                                "side": "buy",
                                "sz": "0.01",
                                "px": "100000.0",
                                "tradeId": id.to_string(),
                                "ts": (now_ms - (1_000_001 - id)).to_string(),
                            })
                        })
                        .collect();

                    axum::Json(serde_json::json!({"code": "0", "msg": "", "data": data}))
                },
            ),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = OKXHttpClient::new(
            Some(format!("http://{addr}")),
            60,
            3,
            1000,
            10_000,
            OKXEnvironment::Live,
            None,
        )
        .unwrap();

        for instrument in spot_instruments() {
            client.cache_instrument(instrument);
        }

        let mut history = History::standalone();
        let coverage = client
            .request_trades_paged(
                InstrumentId::from("BTC-USD.OKX"),
                start,
                None,
                limit,
                3,
                &mut history,
            )
            .await
            .unwrap();

        assert_eq!(coverage, expected);
        assert_eq!(history.finish(limit).len(), 300);
    }

    #[rstest]
    #[case("MARK")]
    #[case("INDEX")]
    #[tokio::test]
    async fn test_request_bars_rejects_reference_candles(#[case] price_type: &str) {
        let client =
            OKXHttpClient::new(None, 60, 3, 1000, 10_000, OKXEnvironment::Live, None).unwrap();
        let error = client
            .request_bars(
                BarType::from(format!("BTC-USD.OKX-1-MINUTE-{price_type}-EXTERNAL").as_str()),
                None,
                None,
                None,
            )
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("OKX historical candles do not support {price_type} bars")
        );
    }

    #[rstest]
    #[case::february(
        1,
        "2024-12-31T16:00:00Z",
        "2025-01-31T16:00:00Z",
        "2025-02-28T16:00:00Z"
    )]
    #[case::leap(
        1,
        "2023-12-31T16:00:00Z",
        "2024-01-31T16:00:00Z",
        "2024-02-29T16:00:00Z"
    )]
    #[case::april(
        1,
        "2025-02-28T16:00:00Z",
        "2025-03-31T16:00:00Z",
        "2025-04-30T16:00:00Z"
    )]
    #[case::january(
        1,
        "2024-11-30T16:00:00Z",
        "2024-12-31T16:00:00Z",
        "2025-01-31T16:00:00Z"
    )]
    #[case::quarter(
        3,
        "2024-09-30T16:00:00Z",
        "2024-12-31T16:00:00Z",
        "2025-03-31T16:00:00Z"
    )]
    #[tokio::test]
    async fn test_request_bars_monthly_recent_end_only(
        #[case] step: usize,
        #[case] previous: Timestamp,
        #[case] open: Timestamp,
        #[case] close: Timestamp,
        #[values(
            SignedDuration::from_nanos(-1),
            SignedDuration::ZERO,
            SignedDuration::from_nanos(1),
            SignedDuration::from_hours(100 * 24)
        )]
        offset: SignedDuration,
    ) {
        let mut response: serde_json::Value =
            serde_json::from_str(&load_test_json("http_get_candlesticks_full.json")).unwrap();
        response["data"][0][0] = open.as_millisecond().to_string().into();
        response["data"][1][0] = previous.as_millisecond().to_string().into();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

        let route = axum::routing::get(move |Query(params): Query<GetCandlesticksParams>| {
            let mut page = response.clone();
            let after = params.after_ms.unwrap();
            let rows = page["data"].as_array_mut().unwrap();
            rows.retain(|row| row[0].as_str().unwrap().parse::<i64>().unwrap() < after);
            rows.truncate(params.limit.unwrap() as usize);
            tx.send(params).unwrap();
            async move { axum::Json(page) }
        });

        let router = axum::Router::new()
            .route("/api/v5/market/candles", route.clone())
            .route("/api/v5/market/history-candles", route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

        let mut client = OKXHttpClient::new(
            Some(format!("http://{addr}")),
            60,
            0,
            1,
            1,
            OKXEnvironment::Live,
            None,
        )
        .unwrap();
        client.cache_instruments(&spot_instruments());
        let now = close + SignedDuration::from_nanos(1);
        let clock = AtomicTime::new(false, UnixNanos::from(now));
        Arc::get_mut(&mut client.inner).unwrap().clock = Box::leak(Box::new(clock));

        let bar_type = BarType::from(format!("BTC-USD.OKX-{step}-MONTH-LAST-EXTERNAL").as_str());
        let end = close + offset;
        let (bars, coverage) = client
            .request_bars_with_coverage(bar_type, None, Some(end), Some(1))
            .await
            .unwrap();

        let (expected_open, expected_close) = if offset.is_negative() {
            (previous, open)
        } else {
            (open, close)
        };

        let params = rx.try_recv().unwrap();
        assert_eq!(params.inst_id, "BTC-USD");
        assert_eq!(params.bar, format!("{step}M"));
        assert_eq!(params.after_ms, Some(expected_close.as_millisecond()));
        assert_eq!(params.before_ms, None);
        assert_eq!(params.limit, Some(1));
        assert!(rx.is_empty());
        assert_eq!(coverage, OKXHistoryCoverage::Unverified);
        assert_eq!(bars.len(), 1);
        assert_eq!(bars[0].bar_type, bar_type);
        assert_eq!(bars[0].ts_event, UnixNanos::from(expected_open));
        assert_eq!(bars[0].ts_init, UnixNanos::from(expected_close));
    }

    #[rstest]
    #[case::range("MINUTE", true, None, 200)]
    #[case::range_crossing_recent_depth("SECOND", true, None, 150)]
    #[case::latest("MINUTE", false, None, 400)]
    #[case::latest_zero_limit("MINUTE", false, Some(0), 400)]
    #[tokio::test]
    async fn test_request_bars_paged_is_truncated_at_the_page_cap(
        #[case] unit: &str,
        #[case] bounded: bool,
        #[case] limit: Option<u32>,
        #[case] expected: usize,
    ) {
        use axum::{extract::Query, http::Uri};

        const RECENT_SECONDS: usize = 50;

        let bar_type = BarType::from(format!("BTC-USD.OKX-1-{unit}-LAST-EXTERNAL").as_str());
        let interval = bar_type.spec().timedelta();

        let first: Timestamp = if unit == "SECOND" {
            Timestamp::from_second(Timestamp::now().as_second() - 2 * 1_440 + RECENT_SECONDS as i64)
                .unwrap()
        } else {
            "2026-09-01T00:00:00Z".parse().unwrap()
        };

        let candles: Vec<serde_json::Value> = (0..1_440)
            .rev()
            .map(|index| {
                let ts = (first + interval * index).as_millisecond();
                serde_json::json!([
                    ts.to_string(),
                    "33528.6",
                    "33870.0",
                    "33500.1",
                    "33783.9",
                    "778.838",
                    "26291398.9",
                    "26291398.9",
                    "1"
                ])
            })
            .collect();

        let route = axum::routing::get(
            move |uri: Uri, Query(params): Query<HashMap<String, String>>| {
                let candles = candles.clone();

                async move {
                    let after = params.get("after").map(|v| v.parse::<i64>().unwrap());
                    let before = params.get("before").map(|v| v.parse::<i64>().unwrap());
                    let limit = params
                        .get("limit")
                        .map_or(100, |v| v.parse::<usize>().unwrap());

                    let depth = if params["bar"] == "1s" && uri.path() == "/api/v5/market/candles" {
                        RECENT_SECONDS
                    } else {
                        candles.len()
                    };

                    let data: Vec<serde_json::Value> = candles
                        .into_iter()
                        .take(depth)
                        .filter(|c| {
                            let ts = c[0].as_str().unwrap().parse::<i64>().unwrap();
                            after.is_none_or(|a| ts < a) && before.is_none_or(|b| ts > b)
                        })
                        .take(limit)
                        .collect();

                    axum::Json(serde_json::json!({"code": "0", "msg": "", "data": data}))
                }
            },
        );

        let router = axum::Router::new()
            .route("/api/v5/market/candles", route.clone())
            .route("/api/v5/market/history-candles", route);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = OKXHttpClient::new(
            Some(format!("http://{addr}")),
            60,
            3,
            1000,
            10_000,
            OKXEnvironment::Live,
            None,
        )
        .unwrap();

        for instrument in spot_instruments() {
            client.cache_instrument(instrument);
        }

        let mut history = History::standalone();
        let coverage = client
            .request_bars_paged(
                bar_type,
                bounded.then_some(first - jiff::SignedDuration::from_hours(216)),
                bounded.then_some(first + interval * 1_440),
                limit,
                2,
                &mut history,
            )
            .await
            .unwrap();
        let bars = history.finish(limit);

        assert_eq!(coverage, OKXHistoryCoverage::Truncated);
        assert_eq!(bars.len(), expected);

        for (index, bar) in bars.iter().enumerate() {
            let open = first + interval * (1_440 - expected + index) as i32;
            assert_eq!(bar.ts_event, UnixNanos::from(open));
            assert_eq!(bar.ts_init, UnixNanos::from(open + interval));
        }
    }
}
