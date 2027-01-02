// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! WebSocket message types for Bybit public and private channels.

use std::fmt::Debug;

use nautilus_core::string::secret::{REDACTED, zeroize_json_value};
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use ustr::Ustr;
use zeroize::Zeroize;

use crate::{
    common::{
        enums::{
            BybitBboSideType, BybitCancelType, BybitCreateType, BybitExecType, BybitMarketUnit,
            BybitOrderFilter, BybitOrderSide, BybitOrderSmpType, BybitOrderStatus, BybitOrderType,
            BybitPositionIdx, BybitPositionSide, BybitPositionStatus, BybitProductType,
            BybitSmpType, BybitStopOrderType, BybitTimeInForce, BybitTpSlMode,
            BybitTriggerDirection, BybitTriggerType, BybitWsOrderRequestOp,
        },
        parse::{
            deserialize_decimal_or_zero, deserialize_i32_or_string, deserialize_i64_or_string,
            deserialize_optional_decimal_or_zero, deserialize_optional_decimal_str,
            deserialize_optional_market_unit,
        },
    },
    websocket::enums::BybitWsOperation,
};

/// Bybit WebSocket subscription message.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BybitSubscription {
    pub op: BybitWsOperation,
    pub args: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<String>,
}

/// Bybit WebSocket authentication message.
#[derive(Clone, Serialize, Deserialize)]
pub struct BybitAuthRequest {
    pub op: BybitWsOperation,
    pub args: Vec<serde_json::Value>,
}

impl Debug for BybitAuthRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(BybitAuthRequest))
            .field("op", &self.op)
            .field("args", &REDACTED)
            .finish()
    }
}

impl Zeroize for BybitAuthRequest {
    fn zeroize(&mut self) {
        for arg in &mut self.args {
            zeroize_json_value(arg);
        }
    }
}

/// Wire-level frame deserialized from a Bybit WebSocket message.
///
/// Represents the raw protocol layer before the handler converts data
/// variants into the public [`BybitWsMessage`] API.
#[derive(Clone, Debug)]
pub enum BybitWsFrame {
    /// Authentication acknowledgement.
    Auth(BybitWsAuthResponse),
    /// Subscription acknowledgement.
    Subscription(BybitWsSubscriptionMsg),
    /// Option subscription acknowledgement tagged `COMMAND_RESP`.
    SubscriptionOption(BybitWsSubscriptionOptionMsg),
    /// Order operation response (create/amend/cancel) from trade WebSocket.
    OrderResponse(BybitWsOrderResponse),
    /// Error response from the venue.
    ErrorResponse(BybitWsResponse),
    /// Orderbook snapshot or delta.
    Orderbook(BybitWsOrderbookDepthMsg),
    /// Trade updates.
    Trade(BybitWsTradeMsg),
    /// Public liquidation updates.
    Liquidation(BybitWsLiquidationMsg),
    /// Kline updates.
    Kline(BybitWsKlineMsg),
    /// Linear/inverse ticker update.
    TickerLinear(BybitWsTickerLinearMsg),
    /// Option ticker update.
    TickerOption(BybitWsTickerOptionMsg),
    /// Order updates from private channel.
    AccountOrder(BybitWsAccountOrderMsg),
    /// Execution/fill updates from private channel.
    AccountExecution(BybitWsAccountExecutionMsg),
    /// Fast execution updates from private channel (slim payload).
    AccountExecutionFast(BybitWsAccountExecutionFastMsg),
    /// Wallet/balance updates from private channel.
    AccountWallet(BybitWsAccountWalletMsg),
    /// Position updates from private channel.
    AccountPosition(BybitWsAccountPositionMsg),
    /// Payload that does not match any known frame type.
    Unknown(Value),
    /// Notification that the underlying connection reconnected.
    Reconnected,
}

/// High-level message emitted by the Bybit WebSocket client.
#[derive(Clone, Debug)]
pub enum BybitWsMessage {
    /// Authentication acknowledgement.
    Auth(BybitWsAuthResponse),
    /// Order operation response (create/amend/cancel) from trade WebSocket.
    OrderResponse(BybitWsOrderResponse),
    /// An order command fails before the transport writes it.
    OrderNotSent { request_id: String, reason: String },
    /// Orderbook snapshot or delta.
    Orderbook(BybitWsOrderbookDepthMsg),
    /// Trade updates.
    Trade(BybitWsTradeMsg),
    /// Public liquidation updates.
    Liquidation(BybitWsLiquidationMsg),
    /// Kline updates.
    Kline(BybitWsKlineMsg),
    /// Linear/inverse ticker update.
    TickerLinear(BybitWsTickerLinearMsg),
    /// Option ticker update.
    TickerOption(BybitWsTickerOptionMsg),
    /// Order updates from private channel.
    AccountOrder(BybitWsAccountOrderMsg),
    /// Execution/fill updates from private channel.
    AccountExecution(BybitWsAccountExecutionMsg),
    /// Fast execution updates from private channel (slim payload).
    AccountExecutionFast(BybitWsAccountExecutionFastMsg),
    /// Wallet/balance updates from private channel.
    AccountWallet(BybitWsAccountWalletMsg),
    /// Position updates from private channel.
    AccountPosition(BybitWsAccountPositionMsg),
    /// Error received from the venue or client lifecycle.
    Error(BybitWebSocketError),
    /// Notification that the underlying connection reconnected.
    Reconnected,
}

/// Represents an error event surfaced by the WebSocket client.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWebSocketError {
    /// Error/return code reported by Bybit.
    pub code: i64,
    /// Human readable message.
    pub message: String,
    /// Optional connection identifier.
    #[serde(default)]
    pub conn_id: Option<String>,
    /// Optional topic associated with the error (when applicable).
    #[serde(default)]
    pub topic: Option<String>,
    /// Optional request identifier related to the failure.
    #[serde(default)]
    pub req_id: Option<String>,
}

impl BybitWebSocketError {
    /// Creates a new error with the provided code/message.
    #[must_use]
    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            conn_id: None,
            topic: None,
            req_id: None,
        }
    }

    /// Builds an error payload from a generic response frame.
    #[must_use]
    pub fn from_response(response: &BybitWsResponse) -> Self {
        // Build a more informative error message when ret_msg is missing
        let message = response.ret_msg.clone().unwrap_or_else(|| {
            let mut parts = vec![];

            if let Some(op) = &response.op {
                parts.push(format!("op={op}"));
            }

            if let Some(topic) = &response.topic {
                parts.push(format!("topic={topic}"));
            }

            if let Some(success) = response.success {
                parts.push(format!("success={success}"));
            }

            if parts.is_empty() {
                "Bybit websocket error (no error message provided)".to_string()
            } else {
                format!("Bybit websocket error: {}", parts.join(", "))
            }
        });

        Self {
            code: response.ret_code.unwrap_or_default(),
            message,
            conn_id: response.conn_id.clone(),
            topic: response.topic.map(|t| t.to_string()),
            req_id: response.req_id.clone(),
        }
    }

    /// Convenience constructor for client-side errors (e.g. parsing failures).
    #[must_use]
    pub fn from_message(message: impl Into<String>) -> Self {
        Self::new(-1, message)
    }
}

/// Generic WebSocket request for Bybit trading commands.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsRequest<T> {
    /// Request ID for correlation (will be echoed back in response).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub req_id: Option<String>,
    /// Operation type (order.create, order.amend, order.cancel, etc.).
    pub op: BybitWsOrderRequestOp,
    /// Request header containing timestamp and other metadata.
    pub header: BybitWsHeader,
    /// Arguments payload for the operation.
    pub args: Vec<T>,
}

/// Header for WebSocket trade requests.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "SCREAMING-KEBAB-CASE")]
pub struct BybitWsHeader {
    /// Timestamp in milliseconds.
    pub x_bapi_timestamp: String,
    /// Optional referer ID.
    #[serde(rename = "Referer", skip_serializing_if = "Option::is_none")]
    pub referer: Option<String>,
}

impl BybitWsHeader {
    /// Creates a new header with the current timestamp.
    #[must_use]
    pub fn now() -> Self {
        Self::with_referer(None)
    }

    /// Creates a new header with the current timestamp and optional referer.
    #[must_use]
    pub fn with_referer(referer: Option<String>) -> Self {
        use nautilus_core::time::get_atomic_clock_realtime;
        Self {
            x_bapi_timestamp: get_atomic_clock_realtime().get_time_ms().to_string(),
            referer,
        }
    }
}

/// Parameters for placing an order via WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsPlaceOrderParams {
    pub category: BybitProductType,
    pub symbol: Ustr,
    pub side: BybitOrderSide,
    pub order_type: BybitOrderType,
    pub qty: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_leverage: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_unit: Option<BybitMarketUnit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<BybitTimeInForce>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_link_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_on_trigger: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_direction: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tpsl_mode: Option<BybitTpSlMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_order_type: Option<BybitOrderType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_order_type: Option<BybitOrderType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_limit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_limit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_iv: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smp_type: Option<BybitOrderSmpType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmp: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_idx: Option<BybitPositionIdx>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbo_side_type: Option<BybitBboSideType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbo_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_filter: Option<BybitOrderFilter>,
}

/// Parameters for amending an order via WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAmendOrderParams {
    pub category: BybitProductType,
    pub symbol: Ustr,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_link_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_iv: Option<String>,
}

/// Item in a batch amend request (without category field).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsBatchAmendItem {
    pub symbol: Ustr,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_link_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub qty: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_iv: Option<String>,
}

/// Arguments for batch amend order operation via WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BybitWsBatchAmendOrderArgs {
    pub category: BybitProductType,
    pub request: Vec<BybitWsBatchAmendItem>,
}

/// Parameters for canceling an order via WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsCancelOrderParams {
    pub category: BybitProductType,
    pub symbol: Ustr,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_link_id: Option<String>,
}

/// Item in a batch cancel request (without category field).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsBatchCancelItem {
    pub symbol: Ustr,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_link_id: Option<String>,
}

/// Arguments for batch cancel order operation via WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BybitWsBatchCancelOrderArgs {
    pub category: BybitProductType,
    pub request: Vec<BybitWsBatchCancelItem>,
}

/// Item in a batch place request (same as `BybitWsPlaceOrderParams` but without category).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsBatchPlaceItem {
    pub symbol: Ustr,
    pub side: BybitOrderSide,
    pub order_type: BybitOrderType,
    pub qty: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub is_leverage: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub market_unit: Option<BybitMarketUnit>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub time_in_force: Option<BybitTimeInForce>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_link_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reduce_only: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub close_on_trigger: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_direction: Option<i32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tpsl_mode: Option<BybitTpSlMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub take_profit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_loss: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_by: Option<BybitTriggerType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_trigger_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_order_type: Option<BybitOrderType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_order_type: Option<BybitOrderType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sl_limit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tp_limit_price: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_iv: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub smp_type: Option<BybitOrderSmpType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mmp: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position_idx: Option<BybitPositionIdx>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbo_side_type: Option<BybitBboSideType>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bbo_level: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub order_filter: Option<BybitOrderFilter>,
}

/// Arguments for batch place order operation via WebSocket.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BybitWsBatchPlaceOrderArgs {
    pub category: BybitProductType,
    pub request: Vec<BybitWsBatchPlaceItem>,
}

/// Subscription acknowledgement returned by Bybit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BybitWsSubscriptionMsg {
    pub success: bool,
    pub op: BybitWsOperation,
    #[serde(default)]
    pub conn_id: Option<String>,
    #[serde(default)]
    pub req_id: Option<String>,
    #[serde(default)]
    pub ret_msg: Option<String>,
}

/// Per-topic subscription results returned by the public option WebSocket.
#[derive(Clone, Debug, Deserialize)]
pub struct BybitWsSubscriptionOptionMsg {
    pub success: bool,
    pub data: BybitWsSubscriptionOptionTopics,
    pub op: Option<BybitWsOperation>,
    pub req_id: Option<String>,
}

/// Successful and failed topics named in one acknowledgement.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsSubscriptionOptionTopics {
    pub success_topics: Vec<String>,
    pub fail_topics: Vec<String>,
}

/// Generic response returned by the endpoint when subscribing or authenticating.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BybitWsResponse {
    #[serde(default)]
    pub op: Option<BybitWsOperation>,
    #[serde(default)]
    pub topic: Option<Ustr>,
    #[serde(default)]
    pub success: Option<bool>,
    #[serde(default)]
    pub conn_id: Option<String>,
    #[serde(default)]
    pub req_id: Option<String>,
    #[serde(default)]
    pub ret_code: Option<i64>,
    #[serde(default)]
    pub ret_msg: Option<String>,
}

/// Order operation response from WebSocket trade API.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsOrderResponse {
    /// Operation type (order.create, order.amend, order.cancel).
    pub op: Ustr,
    /// Connection ID.
    #[serde(default)]
    pub conn_id: Option<String>,
    /// Return code (0 = success, non-zero = error).
    pub ret_code: i64,
    /// Return message.
    pub ret_msg: String,
    /// Response data (usually empty for errors, may contain order details for success).
    #[serde(default)]
    pub data: Value,
    /// Request ID for correlation (echoed back if provided in request).
    #[serde(default)]
    pub req_id: Option<String>,
    /// Request header containing timestamp and rate limit info.
    #[serde(default)]
    pub header: Option<Value>,
    /// Extended info for errors.
    #[serde(default)]
    pub ret_ext_info: Option<Value>,
}

impl BybitWsOrderResponse {
    /// Extracts individual order errors from retExtInfo for batch operations.
    ///
    /// For batch operations, even when `ret_code` is 0, individual orders may fail.
    /// These failures are reported in retExtInfo.list as an array of {code, msg} objects.
    #[must_use]
    pub fn extract_batch_errors(&self) -> Vec<BybitBatchOrderError> {
        self.batch_errors().map(|(_, error)| error).collect()
    }

    pub(crate) fn batch_errors(&self) -> impl Iterator<Item = (usize, BybitBatchOrderError)> + '_ {
        self.ret_ext_info
            .as_ref()
            .and_then(|ext| ext.get("list"))
            .and_then(|list| list.as_array())
            .into_iter()
            .flatten()
            .enumerate()
            .filter_map(|(index, item)| {
                let code = item.get("code")?.as_i64()?;
                let msg = item.get("msg")?.as_str()?.to_string();
                Some((index, BybitBatchOrderError { code, msg }))
            })
    }
}

/// Error information for individual orders in a batch operation.
#[derive(Clone, Debug)]
pub struct BybitBatchOrderError {
    /// Error code (0 = success, non-zero = error).
    pub code: i64,
    /// Error message.
    pub msg: String,
}

/// Authentication acknowledgement for private channels.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAuthResponse {
    pub op: BybitWsOperation,
    // The private stream sends snake_case names, the trade stream camelCase
    #[serde(default, alias = "conn_id")]
    pub conn_id: Option<String>,
    #[serde(default)]
    pub ret_code: Option<i64>,
    #[serde(default, alias = "ret_msg")]
    pub ret_msg: Option<String>,
    #[serde(default)]
    pub success: Option<bool>,
}

/// Representation of a kline/candlestick event on the public stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsKline {
    pub start: i64,
    pub end: i64,
    pub interval: Ustr,
    pub open: String,
    pub close: String,
    pub high: String,
    pub low: String,
    pub volume: String,
    pub turnover: String,
    pub confirm: bool,
    pub timestamp: i64,
}

/// Envelope for kline updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsKlineMsg {
    pub topic: Ustr,
    pub ts: i64,
    #[serde(rename = "type")]
    pub msg_type: Ustr,
    pub data: Vec<BybitWsKline>,
}

/// Orderbook depth payload consisting of raw ladder deltas.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BybitWsOrderbookDepth {
    /// Symbol.
    pub s: Ustr,
    /// Bid levels represented as `[price, size]` string pairs.
    pub b: Vec<Vec<String>>,
    /// Ask levels represented as `[price, size]` string pairs.
    pub a: Vec<Vec<String>>,
    /// Update identifier.
    pub u: i64,
    /// Cross sequence number.
    pub seq: i64,
}

/// Envelope for orderbook depth snapshots and updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsOrderbookDepthMsg {
    pub topic: Ustr,
    #[serde(rename = "type")]
    pub msg_type: Ustr,
    pub ts: i64,
    pub data: BybitWsOrderbookDepth,
    #[serde(default)]
    pub cts: Option<i64>,
}

/// Linear/Inverse ticker event payload.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsTickerLinear {
    pub symbol: Ustr,
    #[serde(default)]
    pub tick_direction: Option<String>,
    #[serde(default)]
    pub price24h_pcnt: Option<String>,
    #[serde(default)]
    pub last_price: Option<String>,
    #[serde(default)]
    pub prev_price24h: Option<String>,
    #[serde(default)]
    pub high_price24h: Option<String>,
    #[serde(default)]
    pub low_price24h: Option<String>,
    #[serde(default)]
    pub prev_price1h: Option<String>,
    #[serde(default)]
    pub mark_price: Option<String>,
    #[serde(default)]
    pub index_price: Option<String>,
    #[serde(default)]
    pub open_interest: Option<String>,
    #[serde(default)]
    pub open_interest_value: Option<String>,
    #[serde(default)]
    pub turnover24h: Option<String>,
    #[serde(default)]
    pub volume24h: Option<String>,
    #[serde(default)]
    pub next_funding_time: Option<String>,
    #[serde(default)]
    pub funding_rate: Option<String>,
    #[serde(default)]
    pub bid1_price: Option<String>,
    #[serde(default)]
    pub bid1_size: Option<String>,
    #[serde(default)]
    pub ask1_price: Option<String>,
    #[serde(default)]
    pub ask1_size: Option<String>,
    #[serde(default)]
    pub funding_interval_hour: Option<String>,
}

/// Envelope for linear ticker updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsTickerLinearMsg {
    pub topic: Ustr,
    #[serde(rename = "type")]
    pub msg_type: Ustr,
    pub ts: i64,
    #[serde(default)]
    pub cs: Option<i64>,
    pub data: BybitWsTickerLinear,
}

/// Option ticker event payload.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsTickerOption {
    pub symbol: Ustr,
    pub bid_price: String,
    pub bid_size: String,
    pub bid_iv: String,
    pub ask_price: String,
    pub ask_size: String,
    pub ask_iv: String,
    pub last_price: String,
    pub high_price24h: String,
    pub low_price24h: String,
    pub mark_price: String,
    pub index_price: String,
    pub mark_price_iv: String,
    pub underlying_price: String,
    pub open_interest: String,
    pub turnover24h: String,
    pub volume24h: String,
    pub total_volume: String,
    pub total_turnover: String,
    pub delta: String,
    pub gamma: String,
    pub vega: String,
    pub theta: String,
    pub predicted_delivery_price: String,
    pub change24h: String,
}

/// Envelope for option ticker updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsTickerOptionMsg {
    #[serde(default)]
    pub id: Option<String>,
    pub topic: Ustr,
    #[serde(rename = "type")]
    pub msg_type: Ustr,
    pub ts: i64,
    pub data: BybitWsTickerOption,
}

/// Trade event payload containing trade executions on public feeds.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BybitWsTrade {
    #[serde(rename = "T")]
    pub t: i64,
    #[serde(rename = "s")]
    pub s: Ustr,
    #[serde(rename = "S")]
    pub taker_side: BybitOrderSide,
    #[serde(rename = "v")]
    pub v: String,
    #[serde(rename = "p")]
    pub p: String,
    #[serde(rename = "i")]
    pub i: String,
    #[serde(rename = "BT")]
    pub bt: bool,
    #[serde(rename = "L")]
    #[serde(default)]
    pub l: Option<String>,
    #[serde(rename = "id")]
    #[serde(default)]
    pub id: Option<Ustr>,
    #[serde(rename = "mP")]
    #[serde(default)]
    pub m_p: Option<String>,
    #[serde(rename = "iP")]
    #[serde(default)]
    pub i_p: Option<String>,
    #[serde(rename = "mIv")]
    #[serde(default)]
    pub m_iv: Option<String>,
    #[serde(rename = "iv")]
    #[serde(default)]
    pub iv: Option<String>,
}

/// Envelope for public trade updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsTradeMsg {
    pub topic: Ustr,
    #[serde(rename = "type")]
    pub msg_type: Ustr,
    pub ts: i64,
    pub data: Vec<BybitWsTrade>,
}

/// Liquidation entry from the public `allLiquidation` stream.
///
/// `S` is the side of the liquidated position, where `Buy` means a long position was liquidated.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BybitWsLiquidation {
    #[serde(rename = "T")]
    pub t: i64,
    #[serde(rename = "s")]
    pub s: Ustr,
    #[serde(rename = "S")]
    pub side: BybitOrderSide,
    #[serde(rename = "v")]
    pub v: String,
    #[serde(rename = "p")]
    pub p: String,
}

/// Envelope for public liquidation updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsLiquidationMsg {
    pub topic: Ustr,
    #[serde(rename = "type")]
    pub msg_type: Ustr,
    pub ts: i64,
    pub data: Vec<BybitWsLiquidation>,
}

/// Private order stream payload.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountOrder {
    pub category: BybitProductType,
    pub symbol: Ustr,
    pub order_id: Ustr,
    pub side: BybitOrderSide,
    pub order_type: BybitOrderType,
    pub cancel_type: BybitCancelType,
    pub price: String,
    pub qty: String,
    #[serde(
        default,
        deserialize_with = "deserialize_optional_market_unit",
        skip_serializing_if = "Option::is_none"
    )]
    pub market_unit: Option<BybitMarketUnit>,
    pub order_iv: String,
    pub time_in_force: BybitTimeInForce,
    pub order_status: BybitOrderStatus,
    pub order_link_id: Ustr,
    pub last_price_on_created: Ustr,
    pub reduce_only: bool,
    pub leaves_qty: String,
    pub leaves_value: String,
    pub cum_exec_qty: String,
    pub cum_exec_value: String,
    pub avg_price: String,
    pub block_trade_id: Ustr,
    #[serde(deserialize_with = "deserialize_i32_or_string")]
    pub position_idx: i32,
    pub cum_exec_fee: String,
    pub created_time: String,
    pub updated_time: String,
    pub reject_reason: Ustr,
    pub trigger_price: String,
    pub take_profit: String,
    pub stop_loss: String,
    pub tp_trigger_by: BybitTriggerType,
    pub sl_trigger_by: BybitTriggerType,
    #[serde(default)]
    pub tp_limit_price: String,
    #[serde(default)]
    pub sl_limit_price: String,
    pub close_on_trigger: bool,
    pub place_type: Ustr,
    pub smp_type: BybitSmpType,
    #[serde(deserialize_with = "deserialize_i32_or_string")]
    pub smp_group: i32,
    pub smp_order_id: Ustr,
    pub fee_currency: Ustr,
    pub trigger_by: BybitTriggerType,
    pub stop_order_type: BybitStopOrderType,
    pub trigger_direction: BybitTriggerDirection,
    #[serde(default)]
    pub tpsl_mode: Option<BybitTpSlMode>,
    #[serde(default)]
    pub create_type: Option<BybitCreateType>,
}

/// Envelope for account order updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountOrderMsg {
    pub topic: Ustr,
    pub id: String,
    pub creation_time: i64,
    pub data: Vec<BybitWsAccountOrder>,
}

/// Private execution (fill) stream payload.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountExecution {
    pub category: BybitProductType,
    pub symbol: Ustr,
    pub exec_fee: String,
    pub exec_id: String,
    pub exec_price: String,
    pub exec_qty: String,
    pub exec_type: BybitExecType,
    pub exec_value: String,
    pub is_maker: bool,
    pub fee_rate: String,
    pub fee_currency: Ustr,
    pub trade_iv: String,
    pub mark_iv: String,
    pub block_trade_id: Ustr,
    pub mark_price: String,
    pub index_price: String,
    pub underlying_price: String,
    pub leaves_qty: String,
    pub order_id: Ustr,
    pub order_link_id: Ustr,
    pub order_price: String,
    pub order_qty: String,
    pub order_type: BybitOrderType,
    pub side: BybitOrderSide,
    pub exec_time: String,
    pub is_leverage: String,
    pub closed_size: String,
    pub seq: i64,
    pub stop_order_type: BybitStopOrderType,
}

/// Envelope for account execution updates.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountExecutionMsg {
    pub topic: Ustr,
    pub id: String,
    pub creation_time: i64,
    pub data: Vec<BybitWsAccountExecution>,
}

/// Slim execution payload delivered on the `execution.fast` private channel.
///
/// The fast stream omits fee/exec-type metadata that the standard `execution`
/// channel provides. The execution client selects one stream; use the standard
/// channel for venue-authoritative fees and all execution types.
///
/// Note: `orderLinkId` is documented as always empty for maker fills (and for
/// option maker fills); identity correlation by `orderLinkId` works only for
/// taker fast fills. The execution client correlates maker fills by venue order ID,
/// deferring them until the corresponding order update arrives when necessary.
///
/// # References
/// - <https://bybit-exchange.github.io/docs/v5/websocket/private/fast-execution>
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountExecutionFast {
    pub category: BybitProductType,
    pub symbol: Ustr,
    pub exec_id: String,
    pub exec_price: String,
    pub exec_qty: String,
    pub order_id: Ustr,
    pub order_link_id: Ustr,
    pub side: BybitOrderSide,
    pub exec_time: String,
    pub is_maker: bool,
    #[serde(default = "default_ws_execution_fast_seq")]
    pub seq: i64,
}

const fn default_ws_execution_fast_seq() -> i64 {
    -1
}

/// Envelope for account fast-execution updates.
///
/// The fast stream envelope omits the `id` field that the standard `execution`
/// envelope includes.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountExecutionFastMsg {
    pub topic: Ustr,
    #[serde(default)]
    pub id: String,
    pub creation_time: i64,
    pub data: Vec<BybitWsAccountExecutionFast>,
}

/// Coin level wallet update payload on private streams.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountWalletCoin {
    pub coin: Ustr,
    #[serde(deserialize_with = "deserialize_decimal_or_zero")]
    pub wallet_balance: Decimal,
    pub available_to_withdraw: String,
    pub available_to_borrow: String,
    pub accrued_interest: String,
    #[serde(
        default,
        rename = "totalOrderIM",
        deserialize_with = "deserialize_optional_decimal_or_zero"
    )]
    pub total_order_im: Decimal,
    #[serde(
        default,
        rename = "totalPositionIM",
        deserialize_with = "deserialize_optional_decimal_or_zero"
    )]
    pub total_position_im: Decimal,
    #[serde(default, rename = "totalPositionMM")]
    pub total_position_mm: Option<String>,
    pub equity: String,
    #[serde(default, deserialize_with = "deserialize_optional_decimal_or_zero")]
    pub locked: Decimal,
    #[serde(default, deserialize_with = "deserialize_optional_decimal_or_zero")]
    pub spot_borrow: Decimal,
}

/// Wallet summary payload covering all coins.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountWallet {
    pub total_wallet_balance: String,
    pub total_equity: String,
    pub total_available_balance: String,
    pub total_margin_balance: String,
    pub total_initial_margin: String,
    pub total_maintenance_margin: String,
    #[serde(rename = "accountIMRate")]
    pub account_im_rate: String,
    #[serde(rename = "accountMMRate")]
    pub account_mm_rate: String,
    #[serde(rename = "accountLTV")]
    pub account_ltv: String,
    pub coin: Vec<BybitWsAccountWalletCoin>,
}

/// Envelope for wallet updates on private streams.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountWalletMsg {
    pub topic: Ustr,
    pub id: String,
    pub creation_time: i64,
    pub data: Vec<BybitWsAccountWallet>,
}

/// Position data from private position stream.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountPosition {
    pub category: BybitProductType,
    pub symbol: Ustr,
    pub side: BybitPositionSide,
    pub size: String,
    #[serde(deserialize_with = "deserialize_i32_or_string")]
    pub position_idx: i32,
    #[serde(deserialize_with = "deserialize_i32_or_string")]
    pub trade_mode: i32,
    pub position_value: String,
    #[serde(deserialize_with = "deserialize_i64_or_string")]
    pub risk_id: i64,
    pub risk_limit_value: String,
    #[serde(deserialize_with = "deserialize_optional_decimal_str")]
    pub entry_price: Option<Decimal>,
    pub mark_price: String,
    pub leverage: String,
    pub position_balance: String,
    #[serde(deserialize_with = "deserialize_i32_or_string")]
    pub auto_add_margin: i32,
    #[serde(rename = "positionIM")]
    pub position_im: String,
    #[serde(rename = "positionIMByMp")]
    pub position_im_by_mp: String,
    #[serde(rename = "positionMM")]
    pub position_mm: String,
    #[serde(rename = "positionMMByMp")]
    pub position_mm_by_mp: String,
    pub liq_price: String,
    pub bust_price: String,
    pub tpsl_mode: BybitTpSlMode,
    pub take_profit: String,
    pub stop_loss: String,
    pub trailing_stop: String,
    pub unrealised_pnl: String,
    pub session_avg_price: String,
    pub cur_realised_pnl: String,
    pub cum_realised_pnl: String,
    pub position_status: BybitPositionStatus,
    #[serde(deserialize_with = "deserialize_i32_or_string")]
    pub adl_rank_indicator: i32,
    pub created_time: String,
    pub updated_time: String,
    #[serde(default = "default_ws_position_seq")]
    pub seq: i64,
    #[serde(default)]
    pub is_reduce_only: bool,
    #[serde(default)]
    pub mmr_sys_updated_time: String,
    #[serde(default)]
    pub leverage_sys_updated_time: String,
    #[serde(default)]
    pub open_time: i64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub net_delta_ratio: Option<String>,
}

const fn default_ws_position_seq() -> i64 {
    -1
}

/// Envelope for position updates on private streams.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BybitWsAccountPositionMsg {
    pub topic: Ustr,
    pub id: String,
    pub creation_time: i64,
    pub data: Vec<BybitWsAccountPosition>,
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    fn auth_request_serializes_and_redacts_debug() {
        let request = BybitAuthRequest {
            op: BybitWsOperation::Auth,
            args: vec![
                serde_json::json!("api-key-value"),
                serde_json::json!(1_700_000_000_000_u64),
                serde_json::json!("signature-value"),
            ],
        };

        let json = serde_json::to_value(&request).unwrap();
        let formatted = format!("{request:?}");

        assert_eq!(json["args"][0], "api-key-value");
        assert_eq!(json["args"][1], 1_700_000_000_000_u64);
        assert_eq!(json["args"][2], "signature-value");
        assert!(formatted.contains(REDACTED));
        assert!(!formatted.contains("api-key-value"));
        assert!(!formatted.contains("signature-value"));
    }
    use crate::common::testing::load_test_json;

    #[rstest]
    fn deserialize_account_execution_fast_msg() {
        // Sample payload from the venue docs: slim envelope without `id`,
        // includes `isMaker`, taker fill with populated `orderLinkId`.
        let json = load_test_json("ws_account_execution_fast.json");
        let msg: BybitWsAccountExecutionFastMsg = serde_json::from_str(&json).unwrap();

        assert_eq!(msg.id, "");
        assert_eq!(msg.creation_time, 1_716_800_399_338);
        assert_eq!(msg.data.len(), 1);
        let exec = &msg.data[0];
        assert_eq!(exec.category, BybitProductType::Linear);
        assert_eq!(exec.symbol, Ustr::from("ICPUSDT"));
        assert_eq!(exec.exec_id, "3510f361-0add-5c7b-a2e7-9679810944fc");
        assert_eq!(exec.exec_price, "12.015");
        assert_eq!(exec.exec_qty, "3000");
        assert_eq!(
            exec.order_id,
            Ustr::from("443d63fa-b4c3-4297-b7b1-23bca88b04dc")
        );
        assert_eq!(exec.order_link_id, Ustr::from("test-order-link-001"));
        assert_eq!(exec.side, BybitOrderSide::Sell);
        assert!(!exec.is_maker);
        assert_eq!(exec.exec_time, "1716800399334");
        assert_eq!(exec.seq, 34_771_365_464);
    }

    #[rstest]
    fn deserialize_account_execution_fast_msg_accepts_envelope_id() {
        // Forward-compat: if the venue adds an envelope `id` later, it must still parse.
        let json = load_test_json("ws_account_execution_fast_envelope_id.json");
        let msg: BybitWsAccountExecutionFastMsg = serde_json::from_str(&json).unwrap();
        assert_eq!(msg.id, "fast-1");
        assert!(msg.data.is_empty());
    }

    #[rstest]
    fn deserialize_account_position_with_open_time() {
        let json = load_test_json("ws_account_position_with_open_time.json");
        let position: BybitWsAccountPosition = serde_json::from_str(&json).unwrap();
        assert_eq!(position.open_time, 1_700_000_000_123);
    }

    #[rstest]
    fn serialize_place_params_includes_order_iv_when_set() {
        let params = BybitWsPlaceOrderParams {
            category: BybitProductType::Option,
            symbol: Ustr::from("BTC-30JUN25-100000-C"),
            side: BybitOrderSide::Buy,
            order_type: BybitOrderType::Limit,
            qty: "0.1".to_string(),
            is_leverage: None,
            market_unit: None,
            price: Some("500".to_string()),
            time_in_force: Some(BybitTimeInForce::Gtc),
            order_link_id: Some("test-1".to_string()),
            reduce_only: None,
            close_on_trigger: None,
            trigger_price: None,
            trigger_by: None,
            trigger_direction: None,
            tpsl_mode: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            sl_trigger_price: None,
            tp_trigger_price: None,
            sl_order_type: None,
            tp_order_type: None,
            sl_limit_price: None,
            tp_limit_price: None,
            order_iv: Some("0.80".to_string()),
            smp_type: None,
            mmp: Some(true),
            position_idx: None,
            bbo_side_type: None,
            bbo_level: None,
            order_filter: None,
        };

        let json = serde_json::to_string(&params).unwrap();
        assert!(json.contains("\"orderIv\":\"0.80\""));
        assert!(json.contains("\"mmp\":true"));
    }

    #[rstest]
    fn serialize_place_params_omits_order_iv_when_none() {
        let params = BybitWsPlaceOrderParams {
            category: BybitProductType::Linear,
            symbol: Ustr::from("BTCUSDT"),
            side: BybitOrderSide::Buy,
            order_type: BybitOrderType::Limit,
            qty: "0.01".to_string(),
            is_leverage: None,
            market_unit: None,
            price: Some("50000".to_string()),
            time_in_force: Some(BybitTimeInForce::Gtc),
            order_link_id: None,
            reduce_only: None,
            close_on_trigger: None,
            trigger_price: None,
            trigger_by: None,
            trigger_direction: None,
            tpsl_mode: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            sl_trigger_price: None,
            tp_trigger_price: None,
            sl_order_type: None,
            tp_order_type: None,
            sl_limit_price: None,
            tp_limit_price: None,
            order_iv: None,
            smp_type: None,
            mmp: None,
            position_idx: None,
            bbo_side_type: None,
            bbo_level: None,
            order_filter: None,
        };

        let json = serde_json::to_string(&params).unwrap();
        assert!(!json.contains("orderIv"));
        assert!(!json.contains("smpType"));
        assert!(!json.contains("mmp"));
        assert!(!json.contains("positionIdx"));
    }

    #[rstest]
    #[case(BybitOrderSmpType::None, "None")]
    #[case(BybitOrderSmpType::CancelMaker, "CancelMaker")]
    #[case(BybitOrderSmpType::CancelTaker, "CancelTaker")]
    #[case(BybitOrderSmpType::CancelBoth, "CancelBoth")]
    fn serialize_place_params_includes_smp_type_when_set(
        #[case] smp_type: BybitOrderSmpType,
        #[case] expected: &str,
    ) {
        let params = BybitWsPlaceOrderParams {
            category: BybitProductType::Linear,
            symbol: Ustr::from("BTCUSDT"),
            side: BybitOrderSide::Buy,
            order_type: BybitOrderType::Limit,
            qty: "0.01".to_string(),
            is_leverage: None,
            market_unit: None,
            price: Some("50000".to_string()),
            time_in_force: Some(BybitTimeInForce::Gtc),
            order_link_id: Some("smp-1".to_string()),
            reduce_only: None,
            close_on_trigger: None,
            trigger_price: None,
            trigger_by: None,
            trigger_direction: None,
            tpsl_mode: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            sl_trigger_price: None,
            tp_trigger_price: None,
            sl_order_type: None,
            tp_order_type: None,
            sl_limit_price: None,
            tp_limit_price: None,
            order_iv: None,
            smp_type: Some(smp_type),
            mmp: None,
            position_idx: None,
            bbo_side_type: None,
            bbo_level: None,
            order_filter: None,
        };

        let json: serde_json::Value = serde_json::to_value(&params).unwrap();

        assert_eq!(json.get("smpType").and_then(Value::as_str), Some(expected));
    }

    #[rstest]
    fn serialize_place_params_includes_bbo_when_set() {
        let params = BybitWsPlaceOrderParams {
            category: BybitProductType::Linear,
            symbol: Ustr::from("BTCUSDT"),
            side: BybitOrderSide::Buy,
            order_type: BybitOrderType::Limit,
            qty: "0.01".to_string(),
            is_leverage: None,
            market_unit: None,
            price: None,
            time_in_force: Some(BybitTimeInForce::Gtc),
            order_link_id: None,
            reduce_only: None,
            close_on_trigger: None,
            trigger_price: None,
            trigger_by: None,
            trigger_direction: None,
            tpsl_mode: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            sl_trigger_price: None,
            tp_trigger_price: None,
            sl_order_type: None,
            tp_order_type: None,
            sl_limit_price: None,
            tp_limit_price: None,
            order_iv: None,
            smp_type: None,
            mmp: None,
            position_idx: None,
            bbo_side_type: Some(BybitBboSideType::Queue),
            bbo_level: Some("2".to_string()),
            order_filter: None,
        };

        let json = serde_json::to_string(&params).unwrap();
        assert!(json.contains("\"bboSideType\":\"Queue\""));
        assert!(json.contains("\"bboLevel\":\"2\""));
        assert!(!json.contains("\"price\""));
    }

    #[rstest]
    #[case(BybitPositionIdx::BuyHedge, 1)]
    #[case(BybitPositionIdx::SellHedge, 2)]
    fn serialize_place_params_includes_position_idx_when_set(
        #[case] idx: BybitPositionIdx,
        #[case] expected: i32,
    ) {
        let params = BybitWsPlaceOrderParams {
            category: BybitProductType::Linear,
            symbol: Ustr::from("BTCUSDT"),
            side: BybitOrderSide::Buy,
            order_type: BybitOrderType::Limit,
            qty: "0.01".to_string(),
            is_leverage: None,
            market_unit: None,
            price: Some("50000".to_string()),
            time_in_force: Some(BybitTimeInForce::Gtc),
            order_link_id: None,
            reduce_only: None,
            close_on_trigger: None,
            trigger_price: None,
            trigger_by: None,
            trigger_direction: None,
            tpsl_mode: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            sl_trigger_price: None,
            tp_trigger_price: None,
            sl_order_type: None,
            tp_order_type: None,
            sl_limit_price: None,
            tp_limit_price: None,
            order_iv: None,
            smp_type: None,
            mmp: None,
            position_idx: Some(idx),
            bbo_side_type: None,
            bbo_level: None,
            order_filter: None,
        };

        let json = serde_json::to_string(&params).unwrap();
        assert!(json.contains(&format!("\"positionIdx\":{expected}")));
    }

    #[rstest]
    #[case(None)]
    #[case(Some(BybitPositionIdx::OneWay))]
    #[case(Some(BybitPositionIdx::BuyHedge))]
    #[case(Some(BybitPositionIdx::SellHedge))]
    fn place_params_position_idx_roundtrip(#[case] idx: Option<BybitPositionIdx>) {
        let params = BybitWsPlaceOrderParams {
            category: BybitProductType::Linear,
            symbol: Ustr::from("BTCUSDT"),
            side: BybitOrderSide::Buy,
            order_type: BybitOrderType::Limit,
            qty: "0.01".to_string(),
            is_leverage: None,
            market_unit: None,
            price: Some("50000".to_string()),
            time_in_force: Some(BybitTimeInForce::Gtc),
            order_link_id: None,
            reduce_only: None,
            close_on_trigger: None,
            trigger_price: None,
            trigger_by: None,
            trigger_direction: None,
            tpsl_mode: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            sl_trigger_price: None,
            tp_trigger_price: None,
            sl_order_type: None,
            tp_order_type: None,
            sl_limit_price: None,
            tp_limit_price: None,
            order_iv: None,
            smp_type: None,
            mmp: None,
            position_idx: idx,
            bbo_side_type: None,
            bbo_level: None,
            order_filter: None,
        };

        let json = serde_json::to_string(&params).unwrap();
        let decoded: BybitWsPlaceOrderParams = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.position_idx, idx);
    }

    #[rstest]
    fn serialize_amend_params_includes_order_iv_when_set() {
        let params = BybitWsAmendOrderParams {
            category: BybitProductType::Option,
            symbol: Ustr::from("BTC-30JUN25-100000-C"),
            order_id: None,
            order_link_id: Some("test-1".to_string()),
            qty: None,
            price: None,
            trigger_price: None,
            take_profit: None,
            stop_loss: None,
            tp_trigger_by: None,
            sl_trigger_by: None,
            order_iv: Some("0.90".to_string()),
        };

        let json = serde_json::to_string(&params).unwrap();
        assert!(json.contains("\"orderIv\":\"0.90\""));
    }

    #[rstest]
    fn deserialize_account_order_frame_uses_enums() {
        let json = load_test_json("ws_account_order.json");
        let frame: BybitWsAccountOrderMsg = serde_json::from_str(&json).unwrap();
        let order = &frame.data[0];

        assert_eq!(order.cancel_type, BybitCancelType::CancelByUser);
        assert_eq!(order.tp_trigger_by, BybitTriggerType::MarkPrice);
        assert_eq!(order.sl_trigger_by, BybitTriggerType::LastPrice);
        assert_eq!(order.tpsl_mode, Some(BybitTpSlMode::Full));
        assert_eq!(order.create_type, Some(BybitCreateType::CreateByUser));
        assert_eq!(order.side, BybitOrderSide::Buy);
        assert_eq!(order.smp_group, 0);
    }

    #[rstest]
    fn deserialize_account_order_frame_accepts_string_smp_group() {
        let mut json: Value =
            serde_json::from_str(&load_test_json("ws_account_order.json")).unwrap();
        json["data"][0]["smpGroup"] = Value::String("123456789".to_string());

        let frame: BybitWsAccountOrderMsg = serde_json::from_value(json).unwrap();

        assert_eq!(frame.data[0].smp_group, 123_456_789);
    }

    #[rstest]
    fn deserialize_account_order_frame_accepts_string_position_idx() {
        let mut json: Value =
            serde_json::from_str(&load_test_json("ws_account_order.json")).unwrap();
        json["data"][0]["positionIdx"] = Value::String("1".to_string());

        let frame: BybitWsAccountOrderMsg = serde_json::from_value(json).unwrap();

        assert_eq!(frame.data[0].position_idx, 1);
    }

    #[rstest]
    fn deserialize_account_position_frame_accepts_string_integer_fields() {
        let mut json: Value =
            serde_json::from_str(&load_test_json("ws_account_position.json")).unwrap();
        let position = &mut json["data"][0];
        position["positionIdx"] = Value::String("2".to_string());
        position["tradeMode"] = Value::String("1".to_string());
        position["autoAddMargin"] = Value::String("3".to_string());
        position["riskId"] = Value::String("1234".to_string());
        position["adlRankIndicator"] = Value::String("35".to_string());

        let frame: BybitWsAccountPositionMsg = serde_json::from_value(json).unwrap();

        let position = &frame.data[0];
        assert_eq!(position.position_idx, 2);
        assert_eq!(position.trade_mode, 1);
        assert_eq!(position.auto_add_margin, 3);
        assert_eq!(position.risk_id, 1234);
        assert_eq!(position.adl_rank_indicator, 35);
    }

    #[rstest]
    fn deserialize_ws_account_position_without_conditional_fields() {
        // Bybit v5 docs mark `isReduceOnly`, `mmrSysUpdatedTime`, `leverageSysUpdatedTime`
        // and `seq` as conditional fields that may be absent from position snapshots,
        // e.g. once a position has been closed through the UI (see issue #3836).
        let json = r#"{
            "topic": "position",
            "id": "1",
            "creationTime": 1697673900000,
            "data": [{
                "category": "linear",
                "symbol": "LTCUSDT",
                "side": "",
                "size": "0",
                "positionIdx": 0,
                "tradeMode": 0,
                "positionValue": "0",
                "riskId": 1,
                "riskLimitValue": "150",
                "entryPrice": "",
                "markPrice": "70.00",
                "leverage": "10",
                "positionBalance": "0",
                "autoAddMargin": 0,
                "positionIM": "0",
                "positionIMByMp": "0",
                "positionMM": "0",
                "positionMMByMp": "0",
                "liqPrice": "",
                "bustPrice": "",
                "tpslMode": "Full",
                "takeProfit": "0",
                "stopLoss": "0",
                "trailingStop": "0",
                "unrealisedPnl": "0",
                "sessionAvgPrice": "0",
                "curRealisedPnl": "0",
                "cumRealisedPnl": "0",
                "positionStatus": "Normal",
                "adlRankIndicator": 0,
                "createdTime": "1676538056258",
                "updatedTime": "1697673600012"
            }]
        }"#;

        let msg: BybitWsAccountPositionMsg = serde_json::from_str(json)
            .expect("Failed to parse WS account position with missing conditional fields");
        let position = &msg.data[0];
        let serialized = serde_json::to_value(position).unwrap();

        assert!(!position.is_reduce_only);
        assert_eq!(position.seq, -1);
        assert_eq!(position.mmr_sys_updated_time, "");
        assert_eq!(position.leverage_sys_updated_time, "");
        assert_eq!(position.net_delta_ratio, None);
        assert_eq!(serialized.get("netDeltaRatio"), None);
    }

    #[rstest]
    #[case::empty("")]
    #[case::populated("0.01234567890123456789")]
    fn deserialize_position_net_delta_ratio(#[case] expected: &str) {
        let mut json: serde_json::Value = serde_json::from_str(&load_test_json(
            "ws_account_position_portfolio_margin_linear.json",
        ))
        .unwrap();
        json["data"][0]["netDeltaRatio"] = serde_json::json!(expected);

        let message: BybitWsAccountPositionMsg = serde_json::from_value(json).unwrap();

        assert_eq!(message.data[0].net_delta_ratio.as_deref(), Some(expected));
    }
}
