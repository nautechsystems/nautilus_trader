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

//! Binance Spot User Data Stream message types.
//!
//! Pure venue types with no Nautilus model imports. Execution reports and account
//! updates map to JSON payloads. List-status events decode from SBE template 606.

use nautilus_core::serialization::deserialize_decimal_from_str;
use rust_decimal::Decimal;
use serde::Deserialize;
use ustr::Ustr;

use crate::{
    common::enums::{BinanceOrderStatus, BinanceSide, BinanceTimeInForce},
    spot::sbe::spot::{
        contingency_type::ContingencyType, list_order_status::ListOrderStatus,
        list_status_type::ListStatusType,
    },
};

/// Spot-specific execution type for order updates.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BinanceSpotExecutionType {
    /// New order accepted.
    New,
    /// Order canceled.
    Canceled,
    /// Order replaced (cancel-replace).
    Replaced,
    /// Order rejected.
    Rejected,
    /// Trade (partial or full fill).
    Trade,
    /// Order expired (IOC/FOK not filled, or GTD expiration).
    Expired,
    /// Self-trade prevention triggered.
    TradePrevention,
    /// Unknown or undocumented execution type.
    #[serde(other)]
    Unknown,
}

/// Execution report event (`executionReport`) from the Spot user data stream.
///
/// Contains all fields needed to determine order lifecycle state and fill details.
///
/// # References
///
/// - <https://developers.binance.com/docs/binance-spot-api-docs/user-data-stream/event-order-update>
#[derive(Clone, Debug, Deserialize)]
pub struct BinanceSpotExecutionReport {
    /// Event type ("executionReport").
    #[serde(rename = "e")]
    pub event_type: String,
    /// Event time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: i64,
    /// Symbol.
    #[serde(rename = "s")]
    pub symbol: Ustr,
    /// Client order ID.
    #[serde(rename = "c")]
    pub client_order_id: String,
    /// Side.
    #[serde(rename = "S")]
    pub side: BinanceSide,
    /// Order type (LIMIT, MARKET, `STOP_LOSS`, etc.).
    #[serde(rename = "o")]
    pub order_type: String,
    /// Time in force.
    #[serde(rename = "f")]
    pub time_in_force: BinanceTimeInForce,
    /// Original quantity.
    #[serde(rename = "q")]
    pub original_qty: String,
    /// Original price.
    #[serde(rename = "p")]
    pub price: String,
    /// Stop price.
    #[serde(rename = "P")]
    pub stop_price: String,
    /// Current execution type.
    #[serde(rename = "x")]
    pub execution_type: BinanceSpotExecutionType,
    /// Current order status.
    #[serde(rename = "X")]
    pub order_status: BinanceOrderStatus,
    /// Order reject reason (only for Rejected).
    #[serde(rename = "r")]
    pub reject_reason: String,
    /// Order ID.
    #[serde(rename = "i")]
    pub order_id: i64,
    /// Last executed quantity.
    #[serde(rename = "l")]
    pub last_filled_qty: String,
    /// Cumulative filled quantity.
    #[serde(rename = "z")]
    pub cumulative_filled_qty: String,
    /// Last executed price.
    #[serde(rename = "L")]
    pub last_filled_price: String,
    /// Commission amount.
    #[serde(rename = "n")]
    pub commission: String,
    /// Commission asset.
    #[serde(rename = "N", default)]
    pub commission_asset: Option<Ustr>,
    /// Transaction time in milliseconds.
    #[serde(rename = "T")]
    pub transaction_time: i64,
    /// Trade ID (-1 if not a trade).
    #[serde(rename = "t")]
    pub trade_id: i64,
    /// Is the order on the book?
    #[serde(rename = "w")]
    pub is_working: bool,
    /// Is this a maker trade?
    #[serde(rename = "m")]
    pub is_maker: bool,
    /// Order creation time in milliseconds.
    #[serde(rename = "O")]
    pub order_creation_time: i64,
    /// Cumulative quote asset transacted quantity.
    #[serde(rename = "Z")]
    pub cumulative_quote_qty: String,
    /// Original client order ID (for cancel-replace).
    #[serde(rename = "C", default)]
    pub original_client_order_id: Option<String>,
    /// Expiry reason for expired orders.
    #[serde(rename = "eR", default)]
    pub expiry_reason: Option<String>,
}

impl BinanceSpotExecutionReport {
    /// Returns the client order ID of the order this report belongs to.
    ///
    /// When a report results from a cancel request, Binance carries the request's
    /// ID in `c` and the ID of the order being canceled in `C`, which is empty
    /// otherwise.
    #[must_use]
    pub fn order_client_order_id(&self) -> &str {
        match self.original_client_order_id.as_deref() {
            Some(id) if !id.is_empty() => id,
            _ => &self.client_order_id,
        }
    }
}

/// Binance Spot `ListStatusEvent` from SBE template 606.
///
/// Both timestamps retain microsecond precision from the wire. Child symbols match
/// the list symbol. The subscription ID is absent for schema version 0 or an SBE
/// null value. An empty reject reason or `NONE` indicates no rejection.
///
/// # References
///
/// [Spot SBE schema 3:5](https://github.com/binance/binance-spot-api-docs/blob/master/sbe/schemas/spot_3_5.xml).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinanceSpotListStatus {
    pub event_time_us: i64,
    pub transaction_time_us: i64,
    pub order_list_id: i64,
    pub contingency_type: ContingencyType,
    pub list_status_type: ListStatusType,
    pub list_order_status: ListOrderStatus,
    pub subscription_id: Option<u16>,
    pub orders: Vec<BinanceSpotListOrder>,
    pub symbol: Ustr,
    pub list_client_order_id: String,
    pub reject_reason: String,
}

/// Child identity within a Spot order-list lifecycle event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BinanceSpotListOrder {
    pub order_id: i64,
    pub symbol: Ustr,
    pub client_order_id: String,
}

/// Account position update event (`outboundAccountPosition`).
///
/// Sent whenever there is a balance change (not associated with an order).
///
/// # References
///
/// - <https://developers.binance.com/docs/binance-spot-api-docs/user-data-stream/event-outbound-account-position>
#[derive(Clone, Debug, Deserialize)]
pub struct BinanceSpotAccountPositionMsg {
    /// Event type ("outboundAccountPosition").
    #[serde(rename = "e")]
    pub event_type: String,
    /// Event time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: i64,
    /// Last account update time.
    #[serde(rename = "u")]
    pub last_update_time: i64,
    /// Account balances.
    #[serde(rename = "B")]
    pub balances: Vec<BinanceSpotBalanceEntry>,
}

/// Individual balance entry within an account position update.
#[derive(Clone, Debug, Deserialize)]
pub struct BinanceSpotBalanceEntry {
    /// Asset name.
    #[serde(rename = "a")]
    pub asset: Ustr,
    /// Free balance.
    #[serde(rename = "f", deserialize_with = "deserialize_decimal_from_str")]
    pub free: Decimal,
    /// Locked balance.
    #[serde(rename = "l", deserialize_with = "deserialize_decimal_from_str")]
    pub locked: Decimal,
}

/// Balance update event (`balanceUpdate`).
///
/// Sent when a deposit or withdrawal is processed, or when balances change
/// outside of trading (e.g., interest, fees).
///
/// # References
///
/// - <https://developers.binance.com/docs/binance-spot-api-docs/user-data-stream/event-balance-update>
#[derive(Clone, Debug, Deserialize)]
pub struct BinanceSpotBalanceUpdateMsg {
    /// Event type ("balanceUpdate").
    #[serde(rename = "e")]
    pub event_type: String,
    /// Event time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: i64,
    /// Asset.
    #[serde(rename = "a")]
    pub asset: Ustr,
    /// Balance delta.
    #[serde(rename = "d")]
    pub delta: String,
    /// Clear time in milliseconds.
    #[serde(rename = "T")]
    pub clear_time: i64,
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;
    use crate::common::testing::{load_event_fixture, load_fixture_string};

    #[rstest]
    fn test_deserialize_execution_report_new() {
        let json = load_event_fixture("spot/user_data_json/execution_report_wrapped.json");
        let msg: BinanceSpotExecutionReport = serde_json::from_value(json).unwrap();

        assert_eq!(msg.event_type, "executionReport");
        assert_eq!(msg.symbol.as_str(), "ETHBTC");
        assert_eq!(msg.execution_type, BinanceSpotExecutionType::New);
        assert_eq!(msg.order_status, BinanceOrderStatus::New);
        assert_eq!(msg.order_id, 4_293_153);
        assert_eq!(msg.side, BinanceSide::Buy);
    }

    #[rstest]
    fn test_deserialize_execution_report_trade() {
        let json = load_fixture_string("spot/user_data_json/execution_report_trade.json");
        let msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();

        assert_eq!(msg.execution_type, BinanceSpotExecutionType::Trade);
        assert_eq!(msg.order_status, BinanceOrderStatus::Filled);
        assert_eq!(msg.trade_id, 98_765_432);
        assert_eq!(msg.last_filled_qty, "1.00000000");
        assert_eq!(msg.last_filled_price, "2500.00000000");
        assert!(msg.is_maker);
    }

    #[rstest]
    fn test_deserialize_execution_report_canceled() {
        let json = load_fixture_string("spot/user_data_json/execution_report_canceled.json");
        let msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();

        assert_eq!(msg.execution_type, BinanceSpotExecutionType::Canceled);
        assert_eq!(msg.order_status, BinanceOrderStatus::Canceled);
    }

    #[rstest]
    fn test_deserialize_execution_report_expiry_reason() {
        let json = load_fixture_string("spot/user_data_json/execution_report_expired.json");
        let msg: BinanceSpotExecutionReport = serde_json::from_str(&json).unwrap();

        assert_eq!(msg.execution_type, BinanceSpotExecutionType::Expired);
        assert_eq!(msg.order_status, BinanceOrderStatus::Expired);
        assert_eq!(msg.expiry_reason.as_deref(), Some("INSUFFICIENT_LIQUIDITY"));
    }

    #[rstest]
    fn test_deserialize_account_position() {
        let json = load_event_fixture("spot/user_data_json/account_position_wrapped.json");
        let msg: BinanceSpotAccountPositionMsg = serde_json::from_value(json).unwrap();

        assert_eq!(msg.event_type, "outboundAccountPosition");
        assert!(!msg.balances.is_empty());
        assert_eq!(msg.balances[0].asset.as_str(), "ETH");
    }

    #[rstest]
    fn test_deserialize_balance_update() {
        let json = load_event_fixture("spot/user_data_json/balance_update_wrapped.json");
        let msg: BinanceSpotBalanceUpdateMsg = serde_json::from_value(json).unwrap();

        assert_eq!(msg.event_type, "balanceUpdate");
        assert_eq!(msg.asset.as_str(), "BTC");
        assert_eq!(msg.delta, "100.00000000");
    }
}
