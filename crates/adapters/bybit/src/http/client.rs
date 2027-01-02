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

//! Provides the HTTP client integration for the [Bybit](https://bybit.com) REST API.
//!
//! Bybit API reference <https://bybit-exchange.github.io/docs/>.

use std::{
    cmp::Reverse,
    collections::{BTreeSet, HashMap},
    fmt::{Debug, Display, Write as _},
    future::Future,
    marker::PhantomData,
    num::NonZeroU32,
    ops::RangeInclusive,
    sync::{
        Arc, LazyLock,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};

use ahash::{AHashMap, AHashSet};
use anyhow::Context;
use arc_swap::ArcSwap;
use indexmap::{IndexMap, map::Entry};
use jiff::Timestamp;
use nautilus_common::{cache::InstrumentLookupError, live::get_runtime};
use nautilus_core::{
    AtomicMap, AtomicTime, datetime::NANOSECONDS_IN_MILLISECOND, env::get_or_env_var_opt,
    nanos::UnixNanos, string::secret::REDACTED, time::get_atomic_clock_realtime,
};
use nautilus_model::{
    data::{Bar, BarType, FundingRateUpdate, OrderBookDeltas, TradeTick},
    enums::{MarketStatusAction, OrderSide, OrderType, PositionSide, TimeInForce},
    events::account::state::AccountState,
    identifiers::{AccountId, ClientOrderId, InstrumentId, Symbol, VenueOrderId},
    instruments::{Instrument, InstrumentAny},
    reports::{FillReport, OrderStatusReport, PositionStatusReport},
    types::{Price, Quantity},
};
use nautilus_network::{
    http::{HttpClient, HttpRedirectPolicy, Method, create_standard_nautilus_headers},
    ratelimiter::quota::Quota,
    retry::{RetryConfig, RetryError, RetryManager},
    url_origin,
};
use rust_decimal::Decimal;
use serde::{
    Deserialize, Deserializer, Serialize,
    de::{DeserializeOwned, SeqAccess, Visitor},
};
use serde_json::{Value, value::RawValue};
use tokio_util::sync::CancellationToken;
use ustr::Ustr;

use super::{
    error::{
        BybitCancelOrderError, BybitDemoTerminalHistoryUnavailable, BybitHttpError,
        BybitModifyOrderError, BybitNonmatchingOrderHistory, BybitSpotStopRejection,
        BybitSubmitOrderError, is_pending_cancel_confirmation,
    },
    models::{
        BybitAccountDetailsResponse, BybitAccountInfoResponse, BybitBorrowResponse,
        BybitCancelOrderResult, BybitEscrowSubMembersResponse, BybitExecution, BybitFeeRate,
        BybitFeeRateResponse, BybitFunding, BybitFundingResponse, BybitInstrumentInverse,
        BybitInstrumentInverseResponse, BybitInstrumentLinear, BybitInstrumentLinearResponse,
        BybitInstrumentOption, BybitInstrumentOptionResponse, BybitInstrumentSpot,
        BybitInstrumentSpotResponse, BybitKline, BybitKlinesResponse, BybitNoConvertRepayResponse,
        BybitOpenOrdersResponse, BybitOrder, BybitOrderbookResponse, BybitPlaceOrderResponse,
        BybitPositionListResponse, BybitRepayResponse, BybitServerTimeResponse,
        BybitSetLeverageResponse, BybitSetMarginModeResponse, BybitSetTradingStopResponse,
        BybitSubApiKeyInfo, BybitSubApiKeysResponse, BybitSubMember, BybitSubMembersPagedResponse,
        BybitSubMembersResponse, BybitSwitchModeResponse, BybitTickerData, BybitTickerOption,
        BybitTickersOptionResponse, BybitTradeHistoryResponse, BybitTradesResponse,
        BybitTransactionLog, BybitTransactionLogResponse, BybitUpdateMasterApiResponse,
        BybitUpdateSubApiResponse, BybitWalletBalanceResponse, BybitWithdrawResponse,
        BybitWithdrawalRecord, BybitWithdrawalRecordsResponse,
    },
    query::{
        BybitAmendOrderParamsBuilder, BybitBatchAmendOrderEntryBuilder, BybitBatchCancelOrderEntry,
        BybitBatchCancelOrderEntryBuilder, BybitBatchCancelOrderParamsBuilder,
        BybitBatchPlaceOrderEntryBuilder, BybitBorrowParamsBuilder,
        BybitCancelAllOrdersParamsBuilder, BybitCancelOrderParamsBuilder, BybitFeeRateParams,
        BybitFundingParams, BybitInstrumentsInfoParams, BybitKlinesParams, BybitNativeTpSlParams,
        BybitNoConvertRepayParamsBuilder, BybitOpenOrdersParams, BybitOpenOrdersParamsBuilder,
        BybitOrderHistoryParams, BybitOrderbookParams, BybitOrderbookParamsBuilder,
        BybitPlaceOrderParamsBuilder, BybitPositionListParams, BybitRepayParamsBuilder,
        BybitSetLeverageParamsBuilder, BybitSetMarginModeParamsBuilder, BybitSetTradingStopParams,
        BybitSubApiKeysParams, BybitSubMembersPageParams, BybitSwitchModeParamsBuilder,
        BybitTerminalOrderHistoryParams, BybitTickersParams, BybitTradeHistoryParams,
        BybitTradesParams, BybitTradesParamsBuilder, BybitTransactionLogParams,
        BybitUpdateMasterApiParams, BybitUpdateSubApiParams, BybitWalletBalanceParams,
        BybitWithdrawParams, BybitWithdrawalRecordsParams,
    },
    reconciliation::{
        ReportRead, SpotOrderTypeResolver, TERMINAL_ORDER_HISTORY_RETENTION, instrument_in_scope,
        millis_in_window,
    },
};
use crate::common::{
    consts::{BYBIT_NAUTILUS_BROKER_ID, BYBIT_VENUE},
    credential::{Credential, credential_env_vars},
    enums::{
        BybitAccountType, BybitBboSideType, BybitContractType, BybitEnvironment, BybitExecType,
        BybitKlineInterval, BybitMarginMode, BybitOpenOnly, BybitOrderFilter, BybitOrderSide,
        BybitOrderSmpType, BybitOrderStatus, BybitPositionIdx, BybitPositionMode, BybitProductType,
        BybitRepayStatus, BybitStopOrderType, BybitTpSlMode, BybitTriggerDirection,
    },
    instruments::{
        cash_order_price, economics_differ, option_definition_is_stale,
        validate_cached_option_price, validate_option_price_in_cache, validate_order_price,
    },
    models::{
        BybitCursorList, BybitCursorListResponse, BybitErrorCheck, BybitList, BybitResponse,
        BybitResponseCheck,
    },
    parse::{
        BybitFillCommissionError, bar_spec_to_bybit_interval, bybit_rejection_due_post_only,
        ensure_supported_historical_bar_price_type, make_bybit_symbol, map_order_type,
        map_time_in_force, order_trigger_params, parse_account_state, parse_decimal,
        parse_execution_commission, parse_fill_commission, parse_fill_report, parse_funding_rate,
        parse_inverse_instrument, parse_kline_bar_with_timestamps, parse_linear_instrument,
        parse_millis_timestamp, parse_option_instrument, parse_order_status_report,
        parse_order_status_report_with_local_type, parse_orderbook, parse_position_status_report,
        parse_spot_instrument, parse_trade_tick, spot_leverage, spot_market_unit,
    },
    rate_limit::{
        BYBIT_RATE_LIMIT_HEADER, BYBIT_RATE_LIMIT_RESET_HEADER, BYBIT_RATE_LIMIT_STATUS_HEADER,
        BYBIT_WITHDRAWAL_RECORDS_ENDPOINT, BYBIT_WITHDRAWAL_RECORDS_WINDOW_MS, BybitRateLimiter,
        batch_call_limit, batch_endpoint_limit, batch_send_limit, batch_weight,
        category_from_payload,
    },
    retry::should_retry_http,
    symbol::BybitSymbol,
    urls::{bybit_http_base_url, diagnostic_origin},
};

const DEFAULT_RECV_WINDOW_MS: u64 = 5_000;

trait BuilderResultExt<T> {
    fn build_anyhow(self) -> anyhow::Result<T>;
}

impl<T, E: Display> BuilderResultExt<T> for Result<T, E> {
    fn build_anyhow(self) -> anyhow::Result<T> {
        self.map_err(|e| anyhow::anyhow!("{e}"))
    }
}

const BYBIT_INSTRUMENTS_INFO: &str = "/v5/market/instruments-info";
const BYBIT_KLINE: &str = "/v5/market/kline";
const BYBIT_RECENT_TRADES: &str = "/v5/market/recent-trade";
const BYBIT_FUNDING_HISTORY: &str = "/v5/market/funding/history";
const BYBIT_ORDER_REALTIME: &str = "/v5/order/realtime";
const BYBIT_ORDER_HISTORY: &str = "/v5/order/history";
const BYBIT_ORDER_HISTORY_TERMINAL_STATUSES: &str = "Cancelled,Rejected,Deactivated";
const BYBIT_ORDER_HISTORY_TERMINAL_LIMIT: usize = 10_000;
const BYBIT_EXECUTION_LIST: &str = "/v5/execution/list";
const BYBIT_POSITION_LIST: &str = "/v5/position/list";
const BYBIT_SET_MARGIN_MODE: &str = "/v5/account/set-margin-mode";

/// Tracks the cursors one paginated walk has already followed.
///
/// A venue can serve a page whose `nextPageCursor` addresses that same page. Requesting it
/// returns the same rows and the same cursor, so an empty cursor never arrives and the walk does
/// not terminate. A cursor that does not advance, or that the walk has already followed, has no
/// further page to offer.
///
/// The two cases are separated because they describe different venue behavior: a cursor that
/// repeats the one just used has stopped advancing, while a cursor seen earlier in the walk means
/// the pages have cycled. `nautilus-polymarket` draws the same distinction in
/// `http::pagination::PaginationError`.
#[derive(Debug, Default)]
struct CursorWalk {
    followed: AHashSet<String>,
    last: Option<String>,
}

impl CursorWalk {
    /// Starts a walk at a caller-supplied cursor, so a first page that returns that cursor again
    /// is rejected as not advancing instead of being fetched twice.
    fn starting_at(cursor: Option<&str>) -> Self {
        let mut walk = Self::default();
        if let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) {
            walk.followed.insert(cursor.to_string());
            walk.last = Some(cursor.to_string());
        }
        walk
    }

    /// Returns the cursor to follow next, or `None` when the walk is complete.
    ///
    /// # Errors
    ///
    /// Returns an error if the cursor stops advancing or repeats one already followed. Stopping
    /// with the rows gathered so far would hand the caller a truncated result it cannot distinguish
    /// from a complete one.
    fn advance(
        &mut self,
        endpoint: &str,
        cursor: Option<String>,
    ) -> anyhow::Result<Option<String>> {
        let Some(cursor) = cursor.filter(|cursor| !cursor.is_empty()) else {
            return Ok(None);
        };

        anyhow::ensure!(
            self.last.as_deref() != Some(cursor.as_str()),
            "{endpoint} pagination cursor did not advance from {cursor:?}",
        );
        anyhow::ensure!(
            self.followed.insert(cursor.clone()),
            "{endpoint} pagination repeated cursor {cursor:?}",
        );

        self.last = Some(cursor.clone());

        Ok(Some(cursor))
    }
}

#[derive(Clone, Copy)]
pub(crate) enum CollectionMode<'a> {
    Standalone,
    DataRequest(&'a CancellationToken),
}

impl CollectionMode<'_> {
    fn is_data_request(self) -> bool {
        matches!(self, Self::DataRequest(_))
    }

    async fn fetch<T>(
        self,
        response: impl Future<Output = anyhow::Result<T>>,
    ) -> anyhow::Result<T> {
        match self {
            Self::Standalone => response.await,
            Self::DataRequest(cancel) => tokio::select! {
                biased;
                () = cancel.cancelled() => Err(anyhow::anyhow!("Bybit data request cancelled")),
                result = response => result,
            },
        }
    }
}

struct MarketRows<T> {
    data: Vec<T>,
    error: Option<BybitHttpError>,
}

impl<T> From<Vec<T>> for MarketRows<T> {
    fn from(data: Vec<T>) -> Self {
        Self { data, error: None }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for MarketRows<T> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct RowVisitor<T>(PhantomData<T>);

        impl<'de, T: Deserialize<'de>> Visitor<'de> for RowVisitor<T> {
            type Value = MarketRows<T>;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a list of market data rows")
            }

            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
                let mut rows = MarketRows::from(Vec::new());

                // Borrow each complete JSON value so a schema error stays local to one row
                while let Some(raw) = seq.next_element::<&RawValue>()? {
                    match serde_json::from_str(raw.get()) {
                        Ok(row) => rows.data.push(row),
                        Err(e) => {
                            rows.error.get_or_insert_with(|| e.into());
                        }
                    }
                }

                Ok(rows)
            }
        }

        deserializer.deserialize_seq(RowVisitor(PhantomData))
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", bound(deserialize = "T: Deserialize<'de>"))]
struct InstrumentPage<T> {
    list: MarketRows<T>,
    next_page_cursor: Option<String>,
    #[serde(rename = "category")]
    _category: Option<BybitProductType>,
}

#[derive(Deserialize)]
struct MarketPage<T> {
    category: BybitProductType,
    list: T,
}

#[derive(Deserialize)]
struct KlinePage {
    category: BybitProductType,
    symbol: Ustr,
    list: MarketRows<BybitKline>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct OptionReferenceTicker {
    symbol: Ustr,
    #[serde(default)]
    underlying_price: Value,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SpotOrderPageRow {
    #[serde(flatten)]
    order: BybitOrder,
    #[serde(default)]
    base_price: Value,
}

impl SpotOrderPageRow {
    fn into_order(mut self) -> BybitOrder {
        // Spot reports the creation price in basePrice alongside an empty lastPriceOnCreated
        if self.order.stop_order_type == BybitStopOrderType::Stop
            && self.order.last_price_on_created.is_empty()
            && let Value::String(price) = self.base_price
        {
            self.order.last_price_on_created = price;
        }

        self.order
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct FundingPageRow {
    symbol: Ustr,
    #[serde(default)]
    funding_rate: Value,
    #[serde(default)]
    funding_rate_timestamp: Value,
}

impl From<BybitFunding> for FundingPageRow {
    fn from(row: BybitFunding) -> Self {
        Self {
            symbol: row.symbol,
            funding_rate: Value::String(row.funding_rate),
            funding_rate_timestamp: Value::String(row.funding_rate_timestamp),
        }
    }
}

impl FundingPageRow {
    fn timestamp(&self, mode: CollectionMode<'_>) -> anyhow::Result<i64> {
        let timestamp = self
            .funding_rate_timestamp
            .as_str()
            .context("invalid funding rate timestamp: expected a string")?;

        if mode.is_data_request() {
            parse_history_millis(timestamp, "funding.timestamp")
                .with_context(|| format!("invalid funding rate timestamp '{timestamp}'"))
        } else {
            timestamp.parse().map_err(Into::into)
        }
    }

    fn funding(self, mode: CollectionMode<'_>) -> anyhow::Result<BybitFunding> {
        let funding_rate: String = serde_json::from_value(self.funding_rate)?;
        if mode.is_data_request() {
            parse_decimal(&funding_rate, "funding.rate")?;
        }

        Ok(BybitFunding {
            symbol: self.symbol,
            funding_rate,
            funding_rate_timestamp: serde_json::from_value(self.funding_rate_timestamp)?,
        })
    }
}

#[derive(Default)]
pub(crate) struct FundingHistory {
    instrument: Option<InstrumentAny>,
    settlements: IndexMap<i64, Option<BybitFunding>>,
    intervals_before: Option<usize>,
}

impl FundingHistory {
    fn collect_page(
        &mut self,
        rows: impl ExactSizeIterator<Item = FundingPageRow>,
        row_error: Option<BybitHttpError>,
        symbol: &str,
        mode: CollectionMode<'_>,
    ) -> anyhow::Result<Option<i64>> {
        let mut settlements = Vec::with_capacity(rows.len());
        let mut timestamps_complete = row_error.is_none();
        let mut error = row_error.map(anyhow::Error::from);

        for row in rows {
            if let Err(e) = ensure_market_symbol(row.symbol, symbol) {
                timestamps_complete = false;
                error.get_or_insert(e);
                continue;
            }

            match row.timestamp(mode) {
                Ok(ts) => {
                    let rate = match row.funding(mode) {
                        Ok(rate) => Some(rate),
                        Err(e) => {
                            error.get_or_insert(e);
                            None
                        }
                    };

                    settlements.push((ts, rate));
                }
                Err(e) if mode.is_data_request() => {
                    timestamps_complete = false;
                    error.get_or_insert(e);
                }
                Err(_) => {}
            }
        }

        if !timestamps_complete {
            // The preceding page's oldest settlement can also border an unknown timestamp
            self.intervals_before = Some(self.settlements.len().saturating_sub(1));
        }

        settlements.sort_by_key(|(ts, _)| Reverse(*ts));
        let mut earliest = None;

        for (ts, rate) in settlements {
            match self.settlements.entry(ts) {
                Entry::Vacant(entry) => {
                    entry.insert(rate);
                    earliest = Some(ts);
                }
                Entry::Occupied(mut entry) if entry.get().is_none() => {
                    entry.insert(rate);
                }
                Entry::Occupied(_) => {}
            }
        }

        error.map_or(Ok(earliest), Err)
    }

    pub(crate) fn finish(
        self,
        result: anyhow::Result<()>,
        limit: Option<u32>,
    ) -> (Vec<FundingRateUpdate>, anyhow::Result<()>) {
        let Some(instrument) = self.instrument else {
            return (Vec::new(), result);
        };

        let limit = limit.map_or(usize::MAX, |limit| limit as usize);
        let intervals_before = self.intervals_before.unwrap_or(usize::MAX);
        let mut rates = Vec::with_capacity(self.settlements.len().min(limit));
        let mut settlements = self.settlements.into_iter().enumerate().peekable();
        let mut error = result.err();

        while rates.len() < limit
            && let Some((index, (ts, rate))) = settlements.next()
        {
            let Some(rate) = rate else { continue };

            let interval = settlements
                .peek()
                .filter(|_| index < intervals_before && rates.len() + 1 < limit)
                .map(|(_, (older_ts, _))| {
                    ts.checked_sub(*older_ts)
                        .context("funding rate interval overflowed")
                })
                .transpose();

            match interval.and_then(|interval| parse_funding_rate(&rate, &instrument, interval)) {
                Ok(rate) => rates.push(rate),
                Err(e) => {
                    error.get_or_insert(e);
                }
            }
        }

        rates.reverse();
        (rates, error.map_or(Ok(()), Err))
    }
}

/// Legacy conservative Bybit REST quota retained for source compatibility.
pub static BYBIT_REST_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(10).expect("non-zero")).expect("valid constant")
});

/// Legacy Bybit repayment quota retained for source compatibility.
pub static BYBIT_REPAY_QUOTA: LazyLock<Quota> = LazyLock::new(|| {
    Quota::per_second(NonZeroU32::new(1).expect("non-zero")).expect("valid constant")
});

#[derive(Clone, Debug, Default)]
struct MakerRebates {
    requested: bool,
    symbols: AHashSet<&'static str>,
    filtered_times: AHashMap<&'static str, i64>,
    category_time: Option<i64>,
}

impl MakerRebates {
    fn update(
        &mut self,
        key: Option<&str>,
        mut negative: AHashSet<&'static str>,
        time: Option<i64>,
    ) {
        if time < self.category_time {
            return;
        }

        if let Some(key) = key {
            let key = Ustr::from(key).as_str();
            if time < self.filtered_times.get(key).copied() {
                return;
            }

            if let Some(time) = time {
                self.filtered_times.insert(key, time);
            }

            if negative.contains(key) {
                self.symbols.insert(key);
            } else {
                self.symbols.remove(key);
            }
        } else {
            // Preserve filtered observations newer than this category snapshot.
            self.filtered_times.retain(|key, last| {
                if Some(*last) <= time {
                    return false;
                }

                if self.symbols.contains(key) {
                    negative.insert(*key);
                } else {
                    negative.remove(key);
                }

                true
            });

            self.symbols = negative;
            self.requested = true;
            self.category_time = time;
        }
    }
}

/// Raw HTTP client for low-level Bybit API operations.
///
/// This client handles request/response operations with the Bybit API,
/// returning venue-specific response types. It does not parse to Nautilus domain types.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.bybit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.bybit")
)]
#[derive(Clone)]
pub struct BybitRawHttpClient {
    base_url: String,
    demo: bool,
    redact_url: bool,
    client: Arc<ArcSwap<HttpClient>>,
    rate_limiter: BybitRateLimiter,
    credential: Option<Credential>,
    maker_rebates: Arc<AtomicMap<BybitProductType, Arc<MakerRebates>>>,
    recv_window_ms: u64,
    timeout_secs: u64,
    proxy_url: Option<String>,
    session_generation: Arc<AtomicU64>,
    retry_config: RetryConfig,
    cancellation_token: Arc<parking_lot::Mutex<CancellationToken>>,
}

#[derive(Clone, Copy)]
struct OptionPriceCheck<'a> {
    instruments: &'a AtomicMap<Ustr, InstrumentAny>,
    instrument_id: InstrumentId,
    price: Price,
}

impl OptionPriceCheck<'_> {
    fn validate(self) -> Result<(), BybitHttpError> {
        validate_option_price_in_cache(&self.instruments.load(), self.instrument_id, self.price)
            .map_err(|e| BybitHttpError::ValidationError(format!("{e:#}")))
    }
}

impl Default for BybitRawHttpClient {
    fn default() -> Self {
        Self::new(None, 60, 3, 1000, 10_000, DEFAULT_RECV_WINDOW_MS, None)
            .expect("Failed to create default BybitRawHttpClient")
    }
}

impl Debug for BybitRawHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BybitRawHttpClient))
            .field("base_url", &self.diagnostic_base_url())
            .field("has_credentials", &self.credential.is_some())
            .field("recv_window_ms", &self.recv_window_ms)
            .finish()
    }
}

impl BybitRawHttpClient {
    /// Cancels all pending HTTP requests.
    pub fn cancel_all_requests(&self) {
        self.cancellation_token.lock().cancel();
    }

    /// Replaces the cancelled token with a fresh one so subsequent
    /// requests are not immediately short-circuited.
    pub fn reset_cancellation_token(&self) {
        let mut guard = self.cancellation_token.lock();
        if guard.is_cancelled() {
            self.maker_rebates.rcu(|products| {
                for rates in products.values_mut() {
                    Arc::make_mut(rates).requested = false;
                }
            });
        }

        *guard = CancellationToken::new();
    }

    /// Returns a clone of the current cancellation token.
    pub fn cancellation_token(&self) -> CancellationToken {
        self.cancellation_token.lock().clone()
    }

    /// Creates a new [`BybitRawHttpClient`] using the default Bybit HTTP URL.
    ///
    /// # Errors
    ///
    /// Returns an error if the retry manager cannot be created.
    pub fn new(
        base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        recv_window_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, BybitHttpError> {
        let retry_config = http_retry_config(
            timeout_secs,
            max_retries,
            retry_delay_ms,
            retry_delay_max_ms,
        );

        let base_url =
            base_url.unwrap_or_else(|| bybit_http_base_url(BybitEnvironment::Mainnet).to_string());
        let demo = url_origin(&base_url) == bybit_http_base_url(BybitEnvironment::Demo);
        let redact_url = Self::redact_base_url(&base_url, None, None);
        let rate_limiter = BybitRateLimiter::for_http(&base_url, None, proxy_url.as_deref());
        let client = Self::build_http_client(timeout_secs, proxy_url.clone(), redact_url)?;
        let session_generation = rate_limiter.http_session_generation();

        Ok(Self {
            base_url,
            demo,
            redact_url,
            client: Arc::new(ArcSwap::from_pointee(client)),
            rate_limiter,
            credential: None,
            maker_rebates: Arc::default(),
            recv_window_ms,
            timeout_secs,
            proxy_url,
            session_generation: Arc::new(AtomicU64::new(session_generation)),
            retry_config,
            cancellation_token: Arc::new(parking_lot::Mutex::new(CancellationToken::new())),
        })
    }

    /// Creates a new [`BybitRawHttpClient`] configured with credentials.
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn with_credentials(
        api_key: String,
        api_secret: String,
        base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        recv_window_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, BybitHttpError> {
        let retry_config = http_retry_config(
            timeout_secs,
            max_retries,
            retry_delay_ms,
            retry_delay_max_ms,
        );

        let base_url =
            base_url.unwrap_or_else(|| bybit_http_base_url(BybitEnvironment::Mainnet).to_string());
        let demo = url_origin(&base_url) == bybit_http_base_url(BybitEnvironment::Demo);
        let credential = Credential::new(api_key, api_secret);
        let redact_url = Self::redact_base_url(
            &base_url,
            Some(credential.api_key()),
            Some(credential.api_secret_str()),
        );
        let rate_limiter =
            BybitRateLimiter::for_http(&base_url, Some(credential.api_key()), proxy_url.as_deref());
        let client = Self::build_http_client(timeout_secs, proxy_url.clone(), redact_url)?;
        let session_generation = rate_limiter.http_session_generation();

        Ok(Self {
            base_url,
            demo,
            redact_url,
            client: Arc::new(ArcSwap::from_pointee(client)),
            rate_limiter,
            credential: Some(credential),
            maker_rebates: Arc::default(),
            recv_window_ms,
            timeout_secs,
            proxy_url,
            session_generation: Arc::new(AtomicU64::new(session_generation)),
            retry_config,
            cancellation_token: Arc::new(parking_lot::Mutex::new(CancellationToken::new())),
        })
    }

    /// Creates a new [`BybitRawHttpClient`] with environment variable credential resolution.
    ///
    /// If `api_key` or `api_secret` are not provided, they will be loaded from
    /// environment variables based on the environment flags:
    /// - Demo: `BYBIT_DEMO_API_KEY`, `BYBIT_DEMO_API_SECRET`
    /// - Testnet: `BYBIT_TESTNET_API_KEY`, `BYBIT_TESTNET_API_SECRET`
    /// - Mainnet: `BYBIT_API_KEY`, `BYBIT_API_SECRET`
    ///
    /// # Errors
    ///
    /// Returns an error if the HTTP client cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn new_with_env(
        api_key: Option<String>,
        api_secret: Option<String>,
        base_url: Option<String>,
        demo: bool,
        testnet: bool,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        recv_window_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, BybitHttpError> {
        let environment = if demo {
            BybitEnvironment::Demo
        } else if testnet {
            BybitEnvironment::Testnet
        } else {
            BybitEnvironment::Mainnet
        };
        let base_url =
            Some(base_url.unwrap_or_else(|| bybit_http_base_url(environment).to_string()));
        let (key_var, secret_var) = credential_env_vars(environment);
        let key = get_or_env_var_opt(api_key, key_var);
        let secret = get_or_env_var_opt(api_secret, secret_var);
        let mut client = if let (Some(k), Some(s)) = (key, secret) {
            Self::with_credentials(
                k,
                s,
                base_url,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                recv_window_ms,
                proxy_url,
            )
        } else {
            Self::new(
                base_url,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                recv_window_ms,
                proxy_url,
            )
        }?;

        client.demo |= demo;
        Ok(client)
    }

    fn default_headers() -> HashMap<String, String> {
        let mut headers: HashMap<String, String> =
            create_standard_nautilus_headers().into_iter().collect();
        headers.insert(
            "X-Referer".to_string(),
            BYBIT_NAUTILUS_BROKER_ID.to_string(),
        );
        headers
    }

    fn redact_base_url(base_url: &str, api_key: Option<&str>, api_secret: Option<&str>) -> bool {
        diagnostic_origin(base_url, api_key, api_secret) == REDACTED
    }

    fn diagnostic_base_url(&self) -> String {
        if self.redact_url {
            return REDACTED.to_string();
        }

        let api_key = self.credential.as_ref().map(Credential::api_key);
        let api_secret = self.credential.as_ref().map(Credential::api_secret_str);
        diagnostic_origin(&self.base_url, api_key, api_secret)
    }

    pub(crate) fn apply_diagnostic_redaction(
        &mut self,
        api_key: Option<&str>,
        api_secret: Option<&str>,
    ) -> Result<(), BybitHttpError> {
        if self.redact_url || !Self::redact_base_url(&self.base_url, api_key, api_secret) {
            return Ok(());
        }

        self.redact_url = true;
        let client = Self::build_http_client(self.timeout_secs, self.proxy_url.clone(), true)?;
        self.client.store(Arc::new(client));
        Ok(())
    }

    fn build_http_client(
        timeout_secs: u64,
        proxy_url: Option<String>,
        redact_url: bool,
    ) -> Result<HttpClient, BybitHttpError> {
        HttpClient::builder()
            .redirect_policy(HttpRedirectPolicy::Reject)
            .headers(
                create_standard_nautilus_headers()
                    .into_iter()
                    .collect::<HashMap<_, _>>(),
            )
            .header_keys(vec![
                BYBIT_RATE_LIMIT_HEADER.to_string(),
                BYBIT_RATE_LIMIT_STATUS_HEADER.to_string(),
                BYBIT_RATE_LIMIT_RESET_HEADER.to_string(),
            ])
            .timeout_secs(timeout_secs)
            .maybe_proxy_url(proxy_url)
            .redact_url(redact_url)
            .rate_limiters(Vec::new())
            .build()
            .map_err(|e| BybitHttpError::NetworkError(format!("Failed to create HTTP client: {e}")))
    }

    fn refresh_http_session(&self, generation: u64) -> Result<(), BybitHttpError> {
        let current = self.session_generation.load(Ordering::Acquire);
        if current == generation {
            return Ok(());
        }

        let client =
            Self::build_http_client(self.timeout_secs, self.proxy_url.clone(), self.redact_url)?;
        self.client.store(Arc::new(client));
        self.session_generation.store(generation, Ordering::Release);
        Ok(())
    }

    fn request_rate_limit(
        endpoint: &str,
        payload: Option<&str>,
    ) -> (Option<BybitProductType>, u32) {
        let category = category_from_payload(payload);
        let weight = if endpoint.ends_with("-batch") {
            let order_count = payload
                .and_then(|payload| serde_json::from_str::<serde_json::Value>(payload).ok())
                .and_then(|value| value.get("request")?.as_array().map(Vec::len))
                .unwrap_or(1);
            category.map_or(1, |category| batch_weight(category, order_count))
        } else {
            1
        };
        (category, weight)
    }

    fn observe_rate_limit_headers(
        &self,
        endpoint: &str,
        category: Option<BybitProductType>,
        headers: &HashMap<String, String>,
    ) {
        let Some(limit) = headers
            .get(BYBIT_RATE_LIMIT_HEADER)
            .and_then(|value| value.parse::<u32>().ok())
        else {
            return;
        };
        let Some(remaining) = headers
            .get(BYBIT_RATE_LIMIT_STATUS_HEADER)
            .and_then(|value| value.parse::<u32>().ok())
        else {
            return;
        };
        let reset_timestamp_ms = headers
            .get(BYBIT_RATE_LIMIT_RESET_HEADER)
            .and_then(|value| value.parse::<i64>().ok());
        self.rate_limiter
            .observe_account(endpoint, category, limit, remaining, reset_timestamp_ms);
    }

    fn is_rate_limit_403(status: u16, body: &str) -> bool {
        status == 403 && body.to_ascii_lowercase().contains("access too frequent")
    }

    fn sign_request(
        &self,
        timestamp: &str,
        params: Option<&str>,
    ) -> Result<HashMap<String, String>, BybitHttpError> {
        let credential = self
            .credential
            .as_ref()
            .ok_or(BybitHttpError::MissingCredentials)?;

        let signature = credential.sign_with_payload(timestamp, self.recv_window_ms, params);

        let mut headers = HashMap::new();
        headers.insert(
            "X-BAPI-API-KEY".to_string(),
            credential.api_key().to_string(),
        );
        headers.insert("X-BAPI-TIMESTAMP".to_string(), timestamp.to_string());
        headers.insert("X-BAPI-SIGN".to_string(), signature);
        headers.insert(
            "X-BAPI-RECV-WINDOW".to_string(),
            self.recv_window_ms.to_string(),
        );

        Ok(headers)
    }

    async fn send_request<T: DeserializeOwned + BybitResponseCheck, P: Serialize>(
        &self,
        method: Method,
        endpoint: &str,
        params: Option<&P>,
        body: Option<Vec<u8>>,
        authenticate: bool,
    ) -> Result<T, BybitHttpError> {
        self.dispatch(method, endpoint, params, body, authenticate, true, None)
            .await
    }

    async fn get_market<T: DeserializeOwned + BybitResponseCheck, P: Serialize>(
        &self,
        endpoint: &str,
        params: &P,
    ) -> Result<T, BybitHttpError> {
        self.send_request(Method::GET, endpoint, Some(params), None, false)
            .await
    }

    async fn send_request_once<T: DeserializeOwned + BybitResponseCheck, P: Serialize>(
        &self,
        method: Method,
        endpoint: &str,
        params: Option<&P>,
        body: Option<Vec<u8>>,
        authenticate: bool,
    ) -> Result<T, BybitHttpError> {
        self.dispatch(method, endpoint, params, body, authenticate, false, None)
            .await
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "option price validation applies only to domain orders"
    )]
    async fn dispatch<T: DeserializeOwned + BybitResponseCheck, P: Serialize>(
        &self,
        method: Method,
        endpoint: &str,
        params: Option<&P>,
        body: Option<Vec<u8>>,
        authenticate: bool,
        retry: bool,
        option_price_check: Option<OptionPriceCheck<'_>>,
    ) -> Result<T, BybitHttpError> {
        let endpoint = endpoint.to_string();
        let url = format!("{}{endpoint}", self.base_url);
        let method_clone = method.clone();
        let body_clone = body.clone();

        // Serialize params before closure to avoid reference lifetime issues
        let params_str = if method == Method::GET {
            params
                .map(serde_urlencoded::to_string)
                .transpose()
                .map_err(|e| {
                    BybitHttpError::JsonError(format!("Failed to serialize params: {e}"))
                })?
        } else {
            None
        };

        let operation = || {
            let url = url.clone();
            let method = method_clone.clone();
            let body = body_clone.clone();
            let endpoint = endpoint.clone();
            let params_str = params_str.clone();

            async move {
                let full_url = if let Some(ref query) = params_str {
                    if query.is_empty() {
                        url
                    } else {
                        format!("{url}?{query}")
                    }
                } else {
                    url
                };

                let sign_payload = if method == Method::GET {
                    params_str.as_deref()
                } else {
                    body.as_ref()
                        .and_then(|body| std::str::from_utf8(body).ok())
                };
                let (category, weight) = Self::request_rate_limit(&endpoint, sign_payload);

                let generation = self.rate_limiter.http_session_generation();
                self.refresh_http_session(generation)?;
                self.rate_limiter
                    .acquire_http(&endpoint, category, weight, authenticate)
                    .await
                    .map_err(BybitHttpError::ValidationError)?;
                let generation = self.rate_limiter.http_session_generation();
                self.refresh_http_session(generation)?;

                let mut headers = Self::default_headers();
                if endpoint == "/v5/order/create"
                    && let Some(body) = body.as_deref()
                    && let Ok(order) = serde_json::from_slice::<serde_json::Value>(body)
                    && order["orderType"] == "Limit"
                    && let Ok(category) = BybitProductType::deserialize(&order["category"])
                    && let Some(symbol) = order["symbol"].as_str()
                    && self.has_maker_rebate(category, symbol)
                {
                    headers.remove("X-Referer");
                }

                if authenticate {
                    let timestamp = get_atomic_clock_realtime().get_time_ms().to_string();
                    let auth_headers = self.sign_request(&timestamp, sign_payload)?;
                    headers.extend(auth_headers);
                }

                if method == Method::POST || method == Method::PUT {
                    headers.insert("Content-Type".to_string(), "application/json".to_string());
                }

                option_price_check
                    .map(OptionPriceCheck::validate)
                    .transpose()?;

                let response = self
                    .client
                    .load()
                    .request(method, full_url, None, Some(headers), body, None, None)
                    .await?;

                self.observe_rate_limit_headers(&endpoint, category, &response.headers);
                if !response.status.is_success() {
                    return Err(self.http_status_error(
                        &endpoint,
                        response.status.as_u16(),
                        &response.body,
                    ));
                }

                // Try to deserialize into the target type
                match serde_json::from_slice::<T>(&response.body) {
                    Ok(result) => {
                        // Check for API-level errors
                        if result.ret_code() != 0 {
                            return Err(Self::api_error(
                                &endpoint,
                                result.ret_code(),
                                result.ret_msg().to_string(),
                                &response.body,
                            ));
                        }
                        Ok(result)
                    }
                    Err(json_err) => Err(Self::api_error_from_body(&endpoint, &response.body)
                        .unwrap_or_else(|| json_err.into())),
                }
            }
        };

        // Writes are sent once. No POST in this client has a proven idempotency
        // key that covers a later retry, including a withdraw requestId.
        let retry = retry && Self::method_may_retry(&method);
        let should_retry = |e: &BybitHttpError| retry && should_retry_http(e);

        let create_error = |error: RetryError| -> BybitHttpError {
            match error {
                RetryError::Canceled => {
                    BybitHttpError::Canceled("Adapter disconnecting or shutting down".to_string())
                }
                error => BybitHttpError::NetworkError(error.to_string()),
            }
        };

        let token = self.cancellation_token();
        let retry_config = self.endpoint_retry_config(&endpoint);
        RetryManager::new(retry_config)
            .invocation(endpoint.as_str(), operation, should_retry, create_error)
            .cancellation_token(&token)
            .execute()
            .await
    }

    fn endpoint_retry_config(&self, endpoint: &str) -> RetryConfig {
        let mut retry_config = self.retry_config.clone();

        if endpoint == BYBIT_WITHDRAWAL_RECORDS_ENDPOINT {
            // A full quota wait can consume the standard attempt timeout
            let timeout_ms = retry_config
                .operation_timeout_ms
                .map(|timeout| timeout.saturating_add(BYBIT_WITHDRAWAL_RECORDS_WINDOW_MS));
            retry_config.operation_timeout_ms = timeout_ms;
            retry_config.max_elapsed_ms = retry_config.max_elapsed_ms.max(timeout_ms);
        }

        retry_config
    }

    fn http_status_error(&self, endpoint: &str, status: u16, body: &[u8]) -> BybitHttpError {
        let body_text = String::from_utf8_lossy(body);
        if Self::is_rate_limit_403(status, &body_text) {
            let generation = self.rate_limiter.reset_http_sessions();
            if let Err(e) = self.refresh_http_session(generation) {
                return e;
            }
        } else if endpoint == BYBIT_SET_MARGIN_MODE
            && let Some(error) = Self::api_error_from_body(endpoint, body)
        {
            return error;
        }

        BybitHttpError::UnexpectedStatus {
            status,
            body: body_text.into_owned(),
        }
    }

    fn api_error_from_body(endpoint: &str, body: &[u8]) -> Option<BybitHttpError> {
        let error = serde_json::from_slice::<BybitErrorCheck>(body).ok()?;
        (error.ret_code != 0)
            .then(|| Self::api_error(endpoint, error.ret_code, error.ret_msg, body))
    }

    fn api_error(
        endpoint: &str,
        error_code: i64,
        mut message: String,
        body: &[u8],
    ) -> BybitHttpError {
        if endpoint == BYBIT_SET_MARGIN_MODE {
            let mut details = String::new();

            if let Ok(response) = serde_json::from_slice::<BybitSetMarginModeResponse>(body) {
                for reason in response.result.reasons {
                    let _ = write!(details, "; {}: {}", reason.reason_code, reason.reason_msg);
                }
            }

            log::error!(
                "Bybit rejected the account margin mode request with code {error_code}{details}"
            );
            message.push_str(&details);
        }

        BybitHttpError::BybitError {
            error_code: error_code as i32,
            message,
        }
    }

    fn method_may_retry(method: &Method) -> bool {
        matches!(method, &Method::GET | &Method::HEAD)
    }

    /// Fetches the current server time from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/time>
    pub async fn get_server_time(&self) -> Result<BybitServerTimeResponse, BybitHttpError> {
        self.send_request::<_, ()>(Method::GET, "/v5/market/time", None, None, false)
            .await
    }

    /// Fetches instrument information from Bybit for a given product category.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments<T: DeserializeOwned + BybitResponseCheck>(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<T, BybitHttpError> {
        self.get_market(BYBIT_INSTRUMENTS_INFO, params).await
    }

    /// Fetches spot instrument information from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments_spot(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<BybitInstrumentSpotResponse, BybitHttpError> {
        self.get_instruments(params).await
    }

    /// Fetches linear instrument information from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments_linear(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<BybitInstrumentLinearResponse, BybitHttpError> {
        self.get_instruments(params).await
    }

    /// Fetches inverse instrument information from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments_inverse(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<BybitInstrumentInverseResponse, BybitHttpError> {
        self.get_instruments(params).await
    }

    /// Fetches option instrument information from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments_option(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<BybitInstrumentOptionResponse, BybitHttpError> {
        self.get_instruments(params).await
    }

    /// Fetches kline/candlestick data from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/kline>
    pub async fn get_klines(
        &self,
        params: &BybitKlinesParams,
    ) -> Result<BybitKlinesResponse, BybitHttpError> {
        self.get_market(BYBIT_KLINE, params).await
    }

    /// Fetches recent trades from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/recent-trade>
    pub async fn get_recent_trades(
        &self,
        params: &BybitTradesParams,
    ) -> Result<BybitTradesResponse, BybitHttpError> {
        self.get_market(BYBIT_RECENT_TRADES, params).await
    }

    /// Fetches funding data from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/history-fund-rate>
    pub async fn get_funding_history(
        &self,
        params: &BybitFundingParams,
    ) -> Result<BybitFundingResponse, BybitHttpError> {
        self.get_market(BYBIT_FUNDING_HISTORY, params).await
    }

    /// Fetches orderbook from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/orderbook>
    pub async fn get_orderbook(
        &self,
        params: &BybitOrderbookParams,
    ) -> Result<BybitOrderbookResponse, BybitHttpError> {
        self.send_request(
            Method::GET,
            "/v5/market/orderbook",
            Some(params),
            None,
            false,
        )
        .await
    }

    /// Fetches open orders (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # Panics
    ///
    /// Panics if the parameter builder fails (should never happen with valid inputs).
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/order/open-order>
    #[expect(clippy::too_many_arguments)]
    pub async fn get_open_orders(
        &self,
        category: BybitProductType,
        symbol: Option<String>,
        base_coin: Option<String>,
        settle_coin: Option<String>,
        order_id: Option<String>,
        order_link_id: Option<String>,
        open_only: Option<BybitOpenOnly>,
        order_filter: Option<BybitOrderFilter>,
        limit: Option<u32>,
        cursor: Option<String>,
    ) -> Result<BybitOpenOrdersResponse, BybitHttpError> {
        let mut builder = BybitOpenOrdersParamsBuilder::default();
        builder.category(category);

        if let Some(s) = symbol {
            builder.symbol(s);
        }

        if let Some(bc) = base_coin {
            builder.base_coin(bc);
        }

        if let Some(sc) = settle_coin {
            builder.settle_coin(sc);
        }

        if let Some(oi) = order_id {
            builder.order_id(oi);
        }

        if let Some(ol) = order_link_id {
            builder.order_link_id(ol);
        }

        if let Some(oo) = open_only {
            builder.open_only(oo);
        }

        if let Some(of) = order_filter {
            builder.order_filter(of);
        }

        if let Some(l) = limit {
            builder.limit(l);
        }

        if let Some(c) = cursor {
            builder.cursor(c);
        }

        let params = builder
            .build()
            .expect("Failed to build BybitOpenOrdersParams");

        self.send_request(Method::GET, BYBIT_ORDER_REALTIME, Some(&params), None, true)
            .await
    }

    async fn get_order_history(
        &self,
        params: &BybitOrderHistoryParams,
        terminal: bool,
    ) -> anyhow::Result<BybitCursorList<BybitOrder>> {
        let category = params.category;

        let response = if terminal {
            anyhow::ensure!(!self.demo, BybitDemoTerminalHistoryUnavailable);

            let params = BybitTerminalOrderHistoryParams {
                history: params,
                order_status: BYBIT_ORDER_HISTORY_TERMINAL_STATUSES,
            };

            self.get_order_page(BYBIT_ORDER_HISTORY, category, &params)
                .await
        } else {
            self.get_order_page(BYBIT_ORDER_HISTORY, category, params)
                .await
        }?;

        Ok(response)
    }

    async fn get_order_page<P: Serialize>(
        &self,
        endpoint: &str,
        category: BybitProductType,
        params: &P,
    ) -> Result<BybitCursorList<BybitOrder>, BybitHttpError> {
        if !category.is_spot() {
            let response: BybitCursorListResponse<BybitOrder> = self
                .send_request(Method::GET, endpoint, Some(params), None, true)
                .await?;
            return Ok(response.result);
        }

        let response: BybitCursorListResponse<SpotOrderPageRow> = self
            .send_request(Method::GET, endpoint, Some(params), None, true)
            .await?;
        let page = response.result;
        if let Some(category) = page.category
            && !category.is_spot()
        {
            return Err(BybitHttpError::ValidationError(format!(
                "Expected Spot order page, received {category:?}"
            )));
        }

        Ok(BybitCursorList {
            list: page
                .list
                .into_iter()
                .map(SpotOrderPageRow::into_order)
                .collect(),
            next_page_cursor: page.next_page_cursor,
            category: page.category,
        })
    }

    /// Places a new order (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/order/create-order>
    pub async fn place_order(
        &self,
        request: &serde_json::Value,
    ) -> Result<BybitPlaceOrderResponse, BybitHttpError> {
        let body = serde_json::to_vec(request)?;
        self.send_order_request("/v5/order/create", body, None)
            .await
    }

    async fn send_order_request(
        &self,
        endpoint: &str,
        body: Vec<u8>,
        option_price_check: Option<OptionPriceCheck<'_>>,
    ) -> Result<BybitPlaceOrderResponse, BybitHttpError> {
        self.dispatch::<_, ()>(
            Method::POST,
            endpoint,
            None,
            Some(body),
            true,
            false,
            option_price_check,
        )
        .await
    }

    /// Fetches wallet balance (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/wallet-balance>
    pub async fn get_wallet_balance(
        &self,
        params: &BybitWalletBalanceParams,
    ) -> Result<BybitWalletBalanceResponse, BybitHttpError> {
        self.send_request(
            Method::GET,
            "/v5/account/wallet-balance",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches account information (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/account-info>
    pub async fn get_account_info(&self) -> Result<BybitAccountInfoResponse, BybitHttpError> {
        self.send_request::<_, ()>(Method::GET, "/v5/account/info", None, None, true)
            .await
    }

    /// Fetches account details (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/apikey-info>
    pub async fn get_account_details(&self) -> Result<BybitAccountDetailsResponse, BybitHttpError> {
        self.send_request::<_, ()>(Method::GET, "/v5/user/query-api", None, None, true)
            .await
    }

    fn has_maker_rebate(&self, category: BybitProductType, symbol: &str) -> bool {
        let snapshot = self.maker_rebates.load();
        let rates = snapshot.get(&category);
        if !rates.is_some_and(|rates| rates.requested) {
            self.start_fee_rate_request(category);
        }

        let key = if category == BybitProductType::Option {
            symbol.split_once('-').map_or(symbol, |(base, _)| base)
        } else {
            symbol
        };

        rates.is_some_and(|rates| rates.symbols.contains(key))
    }

    fn start_fee_rate_request(&self, category: BybitProductType) {
        let (token, first_request) = self.fee_rate_session(category);
        if !first_request {
            return;
        }

        let client = self.clone();

        get_runtime().spawn(async move {
            let params = BybitFeeRateParams {
                category,
                ..Default::default()
            };

            if let Err(e) = client.get_fee_rate_for_session(&params, &token).await {
                log::debug!("Failed to load {category:?} maker fees: {e}");
            }
        });
    }

    fn fee_rate_session(&self, category: BybitProductType) -> (CancellationToken, bool) {
        let session = self.cancellation_token.lock();
        let first_request = !self
            .maker_rebates
            .load()
            .get(&category)
            .is_some_and(|rates| rates.requested);

        if first_request {
            self.maker_rebates.rcu(|products| {
                Arc::make_mut(products.entry(category).or_default()).requested = true;
            });
        }

        (session.clone(), first_request)
    }

    /// Modifies a sub-account API key (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/modify-sub-apikey>
    pub async fn update_sub_api_key(
        &self,
        params: &BybitUpdateSubApiParams,
    ) -> Result<BybitUpdateSubApiResponse, BybitHttpError> {
        let body = serde_json::to_vec(params)?;
        self.send_request::<_, ()>(
            Method::POST,
            "/v5/user/update-sub-api",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Modifies the master API key that issued the request (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/modify-master-apikey>
    pub async fn update_master_api_key(
        &self,
        params: &BybitUpdateMasterApiParams,
    ) -> Result<BybitUpdateMasterApiResponse, BybitHttpError> {
        let body = serde_json::to_vec(params)?;
        self.send_request::<_, ()>(Method::POST, "/v5/user/update-api", None, Some(body), true)
            .await
    }

    /// Fetches the sub-account list (up to 1000 rows, non-paginated).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/subuid-list>
    pub async fn get_sub_members(&self) -> Result<BybitSubMembersResponse, BybitHttpError> {
        self.send_request::<_, ()>(Method::GET, "/v5/user/query-sub-members", None, None, true)
            .await
    }

    /// Fetches a cursor-paginated sub-account list (`/v5/user/submembers`).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/page-subuid>
    pub async fn get_sub_members_paged(
        &self,
        params: &BybitSubMembersPageParams,
    ) -> Result<BybitSubMembersPagedResponse, BybitHttpError> {
        self.send_request(Method::GET, "/v5/user/submembers", Some(params), None, true)
            .await
    }

    /// Fetches fund-custodial sub-accounts (`/v5/user/escrow_sub_members`).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/fund-subuid-list>
    pub async fn get_escrow_sub_members(
        &self,
        params: &BybitSubMembersPageParams,
    ) -> Result<BybitEscrowSubMembersResponse, BybitHttpError> {
        self.send_request(
            Method::GET,
            "/v5/user/escrow_sub_members",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches all API keys belonging to a given sub-account.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/list-sub-apikeys>
    pub async fn get_sub_api_keys(
        &self,
        params: &BybitSubApiKeysParams,
    ) -> Result<BybitSubApiKeysResponse, BybitHttpError> {
        self.send_request(
            Method::GET,
            "/v5/user/sub-apikeys",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches every sub-account page via `/v5/user/submembers` and returns the
    /// flattened list. Walks the cursor until Bybit signals end-of-pages.
    ///
    /// # Errors
    ///
    /// Returns an error if any page request fails or the response cannot be parsed.
    pub async fn fetch_all_sub_members_paged(
        &self,
        page_size: Option<u32>,
    ) -> Result<Vec<BybitSubMember>, BybitHttpError> {
        let mut members = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let params = BybitSubMembersPageParams {
                page_size,
                next_cursor: cursor.take(),
            };
            let mut page = self.get_sub_members_paged(&params).await?;
            let next = page.result.continuation_cursor().map(str::to_owned);
            members.append(&mut page.result.sub_members);

            match next {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }

        Ok(members)
    }

    /// Fetches every fund-custodial page via `/v5/user/escrow_sub_members` and
    /// returns the flattened list. Walks the cursor until Bybit signals
    /// end-of-pages.
    ///
    /// # Errors
    ///
    /// Returns an error if any page request fails or the response cannot be parsed.
    pub async fn fetch_all_escrow_sub_members(
        &self,
        page_size: Option<u32>,
    ) -> Result<Vec<BybitSubMember>, BybitHttpError> {
        let mut members = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let params = BybitSubMembersPageParams {
                page_size,
                next_cursor: cursor.take(),
            };
            let mut page = self.get_escrow_sub_members(&params).await?;
            let next = page.result.continuation_cursor().map(str::to_owned);
            members.append(&mut page.result.sub_members);

            match next {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }

        Ok(members)
    }

    /// Fetches every page of sub-account API keys for `sub_member_id` and
    /// returns the flattened list. Walks the cursor until Bybit signals
    /// end-of-pages.
    ///
    /// # Errors
    ///
    /// Returns an error if any page request fails or the response cannot be parsed.
    pub async fn fetch_all_sub_api_keys(
        &self,
        sub_member_id: impl Into<String>,
        limit: Option<u32>,
    ) -> Result<Vec<BybitSubApiKeyInfo>, BybitHttpError> {
        let sub_member_id = sub_member_id.into();
        let mut keys = Vec::new();
        let mut cursor: Option<String> = None;

        loop {
            let params = BybitSubApiKeysParams {
                sub_member_id: sub_member_id.clone(),
                limit,
                cursor: cursor.take(),
            };
            let mut page = self.get_sub_api_keys(&params).await?;
            let next = page.result.continuation_cursor().map(str::to_owned);
            keys.append(&mut page.result.keys);

            match next {
                Some(c) => cursor = Some(c),
                None => break,
            }
        }

        Ok(keys)
    }

    /// Fetches trading fee rates for symbols.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/fee-rate>
    pub async fn get_fee_rate(
        &self,
        params: &BybitFeeRateParams,
    ) -> Result<BybitFeeRateResponse, BybitHttpError> {
        self.get_fee_rate_for_session(params, &self.cancellation_token())
            .await
    }

    async fn get_fee_rate_for_session(
        &self,
        params: &BybitFeeRateParams,
        token: &CancellationToken,
    ) -> Result<BybitFeeRateResponse, BybitHttpError> {
        let response: BybitFeeRateResponse = tokio::select! {
            biased;
            () = token.cancelled() => return Err(BybitHttpError::Canceled("Bybit fee lookup canceled".to_string())),
            response = self.send_request(Method::GET, "/v5/account/fee-rate", Some(params), None, true) => response?,
        };

        let negative: AHashSet<_> = response
            .result
            .list
            .iter()
            .filter_map(|row| {
                let key = if params.category == BybitProductType::Option {
                    row.base_coin?
                } else {
                    row.symbol
                };

                (!key.is_empty()
                    && row
                        .maker_fee_rate
                        .parse::<Decimal>()
                        .is_ok_and(|rate| rate < Decimal::ZERO))
                .then_some(key.as_str())
            })
            .collect();

        let _session = self.cancellation_token.lock();

        if token.is_cancelled() {
            return Err(BybitHttpError::Canceled(
                "Bybit fee lookup canceled".to_string(),
            ));
        }

        let key = params.symbol.as_deref().or(params.base_coin.as_deref());
        // The session lock serializes publication with resets and other fee requests.
        let mut products = (**self.maker_rebates.load()).clone();
        let rebates = Arc::make_mut(products.entry(params.category).or_default());
        rebates.update(key, negative, response.time);
        self.maker_rebates.store(products);

        Ok(response)
    }

    /// Sets the margin mode for the account.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # Panics
    ///
    /// Panics if required parameters are not provided (should not happen with current implementation).
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/set-margin-mode>
    pub async fn set_margin_mode(
        &self,
        margin_mode: BybitMarginMode,
    ) -> Result<BybitSetMarginModeResponse, BybitHttpError> {
        let params = BybitSetMarginModeParamsBuilder::default()
            .set_margin_mode(margin_mode)
            .build()
            .expect("Failed to build BybitSetMarginModeParams");

        let body = serde_json::to_vec(&params)?;
        self.send_request::<_, ()>(Method::POST, BYBIT_SET_MARGIN_MODE, None, Some(body), true)
            .await
    }

    /// Sets leverage for a symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # Panics
    ///
    /// Panics if required parameters are not provided (should not happen with current implementation).
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/position/leverage>
    pub async fn set_leverage(
        &self,
        product_type: BybitProductType,
        symbol: &str,
        buy_leverage: &str,
        sell_leverage: &str,
    ) -> Result<BybitSetLeverageResponse, BybitHttpError> {
        let params = BybitSetLeverageParamsBuilder::default()
            .category(product_type)
            .symbol(symbol.to_string())
            .buy_leverage(buy_leverage.to_string())
            .sell_leverage(sell_leverage.to_string())
            .build()
            .expect("Failed to build BybitSetLeverageParams");

        let body = serde_json::to_vec(&params)?;
        self.send_request::<_, ()>(
            Method::POST,
            "/v5/position/set-leverage",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Switches position mode for a product type.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # Panics
    ///
    /// Panics if required parameters are not provided (should not happen with current implementation).
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/position/position-mode>
    pub async fn switch_mode(
        &self,
        product_type: BybitProductType,
        mode: BybitPositionMode,
        symbol: Option<String>,
        coin: Option<String>,
    ) -> Result<BybitSwitchModeResponse, BybitHttpError> {
        let mut builder = BybitSwitchModeParamsBuilder::default();
        builder.category(product_type);
        builder.mode(mode);

        if let Some(s) = symbol {
            builder.symbol(s);
        }

        if let Some(c) = coin {
            builder.coin(c);
        }

        let params = builder
            .build()
            .expect("Failed to build BybitSwitchModeParams");

        let body = serde_json::to_vec(&params)?;
        self.send_request::<_, ()>(
            Method::POST,
            "/v5/position/switch-mode",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Sets trading stop parameters including trailing stops.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/position/trading-stop>
    pub async fn set_trading_stop(
        &self,
        params: &BybitSetTradingStopParams,
    ) -> Result<BybitSetTradingStopResponse, BybitHttpError> {
        let body = serde_json::to_vec(params)?;
        self.send_request::<_, ()>(
            Method::POST,
            "/v5/position/trading-stop",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Manually borrows coins for margin trading.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - Insufficient collateral for the borrow.
    ///
    /// # Panics
    ///
    /// Panics if the parameter builder fails (should never happen with valid inputs).
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/borrow>
    pub async fn borrow(
        &self,
        coin: &str,
        amount: &str,
    ) -> Result<BybitBorrowResponse, BybitHttpError> {
        let params = BybitBorrowParamsBuilder::default()
            .coin(coin.to_string())
            .amount(amount.to_string())
            .build()
            .expect("Failed to build BybitBorrowParams");

        let body = serde_json::to_vec(&params)?;
        self.send_request::<_, ()>(Method::POST, "/v5/account/borrow", None, Some(body), true)
            .await
    }

    /// Manually repays borrowed coins without asset conversion.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - Called during the hourly interest-calculation window (mm:04:00-mm:05:30 UTC each hour).
    /// - Insufficient spot balance for repayment.
    ///
    /// # Panics
    ///
    /// Panics if the parameter builder fails (should never happen with valid inputs).
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/no-convert-repay>
    pub async fn no_convert_repay(
        &self,
        coin: &str,
        amount: Option<&str>,
    ) -> Result<BybitNoConvertRepayResponse, BybitHttpError> {
        let mut builder = BybitNoConvertRepayParamsBuilder::default();
        builder.coin(coin.to_string());

        if let Some(amt) = amount {
            builder.amount(amt.to_string());
        }

        let params = builder
            .build()
            .expect("Failed to build BybitNoConvertRepayParams");

        if let Ok(params_json) = serde_json::to_string(&params) {
            log::debug!("Repay request params: {params_json}");
        }

        let body = serde_json::to_vec(&params)?;
        let result = self
            .send_request::<_, ()>(
                Method::POST,
                "/v5/account/no-convert-repay",
                None,
                Some(body),
                true,
            )
            .await;

        if let Err(ref e) = result
            && let Ok(params_json) = serde_json::to_string(&params)
        {
            log::debug!("Repay request failed with params {params_json}: {e}");
        }

        result
    }

    /// Manually repays borrowed coins, converting other assets if required.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - Called during the hourly interest-calculation window (mm:04:00-mm:05:30 UTC each hour).
    /// - Insufficient balance for repayment.
    ///
    /// # Panics
    ///
    /// Panics if the parameter builder fails (should never happen with valid inputs).
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/repay>
    pub async fn repay(
        &self,
        coin: Option<&str>,
        amount: Option<&str>,
    ) -> Result<BybitRepayResponse, BybitHttpError> {
        let mut builder = BybitRepayParamsBuilder::default();

        if let Some(coin) = coin {
            builder.coin(coin.to_string());
        }

        if let Some(amt) = amount {
            builder.amount(amt.to_string());
        }

        let params = builder.build().expect("Failed to build BybitRepayParams");

        if let Ok(params_json) = serde_json::to_string(&params) {
            log::debug!("Repay request params: {params_json}");
        }

        let body = serde_json::to_vec(&params)?;
        let result = self
            .send_request::<_, ()>(Method::POST, "/v5/account/repay", None, Some(body), true)
            .await;

        if let Err(ref e) = result
            && let Ok(params_json) = serde_json::to_string(&params)
        {
            log::debug!("Repay request failed with params {params_json}: {e}");
        }

        result
    }

    /// Withdraws coins from the account.
    ///
    /// The request is sent once. Bybit's `requestId` is a client identifier, not
    /// a proven duplicate-detection window, so it is not a retry key.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API key lacks withdrawal permission or is not a master UID key.
    /// - The address is not in the account's withdrawal address book.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/asset/withdraw>
    pub async fn withdraw(
        &self,
        params: &BybitWithdrawParams,
    ) -> Result<BybitWithdrawResponse, BybitHttpError> {
        let body = serde_json::to_vec(params)?;
        self.send_request_once::<_, ()>(
            Method::POST,
            "/v5/asset/withdraw/create",
            None,
            Some(body),
            true,
        )
        .await
    }

    /// Fetches withdrawal records.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/asset/withdraw/withdraw-record>
    pub async fn get_withdrawal_records(
        &self,
        params: &BybitWithdrawalRecordsParams,
    ) -> Result<BybitWithdrawalRecordsResponse, BybitHttpError> {
        self.send_request(
            Method::GET,
            BYBIT_WITHDRAWAL_RECORDS_ENDPOINT,
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches every page of withdrawal records matching `params` and returns
    /// the flattened list. Walks the cursor until Bybit signals end-of-pages.
    ///
    /// # Errors
    ///
    /// Returns an error if any page request fails or the response cannot be parsed.
    pub async fn fetch_all_withdrawal_records(
        &self,
        params: &BybitWithdrawalRecordsParams,
    ) -> Result<Vec<BybitWithdrawalRecord>, BybitHttpError> {
        let mut params = params.clone();
        let mut records = Vec::new();
        let mut cursor_walk = CursorWalk::default();

        loop {
            let mut page = self.get_withdrawal_records(&params).await?;
            records.append(&mut page.result.rows);

            let next = cursor_walk
                .advance(
                    BYBIT_WITHDRAWAL_RECORDS_ENDPOINT,
                    page.result.next_page_cursor.take(),
                )
                .map_err(|e| BybitHttpError::ValidationError(e.to_string()))?;

            match next {
                Some(c) => params.cursor = Some(c),
                None => break,
            }
        }

        Ok(records)
    }

    /// Fetches one page of the unified account transaction log.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/transaction-log>
    pub async fn get_transaction_log(
        &self,
        params: &BybitTransactionLogParams,
    ) -> Result<BybitTransactionLogResponse, BybitHttpError> {
        self.send_request(
            Method::GET,
            "/v5/account/transaction-log",
            Some(params),
            None,
            true,
        )
        .await
    }

    /// Fetches every page of the transaction log matching `params` and returns the flattened
    /// entries in the order Bybit returns them. Walks the cursor until Bybit signals end-of-pages.
    ///
    /// # Errors
    ///
    /// Returns an error if any page request fails, the response cannot be parsed, or the cursor
    /// stops advancing or repeats. A cursor in `params` is the starting page, so a response that
    /// returns it again counts as not advancing.
    pub async fn fetch_all_transaction_log(
        &self,
        params: &BybitTransactionLogParams,
    ) -> Result<Vec<BybitTransactionLog>, BybitHttpError> {
        let mut params = params.clone();
        let mut entries = Vec::new();
        let mut cursor_walk = CursorWalk::starting_at(params.cursor.as_deref());

        loop {
            let mut page = self.get_transaction_log(&params).await?;
            entries.append(&mut page.result.list);

            let next = cursor_walk
                .advance(
                    "/v5/account/transaction-log",
                    page.result.next_page_cursor.take(),
                )
                .map_err(|e| BybitHttpError::ValidationError(e.to_string()))?;

            match next {
                Some(c) => params.cursor = Some(c),
                None => break,
            }
        }

        Ok(entries)
    }

    /// Fetches tickers for market data.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/tickers>
    pub async fn get_tickers<T: DeserializeOwned + BybitResponseCheck>(
        &self,
        params: &BybitTickersParams,
    ) -> Result<T, BybitHttpError> {
        self.send_request(Method::GET, "/v5/market/tickers", Some(params), None, false)
            .await
    }

    /// Fetches trade execution history (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or the response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/order/execution>
    pub async fn get_trade_history(
        &self,
        params: &BybitTradeHistoryParams,
    ) -> Result<BybitTradeHistoryResponse, BybitHttpError> {
        self.send_request(Method::GET, BYBIT_EXECUTION_LIST, Some(params), None, true)
            .await
    }

    /// Fetches position information (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/position>
    pub async fn get_positions(
        &self,
        params: &BybitPositionListParams,
    ) -> Result<BybitPositionListResponse, BybitHttpError> {
        self.send_request(Method::GET, BYBIT_POSITION_LIST, Some(params), None, true)
            .await
    }

    /// Returns the base URL used for requests.
    #[must_use]
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Returns the configured receive window in milliseconds.
    #[must_use]
    pub fn recv_window_ms(&self) -> u64 {
        self.recv_window_ms
    }

    /// Returns the API credential if configured.
    #[must_use]
    pub fn credential(&self) -> Option<&Credential> {
        self.credential.as_ref()
    }
}

/// Provides a HTTP client for connecting to the [Bybit](https://bybit.com) REST API.
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.bybit", from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.bybit")
)]
/// High-level HTTP client that wraps the raw client and provides Nautilus domain types.
///
/// This client maintains an instrument cache and uses it to parse venue responses
/// into Nautilus domain objects.
pub struct BybitHttpClient {
    pub(crate) inner: Arc<BybitRawHttpClient>,
    pub(crate) instruments_cache: Arc<AtomicMap<Ustr, InstrumentAny>>,
    clock: &'static AtomicTime,
    cache_initialized: Arc<AtomicBool>,
    use_spot_position_reports: Arc<AtomicBool>,
}

impl Clone for BybitHttpClient {
    fn clone(&self) -> Self {
        Self {
            inner: self.inner.clone(),
            instruments_cache: self.instruments_cache.clone(),
            cache_initialized: self.cache_initialized.clone(),
            use_spot_position_reports: self.use_spot_position_reports.clone(),
            clock: self.clock,
        }
    }
}

impl Default for BybitHttpClient {
    fn default() -> Self {
        Self::new(None, 60, 3, 1000, 10_000, DEFAULT_RECV_WINDOW_MS, None)
            .expect("Failed to create default BybitHttpClient")
    }
}

impl Debug for BybitHttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BybitHttpClient))
            .field("inner", &self.inner)
            .finish()
    }
}

impl BybitHttpClient {
    pub(crate) fn initialize_fee_rates(
        &self,
        category: BybitProductType,
    ) -> impl Future<Output = anyhow::Result<Vec<BybitFeeRate>>> + Send + 'static {
        let inner = self.inner.clone();
        let (token, _) = inner.fee_rate_session(category);

        async move {
            let params = BybitFeeRateParams {
                category,
                ..Default::default()
            };

            let response = inner.get_fee_rate_for_session(&params, &token).await?;
            Ok(response.result.list)
        }
    }

    pub(crate) fn has_maker_rebate(&self, category: BybitProductType, symbol: &str) -> bool {
        self.inner.has_maker_rebate(category, symbol)
    }

    /// Creates a new [`BybitHttpClient`] using the default Bybit HTTP URL.
    ///
    /// # Errors
    ///
    /// Returns an error if the retry manager cannot be created.
    pub fn new(
        base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        recv_window_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, BybitHttpError> {
        Ok(Self {
            inner: Arc::new(BybitRawHttpClient::new(
                base_url,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                recv_window_ms,
                proxy_url,
            )?),
            instruments_cache: Arc::new(AtomicMap::new()),
            cache_initialized: Arc::new(AtomicBool::new(false)),
            use_spot_position_reports: Arc::new(AtomicBool::new(false)),
            clock: get_atomic_clock_realtime(),
        })
    }

    pub(crate) fn redact_secret_origin(
        mut self,
        api_key: Option<&str>,
        api_secret: Option<&str>,
    ) -> Result<Self, BybitHttpError> {
        Arc::get_mut(&mut self.inner)
            .expect("HTTP client is not shared during construction")
            .apply_diagnostic_redaction(api_key, api_secret)?;
        Ok(self)
    }

    /// Creates a new [`BybitHttpClient`] configured with credentials.
    ///
    /// # Errors
    ///
    /// Returns an error if the retry manager cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn with_credentials(
        api_key: String,
        api_secret: String,
        base_url: Option<String>,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        recv_window_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, BybitHttpError> {
        Ok(Self {
            inner: Arc::new(BybitRawHttpClient::with_credentials(
                api_key,
                api_secret,
                base_url,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                recv_window_ms,
                proxy_url,
            )?),
            instruments_cache: Arc::new(AtomicMap::new()),
            cache_initialized: Arc::new(AtomicBool::new(false)),
            use_spot_position_reports: Arc::new(AtomicBool::new(false)),
            clock: get_atomic_clock_realtime(),
        })
    }

    /// Creates a new [`BybitHttpClient`] with optional credentials resolved from environment variables.
    ///
    /// Credentials are resolved in the following order:
    /// 1. Use provided `api_key`/`api_secret` if `Some`
    /// 2. Fall back to environment variables based on environment:
    ///    - Demo: `BYBIT_DEMO_API_KEY`, `BYBIT_DEMO_API_SECRET`
    ///    - Testnet: `BYBIT_TESTNET_API_KEY`, `BYBIT_TESTNET_API_SECRET`
    ///    - Mainnet: `BYBIT_API_KEY`, `BYBIT_API_SECRET`
    ///
    /// # Errors
    ///
    /// Returns an error if the retry manager cannot be created.
    #[expect(clippy::too_many_arguments)]
    pub fn new_with_env(
        api_key: Option<String>,
        api_secret: Option<String>,
        base_url: Option<String>,
        demo: bool,
        testnet: bool,
        timeout_secs: u64,
        max_retries: u32,
        retry_delay_ms: u64,
        retry_delay_max_ms: u64,
        recv_window_ms: u64,
        proxy_url: Option<String>,
    ) -> Result<Self, BybitHttpError> {
        Ok(Self {
            inner: Arc::new(BybitRawHttpClient::new_with_env(
                api_key,
                api_secret,
                base_url,
                demo,
                testnet,
                timeout_secs,
                max_retries,
                retry_delay_ms,
                retry_delay_max_ms,
                recv_window_ms,
                proxy_url,
            )?),
            instruments_cache: Arc::new(AtomicMap::new()),
            cache_initialized: Arc::new(AtomicBool::new(false)),
            use_spot_position_reports: Arc::new(AtomicBool::new(false)),
            clock: get_atomic_clock_realtime(),
        })
    }

    #[must_use]
    pub fn base_url(&self) -> &str {
        self.inner.base_url()
    }

    #[must_use]
    pub fn recv_window_ms(&self) -> u64 {
        self.inner.recv_window_ms()
    }

    #[must_use]
    pub fn credential(&self) -> Option<&Credential> {
        self.inner.credential()
    }

    pub fn set_use_spot_position_reports(&self, use_spot_position_reports: bool) {
        self.use_spot_position_reports
            .store(use_spot_position_reports, Ordering::Relaxed);
    }

    pub fn cancel_all_requests(&self) {
        self.inner.cancel_all_requests();
    }

    pub fn reset_cancellation_token(&self) {
        self.inner.reset_cancellation_token();
    }

    pub fn cancellation_token(&self) -> CancellationToken {
        self.inner.cancellation_token()
    }

    /// Replaces the instrument with the same symbol, retaining a newer option definition.
    pub fn cache_instrument(&self, instrument: InstrumentAny) {
        self.cache_instruments(&[instrument]);
    }

    pub(crate) fn cache_execution_instrument(&self, instrument: &InstrumentAny) {
        let symbol = instrument.symbol().inner();
        let should_update = |cache: &AHashMap<Ustr, InstrumentAny>| {
            cache.get(&symbol).is_none_or(|current| {
                current.ts_init() <= instrument.ts_init()
                    && ((matches!(instrument, InstrumentAny::CryptoOption(_))
                        && current.ts_init() < instrument.ts_init())
                        || economics_differ(current, instrument))
            })
        };

        if should_update(&self.instruments_cache.load()) {
            self.instruments_cache.rcu(|cache| {
                if should_update(cache) {
                    cache.insert(symbol, instrument.clone());
                }
            });

            self.cache_initialized.store(true, Ordering::Release);
        }
    }

    /// Replaces instruments with the same symbols, retaining newer option definitions.
    pub fn cache_instruments(&self, instruments: &[InstrumentAny]) {
        self.instruments_cache.rcu(|m| {
            for instrument in instruments {
                let symbol = instrument.symbol().inner();
                if option_definition_is_stale(m.get(&symbol), instrument) {
                    continue;
                }

                m.insert(symbol, instrument.clone());
            }
        });
        self.cache_initialized.store(true, Ordering::Release);
    }

    pub fn get_instrument(&self, symbol: &Ustr) -> Option<InstrumentAny> {
        self.instruments_cache.get_cloned(symbol)
    }

    fn instrument_from_cache(&self, symbol: &Symbol) -> anyhow::Result<InstrumentAny> {
        self.get_instrument(&symbol.inner()).ok_or_else(|| {
            anyhow::anyhow!(
                "Instrument {symbol} not found in cache, ensure instruments loaded first"
            )
        })
    }

    pub(crate) fn validate_order_price(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        price: Option<Price>,
    ) -> anyhow::Result<()> {
        validate_cached_option_price(&self.instruments_cache, product_type, instrument_id, price)
    }

    fn option_price_check(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        price: Option<Price>,
    ) -> Option<OptionPriceCheck<'_>> {
        price
            .filter(|_| product_type == BybitProductType::Option)
            .map(|price| OptionPriceCheck {
                instruments: &self.instruments_cache,
                instrument_id,
                price,
            })
    }

    #[must_use]
    fn generate_ts_init(&self) -> UnixNanos {
        self.clock.get_time_ns()
    }

    /// Fetches the current server time from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/time>
    pub async fn get_server_time(&self) -> Result<BybitServerTimeResponse, BybitHttpError> {
        self.inner.get_server_time().await
    }

    /// Fetches instrument information from Bybit for a given product category.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments<T: DeserializeOwned + BybitResponseCheck>(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<T, BybitHttpError> {
        self.inner.get_instruments(params).await
    }

    /// Fetches spot instrument information from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments_spot(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<BybitInstrumentSpotResponse, BybitHttpError> {
        self.inner.get_instruments_spot(params).await
    }

    /// Fetches linear instrument information from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments_linear(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<BybitInstrumentLinearResponse, BybitHttpError> {
        self.inner.get_instruments_linear(params).await
    }

    /// Fetches inverse instrument information from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments_inverse(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<BybitInstrumentInverseResponse, BybitHttpError> {
        self.inner.get_instruments_inverse(params).await
    }

    /// Fetches option instrument information from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/instrument>
    pub async fn get_instruments_option(
        &self,
        params: &BybitInstrumentsInfoParams,
    ) -> Result<BybitInstrumentOptionResponse, BybitHttpError> {
        self.inner.get_instruments_option(params).await
    }

    /// Fetches kline/candlestick data from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/kline>
    pub async fn get_klines(
        &self,
        params: &BybitKlinesParams,
    ) -> Result<BybitKlinesResponse, BybitHttpError> {
        self.inner.get_klines(params).await
    }

    /// Fetches recent trades from Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/market/recent-trade>
    pub async fn get_recent_trades(
        &self,
        params: &BybitTradesParams,
    ) -> Result<BybitTradesResponse, BybitHttpError> {
        self.inner.get_recent_trades(params).await
    }

    /// Fetches open orders (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/order/open-order>
    #[expect(clippy::too_many_arguments)]
    pub async fn get_open_orders(
        &self,
        category: BybitProductType,
        symbol: Option<String>,
        base_coin: Option<String>,
        settle_coin: Option<String>,
        order_id: Option<String>,
        order_link_id: Option<String>,
        open_only: Option<BybitOpenOnly>,
        order_filter: Option<BybitOrderFilter>,
        limit: Option<u32>,
        cursor: Option<String>,
    ) -> Result<BybitOpenOrdersResponse, BybitHttpError> {
        self.inner
            .get_open_orders(
                category,
                symbol,
                base_coin,
                settle_coin,
                order_id,
                order_link_id,
                open_only,
                order_filter,
                limit,
                cursor,
            )
            .await
    }

    /// Places a new order (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/order/create-order>
    pub async fn place_order(
        &self,
        request: &serde_json::Value,
    ) -> Result<BybitPlaceOrderResponse, BybitHttpError> {
        self.inner.place_order(request).await
    }

    /// Fetches wallet balance (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/wallet-balance>
    pub async fn get_wallet_balance(
        &self,
        params: &BybitWalletBalanceParams,
    ) -> Result<BybitWalletBalanceResponse, BybitHttpError> {
        self.inner.get_wallet_balance(params).await
    }

    /// Fetches account information (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/account-info>
    pub async fn get_account_info(&self) -> Result<BybitAccountInfoResponse, BybitHttpError> {
        self.inner.get_account_info().await
    }

    /// Fetches API key information including account details (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/apikey-info>
    pub async fn get_account_details(&self) -> Result<BybitAccountDetailsResponse, BybitHttpError> {
        self.inner.get_account_details().await
    }

    /// Modifies a sub-account API key (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/modify-sub-apikey>
    pub async fn update_sub_api_key(
        &self,
        params: &BybitUpdateSubApiParams,
    ) -> Result<BybitUpdateSubApiResponse, BybitHttpError> {
        self.inner.update_sub_api_key(params).await
    }

    /// Modifies the master API key that issued the request (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/modify-master-apikey>
    pub async fn update_master_api_key(
        &self,
        params: &BybitUpdateMasterApiParams,
    ) -> Result<BybitUpdateMasterApiResponse, BybitHttpError> {
        self.inner.update_master_api_key(params).await
    }

    /// Fetches the sub-account list (up to 1000 rows, non-paginated).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/subuid-list>
    pub async fn get_sub_members(&self) -> Result<BybitSubMembersResponse, BybitHttpError> {
        self.inner.get_sub_members().await
    }

    /// Fetches a cursor-paginated sub-account list.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/page-subuid>
    pub async fn get_sub_members_paged(
        &self,
        params: &BybitSubMembersPageParams,
    ) -> Result<BybitSubMembersPagedResponse, BybitHttpError> {
        self.inner.get_sub_members_paged(params).await
    }

    /// Fetches fund-custodial sub-accounts.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/fund-subuid-list>
    pub async fn get_escrow_sub_members(
        &self,
        params: &BybitSubMembersPageParams,
    ) -> Result<BybitEscrowSubMembersResponse, BybitHttpError> {
        self.inner.get_escrow_sub_members(params).await
    }

    /// Fetches all API keys belonging to a given sub-account.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The response cannot be parsed.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/user/list-sub-apikeys>
    pub async fn get_sub_api_keys(
        &self,
        params: &BybitSubApiKeysParams,
    ) -> Result<BybitSubApiKeysResponse, BybitHttpError> {
        self.inner.get_sub_api_keys(params).await
    }

    /// Fetches position information (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/position>
    pub async fn get_positions(
        &self,
        params: &BybitPositionListParams,
    ) -> Result<BybitPositionListResponse, BybitHttpError> {
        self.inner.get_positions(params).await
    }

    /// Fetches fee rate (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/fee-rate>
    pub async fn get_fee_rate(
        &self,
        params: &BybitFeeRateParams,
    ) -> Result<BybitFeeRateResponse, BybitHttpError> {
        self.inner.get_fee_rate(params).await
    }

    /// Sets margin mode (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/account/set-margin-mode>
    pub async fn set_margin_mode(
        &self,
        margin_mode: BybitMarginMode,
    ) -> Result<BybitSetMarginModeResponse, BybitHttpError> {
        self.inner.set_margin_mode(margin_mode).await
    }

    /// Sets leverage for a symbol (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/position/leverage>
    pub async fn set_leverage(
        &self,
        product_type: BybitProductType,
        symbol: &str,
        buy_leverage: &str,
        sell_leverage: &str,
    ) -> Result<BybitSetLeverageResponse, BybitHttpError> {
        self.inner
            .set_leverage(product_type, symbol, buy_leverage, sell_leverage)
            .await
    }

    /// Switches position mode (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/position/position-mode>
    pub async fn switch_mode(
        &self,
        product_type: BybitProductType,
        mode: BybitPositionMode,
        symbol: Option<String>,
        coin: Option<String>,
    ) -> Result<BybitSwitchModeResponse, BybitHttpError> {
        self.inner
            .switch_mode(product_type, mode, symbol, coin)
            .await
    }

    /// Sets trading stop parameters including trailing stops (requires authentication).
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    ///
    /// # References
    ///
    /// - <https://bybit-exchange.github.io/docs/v5/position/trading-stop>
    pub async fn set_trading_stop(
        &self,
        params: &BybitSetTradingStopParams,
    ) -> Result<BybitSetTradingStopResponse, BybitHttpError> {
        self.inner.set_trading_stop(params).await
    }

    /// Get the outstanding spot borrow amount for a specific coin.
    ///
    /// Returns zero if no borrow exists.
    ///
    /// # Parameters
    ///
    /// - `coin`: The coin to check (e.g., "BTC", "ETH")
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The coin is not found in the wallet.
    pub async fn get_spot_borrow_amount(&self, coin: &str) -> anyhow::Result<Decimal> {
        let params = BybitWalletBalanceParams {
            account_type: BybitAccountType::Unified,
            coin: Some(coin.to_string()),
        };

        let response = self.inner.get_wallet_balance(&params).await?;

        let borrow_amount = response
            .result
            .list
            .first()
            .and_then(|wallet| wallet.coin.iter().find(|c| c.coin == coin))
            .map_or(Decimal::ZERO, |balance| balance.spot_borrow);

        Ok(borrow_amount)
    }

    /// Borrows coins for spot margin trading.
    ///
    /// This should be called before opening short spot positions.
    ///
    /// # Parameters
    ///
    /// - `coin`: The coin to repay (e.g., "BTC", "ETH")
    /// - `amount`: Optional amount to borrow. If None, repays all outstanding borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - Insufficient collateral for the borrow.
    pub async fn borrow_spot(
        &self,
        coin: &str,
        amount: Quantity,
    ) -> anyhow::Result<BybitBorrowResponse> {
        let amount_str = amount.to_string();
        self.inner
            .borrow(coin, &amount_str)
            .await
            .map_err(|e| anyhow::anyhow!("Failed to borrow {amount} {coin}: {e}"))
    }

    /// Repays spot borrows for a specific coin.
    ///
    /// This should be called after closing short spot positions to avoid accruing interest.
    ///
    /// # Parameters
    ///
    /// - `coin`: The coin to repay (e.g., "BTC", "ETH")
    /// - `amount`: Optional amount to repay. If None, repays all outstanding borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - Called during the hourly interest-calculation window (mm:04:00-mm:05:30 UTC each hour).
    /// - Insufficient spot balance for repayment.
    pub async fn repay_spot_borrow(
        &self,
        coin: &str,
        amount: Option<Quantity>,
    ) -> anyhow::Result<BybitNoConvertRepayResponse> {
        let amount_str = amount.as_ref().map(|q| q.to_string());
        let response = self
            .inner
            .no_convert_repay(coin, amount_str.as_deref())
            .await
            .map_err(|e| anyhow::anyhow!("Failed to repay spot borrow for {coin}: {e}"))?;
        Self::ensure_repay_accepted(coin, response.result.result_status)?;
        Ok(response)
    }

    /// Repays spot borrows for a specific coin, converting other assets if required.
    ///
    /// Unlike [`Self::repay_spot_borrow`], this uses the venue's manual repay endpoint,
    /// which may draw on other holdings when the debt coin's spot balance is insufficient.
    ///
    /// # Parameters
    ///
    /// - `coin`: The coin to repay (e.g., "BTC", "ETH")
    /// - `amount`: Optional amount to repay. If None, repays all outstanding borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - Called during the hourly interest-calculation window (mm:04:00-mm:05:30 UTC each hour).
    /// - Insufficient balance for repayment.
    pub async fn repay_spot_borrow_with_conversion(
        &self,
        coin: &str,
        amount: Option<Quantity>,
    ) -> anyhow::Result<BybitRepayResponse> {
        let amount_str = amount.as_ref().map(|q| q.to_string());
        let response = self
            .inner
            .repay(Some(coin), amount_str.as_deref())
            .await
            .map_err(|e| {
                anyhow::anyhow!("Failed to repay spot borrow (with conversion) for {coin}: {e}")
            })?;
        Self::ensure_repay_accepted(coin, response.result.result_status)?;
        Ok(response)
    }

    fn ensure_repay_accepted(coin: &str, status: BybitRepayStatus) -> anyhow::Result<()> {
        anyhow::ensure!(
            status != BybitRepayStatus::Failed,
            "Bybit repay for {coin} returned result status {status}"
        );
        Ok(())
    }

    /// Generate SPOT position reports from wallet balances.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The wallet balance request fails.
    /// - Parsing fails.
    async fn generate_spot_position_reports_from_wallet(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        let params = BybitWalletBalanceParams {
            account_type: BybitAccountType::Unified,
            coin: None,
        };

        let response = self.inner.get_wallet_balance(&params).await?;
        let ts_init = self.generate_ts_init();

        let mut wallet_by_coin: HashMap<Ustr, Decimal> = HashMap::new();

        for wallet in &response.result.list {
            for coin_balance in &wallet.coin {
                let balance = coin_balance.wallet_balance - coin_balance.spot_borrow;
                *wallet_by_coin
                    .entry(coin_balance.coin)
                    .or_insert(Decimal::ZERO) += balance;
            }
        }

        let mut reports = Vec::new();

        if let Some(instrument) = self
            .instruments_cache
            .get_cloned(&instrument_id.symbol.inner())
        {
            let base_currency = instrument
                .base_currency()
                .expect("SPOT instrument should have base currency");
            let coin = base_currency.code;
            let wallet_balance = wallet_by_coin.get(&coin).copied().unwrap_or(Decimal::ZERO);

            let side = if wallet_balance > Decimal::ZERO {
                PositionSide::Long
            } else if wallet_balance < Decimal::ZERO {
                PositionSide::Short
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

        Ok(reports)
    }

    /// Submit a new order.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - Order validation fails.
    /// - The order is rejected.
    /// - The API returns an error.
    #[expect(clippy::too_many_arguments)]
    pub async fn submit_order(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: ClientOrderId,
        order_side: OrderSide,
        order_type: OrderType,
        quantity: Quantity,
        time_in_force: Option<TimeInForce>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        post_only: Option<bool>,
        reduce_only: bool,
        is_quote_quantity: bool,
        is_leverage: bool,
        position_idx: Option<BybitPositionIdx>,
        bbo_side_type: Option<BybitBboSideType>,
        bbo_level: Option<String>,
        smp_type: Option<BybitOrderSmpType>,
        native_tp_sl: Option<&BybitNativeTpSlParams>,
    ) -> anyhow::Result<OrderStatusReport> {
        let instrument = self.instrument_from_cache(&instrument_id.symbol)?;
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

        let cash_price = cash_order_price(
            price.filter(|_| bbo_side_type.is_none()),
            native_tp_sl.and_then(|params| params.order_iv.as_deref()),
        );
        validate_order_price(product_type, instrument_id, &instrument, cash_price).map_err(
            |e| BybitSubmitOrderError::NotSent {
                reason: format!("{e:#}"),
            },
        )?;

        let bybit_side = match order_side {
            OrderSide::Buy => BybitOrderSide::Buy,
            OrderSide::Sell => BybitOrderSide::Sell,
        };

        // For stop/conditional orders, Bybit uses Market/Limit with trigger parameters
        let (bybit_order_type, is_stop_order) = map_order_type(order_type)
            .map_err(|_| anyhow::anyhow!("Unsupported order type: {order_type:?}"))?;

        let bybit_tif = map_time_in_force(bybit_order_type, time_in_force, post_only)
            .map_err(|tif| anyhow::anyhow!("Unsupported time in force: {tif:?}"))?;
        let market_unit = spot_market_unit(product_type, bybit_order_type, is_quote_quantity);
        let (order_filter, trigger_dir) =
            order_trigger_params(product_type, order_type, order_side, is_stop_order);

        let mut order_entry = BybitBatchPlaceOrderEntryBuilder::default();
        order_entry.symbol(bybit_symbol.raw_symbol().to_string());
        order_entry.side(bybit_side);
        order_entry.order_type(bybit_order_type);
        order_entry.qty(quantity.to_string());
        order_entry.time_in_force(bybit_tif);
        order_entry.order_link_id(client_order_id.to_string());
        order_entry.market_unit(market_unit);
        order_entry.trigger_direction(trigger_dir);
        order_entry.order_filter(order_filter);

        if bbo_side_type.is_none()
            && let Some(price) = price
        {
            order_entry.price(Some(price.to_string()));
        }

        if let Some(trigger_price) = trigger_price {
            order_entry.trigger_price(Some(trigger_price.to_string()));
        }

        if reduce_only {
            order_entry.reduce_only(Some(true));
        }

        order_entry.is_leverage(spot_leverage(product_type, is_leverage));

        if let Some(idx) = position_idx {
            order_entry.position_idx(Some(idx));
        }

        order_entry.bbo_side_type(bbo_side_type);
        order_entry.bbo_level(bbo_level);
        order_entry.smp_type(smp_type);

        if let Some(tp_sl) = native_tp_sl {
            if let Some(ref tp) = tp_sl.take_profit {
                order_entry.take_profit(Some(tp.clone()));
            }

            if let Some(ref sl) = tp_sl.stop_loss {
                order_entry.stop_loss(Some(sl.clone()));
            }

            if let Some(tp_trigger) = tp_sl.tp_trigger_by {
                order_entry.tp_trigger_by(Some(tp_trigger));
            }

            if let Some(sl_trigger) = tp_sl.sl_trigger_by {
                order_entry.sl_trigger_by(Some(sl_trigger));
            }

            if let Some(tp_ot) = tp_sl.tp_order_type {
                order_entry.tp_order_type(Some(tp_ot));
            }

            if let Some(sl_ot) = tp_sl.sl_order_type {
                order_entry.sl_order_type(Some(sl_ot));
            }

            if let Some(ref tp_lp) = tp_sl.tp_limit_price {
                order_entry.tp_limit_price(Some(tp_lp.clone()));
            }

            if let Some(ref sl_lp) = tp_sl.sl_limit_price {
                order_entry.sl_limit_price(Some(sl_lp.clone()));
            }

            // Default to `Full` when TP or SL is set without an explicit mode, mirroring the WS
            // path, so Bybit accepts the field instead of rejecting it.
            let mode = tp_sl.tpsl_mode.or_else(|| {
                (tp_sl.take_profit.is_some() || tp_sl.stop_loss.is_some())
                    .then_some(BybitTpSlMode::Full)
            });

            if let Some(m) = mode {
                order_entry.tpsl_mode(Some(m));
            }

            if let Some(close) = tp_sl.close_on_trigger {
                order_entry.close_on_trigger(Some(close));
            }

            if let Some(ref iv) = tp_sl.order_iv {
                order_entry.order_iv(Some(iv.clone()));
            }

            if let Some(mmp) = tp_sl.mmp {
                order_entry.mmp(Some(mmp));
            }
        }

        let order_entry = order_entry.build().build_anyhow()?;

        let mut params = BybitPlaceOrderParamsBuilder::default();
        params.category(product_type);
        params.order(order_entry);

        let params = params.build().build_anyhow()?;

        let body = serde_json::to_value(&params)?;
        let option_price_check = self.option_price_check(product_type, instrument_id, cash_price);
        let response = self.send_submit_request(&body, option_price_check).await?;

        let order_id = response
            .result
            .order_id
            .ok_or(BybitSubmitOrderError::MissingOrderId)?;

        let order = self
            .query_order_by_id(
                product_type,
                order_filter.map(|_| bybit_symbol.raw_symbol()),
                order_id,
                Some(client_order_id),
                "after submission",
            )
            .await
            .map_err(|source| BybitSubmitOrderError::PostSubmitLookup { source })?;

        if let Some(e) = submit_rejection(&order, order_filter.is_some()) {
            return Err(e);
        }

        let ts_init = self.generate_ts_init();

        parse_order_status_report(&order, &instrument, account_id, ts_init)
    }

    async fn send_submit_request(
        &self,
        body: &serde_json::Value,
        option_price_check: Option<OptionPriceCheck<'_>>,
    ) -> anyhow::Result<BybitPlaceOrderResponse> {
        let response = self
            .inner
            .send_order_request(
                "/v5/order/create",
                serde_json::to_vec(body)?,
                option_price_check,
            )
            .await;

        match response {
            Err(BybitHttpError::ValidationError(reason)) if option_price_check.is_some() => {
                Err(BybitSubmitOrderError::NotSent { reason }.into())
            }
            result => Ok(result?),
        }
    }

    /// Cancels an order and returns its confirmed terminal status.
    ///
    /// Polls until the order closes, bounded by the configured HTTP timeout.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The order doesn't exist.
    /// - The API returns an error.
    /// - Terminal status confirmation times out.
    pub async fn cancel_order(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> anyhow::Result<OrderStatusReport> {
        self.cancel_order_with_status(
            account_id,
            product_type,
            instrument_id,
            client_order_id,
            venue_order_id,
            None,
        )
        .await
        .map(|report| report.0)
    }

    pub(crate) async fn cancel_order_with_status(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
        resolve_spot_order_type: Option<&SpotOrderTypeResolver<'_>>,
    ) -> anyhow::Result<(OrderStatusReport, BybitOrderStatus, bool)> {
        self.instrument_from_cache(&instrument_id.symbol)?;
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

        let mut cancel_entry = BybitBatchCancelOrderEntryBuilder::default();
        cancel_entry.symbol(bybit_symbol.raw_symbol().to_string());

        if let Some(venue_order_id) = venue_order_id {
            cancel_entry.order_id(venue_order_id.to_string());
        } else if let Some(client_order_id) = client_order_id {
            cancel_entry.order_link_id(client_order_id.to_string());
        } else {
            anyhow::bail!("Either client_order_id or venue_order_id must be provided");
        }

        let cancel_entry = cancel_entry.build().build_anyhow()?;

        let mut params = BybitCancelOrderParamsBuilder::default();
        params.category(product_type);
        params.order(cancel_entry);

        let params = params.build().build_anyhow()?;
        let body = serde_json::to_vec(&params)?;

        let response: BybitPlaceOrderResponse = self
            .inner
            .send_request::<_, ()>(Method::POST, "/v5/order/cancel", None, Some(body), true)
            .await?;

        let order_id = response
            .result
            .order_id
            .ok_or(BybitCancelOrderError::MissingOrderId)?;

        let acknowledged = client_order_id
            .filter(|_| product_type.is_spot() && venue_order_id.is_none())
            .map(|link| (order_id, link.inner()));
        let venue_order_id = VenueOrderId::from(order_id.as_str());

        let confirmation = async {
            loop {
                match self
                    .query_order_with_status(
                        account_id,
                        product_type,
                        instrument_id,
                        client_order_id,
                        Some(venue_order_id),
                        acknowledged,
                        resolve_spot_order_type,
                    )
                    .await
                {
                    Ok(Some(confirmation)) if confirmation.0.order_status.is_closed() => {
                        return Ok(confirmation);
                    }
                    Err(e) if !is_pending_cancel_confirmation(&e, product_type.is_spot()) => {
                        return Err(e);
                    }
                    _ => {}
                }

                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        };

        tokio::time::timeout(Duration::from_secs(self.inner.timeout_secs), confirmation)
            .await
            .context("timed out confirming Bybit order cancellation")
            .and_then(|result| result)
            .map_err(|source| BybitCancelOrderError::PostCancelLookup { source }.into())
    }

    /// Batch cancel multiple orders.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - Any of the orders don't exist.
    /// - The API returns an error.
    pub async fn batch_cancel_orders(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_ids: Vec<InstrumentId>,
        client_order_ids: Vec<Option<ClientOrderId>>,
        venue_order_ids: Vec<Option<VenueOrderId>>,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        if instrument_ids.len() != client_order_ids.len()
            || instrument_ids.len() != venue_order_ids.len()
        {
            anyhow::bail!(
                "instrument_ids, client_order_ids, and venue_order_ids must have the same length"
            );
        }

        if instrument_ids.is_empty() {
            return Ok(Vec::new());
        }

        let call_limit = batch_call_limit(product_type);
        if instrument_ids.len() > call_limit {
            anyhow::bail!(
                "Batch cancel limit is {call_limit} orders for {}",
                product_type.as_str()
            );
        }

        let mut cancel_entries = Vec::new();

        for ((instrument_id, client_order_id), venue_order_id) in instrument_ids
            .iter()
            .zip(client_order_ids.iter())
            .zip(venue_order_ids.iter())
        {
            let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;
            let mut cancel_entry = BybitBatchCancelOrderEntryBuilder::default();
            cancel_entry.symbol(bybit_symbol.raw_symbol().to_string());

            if let Some(venue_order_id) = venue_order_id {
                cancel_entry.order_id(venue_order_id.to_string());
            } else if let Some(client_order_id) = client_order_id {
                cancel_entry.order_link_id(client_order_id.to_string());
            } else {
                anyhow::bail!(
                    "Either client_order_id or venue_order_id must be provided for each order"
                );
            }

            cancel_entries.push(cancel_entry.build().build_anyhow()?);
        }

        let acknowledged = self
            .send_batch_cancel_requests(product_type, &cancel_entries)
            .await?;

        // Query each order to get full details after cancellation
        let mut reports = Vec::new();

        for (instrument_id, (client_order_id, venue_order_id)) in instrument_ids
            .iter()
            .zip(client_order_ids.iter().zip(venue_order_ids.iter()))
        {
            let Ok(instrument) = self.instrument_from_cache(&instrument_id.symbol) else {
                log::debug!(
                    "Skipping cancelled order report for instrument not in cache: symbol={}",
                    instrument_id.symbol
                );
                continue;
            };

            let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

            let query_params = BybitOrderHistoryParams {
                category: product_type,
                symbol: Some(bybit_symbol.raw_symbol().to_string()),
                order_id: venue_order_id.map(|id| id.to_string()),
                order_link_id: client_order_id
                    .filter(|_| venue_order_id.is_none())
                    .map(|id| id.to_string()),
                ..Default::default()
            };

            let binding = client_order_id
                .filter(|_| venue_order_id.is_none())
                .and_then(|link| {
                    acknowledged
                        .get(&link.inner())
                        .map(|id| (*id, link.inner()))
                });

            if let Some(order) = self.query_order_history(query_params, binding).await? {
                let ts_init = self.generate_ts_init();
                let report = parse_order_status_report(&order, &instrument, account_id, ts_init)?;
                reports.push(report);
            }
        }

        Ok(reports)
    }

    async fn send_batch_cancel_requests(
        &self,
        product_type: BybitProductType,
        cancel_entries: &[BybitBatchCancelOrderEntry],
    ) -> anyhow::Result<AHashMap<Ustr, Ustr>> {
        let mut acknowledged = AHashMap::new();
        let chunk_limit = batch_endpoint_limit(product_type).min(batch_send_limit(product_type));
        for chunk in cancel_entries.chunks(chunk_limit) {
            let mut params = BybitBatchCancelOrderParamsBuilder::default();
            params.category(product_type);
            params.request(chunk.to_vec());

            let params = params.build().build_anyhow()?;
            let body = serde_json::to_vec(&params)?;

            if product_type.is_spot() {
                let response: BybitResponse<BybitList<BybitCancelOrderResult>> = self
                    .inner
                    .send_request::<_, ()>(
                        Method::POST,
                        "/v5/order/cancel-batch",
                        None,
                        Some(body),
                        true,
                    )
                    .await?;

                for item in response.result.list {
                    if let (Some(link), Some(id)) = (item.order_link_id, item.order_id)
                        && !link.is_empty()
                        && !id.is_empty()
                    {
                        acknowledged.insert(link, id);
                    }
                }
            } else {
                let _: BybitPlaceOrderResponse = self
                    .inner
                    .send_request::<_, ()>(
                        Method::POST,
                        "/v5/order/cancel-batch",
                        None,
                        Some(body),
                        true,
                    )
                    .await?;
            }
        }

        Ok(acknowledged)
    }

    /// Cancels all orders for an instrument.
    ///
    /// For Spot, the client requests cancellation of waiting stops first and active orders
    /// second. Both requests and the history lookup share the HTTP timeout. The first request
    /// can use up to half the remaining time.
    ///
    /// Returns available order history after Bybit accepts the cancel requests. The reports
    /// may omit recent cancellations. Use [`query_order`](Self::query_order) to confirm an
    /// order's status.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing, the instrument is not in the cache, or its symbol is invalid.
    /// - A cancel request fails, even if the other Spot request succeeds.
    /// - The shared Spot timeout expires.
    /// - The history lookup or report parsing fails after Bybit accepts the cancel requests.
    pub async fn cancel_all_orders(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        let deadline = tokio::time::Instant::now()
            .checked_add(Duration::from_secs(self.inner.timeout_secs))
            .context("Bybit cancel-all deadline exceeds the clock range")?;
        let cancellation = self.cancel_all_orders_with_history(
            account_id,
            product_type,
            instrument_id,
            deadline,
            |_, _| {},
        );

        let read = if product_type.is_spot() {
            tokio::time::timeout_at(deadline, cancellation)
                .await
                .context("timed out confirming Bybit cancel-all orders")??
        } else {
            cancellation.await?
        };

        read.into_reports()
    }

    pub(crate) async fn cancel_all_orders_with_history(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        deadline: tokio::time::Instant,
        mut on_report: impl FnMut(&OrderStatusReport, BybitOrderStatus),
    ) -> anyhow::Result<ReportRead<OrderStatusReport>> {
        let instrument = self.instrument_from_cache(&instrument_id.symbol)?;
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

        let cancel_result = self
            .send_cancel_all_requests(product_type, bybit_symbol.raw_symbol(), deadline)
            .await;

        if !product_type.is_spot()
            && let Err(e) = cancel_result
        {
            return Err(e);
        }

        let params = BybitOrderHistoryParams {
            category: product_type,
            symbol: Some(bybit_symbol.raw_symbol().to_string()),
            limit: Some(50),
            ..Default::default()
        };

        let ts_init = self.generate_ts_init();
        let mut read = ReportRead::new();
        let mut seen = AHashSet::new();

        for terminal in [true, false] {
            let page = match self.inner.get_order_history(&params, terminal).await {
                Ok(page) => page,
                Err(e) if e.is::<BybitDemoTerminalHistoryUnavailable>() => continue,
                Err(e) => {
                    read.record_historical_error(e);
                    continue;
                }
            };

            for order in page.list {
                if seen.contains(&order.order_id) {
                    continue;
                }

                match parse_order_status_report(&order, &instrument, account_id, ts_init) {
                    Ok(report) => {
                        on_report(&report, order.order_status);
                        read.reports.push(report);
                        seen.insert(order.order_id);
                    }
                    Err(e) => read.record_historical_error(e),
                }
            }
        }

        cancel_result?;
        Ok(read)
    }

    async fn send_cancel_all_requests(
        &self,
        product_type: BybitProductType,
        symbol: &str,
        deadline: tokio::time::Instant,
    ) -> anyhow::Result<()> {
        let mut params = BybitCancelAllOrdersParamsBuilder::default()
            .category(product_type)
            .symbol(symbol)
            .build()
            .build_anyhow()?;
        let token = self.inner.cancellation_token();
        let mut failures = Vec::new();

        // A Spot stop can become active between the two requests
        let filters: &[_] = if product_type.is_spot() {
            &[Some(BybitOrderFilter::StopOrder), None]
        } else {
            &[None]
        };

        for &filter in filters {
            params.order_filter = filter;
            let body = serde_json::to_vec(&params)?;
            let request = self
                .inner
                .send_request_once::<crate::common::models::BybitListResponse<Value>, ()>(
                    Method::POST,
                    "/v5/order/cancel-all",
                    None,
                    Some(body),
                    true,
                );

            if !product_type.is_spot() {
                request.await?;
                return Ok(());
            }

            let now = tokio::time::Instant::now();
            anyhow::ensure!(now < deadline, "Bybit Spot cancel-all deadline expired");
            anyhow::ensure!(!token.is_cancelled(), "Bybit Spot cancel-all interrupted");

            let result = if filter.is_some() {
                tokio::time::timeout_at(now + (deadline - now) / 2, request)
                    .await
                    .context("timed out canceling waiting Bybit Spot orders")
                    .and_then(|result| result.map_err(Into::into))
            } else {
                request.await.map_err(Into::into)
            };

            if let Err(e) = result {
                let scope = filter.unwrap_or_default();
                log::warn!("Bybit Spot cancel-all {scope:?} for {symbol}: {e:#}");
                failures.push(format!("{scope:?}: {e:#}"));
            }
        }

        anyhow::ensure!(
            failures.is_empty(),
            "Bybit Spot cancel-all failed for {}",
            failures.join(", ")
        );
        Ok(())
    }

    /// Modify an existing order.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The option price does not match the cached instrument's tick size.
    /// - The request fails.
    /// - The order doesn't exist.
    /// - The order is already closed.
    /// - The API returns an error.
    #[expect(clippy::too_many_arguments)]
    pub async fn modify_order(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) -> anyhow::Result<OrderStatusReport> {
        let instrument = self.instrument_from_cache(&instrument_id.symbol)?;
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

        validate_order_price(product_type, instrument_id, &instrument, price)?;

        let mut amend_entry = BybitBatchAmendOrderEntryBuilder::default();
        amend_entry.symbol(bybit_symbol.raw_symbol().to_string());

        if let Some(venue_order_id) = venue_order_id {
            amend_entry.order_id(venue_order_id.to_string());
        } else if let Some(client_order_id) = client_order_id {
            amend_entry.order_link_id(client_order_id.to_string());
        } else {
            anyhow::bail!("Either client_order_id or venue_order_id must be provided");
        }

        if let Some(quantity) = quantity {
            amend_entry.qty(Some(quantity.to_string()));
        }

        if let Some(price) = price {
            amend_entry.price(Some(price.to_string()));
        }

        if let Some(trigger_price) = trigger_price {
            amend_entry.trigger_price(Some(trigger_price.to_string()));
        }

        let amend_entry = amend_entry.build().build_anyhow()?;

        let mut params = BybitAmendOrderParamsBuilder::default();
        params.category(product_type);
        params.order(amend_entry);

        let params = params.build().build_anyhow()?;
        let body = serde_json::to_vec(&params)?;

        let option_price_check = self.option_price_check(product_type, instrument_id, price);
        let response = self
            .inner
            .send_order_request("/v5/order/amend", body, option_price_check)
            .await?;

        let order_id = response
            .result
            .order_id
            .ok_or(BybitModifyOrderError::MissingOrderId)?;

        let order = self
            .query_order_by_id(
                product_type,
                product_type.is_spot().then_some(bybit_symbol.raw_symbol()),
                order_id,
                client_order_id.filter(|_| venue_order_id.is_none()),
                "after amendment",
            )
            .await
            .map_err(|source| BybitModifyOrderError::PostModifyLookup { source })?;

        let ts_init = self.generate_ts_init();

        let report = parse_order_status_report(&order, &instrument, account_id, ts_init);
        if matches!(
            product_type,
            BybitProductType::Spot | BybitProductType::Option
        ) {
            return report
                .map_err(|source| BybitModifyOrderError::PostModifyLookup { source }.into());
        }

        report
    }

    /// Query a single order by client order ID or venue order ID.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails.
    /// - The API returns an error.
    pub async fn query_order(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        self.query_order_with_status(
            account_id,
            product_type,
            instrument_id,
            client_order_id,
            venue_order_id,
            None,
            None,
        )
        .await
        .map(|report| report.map(|(report, _, _)| report))
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn query_order_with_status(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        client_order_id: Option<ClientOrderId>,
        venue_order_id: Option<VenueOrderId>,
        acknowledged: Option<(Ustr, Ustr)>,
        resolve_spot_order_type: Option<&SpotOrderTypeResolver<'_>>,
    ) -> anyhow::Result<Option<(OrderStatusReport, BybitOrderStatus, bool)>> {
        log::debug!(
            "query_order: instrument_id={instrument_id}, client_order_id={client_order_id:?}, venue_order_id={venue_order_id:?}"
        );

        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

        let mut params = BybitOpenOrdersParamsBuilder::default();
        params.category(product_type);
        // Use the raw Bybit symbol (e.g., "ETHUSDT") not the full instrument symbol
        params.symbol(bybit_symbol.raw_symbol().to_string());

        if let Some(venue_order_id) = venue_order_id {
            params.order_id(venue_order_id.to_string());
        } else if let Some(client_order_id) = client_order_id {
            params.order_link_id(client_order_id.to_string());
        } else {
            anyhow::bail!("Either client_order_id or venue_order_id must be provided");
        }

        let params = params.build().build_anyhow()?;
        let order = self.query_realtime_order(params, acknowledged).await?;
        let order = if let Some(order) = order {
            order
        } else {
            let params = BybitOrderHistoryParams {
                category: product_type,
                symbol: Some(bybit_symbol.raw_symbol().to_string()),
                order_id: venue_order_id.map(|id| id.to_string()),
                order_link_id: client_order_id
                    .filter(|_| venue_order_id.is_none())
                    .map(|id| id.to_string()),
                ..Default::default()
            };

            let Some(order) = self.query_order_history(params, acknowledged).await? else {
                return Ok(None);
            };

            order
        };

        let ts_init = self.generate_ts_init();

        log::debug!(
            "Query order response: symbol={}, order_id={}, order_link_id={}",
            order.symbol.as_str(),
            order.order_id.as_str(),
            order.order_link_id.as_str()
        );

        let instrument = self
            .instrument_from_cache(&instrument_id.symbol)
            .map_err(|e| {
                anyhow::anyhow!(
                    "Failed to query order {}: {}",
                    client_order_id
                        .as_ref()
                        .map(|id| id.to_string())
                        .or_else(|| venue_order_id.as_ref().map(|id| id.to_string()))
                        .unwrap_or_else(|| "unknown".to_string()),
                    e
                )
            })?;

        log::debug!("Retrieved instrument from cache: id={}", instrument.id());

        let (report, classified_locally) = parse_http_order_report(
            &order,
            &instrument,
            account_id,
            ts_init,
            resolve_spot_order_type,
        )
        .map_err(|e| {
            log::debug!(
                "Failed to parse order status report for {}: {}",
                order.order_link_id.as_str(),
                e
            );
            e
        })?;

        log::debug!(
            "Successfully created OrderStatusReport for {}",
            order.order_link_id.as_str()
        );

        Ok(Some((report, order.order_status, classified_locally)))
    }

    async fn query_realtime_order(
        &self,
        mut params: BybitOpenOrdersParams,
        acknowledged: Option<(Ustr, Ustr)>,
    ) -> anyhow::Result<Option<BybitOrder>> {
        for &filter in order_filters(params.category) {
            params.order_filter = filter;
            let page = self
                .inner
                .get_order_page(BYBIT_ORDER_REALTIME, params.category, &params)
                .await?;

            if let Some(order) = page.list.into_iter().find(|order| {
                !params.category.is_spot()
                    || order_matches(
                        order,
                        params.symbol.as_deref(),
                        params.order_id.as_deref(),
                        params.order_link_id.as_deref(),
                        acknowledged,
                    )
            }) {
                return Ok(Some(order));
            }
        }

        Ok(None)
    }

    async fn query_order_history(
        &self,
        mut params: BybitOrderHistoryParams,
        acknowledged: Option<(Ustr, Ustr)>,
    ) -> anyhow::Result<Option<BybitOrder>> {
        let mut first_error = None;

        for terminal in [false, true] {
            for &filter in order_filters(params.category) {
                params.order_filter = filter;
                params.cursor = None;

                match self
                    .find_order_history(&mut params, terminal, acknowledged)
                    .await
                {
                    Ok(Some(order)) => return Ok(Some(order)),
                    Ok(None) => {}
                    Err(e) => {
                        first_error.get_or_insert(e);
                    }
                }
            }
        }

        first_error.map_or(Ok(None), Err)
    }

    async fn find_order_history(
        &self,
        params: &mut BybitOrderHistoryParams,
        terminal: bool,
        acknowledged: Option<(Ustr, Ustr)>,
    ) -> anyhow::Result<Option<BybitOrder>> {
        let mut walk = CursorWalk::default();
        let mut fetched = 0;

        loop {
            let page = self.inner.get_order_history(params, terminal).await?;
            fetched += page.list.len();

            if let Some(order) = page.list.into_iter().find(|order| {
                order_matches(
                    order,
                    params.symbol.as_deref(),
                    params.order_id.as_deref(),
                    params.order_link_id.as_deref(),
                    acknowledged,
                )
            }) {
                return Ok(Some(order));
            }

            anyhow::ensure!(
                !terminal || fetched < BYBIT_ORDER_HISTORY_TERMINAL_LIMIT,
                "Bybit terminal order history reached the {BYBIT_ORDER_HISTORY_TERMINAL_LIMIT}-order cap"
            );
            params.cursor = walk.advance(BYBIT_ORDER_HISTORY, page.next_page_cursor)?;

            if params.cursor.is_none() {
                anyhow::ensure!(fetched == 0, BybitNonmatchingOrderHistory);
                return Ok(None);
            }
        }
    }

    async fn paginate_instruments<D, F>(
        &self,
        product_type: BybitProductType,
        symbol: &Option<String>,
        base_coin: Option<Ustr>,
        mode: CollectionMode<'_>,
        instruments: &mut Vec<InstrumentAny>,
        mut parse: F,
    ) -> anyhow::Result<()>
    where
        D: DeserializeOwned,
        BybitCursorListResponse<D>: BybitResponseCheck,
        F: FnMut(&D) -> (Ustr, anyhow::Result<Option<InstrumentAny>>),
    {
        let mut cursor: Option<String> = None;
        let mut cursor_walk = CursorWalk::default();

        loop {
            let params = BybitInstrumentsInfoParams {
                category: product_type,
                symbol: symbol.clone(),
                status: None,
                base_coin: instrument_base_coin(product_type, symbol.as_deref(), base_coin),
                limit: Some(1000),
                cursor: cursor.clone(),
            };

            let (rows, next_cursor) = mode
                .fetch(async {
                    if mode.is_data_request() {
                        let response: BybitResponse<InstrumentPage<D>> =
                            self.inner.get_instruments(&params).await?;
                        Ok((response.result.list, response.result.next_page_cursor))
                    } else {
                        let response: BybitCursorListResponse<D> =
                            self.inner.get_instruments(&params).await?;
                        Ok((
                            response.result.list.into(),
                            response.result.next_page_cursor,
                        ))
                    }
                })
                .await?;

            let mut row_error = rows.error.map(anyhow::Error::from);

            for definition in &rows.data {
                let (symbol, result) = parse(definition);
                match result {
                    Ok(Some(instrument)) => instruments.push(instrument),
                    Ok(None) => {}
                    Err(e) if mode.is_data_request() => {
                        row_error.get_or_insert_with(|| {
                            e.context(format!(
                                "failed to parse Bybit instrument {}",
                                make_bybit_symbol(symbol, product_type)
                            ))
                        });
                    }
                    Err(e) => {
                        let symbol = make_bybit_symbol(symbol, product_type);
                        log::warn!("Failed to parse instrument {symbol}: {e}");
                    }
                }
            }

            if let Some(e) = row_error {
                return Err(e);
            }

            cursor = match cursor_walk.advance(BYBIT_INSTRUMENTS_INFO, next_cursor) {
                Ok(cursor) => cursor,
                Err(e) if mode.is_data_request() => return Err(e),
                Err(e) => {
                    log::warn!(
                        "{e}, keeping the {} instrument(s) already read",
                        instruments.len()
                    );
                    break;
                }
            };

            if cursor.is_none() {
                break;
            }
        }

        Ok(())
    }

    /// Fetches instrument info and returns the current status of each symbol.
    ///
    /// Paginates through the instruments endpoint collecting only
    /// `(InstrumentId, MarketStatusAction)` pairs. This avoids full instrument
    /// parsing.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_instrument_statuses(
        &self,
        product_type: BybitProductType,
    ) -> anyhow::Result<AHashMap<InstrumentId, MarketStatusAction>> {
        match product_type {
            BybitProductType::Spot => {
                self.paginate_instrument_statuses::<BybitInstrumentSpot, _>(product_type, |def| {
                    (def.symbol, def.status.into())
                })
                .await
            }
            BybitProductType::Linear => {
                self.paginate_instrument_statuses::<BybitInstrumentLinear, _>(product_type, |def| {
                    let scheduled = def.contract_type == BybitContractType::LinearPerpetual
                        && def.delivery_time != "0";
                    (def.symbol, perp_status(def.status.into(), scheduled))
                })
                .await
            }
            BybitProductType::Inverse => {
                self.paginate_instrument_statuses::<BybitInstrumentInverse, _>(
                    product_type,
                    |def| {
                        let scheduled = def.contract_type == BybitContractType::InversePerpetual
                            && def.delivery_time != "0";
                        (def.symbol, perp_status(def.status.into(), scheduled))
                    },
                )
                .await
            }
            BybitProductType::Option => {
                self.paginate_instrument_statuses::<BybitInstrumentOption, _>(product_type, |def| {
                    (def.symbol, def.status.into())
                })
                .await
            }
        }
    }

    async fn paginate_instrument_statuses<D, F>(
        &self,
        product_type: BybitProductType,
        mut parse: F,
    ) -> anyhow::Result<AHashMap<InstrumentId, MarketStatusAction>>
    where
        D: DeserializeOwned,
        BybitCursorListResponse<D>: BybitResponseCheck,
        F: FnMut(&D) -> (Ustr, MarketStatusAction),
    {
        let mut statuses = AHashMap::new();
        let mut cursor: Option<String> = None;
        let mut cursor_walk = CursorWalk::default();

        loop {
            let params = BybitInstrumentsInfoParams {
                category: product_type,
                symbol: None,
                status: None,
                base_coin: instrument_base_coin(product_type, None, None),
                limit: Some(1000),
                cursor: cursor.clone(),
            };

            let response: BybitCursorListResponse<D> = self.inner.get_instruments(&params).await?;
            for definition in &response.result.list {
                let (raw_symbol, status) = parse(definition);
                let symbol = make_bybit_symbol(raw_symbol, product_type);
                let id = InstrumentId::new(Symbol::from(symbol), *BYBIT_VENUE);
                statuses.insert(id, status);
            }

            cursor =
                cursor_walk.advance(BYBIT_INSTRUMENTS_INFO, response.result.next_page_cursor)?;

            if cursor.is_none() {
                break;
            }
        }

        Ok(statuses)
    }

    /// Request instruments for a given product type.
    ///
    /// When `base_coin` is provided, the request is narrowed to that base coin.
    /// `Option` requests with neither `symbol` nor `base_coin` load all listed
    /// base coins.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or parsing fails.
    pub async fn request_instruments(
        &self,
        product_type: BybitProductType,
        symbol: Option<String>,
        base_coin: Option<Ustr>,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        let instruments = self
            .fetch_instruments(product_type, symbol, base_coin)
            .await?;

        self.instruments_cache.rcu(|cache| {
            for instrument in &instruments {
                let symbol = instrument.symbol().inner();
                if cache
                    .get(&symbol)
                    .is_none_or(|previous| previous.ts_init() <= instrument.ts_init())
                {
                    cache.insert(symbol, instrument.clone());
                }
            }
        });

        self.cache_initialized.store(true, Ordering::Release);

        Ok(instruments)
    }

    pub(crate) async fn fetch_instruments(
        &self,
        product_type: BybitProductType,
        symbol: Option<String>,
        base_coin: Option<Ustr>,
    ) -> anyhow::Result<Vec<InstrumentAny>> {
        let mut instruments = Vec::new();
        self.collect_instruments(
            product_type,
            symbol,
            base_coin,
            CollectionMode::Standalone,
            &mut instruments,
        )
        .await?;
        Ok(instruments)
    }

    pub(crate) async fn collect_instruments(
        &self,
        product_type: BybitProductType,
        symbol: Option<String>,
        base_coin: Option<Ustr>,
        mode: CollectionMode<'_>,
        instruments: &mut Vec<InstrumentAny>,
    ) -> anyhow::Result<()> {
        let ts_init = self.generate_ts_init();

        match product_type {
            BybitProductType::Spot => {
                self.paginate_instruments::<BybitInstrumentSpot, _>(
                    product_type,
                    &symbol,
                    base_coin,
                    mode,
                    instruments,
                    |def| {
                        (
                            def.symbol,
                            parse_spot_instrument(def, ts_init, ts_init).map(Some),
                        )
                    },
                )
                .await
            }
            BybitProductType::Linear => {
                self.paginate_instruments::<BybitInstrumentLinear, _>(
                    product_type,
                    &symbol,
                    base_coin,
                    mode,
                    instruments,
                    |def| {
                        let result = if mode.is_data_request()
                            && symbol.is_none()
                            && !matches!(
                                def.contract_type,
                                BybitContractType::LinearPerpetual
                                    | BybitContractType::LinearFutures
                            ) {
                            Ok(None)
                        } else {
                            parse_linear_instrument(def, ts_init, ts_init).map(Some)
                        };

                        (def.symbol, result)
                    },
                )
                .await
            }
            BybitProductType::Inverse => {
                self.paginate_instruments::<BybitInstrumentInverse, _>(
                    product_type,
                    &symbol,
                    base_coin,
                    mode,
                    instruments,
                    |def| {
                        let result = if mode.is_data_request()
                            && symbol.is_none()
                            && !matches!(
                                def.contract_type,
                                BybitContractType::InversePerpetual
                                    | BybitContractType::InverseFutures
                            ) {
                            Ok(None)
                        } else {
                            parse_inverse_instrument(def, ts_init, ts_init).map(Some)
                        };

                        (def.symbol, result)
                    },
                )
                .await
            }
            BybitProductType::Option => {
                self.paginate_instruments::<BybitInstrumentOption, _>(
                    product_type,
                    &symbol,
                    base_coin,
                    mode,
                    instruments,
                    |def| {
                        (
                            def.symbol,
                            parse_option_instrument(def, ts_init, ts_init).map(Some),
                        )
                    },
                )
                .await
            }
        }
    }

    /// Requests full instrument definitions and their market statuses in a single endpoint pass.
    ///
    /// Both are parsed from the same `/v5/market/instruments-info` response, avoiding a second
    /// round-trip when a caller needs definitions and statuses together (e.g. the polling loop
    /// serving both instrument and status subscriptions).
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or parsing fails.
    pub async fn request_instruments_with_statuses(
        &self,
        product_type: BybitProductType,
    ) -> anyhow::Result<(
        Vec<InstrumentAny>,
        AHashMap<InstrumentId, MarketStatusAction>,
    )> {
        let (instruments, statuses) = self.fetch_instruments_with_statuses(product_type).await?;
        self.cache_instruments(&instruments);
        Ok((instruments, statuses))
    }

    pub(crate) async fn fetch_instruments_with_statuses(
        &self,
        product_type: BybitProductType,
    ) -> anyhow::Result<(
        Vec<InstrumentAny>,
        AHashMap<InstrumentId, MarketStatusAction>,
    )> {
        let ts_init = self.generate_ts_init();
        let mut statuses = AHashMap::new();
        let mut instruments = Vec::new();

        match product_type {
            BybitProductType::Spot => {
                self.paginate_instruments::<BybitInstrumentSpot, _>(
                    product_type,
                    &None::<String>,
                    None,
                    CollectionMode::Standalone,
                    &mut instruments,
                    |def| {
                        let id = InstrumentId::new(
                            Symbol::from(make_bybit_symbol(def.symbol, product_type)),
                            *BYBIT_VENUE,
                        );
                        statuses.insert(id, MarketStatusAction::from(def.status));

                        (
                            def.symbol,
                            parse_spot_instrument(def, ts_init, ts_init).map(Some),
                        )
                    },
                )
                .await?;
            }
            BybitProductType::Linear => {
                self.paginate_instruments::<BybitInstrumentLinear, _>(
                    product_type,
                    &None::<String>,
                    None,
                    CollectionMode::Standalone,
                    &mut instruments,
                    |def| {
                        let id = InstrumentId::new(
                            Symbol::from(make_bybit_symbol(def.symbol, product_type)),
                            *BYBIT_VENUE,
                        );
                        let scheduled = def.contract_type == BybitContractType::LinearPerpetual
                            && def.delivery_time != "0";
                        statuses.insert(id, perp_status(def.status.into(), scheduled));

                        (
                            def.symbol,
                            parse_linear_instrument(def, ts_init, ts_init).map(Some),
                        )
                    },
                )
                .await?;
            }
            BybitProductType::Inverse => {
                self.paginate_instruments::<BybitInstrumentInverse, _>(
                    product_type,
                    &None::<String>,
                    None,
                    CollectionMode::Standalone,
                    &mut instruments,
                    |def| {
                        let id = InstrumentId::new(
                            Symbol::from(make_bybit_symbol(def.symbol, product_type)),
                            *BYBIT_VENUE,
                        );
                        let scheduled = def.contract_type == BybitContractType::InversePerpetual
                            && def.delivery_time != "0";
                        statuses.insert(id, perp_status(def.status.into(), scheduled));

                        (
                            def.symbol,
                            parse_inverse_instrument(def, ts_init, ts_init).map(Some),
                        )
                    },
                )
                .await?;
            }
            BybitProductType::Option => {
                self.paginate_instruments::<BybitInstrumentOption, _>(
                    product_type,
                    &None::<String>,
                    None,
                    CollectionMode::Standalone,
                    &mut instruments,
                    |def| {
                        let id = InstrumentId::new(
                            Symbol::from(make_bybit_symbol(def.symbol, product_type)),
                            *BYBIT_VENUE,
                        );
                        statuses.insert(id, MarketStatusAction::from(def.status));

                        (
                            def.symbol,
                            parse_option_instrument(def, ts_init, ts_init).map(Some),
                        )
                    },
                )
                .await?;
            }
        }

        Ok((instruments, statuses))
    }

    /// Request ticker information for market data.
    ///
    /// Fetches ticker data from Bybit's `/v5/market/tickers` endpoint and returns
    /// a unified `BybitTickerData` structure compatible with all product types.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or parsing fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/market/tickers>
    pub async fn request_tickers(
        &self,
        params: &BybitTickersParams,
    ) -> anyhow::Result<Vec<BybitTickerData>> {
        use super::models::{
            BybitTickersLinearResponse, BybitTickersOptionResponse, BybitTickersSpotResponse,
        };

        match params.category {
            BybitProductType::Spot => {
                let response: BybitTickersSpotResponse = self.inner.get_tickers(params).await?;
                Ok(response.result.list.into_iter().map(Into::into).collect())
            }
            BybitProductType::Linear | BybitProductType::Inverse => {
                let response: BybitTickersLinearResponse = self.inner.get_tickers(params).await?;
                Ok(response.result.list.into_iter().map(Into::into).collect())
            }
            BybitProductType::Option => {
                let response: BybitTickersOptionResponse = self.inner.get_tickers(params).await?;
                Ok(response.result.list.into_iter().map(Into::into).collect())
            }
        }
    }

    /// Requests raw option tickers for a given base coin.
    ///
    /// Returns `Vec<BybitTickerOption>` with the raw fields including `underlying_price`.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_option_tickers_raw(
        &self,
        base_coin: &str,
    ) -> anyhow::Result<Vec<BybitTickerOption>> {
        let params = BybitTickersParams {
            category: BybitProductType::Option,
            symbol: None,
            base_coin: Some(base_coin.to_string()),
            exp_date: None,
        };
        let response: BybitTickersOptionResponse = self.inner.get_tickers(&params).await?;
        Ok(response.result.list)
    }

    /// Request raw option tickers with custom params.
    ///
    /// This allows fetching a single instrument by setting `symbol` in the params,
    /// instead of fetching all options for a base coin.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails.
    pub async fn request_option_tickers_raw_with_params(
        &self,
        params: &BybitTickersParams,
    ) -> anyhow::Result<Vec<BybitTickerOption>> {
        let response: BybitTickersOptionResponse = self.inner.get_tickers(params).await?;
        Ok(response.result.list)
    }

    pub(crate) async fn request_option_chain_reference_price(
        &self,
        symbol: &str,
    ) -> anyhow::Result<Option<Price>> {
        let params = BybitTickersParams {
            category: BybitProductType::Option,
            symbol: Some(symbol.to_string()),
            base_coin: None,
            exp_date: None,
        };

        let response: BybitResponse<MarketPage<Vec<OptionReferenceTicker>>> =
            self.inner.get_tickers(&params).await?;
        let page = response.result;
        ensure_market_category(page.category, params.category)?;

        let mut matched = false;

        for ticker in &page.list {
            if ticker.symbol.as_str() != symbol {
                continue;
            }

            matched = true;
            let price = ticker
                .underlying_price
                .as_str()
                .context("invalid Bybit option underlying price: expected a string")?;

            let decimal = price.parse::<Decimal>().with_context(|| {
                format!("failed to parse Bybit option underlying price '{price}'")
            })?;

            if decimal <= Decimal::ZERO {
                continue;
            }

            let price = Price::from_decimal(decimal).with_context(|| {
                format!("failed to convert Bybit option underlying price {decimal}")
            })?;

            return Ok(Some(price));
        }

        anyhow::ensure!(
            matched || page.list.is_empty(),
            "Bybit option ticker response did not include requested symbol '{symbol}'"
        );
        Ok(None)
    }

    /// Requests a sample of recent public trades for a symbol.
    ///
    /// Returns trades in ascending `ts_init` order. Trades with the same timestamp keep
    /// their order in the venue response.
    ///
    /// Bybit selects trades by recency and caps samples at 60 trades for Spot and 1,000
    /// for other products. The kline endpoint accepts time ranges and returns aggregated
    /// candles for Spot, Linear, and Inverse.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not found in cache.
    /// - The request fails.
    /// - Parsing fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/market/recent-trade>
    pub async fn request_trades(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<TradeTick>> {
        let mut trades = Vec::new();
        self.collect_trades(
            product_type,
            instrument_id,
            limit,
            CollectionMode::Standalone,
            &mut trades,
        )
        .await?;
        Ok(trades)
    }

    pub(crate) async fn collect_trades(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        limit: Option<u32>,
        mode: CollectionMode<'_>,
        trades: &mut Vec<TradeTick>,
    ) -> anyhow::Result<()> {
        let instrument = self.instrument_from_cache_by_id(instrument_id, product_type)?;
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

        let mut params_builder = BybitTradesParamsBuilder::default();
        params_builder.category(product_type);
        params_builder.symbol(bybit_symbol.raw_symbol().to_string());

        if let Some(limit_val) = limit {
            params_builder.limit(limit_val);
        }

        let params = params_builder.build().build_anyhow()?;

        let rows = mode
            .fetch(async {
                let page = if mode.is_data_request() {
                    self.inner
                        .get_market::<BybitResponse<MarketPage<MarketRows<_>>>, _>(
                            BYBIT_RECENT_TRADES,
                            &params,
                        )
                        .await
                        .map(|response| response.result)
                } else {
                    self.inner
                        .get_recent_trades(&params)
                        .await
                        .map(|response| MarketPage {
                            category: response.result.category,
                            list: response.result.list.into(),
                        })
                };

                let page = match page {
                    Ok(page) => page,
                    Err(e @ BybitHttpError::JsonError(_)) => {
                        return Err(BybitRecentTradeParseError::Payload(e).into());
                    }
                    Err(e) => return Err(e.into()),
                };

                ensure_market_category(page.category, params.category)?;
                Ok(page.list)
            })
            .await?;

        trades.reserve(rows.data.len());
        let mut row_error = rows.error.map(BybitRecentTradeParseError::Payload);

        for trade in rows.data {
            let parsed = ensure_market_symbol(trade.symbol, &params.symbol)
                .and_then(|()| parse_trade_tick(&trade, &instrument, None));

            match parsed {
                Ok(trade) => trades.push(trade),
                Err(source) => {
                    let e = BybitRecentTradeParseError::Row {
                        exec_id: trade.exec_id,
                        source,
                    };

                    if !mode.is_data_request() {
                        return Err(e.into());
                    }

                    row_error.get_or_insert(e);
                }
            }
        }

        trades.sort_by_key(|trade| trade.ts_init);

        // A recent option trade response can span a tick size change. Match the catalog's
        // single precision per batch without changing any of the raw fixed-point values.
        if matches!(instrument, InstrumentAny::CryptoOption(_))
            && let Some(precision) = trades.iter().map(|tick| tick.price.precision).max()
            && precision > instrument.price_precision()
        {
            for tick in trades {
                tick.price.precision = precision;
            }
        }

        row_error.map_or(Ok(()), |e| Err(e.into()))
    }

    /// Request funding rate history for a given symbol.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not found in cache.
    /// - The request fails.
    /// - Parsing fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/market/history-fund-rate>
    pub async fn request_funding_rates(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<FundingRateUpdate>> {
        let mut history = FundingHistory::default();
        self.collect_funding_rates(
            product_type,
            instrument_id,
            (start, end),
            limit,
            CollectionMode::Standalone,
            &mut history,
        )
        .await?;
        let (rates, result) = history.finish(Ok(()), limit);
        result?;
        Ok(rates)
    }

    pub(crate) async fn collect_funding_rates(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        (start, end): (Option<Timestamp>, Option<Timestamp>),
        limit: Option<u32>,
        mode: CollectionMode<'_>,
        history: &mut FundingHistory,
    ) -> anyhow::Result<()> {
        history.instrument = Some(self.instrument_from_cache_by_id(instrument_id, product_type)?);
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

        let start_ms = start.map(|dt| dt.as_millisecond());

        let mut params = BybitFundingParams {
            category: product_type,
            symbol: bybit_symbol.raw_symbol().to_string(),
            start_time: start_ms,
            // Bybit requires endTime when startTime is provided
            end_time: match (start, end) {
                (Some(_), None) => Some(Timestamp::now().as_millisecond()),
                _ => end.map(|dt| dt.as_millisecond()),
            },
            limit: Some(limit.unwrap_or(200).min(200)),
        };

        loop {
            let earliest = mode
                .fetch(async {
                    if mode.is_data_request() {
                        let response: BybitResponse<MarketPage<MarketRows<FundingPageRow>>> = self
                            .inner
                            .get_market(BYBIT_FUNDING_HISTORY, &params)
                            .await?;
                        let page = response.result;
                        ensure_market_category(page.category, params.category)?;
                        history.collect_page(
                            page.list.data.into_iter(),
                            page.list.error,
                            &params.symbol,
                            mode,
                        )
                    } else {
                        let page = self.inner.get_funding_history(&params).await?.result;
                        ensure_market_category(page.category, params.category)?;
                        history.collect_page(
                            page.list.into_iter().map(FundingPageRow::from),
                            None,
                            &params.symbol,
                            mode,
                        )
                    }
                })
                .await?;

            let Some(earliest) = earliest else {
                break;
            };

            if limit.is_some_and(|limit| history.settlements.len() >= limit as usize)
                || start_ms.is_some_and(|start| earliest <= start)
            {
                break;
            }

            params.end_time = Some(
                earliest
                    .checked_sub(1)
                    .context("funding rate timestamp underflowed during pagination")?,
            );
        }

        Ok(())
    }

    /// Requests an order book snapshot for an instrument.
    ///
    /// `limit` sets the maximum number of price levels per side. The adapter clamps
    /// values above the product maximum. Bybit uses the default when `limit` is omitted.
    ///
    /// | Product            | Accepted range | Default |
    /// | ------------------ | -------------- | ------- |
    /// | Spot               | `[1, 1000]`    | `1`     |
    /// | Linear and inverse | `[1, 1000]`    | `25`    |
    /// | Options            | `[1, 25]`      | `1`     |
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The instrument is not found in cache.
    /// - The request fails.
    /// - Parsing fails.
    ///
    /// # References
    ///
    /// [Bybit Get Orderbook request parameters](https://bybit-exchange.github.io/docs/v5/market/orderbook#request-parameters)
    pub async fn request_orderbook_snapshot(
        &self,
        product_type: BybitProductType,
        instrument_id: InstrumentId,
        limit: Option<u32>,
    ) -> anyhow::Result<OrderBookDeltas> {
        let instrument = self.instrument_from_cache_by_id(instrument_id, product_type)?;
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

        let mut params_builder = BybitOrderbookParamsBuilder::default();
        params_builder.category(product_type);
        params_builder.symbol(bybit_symbol.raw_symbol().to_string());

        if let Some(limit) = limit {
            let max_limit = match product_type {
                BybitProductType::Spot | BybitProductType::Linear | BybitProductType::Inverse => {
                    1_000
                }
                BybitProductType::Option => 25,
            };

            let clamped_limit = limit.min(max_limit);
            if limit > max_limit {
                log::warn!(
                    "Bybit orderbook snapshot request depth limit exceeds venue maximum; clamping: limit={limit}, clamped_limit={clamped_limit}",
                );
            }
            params_builder.limit(clamped_limit);
        }

        let params = params_builder.build().build_anyhow()?;
        let response = self.inner.get_orderbook(&params).await?;
        ensure_market_symbol(response.result.s, &params.symbol)?;

        let deltas = parse_orderbook(&response.result, &instrument, None)?;

        Ok(deltas)
    }

    /// Requests historical trade bars from Bybit klines for an instrument.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - `bar_type` specifies a price type other than `LAST`.
    /// - The instrument is not found in cache.
    /// - The request fails.
    /// - Parsing fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/market/kline>
    pub async fn request_bars(
        &self,
        product_type: BybitProductType,
        bar_type: BarType,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
        timestamp_on_close: bool,
    ) -> anyhow::Result<Vec<Bar>> {
        let mut bars = Vec::new();
        self.collect_bars(
            product_type,
            bar_type,
            (start, end),
            limit,
            timestamp_on_close,
            CollectionMode::Standalone,
            &mut bars,
        )
        .await?;
        Ok(finish_bars(bars, limit))
    }

    #[expect(
        clippy::too_many_arguments,
        reason = "shares request inputs with the standalone HTTP method"
    )]
    pub(crate) async fn collect_bars(
        &self,
        product_type: BybitProductType,
        bar_type: BarType,
        (start, end): (Option<Timestamp>, Option<Timestamp>),
        limit: Option<u32>,
        timestamp_on_close: bool,
        mode: CollectionMode<'_>,
        bars: &mut Vec<Bar>,
    ) -> anyhow::Result<()> {
        ensure_supported_historical_bar_price_type(bar_type)?;

        let instrument_id = bar_type.instrument_id();
        let instrument = self.instrument_from_cache_by_id(instrument_id, product_type)?;
        let bybit_symbol = BybitSymbol::new(instrument_id.symbol.as_str())?;

        // Convert Nautilus BarSpec to Bybit interval
        let interval = bar_spec_to_bybit_interval(
            bar_type.spec().aggregation,
            bar_type.spec().step.get() as u64,
        )?;

        let Some((mut params, closes)) =
            kline_query(product_type, &bybit_symbol, interval, start, end, mode)
        else {
            return Ok(());
        };

        let mut seen_timestamps = AHashSet::new();

        for _ in 0..=100 {
            let rows = mode
                .fetch(async {
                    let page = if mode.is_data_request() {
                        let response: BybitResponse<KlinePage> =
                            self.inner.get_market(BYBIT_KLINE, &params).await?;
                        response.result
                    } else {
                        let result = self.inner.get_klines(&params).await?.result;

                        KlinePage {
                            category: result.category,
                            symbol: result.symbol,
                            list: result.list.into(),
                        }
                    };

                    ensure_market_category(page.category, params.category)?;
                    ensure_market_symbol(page.symbol, &params.symbol)?;
                    Ok(page.list)
                })
                .await?;

            let mut page = Vec::new();

            let earliest =
                collect_kline_page(rows, mode, &mut seen_timestamps, &mut page, |ts, kline| {
                    let close_ms = interval.bar_end_time_ms(ts);
                    if !closes.contains(&close_ms) {
                        return Ok(None);
                    }

                    let ts_open = UnixNanos::from_millis(ts as u64);
                    let ts_close = UnixNanos::from_millis_checked(close_ms)
                        .context("bar timestamp overflowed when adjusting to close time")?;
                    parse_kline_bar_with_timestamps(
                        kline,
                        &instrument,
                        bar_type,
                        timestamp_on_close,
                        ts_open,
                        ts_close,
                        None,
                    )
                    .map(Some)
                });

            bars.extend(page.into_iter().rev());

            let Some(earliest) = earliest? else {
                return Ok(());
            };

            if limit.is_some_and(|limit| bars.len() >= limit as usize)
                || earliest < *closes.start()
                || earliest <= params.start.unwrap_or(0)
            {
                return Ok(());
            }

            params.end = Some(earliest - 1);
        }

        anyhow::ensure!(
            !mode.is_data_request(),
            "Bybit kline pagination reached the page limit"
        );
        Ok(())
    }

    fn instrument_from_cache_by_id(
        &self,
        instrument_id: InstrumentId,
        product_type: BybitProductType,
    ) -> anyhow::Result<InstrumentAny> {
        let instrument = self
            .get_instrument(&instrument_id.symbol.inner())
            .filter(|cached| cached.id() == instrument_id && instrument_id.venue == *BYBIT_VENUE)
            .ok_or_else(|| InstrumentLookupError::not_found(instrument_id))?;
        anyhow::ensure!(
            BybitProductType::from_suffix(instrument_id.symbol.as_str()) == Some(product_type),
            "Bybit instrument {instrument_id} does not match requested category '{}'",
            product_type.as_str(),
        );
        Ok(instrument)
    }

    /// Requests trading fee rates for the specified product type and optional filters.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - Parsing fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/account/fee-rate>
    pub async fn request_fee_rates(
        &self,
        product_type: BybitProductType,
        symbol: Option<String>,
        base_coin: Option<String>,
    ) -> anyhow::Result<Vec<BybitFeeRate>> {
        let params = BybitFeeRateParams {
            category: product_type,
            symbol,
            base_coin,
        };

        let response = self.inner.get_fee_rate(&params).await?;
        Ok(response.result.list)
    }

    /// Requests every entry of the unified account transaction log matching `params`, across all
    /// pages.
    ///
    /// The log records wallet movements that fills do not carry, such as funding settlements and
    /// transfers. Times are UNIX milliseconds. Without a start and end Bybit returns the last 24
    /// hours; with one of them, the 24 hours from the start or up to the end; with both, the window
    /// must not exceed 7 days. The limit is the page size (1 to 50), and every page is fetched.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - Parsing fails.
    /// - The pagination cursor stops advancing or repeats.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/account/transaction-log>
    pub async fn request_transaction_log(
        &self,
        params: &BybitTransactionLogParams,
    ) -> anyhow::Result<Vec<BybitTransactionLog>> {
        Ok(self.inner.fetch_all_transaction_log(params).await?)
    }

    /// Requests the current account state for the specified account type.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - Parsing fails.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/account/wallet-balance>
    pub async fn request_account_state(
        &self,
        account_type: BybitAccountType,
        account_id: AccountId,
    ) -> anyhow::Result<AccountState> {
        let params = BybitWalletBalanceParams {
            account_type,
            coin: None,
        };

        let response = self.inner.get_wallet_balance(&params).await?;
        let ts_init = self.generate_ts_init();

        // Take the first wallet balance from the list
        let wallet_balance = response
            .result
            .list
            .first()
            .ok_or_else(|| anyhow::anyhow!("No wallet balance found in response"))?;

        parse_account_state(wallet_balance, account_id, ts_init)
    }

    /// Requests multiple order status reports.
    ///
    /// When `open_only` is true, the client queries the realtime endpoint for open orders
    /// and the most recent page of closed orders.
    ///
    /// On Mainnet and Testnet, full-history requests query ordinary history and separately
    /// request `Cancelled`, `Rejected`, and `Deactivated`. Without explicit time bounds, ordinary
    /// history covers seven days. The three terminal statuses have 24-hour retention and share
    /// a limit of 10,000 orders per query.
    ///
    /// In Demo, a full-history request can return reports when open orders and ordinary history
    /// satisfy the requested limit. Use `open_only` for a recent snapshot.
    ///
    /// Bybit applies `start` and `end` to creation time in full-history queries. The client filters
    /// closed reports by `updatedTime` and returns open reports regardless of age.
    /// A limit of zero returns no reports without checking the time window or querying Bybit.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - Credentials are missing.
    /// - The request fails, the instrument ID is invalid, or pagination cannot advance.
    /// - A returned order has no symbol, has no cached instrument, or cannot be parsed.
    /// - A full-history request reaches the terminal-history pass in Demo.
    /// - A full-history query reaches the 10,000-order cap for the three terminal statuses.
    /// - A full-history request supplies `end` without `start`, or `start` is at least 24 hours
    ///   old when collection completes.
    #[expect(clippy::too_many_arguments)]
    pub async fn request_order_status_reports(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: Option<InstrumentId>,
        open_only: bool,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<OrderStatusReport>> {
        if limit == Some(0) {
            return Ok(Vec::new());
        }

        anyhow::ensure!(
            open_only || start.is_some() || end.is_none(),
            "full order history requests with an end time require a start time"
        );

        let reports = self
            .request_order_status_reports_scoped(
                account_id,
                product_type,
                instrument_id,
                open_only,
                start,
                end,
                limit,
                None,
                (
                    start.map(|ts| ts.as_millisecond()),
                    end.map(|ts| ts.as_millisecond()),
                ),
                false,
                None,
                None,
            )
            .await?
            .into_reports()?;

        let retention_ms = TERMINAL_ORDER_HISTORY_RETENTION.as_u64() / NANOSECONDS_IN_MILLISECOND;
        let retention_start = Timestamp::now().as_millisecond() - retention_ms as i64;
        anyhow::ensure!(
            open_only || start.is_none_or(|start| start.as_millisecond() > retention_start),
            "requested order history reaches Bybit's 24-hour terminal-order retention"
        );
        Ok(reports)
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_order_status_reports_scoped(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: Option<InstrumentId>,
        open_only: bool,
        start: Option<Timestamp>,
        end: Option<Timestamp>,
        limit: Option<u32>,
        load_ids: Option<&[InstrumentId]>,
        history_window: (Option<i64>, Option<i64>),
        retain_order_identities: bool,
        resolve_spot_order_type: Option<&SpotOrderTypeResolver<'_>>,
        probe_order_ids: Option<(Option<ClientOrderId>, Option<VenueOrderId>)>,
    ) -> anyhow::Result<ReportRead<OrderStatusReport>> {
        if let Some(instrument_id) = instrument_id {
            anyhow::ensure!(
                instrument_in_scope(instrument_id, load_ids),
                "requested instrument {instrument_id} is outside reconciliation scope"
            );
        }

        // Extract symbol parameter from instrument_id if provided
        let symbol_param = if let Some(id) = instrument_id.as_ref() {
            let symbol_str = id.symbol.as_str();
            if symbol_str.is_empty() {
                None
            } else {
                Some(BybitSymbol::new(symbol_str)?.raw_symbol().to_string())
            }
        } else {
            None
        };

        let settle_coins: &[Option<&str>] =
            if product_type == BybitProductType::Linear && symbol_param.is_none() {
                &[Some("USDT"), Some("USDC")]
            } else {
                &[None]
            };

        let order_filters = order_filters(product_type);

        let realtime_modes: &[_] = if open_only {
            &[None, Some(BybitOpenOnly::ClosedRecent)]
        } else {
            &[None]
        };

        let mut read = ReportRead::new();
        let mut orders = Vec::new();
        let mut remaining = limit.map_or(usize::MAX, |limit| limit as usize);
        for &settle_coin in settle_coins {
            if remaining == 0 {
                break;
            }

            let mut seen_ids = AHashSet::new();

            for &open_only_mode in realtime_modes {
                for &order_filter in order_filters {
                    let params = BybitOpenOrdersParams {
                        category: product_type,
                        symbol: symbol_param.clone(),
                        settle_coin: settle_coin.map(str::to_owned),
                        order_filter,
                        open_only: open_only_mode,
                        ..Default::default()
                    };

                    self.collect_realtime_orders(
                        params,
                        remaining,
                        &mut seen_ids,
                        &mut orders,
                        retain_order_identities,
                    )
                    .await?;
                }
            }

            if !open_only {
                // The terminal filter also excludes partial fills, so keep the ordinary walk
                for terminal in [false, true] {
                    for &order_filter in order_filters {
                        let params = BybitOrderHistoryParams {
                            category: product_type,
                            symbol: symbol_param.clone(),
                            settle_coin: settle_coin.map(str::to_owned),
                            order_filter,
                            start_time: start.map(|ts| ts.as_millisecond()),
                            end_time: end.map(|ts| ts.as_millisecond()),
                            ..Default::default()
                        };

                        if let Err(e) = self
                            .collect_order_history(
                                params,
                                terminal,
                                remaining,
                                &mut seen_ids,
                                &mut orders,
                            )
                            .await
                        {
                            read.record_historical_error(e);
                        }
                    }
                }
            }

            remaining = remaining.saturating_sub(seen_ids.len());
        }

        read.append(self.parse_reconciliation_orders(
            select_probe_orders(orders, probe_order_ids),
            account_id,
            product_type,
            instrument_id,
            load_ids,
            history_window,
            retain_order_identities,
            resolve_spot_order_type,
        )?);
        Ok(read)
    }

    async fn collect_realtime_orders(
        &self,
        mut params: BybitOpenOrdersParams,
        limit: usize,
        seen_ids: &mut AHashSet<Ustr>,
        orders: &mut Vec<BybitOrder>,
        retain_order_identities: bool,
    ) -> anyhow::Result<()> {
        let mut walk = CursorWalk::default();

        loop {
            let remaining = limit.saturating_sub(seen_ids.len());
            if remaining == 0 {
                return Ok(());
            }

            params.limit = Some(remaining.min(50) as u32);
            let page = self
                .inner
                .get_order_page(BYBIT_ORDER_REALTIME, params.category, &params)
                .await?;

            for order in page.list {
                if seen_ids.insert(order.order_id) || retain_order_identities {
                    orders.push(order);
                }
            }

            if params.open_only.is_some() {
                return Ok(());
            }

            params.cursor = walk.advance(BYBIT_ORDER_REALTIME, page.next_page_cursor)?;

            if params.cursor.is_none() {
                return Ok(());
            }
        }
    }

    async fn collect_order_history(
        &self,
        mut params: BybitOrderHistoryParams,
        terminal: bool,
        limit: usize,
        seen_ids: &mut AHashSet<Ustr>,
        orders: &mut Vec<BybitOrder>,
    ) -> anyhow::Result<()> {
        let mut walk = CursorWalk::default();
        let mut fetched = 0;

        loop {
            let remaining = limit.saturating_sub(seen_ids.len());
            if remaining == 0 {
                return Ok(());
            }

            params.limit = Some(remaining.min(50) as u32);
            let page = self.inner.get_order_history(&params, terminal).await?;

            fetched += page.list.len();

            for order in page.list {
                seen_ids.insert(order.order_id);
                orders.push(order);
            }

            anyhow::ensure!(
                !terminal || fetched < BYBIT_ORDER_HISTORY_TERMINAL_LIMIT,
                "Bybit terminal order history reached the {BYBIT_ORDER_HISTORY_TERMINAL_LIMIT}-order cap"
            );

            params.cursor = walk.advance(BYBIT_ORDER_HISTORY, page.next_page_cursor)?;

            if params.cursor.is_none() {
                return Ok(());
            }
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn parse_reconciliation_orders(
        &self,
        orders: Vec<BybitOrder>,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: Option<InstrumentId>,
        load_ids: Option<&[InstrumentId]>,
        history_window: (Option<i64>, Option<i64>),
        retain_order_identities: bool,
        resolve_spot_order_type: Option<&SpotOrderTypeResolver<'_>>,
    ) -> anyhow::Result<ReportRead<OrderStatusReport>> {
        let ts_init = self.generate_ts_init();
        let mut read = ReportRead::new();
        let mut reported = AHashMap::new();

        for order in orders {
            anyhow::ensure!(!order.symbol.is_empty(), "order symbol is empty");
            let symbol = Symbol::from_ustr_unchecked(make_bybit_symbol(order.symbol, product_type));
            let id = InstrumentId::new(symbol, *BYBIT_VENUE);
            let in_scope = instrument_id.is_none_or(|requested| requested == id)
                && instrument_in_scope(id, load_ids);

            if !in_scope {
                log::debug!("Skipping out-of-scope order report for {id}");
            }

            let historical = matches!(
                order.order_status,
                BybitOrderStatus::Rejected
                    | BybitOrderStatus::PartiallyFilledCanceled
                    | BybitOrderStatus::Filled
                    | BybitOrderStatus::Canceled
                    | BybitOrderStatus::Deactivated
            );

            let previous = reported.get(&order.order_id);
            let supplemental = !in_scope || previous.is_some();

            if historical
                && !order_updated_in_window(&order, history_window, supplemental, &mut read)
            {
                continue;
            }

            if retain_order_identities {
                read.observe_order(
                    order.order_id.as_str(),
                    account_id,
                    Some(id),
                    Some(order.order_link_id.as_str()),
                    order.side.into(),
                );
            }

            match (in_scope, previous) {
                (true, Some(&index)) => {
                    self.retain_spot_history_fallback(&order, id, index, &mut read);
                }
                (true, None) => {
                    if let Some(report) = self.parse_reconciliation_order(
                        &order,
                        id,
                        account_id,
                        ts_init,
                        historical,
                        &mut read,
                        resolve_spot_order_type,
                    )? {
                        reported.insert(order.order_id, read.reports.len());
                        read.reports.push(report);
                    }
                }
                (false, _) => {}
            }
        }

        Ok(read)
    }

    fn retain_spot_history_fallback(
        &self,
        order: &BybitOrder,
        instrument_id: InstrumentId,
        index: usize,
        read: &mut ReportRead<OrderStatusReport>,
    ) {
        let primary = &read.reports[index];
        let Some(alternate) = read.spot_order_type_projections.get_mut(&primary.report_id) else {
            return;
        };

        if primary.order_status.is_closed()
            && alternate.is_none()
            && primary.instrument_id == instrument_id
            && order.stop_order_type == BybitStopOrderType::Stop
            && map_order_type(primary.order_type).is_ok_and(|(kind, _)| kind == order.order_type)
            && let Ok(instrument) = self.instrument_from_cache(&primary.instrument_id.symbol)
            && let Ok((fallback, _)) = parse_http_order_report(
                order,
                &instrument,
                primary.account_id,
                primary.ts_init,
                None,
            )
            && fallback.client_order_id == primary.client_order_id
            && fallback.order_side == primary.order_side
        {
            *alternate = Some(Box::new(fallback));
        }
    }

    #[expect(clippy::too_many_arguments)]
    fn parse_reconciliation_order(
        &self,
        order: &BybitOrder,
        instrument_id: InstrumentId,
        account_id: AccountId,
        ts_init: UnixNanos,
        historical: bool,
        read: &mut ReportRead<OrderStatusReport>,
        resolve_spot_order_type: Option<&SpotOrderTypeResolver<'_>>,
    ) -> anyhow::Result<Option<OrderStatusReport>> {
        let instrument = match self.instrument_from_cache(&instrument_id.symbol) {
            Ok(instrument) => instrument,
            Err(_) if historical => {
                read.record_historical_miss(instrument_id);
                return Ok(None);
            }
            Err(e) => return Err(e),
        };

        match parse_http_order_report(
            order,
            &instrument,
            account_id,
            ts_init,
            resolve_spot_order_type,
        ) {
            Ok((report, classified_locally)) => {
                if classified_locally {
                    read.spot_order_type_projections
                        .insert(report.report_id, None);
                }

                Ok(Some(report))
            }
            Err(e) if historical => {
                read.record_historical_error(e);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Fetches execution history (fills) for the account and returns a list of [`FillReport`]s.
    ///
    /// Funding executions are skipped.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The instrument ID is invalid.
    /// - Pagination cannot advance.
    /// - A returned fill has no symbol, has no cached instrument, or cannot be parsed.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/order/execution>
    pub async fn request_fill_reports(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: Option<InstrumentId>,
        start: Option<i64>,
        end: Option<i64>,
        limit: Option<u32>,
    ) -> anyhow::Result<Vec<FillReport>> {
        self.request_fill_reports_scoped(
            account_id,
            product_type,
            instrument_id,
            None,
            start,
            end,
            limit,
            None,
            false,
        )
        .await?
        .into_reports()
    }

    #[expect(clippy::too_many_arguments)]
    pub(crate) async fn request_fill_reports_scoped(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: Option<InstrumentId>,
        venue_order_id: Option<VenueOrderId>,
        start: Option<i64>,
        end: Option<i64>,
        limit: Option<u32>,
        load_ids: Option<&[InstrumentId]>,
        allow_incomplete_history: bool,
    ) -> anyhow::Result<ReportRead<FillReport>> {
        if let Some(instrument_id) = instrument_id {
            anyhow::ensure!(
                instrument_in_scope(instrument_id, load_ids),
                "requested instrument {instrument_id} is outside reconciliation scope"
            );
        }

        // Build query parameters
        let symbol = if let Some(id) = instrument_id {
            let bybit_symbol = BybitSymbol::new(id.symbol.as_str())?;
            Some(bybit_symbol.raw_symbol().to_string())
        } else {
            None
        };

        let base_coins = match (product_type, symbol.as_ref(), venue_order_id, load_ids) {
            (BybitProductType::Option, None, None, Some(ids)) if !ids.is_empty() => {
                Self::option_fill_base_coins(ids)
                    .into_iter()
                    .map(Some)
                    .collect()
            }
            _ => vec![None],
        };

        let allow_incomplete_history =
            allow_incomplete_history && base_coins.first().is_some_and(Option::is_some);

        let params = BybitTradeHistoryParams {
            category: product_type,
            symbol,
            order_id: venue_order_id.map(|id| id.to_string()),
            start_time: start,
            end_time: end,
            ..Default::default()
        };

        let partial_scope = load_ids.filter(|_| allow_incomplete_history);
        let history = self
            .request_execution_history(account_id, params, &base_coins, limit, partial_scope)
            .await?;

        self.parse_reconciliation_fills(
            account_id,
            product_type,
            instrument_id,
            venue_order_id,
            (start, end),
            load_ids,
            allow_incomplete_history,
            history,
        )
    }

    #[expect(clippy::too_many_arguments)]
    fn parse_reconciliation_fills(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: Option<InstrumentId>,
        venue_order_id: Option<VenueOrderId>,
        window: (Option<i64>, Option<i64>),
        load_ids: Option<&[InstrumentId]>,
        allow_incomplete_history: bool,
        history: ReportRead<BybitExecution>,
    ) -> anyhow::Result<ReportRead<FillReport>> {
        let mut read = ReportRead {
            reports: Vec::new(),
            historical_incomplete: history.historical_incomplete,
            historical_error: history.historical_error,
            order_identities: history.order_identities,
            spot_order_type_projections: history.spot_order_type_projections,
        };

        let ts_init = self.generate_ts_init();

        for execution in history.reports {
            if execution.symbol.is_empty() {
                anyhow::ensure!(allow_incomplete_history, "execution symbol is empty");

                if execution_outside_window(&execution.exec_time, window, true)? {
                    continue;
                }

                parse_fill_commission(&execution)?;
                read.observe_order(
                    execution.order_id.as_str(),
                    account_id,
                    None,
                    Some(execution.order_link_id.as_str()),
                    execution.side.into(),
                );

                log::warn!("Option fill history contains an execution without a symbol");
                read.historical_incomplete = true;
                continue;
            }

            anyhow::ensure!(
                venue_order_id.is_none_or(|id| id.as_str() == execution.order_id.as_str()),
                "execution does not match requested order",
            );
            let symbol =
                Symbol::from_ustr_unchecked(make_bybit_symbol(execution.symbol, product_type));
            let id = InstrumentId::new(symbol, *BYBIT_VENUE);
            let in_scope = instrument_id.is_none_or(|requested| requested == id)
                && instrument_in_scope(id, load_ids);

            if !in_scope {
                log::debug!("Skipping out-of-scope fill report for {id}");
            }

            self.record_execution_fill(
                &execution,
                account_id,
                id,
                window,
                ts_init,
                in_scope,
                allow_incomplete_history,
                &mut read,
            )?;
        }

        Ok(read)
    }

    #[expect(clippy::too_many_arguments)]
    fn record_execution_fill(
        &self,
        execution: &BybitExecution,
        account_id: AccountId,
        instrument_id: InstrumentId,
        window: (Option<i64>, Option<i64>),
        ts_init: UnixNanos,
        in_scope: bool,
        allow_incomplete_history: bool,
        read: &mut ReportRead<FillReport>,
    ) -> anyhow::Result<()> {
        if (!in_scope && !allow_incomplete_history)
            || execution_outside_window(&execution.exec_time, window, allow_incomplete_history)?
        {
            return Ok(());
        }

        if allow_incomplete_history {
            read.observe_order(
                execution.order_id.as_str(),
                account_id,
                Some(instrument_id),
                Some(execution.order_link_id.as_str()),
                execution.side.into(),
            );
        }

        if !in_scope {
            return Ok(());
        }

        let Ok(instrument) = self.instrument_from_cache(&instrument_id.symbol) else {
            if allow_incomplete_history {
                parse_fill_commission(execution)?;
            }

            read.record_historical_miss(instrument_id);
            return Ok(());
        };

        match parse_fill_report(execution, account_id, &instrument, ts_init) {
            Ok(report) => read.reports.push(report),
            Err(e) if allow_incomplete_history && !e.is::<BybitFillCommissionError>() => {
                log::warn!("Invalid option fill report for {instrument_id}: {e:#}");
                read.historical_incomplete = true;
            }
            Err(e) => return Err(e),
        }

        Ok(())
    }

    fn option_fill_base_coins(ids: &[InstrumentId]) -> BTreeSet<&str> {
        ids.iter()
            .filter(|id| {
                id.venue == *BYBIT_VENUE
                    && BybitProductType::from_suffix(id.symbol.as_str())
                        == Some(BybitProductType::Option)
            })
            .filter_map(|id| id.symbol.as_str().split_once('-').map(|(base, _)| base))
            .collect()
    }

    async fn request_execution_history(
        &self,
        account_id: AccountId,
        params: BybitTradeHistoryParams,
        base_coins: &[Option<&str>],
        limit: Option<u32>,
        partial_scope: Option<&[InstrumentId]>,
    ) -> anyhow::Result<ReportRead<BybitExecution>> {
        let mut read = ReportRead::new();

        for base_coin in base_coins {
            let params = BybitTradeHistoryParams {
                base_coin: base_coin.map(str::to_owned),
                ..params.clone()
            };

            if let Err(e) = self
                .request_execution_pages(account_id, params, limit, partial_scope, &mut read)
                .await
            {
                if partial_scope.is_none()
                    || !matches!(
                        e.downcast_ref::<BybitHttpError>(),
                        Some(
                            BybitHttpError::BybitError { .. }
                                | BybitHttpError::JsonError(_)
                                | BybitHttpError::NetworkError(_)
                                | BybitHttpError::UnexpectedStatus { .. }
                        )
                    )
                {
                    return Err(e);
                }

                log::warn!("Option fill history for {base_coin:?} is incomplete: {e:#}");
                read.historical_incomplete = true;
            }
        }

        Ok(read)
    }

    async fn request_execution_pages(
        &self,
        account_id: AccountId,
        mut params: BybitTradeHistoryParams,
        limit: Option<u32>,
        partial_scope: Option<&[InstrumentId]>,
        read: &mut ReportRead<BybitExecution>,
    ) -> anyhow::Result<()> {
        let mut cursor_walk = CursorWalk::default();

        loop {
            let remaining = limit.map_or(100, |limit| {
                (limit as usize).saturating_sub(read.reports.len()).min(100)
            });

            if remaining == 0 {
                break;
            }

            params.limit = Some(remaining as u32);

            let result = self
                .read_execution_page(account_id, &params, partial_scope, read)
                .await?;

            for execution in result.list {
                if execution.exec_type == BybitExecType::Funding {
                    log::debug!(
                        "Skipping funding execution: symbol={}, order_id={}, exec_id={}",
                        execution.symbol,
                        execution.order_id,
                        execution.exec_id,
                    );
                    continue;
                }

                read.reports.push(execution);
            }

            params.cursor = match cursor_walk.advance(BYBIT_EXECUTION_LIST, result.next_page_cursor)
            {
                Ok(cursor) => cursor,
                Err(e) if partial_scope.is_some() => {
                    log::warn!("Option fill history pagination is incomplete: {e:#}");
                    read.historical_incomplete = true;
                    break;
                }
                Err(e) => return Err(e),
            };

            if params.cursor.is_none() {
                break;
            }
        }

        Ok(())
    }

    async fn read_execution_page(
        &self,
        account_id: AccountId,
        params: &BybitTradeHistoryParams,
        partial_scope: Option<&[InstrumentId]>,
        read: &mut ReportRead<BybitExecution>,
    ) -> anyhow::Result<BybitCursorList<BybitExecution>> {
        let Some(scope) = partial_scope else {
            return Ok(self.inner.get_trade_history(params).await?.result);
        };

        let response: BybitCursorListResponse<serde_json::Value> = self
            .inner
            .send_request(Method::GET, BYBIT_EXECUTION_LIST, Some(params), None, true)
            .await?;
        let mut list = Vec::with_capacity(response.result.list.len());
        for row in response.result.list {
            match BybitExecution::deserialize(&row) {
                Ok(execution) => list.push(execution),
                Err(e) if option_execution_in_window(&row, params) => {
                    let instrument = observe_option_execution(&row, account_id, read);
                    if instrument.is_none_or(|id| scope.contains(&id)) {
                        let fee = execution_commission_field(&row, "execFee")?;
                        let currency = execution_commission_field(&row, "feeCurrency")?;
                        parse_execution_commission(fee, currency)?;
                        log::warn!("Invalid option execution history row: {e}");
                        read.historical_incomplete = true;
                    }
                }
                Err(_) => {}
            }
        }

        Ok(BybitCursorList {
            list,
            next_page_cursor: response.result.next_page_cursor,
            category: response.result.category,
        })
    }

    /// Fetches position information for the account and returns a list of [`PositionStatusReport`]s.
    ///
    /// Derivative position reports fail as a set if any row cannot be resolved or parsed.
    /// When SPOT position reports are enabled, the requested instrument must be cached.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The request fails.
    /// - The instrument ID is invalid.
    /// - Pagination cannot advance.
    /// - A derivative position row has no symbol.
    /// - A derivative position's instrument, or the requested SPOT instrument, is not cached.
    /// - A derivative position row cannot be parsed.
    /// - SPOT position reports are enabled and no instrument is specified, because wallet balances
    ///   carry no pair identity.
    ///
    /// # References
    ///
    /// <https://bybit-exchange.github.io/docs/v5/position>
    pub async fn request_position_status_reports(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: Option<InstrumentId>,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        self.request_position_status_reports_scoped(account_id, product_type, instrument_id, None)
            .await
    }

    pub(crate) async fn request_position_status_reports_scoped(
        &self,
        account_id: AccountId,
        product_type: BybitProductType,
        instrument_id: Option<InstrumentId>,
        load_ids: Option<&[InstrumentId]>,
    ) -> anyhow::Result<Vec<PositionStatusReport>> {
        if let Some(instrument_id) = instrument_id {
            anyhow::ensure!(
                instrument_in_scope(instrument_id, load_ids),
                "requested instrument {instrument_id} is outside reconciliation scope"
            );
        }

        // Handle SPOT position reports via wallet balances if flag is enabled
        if product_type == BybitProductType::Spot {
            if self.use_spot_position_reports.load(Ordering::Relaxed) {
                let Some(instrument_id) = instrument_id else {
                    anyhow::bail!(
                        "SPOT wallet balances carry no pair identity and cannot be attributed for a bulk position report request"
                    );
                };

                self.instrument_from_cache(&instrument_id.symbol)?;
                return self
                    .generate_spot_position_reports_from_wallet(account_id, instrument_id)
                    .await;
            } else {
                // Return empty vector when SPOT position reports are disabled
                return Ok(Vec::new());
            }
        }

        let ts_init = self.generate_ts_init();
        let mut reports = Vec::new();

        // Build query parameters based on whether a specific instrument is requested
        let symbol = if let Some(id) = instrument_id {
            let symbol_str = id.symbol.as_str();
            if symbol_str.is_empty() {
                anyhow::bail!("InstrumentId symbol is empty");
            }
            let bybit_symbol = BybitSymbol::new(symbol_str)?;
            Some(bybit_symbol.raw_symbol().to_string())
        } else {
            None
        };

        // For LINEAR category, the API requires either symbol OR settleCoin
        let settle_coins: &[Option<&str>] =
            if product_type == BybitProductType::Linear && symbol.is_none() {
                &[Some("USDT"), Some("USDC")]
            } else {
                &[None]
            };

        for settle_coin in settle_coins {
            let params = BybitPositionListParams {
                category: product_type,
                symbol: symbol.clone(),
                base_coin: None,
                settle_coin: settle_coin.map(str::to_string),
                limit: Some(200), // Max 200 per request
                cursor: None,
            };

            self.request_position_pages(account_id, params, ts_init, load_ids, &mut reports)
                .await?;
        }

        Ok(reports)
    }

    async fn request_position_pages(
        &self,
        account_id: AccountId,
        mut params: BybitPositionListParams,
        ts_init: UnixNanos,
        load_ids: Option<&[InstrumentId]>,
        reports: &mut Vec<PositionStatusReport>,
    ) -> anyhow::Result<()> {
        let mut cursor_walk = CursorWalk::default();

        loop {
            let response = self.inner.get_positions(&params).await?;

            for position in response.result.list {
                if position.symbol.is_empty() {
                    anyhow::bail!(
                        "Position symbol is empty, category={:?}, symbol={:?}, settle_coin={:?}",
                        params.category,
                        params.symbol,
                        params.settle_coin,
                    );
                }

                let symbol = Symbol::new(format!(
                    "{}{}",
                    position.symbol.as_str(),
                    params.category.suffix()
                ));
                let id = InstrumentId::new(symbol, *BYBIT_VENUE);

                if params
                    .symbol
                    .as_ref()
                    .is_some_and(|requested| requested != position.symbol.as_str())
                    || !instrument_in_scope(id, load_ids)
                {
                    log::debug!("Skipping out-of-scope position report for {id}");
                    continue;
                }

                let instrument = self.instrument_from_cache(&symbol)?;
                let report =
                    parse_position_status_report(&position, account_id, &instrument, ts_init)
                        .with_context(|| format!("failed to parse position report for {symbol}"))?;
                reports.push(report);
            }

            params.cursor =
                cursor_walk.advance(BYBIT_POSITION_LIST, response.result.next_page_cursor)?;

            if params.cursor.is_none() {
                break;
            }
        }

        Ok(())
    }

    async fn query_order_by_id(
        &self,
        product_type: BybitProductType,
        spot_symbol: Option<&str>,
        order_id: Ustr,
        client_order_id: Option<ClientOrderId>,
        context: &str,
    ) -> anyhow::Result<BybitOrder> {
        let params = BybitOpenOrdersParams {
            category: product_type,
            symbol: spot_symbol.map(str::to_string),
            order_id: Some(order_id.to_string()),
            ..Default::default()
        };

        let order = if spot_symbol.is_some() {
            let acknowledged = client_order_id.map(|link| (order_id, link.inner()));
            self.query_realtime_order(params, acknowledged).await?
        } else {
            self.inner
                .get_order_page(BYBIT_ORDER_REALTIME, product_type, &params)
                .await?
                .list
                .into_iter()
                .next()
        };

        order.ok_or_else(|| anyhow::anyhow!("No order returned {context}"))
    }
}

fn parse_http_order_report(
    order: &BybitOrder,
    instrument: &InstrumentAny,
    account_id: AccountId,
    ts_init: UnixNanos,
    resolve_spot_order_type: Option<&SpotOrderTypeResolver<'_>>,
) -> anyhow::Result<(OrderStatusReport, bool)> {
    let instrument_id = instrument.id();
    let local_type = if let Some(resolve) = resolve_spot_order_type
        && order.stop_order_type == BybitStopOrderType::Stop
        && order.trigger_direction == BybitTriggerDirection::None
        && BybitProductType::from_suffix(instrument_id.symbol.as_str())
            == Some(BybitProductType::Spot)
    {
        resolve(order, account_id, instrument_id)?
    } else {
        None
    };

    let report = parse_order_status_report_with_local_type(
        order, instrument, account_id, ts_init, local_type,
    )?;
    Ok((report, local_type.is_some()))
}

pub(crate) fn finish_bars(mut bars: Vec<Bar>, limit: Option<u32>) -> Vec<Bar> {
    if let Some(limit) = limit {
        bars.truncate(limit as usize);
    }

    bars.reverse();
    bars
}

fn http_retry_config(
    timeout_secs: u64,
    max_retries: u32,
    retry_delay_ms: u64,
    retry_delay_max_ms: u64,
) -> RetryConfig {
    // The HTTP client applies a shorter timeout from the send, which leaves room here for a quota wait
    let operation_timeout_ms = timeout_secs.saturating_mul(1_000).max(60_000);

    RetryConfig {
        max_retries,
        initial_delay_ms: retry_delay_ms,
        max_delay_ms: retry_delay_max_ms,
        backoff_factor: 2.0,
        jitter_ms: 1000,
        operation_timeout_ms: Some(operation_timeout_ms),
        immediate_first: false,
        max_elapsed_ms: Some(operation_timeout_ms.max(180_000)),
    }
}

fn kline_query(
    category: BybitProductType,
    symbol: &BybitSymbol,
    interval: BybitKlineInterval,
    start: Option<Timestamp>,
    end: Option<Timestamp>,
    mode: CollectionMode<'_>,
) -> Option<(BybitKlinesParams, RangeInclusive<i64>)> {
    let now_ms = get_atomic_clock_realtime().get_time_ms() as i64;

    let mut params = BybitKlinesParams {
        category,
        symbol: symbol.raw_symbol().to_string(),
        interval,
        start: start.map(Timestamp::as_millisecond),
        end: end.map(Timestamp::as_millisecond),
        limit: Some(1000),
    };

    if !mode.is_data_request() {
        return Some((params, 0..=now_ms));
    }

    // Bybit indexes opens, but the data engine bounds historical bars by close
    let first_close_ms = start.map_or(0, |start| {
        let extra_ms = start.subsec_nanosecond() % NANOSECONDS_IN_MILLISECOND as i32 > 0;
        start.as_millisecond() + i64::from(extra_ms)
    });

    let last_close_ms = params.end.map_or(now_ms, |end| now_ms.min(end));
    if last_close_ms < interval.bar_end_time_ms(0) {
        return None;
    }

    // Use the longest month for lookback and exclude opens at the upper close boundary
    params.start = params.start.map(|ms| (ms - interval.duration_ms()).max(0));
    params.end = params.end.map(|ms| match interval {
        BybitKlineInterval::Month1 => ms - 1,
        _ => ms - interval.duration_ms(),
    });

    Some((params, first_close_ms..=last_close_ms))
}

fn collect_kline_page(
    page: MarketRows<BybitKline>,
    mode: CollectionMode<'_>,
    seen: &mut AHashSet<i64>,
    bars: &mut Vec<Bar>,
    parse: impl Fn(i64, &BybitKline) -> anyhow::Result<Option<Bar>>,
) -> anyhow::Result<Option<i64>> {
    let mut row_error = page.error.map(anyhow::Error::from);

    let mut klines: Vec<_> = page
        .data
        .into_iter()
        .filter_map(
            |kline| match parse_history_millis(&kline.start, "kline.start") {
                Ok(ts) => Some((ts, kline)),
                Err(e) => {
                    if mode.is_data_request() {
                        row_error.get_or_insert(e);
                    }

                    None
                }
            },
        )
        .collect();

    klines.sort_by_key(|(ts, _)| *ts);

    // Check progress before filtering open candles, which still advance the page boundary
    let earliest = klines
        .first()
        .filter(|_| klines.iter().any(|(ts, _)| !seen.contains(ts)))
        .map(|(ts, _)| *ts);

    if earliest.is_some() {
        bars.reserve(klines.len());

        for (ts, kline) in klines {
            if seen.contains(&ts) {
                continue;
            }

            match parse(ts, &kline) {
                Ok(Some(bar)) => {
                    bars.push(bar);
                    seen.insert(ts);
                }
                Err(e) if mode.is_data_request() => {
                    row_error.get_or_insert(e);
                }
                _ => {}
            }
        }
    }

    row_error.map_or(Ok(earliest), Err)
}

fn parse_history_millis(value: &str, field: &str) -> anyhow::Result<i64> {
    let ts = parse_millis_timestamp(value, field)?;
    Ok((ts.as_u64() / NANOSECONDS_IN_MILLISECOND) as i64)
}

fn submit_rejection(order: &BybitOrder, spot_stop: bool) -> Option<anyhow::Error> {
    // With fills the report parser maps a rejection to a cancellation.
    if !matches!(order.cum_exec_qty.as_str(), "0" | "") {
        return None;
    }

    let status = order.order_status;
    let rejected = status == BybitOrderStatus::Rejected
        || (status == BybitOrderStatus::Canceled
            && bybit_rejection_due_post_only(order.reject_reason.as_str()));

    if !rejected {
        return None;
    }

    let rejection = BybitSubmitOrderError::Rejected {
        reason: order.reject_reason.to_string(),
    };

    Some(if spot_stop {
        let source = BybitSpotStopRejection {
            venue_order_id: VenueOrderId::new(order.order_id),
            status,
        };

        anyhow::Error::new(source).context(rejection)
    } else {
        rejection.into()
    })
}

fn order_matches(
    order: &BybitOrder,
    symbol: Option<&str>,
    order_id: Option<&str>,
    order_link_id: Option<&str>,
    acknowledged: Option<(Ustr, Ustr)>,
) -> bool {
    acknowledged.is_none_or(|(id, link)| order.order_id == id && order.order_link_id == link)
        && order_id.is_none_or(|id| order.order_id == id)
        && order_link_id.is_none_or(|id| order.order_link_id == id)
        && symbol.is_none_or(|symbol| order.symbol == symbol)
}

fn select_probe_orders(
    mut orders: Vec<BybitOrder>,
    probe_order_ids: Option<(Option<ClientOrderId>, Option<VenueOrderId>)>,
) -> Vec<BybitOrder> {
    if let Some((client_order_id, venue_order_id)) = probe_order_ids {
        orders.retain(|order| {
            client_order_id.is_some_and(|id| order.order_link_id == id.inner())
                || venue_order_id.is_some_and(|id| order.order_id == id.inner())
        });
    }

    orders
}

fn order_filters(product_type: BybitProductType) -> &'static [Option<BybitOrderFilter>] {
    if product_type == BybitProductType::Option {
        &[None]
    } else {
        &[None, Some(BybitOrderFilter::StopOrder)]
    }
}

fn instrument_base_coin(
    product_type: BybitProductType,
    symbol: Option<&str>,
    base_coin: Option<Ustr>,
) -> Option<String> {
    base_coin.map(|coin| coin.to_string()).or_else(|| {
        (product_type == BybitProductType::Option && symbol.is_none()).then(|| "All".to_string())
    })
}

#[derive(Debug, thiserror::Error)]
enum BybitRecentTradeParseError {
    #[error("failed to parse Bybit recent trades")]
    Payload(#[source] BybitHttpError),
    #[error("failed to parse Bybit recent trade '{exec_id}'")]
    Row {
        exec_id: String,
        #[source]
        source: anyhow::Error,
    },
}

fn ensure_market_category(
    actual: BybitProductType,
    expected: BybitProductType,
) -> anyhow::Result<()> {
    anyhow::ensure!(
        actual == expected,
        "Bybit market data response category '{}' does not match requested '{}'",
        actual.as_str(),
        expected.as_str(),
    );
    Ok(())
}

fn ensure_market_symbol(actual: Ustr, expected: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        actual.as_str() == expected,
        "Bybit market data response symbol '{actual}' does not match requested '{expected}'"
    );
    Ok(())
}

fn perp_status(status: MarketStatusAction, is_scheduled_perp: bool) -> MarketStatusAction {
    // A perp with a non-zero delivery time is scheduled for delisting
    if status == MarketStatusAction::Trading && is_scheduled_perp {
        MarketStatusAction::PreClose
    } else {
        status
    }
}

fn order_updated_in_window(
    order: &BybitOrder,
    (start, end): (Option<i64>, Option<i64>),
    supplemental: bool,
    read: &mut ReportRead<OrderStatusReport>,
) -> bool {
    match millis_in_window(&order.updated_time, start, end) {
        Ok(in_window) => in_window,
        Err(_) if supplemental => true,
        Err(e) => {
            read.record_historical_error(e);
            false
        }
    }
}

fn option_execution_in_window(row: &serde_json::Value, params: &BybitTradeHistoryParams) -> bool {
    row["execType"].as_str() != Some("Funding")
        && !row["execTime"].as_str().is_some_and(|time| {
            matches!(
                execution_outside_window(time, (params.start_time, params.end_time), true),
                Ok(true)
            )
        })
}

fn observe_option_execution(
    row: &serde_json::Value,
    account_id: AccountId,
    read: &mut ReportRead<BybitExecution>,
) -> Option<InstrumentId> {
    let instrument_id = row["symbol"]
        .as_str()
        .filter(|symbol| !symbol.is_empty())
        .map(|symbol| {
            let symbol =
                Symbol::from_ustr_unchecked(make_bybit_symbol(symbol, BybitProductType::Option));
            InstrumentId::new(symbol, *BYBIT_VENUE)
        });

    if let Some(order_id) = row["orderId"].as_str() {
        let side = match row["side"].as_str() {
            Some("Buy") => Some(OrderSide::Buy),
            Some("Sell") => Some(OrderSide::Sell),
            _ => None,
        };

        read.observe_order(
            order_id,
            account_id,
            instrument_id,
            row["orderLinkId"].as_str(),
            side,
        );
    }

    instrument_id
}

fn execution_outside_window(
    time: &str,
    (start, end): (Option<i64>, Option<i64>),
    allow_incomplete_history: bool,
) -> anyhow::Result<bool> {
    match millis_in_window(time, start, end) {
        Ok(false) => {
            Ok(!allow_incomplete_history
                || parse_millis_timestamp(time, "execution.execTime").is_ok())
        }
        Err(e) if !allow_incomplete_history => Err(e),
        _ => Ok(false),
    }
}

fn execution_commission_field<'a>(
    row: &'a serde_json::Value,
    field: &str,
) -> anyhow::Result<&'a str> {
    row.get(field)
        .with_context(|| format!("missing field `{field}`"))?
        .as_str()
        .with_context(|| format!("invalid field `{field}`"))
}

#[cfg(test)]
mod tests {
    use axum::{
        Json, Router,
        extract::Query,
        http::{HeaderMap, Uri},
        routing::{get, post},
    };
    use nautilus_model::enums::AggressorSide;
    use nautilus_testkit::http::assert_http_redirect_rejected;
    use rstest::rstest;

    use super::*;
    use crate::common::testing::{eth_option_definition, eth_option_instrument, load_test_json};

    #[rstest]
    fn test_submit_rejection_preserves_direct_http_error(#[values(false, true)] spot_stop: bool) {
        let mut response: BybitOpenOrdersResponse =
            serde_json::from_str(&load_test_json("http_get_orders_realtime.json")).unwrap();
        let order = &mut response.result.list[0];
        order.order_status = BybitOrderStatus::Canceled;
        order.reject_reason = Ustr::from("EC_PostOnlyWillTakeLiquidity");

        let error = submit_rejection(order, spot_stop).unwrap();
        order.cum_exec_qty = "0.004".to_string();
        let partial = submit_rejection(order, spot_stop);

        assert_eq!(
            error.to_string(),
            "Order rejected: EC_PostOnlyWillTakeLiquidity"
        );
        assert!(matches!(
            error.downcast_ref::<BybitSubmitOrderError>(),
            Some(BybitSubmitOrderError::Rejected { reason }) if reason == "EC_PostOnlyWillTakeLiquidity"
        ));
        assert_eq!(error.is::<BybitSpotStopRejection>(), spot_stop);
        assert!(partial.is_none());
    }

    #[rstest]
    #[case::short(10, 60_000, 180_000, 120_000, 180_000)]
    #[case::default(60, 60_000, 180_000, 120_000, 180_000)]
    #[case::long(150, 150_000, 180_000, 210_000, 210_000)]
    #[case::beyond_retry_limit(200, 200_000, 200_000, 260_000, 260_000)]
    fn test_retry_budgets_cover_configured_timeout(
        #[values(false, true)] signed: bool,
        #[case] timeout_secs: u64,
        #[case] attempt_ms: u64,
        #[case] elapsed_ms: u64,
        #[case] withdrawal_attempt_ms: u64,
        #[case] withdrawal_elapsed_ms: u64,
    ) {
        let client = if signed {
            BybitRawHttpClient::with_credentials(
                "key".to_string(),
                "secret".to_string(),
                None,
                timeout_secs,
                4,
                20,
                300,
                5_000,
                None,
            )
        } else {
            BybitRawHttpClient::new(None, timeout_secs, 4, 20, 300, 5_000, None)
        }
        .unwrap();

        let config = client.endpoint_retry_config("/v5/market/time");
        let withdrawal = client.endpoint_retry_config(BYBIT_WITHDRAWAL_RECORDS_ENDPOINT);

        assert_eq!(config.max_retries, 4);
        assert_eq!(config.initial_delay_ms, 20);
        assert_eq!(config.max_delay_ms, 300);
        assert_eq!(config.operation_timeout_ms, Some(attempt_ms));
        assert_eq!(config.max_elapsed_ms, Some(elapsed_ms));
        assert_eq!(withdrawal.operation_timeout_ms, Some(withdrawal_attempt_ms));
        assert_eq!(withdrawal.max_elapsed_ms, Some(withdrawal_elapsed_ms));
    }

    #[rstest]
    fn test_retry_budgets_saturate() {
        let mut client = BybitRawHttpClient::new(None, 60, 0, 1, 1, 5_000, None).unwrap();
        client.retry_config = http_retry_config(u64::MAX / 1_000 + 1, 0, 1, 1);

        let config = client.endpoint_retry_config("/v5/market/time");
        let withdrawal = client.endpoint_retry_config(BYBIT_WITHDRAWAL_RECORDS_ENDPOINT);

        assert_eq!(config.operation_timeout_ms, Some(u64::MAX));
        assert_eq!(config.max_elapsed_ms, Some(u64::MAX));
        assert_eq!(withdrawal.operation_timeout_ms, Some(u64::MAX));
        assert_eq!(withdrawal.max_elapsed_ms, Some(u64::MAX));
    }

    #[rstest]
    fn test_funding_intervals_stop_at_an_incomplete_page() {
        let parsed: BybitInstrumentLinearResponse =
            serde_json::from_str(&load_test_json("http_get_instruments_linear.json")).unwrap();
        let ts = UnixNanos::from(1_700_000_000_000_000_000);
        let instrument = parse_linear_instrument(&parsed.result.list[0], ts, ts).unwrap();
        let first: BybitFundingResponse =
            serde_json::from_str(&load_test_json("http_get_funding_history.json")).unwrap();
        let mut older = first.result.list[1].clone();
        older.funding_rate_timestamp = "1709827200000".to_string();
        older.funding_rate = "0.0002".to_string();

        let mut history = FundingHistory {
            instrument: Some(instrument),
            ..Default::default()
        };

        let cancel = CancellationToken::new();
        let mode = CollectionMode::DataRequest(&cancel);
        let earliest = history
            .collect_page(
                first.result.list.into_iter().map(FundingPageRow::from),
                None,
                "BTCUSDT",
                mode,
            )
            .unwrap();
        let second = history.collect_page(
            std::iter::once(FundingPageRow::from(older)),
            Some(BybitHttpError::JsonError(
                "missing field `symbol`".to_string(),
            )),
            "BTCUSDT",
            mode,
        );
        let (rates, result) = history.finish(second.map(|_| ()), None);
        let settlements: Vec<_> = rates
            .iter()
            .map(|rate| (rate.ts_event.as_u64(), rate.interval))
            .collect();

        assert_eq!(earliest, Some(1_709_856_000_000));
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("missing field `symbol`")
        );
        assert_eq!(
            settlements,
            [
                (1_709_827_200_000_000_000, None),
                (1_709_856_000_000_000_000, None),
                (1_709_884_800_000_000_000, Some(480)),
            ]
        );
    }

    #[rstest]
    fn test_fee_cache_merges_out_of_order_category_and_filtered_responses() {
        let btc = "BTCUSDT";
        let eth = "ETHUSDT";
        let sol = "SOLUSDT";
        let mut rates = MakerRebates::default();
        rates.update(Some("BTCUSDT"), AHashSet::from_iter([btc]), Some(12));
        rates.update(Some("ETHUSDT"), AHashSet::default(), Some(13));
        rates.update(None, AHashSet::from_iter([eth, sol]), Some(10));
        assert_eq!(rates.symbols, AHashSet::from_iter([btc, sol]));

        rates.update(Some("BTCUSDT"), AHashSet::default(), Some(11));
        rates.update(Some("SOLUSDT"), AHashSet::default(), Some(9));
        rates.update(None, AHashSet::default(), Some(8));
        assert_eq!(rates.symbols, AHashSet::from_iter([btc, sol]));

        rates.update(None, AHashSet::from_iter([eth]), Some(14));
        assert_eq!(rates.symbols, AHashSet::from_iter([eth]));
    }

    #[tokio::test]
    async fn test_queued_fee_lookup_uses_scheduling_session() {
        let client = BybitHttpClient::new(
            Some("http://127.0.0.1:1".to_string()),
            1,
            0,
            1,
            1,
            5_000,
            None,
        )
        .unwrap();
        let request = client.initialize_fee_rates(BybitProductType::Linear);
        client.cancel_all_requests();
        client.reset_cancellation_token();

        let error = request.await.unwrap_err();
        assert!(matches!(
            error.downcast_ref(),
            Some(BybitHttpError::Canceled(_))
        ));
        assert!(!client.inner.cancellation_token().is_cancelled());
    }

    #[rstest]
    #[case::submit(true, "/v5/order/create")]
    #[case::amend(false, "/v5/order/amend")]
    #[tokio::test]
    async fn test_http_option_order_revalidates_price_after_quota(
        #[case] create: bool,
        #[case] endpoint: &'static str,
    ) {
        let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel();

        let router = Router::new().route(
            endpoint,
            post(move |Json(payload): Json<serde_json::Value>| async move {
                requests_tx.send(payload).unwrap();
                Json(serde_json::json!({
                    "retCode": 0, "retMsg": "OK", "result": {"orderId": "raw"}, "time": 1,
                }))
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = BybitHttpClient::with_credentials(
            "test-key".to_string(),
            "test-secret".to_string(),
            Some(format!("http://{addr}")),
            5,
            0,
            1,
            1,
            5_000,
            None,
        )
        .unwrap();
        let product = BybitProductType::Option;
        let previous = eth_option_instrument(1.into());
        let instrument_id = previous.id();
        let symbol = previous.raw_symbol();
        client.cache_instrument(previous);
        let price = Some(Price::from("4.79"));
        let account = AccountId::from("BYBIT-001");
        let client_order_id = ClientOrderId::from("http-queued-option");

        tokio::time::pause();
        client
            .inner
            .rate_limiter
            .observe_account(endpoint, Some(product), 1, 0, None);

        let mut request = Box::pin(async {
            if create {
                client
                    .submit_order(
                        account,
                        product,
                        instrument_id,
                        client_order_id,
                        OrderSide::Buy,
                        OrderType::Limit,
                        Quantity::from("0.5"),
                        None,
                        price,
                        None,
                        None,
                        false,
                        false,
                        false,
                        None,
                        None,
                        None,
                        None,
                        None,
                    )
                    .await
            } else {
                client
                    .modify_order(
                        account,
                        product,
                        instrument_id,
                        Some(client_order_id),
                        None,
                        None,
                        price,
                        None,
                    )
                    .await
            }
        });

        assert!(futures_util::poll!(&mut request).is_pending());
        let mut changed = eth_option_definition();
        let steps = changed.price_filter.tick_size_step.as_mut().unwrap();
        steps[0].max = "4".to_string();
        steps[1].min = "4".to_string();
        client.cache_execution_instrument(
            &parse_option_instrument(&changed, 2.into(), 2.into()).unwrap(),
        );
        tokio::time::advance(Duration::from_secs(2)).await;

        let error = request.await.unwrap_err();
        let expected = "Bybit option price 4.79 must be a multiple of tick size 0.1";

        if create {
            assert!(matches!(
                error.downcast_ref::<BybitSubmitOrderError>(),
                Some(BybitSubmitOrderError::NotSent { reason }) if reason == expected
            ));
        } else {
            assert!(matches!(
                error.downcast_ref::<BybitHttpError>(),
                Some(BybitHttpError::ValidationError(reason)) if reason == expected
            ));
        }

        tokio::time::advance(Duration::from_secs(2)).await;
        tokio::time::resume();
        let raw_request = serde_json::json!({
            "category": "option", "symbol": symbol.as_str(), "price": "4.79", "orderLinkId": "raw",
        });
        let response = client
            .inner
            .send_order_request(endpoint, serde_json::to_vec(&raw_request).unwrap(), None)
            .await
            .unwrap();

        assert_eq!(response.result.order_id.unwrap().as_str(), "raw");
        assert_eq!(requests_rx.try_recv().unwrap(), raw_request);
        assert!(requests_rx.try_recv().is_err());
        server.abort();
    }

    #[rstest]
    #[case::ordinary("4.7", 1)]
    #[case::before_coarser_tick("4.79", 2)]
    #[tokio::test]
    async fn test_option_recent_trade_response_has_exact_shared_precision(
        #[case] earlier_price: &str,
        #[case] expected_precision: u8,
    ) {
        let mut old = eth_option_definition();
        old.price_filter.tick_size_step = None;
        old.price_filter.scalar.tick_size = "0.01".to_string();
        let mut current = old.clone();
        current.price_filter.scalar.tick_size = "0.1".to_string();
        let symbol = old.symbol;
        let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel();
        let body = serde_json::json!({
            "retCode": 0, "retMsg": "OK", "time": 4000,
            "result": {
                "category": "option",
                "list": [
                    {"execId": "later", "symbol": symbol.as_str(), "price": "5.1",
                     "size": "0.6", "side": "Sell", "time": "3000", "isBlockTrade": false},
                    {"execId": "earlier", "symbol": symbol.as_str(), "price": earlier_price,
                     "size": "0.5", "side": "Buy", "time": "1000", "isBlockTrade": false},
                ],
            },
        });

        let router = Router::new().route(
            "/v5/market/recent-trade",
            get(
                move |Query(query): Query<HashMap<String, String>>| async move {
                    requests_tx.send(query).unwrap();
                    Json(body)
                },
            ),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());

        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = BybitHttpClient::new(Some(url), 5, 0, 1, 1, 5_000, None).unwrap();
        let previous = parse_option_instrument(&old, 0.into(), 0.into()).unwrap();
        let changed_at = UnixNanos::new(2_000_000_000);
        let current = parse_option_instrument(&current, changed_at, changed_at).unwrap();
        let instrument_id = current.id();
        assert_eq!(previous.price_precision(), 2);
        assert_eq!(current.price_precision(), 1);
        client.cache_instrument(previous);
        client.cache_execution_instrument(&current);

        let trades = client
            .request_trades(BybitProductType::Option, instrument_id, Some(2))
            .await
            .unwrap();
        let query = requests_rx.try_recv().unwrap();
        assert_eq!(query["category"], "option");
        assert_eq!(query["symbol"], symbol.as_str());
        assert_eq!(query["limit"], "2");
        assert_eq!(trades.len(), 2);

        let earlier = &trades[0];
        let later = &trades[1];
        assert_eq!(earlier.trade_id.as_str(), "earlier");
        assert_eq!(later.trade_id.as_str(), "later");
        assert_eq!(earlier.ts_event, UnixNanos::new(1_000_000_000));
        assert_eq!(later.ts_event, UnixNanos::new(3_000_000_000));
        assert_eq!(earlier.ts_init, earlier.ts_event);
        assert_eq!(later.ts_init, later.ts_event);
        assert_eq!(earlier.aggressor_side, AggressorSide::Buy);
        assert_eq!(later.aggressor_side, AggressorSide::Sell);
        assert_eq!(
            earlier.price.as_decimal(),
            Decimal::from_str_exact(earlier_price).unwrap()
        );
        assert_eq!(
            later.price.as_decimal(),
            Decimal::from_str_exact("5.1").unwrap()
        );
        assert_eq!(
            earlier.size.as_decimal(),
            Decimal::from_str_exact("0.5").unwrap()
        );
        assert_eq!(
            later.size.as_decimal(),
            Decimal::from_str_exact("0.6").unwrap()
        );
        assert_eq!(earlier.instrument_id, instrument_id);
        assert_eq!(later.instrument_id, instrument_id);
        assert_eq!(earlier.price.precision, expected_precision);
        assert_eq!(later.price.precision, expected_precision);
        assert_eq!(
            TradeTick::get_metadata(
                &earlier.instrument_id,
                earlier.price.precision,
                earlier.size.precision
            ),
            TradeTick::get_metadata(
                &later.instrument_id,
                later.price.precision,
                later.size.precision
            ),
        );
        server.abort();
    }

    #[tokio::test]
    async fn test_authenticated_client_rejects_redirects() {
        let client = BybitRawHttpClient::build_http_client(3, None, false).unwrap();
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
    fn test_client_creation() {
        let client = BybitHttpClient::new(None, 60, 3, 1000, 10_000, 5_000, None);
        assert!(client.is_ok());

        let client = client.unwrap();
        assert!(client.base_url().contains("bybit.com"));
        assert!(client.credential().is_none());
    }

    #[rstest]
    #[case("MARK")]
    #[case("INDEX")]
    #[tokio::test]
    async fn test_request_bars_rejects_reference_candles(#[case] price_type: &str) {
        let client = BybitHttpClient::new(None, 60, 3, 1000, 10_000, 5_000, None).unwrap();
        let error = client
            .request_bars(
                BybitProductType::Linear,
                BarType::from(
                    format!("BTCUSDT-LINEAR.BYBIT-1-MINUTE-{price_type}-EXTERNAL").as_str(),
                ),
                None,
                None,
                None,
                true,
            )
            .await
            .unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Bybit historical candles do not support {price_type} bars")
        );
    }

    #[rstest]
    #[case::testnet("https://api-testnet.bybit.com", false)]
    #[case::demo("https://api-demo.bybit.com", true)]
    fn test_client_with_credentials(#[case] url: &str, #[case] demo: bool) {
        let client = BybitHttpClient::with_credentials(
            "test_key".to_string(),
            "test_secret".to_string(),
            Some(url.to_string()),
            60,
            3,
            1000,
            10_000,
            5_000,
            None,
        );
        assert!(client.is_ok());

        let client = client.unwrap();
        assert!(client.credential().is_some());
        assert_eq!(client.base_url(), url);
        assert_eq!(client.inner.demo, demo);
    }

    #[rstest]
    fn test_debug_preserves_public_origin_and_redacts_secret_host() {
        let public = BybitRawHttpClient::new(
            Some(
                "http://user:http-secret@127.0.0.1:9/path-secret?token=query-secret#frag-secret"
                    .to_string(),
            ),
            1,
            0,
            1,
            1,
            5_000,
            None,
        )
        .unwrap();
        let secret = BybitRawHttpClient::with_credentials(
            "AbCdEfGh12345678".to_string(),
            "secret-value".to_string(),
            Some("https://AbCdEfGh12345678.example.com/path-secret".to_string()),
            1,
            0,
            1,
            1,
            5_000,
            None,
        )
        .unwrap();

        let public_debug = format!("{public:?}");
        let secret_debug = format!("{secret:?}");

        assert!(public_debug.contains("base_url: \"http://127.0.0.1:9\""));
        assert!(secret_debug.contains("base_url: \"<redacted>\""));
        assert!(!public.redact_url);
        assert!(secret.redact_url);

        let mut partial = BybitRawHttpClient::new(
            Some("https://secret99.example.com/v5".to_string()),
            1,
            0,
            1,
            1,
            5_000,
            None,
        )
        .unwrap();
        partial
            .apply_diagnostic_redaction(Some("secret99"), None)
            .unwrap();
        let partial_debug = format!("{partial:?}");
        assert!(partial_debug.contains("base_url: \"<redacted>\""));
        assert!(!partial_debug.contains("secret99"), "{partial_debug}");
        assert!(partial.redact_url);

        for hidden in [
            "http-secret",
            "path-secret",
            "query-secret",
            "frag-secret",
            "AbCdEfGh12345678",
            "secret-value",
        ] {
            assert!(!public_debug.contains(hidden), "{hidden} in {public_debug}");
            assert!(!secret_debug.contains(hidden), "{hidden} in {secret_debug}");
        }
    }

    #[rstest]
    fn test_debug_redacts_origin_containing_api_secret() {
        let client = BybitRawHttpClient::with_credentials(
            "test-key".to_string(),
            "secret99".to_string(),
            Some("https://secret99.example.com/v5".to_string()),
            1,
            0,
            1,
            1,
            5_000,
            None,
        )
        .unwrap();

        let debug = format!("{client:?}");

        assert!(client.redact_url);
        assert!(debug.contains("base_url: \"<redacted>\""));
        assert!(!debug.contains("secret99"));
    }

    #[tokio::test]
    async fn credential_bearing_url_failure_omits_userinfo_path_query_and_fragment() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                drop(stream);
            }
        });

        let url =
            format!("http://user:http-secret@{addr}/path-secret?token=query-secret#frag-secret");
        let client = BybitHttpClient::new(Some(url), 1, 0, 1, 1, 5_000, None).unwrap();

        let error = client.get_server_time().await.unwrap_err();
        server.abort();

        let rendered = format!("{error} {error:?}");
        assert!(rendered.contains(&format!("http://{addr}")), "{rendered}");

        for hidden in ["http-secret", "path-secret", "query-secret", "frag-secret"] {
            assert!(!rendered.contains(hidden), "{hidden} in {rendered}");
        }
    }

    #[rstest]
    #[case::without_query(None, None, None, None)]
    #[case::symbol(
        Some(BybitProductType::Linear),
        Some("BTCUSDT"),
        None,
        Some("category=linear&symbol=BTCUSDT")
    )]
    #[case::limit(
        Some(BybitProductType::Spot),
        None,
        Some(50),
        Some("category=spot&limit=50")
    )]
    #[case::ordered(
        Some(BybitProductType::Spot),
        Some("BTCUSDT"),
        Some(50),
        Some("category=spot&symbol=BTCUSDT&limit=50")
    )]
    #[tokio::test]
    async fn get_request_signs_the_query_sent_on_the_wire(
        #[case] category: Option<BybitProductType>,
        #[case] symbol: Option<&str>,
        #[case] limit: Option<u32>,
        #[case] expected_query: Option<&str>,
    ) {
        const RECV_WINDOW_MS: u64 = 5_000;

        let (requests_tx, mut requests_rx) = tokio::sync::mpsc::unbounded_channel();
        let response: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/http_get_orders_realtime.json"
        ))
        .unwrap();

        let router = Router::new().route(
            BYBIT_ORDER_REALTIME,
            get(move |uri: Uri, headers: HeaderMap| async move {
                requests_tx.send((uri, headers)).unwrap();
                Json(response)
            }),
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = BybitRawHttpClient::with_credentials(
            "test-key".to_string(),
            "test-secret".to_string(),
            Some(format!("http://{addr}")),
            2,
            0,
            1,
            1,
            RECV_WINDOW_MS,
            None,
        )
        .unwrap();

        if let Some(category) = category {
            for _ in 0..2 {
                client
                    .get_open_orders(
                        category,
                        symbol.map(str::to_owned),
                        None,
                        None,
                        None,
                        None,
                        None,
                        None,
                        limit,
                        None,
                    )
                    .await
                    .unwrap();
            }
        } else {
            for params in [None, Some(&())] {
                let _: BybitOpenOrdersResponse = client
                    .send_request(Method::GET, BYBIT_ORDER_REALTIME, params, None, true)
                    .await
                    .unwrap();
            }
        }

        server.abort();
        let requests = std::iter::from_fn(|| requests_rx.try_recv().ok()).collect::<Vec<_>>();

        assert_eq!(requests.len(), 2);

        for (uri, headers) in requests {
            assert_eq!(uri.path(), BYBIT_ORDER_REALTIME);
            assert_eq!(uri.query(), expected_query);
            assert_eq!(headers["x-bapi-api-key"], "test-key");
            assert_eq!(headers["x-bapi-recv-window"], RECV_WINDOW_MS.to_string());
            let timestamp = headers["x-bapi-timestamp"].to_str().unwrap();
            let expected_signature = client.credential().unwrap().sign_with_payload(
                timestamp,
                RECV_WINDOW_MS,
                expected_query,
            );
            assert_eq!(headers["x-bapi-sign"], expected_signature);
        }
    }

    #[rstest]
    #[case(403, "Access too frequent", true)]
    #[case(403, "Forbidden", false)]
    #[case(429, "Access too frequent", false)]
    fn test_rate_limit_403_detection(
        #[case] status: u16,
        #[case] body: &str,
        #[case] expected: bool,
    ) {
        assert_eq!(
            BybitRawHttpClient::is_rate_limit_403(status, body),
            expected
        );
    }

    #[rstest]
    fn test_cursor_walk_stops_on_absent_or_empty_cursor() {
        let mut walk = CursorWalk::default();

        assert_eq!(walk.advance("/endpoint", None).unwrap(), None);
        assert_eq!(
            walk.advance("/endpoint", Some(String::new())).unwrap(),
            None
        );
        assert!(walk.followed.is_empty());
    }

    #[rstest]
    fn test_cursor_walk_follows_advancing_cursors() {
        let mut walk = CursorWalk::default();

        for page in ["page-2", "page-3", "page-4"] {
            assert_eq!(
                walk.advance("/endpoint", Some(page.to_string())).unwrap(),
                Some(page.to_string())
            );
        }
    }

    #[rstest]
    fn test_cursor_walk_rejects_a_cursor_that_does_not_advance() {
        let mut walk = CursorWalk::default();
        walk.advance("/endpoint", Some("page-2".to_string()))
            .unwrap();

        let error = walk
            .advance("/endpoint", Some("page-2".to_string()))
            .expect_err("a cursor that addresses the page it came with has no next page");

        assert_eq!(
            error.to_string(),
            r#"/endpoint pagination cursor did not advance from "page-2""#
        );
    }

    #[rstest]
    #[case::two_cycle(vec!["page-2", "page-3"], "page-2")]
    #[case::long_cycle(vec!["page-2", "page-3", "page-4", "page-5"], "page-3")]
    fn test_cursor_walk_rejects_a_cursor_already_followed(
        #[case] followed: Vec<&str>,
        #[case] repeated: &str,
    ) {
        let mut walk = CursorWalk::default();
        for cursor in followed {
            walk.advance("/endpoint", Some(cursor.to_string())).unwrap();
        }

        let error = walk
            .advance("/endpoint", Some(repeated.to_string()))
            .expect_err("a cursor already followed has no further page to offer");

        assert_eq!(
            error.to_string(),
            format!(r#"/endpoint pagination repeated cursor "{repeated}""#)
        );
    }
}
