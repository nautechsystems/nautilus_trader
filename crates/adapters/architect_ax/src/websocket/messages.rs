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

//! WebSocket message types for the AX Exchange API.
//!
//! This module contains request and response message structures for both
//! market data and order management WebSocket streams.

use nautilus_core::{UUID4, UnixNanos, serialization::serialize_decimal_as_str};
use nautilus_model::{
    events::OrderInitialized,
    identifiers::{ClientOrderId, InstrumentId, StrategyId, TraderId, VenueOrderId},
    types::Currency,
};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use ustr::Ustr;

use super::error::AxWsErrorResponse;
use crate::{
    common::{
        enums::{
            AxCancelReason, AxCancelRejectionReason, AxCandleWidth, AxInstrumentState,
            AxMarketDataLevel, AxMdRequestType, AxOrderRequestType, AxOrderSide, AxOrderStatus,
            AxOrderWsMessageType, AxSelfTradeBehavior, AxTimeInForce,
        },
        parse::{deserialize_decimal_or_zero, deserialize_optional_decimal_from_str},
    },
    http::models::{AxEstimatedFundingRate, AxOrderRejectReason, AxRepriceBehavior},
};

/// Market data WebSocket message emitted by the data handler.
///
/// Contains raw venue types for downstream consumers to parse
/// into Nautilus domain objects.
#[derive(Clone, Debug)]
pub enum AxDataWsMessage {
    /// Parsed market data message from the venue.
    MdMessage(AxMdMessage),
    /// WebSocket reconnected notification.
    Reconnected,
    /// A candle subscription was removed (clear cached state for this key).
    CandleUnsubscribed { symbol: Ustr, width: AxCandleWidth },
}

/// Subscribe request for market data.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdSubscribe {
    /// Client request ID for correlation.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Request type (always "subscribe").
    #[serde(rename = "type")]
    pub msg_type: AxMdRequestType,
    /// Instrument symbol.
    pub symbol: Ustr,
    /// Market data level (`LEVEL_1`, `LEVEL_2`, `LEVEL_3`, TRADES).
    pub level: AxMarketDataLevel,
    /// Whether book-level subscriptions should include trade prints.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trades: Option<bool>,
    /// Whether book-level subscriptions should include ticker updates.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ticker: Option<bool>,
}

/// Unsubscribe request for market data.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdUnsubscribe {
    /// Client request ID for correlation.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Request type (always "unsubscribe").
    #[serde(rename = "type")]
    pub msg_type: AxMdRequestType,
    /// Instrument symbol.
    pub symbol: Ustr,
}

/// Subscribe request for candle data.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdSubscribeCandles {
    /// Client request ID for correlation.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Request type (always `"subscribe_candles"`).
    #[serde(rename = "type")]
    pub msg_type: AxMdRequestType,
    /// Instrument symbol.
    pub symbol: Ustr,
    /// Candle width/interval.
    pub width: AxCandleWidth,
}

/// Unsubscribe request for candle data.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdUnsubscribeCandles {
    /// Client request ID for correlation.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Request type (always `"unsubscribe_candles"`).
    #[serde(rename = "type")]
    pub msg_type: AxMdRequestType,
    /// Instrument symbol.
    pub symbol: Ustr,
    /// Candle width/interval.
    pub width: AxCandleWidth,
}

/// Heartbeat message from market data WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdHeartbeat {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
}

/// Incoming market data WebSocket message.
///
/// Deserializes directly from JSON using the "t" field as discriminator.
#[derive(Clone, Debug)]
pub enum AxMdMessage {
    BookL1(AxMdBookL1),
    BookL2(AxMdBookL2),
    BookL3(AxMdBookL3),
    Ticker(Box<AxMdTicker>),
    Trade(AxMdTrade),
    Candle(AxMdCandle),
    Heartbeat(AxMdHeartbeat),
    SubscriptionResponse(AxMdSubscriptionResponse),
    Error(AxWsError),
}

/// Subscription response from market data WebSocket.
#[derive(Clone, Debug, Deserialize)]
pub struct AxMdSubscriptionResponse {
    /// Request ID for correlation.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Result payload (contains subscribed symbol or candle info).
    #[serde(alias = "res")]
    pub result: AxMdSubscriptionResult,
}

/// Result payload for subscription response.
#[derive(Clone, Debug, Deserialize)]
pub struct AxMdSubscriptionResult {
    /// Subscribed symbol (for regular subscriptions).
    #[serde(default)]
    pub subscribed: Option<Ustr>,
    /// Subscribed candle info (for candle subscriptions).
    #[serde(default)]
    pub subscribed_candle: Option<Ustr>,
    /// Unsubscribed symbol (for unsubscription responses).
    #[serde(default)]
    pub unsubscribed: Option<Ustr>,
    /// Unsubscribed candle info (for candle unsubscription responses).
    #[serde(default)]
    pub unsubscribed_candle: Option<Ustr>,
}

/// Error response from market data WebSocket with nested error object.
#[derive(Clone, Debug, Deserialize)]
pub struct AxMdErrorResponse {
    /// Request ID for correlation.
    #[serde(alias = "request_id")]
    pub rid: Option<i64>,
    /// Nested error object containing code and message.
    #[serde(alias = "err")]
    pub error: AxMdErrorInner,
}

/// Inner error object for market data WebSocket errors.
#[derive(Clone, Debug, Deserialize)]
pub struct AxMdErrorInner {
    /// Error code.
    pub code: i32,
    /// Error message.
    pub message: String,
}

impl From<AxMdErrorResponse> for AxWsError {
    fn from(resp: AxMdErrorResponse) -> Self {
        Self {
            code: Some(resp.error.code.to_string()),
            message: resp.error.message,
            request_id: resp.rid,
        }
    }
}

/// Ticker/statistics message from market data WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdTicker {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Instrument symbol.
    pub s: Ustr,
    /// Last price (null when no recent price data, e.g. before first trade).
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub p: Option<Decimal>,
    /// Last quantity.
    pub q: u64,
    /// Open price (24h), null before first session open.
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub o: Option<Decimal>,
    /// Low price (24h, null when no recent price data).
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub l: Option<Decimal>,
    /// High price (24h, null when no recent price data).
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub h: Option<Decimal>,
    /// Volume (24h).
    pub v: u64,
    /// Open interest.
    #[serde(default)]
    pub oi: Option<i64>,
    /// Mark price.
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub m: Option<Decimal>,
    /// Instrument state.
    #[serde(default)]
    pub i: Option<AxInstrumentState>,
    /// Price band lower limit.
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub pl: Option<Decimal>,
    /// Price band upper limit.
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub pu: Option<Decimal>,
    /// Last settlement price.
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub lsp: Option<Decimal>,
    /// Best bid price.
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub bp: Option<Decimal>,
    /// Best ask price.
    #[serde(default, deserialize_with = "deserialize_optional_decimal_from_str")]
    pub ap: Option<Decimal>,
    /// Last settlement timestamp (Unix epoch seconds).
    #[serde(default)]
    pub lst: Option<i64>,
    /// Live funding estimate.
    #[serde(default)]
    pub ef: Option<AxEstimatedFundingRate>,
}

/// Trade message from market data WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdTrade {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Nanosecond component of the timestamp.
    pub tn: i64,
    /// Instrument symbol.
    pub s: Ustr,
    /// Trade price.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub p: Decimal,
    /// Trade quantity.
    pub q: u64,
    /// Aggressor side of the trade: "B" (buy) or "S" (sell).
    pub d: AxOrderSide,
}

/// Candle/OHLCV message from market data WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdCandle {
    /// Instrument symbol.
    pub symbol: Ustr,
    /// Candle timestamp (Unix epoch).
    pub ts: i64,
    /// Open price.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub open: Decimal,
    /// Low price.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub low: Decimal,
    /// High price.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub high: Decimal,
    /// Close price.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub close: Decimal,
    /// Total volume.
    pub volume: u64,
    /// Buy volume.
    pub buy_volume: u64,
    /// Sell volume.
    pub sell_volume: u64,
    /// Candle width/interval.
    pub width: AxCandleWidth,
}

/// Price level entry in order book.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxBookLevel {
    /// Price at this level.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub p: Decimal,
    /// Quantity at this level.
    pub q: u64,
}

/// Price level entry with individual order breakdown (L3).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxBookLevelL3 {
    /// Price at this level.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub p: Decimal,
    /// Total quantity at this level.
    pub q: u64,
    /// Individual order quantities at this price.
    pub o: Vec<u64>,
}

/// Level 1 order book update (best bid/ask).
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdBookL1 {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Instrument symbol.
    pub s: Ustr,
    /// Bid levels (typically just best bid).
    pub b: Vec<AxBookLevel>,
    /// Ask levels (typically just best ask).
    pub a: Vec<AxBookLevel>,
}

/// Level 2 order book update (aggregated price levels).
///
/// AX flags every observed frame as a full snapshot (`st: true`), so the parser rebuilds the book
/// from each message. Incremental frames (`st: false`) are not handled.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdBookL2 {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Instrument symbol.
    pub s: Ustr,
    /// Bid levels.
    pub b: Vec<AxBookLevel>,
    /// Ask levels.
    pub a: Vec<AxBookLevel>,
    /// Whether this update is a full snapshot.
    #[serde(default)]
    pub st: bool,
}

/// Level 3 order book update (individual order quantities).
///
/// AX flags every observed frame as a full snapshot (`st: true`), so the parser rebuilds the book
/// from each message. Incremental frames (`st: false`) are not handled.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/marketdata/md-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxMdBookL3 {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Instrument symbol.
    pub s: Ustr,
    /// Bid levels with order breakdown.
    pub b: Vec<AxBookLevelL3>,
    /// Ask levels with order breakdown.
    pub a: Vec<AxBookLevelL3>,
    /// Whether this update is a full snapshot.
    #[serde(default)]
    pub st: bool,
}

/// Place order request via WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsPlaceOrder {
    /// Request ID for correlation.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Message type (always "p").
    pub t: AxOrderRequestType,
    /// Instrument symbol.
    pub s: Ustr,
    /// Order side: "B" (buy) or "S" (sell).
    pub d: AxOrderSide,
    /// Order quantity.
    pub q: u64,
    /// Order price (limit price).
    #[serde(
        serialize_with = "serialize_decimal_as_str",
        deserialize_with = "deserialize_decimal_or_zero"
    )]
    pub p: Decimal,
    /// Time in force.
    pub tif: AxTimeInForce,
    /// Post-only flag (maker-or-cancel).
    pub po: bool,
    /// Optional client order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cid: Option<u64>,
    /// Optional self-trade prevention behavior.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub st: Option<AxSelfTradeBehavior>,
    /// Optional order tag (max 10 alphanumeric characters).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag: Option<String>,
}

/// Cancel order request via WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsCancelOrder {
    /// Request ID for correlation.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Message type (always "x").
    pub t: AxOrderRequestType,
    /// Order ID to cancel.
    pub oid: String,
}

/// Get open orders request via WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsGetOpenOrders {
    /// Request ID for correlation.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Message type (always "o").
    pub t: AxOrderRequestType,
}

/// Place order response from WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsPlaceOrderResponse {
    /// Request ID matching the original request.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Response result.
    #[serde(alias = "result")]
    pub res: AxWsPlaceOrderResult,
}

/// Result payload for place order response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsPlaceOrderResult {
    /// Order ID of the placed order.
    pub oid: String,
}

/// Cancel order response from WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsCancelOrderResponse {
    /// Request ID matching the original request.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Response result.
    #[serde(alias = "result")]
    pub res: AxWsCancelOrderResult,
}

/// Result payload for cancel order response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsCancelOrderResult {
    /// Whether the cancel request was received.
    pub cxl_rx: bool,
}

/// Open orders response from WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOpenOrdersResponse {
    /// Request ID matching the original request.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Open orders result.
    #[serde(alias = "result")]
    pub res: AxWsOpenOrdersResult,
}

/// Result payload for an open orders response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOpenOrdersResult {
    /// List of open orders.
    pub orders: Vec<AxWsOrder>,
}

/// Error response from the Ax orders WebSocket.
///
/// Returned when a request fails (e.g., insufficient margin, invalid order).
#[derive(Clone, Debug, Deserialize)]
pub struct AxWsOrderErrorResponse {
    /// Request ID matching the original request.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Error details.
    #[serde(alias = "error")]
    pub err: AxWsOrderError,
}

/// Error details in an error response.
#[derive(Clone, Debug, Deserialize)]
pub struct AxWsOrderError {
    /// Error code (e.g., 400).
    pub code: Option<i64>,
    /// Error message.
    pub msg: Option<String>,
}

/// List subscription response from the Ax orders WebSocket.
///
/// Returned when subscribing to order updates, contains a list ID for the subscription.
#[derive(Clone, Debug, Deserialize)]
pub struct AxWsListResponse {
    /// Request ID matching the original request.
    #[serde(alias = "request_id")]
    pub rid: i64,
    /// Response result.
    #[serde(alias = "result")]
    pub res: AxWsListResult,
}

/// List subscription result payload.
#[derive(Clone, Debug, Deserialize)]
pub struct AxWsListResult {
    /// List subscription ID.
    pub li: String,
    /// Order data (null on initial subscription, array of orders otherwise).
    #[serde(default)]
    pub o: Option<Vec<AxWsOrder>>,
    /// Whether orders cancel on disconnect.
    #[serde(default)]
    pub cod: Option<bool>,
    /// Client heartbeat timeout accepted by the server, in seconds.
    #[serde(default)]
    pub chb: Option<u64>,
}

/// Order details in WebSocket messages.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOrder {
    /// Order ID.
    pub oid: String,
    /// User ID.
    pub u: Ustr,
    /// Instrument symbol.
    pub s: Ustr,
    /// Order price.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub p: Decimal,
    /// Order quantity.
    pub q: u64,
    /// Executed quantity.
    pub xq: u64,
    /// Remaining quantity.
    pub rq: u64,
    /// Order status.
    pub o: AxOrderStatus,
    /// Order side.
    pub d: AxOrderSide,
    /// Time in force.
    pub tif: AxTimeInForce,
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Optional client order ID.
    #[serde(default)]
    pub cid: Option<u64>,
    /// Optional order tag.
    #[serde(default)]
    pub tag: Option<String>,
    /// Optional text/description.
    #[serde(default)]
    pub txt: Option<String>,
    /// Account identifier.
    #[serde(default)]
    pub aid: Option<Ustr>,
    /// Whether the order is post-only.
    #[serde(default)]
    pub po: bool,
    /// Post-only reprice behavior reported by AX.
    #[serde(default)]
    pub rb: Option<AxRepriceBehavior>,
    /// Order rejection reason.
    #[serde(default)]
    pub r: Option<AxOrderRejectReason>,
}

/// Heartbeat event from orders WebSocket.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsHeartbeat {
    /// Message type (always "h").
    pub t: AxOrderWsMessageType,
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
}

/// Order acknowledged event.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOrderAcknowledged {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Event ID.
    pub eid: String,
    /// Order details.
    pub o: AxWsOrder,
}

/// Trade execution details for fill events.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsTradeExecution {
    /// Trade ID.
    pub tid: String,
    /// Instrument symbol.
    pub s: Ustr,
    /// Executed quantity.
    pub q: u64,
    /// Execution price.
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub p: Decimal,
    /// Trade direction.
    pub d: AxOrderSide,
    /// Whether this was an aggressor (taker) order.
    pub agg: bool,
    /// Account identifier.
    #[serde(default)]
    pub aid: Option<Ustr>,
}

/// Order partially filled event.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOrderPartiallyFilled {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Event ID.
    pub eid: String,
    /// Order details.
    pub o: AxWsOrder,
    /// Trade execution details.
    pub xs: AxWsTradeExecution,
}

/// Order filled event.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOrderFilled {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Event ID.
    pub eid: String,
    /// Order details.
    pub o: AxWsOrder,
    /// Trade execution details.
    pub xs: AxWsTradeExecution,
}

/// Order canceled event.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOrderCanceled {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Event ID.
    pub eid: String,
    /// Order details.
    pub o: AxWsOrder,
    /// Cancellation reason.
    pub xr: AxCancelReason,
    /// Cancellation text/description.
    #[serde(default)]
    pub txt: Option<String>,
}

/// Order rejected event.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOrderRejected {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Event ID.
    pub eid: String,
    /// Order details.
    pub o: AxWsOrder,
    /// Rejection reason code.
    #[serde(default)]
    pub r: Option<AxOrderRejectReason>,
    /// Rejection text/description.
    #[serde(default)]
    pub txt: Option<String>,
}

/// Order expired event.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOrderExpired {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Event ID.
    pub eid: String,
    /// Order details.
    pub o: AxWsOrder,
}

/// Order replaced/amended event.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOrderReplaced {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Event ID.
    pub eid: String,
    /// Replaced order details.
    pub ro: Box<AxWsOrder>,
    /// New order ID for cancel-replace; absent for an in-place amend.
    #[serde(default)]
    pub noid: Option<String>,
    /// New order details for cancel-replace; absent for an in-place amend.
    #[serde(default)]
    pub no: Option<Box<AxWsOrder>>,
}

/// Order done for day event.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsOrderDoneForDay {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Event ID.
    pub eid: String,
    /// Order details.
    pub o: AxWsOrder,
}

/// Cancel rejected event.
///
/// # References
/// - <https://docs.architect.exchange/api-reference/order-management/orders-ws>
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AxWsCancelRejected {
    /// Timestamp (Unix epoch seconds).
    pub ts: i64,
    /// Subsecond timestamp nanoseconds.
    pub tn: i64,
    /// Order ID that failed to cancel.
    pub oid: String,
    /// Rejection reason code.
    pub r: AxCancelRejectionReason,
    /// Rejection text/description.
    #[serde(default)]
    pub txt: Option<String>,
    /// Client order identifier.
    #[serde(default)]
    pub cid: Option<u64>,
    /// Order details, when provided by the venue.
    #[serde(default)]
    pub o: Option<AxWsOrder>,
}

/// Venue-level order event from the Ax orders WebSocket.
///
/// This enum uses serde's tagged deserialization to automatically
/// discriminate between different event types based on the "t" field.
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "t")]
pub enum AxWsOrderEvent {
    /// Heartbeat message.
    #[serde(rename = "h")]
    Heartbeat,
    /// Order acknowledged.
    #[serde(rename = "n")]
    Acknowledged(AxWsOrderAcknowledged),
    /// Order partially filled.
    #[serde(rename = "p")]
    PartiallyFilled(AxWsOrderPartiallyFilled),
    /// Order filled.
    #[serde(rename = "f")]
    Filled(AxWsOrderFilled),
    /// Order canceled.
    #[serde(rename = "c")]
    Canceled(AxWsOrderCanceled),
    /// Order rejected.
    #[serde(rename = "j")]
    Rejected(AxWsOrderRejected),
    /// Order expired.
    #[serde(rename = "x")]
    Expired(AxWsOrderExpired),
    /// Order replaced.
    #[serde(rename = "r")]
    Replaced(AxWsOrderReplaced),
    /// Order done for day.
    #[serde(rename = "d")]
    DoneForDay(AxWsOrderDoneForDay),
    /// Cancel rejected.
    #[serde(rename = "e")]
    CancelRejected(AxWsCancelRejected),
}

/// Internal raw response from the Ax orders WebSocket.
///
/// Response messages have "rid" and "res" fields.
#[derive(Clone, Debug)]
pub(crate) enum AxWsOrderResponse {
    /// Place order response (res has "oid").
    PlaceOrder(AxWsPlaceOrderResponse),
    /// Cancel order response (res has `"cxl_rx"`).
    CancelOrder(AxWsCancelOrderResponse),
    /// Open orders response (res has "orders").
    OpenOrders(AxWsOpenOrdersResponse),
    /// List subscription response (res has "li").
    List(AxWsListResponse),
}

/// Internal raw message from the Ax orders WebSocket.
#[derive(Clone, Debug)]
pub(crate) enum AxOrdersWsFrame {
    /// Error response message (has "rid" and "err").
    Error(AxWsOrderErrorResponse),
    /// Response message (has "rid" and "res").
    Response(AxWsOrderResponse),
    /// Event message (has "t" field).
    Event(Box<AxWsOrderEvent>),
}

/// Messages from the Ax orders WebSocket handler.
///
/// Contains venue-level events and responses for downstream consumers
/// to parse into Nautilus domain objects.
#[derive(Clone, Debug)]
pub enum AxOrdersWsMessage {
    /// Venue-level order event.
    Event(Box<AxWsOrderEvent>),
    /// Place order response.
    PlaceOrderResponse(AxWsPlaceOrderResponse),
    /// Cancel order response.
    CancelOrderResponse(AxWsCancelOrderResponse),
    /// Open orders response.
    OpenOrdersResponse(AxWsOpenOrdersResponse),
    /// Known-unsent place-order failure.
    PlaceOrderError {
        /// Client order ID that was not submitted.
        client_order_id: ClientOrderId,
        /// Reason the order was not submitted.
        reason: String,
        /// Command ID that correlates the rejection with its submission.
        command_id: Option<UUID4>,
    },
    /// Known-unsent cancel-order failure.
    CancelOrderError {
        /// Client order ID whose cancellation was not sent.
        client_order_id: ClientOrderId,
        /// Reason the cancellation was not sent.
        reason: String,
        /// Command ID that correlates the denial with its pending cancel.
        command_id: Option<UUID4>,
    },
    /// Error from venue or client.
    Error(AxWsError),
    /// WebSocket reconnected notification.
    Reconnected,
    /// Authentication successful notification.
    Authenticated,
}

/// Represents an error event surfaced by the WebSocket client.
#[derive(Clone, Debug)]
pub struct AxWsError {
    /// Error code from Ax.
    pub code: Option<String>,
    /// Human readable message.
    pub message: String,
    /// Optional request ID related to the failure.
    pub request_id: Option<i64>,
}

impl AxWsError {
    /// Creates a new error with the provided message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            code: None,
            message: message.into(),
            request_id: None,
        }
    }

    /// Creates a new error with code and message.
    #[must_use]
    pub fn with_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        Self {
            code: Some(code.into()),
            message: message.into(),
            request_id: None,
        }
    }
}

impl From<AxWsOrderErrorResponse> for AxWsError {
    fn from(resp: AxWsOrderErrorResponse) -> Self {
        Self {
            code: resp.err.code.map(|code| code.to_string()),
            message: resp
                .err
                .msg
                .unwrap_or_else(|| "AX request failed without an error message".to_owned()),
            request_id: Some(resp.rid),
        }
    }
}

impl From<AxWsErrorResponse> for AxWsError {
    fn from(resp: AxWsErrorResponse) -> Self {
        Self {
            code: resp.code,
            message: resp.message.unwrap_or_else(|| "Unknown error".to_string()),
            request_id: resp.rid,
        }
    }
}

/// Identity and event context for a tracked order.
///
/// Retained through uncertain request outcomes until definitive terminal evidence.
#[derive(Clone, Debug)]
pub struct OrderMetadata {
    /// Trader ID for event generation.
    pub trader_id: TraderId,
    /// Strategy ID for event generation.
    pub strategy_id: StrategyId,
    /// Instrument ID for event generation.
    pub instrument_id: InstrumentId,
    /// Client order ID for correlation.
    pub client_order_id: ClientOrderId,
    /// Submitted Nautilus order, before AX-specific transformations.
    /// Absent for external orders registered without a cached Nautilus order.
    pub order_init: Option<OrderInitialized>,
    /// Whether acceptance is already known.
    pub is_accepted: bool,
    /// Current venue order ID, including a promoted replacement.
    pub venue_order_id: Option<VenueOrderId>,
    /// Original order timestamp.
    pub ts_init: UnixNanos,
    /// Instrument size precision for quantity conversion.
    pub size_precision: u8,
    /// Instrument price precision for price conversion.
    pub price_precision: u8,
    /// Quote currency for the instrument.
    pub quote_currency: Currency,
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::{
        super::parse::{parse_md_message, parse_order_message},
        *,
    };

    #[rstest]
    fn test_md_subscribe_serialization() {
        let msg = AxMdSubscribe {
            rid: 2,
            msg_type: AxMdRequestType::Subscribe,
            symbol: Ustr::from("EURUSD-PERP"),
            level: AxMarketDataLevel::Level2,
            trades: None,
            ticker: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["rid"], 2);
        assert_eq!(parsed["type"], "subscribe");
        assert_eq!(parsed["symbol"], "EURUSD-PERP");
        assert_eq!(parsed["level"], "LEVEL_2");
        assert!(parsed.get("trades").is_none());
        assert!(parsed.get("ticker").is_none());
    }

    #[rstest]
    fn test_md_subscribe_book_only_serialization() {
        let msg = AxMdSubscribe {
            rid: 2,
            msg_type: AxMdRequestType::Subscribe,
            symbol: Ustr::from("EURUSD-PERP"),
            level: AxMarketDataLevel::Level2,
            trades: Some(false),
            ticker: Some(false),
        };
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["rid"], 2);
        assert_eq!(parsed["type"], "subscribe");
        assert_eq!(parsed["symbol"], "EURUSD-PERP");
        assert_eq!(parsed["level"], "LEVEL_2");
        assert_eq!(parsed["trades"], false);
        assert_eq!(parsed["ticker"], false);
    }

    #[rstest]
    fn test_md_subscribe_trades_serialization() {
        let msg = AxMdSubscribe {
            rid: 2,
            msg_type: AxMdRequestType::Subscribe,
            symbol: Ustr::from("EURUSD-PERP"),
            level: AxMarketDataLevel::Trades,
            trades: None,
            ticker: None,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["rid"], 2);
        assert_eq!(parsed["type"], "subscribe");
        assert_eq!(parsed["symbol"], "EURUSD-PERP");
        assert_eq!(parsed["level"], "TRADES");
        assert!(parsed.get("trades").is_none());
        assert!(parsed.get("ticker").is_none());
    }

    #[rstest]
    fn test_md_unsubscribe_serialization() {
        let msg = AxMdUnsubscribe {
            rid: 3,
            msg_type: AxMdRequestType::Unsubscribe,
            symbol: Ustr::from("EURUSD-PERP"),
        };
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["rid"], 3);
        assert_eq!(parsed["type"], "unsubscribe");
        assert_eq!(parsed["symbol"], "EURUSD-PERP");
    }

    #[rstest]
    fn test_md_subscribe_candles_serialization() {
        let msg = AxMdSubscribeCandles {
            rid: 4,
            msg_type: AxMdRequestType::SubscribeCandles,
            symbol: Ustr::from("EURUSD-PERP"),
            width: AxCandleWidth::Minutes1,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["rid"], 4);
        assert_eq!(parsed["type"], "subscribe_candles");
        assert_eq!(parsed["symbol"], "EURUSD-PERP");
        assert_eq!(parsed["width"], "1m");
    }

    #[rstest]
    fn test_md_unsubscribe_candles_serialization() {
        let msg = AxMdUnsubscribeCandles {
            rid: 5,
            msg_type: AxMdRequestType::UnsubscribeCandles,
            symbol: Ustr::from("EURUSD-PERP"),
            width: AxCandleWidth::Minutes1,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["rid"], 5);
        assert_eq!(parsed["type"], "unsubscribe_candles");
        assert_eq!(parsed["symbol"], "EURUSD-PERP");
        assert_eq!(parsed["width"], "1m");
    }

    #[rstest]
    fn test_ws_place_order_serialization() {
        let msg = AxWsPlaceOrder {
            rid: 1,
            t: AxOrderRequestType::PlaceOrder,
            s: Ustr::from("EURUSD-PERP"),
            d: AxOrderSide::Buy,
            q: 100,
            p: dec!(50000.50),
            tif: AxTimeInForce::Gtc,
            po: false,
            st: None,
            tag: Some("Nautilus".to_string()),
            cid: Some(1_234_567_890),
        };

        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["rid"], 1);
        assert_eq!(parsed["t"], "p");
        assert_eq!(parsed["s"], "EURUSD-PERP");
        assert_eq!(parsed["d"], "B");
        assert_eq!(parsed["q"], 100);
        assert_eq!(parsed["p"], "50000.50");
        assert_eq!(parsed["tif"], "GTC");
        assert_eq!(parsed["po"], false);
        assert_eq!(parsed["tag"], "Nautilus");
        assert_eq!(parsed["cid"], 1_234_567_890);
        assert!(parsed.get("order_type").is_none());
        assert!(parsed.get("trigger_price").is_none());
        assert!(parsed.get("st").is_none());
    }

    #[rstest]
    fn test_ws_place_order_serialization_includes_self_trade_behavior() {
        let msg = AxWsPlaceOrder {
            rid: 2,
            t: AxOrderRequestType::PlaceOrder,
            s: Ustr::from("EURUSD-PERP"),
            d: AxOrderSide::Sell,
            q: 1,
            p: dec!(1.12),
            tif: AxTimeInForce::Gtc,
            po: true,
            st: Some(AxSelfTradeBehavior::CancelResting),
            tag: Some("arb01".to_string()),
            cid: None,
        };

        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["st"], "CancelResting");
        assert_eq!(parsed["tag"], "arb01");
        assert!(parsed.get("cid").is_none());
    }

    #[rstest]
    fn test_ws_cancel_order_serialization() {
        let msg = AxWsCancelOrder {
            rid: 2,
            t: AxOrderRequestType::CancelOrder,
            oid: "O-01ARZ3NDEKTSV4RRFFQ69G5FAV".to_string(),
        };
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["rid"], 2);
        assert_eq!(parsed["t"], "x");
        assert_eq!(parsed["oid"], "O-01ARZ3NDEKTSV4RRFFQ69G5FAV");
    }

    #[rstest]
    fn test_ws_get_open_orders_serialization() {
        let msg = AxWsGetOpenOrders {
            rid: 3,
            t: AxOrderRequestType::GetOpenOrders,
        };
        let json = serde_json::to_string(&msg).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();

        assert_eq!(parsed["rid"], 3);
        assert_eq!(parsed["t"], "o");
    }

    #[rstest]
    fn test_load_md_heartbeat_from_file() {
        let json = include_str!("../../test_data/ws_md_heartbeat.json");
        let msg = parse_md_message(json).unwrap();
        assert!(matches!(msg, AxMdMessage::Heartbeat(_)));
    }

    #[rstest]
    fn test_load_md_ticker_from_file() {
        let json = include_str!("../../test_data/ws_md_ticker.json");
        let msg: AxMdTicker = serde_json::from_str(json).unwrap();
        assert_eq!(msg.s, "EURUSD-PERP");
        assert_eq!(msg.m, Some(dec!(50010.50)));
        assert_eq!(msg.i, Some(AxInstrumentState::Open));
    }

    #[rstest]
    fn test_load_md_ticker_captured_optional_fields_default_to_none() {
        let json = include_str!("../../test_data/ws_md_ticker_captured.json");
        let msg: AxMdTicker = serde_json::from_str(json).unwrap();
        assert_eq!(msg.s, "EURUSD-PERP");
        assert_eq!(msg.m, None);
        assert_eq!(msg.i, None);
    }

    #[rstest]
    fn test_load_md_ticker_null_prices_decode() {
        // Null p/o/l/h must still decode; mark price arrives via `m`
        let json = include_str!("../../test_data/ws_md_ticker_null_prices.json");
        let msg = parse_md_message(json).unwrap();
        let AxMdMessage::Ticker(ticker) = msg else {
            panic!("expected ticker message");
        };
        assert_eq!(ticker.s, "QQQ-PERP");
        assert_eq!(ticker.p, None);
        assert_eq!(ticker.o, None);
        assert_eq!(ticker.l, None);
        assert_eq!(ticker.h, None);
        assert_eq!(ticker.m, Some(dec!(716.38)));
        assert_eq!(ticker.i, Some(AxInstrumentState::Open));
    }

    #[rstest]
    fn test_load_md_trade_from_file() {
        let json = include_str!("../../test_data/ws_md_trade.json");
        let msg: AxMdTrade = serde_json::from_str(json).unwrap();
        assert_eq!(msg.d, AxOrderSide::Buy);
    }

    #[rstest]
    #[case(None, "missing field `d`")]
    #[case(Some(serde_json::Value::Null), "invalid type: null")]
    #[case(Some(serde_json::json!("X")), "unknown variant `X`")]
    #[case(Some(serde_json::json!("b")), "unknown variant `b`")]
    fn test_md_trade_rejects_missing_or_invalid_side(
        #[case] side: Option<serde_json::Value>,
        #[case] expected_error: &str,
    ) {
        let json = include_str!("../../test_data/ws_md_trade.json");
        let mut value: serde_json::Value = serde_json::from_str(json).unwrap();
        let fields = value.as_object_mut().unwrap();
        fields.remove("t");
        fields.remove("d");
        if let Some(side) = side {
            fields.insert("d".to_string(), side);
        }

        let raw = serde_json::to_string(&value).unwrap();
        let fallback_raw = format!("{},\"t\":\"t\"}}", &raw[..raw.len() - 1]);
        let fast_raw = format!("{{\"t\":\"t\",{}", &raw[1..]);

        serde_json::from_str::<serde_json::Value>(&fast_raw).unwrap();

        let model_error = serde_json::from_value::<AxMdTrade>(value).unwrap_err();
        let message_error = parse_md_message(&fallback_raw).unwrap_err();
        parse_md_message(&fast_raw).unwrap_err();

        assert!(
            model_error.to_string().contains(expected_error),
            "{model_error}"
        );
        assert!(
            message_error.to_string().contains(expected_error),
            "{message_error}"
        );
    }

    #[rstest]
    fn test_load_md_candle_from_file() {
        let json = include_str!("../../test_data/ws_md_candle.json");
        let msg: AxMdCandle = serde_json::from_str(json).unwrap();
        assert_eq!(msg.width, AxCandleWidth::Minutes1);
    }

    #[rstest]
    fn test_load_md_book_l1_from_file() {
        let json = include_str!("../../test_data/ws_md_book_l1.json");
        let msg: AxMdBookL1 = serde_json::from_str(json).unwrap();
        assert_eq!(msg.b.len(), 1);
        assert_eq!(msg.a.len(), 1);
    }

    #[rstest]
    fn test_load_md_book_l2_from_file() {
        let json = include_str!("../../test_data/ws_md_book_l2.json");
        let msg: AxMdBookL2 = serde_json::from_str(json).unwrap();
        assert_eq!(msg.b.len(), 3);
        assert_eq!(msg.a.len(), 3);
    }

    #[rstest]
    fn test_load_md_book_l3_from_file() {
        let json = include_str!("../../test_data/ws_md_book_l3.json");
        let msg: AxMdBookL3 = serde_json::from_str(json).unwrap();
        assert_eq!(msg.b.len(), 2);
        assert!(!msg.b[0].o.is_empty());
    }

    #[rstest]
    fn test_load_order_place_response_from_file() {
        let json = include_str!("../../test_data/ws_order_place_response.json");
        let msg: AxWsPlaceOrderResponse = serde_json::from_str(json).unwrap();
        assert_eq!(msg.res.oid, "O-01ARZ3NDEKTSV4RRFFQ69G5FAV");
    }

    #[rstest]
    fn test_load_order_cancel_response_from_file() {
        let json = include_str!("../../test_data/ws_order_cancel_response.json");
        let msg: AxWsCancelOrderResponse = serde_json::from_str(json).unwrap();
        assert!(msg.res.cxl_rx);
    }

    #[rstest]
    fn test_load_order_open_orders_response_from_file() {
        let json = include_str!("../../test_data/ws_order_open_orders_response.json");
        let msg: AxWsOpenOrdersResponse = serde_json::from_str(json).unwrap();
        assert_eq!(msg.res.orders.len(), 1);
    }

    #[rstest]
    fn test_load_order_heartbeat_from_file() {
        let json = include_str!("../../test_data/ws_order_heartbeat.json");
        let msg: AxWsHeartbeat = serde_json::from_str(json).unwrap();
        assert_eq!(msg.ts, 1_609_459_200);
    }

    #[rstest]
    fn test_load_order_acknowledged_from_file() {
        let json = include_str!("../../test_data/ws_order_acknowledged.json");
        let msg: AxWsOrderAcknowledged = serde_json::from_str(json).unwrap();
        assert_eq!(msg.o.oid, "O-01ARZ3NDEKTSV4RRFFQ69G5FAV");
    }

    #[rstest]
    fn test_load_order_filled_from_file() {
        let json = include_str!("../../test_data/ws_order_filled.json");
        let msg: AxWsOrderFilled = serde_json::from_str(json).unwrap();
        assert_eq!(msg.o.o, AxOrderStatus::Filled);
        assert_eq!(msg.xs.d, AxOrderSide::Buy);
    }

    #[rstest]
    fn test_load_order_partially_filled_from_file() {
        let json = include_str!("../../test_data/ws_order_partially_filled.json");
        let msg: AxWsOrderPartiallyFilled = serde_json::from_str(json).unwrap();
        assert_eq!(msg.xs.q, 50);
        assert_eq!(msg.xs.d, AxOrderSide::Buy);
    }

    #[rstest]
    fn test_load_order_canceled_from_file() {
        let json = include_str!("../../test_data/ws_order_canceled.json");
        let msg: AxWsOrderCanceled = serde_json::from_str(json).unwrap();
        assert_eq!(msg.xr, AxCancelReason::UserRequested);
    }

    #[rstest]
    fn test_load_order_rejected_from_file() {
        let json = include_str!("../../test_data/ws_order_rejected.json");
        let msg: AxWsOrderRejected = serde_json::from_str(json).unwrap();
        assert_eq!(msg.r, Some(AxOrderRejectReason::InsufficientMargin));
    }

    #[rstest]
    fn test_load_order_expired_from_file() {
        let json = include_str!("../../test_data/ws_order_expired.json");
        let msg: AxWsOrderExpired = serde_json::from_str(json).unwrap();
        assert_eq!(msg.o.tif, AxTimeInForce::Ioc);
    }

    #[rstest]
    fn test_load_order_replaced_live_shape_from_file() {
        let json = include_str!("../../test_data/ws_order_replaced_live.json");
        let msg: AxWsOrderReplaced = serde_json::from_str(json).unwrap();

        assert_eq!(msg.noid.as_deref(), Some("O-01KWY01WX8JT4DABKC6FRS5NT4"));
        assert_eq!(msg.no.as_ref().unwrap().oid, "O-01KWY01WX8JT4DABKC6FRS5NT4");
        assert_eq!(msg.no.as_ref().unwrap().p, dec!(1.0926));
        assert_eq!(msg.ro.o, AxOrderStatus::Replaced);
    }

    #[rstest]
    fn test_load_order_done_for_day_from_file() {
        let json = include_str!("../../test_data/ws_order_done_for_day.json");
        let msg: AxWsOrderDoneForDay = serde_json::from_str(json).unwrap();
        assert_eq!(msg.o.xq, 50);
    }

    #[rstest]
    fn test_load_cancel_rejected_from_file() {
        let json = include_str!("../../test_data/ws_cancel_rejected.json");
        let msg: AxWsCancelRejected = serde_json::from_str(json).unwrap();
        assert_eq!(msg.r, AxCancelRejectionReason::OrderNotFound);
    }

    #[rstest]
    fn test_load_order_error_response_from_file() {
        let json = include_str!("../../test_data/ws_order_error_response.json");
        let msg: AxWsOrderErrorResponse = serde_json::from_str(json).unwrap();
        assert_eq!(msg.rid, 1);
        assert_eq!(msg.err.code, Some(400));
        assert!(msg.err.msg.as_deref().unwrap().contains("initial margin"));
    }

    #[rstest]
    fn test_load_order_list_response_from_file() {
        let json = include_str!("../../test_data/ws_order_list_response.json");
        let msg: AxWsListResponse = serde_json::from_str(json).unwrap();
        assert_eq!(msg.rid, 0);
        assert_eq!(msg.res.li, "01KCQM-4WP1-0000");
        assert!(msg.res.o.is_none());
    }

    #[rstest]
    fn test_load_order_list_response_with_orders_from_file() {
        let json = include_str!("../../test_data/ws_order_list_response_with_orders.json");
        let msg: AxWsListResponse = serde_json::from_str(json).unwrap();
        assert_eq!(msg.rid, 0);
        assert_eq!(msg.res.li, "01KCQM-4WP1-0000");
        let orders = msg.res.o.unwrap();
        assert_eq!(orders.len(), 2);
        assert_eq!(orders[0].oid, "O-01KF4QM3VVJEDH98ZVNS1PCSBB");
        assert_eq!(orders[1].oid, "O-01KF4QM3K9FJZWYA02JF9Y1FJA");
    }

    #[derive(Debug, PartialEq, Eq)]
    enum FrameKind {
        Error,
        ListResponse,
        AcknowledgedEvent,
        PlaceResponse,
        CancelResponse,
        OpenOrdersResponse,
    }

    fn classify(frame: &AxOrdersWsFrame) -> FrameKind {
        match frame {
            AxOrdersWsFrame::Error(_) => FrameKind::Error,
            AxOrdersWsFrame::Response(AxWsOrderResponse::List(_)) => FrameKind::ListResponse,
            AxOrdersWsFrame::Response(AxWsOrderResponse::PlaceOrder(_)) => FrameKind::PlaceResponse,
            AxOrdersWsFrame::Response(AxWsOrderResponse::CancelOrder(_)) => {
                FrameKind::CancelResponse
            }
            AxOrdersWsFrame::Response(AxWsOrderResponse::OpenOrders(_)) => {
                FrameKind::OpenOrdersResponse
            }
            AxOrdersWsFrame::Event(e) => match **e {
                AxWsOrderEvent::Acknowledged(_) => FrameKind::AcknowledgedEvent,
                _ => panic!("unexpected event variant"),
            },
        }
    }

    #[rstest]
    #[case::error(
        include_str!("../../test_data/ws_order_error_response.json"),
        FrameKind::Error,
    )]
    #[case::list(
        include_str!("../../test_data/ws_order_list_response.json"),
        FrameKind::ListResponse,
    )]
    #[case::acknowledged_event(
        include_str!("../../test_data/ws_order_acknowledged.json"),
        FrameKind::AcknowledgedEvent,
    )]
    #[case::place_response(
        include_str!("../../test_data/ws_order_place_response.json"),
        FrameKind::PlaceResponse,
    )]
    #[case::cancel_response(
        include_str!("../../test_data/ws_order_cancel_response.json"),
        FrameKind::CancelResponse,
    )]
    #[case::open_orders(
        include_str!("../../test_data/ws_order_open_orders_response.json"),
        FrameKind::OpenOrdersResponse,
    )]
    fn test_parse_order_message_variants(#[case] json: &str, #[case] expected: FrameKind) {
        let msg = parse_order_message(json).expect("should parse");
        assert_eq!(classify(&msg), expected);
    }
    #[rstest]
    fn test_ticker_missing_prices_remain_absent() {
        let mut value: serde_json::Value = serde_json::from_str(include_str!(
            "../../test_data/ws_md_ticker_null_prices.json"
        ))
        .unwrap();

        for field in ["p", "o", "l", "h"] {
            value.as_object_mut().unwrap().remove(field);
        }

        let ticker: AxMdTicker = serde_json::from_value(value).unwrap();
        assert_eq!(
            (ticker.p, ticker.o, ticker.l, ticker.h),
            (None, None, None, None)
        );
        assert_eq!(ticker.m, Some(dec!(716.38)));
    }

    #[rstest]
    #[case(include_str!("../../test_data/captured/open-reject.json"))]
    #[case(include_str!("../../test_data/captured/open-backoff.json"))]
    #[case(include_str!("../../test_data/captured/open-top.json"))]
    #[case(include_str!("../../test_data/captured/open-inactive.json"))]
    fn test_ws_order_preserves_captured_metadata(#[case] raw: &str) {
        let response: serde_json::Value = serde_json::from_str(raw).unwrap();
        for value in response["orders"].as_array().unwrap() {
            let order: AxWsOrder = serde_json::from_value(value.clone()).unwrap();
            let actual = serde_json::to_value(order).unwrap();

            for field in ["aid", "po", "rb", "ts", "tn", "oid", "q", "xq", "rq"] {
                assert_eq!(actual[field], value[field], "{field}");
            }
        }
    }
}
