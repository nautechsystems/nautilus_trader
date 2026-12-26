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

//! Data models for Kraken WebSocket v2 API messages.

use jiff::Timestamp;
#[cfg(test)]
use nautilus_core::string::secret::REDACTED;
use nautilus_core::string::secret::SecretString;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::{Value, value::RawValue};
use ustr::Ustr;

use super::enums::{
    KrakenExecType, KrakenLiquidityInd, KrakenWsChannel, KrakenWsMessageType, KrakenWsMethod,
    KrakenWsOrderStatus,
};
use crate::{
    common::{
        enums::{KrakenOrderSide, KrakenOrderType, KrakenSpotTrigger, KrakenTimeInForce},
        serialization::{decimal, optional_decimal},
    },
    websocket::spot_v2::level_3::messages::{KrakenL3Snapshot, KrakenL3UpdateData},
};

/// Output message types from the Kraken Spot v2 WebSocket handler.
#[derive(Clone, Debug)]
pub enum KrakenSpotWsMessage {
    Ticker(Vec<KrakenWsTickerData>),
    Trade(Vec<KrakenWsTradeData>),
    Book {
        data: Vec<KrakenWsBookData>,
        is_snapshot: bool,
    },
    Ohlc(Vec<KrakenWsOhlcData>),
    Instrument {
        pairs: Vec<KrakenWsInstrumentPair>,
        is_snapshot: bool,
    },
    Execution {
        data: Vec<KrakenWsExecutionData>,
        is_snapshot: bool,
    },
    OrderResponse(KrakenWsOrderResponse),
    L3Snapshot(KrakenL3Snapshot),
    L3Update(KrakenL3UpdateData),
    /// The venue's answer to a `subscribe` request, confirmation or rejection.
    ///
    /// `req_id` matches the request the client sent; `symbol` is the pair a rejection names at
    /// the top level and `error` the venue's reason.
    SubscriptionAck {
        req_id: Option<u64>,
        symbol: Option<Ustr>,
        success: bool,
        error: Option<String>,
    },
    Reconnected,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsRequest {
    pub method: KrakenWsMethod,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub params: Option<KrakenWsParams>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<u64>,
}

/// Parameters for a Kraken WebSocket request, covering both channel subscriptions and order methods.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KrakenWsParams {
    /// Parameters for subscribe/unsubscribe channel requests.
    Channel(KrakenWsChannelParams),
    /// Parameters for the `add_order` method.
    AddOrder(KrakenWsAddOrderParams),
    /// Parameters for the `amend_order` method.
    AmendOrder(KrakenWsAmendOrderParams),
    /// Parameters for the `cancel_order` method.
    CancelOrder(KrakenWsCancelOrderParams),
    /// Parameters for the `batch_add` method.
    BatchAdd(KrakenWsBatchAddParams),
}

/// Parameters for channel subscribe/unsubscribe requests.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsChannelParams {
    /// Channel to subscribe or unsubscribe.
    pub channel: KrakenWsChannel,
    /// Symbols to subscribe for (market data channels).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<Vec<Ustr>>,
    /// Whether to receive a snapshot on subscribe.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<bool>,
    /// Order book depth (book channel only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub depth: Option<u32>,
    /// OHLC interval in minutes (ohlc channel only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interval: Option<u32>,
    /// Event trigger filter (ticker channel, e.g. `"bbo"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_trigger: Option<String>,
    /// Authentication token (private channels).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<SecretString>,
    /// Whether to include a snapshot of open orders (executions channel).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snap_orders: Option<bool>,
    /// Whether to include a snapshot of recent trades (executions channel).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snap_trades: Option<bool>,
    /// Whether to include tokenized assets (xStocks) on the instrument channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_tokenized_assets: Option<bool>,
}

/// Parameters for the `add_order` WebSocket method.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsAddOrderParams {
    /// Order type (limit, market, etc.).
    pub order_type: KrakenOrderType,
    /// Order side (buy or sell).
    pub side: KrakenOrderSide,
    /// Order quantity in base currency.
    #[serde(with = "decimal")]
    pub order_qty: Decimal,
    /// Trading pair symbol (e.g. `"BTC/USD"`).
    pub symbol: String,
    /// Authentication token.
    pub token: SecretString,
    /// Limit price (required for limit orders).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub limit_price: Option<Decimal>,
    /// Time in force policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<KrakenTimeInForce>,
    /// Expiration timestamp for `GoodTilDate` orders. Required by Kraken whenever
    /// `time_in_force = GTD`. An RFC3339 timestamp in whole seconds with a `Z` suffix
    /// (`"2026-12-31T23:59:59Z"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expire_time: Option<String>,
    /// Client-assigned order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cl_ord_id: Option<String>,
    /// Whether the order must be a passive post-only order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_only: Option<bool>,
    /// Whether the order may only reduce an existing position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    /// Trigger parameters for stop/take-profit orders.
    #[serde(
        rename = "triggers",
        alias = "trigger",
        skip_serializing_if = "Option::is_none"
    )]
    pub trigger: Option<KrakenWsTriggerParams>,
    /// Leverage multiplier for margin orders; omit for non-margin (cash) orders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leverage: Option<u16>,
    /// Conditional close order attached to the parent order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub conditional: Option<KrakenWsConditionalParams>,
}

/// Parameters for the `amend_order` WebSocket method.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsAmendOrderParams {
    /// Authentication token.
    pub token: SecretString,
    /// Kraken order ID to amend (preferred over `cl_ord_id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Client-assigned order ID to amend (used when `order_id` is unavailable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cl_ord_id: Option<String>,
    /// New order quantity (replaces the existing quantity).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub order_qty: Option<Decimal>,
    /// New limit price.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub limit_price: Option<Decimal>,
    /// New trigger price (for conditional orders).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub trigger_price: Option<Decimal>,
}

/// Parameters for the `cancel_order` WebSocket method.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsCancelOrderParams {
    /// Authentication token.
    pub token: SecretString,
    /// One or more Kraken order IDs to cancel (preferred over `cl_ord_id`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<Vec<String>>,
    /// One or more client-assigned order IDs to cancel (used when `order_id` is unavailable).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cl_ord_id: Option<Vec<String>>,
}

/// Parameters for the `batch_add` WebSocket method.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsBatchAddParams {
    /// Trading pair symbol shared by all orders in the batch.
    pub symbol: String,
    /// List of orders to submit.
    pub orders: Vec<KrakenWsBatchAddOrder>,
    /// Authentication token.
    pub token: SecretString,
}

/// A single order entry within a `batch_add` request.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsBatchAddOrder {
    /// Order type.
    pub order_type: KrakenOrderType,
    /// Order side.
    pub side: KrakenOrderSide,
    /// Order quantity.
    #[serde(with = "decimal")]
    pub order_qty: Decimal,
    /// Limit price (required for limit orders).
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub limit_price: Option<Decimal>,
    /// Client-assigned order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cl_ord_id: Option<String>,
    /// Time in force policy.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<KrakenTimeInForce>,
    /// Expiration timestamp for `GoodTilDate` legs. Required by Kraken whenever
    /// `time_in_force = GTD`. An RFC3339 timestamp in whole seconds with a `Z` suffix
    /// (`"2026-12-31T23:59:59Z"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expire_time: Option<String>,
    /// Whether the order must be a passive post-only order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_only: Option<bool>,
    /// Whether the order may only reduce an existing position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    /// Leverage multiplier for margin orders; omit for non-margin (cash) orders.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leverage: Option<u16>,
    /// Trigger parameters for stop-loss and take-profit order types.
    #[serde(
        rename = "triggers",
        alias = "trigger",
        skip_serializing_if = "Option::is_none"
    )]
    pub trigger: Option<KrakenWsTriggerParams>,
}

/// Trigger parameters for stop/take-profit order types.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsTriggerParams {
    /// Reference price for the trigger.
    pub reference: KrakenSpotTrigger,
    /// Trigger price level.
    #[serde(with = "decimal")]
    pub price: Decimal,
    /// Price direction for the trigger (above or below).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_type: Option<String>,
}

/// Conditional close order attached to a parent order.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsConditionalParams {
    /// Order type for the conditional leg.
    pub order_type: KrakenOrderType,
    /// Limit price for the conditional leg.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub limit_price: Option<Decimal>,
    /// Stop price for the conditional leg.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub trigger_price: Option<Decimal>,
}

/// Response envelope for order-method WebSocket responses.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsOrderResponse {
    /// The method that triggered this response.
    pub method: KrakenWsMethod,
    /// Echo of the request ID (only present when the client sent one).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<u64>,
    /// Whether the request succeeded.
    pub success: bool,
    /// ISO 8601 timestamp when the request was received.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in: Option<String>,
    /// ISO 8601 timestamp when the response was sent.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_out: Option<String>,
    /// Error message when `success` is `false`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Result payload when `success` is `true`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<KrakenWsOrderResponseResult>,
}

/// Wire shapes for order-method results.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged)]
pub enum KrakenWsOrderResponseResult {
    /// Kraken's `batch_add` result, including an empty array.
    Batch(Vec<KrakenWsBatchOrderAck>),
    /// Single-order result or legacy batch result with nested `orders`.
    Order(KrakenWsOrderResult),
}

impl KrakenWsOrderResponseResult {
    pub(crate) fn order(&self) -> Option<&KrakenWsOrderResult> {
        match self {
            Self::Order(result) => Some(result),
            Self::Batch(_) => None,
        }
    }
}

/// Object-shaped result for an order-method response.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsOrderResult {
    /// Kraken-assigned order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Client-assigned order ID echoed back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cl_ord_id: Option<String>,
    /// Integer user reference echoed back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_userref: Option<i64>,
    /// Non-fatal warnings associated with the order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub warning: Option<Vec<String>>,
    /// Per-order results for `batch_add` responses.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub orders: Option<Vec<KrakenWsBatchOrderResult>>,
}

/// Per-order outcome in a legacy `batch_add` result object.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsBatchOrderResult {
    /// Whether this individual order succeeded.
    pub success: bool,
    /// Kraken-assigned order ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Client-assigned order ID echoed back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cl_ord_id: Option<String>,
    /// Error message (present when `success` is `false`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// Per-order acknowledgment in Kraken's `batch_add` result array.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsBatchOrderAck {
    /// Kraken-assigned order ID when available.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    /// Client-assigned order ID echoed back.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cl_ord_id: Option<String>,
    /// Error detail when present.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "method")]
pub enum KrakenWsResponse {
    #[serde(rename = "pong")]
    Pong(KrakenWsPong),
    #[serde(rename = "subscribe")]
    Subscribe(KrakenWsSubscribeResponse),
    #[serde(rename = "unsubscribe")]
    Unsubscribe(KrakenWsUnsubscribeResponse),
    #[serde(other)]
    Other,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsPong {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsSubscribeResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<u64>,
    /// The pair a rejection names at the top level; a confirmation carries it in `result`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<Ustr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<KrakenWsSubscriptionResult>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsUnsubscribeResponse {
    pub success: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<u64>,
    /// The pair a rejection names at the top level.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub symbol: Option<Ustr>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsSubscriptionResult {
    pub channel: KrakenWsChannel,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snapshot: Option<bool>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsMessage {
    pub channel: KrakenWsChannel,
    #[serde(rename = "type")]
    pub event_type: KrakenWsMessageType,
    pub data: Vec<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<Ustr>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub timestamp: Option<Timestamp>,
}

#[derive(Clone, Debug, Deserialize)]
pub(crate) struct KrakenWsRawMessage {
    pub channel: KrakenWsChannel,
    #[serde(rename = "type")]
    pub event_type: KrakenWsMessageType,
    pub data: Vec<Box<RawValue>>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsTickerData {
    pub symbol: Ustr,
    #[serde(with = "decimal")]
    pub bid: Decimal,
    #[serde(with = "decimal")]
    pub bid_qty: Decimal,
    #[serde(with = "decimal")]
    pub ask: Decimal,
    #[serde(with = "decimal")]
    pub ask_qty: Decimal,
    #[serde(with = "decimal")]
    pub last: Decimal,
    #[serde(with = "decimal")]
    pub volume: Decimal,
    #[serde(with = "decimal")]
    pub vwap: Decimal,
    #[serde(with = "decimal")]
    pub low: Decimal,
    #[serde(with = "decimal")]
    pub high: Decimal,
    #[serde(with = "decimal")]
    pub change: Decimal,
    #[serde(with = "decimal")]
    pub change_pct: Decimal,
    pub timestamp: Timestamp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsTradeData {
    pub symbol: Ustr,
    pub side: KrakenOrderSide,
    #[serde(with = "decimal")]
    pub price: Decimal,
    #[serde(with = "decimal")]
    pub qty: Decimal,
    pub ord_type: KrakenOrderType,
    pub trade_id: i64,
    pub timestamp: Timestamp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsBookData {
    pub symbol: Ustr,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bids: Option<Vec<KrakenWsBookLevel>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub asks: Option<Vec<KrakenWsBookLevel>>,
    pub checksum: Option<u32>,
    pub timestamp: Timestamp,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsBookLevel {
    #[serde(with = "decimal")]
    pub price: Decimal,
    #[serde(with = "decimal")]
    pub qty: Decimal,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsOhlcData {
    pub symbol: Ustr,
    pub interval: u32,
    pub interval_begin: Timestamp,
    #[serde(with = "decimal")]
    pub open: Decimal,
    #[serde(with = "decimal")]
    pub high: Decimal,
    #[serde(with = "decimal")]
    pub low: Decimal,
    #[serde(with = "decimal")]
    pub close: Decimal,
    #[serde(with = "decimal")]
    pub volume: Decimal,
    #[serde(with = "decimal")]
    pub vwap: Decimal,
    pub trades: i64,
}

/// Execution message from the Kraken executions channel.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsExecutionData {
    /// Execution type.
    pub exec_type: KrakenExecType,
    /// Kraken order ID.
    pub order_id: String,
    /// Client order ID (if provided when order was submitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cl_ord_id: Option<String>,
    /// Trading pair symbol.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub symbol: Option<String>,
    /// Order side.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub side: Option<KrakenOrderSide>,
    /// Order type.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_type: Option<KrakenOrderType>,
    /// Order quantity.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub order_qty: Option<Decimal>,
    /// Displayed quantity of an iceberg order.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub display_qty: Option<Decimal>,
    /// Limit price.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub limit_price: Option<Decimal>,
    /// Order status.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_status: Option<KrakenWsOrderStatus>,
    /// Cumulative filled quantity.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub cum_qty: Option<Decimal>,
    /// Cumulative cost.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub cum_cost: Option<Decimal>,
    /// Average fill price.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub avg_price: Option<Decimal>,
    /// Time in force.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<KrakenTimeInForce>,
    /// Expiration time for a good-till-date order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expire_time: Option<Timestamp>,
    /// Post only flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub post_only: Option<bool>,
    /// Reduce only flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    /// Trigger of a stop, take-profit or trailing order.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub triggers: Option<KrakenWsExecutionTriggers>,
    /// Event timestamp.
    pub timestamp: Timestamp,
    /// Execution/trade ID.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exec_id: Option<String>,
    /// Last fill quantity.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub last_qty: Option<Decimal>,
    /// Last fill price.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub last_price: Option<Decimal>,
    /// Trade cost.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub cost: Option<Decimal>,
    /// Liquidity indicator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub liquidity_ind: Option<KrakenLiquidityInd>,
    /// Fees array.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub fees: Option<Vec<KrakenWsFee>>,
    /// Fee in USD equivalent.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub fee_usd_equiv: Option<Decimal>,
    /// Cancel reason (when `exec_type` is Canceled/Expired).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Trigger of a stop, take-profit or trailing order on an executions frame. A frame after the
/// order's first can carry only some of these fields.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KrakenWsExecutionTriggers {
    /// Reference price the trigger tracks, as Kraken names it (`last` or `index`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reference: Option<String>,
    /// Trigger price, in the units `price_type` names.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub price: Option<Decimal>,
    /// `static` for a market price; `pct` and `quote` are offsets from the reference price.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price_type: Option<String>,
}

/// Fee information from execution messages.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct KrakenWsFee {
    /// Fee asset.
    pub asset: String,
    /// Fee quantity.
    #[serde(with = "decimal")]
    pub qty: Decimal,
}

/// Payload of a Kraken Spot v2 `instrument` channel snapshot or update.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct KrakenWsInstrumentData {
    #[serde(default)]
    pub pairs: Vec<KrakenWsInstrumentPair>,
}

/// Pair entry from the Kraken Spot v2 `instrument` channel.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KrakenWsInstrumentPair {
    pub symbol: Ustr,
    #[serde(default)]
    pub price_precision: Option<u8>,
    #[serde(default)]
    pub ws_display_price_precision: Option<u8>,
    #[serde(default)]
    pub qty_precision: Option<u8>,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        with = "optional_decimal"
    )]
    pub qty_increment: Option<Decimal>,
}

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use rust_decimal_macros::dec;

    use super::*;

    #[rstest]
    fn test_private_request_debug_redacts_tokens() {
        let channel = KrakenWsChannelParams {
            channel: KrakenWsChannel::Executions,
            symbol: None,
            snapshot: None,
            depth: None,
            interval: None,
            event_trigger: None,
            token: Some(SecretString::from("channel-token-value")),
            snap_orders: Some(true),
            snap_trades: Some(true),
            include_tokenized_assets: None,
        };

        let cancel = KrakenWsCancelOrderParams {
            token: SecretString::from("cancel-token-value"),
            order_id: Some(vec!["ORDER-1".to_string()]),
            cl_ord_id: None,
        };

        let channel_json = serde_json::to_value(&channel).unwrap();
        let cancel_json = serde_json::to_value(&cancel).unwrap();
        let formatted = format!("{channel:?} {cancel:?}");

        assert_eq!(channel_json["token"], "channel-token-value");
        assert_eq!(cancel_json["token"], "cancel-token-value");
        assert_eq!(formatted.matches(REDACTED).count(), 2);
        assert!(!formatted.contains("channel-token-value"));
        assert!(!formatted.contains("cancel-token-value"));
    }

    fn load_test_data(filename: &str) -> String {
        let path = format!("test_data/{filename}");
        std::fs::read_to_string(&path)
            .unwrap_or_else(|e| panic!("Failed to load test data from {path}: {e}"))
    }

    #[rstest]
    fn test_parse_subscribe_response() {
        let data = load_test_data("ws_subscribe_response.json");
        let response: KrakenWsResponse =
            serde_json::from_str(&data).expect("Failed to parse subscribe response");

        match response {
            KrakenWsResponse::Subscribe(sub) => {
                assert!(sub.success);
                assert_eq!(sub.req_id, Some(1));
                assert!(sub.result.is_some());
                let result = sub.result.unwrap();
                assert_eq!(result.channel, KrakenWsChannel::Ticker);
            }
            _ => panic!("Expected Subscribe response"),
        }
    }

    /// A rejected subscribe names the pair at the top level, next to the error and the request id.
    #[rstest]
    fn test_parse_subscribe_rejection_names_the_symbol() {
        let data = r#"{"error":"Currency pair not supported BOGUS/NOPE","method":"subscribe","req_id":7,"success":false,"symbol":"BOGUS/NOPE","time_in":"2024-01-01T00:00:00.000000Z","time_out":"2024-01-01T00:00:00.000100Z"}"#;
        let response: KrakenWsResponse =
            serde_json::from_str(data).expect("Failed to parse subscribe rejection");

        let KrakenWsResponse::Subscribe(sub) = response else {
            panic!("Expected Subscribe response");
        };

        assert!(!sub.success);
        assert_eq!(sub.req_id, Some(7));
        assert_eq!(sub.symbol, Some(Ustr::from("BOGUS/NOPE")));
        assert_eq!(
            sub.error.as_deref(),
            Some("Currency pair not supported BOGUS/NOPE")
        );
        assert!(sub.result.is_none());
    }

    #[rstest]
    fn test_parse_pong() {
        let data = load_test_data("ws_pong.json");
        let response: KrakenWsResponse = serde_json::from_str(&data).expect("Failed to parse pong");
        match response {
            KrakenWsResponse::Pong(pong) => {
                assert_eq!(pong.req_id, Some(42));
            }
            _ => panic!("Expected Pong response"),
        }
    }

    #[rstest]
    fn test_parse_ticker_snapshot() {
        let data = load_test_data("ws_ticker_snapshot.json");
        let message: KrakenWsRawMessage =
            serde_json::from_str(&data).expect("Failed to parse ticker snapshot");

        assert_eq!(message.channel, KrakenWsChannel::Ticker);
        assert_eq!(message.event_type, KrakenWsMessageType::Snapshot);
        assert!(!message.data.is_empty());

        let ticker: KrakenWsTickerData =
            serde_json::from_str(message.data[0].get()).expect("Failed to parse ticker data");
        assert_eq!(ticker.symbol, "BTC/USD");
        assert_eq!(ticker.bid, dec!(105944.20));
        assert_eq!(ticker.ask, dec!(105944.30));
        assert_eq!(ticker.last, dec!(105899.40));
        assert_eq!(ticker.timestamp.as_nanosecond(), 1_671_960_659_123_456_000);
    }

    #[rstest]
    fn test_optional_decimal_fields_default_when_missing() {
        let execution: KrakenWsExecutionData = serde_json::from_str(&load_test_data(
            "ws_execution_missing_optional_decimals.json",
        ))
        .unwrap();
        let amend: KrakenWsAmendOrderParams = serde_json::from_str(&load_test_data(
            "ws_amend_order_missing_optional_decimals.json",
        ))
        .unwrap();

        assert_eq!(
            (
                execution.order_qty,
                execution.limit_price,
                execution.cum_qty,
                execution.cum_cost,
                execution.avg_price,
                execution.last_qty,
                execution.last_price,
                execution.cost,
                execution.fee_usd_equiv,
            ),
            (None, None, None, None, None, None, None, None, None)
        );
        assert_eq!(
            (amend.order_qty, amend.limit_price, amend.trigger_price),
            (None, None, None)
        );
    }

    /// An executions frame decodes whichever trigger fields it states, and a `reference` outside
    /// Kraken's catalog decodes rather than failing the frame.
    #[rstest]
    fn test_execution_frame_decodes_partial_triggers() {
        let messages: Vec<KrakenWsRawMessage> =
            serde_json::from_str(&load_test_data("ws_executions_external_orders.json")).unwrap();

        let execution = |index: usize| -> KrakenWsExecutionData {
            serde_json::from_str(messages[index].data[0].get()).unwrap()
        };

        let fields = |triggers: KrakenWsExecutionTriggers| {
            (triggers.reference, triggers.price, triggers.price_type)
        };

        assert_eq!(
            fields(execution(0).triggers.unwrap()),
            (
                Some("last".to_string()),
                Some(dec!(0.9121)),
                Some("static".to_string())
            )
        );
        assert_eq!(fields(execution(1).triggers.unwrap()), (None, None, None));
        assert_eq!(fields(execution(4).triggers.unwrap()), (None, None, None));
        assert!(execution(5).triggers.is_none());

        let mut unknown: Value = serde_json::from_str(messages[0].data[0].get()).unwrap();
        unknown["triggers"]["reference"] = Value::from("mark");
        let execution: KrakenWsExecutionData = serde_json::from_str(&unknown.to_string()).unwrap();
        assert_eq!(
            execution.triggers.unwrap().reference.as_deref(),
            Some("mark")
        );
    }

    #[rstest]
    fn test_parse_trade_update() {
        let data = load_test_data("ws_trade_update.json");
        let message: KrakenWsRawMessage =
            serde_json::from_str(&data).expect("Failed to parse trade update");

        assert_eq!(message.channel, KrakenWsChannel::Trade);
        assert_eq!(message.event_type, KrakenWsMessageType::Update);
        assert_eq!(message.data.len(), 2);

        let trade: KrakenWsTradeData =
            serde_json::from_str(message.data[0].get()).expect("Failed to parse trade data");
        assert_eq!(trade.symbol, "BTC/USD");
        assert_eq!(trade.price, dec!(105944.20));
        assert_eq!(trade.qty, dec!(0.00027625));
        assert!(trade.trade_id > 0);
    }

    #[rstest]
    fn test_parse_book_snapshot() {
        let data = load_test_data("ws_book_snapshot.json");
        let message: KrakenWsRawMessage =
            serde_json::from_str(&data).expect("Failed to parse book snapshot");

        assert_eq!(message.channel, KrakenWsChannel::Book);
        assert_eq!(message.event_type, KrakenWsMessageType::Snapshot);

        let book: KrakenWsBookData =
            serde_json::from_str(message.data[0].get()).expect("Failed to parse book data");
        assert_eq!(book.symbol, "BTC/USD");
        assert!(book.bids.is_some());
        assert!(book.asks.is_some());
        assert!(book.checksum.is_some());
        assert_eq!(book.timestamp.as_nanosecond(), 1_696_613_755_440_295_000);

        let bids = book.bids.unwrap();
        assert_eq!(bids.len(), 10);
        assert_eq!(bids[0].price, dec!(45283.5));
        assert_eq!(bids[0].qty, dec!(0.10000000));
    }

    #[rstest]
    fn test_parse_book_update() {
        let data = load_test_data("ws_book_update.json");
        let message: KrakenWsRawMessage =
            serde_json::from_str(&data).expect("Failed to parse book update");

        assert_eq!(message.channel, KrakenWsChannel::Book);
        assert_eq!(message.event_type, KrakenWsMessageType::Update);

        let book: KrakenWsBookData =
            serde_json::from_str(message.data[0].get()).expect("Failed to parse book data");
        assert_eq!(book.timestamp.as_nanosecond(), 1_696_613_755_440_295_000);
        assert!(book.checksum.is_some());
    }

    #[rstest]
    fn test_parse_ohlc_update() {
        let data = load_test_data("ws_ohlc_update.json");
        let message: KrakenWsRawMessage =
            serde_json::from_str(&data).expect("Failed to parse OHLC update");

        assert_eq!(message.channel, KrakenWsChannel::Ohlc);
        assert_eq!(message.event_type, KrakenWsMessageType::Update);

        let ohlc: KrakenWsOhlcData =
            serde_json::from_str(message.data[0].get()).expect("Failed to parse OHLC data");
        assert_eq!(ohlc.symbol, "BTC/USD");
        assert_eq!(ohlc.open, dec!(106038.2));
        assert_eq!(ohlc.high, dec!(106044.3));
        assert_eq!(ohlc.low, dec!(106038.1));
        assert_eq!(ohlc.close, dec!(106040.1));
        assert_eq!(ohlc.interval, 1);
        assert!(ohlc.trades > 0);
    }

    #[rstest]
    fn test_serialize_add_order_request() {
        let request = KrakenWsRequest {
            method: KrakenWsMethod::AddOrder,
            params: Some(KrakenWsParams::AddOrder(KrakenWsAddOrderParams {
                order_type: KrakenOrderType::Limit,
                side: KrakenOrderSide::Buy,
                order_qty: dec!(0.01),
                symbol: "BTC/USD".to_string(),
                limit_price: Some(dec!(30000.0)),
                time_in_force: Some(KrakenTimeInForce::GoodTilCancelled),
                expire_time: None,
                cl_ord_id: Some("O-20260505-000001".to_string()),
                post_only: Some(true),
                reduce_only: None,
                leverage: None,
                trigger: None,
                conditional: None,
                token: SecretString::from("TESTTOKEN"),
            })),
            req_id: Some(42),
        };

        let serialized = serde_json::to_string(&request).expect("Failed to serialize");
        let expected: serde_json::Value =
            serde_json::from_str(&load_test_data("ws_add_order_request.json"))
                .expect("Failed to parse fixture");
        let actual: serde_json::Value =
            serde_json::from_str(&serialized).expect("Failed to parse serialized");
        assert_eq!(actual, expected);
    }

    #[rstest]
    fn test_serialize_add_order_request_preserves_decimal_precision() {
        let request = KrakenWsAddOrderParams {
            order_type: KrakenOrderType::Limit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.1234567890123456789012345678),
            symbol: "BTC/USD".to_string(),
            token: SecretString::from("TESTTOKEN"),
            limit_price: Some(dec!(123456789.123456789)),
            time_in_force: None,
            expire_time: None,
            cl_ord_id: None,
            post_only: None,
            reduce_only: None,
            leverage: None,
            trigger: None,
            conditional: None,
        };

        let serialized = serde_json::to_string(&request).unwrap();

        assert!(serialized.contains("\"order_qty\":0.1234567890123456789012345678"));
        assert!(serialized.contains("\"limit_price\":123456789.123456789"));
    }

    #[rstest]
    fn test_serialize_amend_order_request() {
        let request = KrakenWsRequest {
            method: KrakenWsMethod::AmendOrder,
            params: Some(KrakenWsParams::AmendOrder(KrakenWsAmendOrderParams {
                order_id: Some("OABCDE-12345-FGHIJ".to_string()),
                cl_ord_id: None,
                order_qty: Some(dec!(0.005)),
                limit_price: None,
                trigger_price: None,
                token: SecretString::from("TESTTOKEN"),
            })),
            req_id: Some(43),
        };

        let serialized = serde_json::to_string(&request).expect("Failed to serialize");
        let expected: serde_json::Value =
            serde_json::from_str(&load_test_data("ws_amend_order_request.json"))
                .expect("Failed to parse fixture");
        let actual: serde_json::Value =
            serde_json::from_str(&serialized).expect("Failed to parse serialized");
        assert_eq!(actual, expected);
    }

    #[rstest]
    fn test_serialize_cancel_order_request() {
        let request = KrakenWsRequest {
            method: KrakenWsMethod::CancelOrder,
            params: Some(KrakenWsParams::CancelOrder(KrakenWsCancelOrderParams {
                order_id: Some(vec!["OABCDE-12345-FGHIJ".to_string()]),
                cl_ord_id: None,
                token: SecretString::from("TESTTOKEN"),
            })),
            req_id: Some(44),
        };

        let serialized = serde_json::to_string(&request).expect("Failed to serialize");
        let expected: serde_json::Value =
            serde_json::from_str(&load_test_data("ws_cancel_order_request.json"))
                .expect("Failed to parse fixture");
        let actual: serde_json::Value =
            serde_json::from_str(&serialized).expect("Failed to parse serialized");
        assert_eq!(actual, expected);
    }

    #[rstest]
    fn test_serialize_batch_add_request() {
        let request = KrakenWsRequest {
            method: KrakenWsMethod::BatchAdd,
            params: Some(KrakenWsParams::BatchAdd(KrakenWsBatchAddParams {
                symbol: "BTC/USD".to_string(),
                orders: vec![
                    KrakenWsBatchAddOrder {
                        order_type: KrakenOrderType::Limit,
                        side: KrakenOrderSide::Buy,
                        order_qty: dec!(0.01),
                        limit_price: Some(dec!(30000.0)),
                        cl_ord_id: Some("O-A".to_string()),
                        time_in_force: None,
                        expire_time: None,
                        post_only: None,
                        reduce_only: None,
                        leverage: None,
                        trigger: None,
                    },
                    KrakenWsBatchAddOrder {
                        order_type: KrakenOrderType::Limit,
                        side: KrakenOrderSide::Sell,
                        order_qty: dec!(0.01),
                        limit_price: Some(dec!(31000.0)),
                        cl_ord_id: Some("O-B".to_string()),
                        time_in_force: None,
                        expire_time: None,
                        post_only: None,
                        reduce_only: None,
                        leverage: None,
                        trigger: None,
                    },
                ],
                token: SecretString::from("TESTTOKEN"),
            })),
            req_id: Some(45),
        };

        let serialized = serde_json::to_string(&request).expect("Failed to serialize");
        let expected: serde_json::Value =
            serde_json::from_str(&load_test_data("ws_batch_add_request.json"))
                .expect("Failed to parse fixture");
        let actual: serde_json::Value =
            serde_json::from_str(&serialized).expect("Failed to parse serialized");
        assert_eq!(actual, expected);
    }

    #[rstest]
    fn test_add_order_params_serializes_expire_time_for_gtd() {
        let params = KrakenWsAddOrderParams {
            order_type: KrakenOrderType::Limit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.01),
            symbol: "BTC/USD".to_string(),
            token: SecretString::from("TKN"),
            limit_price: Some(dec!(30000.0)),
            time_in_force: Some(KrakenTimeInForce::GoodTilDate),
            expire_time: Some("2026-12-31T23:59:59Z".to_string()),
            cl_ord_id: None,
            post_only: None,
            reduce_only: None,
            leverage: None,
            trigger: None,
            conditional: None,
        };

        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&params).expect("serialize"))
                .expect("json");

        assert_eq!(value["time_in_force"], "GTD");
        assert_eq!(value["expire_time"], "2026-12-31T23:59:59Z");
    }

    #[rstest]
    fn test_add_order_params_omits_expire_time_when_absent() {
        let params = KrakenWsAddOrderParams {
            order_type: KrakenOrderType::Limit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.01),
            symbol: "BTC/USD".to_string(),
            token: SecretString::from("TKN"),
            limit_price: Some(dec!(30000.0)),
            time_in_force: None,
            expire_time: None,
            cl_ord_id: None,
            post_only: None,
            reduce_only: None,
            leverage: None,
            trigger: None,
            conditional: None,
        };

        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&params).expect("serialize"))
                .expect("json");

        assert!(value.get("expire_time").is_none());
    }

    #[rstest]
    fn test_batch_add_order_serializes_leverage_and_trigger() {
        let order = KrakenWsBatchAddOrder {
            order_type: KrakenOrderType::StopLossLimit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.01),
            limit_price: Some(dec!(31000.0)),
            cl_ord_id: Some("O-CONDITIONAL".to_string()),
            time_in_force: None,
            expire_time: None,
            post_only: None,
            reduce_only: None,
            leverage: Some(2),
            trigger: Some(KrakenWsTriggerParams {
                reference: KrakenSpotTrigger::Last,
                price: dec!(30500.0),
                price_type: None,
            }),
        };

        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&order).expect("serialize")).expect("json");

        assert_eq!(
            value["leverage"], 2,
            "leverage must be serialized for margin batch legs",
        );
        assert!(
            value.get("triggers").is_some(),
            "triggers must be serialized for conditional batch legs",
        );
        assert!(
            value.get("trigger").is_none(),
            "deprecated trigger field must not be serialized",
        );
        assert_eq!(value["triggers"]["reference"], "last");
        assert_eq!(value["triggers"]["price"].to_string(), "30500.0");
    }

    #[rstest]
    fn test_batch_add_order_omits_leverage_and_trigger_when_absent() {
        let order = KrakenWsBatchAddOrder {
            order_type: KrakenOrderType::Limit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(0.01),
            limit_price: Some(dec!(30000.0)),
            cl_ord_id: Some("O-PLAIN".to_string()),
            time_in_force: None,
            expire_time: None,
            post_only: None,
            reduce_only: None,
            leverage: None,
            trigger: None,
        };

        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&order).expect("serialize")).expect("json");

        assert!(
            value.get("leverage").is_none(),
            "leverage must be omitted when None"
        );
        assert!(
            value.get("triggers").is_none(),
            "triggers must be omitted when None"
        );
        assert!(
            value.get("trigger").is_none(),
            "trigger must be omitted when None"
        );
    }

    #[rstest]
    fn test_add_order_serializes_triggers_for_stop_order() {
        let params = KrakenWsAddOrderParams {
            order_type: KrakenOrderType::StopLossLimit,
            side: KrakenOrderSide::Buy,
            order_qty: dec!(1.5),
            symbol: "USDC/EUR".to_string(),
            token: SecretString::from("token123"),
            limit_price: Some(dec!(0.9132)),
            time_in_force: None,
            expire_time: None,
            cl_ord_id: Some("client-order-id".to_string()),
            post_only: None,
            reduce_only: None,
            trigger: Some(KrakenWsTriggerParams {
                reference: KrakenSpotTrigger::Last,
                price: dec!(0.9121),
                price_type: None,
            }),
            leverage: None,
            conditional: None,
        };

        let value: serde_json::Value =
            serde_json::from_str(&serde_json::to_string(&params).expect("serialize"))
                .expect("json");

        assert!(
            value.get("triggers").is_some(),
            "triggers object must be serialized for single stop order",
        );
        assert!(
            value.get("trigger").is_none(),
            "deprecated trigger field must not be serialized",
        );
        assert_eq!(value["triggers"]["reference"], "last");
        assert_eq!(value["triggers"]["price"].to_string(), "0.9121");
    }

    #[rstest]
    fn test_batch_add_order_deserializes_triggers_and_legacy_trigger_alias() {
        let json_with_triggers = r#"{
            "order_type": "stop-loss-limit",
            "side": "buy",
            "order_qty": "0.01",
            "triggers": {
                "reference": "last",
                "price": "30500.0"
            }
        }"#;
        let parsed: KrakenWsBatchAddOrder =
            serde_json::from_str(json_with_triggers).expect("parse triggers");
        assert!(parsed.trigger.is_some());
        assert_eq!(parsed.trigger.as_ref().unwrap().price, dec!(30500.0));

        let json_with_legacy_trigger = r#"{
            "order_type": "stop-loss-limit",
            "side": "buy",
            "order_qty": "0.01",
            "trigger": {
                "reference": "last",
                "price": "30500.0"
            }
        }"#;
        let parsed_legacy: KrakenWsBatchAddOrder =
            serde_json::from_str(json_with_legacy_trigger).expect("parse legacy trigger");
        assert!(parsed_legacy.trigger.is_some());
        assert_eq!(parsed_legacy.trigger.as_ref().unwrap().price, dec!(30500.0));
    }

    #[rstest]
    fn test_deserialize_add_order_response_success() {
        let data = load_test_data("ws_add_order_response_success.json");
        let response: KrakenWsOrderResponse =
            serde_json::from_str(&data).expect("Failed to parse add_order success response");

        assert_eq!(response.method, KrakenWsMethod::AddOrder);
        assert_eq!(response.req_id, Some(42));
        assert!(response.success);
        assert!(response.error.is_none());

        let Some(KrakenWsOrderResponseResult::Order(result)) = response.result else {
            panic!("Expected object result");
        };

        assert_eq!(result.order_id.as_deref(), Some("OABCDE-12345-FGHIJ"));
        assert_eq!(result.cl_ord_id.as_deref(), Some("O-20260505-000001"));
        assert_eq!(result.order_userref, Some(0));
    }

    #[rstest]
    fn test_deserialize_add_order_response_failure() {
        let data = load_test_data("ws_add_order_response_failure.json");
        let response: KrakenWsOrderResponse =
            serde_json::from_str(&data).expect("Failed to parse add_order failure response");

        assert_eq!(response.method, KrakenWsMethod::AddOrder);
        assert_eq!(response.req_id, Some(99));
        assert!(!response.success);
        assert_eq!(response.error.as_deref(), Some("EOrder:Insufficient funds"));
        assert!(response.result.is_none());
    }

    #[rstest]
    fn test_deserialize_batch_add_response_partial() {
        let data = load_test_data("ws_batch_add_response_partial.json");
        let response: KrakenWsOrderResponse =
            serde_json::from_str(&data).expect("Failed to parse batch_add partial response");

        assert_eq!(response.method, KrakenWsMethod::BatchAdd);
        assert_eq!(response.req_id, Some(45));
        assert!(response.success);

        let Some(KrakenWsOrderResponseResult::Order(result)) = response.result else {
            panic!("Expected object result");
        };

        let orders = result.orders.expect("Expected orders");
        assert_eq!(orders.len(), 2);

        assert!(orders[0].success);
        assert_eq!(orders[0].order_id.as_deref(), Some("O1"));
        assert_eq!(orders[0].cl_ord_id.as_deref(), Some("O-A"));
        assert!(orders[0].error.is_none());

        assert!(!orders[1].success);
        assert!(orders[1].order_id.is_none());
        assert_eq!(orders[1].cl_ord_id.as_deref(), Some("O-B"));
        assert_eq!(orders[1].error.as_deref(), Some("EOrder:Invalid price"));
    }

    #[rstest]
    fn test_instrument_subscribe_and_tokenized_pair_deserialization() {
        let req = KrakenWsRequest {
            method: KrakenWsMethod::Subscribe,
            params: Some(KrakenWsParams::Channel(KrakenWsChannelParams {
                channel: KrakenWsChannel::Instrument,
                symbol: None,
                snapshot: Some(true),
                depth: None,
                interval: None,
                event_trigger: None,
                token: None,
                snap_orders: None,
                snap_trades: None,
                include_tokenized_assets: Some(true),
            })),
            req_id: Some(79),
        };

        let json = serde_json::to_value(&req).unwrap();
        assert_eq!(json["method"], "subscribe");
        assert_eq!(json["params"]["channel"], "instrument");
        assert_eq!(json["params"]["snapshot"], true);
        assert_eq!(json["params"]["include_tokenized_assets"], true);

        let snapshot = r#"{
            "assets": [
                {"id": "SPYx", "status": "enabled", "precision": 8, "precision_display": 5}
            ],
            "pairs": [
                {
                    "symbol": "SPYx/USD",
                    "base": "SPYx",
                    "quote": "USD",
                    "status": "online",
                    "price_precision": 2,
                    "ws_display_price_precision": 5,
                    "qty_precision": 6,
                    "qty_increment": 1e-06,
                    "price_increment": 0.01
                }
            ]
        }"#;

        let data: KrakenWsInstrumentData = serde_json::from_str(snapshot).unwrap();
        assert_eq!(data.pairs.len(), 1);
        assert_eq!(data.pairs[0].symbol, Ustr::from("SPYx/USD"));
        assert_eq!(data.pairs[0].price_precision, Some(2));
        assert_eq!(data.pairs[0].ws_display_price_precision, Some(5));
        assert_eq!(data.pairs[0].qty_precision, Some(6));
        assert_eq!(data.pairs[0].qty_increment, Some(dec!(0.000001)));
    }
}
