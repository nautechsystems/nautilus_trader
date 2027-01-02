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

//! Data structures for Deribit WebSocket JSON-RPC messages.
//!
//! Types with decimal fields or book levels borrow their JSON tokens, so they deserialize only from
//! borrowed input such as `serde_json::from_str` or `serde_json::from_slice`.

use std::{borrow::Cow, fmt::Debug};

use nautilus_core::{
    serialization::{
        decimal, deserialize_decimal_token_borrowed, deserialize_optional_decimal_token_borrowed,
    },
    string::secret::{REDACTED, SecretString},
};
use nautilus_model::{
    data::{
        Data, FundingRateUpdate, InstrumentStatus, OrderBookDeltas, greeks::OptionGreekValues,
        option_chain::OptionGreeks,
    },
    enums::MarketStatusAction,
    events::{
        AccountState, OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled,
        OrderExpired, OrderFilled, OrderModifyDenied, OrderModifyRejected, OrderRejected,
        OrderUpdated,
    },
    instruments::InstrumentAny,
    reports::{FillReport, OrderStatusReport},
};
use rust_decimal::{Decimal, prelude::ToPrimitive};
use serde::{Deserialize, Deserializer, Serialize, de};
use serde_json::value::RawValue;
use ustr::Ustr;
use zeroize::{Zeroize, ZeroizeOnDrop};

use super::enums::{DeribitBookAction, DeribitBookMsgType, DeribitHeartbeatType};
pub use crate::common::{
    enums::DeribitInstrumentState,
    rpc::{DeribitJsonRpcError, DeribitJsonRpcRequest, DeribitJsonRpcResponse},
};
use crate::{
    common::{models::DeribitTradeLeg, serialization::deserialize_decimal_token_or_zero_borrowed},
    websocket::error::DeribitWsError,
};

/// JSON-RPC subscription notification from Deribit.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitSubscriptionNotification<T> {
    /// JSON-RPC version.
    pub jsonrpc: String,
    /// Method name (always "subscription").
    pub method: String,
    /// Subscription parameters containing channel and data.
    pub params: DeribitSubscriptionParams<T>,
}

/// Subscription notification parameters.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitSubscriptionParams<T> {
    /// Channel name (e.g., "trades.BTC-PERPETUAL.raw").
    pub channel: String,
    /// Channel-specific data.
    pub data: T,
}

/// Authentication request parameters for `client_signature` grant.
#[derive(Clone, Debug, Serialize, Zeroize)]
pub struct DeribitAuthParams {
    /// Grant type (`client_signature` for HMAC auth).
    pub grant_type: String,
    /// Client ID (API key).
    pub client_id: SecretString,
    /// Unix timestamp in milliseconds.
    pub timestamp: u64,
    /// HMAC-SHA256 signature.
    pub signature: SecretString,
    /// Random nonce.
    pub nonce: String,
    /// Data string (empty for WebSocket auth).
    pub data: SecretString,
    /// Optional scope for session-based authentication.
    /// Use "session:name" for persistent session auth (allows skipping `access_token` in private requests).
    /// Use "connection" (default) for per-connection auth (requires `access_token` in each private request).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
}

/// Token refresh request parameters.
#[derive(Clone, Debug, Serialize, Zeroize)]
pub struct DeribitRefreshTokenParams {
    /// Grant type (always `"refresh_token"`).
    pub grant_type: String,
    /// The refresh token obtained from authentication.
    pub refresh_token: SecretString,
}

/// Authentication response result.
#[derive(Clone, Debug, Deserialize, Zeroize, ZeroizeOnDrop)]
pub struct DeribitAuthResult {
    /// Access token.
    pub access_token: SecretString,
    /// Token expiration time in seconds.
    pub expires_in: u64,
    /// Refresh token.
    pub refresh_token: SecretString,
    /// Granted scope.
    pub scope: String,
    /// Token type (bearer).
    pub token_type: String,
    /// Enabled features.
    #[serde(default)]
    pub enabled_features: Vec<String>,
}

/// Subscription request parameters.
#[derive(Clone, Debug, Serialize)]
pub struct DeribitSubscribeParams {
    /// List of channels to subscribe to.
    pub channels: Vec<String>,
}

/// Subscription response result.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitSubscribeResult(pub Vec<String>);

/// Heartbeat enable request parameters.
#[derive(Clone, Debug, Serialize)]
pub struct DeribitHeartbeatParams {
    /// Heartbeat interval in seconds (minimum 10).
    pub interval: u64,
}

/// Heartbeat notification data.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitHeartbeatData {
    /// Heartbeat type.
    #[serde(rename = "type")]
    pub heartbeat_type: DeribitHeartbeatType,
}

/// Trade data from trades.{instrument}.raw channel.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitTradeMsg {
    /// Trade ID.
    pub trade_id: String,
    /// Instrument name.
    pub instrument_name: Ustr,
    /// Trade price.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub price: Decimal,
    /// Trade amount (contracts).
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub amount: Decimal,
    /// Trade direction ("buy" or "sell").
    pub direction: String,
    /// Trade timestamp in milliseconds.
    pub timestamp: u64,
    /// Trade sequence number.
    pub trade_seq: u64,
    /// Tick direction (0-3).
    pub tick_direction: i8,
    /// Index price at trade time.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub index_price: Decimal,
    /// Mark price at trade time.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub mark_price: Decimal,
    /// IV (for options).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub iv: Option<Decimal>,
    /// Liquidation indicator.
    pub liquidation: Option<String>,
    /// Combo trade ID (if part of combo).
    pub combo_trade_id: Option<String>,
    /// Block trade ID.
    pub block_trade_id: Option<String>,
    /// Block RFQ ID (if the trade originated from a Block RFQ).
    #[serde(default)]
    pub block_rfq_id: Option<i64>,
    /// Combo ID.
    pub combo_id: Option<String>,
    /// Per-leg trades when this is the parent combo trade.
    #[serde(default)]
    pub legs: Option<Vec<DeribitTradeLeg>>,
}

/// Order book data from book.{instrument}.{interval} or book.{instrument}.{group}.{depth}.{interval} channels.
///
/// Note: The grouped book channel (`book.{instrument}.{group}.{depth}.{interval}`) does not include
/// a `type` field since it always sends complete snapshots. We default to `Snapshot` when not present.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitBookMsg<'a> {
    /// Message type (snapshot or change). Defaults to Snapshot for grouped channels.
    #[serde(rename = "type", default = "default_book_msg_type")]
    pub msg_type: DeribitBookMsgType,
    /// Instrument name.
    pub instrument_name: Ustr,
    /// Timestamp in milliseconds.
    pub timestamp: u64,
    /// Change ID for sequence tracking.
    pub change_id: u64,
    /// Previous change ID (for delta validation).
    pub prev_change_id: Option<u64>,
    /// Bid levels: [action, price, amount] where action is "new" for snapshot, "new"/"change"/"delete" for change.
    #[serde(borrow)]
    pub bids: Vec<Vec<&'a RawValue>>,
    /// Ask levels: [action, price, amount] where action is "new" for snapshot, "new"/"change"/"delete" for change.
    #[serde(borrow)]
    pub asks: Vec<Vec<&'a RawValue>>,
}

/// Default book message type for grouped channels (always snapshot).
fn default_book_msg_type() -> DeribitBookMsgType {
    DeribitBookMsgType::Snapshot
}

/// Parsed order book level.
#[derive(Clone, Debug)]
pub struct DeribitBookLevel {
    /// Price level.
    pub price: Decimal,
    /// Amount at this level.
    pub amount: Decimal,
    /// Action for delta updates.
    pub action: Option<DeribitBookAction>,
}

/// Ticker data from ticker.{instrument}.raw channel.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitTickerMsg {
    /// Instrument name.
    pub instrument_name: Ustr,
    /// Timestamp in milliseconds.
    pub timestamp: u64,
    /// Best bid price.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub best_bid_price: Option<Decimal>,
    /// Best bid amount.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub best_bid_amount: Option<Decimal>,
    /// Best ask price.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub best_ask_price: Option<Decimal>,
    /// Best ask amount.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub best_ask_amount: Option<Decimal>,
    /// Last trade price.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub last_price: Option<Decimal>,
    /// Mark price.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub mark_price: Decimal,
    /// Index price.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub index_price: Decimal,
    /// Open interest.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub open_interest: Decimal,
    /// Current funding rate (perpetuals).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub current_funding: Option<Decimal>,
    /// Funding 8h rate (perpetuals).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub funding_8h: Option<Decimal>,
    /// Settlement price (expired instruments).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub settlement_price: Option<Decimal>,
    /// 24h volume.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub volume: Option<Decimal>,
    /// 24h volume in USD.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub volume_usd: Option<Decimal>,
    /// 24h high.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub high: Option<Decimal>,
    /// 24h low.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub low: Option<Decimal>,
    /// 24h price change.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub price_change: Option<Decimal>,
    /// State of the instrument.
    pub state: String,
    // Options-specific fields
    /// Greeks (options).
    pub greeks: Option<DeribitGreeks>,
    /// Mark implied volatility (options).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub mark_iv: Option<Decimal>,
    /// Bid implied volatility (options).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub bid_iv: Option<Decimal>,
    /// Ask implied volatility (options).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub ask_iv: Option<Decimal>,
    /// Underlying price (options).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub underlying_price: Option<Decimal>,
    /// Underlying index (options).
    pub underlying_index: Option<String>,
}

/// Greeks for options.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitGreeks {
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub delta: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub gamma: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub vega: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub theta: Decimal,
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub rho: Decimal,
}

impl DeribitGreeks {
    /// Converts Deribit Greeks (Decimal) to Nautilus `OptionGreekValues` (f64).
    pub fn to_greek_values(&self) -> OptionGreekValues {
        OptionGreekValues {
            delta: self.delta.to_f64().unwrap_or(0.0),
            gamma: self.gamma.to_f64().unwrap_or(0.0),
            vega: self.vega.to_f64().unwrap_or(0.0),
            theta: self.theta.to_f64().unwrap_or(0.0),
            rho: self.rho.to_f64().unwrap_or(0.0),
        }
    }
}

/// Quote data from quote.{instrument} channel.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitQuoteMsg {
    /// Instrument name.
    pub instrument_name: Ustr,
    /// Timestamp in milliseconds.
    pub timestamp: u64,
    /// Best bid price.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub best_bid_price: Decimal,
    /// Best bid amount.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub best_bid_amount: Decimal,
    /// Best ask price.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub best_ask_price: Decimal,
    /// Best ask amount.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub best_ask_amount: Decimal,
}

/// Instrument state notification from `instrument.state.{kind}.{currency}` channel.
///
/// Notifications are sent when an instrument's lifecycle state changes.
/// Example: `{"instrument_name":"BTC-22MAR19","state":"created","timestamp":1553080940000}`
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitInstrumentStateMsg {
    /// Name of the instrument.
    pub instrument_name: Ustr,
    /// Current state of the instrument.
    pub state: DeribitInstrumentState,
    /// Timestamp of the state change in milliseconds.
    pub timestamp: u64,
}

#[derive(Debug, Deserialize)]
pub(super) struct DeribitInstrumentLifecycleMsg {
    pub(super) instrument_name: Ustr,
    pub(super) state: DeribitInstrumentLifecycleState,
    pub(super) timestamp: i64,
}

#[derive(Debug, strum::Display, Deserialize)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub(super) enum DeribitInstrumentLifecycleState {
    Open,
    Settlement,
    Delivered,
    Inactive,
    Locked,
    Halted,
    Archivized,
    Created,
    Started,
    Settled,
    Closed,
    Terminated,
    #[serde(other)]
    Unknown,
}

impl TryFrom<DeribitInstrumentLifecycleState> for MarketStatusAction {
    type Error = DeribitInstrumentLifecycleState;

    fn try_from(state: DeribitInstrumentLifecycleState) -> Result<Self, Self::Error> {
        Ok(match state {
            DeribitInstrumentLifecycleState::Open => Self::Trading,
            DeribitInstrumentLifecycleState::Settlement => Self::Pause,
            DeribitInstrumentLifecycleState::Delivered => Self::Close,
            DeribitInstrumentLifecycleState::Inactive => Self::Suspend,
            DeribitInstrumentLifecycleState::Locked | DeribitInstrumentLifecycleState::Halted => {
                Self::Halt
            }
            DeribitInstrumentLifecycleState::Archivized => Self::NotAvailableForTrading,
            DeribitInstrumentLifecycleState::Created => DeribitInstrumentState::Created.into(),
            DeribitInstrumentLifecycleState::Started => DeribitInstrumentState::Started.into(),
            DeribitInstrumentLifecycleState::Settled => DeribitInstrumentState::Settled.into(),
            DeribitInstrumentLifecycleState::Closed => DeribitInstrumentState::Closed.into(),
            DeribitInstrumentLifecycleState::Terminated => {
                DeribitInstrumentState::Terminated.into()
            }
            DeribitInstrumentLifecycleState::Unknown => return Err(state),
        })
    }
}

/// Deribit perpetual interest rate message.
///
/// Sent via the `perpetual.{instrument_name}.{interval}` channel.
/// Only available for perpetual instruments.
/// Example: `{"index_price":7872.88,"interest":0.004999511380756577,"timestamp":1571386349530}`
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitPerpetualMsg {
    /// Current index price.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub index_price: Decimal,
    /// Current interest rate (funding rate).
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub interest: Decimal,
    /// Timestamp in milliseconds since Unix epoch.
    pub timestamp: u64,
}

/// Volatility index data from the `deribit_volatility_index.{index_name}` channel.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitVolatilityIndexMsg {
    /// Timestamp in milliseconds since Unix epoch.
    pub timestamp: u64,
    /// Current volatility index value.
    pub volatility: f64,
    /// Index identifier (for example `"btc_usd"`).
    pub index_name: String,
}

/// Chart/OHLC bar data from chart.trades.{instrument}.{resolution} channel.
///
/// Sent via the `chart.trades.{instrument_name}.{resolution}` channel.
/// Status of a chart/candle bar from Deribit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DeribitChartStatus {
    /// Bar is closed/confirmed.
    #[default]
    Ok,
    /// Bar is still in progress (imputed/partial data).
    Imputed,
}

/// Example: `{"tick":1767199200000,"open":87699.5,"high":87699.5,"low":87699.5,"close":87699.5,"volume":1.1403e-4,"cost":10.0,"status":"ok"}`
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitChartMsg {
    /// Bar timestamp in milliseconds since Unix epoch.
    pub tick: u64,
    /// Opening price.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub open: Decimal,
    /// Highest price.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub high: Decimal,
    /// Lowest price.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub low: Decimal,
    /// Closing price.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub close: Decimal,
    /// Volume in base currency.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub volume: Decimal,
    /// Volume in USD.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub cost: Decimal,
    /// Bar status: `Ok` for closed bar, `Imputed` for in-progress bar.
    #[serde(default)]
    pub status: DeribitChartStatus,
}

/// Order parameters for private/buy and private/sell requests.
///
/// Decimal fields serialize as exact JSON numbers. Without `serde_json/arbitrary_precision`,
/// serialization fails when the JSON number would change the decimal value.
#[derive(Clone, Debug, Serialize)]
pub struct DeribitOrderParams {
    /// Instrument name (e.g., "BTC-PERPETUAL").
    pub instrument_name: String,
    /// Order amount in contracts.
    #[serde(serialize_with = "decimal::serialize")]
    pub amount: Decimal,
    /// Order type: `"limit"`, `"market"`, `"stop_limit"`, `"stop_market"`, `"take_limit"`, `"take_market"`.
    #[serde(rename = "type")]
    pub order_type: String,
    /// User-defined label (client order ID), max 64 chars alphanumeric.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// Limit price (required for limit orders).
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "decimal::serialize_optional"
    )]
    pub price: Option<Decimal>,
    /// Time in force: `"good_til_cancelled"`, `"good_til_day"`, `"fill_or_kill"`, `"immediate_or_cancel"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<String>,
    /// Post-only flag. If true and order would take liquidity, price is adjusted
    /// to be just below the spread (unless `reject_post_only` is true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_only: Option<bool>,
    /// If true with `post_only`, order is rejected instead of price being adjusted.
    /// Only valid when `post_only` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reject_post_only: Option<bool>,
    /// Reduce-only flag (only reduces position).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    /// Trigger price for stop/take orders.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "decimal::serialize_optional"
    )]
    pub trigger_price: Option<Decimal>,
    /// Trigger type: `"last_price"`, `"index_price"`, `"mark_price"`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger: Option<String>,
    /// Maximum display quantity for iceberg orders.
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "decimal::serialize_optional"
    )]
    pub max_show: Option<Decimal>,
    /// GTD expiration timestamp in milliseconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub valid_until: Option<u64>,
}

/// Cancel order parameters for private/cancel request.
#[derive(Clone, Debug, Serialize)]
pub struct DeribitCancelParams {
    /// Venue order ID to cancel.
    pub order_id: String,
}

/// Cancel all orders parameters for `private/cancel_all_by_instrument` request.
#[derive(Clone, Debug, Serialize)]
pub struct DeribitCancelAllByInstrumentParams {
    /// Instrument name.
    pub instrument_name: String,
    /// Optional order type filter.
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub order_type: Option<String>,
}

/// Edit order parameters for private/edit request.
///
/// Decimal fields serialize as exact JSON numbers. Without `serde_json/arbitrary_precision`,
/// serialization fails when the JSON number would change the decimal value.
#[derive(Clone, Debug, Serialize)]
pub struct DeribitEditParams {
    /// Venue order ID to modify.
    pub order_id: String,
    /// New amount.
    #[serde(serialize_with = "decimal::serialize")]
    pub amount: Decimal,
    /// New price (for limit orders).
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "decimal::serialize_optional"
    )]
    pub price: Option<Decimal>,
    /// New trigger price (for stop orders).
    #[serde(
        skip_serializing_if = "Option::is_none",
        serialize_with = "decimal::serialize_optional"
    )]
    pub trigger_price: Option<Decimal>,
    /// Post-only flag. If true and order would take liquidity, price is adjusted
    /// to be just below the spread (unless `reject_post_only` is true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_only: Option<bool>,
    /// If true with `post_only`, order is rejected instead of price being adjusted.
    /// Only valid when `post_only` is true.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reject_post_only: Option<bool>,
    /// Reduce-only flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
}

/// Get order state parameters for `private/get_order_state` request.
#[derive(Clone, Debug, Serialize)]
pub struct DeribitGetOrderStateParams {
    /// Venue order ID.
    pub order_id: String,
}

// Deribit returns the literal string `"market_price"` for the price of trigger
// market orders (`stop_market`, `take_market`) since they have no limit price.
// Such values are mapped to `None`; other inputs delegate to the optional exact
// decimal reader.
fn deserialize_optional_decimal_or_market<'de, D>(
    deserializer: D,
) -> Result<Option<Decimal>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<&'de RawValue>::deserialize(deserializer)? {
        Some(raw) if raw.get() == "\"market_price\"" => Ok(None),
        Some(raw) => deserialize_optional_decimal_token_borrowed(raw)
            .map_err(|_| de::Error::custom("expected a decimal or market_price")),
        None => Ok(None),
    }
}

/// Order response from buy/sell/edit operations.
///
/// Contains the order details and any trades that resulted from the order.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitOrderResponse {
    /// The order details.
    pub order: DeribitOrderMsg,
    /// Any trades executed as part of this order.
    #[serde(default)]
    pub trades: Vec<DeribitUserTradeMsg>,
}

// Keeps the trades raw, so that an unreadable trade does not hide the order result
#[derive(Debug, Deserialize)]
pub(super) struct DeribitSubmitReply<'a> {
    pub order: DeribitOrderMsg,
    #[serde(borrow)]
    pub trades: Option<&'a RawValue>,
}

/// Order message structure from Deribit.
///
/// Received from order responses and user.orders subscription.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitOrderMsg {
    /// Unique order ID assigned by Deribit.
    pub order_id: String,
    /// User-defined label (client order ID).
    pub label: Option<String>,
    /// Instrument name.
    pub instrument_name: Ustr,
    /// Order direction: "buy" or "sell".
    pub direction: String,
    /// Order type: `"limit"`, `"market"`, `"stop_limit"`, `"stop_market"`, `"take_limit"`, `"take_market"`.
    pub order_type: String,
    /// Order state: "open", "filled", "rejected", "cancelled", "untriggered".
    pub order_state: String,
    /// Whether this update reflects an order replacement or amendment.
    #[serde(default)]
    pub replaced: bool,
    /// Limit price (None for market orders, or when Deribit returns the
    /// literal `"market_price"` for trigger market orders).
    #[serde(default, deserialize_with = "deserialize_optional_decimal_or_market")]
    pub price: Option<Decimal>,
    /// Original order amount in contracts.
    #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
    pub amount: Decimal,
    /// Amount filled so far. Deribit omits this field for untriggered trigger
    /// orders (e.g. `stop_market`, `stop_limit`); treat the missing case as zero.
    #[serde(
        default,
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub filled_amount: Decimal,
    /// Average fill price.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub average_price: Option<Decimal>,
    /// Order creation timestamp in milliseconds.
    pub creation_timestamp: u64,
    /// Last update timestamp in milliseconds.
    pub last_update_timestamp: u64,
    /// Time in force setting.
    pub time_in_force: String,
    /// Commission paid in base currency.
    #[serde(
        default,
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub commission: Decimal,
    /// Post-only flag.
    #[serde(default)]
    pub post_only: bool,
    /// Reduce-only flag.
    #[serde(default)]
    pub reduce_only: bool,
    /// Trigger price for stop/take orders.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub trigger_price: Option<Decimal>,
    /// Trigger type: `"last_price"`, `"index_price"`, `"mark_price"`.
    pub trigger: Option<String>,
    /// Max show quantity for iceberg orders.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub max_show: Option<Decimal>,
    /// API request flag.
    #[serde(default)]
    pub api: bool,
    /// Reject reason if order was rejected.
    pub reject_reason: Option<String>,
    /// Cancel reason if order was cancelled.
    pub cancel_reason: Option<String>,
}

/// User trade message from Deribit.
///
/// Received from order responses and user.trades subscription.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitUserTradeMsg {
    /// Unique trade ID.
    pub trade_id: String,
    /// Associated order ID.
    pub order_id: String,
    /// Instrument name.
    pub instrument_name: Ustr,
    /// Trade direction: "buy" or "sell".
    pub direction: String,
    /// Execution price.
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub price: Decimal,
    /// Trade amount in contracts.
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub amount: Decimal,
    /// Fee amount.
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub fee: Decimal,
    /// Fee currency.
    pub fee_currency: String,
    /// Trade timestamp in milliseconds.
    pub timestamp: u64,
    /// Trade sequence number.
    pub trade_seq: u64,
    /// Liquidity: "M" (maker) or "T" (taker).
    pub liquidity: String,
    /// Order type.
    pub order_type: String,
    /// Index price at trade time.
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub index_price: Decimal,
    /// Mark price at trade time.
    #[serde(
        serialize_with = "decimal::serialize",
        deserialize_with = "deserialize_decimal_token_or_zero_borrowed"
    )]
    pub mark_price: Decimal,
    /// Tick direction (0-3).
    pub tick_direction: i8,
    /// Order state after this trade.
    pub state: String,
    /// User-defined label (client order ID).
    pub label: Option<String>,
    /// Reduce-only flag.
    #[serde(default)]
    pub reduce_only: bool,
    /// Post-only flag.
    #[serde(default)]
    pub post_only: bool,
    /// Liquidation indicator for trades caused by liquidation.
    #[serde(default)]
    pub liquidation: Option<String>,
    /// Profit/loss for this trade.
    #[serde(
        default,
        serialize_with = "decimal::serialize_optional",
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub profit_loss: Option<Decimal>,
}

macro_rules! deribit_user_trade_decoder {
    ($visibility:vis $name:ident, $deserialize_economics:literal) => {
        #[derive(Debug, Deserialize)]
        #[serde(remote = "DeribitUserTradeMsg")]
        $visibility struct $name {
            trade_id: String,
            order_id: String,
            instrument_name: Ustr,
            direction: String,
            #[serde(deserialize_with = $deserialize_economics)]
            price: Decimal,
            #[serde(deserialize_with = $deserialize_economics)]
            amount: Decimal,
            #[serde(deserialize_with = $deserialize_economics)]
            fee: Decimal,
            fee_currency: String,
            timestamp: u64,
            trade_seq: u64,
            #[serde(default)]
            liquidity: String,
            #[serde(default)]
            order_type: String,
            #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
            index_price: Decimal,
            #[serde(deserialize_with = "deserialize_decimal_token_or_zero_borrowed")]
            mark_price: Decimal,
            tick_direction: i8,
            state: String,
            label: Option<String>,
            #[serde(default)]
            reduce_only: bool,
            #[serde(default)]
            post_only: bool,
            liquidation: Option<String>,
            #[serde(
                default,
                deserialize_with = "deserialize_optional_decimal_token_borrowed"
            )]
            profit_loss: Option<Decimal>,
        }
    };
}

deribit_user_trade_decoder!(
    pub(super) DeribitUserTradeNotification,
    "deserialize_decimal_token_borrowed"
);
deribit_user_trade_decoder!(pub(crate) DeribitUserTradeHistory, "decimal::deserialize_json");

/// Portfolio/margin message from user.portfolio subscription.
#[derive(Clone, Debug, Deserialize)]
pub struct DeribitPortfolioMsg {
    /// Currency code (e.g., "BTC", "ETH", "USDC", "USDT").
    pub currency: String,
    /// Account equity in this currency. Supplies `AccountBalance.total` in cross-collateral mode.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub equity: Decimal,
    /// Cash balance in this currency, excluding open futures PnL and options mark value.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub balance: Decimal,
    /// Funds available for trading. Supplies `AccountBalance.free` in segregated mode.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub available_funds: Decimal,
    /// Margin balance. Supplies `AccountBalance.total` in segregated mode.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub margin_balance: Decimal,
    /// Initial margin requirement. Maps to MarginBalance.initial.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub initial_margin: Decimal,
    /// Maintenance margin requirement. Maps to MarginBalance.maintenance.
    #[serde(deserialize_with = "deserialize_decimal_token_borrowed")]
    pub maintenance_margin: Decimal,
    /// Margin model (e.g., `"segregated_sm"`, `"cross_sm"`, `"cross_pm"`)
    #[serde(default)]
    pub margin_model: Option<String>,
    /// Whether cross-collateral is enabled for this currency
    #[serde(default)]
    pub cross_collateral_enabled: Option<bool>,
    /// Withdrawable funds. Supplies `AccountBalance.free` in cross-collateral mode.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_token_borrowed"
    )]
    pub available_withdrawal_funds: Option<Decimal>,
}

/// Raw Deribit WebSocket message variants.
///
/// Response results and notification data keep their raw JSON text so typed decoding reads
/// exact numeric tokens.
#[derive(Clone)]
pub enum DeribitWsMessage {
    /// JSON-RPC response to a request.
    Response(DeribitJsonRpcResponse<Box<RawValue>>),
    /// Subscription notification (trade, book, ticker data).
    Notification(DeribitSubscriptionNotification<Box<RawValue>>),
    /// Heartbeat message.
    Heartbeat(DeribitHeartbeatData),
    /// JSON-RPC error.
    Error(DeribitJsonRpcError),
    /// Reconnection event (internal).
    Reconnected,
}

impl Debug for DeribitWsMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Response(response)
                if response.result.as_ref().is_some_and(|result| {
                    serde_json::from_str::<DeribitAuthTokenKeys>(result.get()).is_ok_and(|keys| {
                        keys.access_token.is_some() || keys.refresh_token.is_some()
                    })
                }) =>
            {
                f.debug_tuple("Response").field(&REDACTED).finish()
            }
            Self::Response(response) => f.debug_tuple("Response").field(response).finish(),
            Self::Notification(notification) => {
                f.debug_tuple("Notification").field(notification).finish()
            }
            Self::Heartbeat(heartbeat) => f.debug_tuple("Heartbeat").field(heartbeat).finish(),
            Self::Error(error) => f.debug_tuple("Error").field(error).finish(),
            Self::Reconnected => f.write_str("Reconnected"),
        }
    }
}

/// Deribit WebSocket error for external consumers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct DeribitWebSocketError {
    /// Error code from Deribit.
    pub code: i64,
    /// Error message.
    pub message: String,
    /// Timestamp when error occurred.
    pub timestamp: u64,
}

impl From<DeribitJsonRpcError> for DeribitWebSocketError {
    fn from(err: DeribitJsonRpcError) -> Self {
        Self {
            code: err.code,
            message: err.message,
            timestamp: 0,
        }
    }
}

/// Normalized Nautilus domain message after parsing.
#[derive(Clone, Debug)]
pub enum NautilusWsMessage {
    /// Market data (trades, bars, quotes).
    Data(Vec<Data>),
    /// Order book deltas.
    Deltas(OrderBookDeltas),
    /// Instrument definition update.
    Instrument(Box<InstrumentAny>),
    /// Funding rate updates (for perpetual instruments).
    FundingRates(Vec<FundingRateUpdate>),
    /// Exchange-provided option Greeks from ticker data.
    OptionGreeks(OptionGreeks),
    /// Order status reports (for reconciliation, not real-time events).
    OrderStatusReports(Vec<OrderStatusReport>),
    /// Fill reports from user.trades subscription or order responses.
    FillReports(Vec<FillReport>),
    /// Fill for an order tracked by this execution client.
    OrderFilled(OrderFilled),
    /// Order accepted by venue.
    OrderAccepted(OrderAccepted),
    /// Order canceled by venue or user.
    OrderCanceled(OrderCanceled),
    /// Order expired.
    OrderExpired(OrderExpired),
    /// Order rejected by venue.
    OrderRejected(OrderRejected),
    /// A cancel command fails before transmission.
    OrderCancelDenied(OrderCancelDenied),
    /// Cancel request rejected by venue.
    OrderCancelRejected(OrderCancelRejected),
    /// A modify command fails before transmission.
    OrderModifyDenied(OrderModifyDenied),
    /// Modify request rejected by venue.
    OrderModifyRejected(OrderModifyRejected),
    /// Order updated (price/quantity amended).
    OrderUpdated(OrderUpdated),
    /// Account state update from user.portfolio subscription.
    AccountState(AccountState),
    /// Instrument status change.
    InstrumentStatus(InstrumentStatus),
    /// Error from venue.
    Error(DeribitWsError),
    /// Unhandled/raw message for debugging.
    Raw(Box<RawValue>),
    /// Reconnection completed.
    Reconnected,
    /// Authentication succeeded with tokens.
    Authenticated(Box<DeribitAuthResult>),
    /// Authentication failed with reason.
    AuthenticationFailed(String),
}

/// Parses a raw JSON message into a `DeribitWsMessage`.
///
/// # Errors
///
/// Returns an error if JSON parsing fails or the message format is unrecognized.
pub fn parse_raw_message(text: &str) -> Result<DeribitWsMessage, DeribitWsError> {
    let header: DeribitWsHeader =
        serde_json::from_str(text).map_err(|e| DeribitWsError::Json(e.to_string()))?;

    match header.method.as_deref() {
        Some("subscription") => {
            let notification: DeribitSubscriptionNotification<Box<RawValue>> =
                serde_json::from_str(text).map_err(|e| DeribitWsError::Json(e.to_string()))?;
            return Ok(DeribitWsMessage::Notification(notification));
        }
        Some("heartbeat") => {
            let heartbeat: DeribitHeartbeatNotification =
                serde_json::from_str(text).map_err(|e| DeribitWsError::Json(e.to_string()))?;

            if let Some(params) = heartbeat.params {
                return Ok(DeribitWsMessage::Heartbeat(params));
            }
        }
        _ => {}
    }

    // Both success and error responses are returned as Response so the handler can
    // correlate them with pending requests by ID, clean up pending_requests, and emit
    // rejection events. Messages without an ID also parse as responses.
    let response: DeribitJsonRpcResponse<Box<RawValue>> =
        serde_json::from_str(text).map_err(|e| DeribitWsError::Json(e.to_string()))?;
    Ok(DeribitWsMessage::Response(response))
}

#[derive(Deserialize)]
struct DeribitWsHeader<'a> {
    #[serde(borrow, default)]
    method: Option<Cow<'a, str>>,
}

#[derive(Deserialize)]
struct DeribitHeartbeatNotification {
    #[serde(default)]
    params: Option<DeribitHeartbeatData>,
}

#[derive(Deserialize)]
struct DeribitAuthTokenKeys {
    access_token: Option<de::IgnoredAny>,
    refresh_token: Option<de::IgnoredAny>,
}

/// Extracts the instrument name from a channel string.
///
/// For example: "trades.BTC-PERPETUAL.raw" -> "BTC-PERPETUAL"
pub fn extract_instrument_from_channel(channel: &str) -> Option<&str> {
    let parts: Vec<&str> = channel.split('.').collect();
    if parts.len() >= 2 {
        Some(parts[1])
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn test_user_trade_notification_preserves_exact_trade_fields() {
        let message = include_str!("../../test_data/ws_user_trades_exact.json");
        let notification: DeribitSubscriptionNotification<Vec<Box<RawValue>>> =
            serde_json::from_str(message).unwrap();

        for row in notification.params.data {
            let expected: DeribitUserTradeMsg = serde_json::from_str(row.get()).unwrap();
            let trade = DeribitUserTradeNotification::deserialize(row.as_ref()).unwrap();

            assert_eq!(trade.trade_id, expected.trade_id);
            assert_eq!(trade.order_id, expected.order_id);
            assert_eq!(trade.instrument_name, expected.instrument_name);
            assert_eq!(trade.direction, expected.direction);
            assert_eq!(trade.price, expected.price);
            assert_eq!(trade.amount, expected.amount);
            assert_eq!(trade.fee, expected.fee);
            assert_eq!(trade.fee_currency, expected.fee_currency);
            assert_eq!(trade.timestamp, expected.timestamp);
            assert_eq!(trade.trade_seq, expected.trade_seq);
            assert_eq!(trade.liquidity, expected.liquidity);
            assert_eq!(trade.order_type, expected.order_type);
            assert_eq!(trade.index_price, expected.index_price);
            assert_eq!(trade.mark_price, expected.mark_price);
            assert_eq!(trade.tick_direction, expected.tick_direction);
            assert_eq!(trade.state, expected.state);
            assert_eq!(trade.label, expected.label);
            assert_eq!(trade.reduce_only, expected.reduce_only);
            assert_eq!(trade.post_only, expected.post_only);
            assert_eq!(trade.liquidation, expected.liquidation);
            assert_eq!(trade.profit_loss, expected.profit_loss);
        }
    }

    #[rstest]
    #[case(f64::NAN)]
    #[case(f64::INFINITY)]
    #[case(f64::NEG_INFINITY)]
    fn test_order_price_rejects_non_finite_floats(#[case] value: f64) {
        let value = serde::de::value::F64Deserializer::<serde::de::value::Error>::new(value);
        assert!(deserialize_optional_decimal_or_market(value).is_err());
    }

    #[rstest]
    #[case(serde_json::json!("market_price"), None)]
    #[case(serde_json::json!(""), None)]
    #[case(serde_json::Value::Null, None)]
    #[case(serde_json::json!("0.1234567890123456789012345678"), Some(Decimal::from_str_exact("0.1234567890123456789012345678").unwrap()))]
    #[case(serde_json::json!(9_007_199_254_740_993_u64), Some(Decimal::from(9_007_199_254_740_993_u64)))]
    fn test_order_price_routes(
        #[case] price: serde_json::Value,
        #[case] expected: Option<Decimal>,
    ) {
        let mut response: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/ws_order_stop_market_response.json"
        ))
        .unwrap();
        response["result"]["order"]["price"] = price;
        let order: DeribitOrderMsg =
            serde_json::from_str(&response["result"]["order"].to_string()).unwrap();

        assert_eq!(order.price, expected);
    }

    #[rstest]
    #[case("abc")]
    #[case("MARKET_PRICE")]
    fn test_order_price_rejects_invalid_strings(#[case] price: &str) {
        let mut response: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/ws_order_stop_market_response.json"
        ))
        .unwrap();
        response["result"]["order"]["price"] = serde_json::json!(price);
        let error =
            serde_json::from_str::<DeribitOrderMsg>(&response["result"]["order"].to_string())
                .unwrap_err();

        assert!(
            error
                .to_string()
                .contains("expected a decimal or market_price")
        );
    }

    #[rstest]
    #[case(None, "55.00055")]
    #[case(
        Some("0.12345678901234567890123456789"),
        "0.1234567890123456789012345679"
    )]
    fn test_portfolio_decimal_routes(#[case] equity: Option<&str>, #[case] expected: &str) {
        let response: serde_json::Value =
            serde_json::from_str(include_str!("../../test_data/ws_portfolio.json")).unwrap();
        let mut data = response["params"]["data"].clone();
        if let Some(equity) = equity {
            data["equity"] = serde_json::json!(equity);
        }

        let portfolio: DeribitPortfolioMsg = serde_json::from_str(&data.to_string()).unwrap();
        assert_eq!(portfolio.currency, "USDT");
        assert_eq!(portfolio.equity, Decimal::from_str_exact(expected).unwrap());
        assert_eq!(portfolio.balance, Decimal::new(5_500_055, 5));
        assert_eq!(portfolio.available_funds, Decimal::new(53_868_247, 6));
        assert_eq!(portfolio.margin_balance, Decimal::new(54_968_258, 6));
        assert_eq!(portfolio.initial_margin, Decimal::new(1_100_011, 6));
        assert_eq!(portfolio.maintenance_margin, Decimal::ZERO);
        assert_eq!(portfolio.margin_model.as_deref(), Some("cross_sm"));
        assert_eq!(portfolio.cross_collateral_enabled, Some(true));
        assert_eq!(
            portfolio.available_withdrawal_funds,
            Some(Decimal::new(54_968_257, 6))
        );

        for invalid in [
            serde_json::Value::Null,
            serde_json::json!(""),
            serde_json::json!(true),
        ] {
            let mut data = data.clone();
            data["equity"] = invalid;
            assert!(serde_json::from_str::<DeribitPortfolioMsg>(&data.to_string()).is_err());
        }
    }

    fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}

    #[rstest]
    fn auth_messages_preserve_wire_values_and_redact_debug() {
        let params = DeribitAuthParams {
            grant_type: "client_signature".to_string(),
            client_id: SecretString::from("client-id-value"),
            timestamp: 1_700_000_000_000,
            signature: SecretString::from("signature-value"),
            nonce: "nonce-value".to_string(),
            data: SecretString::from("data-value"),
            scope: Some("session:test".to_string()),
        };

        let refresh = DeribitRefreshTokenParams {
            grant_type: "refresh_token".to_string(),
            refresh_token: SecretString::from("refresh-token-value"),
        };

        let params_json = serde_json::to_value(&params).unwrap();
        let refresh_json = serde_json::to_value(&refresh).unwrap();
        let formatted = format!("{params:?} {refresh:?}");

        assert_eq!(params_json["client_id"], "client-id-value");
        assert_eq!(params_json["signature"], "signature-value");
        assert_eq!(params_json["data"], "data-value");
        assert_eq!(refresh_json["refresh_token"], "refresh-token-value");
        assert!(!formatted.contains("client-id-value"));
        assert!(!formatted.contains("signature-value"));
        assert!(!formatted.contains("data-value"));
        assert!(!formatted.contains("refresh-token-value"));

        let DeribitAuthParams {
            client_id,
            signature,
            data,
            ..
        } = params;
        let DeribitRefreshTokenParams { refresh_token, .. } = refresh;
        assert_eq!(client_id.expose_secret(), "client-id-value");
        assert_eq!(signature.expose_secret(), "signature-value");
        assert_eq!(data.expose_secret(), "data-value");
        assert_eq!(refresh_token.expose_secret(), "refresh-token-value");
    }

    #[rstest]
    fn auth_result_zeroizes_on_drop() {
        assert_zeroize_on_drop::<DeribitAuthResult>();

        let result = DeribitAuthResult {
            access_token: SecretString::from("access-token-value"),
            expires_in: 900,
            refresh_token: SecretString::from("refresh-token-value"),
            scope: "session:test".to_string(),
            token_type: "bearer".to_string(),
            enabled_features: vec!["feature".to_string()],
        };

        let formatted = format!("{result:?}");

        assert_eq!(formatted.matches(REDACTED).count(), 2);
        assert!(!formatted.contains(result.access_token.expose_secret()));
        assert!(!formatted.contains(result.refresh_token.expose_secret()));
    }

    #[rstest]
    fn test_parse_subscription_notification() {
        let json = r#"{
            "jsonrpc": "2.0",
            "method": "subscription",
            "params": {
                "channel": "trades.BTC-PERPETUAL.raw",
                "data": [{"trade_id": "123", "price": 50000.0}]
            }
        }"#;

        let msg = parse_raw_message(json).unwrap();
        assert!(matches!(msg, DeribitWsMessage::Notification(_)));
    }

    #[rstest]
    fn test_parse_response() {
        let json = r#"{
            "jsonrpc": "2.0",
            "id": 1,
            "result": ["trades.BTC-PERPETUAL.raw"],
            "testnet": true,
            "usIn": 1234567890,
            "usOut": 1234567891,
            "usDiff": 1
        }"#;

        let msg = parse_raw_message(json).unwrap();
        assert!(matches!(msg, DeribitWsMessage::Response(_)));
    }

    #[rstest]
    #[case::plain_keys("access_token", "refresh_token")]
    #[case::escaped_keys(r"access\u005ftoken", r"refresh\u005ftoken")]
    fn test_auth_response_debug_redacts_tokens(
        #[case] access_key: &str,
        #[case] refresh_key: &str,
    ) {
        let access_token = "access-token-value";
        let refresh_token = "refresh-token-value";
        let json = format!(
            r#"{{
                "jsonrpc": "2.0",
                "id": 1,
                "result": {{
                    "{access_key}": "{access_token}",
                    "{refresh_key}": "{refresh_token}"
                }}
            }}"#,
        );

        let msg = parse_raw_message(&json).unwrap();
        let debug = format!("{msg:?}");

        assert!(debug.contains(REDACTED));
        assert!(!debug.contains(access_token));
        assert!(!debug.contains(refresh_token));
    }

    #[rstest]
    fn test_parse_error_response() {
        // Error responses with an ID are returned as Response (not Error)
        // so the handler can correlate them with pending requests
        let json = r#"{
            "jsonrpc": "2.0",
            "id": 1,
            "error": {
                "code": 10028,
                "message": "too_many_requests"
            }
        }"#;

        let msg = parse_raw_message(json).unwrap();
        match msg {
            DeribitWsMessage::Response(resp) => {
                assert!(resp.error.is_some());
                let error = resp.error.unwrap();
                assert_eq!(error.code, 10028);
                assert_eq!(error.message, "too_many_requests");
            }
            _ => panic!("Expected Response with error, was {msg:?}"),
        }
    }

    #[rstest]
    fn test_extract_instrument_from_channel() {
        assert_eq!(
            extract_instrument_from_channel("trades.BTC-PERPETUAL.raw"),
            Some("BTC-PERPETUAL")
        );
        assert_eq!(
            extract_instrument_from_channel("book.ETH-25DEC25.raw"),
            Some("ETH-25DEC25")
        );
        assert_eq!(extract_instrument_from_channel("platform_state"), None);
    }

    #[rstest]
    fn test_parse_volatility_index_payload() {
        let value = serde_json::json!({
            "timestamp": 1_619_777_946_007_u64,
            "volatility": 129.36_f64,
            "index_name": "btc_usd",
        });

        let payload: DeribitVolatilityIndexMsg = serde_json::from_value(value).unwrap();
        assert_eq!(payload.index_name, "btc_usd");
        assert_eq!(payload.volatility, 129.36);
        assert_eq!(payload.timestamp, 1_619_777_946_007_u64);
    }
}
