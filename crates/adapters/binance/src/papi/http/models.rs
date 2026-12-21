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

//! Binance Portfolio Margin (PAPI) HTTP response models.
//!
//! Decimal values require JSON strings that parse exactly as [`Decimal`]. Trailing fractional
//! zeros count toward [`Decimal::MAX_SCALE`].
//!
//! Optional decimal fields deserialize to `None` when omitted or set to JSON `null` or `""`.
//! Margin order `preventedQuantity` also maps the string `"null"` to `None`.
//! An explicit `"0"` deserializes to `Some(Decimal::ZERO)`.

use rust_decimal::Decimal;
use serde::Deserialize;
use ustr::Ustr;

use crate::{
    common::enums::{
        BinanceAlgoStatus, BinanceAlgoType, BinanceFuturesOrderType, BinancePositionSide,
        BinancePriceMatch, BinanceSelfTradePreventionMode, BinanceSide, BinanceTimeInForce,
        BinanceWorkingType,
    },
    papi::serialization::{
        deserialize_child_order_id, deserialize_exact_decimal, deserialize_optional_exact_decimal,
        deserialize_optional_prevented_match_id, deserialize_optional_prevented_qty,
    },
};

/// Response from `GET /papi/v1/balance`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(untagged)]
pub enum BinancePapiBalanceResponse {
    /// Balance entries for all assets.
    List(Vec<BinancePapiBalance>),
    /// Balance entry for one requested asset.
    Single(Box<BinancePapiBalance>),
}

/// Portfolio Margin balance entry for one asset.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiBalance {
    /// Asset code.
    pub asset: Ustr,
    /// Total wallet balance.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub total_wallet_balance: Option<Decimal>,
    /// Cross-Margin assets, equal to free plus locked.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub cross_margin_asset: Option<Decimal>,
    /// Borrowed principal.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub cross_margin_borrowed: Option<Decimal>,
    /// Free cross-Margin wallet amount.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub cross_margin_free: Option<Decimal>,
    /// Cross-Margin interest.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub cross_margin_interest: Option<Decimal>,
    /// Locked cross-Margin wallet amount.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub cross_margin_locked: Option<Decimal>,
    /// USD-M wallet component.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub um_wallet_balance: Option<Decimal>,
    /// USD-M unrealized PnL.
    #[serde(
        rename = "umUnrealizedPNL",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub um_unrealized_pnl: Option<Decimal>,
    /// COIN-M wallet component.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub cm_wallet_balance: Option<Decimal>,
    /// COIN-M unrealized PnL.
    #[serde(
        rename = "cmUnrealizedPNL",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub cm_unrealized_pnl: Option<Decimal>,
    /// Last update time in milliseconds.
    #[serde(default)]
    pub update_time: Option<i64>,
    /// Reported negative balance.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub negative_balance: Option<Decimal>,
}

/// Portfolio Margin account information from `GET /papi/v1/account`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiAccountInfo {
    /// Portfolio Margin maintenance margin rate.
    #[serde(
        rename = "uniMMR",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub uni_mmr: Option<Decimal>,
    /// Account equity in USD.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub account_equity: Option<Decimal>,
    /// Account equity without collateral rate in USD.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub actual_equity: Option<Decimal>,
    /// Account-level initial margin requirement.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub account_initial_margin: Option<Decimal>,
    /// Account-level maintenance margin requirement in USD.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub account_maint_margin: Option<Decimal>,
    /// Reported account status.
    #[serde(default)]
    pub account_status: Option<Ustr>,
    /// Maximum transfer-out capacity in USD.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub virtual_max_withdraw_amount: Option<Decimal>,
    /// Reported total available balance.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub total_available_balance: Option<Decimal>,
    /// Reported total Margin open-order loss in USD.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub total_margin_open_loss: Option<Decimal>,
    /// Last update time in milliseconds.
    #[serde(default)]
    pub update_time: Option<i64>,
}

/// Shared USD-M or COIN-M account asset details.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiFuturesAsset {
    /// Asset code.
    pub asset: Ustr,
    /// Cross wallet balance.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub cross_wallet_balance: Option<Decimal>,
    /// Cross unrealized PnL.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub cross_un_pnl: Option<Decimal>,
    /// Maintenance margin requirement.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub maint_margin: Option<Decimal>,
    /// Total initial margin requirement with the current mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub initial_margin: Option<Decimal>,
    /// Initial margin requirement for positions with the current mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub position_initial_margin: Option<Decimal>,
    /// Initial margin requirement for open orders with the current mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub open_order_initial_margin: Option<Decimal>,
    /// Last update time in milliseconds.
    #[serde(default)]
    pub update_time: Option<i64>,
}

/// USD-M account details from `GET /papi/v1/um/account`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct BinancePapiUmAccount {
    /// Account assets.
    #[serde(default)]
    pub assets: Option<Vec<BinancePapiFuturesAsset>>,
    /// Positions for all symbols returned by the venue.
    #[serde(default)]
    pub positions: Option<Vec<BinancePapiUmPosition>>,
}

/// USD-M account details from `GET /papi/v2/um/account`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct BinancePapiUmAccountV2 {
    /// Account assets.
    #[serde(default)]
    pub assets: Option<Vec<BinancePapiFuturesAsset>>,
    /// Positions for all symbols returned by the venue.
    #[serde(default)]
    pub positions: Option<Vec<BinancePapiUmPositionV2>>,
}

/// COIN-M account details from `GET /papi/v1/cm/account`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
pub struct BinancePapiCmAccount {
    /// Account assets.
    #[serde(default)]
    pub assets: Option<Vec<BinancePapiFuturesAsset>>,
    /// Positions for all symbols returned by the venue.
    #[serde(default)]
    pub positions: Option<Vec<BinancePapiCmPosition>>,
}

/// USD-M V1 position details.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiUmPosition {
    /// Symbol name.
    pub symbol: Ustr,
    /// Total initial margin requirement with the current mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub initial_margin: Option<Decimal>,
    /// Maintenance margin requirement.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub maint_margin: Option<Decimal>,
    /// Unrealized profit.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub unrealized_profit: Option<Decimal>,
    /// Initial margin requirement for the position with the current mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub position_initial_margin: Option<Decimal>,
    /// Initial margin requirement for open orders with the current mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub open_order_initial_margin: Option<Decimal>,
    /// Current initial leverage.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub leverage: Option<Decimal>,
    /// Average entry price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub entry_price: Option<Decimal>,
    /// Maximum available notional with the current leverage.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub max_notional: Option<Decimal>,
    /// Bid notional; Binance documents this as ignore.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub bid_notional: Option<Decimal>,
    /// Ask notional; Binance documents this as ignore.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub ask_notional: Option<Decimal>,
    /// Position side reported by the venue.
    pub position_side: Ustr,
    /// Signed position amount.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub position_amt: Option<Decimal>,
    /// Last update time in milliseconds.
    #[serde(default)]
    pub update_time: Option<i64>,
}

/// USD-M V2 position details.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiUmPositionV2 {
    /// Symbol name.
    pub symbol: Ustr,
    /// Total initial margin requirement with the current mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub initial_margin: Option<Decimal>,
    /// Maintenance margin requirement.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub maint_margin: Option<Decimal>,
    /// Unrealized profit.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub unrealized_profit: Option<Decimal>,
    /// Position side reported by the venue.
    pub position_side: Ustr,
    /// Signed position amount.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub position_amt: Option<Decimal>,
    /// Last update time in milliseconds.
    #[serde(default)]
    pub update_time: Option<i64>,
    /// Position notional.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub notional: Option<Decimal>,
}

/// COIN-M position details.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiCmPosition {
    /// Symbol name.
    pub symbol: Ustr,
    /// Signed position amount.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub position_amt: Option<Decimal>,
    /// Total initial margin requirement with the latest mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub initial_margin: Option<Decimal>,
    /// Maintenance margin requirement.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub maint_margin: Option<Decimal>,
    /// Unrealized profit or loss.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub unrealized_profit: Option<Decimal>,
    /// Initial margin requirement for the position with the latest mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub position_initial_margin: Option<Decimal>,
    /// Initial margin requirement for open orders with the latest mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub open_order_initial_margin: Option<Decimal>,
    /// Current initial leverage.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub leverage: Option<Decimal>,
    /// Position side reported by the venue.
    pub position_side: Ustr,
    /// Average entry price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub entry_price: Option<Decimal>,
    /// Maximum quantity of the base asset.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub max_qty: Option<Decimal>,
    /// Last update time in milliseconds.
    #[serde(default)]
    pub update_time: Option<i64>,
}

/// USD-M position risk row from the array returned by `GET /papi/v1/um/positionRisk`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiUmPositionRisk {
    /// USD-M symbol, such as `ETHUSDT`.
    pub symbol: Ustr,
    /// Venue side, such as `BOTH`, `LONG`, or `SHORT`.
    pub position_side: Ustr,
    /// Signed position amount.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub position_amt: Option<Decimal>,
    /// Average entry price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub entry_price: Option<Decimal>,
    /// Mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub mark_price: Option<Decimal>,
    /// Unrealized profit or loss.
    #[serde(
        rename = "unRealizedProfit",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub unrealized_profit: Option<Decimal>,
    /// Liquidation price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub liquidation_price: Option<Decimal>,
    /// Current initial leverage.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub leverage: Option<Decimal>,
    /// Position notional with the venue's original sign.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub notional: Option<Decimal>,
    /// Maximum notional with the current leverage.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub max_notional_value: Option<Decimal>,
    /// Last update time in milliseconds.
    #[serde(default)]
    pub update_time: Option<i64>,
}

/// COIN-M position risk row from the array returned by `GET /papi/v1/cm/positionRisk`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiCmPositionRisk {
    /// COIN-M symbol, such as `ETHUSD_PERP`.
    pub symbol: Ustr,
    /// Venue side, such as `BOTH`, `LONG`, or `SHORT`.
    pub position_side: Ustr,
    /// Signed position amount.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub position_amt: Option<Decimal>,
    /// Average entry price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub entry_price: Option<Decimal>,
    /// Mark price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub mark_price: Option<Decimal>,
    /// Unrealized profit or loss.
    #[serde(
        rename = "unRealizedProfit",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub unrealized_profit: Option<Decimal>,
    /// Liquidation price.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub liquidation_price: Option<Decimal>,
    /// Current initial leverage.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub leverage: Option<Decimal>,
    /// Position notional with the venue's original sign.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub notional_value: Option<Decimal>,
    /// Maximum quantity of the base asset.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub max_qty: Option<Decimal>,
    /// Last update time in milliseconds.
    #[serde(default)]
    pub update_time: Option<i64>,
}

/// USD-M order returned by `GET /papi/v1/um/order`.
///
/// `GET /papi/v1/um/forceOrders` returns an array of these orders.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiUmOrder {
    /// Contract symbol.
    pub symbol: Ustr,
    /// Venue order ID.
    pub order_id: i64,
    /// Client order ID.
    pub client_order_id: String,
    /// Original order quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub orig_qty: Decimal,
    /// Executed quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub executed_qty: Decimal,
    /// Cumulative executed quantity in the quote asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub cum_quote: Decimal,
    /// Order price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub price: Decimal,
    /// Average execution price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub avg_price: Decimal,
    /// Order side.
    pub side: BinanceSide,
    /// Venue position side. `BOTH` denotes One-way Mode.
    pub position_side: Ustr,
    /// Venue order status.
    pub status: Ustr,
    /// Venue time in force.
    pub time_in_force: Ustr,
    /// Current venue order type.
    #[serde(rename = "type")]
    pub order_type: Ustr,
    /// Original venue order type.
    pub orig_type: Ustr,
    /// Whether the order can only reduce the position.
    pub reduce_only: bool,
    /// Venue self-trade prevention mode, if reported.
    #[serde(default)]
    pub self_trade_prevention_mode: Option<Ustr>,
    /// Scheduled cancellation time for a GTD order in milliseconds. Preserves a reported `0`.
    #[serde(default)]
    pub good_till_date: Option<i64>,
    /// Venue price match mode, if reported.
    #[serde(default)]
    pub price_match: Option<Ustr>,
    /// Order creation time in milliseconds.
    pub time: i64,
    /// Last update time in milliseconds.
    pub update_time: i64,
}

/// COIN-M order returned by `GET /papi/v1/cm/order`.
///
/// `GET /papi/v1/cm/forceOrders` returns an array of these orders.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiCmOrder {
    /// Contract symbol.
    pub symbol: Ustr,
    /// Venue order ID.
    pub order_id: i64,
    /// Client order ID.
    pub client_order_id: String,
    /// Underlying pair shared by contracts, such as `ETHUSD`.
    pub pair: Ustr,
    /// Original order quantity in contracts.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub orig_qty: Decimal,
    /// Executed quantity in contracts.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub executed_qty: Decimal,
    /// Cumulative executed quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub cum_base: Decimal,
    /// Order price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub price: Decimal,
    /// Average execution price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub avg_price: Decimal,
    /// Order side.
    pub side: BinanceSide,
    /// Venue position side. `BOTH` denotes One-way Mode.
    pub position_side: Ustr,
    /// Venue order status.
    pub status: Ustr,
    /// Venue time in force.
    pub time_in_force: Ustr,
    /// Current venue order type.
    #[serde(rename = "type")]
    pub order_type: Ustr,
    /// Original venue order type.
    pub orig_type: Ustr,
    /// Whether the order can only reduce the position.
    pub reduce_only: bool,
    /// Order creation time in milliseconds.
    pub time: i64,
    /// Last update time in milliseconds.
    pub update_time: i64,
}

/// USD-M or COIN-M Portfolio Margin Futures algo order.
///
/// For `GET /papi/v1/{um,cm}/algo/` queries, `algoOrder` returns an object.
/// `openAlgoOrders` and `allAlgoOrders` return arrays of objects.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiFuturesAlgoOrder {
    /// Venue algo order ID.
    pub algo_id: i64,
    /// Client algo order ID.
    pub client_algo_id: String,
    /// Algo service order category, such as `CONDITIONAL`.
    pub algo_type: BinanceAlgoType,
    /// Conditional order type, such as `STOP`.
    pub order_type: BinanceFuturesOrderType,
    /// Contract symbol.
    pub symbol: Ustr,
    /// Order side.
    pub side: BinanceSide,
    /// Venue position side. [`BinancePositionSide::Both`] denotes One-way Mode.
    pub position_side: BinancePositionSide,
    /// Venue time in force.
    pub time_in_force: BinanceTimeInForce,
    /// Order quantity in the base asset (USD-M) or in contracts (COIN-M).
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub quantity: Decimal,
    /// Algo order lifecycle status.
    pub algo_status: BinanceAlgoStatus,
    /// Matching-engine child order ID. Missing, null, and empty IDs deserialize to `None`.
    #[serde(default, deserialize_with = "deserialize_child_order_id")]
    pub actual_order_id: Option<i64>,
    /// Child order price reported by the algo service.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub actual_price: Option<Decimal>,
    /// Trigger price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub trigger_price: Decimal,
    /// Order price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub price: Decimal,
    /// Venue self-trade prevention mode, if reported.
    pub self_trade_prevention_mode: Option<BinanceSelfTradePreventionMode>,
    /// Trigger price reference.
    pub working_type: BinanceWorkingType,
    /// Venue price match mode, if reported.
    pub price_match: Option<BinancePriceMatch>,
    /// Whether the order closes the entire position.
    pub close_position: bool,
    /// Whether price protection is enabled.
    pub price_protect: bool,
    /// Whether the order can only reduce the position.
    pub reduce_only: bool,
    /// Order creation time in milliseconds.
    pub create_time: i64,
    /// Last update time in milliseconds.
    pub update_time: i64,
    /// Trigger time in milliseconds.
    pub trigger_time: i64,
    /// Good-till-date expiry in milliseconds. Preserves a reported `0`, including for GTC orders.
    pub good_till_date: Option<i64>,
}

/// Margin order from `GET /papi/v1/margin/order`.
///
/// The venue string `"null"` deserializes to `None` in both prevention fields.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiMarginAccountOrder {
    /// Trading pair symbol.
    pub symbol: Ustr,
    /// Venue order ID.
    pub order_id: i64,
    /// Client order ID.
    pub client_order_id: String,
    /// Original order quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub orig_qty: Decimal,
    /// Executed quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub executed_qty: Decimal,
    /// Cumulative executed quote quantity. Preserves the negative value Binance uses when this
    /// quantity is unavailable for a historical order.
    #[serde(
        rename = "cummulativeQuoteQty",
        deserialize_with = "deserialize_exact_decimal"
    )]
    pub cumulative_quote_qty: Decimal,
    /// Iceberg quantity in the base asset, if reported.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub iceberg_qty: Option<Decimal>,
    /// Order price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub price: Decimal,
    /// Stop price, if reported.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub stop_price: Option<Decimal>,
    /// Order side.
    pub side: BinanceSide,
    /// Venue order status.
    pub status: Ustr,
    /// Venue time in force.
    pub time_in_force: Ustr,
    /// Venue order type.
    #[serde(rename = "type")]
    pub order_type: Ustr,
    /// Whether the order is working.
    pub is_working: bool,
    /// Venue account ID, if reported.
    #[serde(default)]
    pub account_id: Option<i64>,
    /// Venue self-trade prevention mode, if reported.
    #[serde(default)]
    pub self_trade_prevention_mode: Option<Ustr>,
    /// Prevented match ID, if reported.
    #[serde(default, deserialize_with = "deserialize_optional_prevented_match_id")]
    pub prevented_match_id: Option<String>,
    /// Prevented base quantity, if reported.
    #[serde(
        default,
        rename = "preventedQuantity",
        deserialize_with = "deserialize_optional_prevented_qty"
    )]
    pub prevented_qty: Option<Decimal>,
    /// Order event time in milliseconds.
    pub time: i64,
    /// Last update time in milliseconds.
    pub update_time: i64,
}

/// Page of Cross-Margin forced orders from `GET /papi/v1/margin/forceOrders`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiMarginForceOrdersResponse {
    /// Orders on this page.
    pub rows: Vec<BinancePapiMarginForceOrder>,
    /// Total number of matching orders across pages, as reported by Binance.
    pub total: i64,
}

/// Cross-Margin forced order row in [`BinancePapiMarginForceOrdersResponse`].
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiMarginForceOrder {
    /// Trading pair symbol as reported, including empty and whitespace-only strings.
    /// An omitted field or JSON `null` decodes to `None`.
    pub symbol: Option<Ustr>,
    /// Venue order ID, if reported.
    pub order_id: Option<i64>,
    /// Order quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub qty: Decimal,
    /// Executed quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub executed_qty: Decimal,
    /// Order price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub price: Decimal,
    /// Average execution price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub avg_price: Decimal,
    /// Order side.
    pub side: BinanceSide,
    /// Venue time in force.
    pub time_in_force: Ustr,
    /// Last update time in milliseconds.
    pub updated_time: i64,
}

/// USD-M trade from the array returned by `GET /papi/v1/um/userTrades`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiUmAccountTrade {
    /// Contract symbol.
    pub symbol: Ustr,
    /// Venue trade ID.
    pub id: i64,
    /// Venue order ID.
    pub order_id: i64,
    /// Account side of the trade.
    pub side: BinanceSide,
    /// Execution price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub price: Decimal,
    /// Executed quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub qty: Decimal,
    /// Realized profit or loss.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub realized_pnl: Decimal,
    /// Executed quantity in the quote asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub quote_qty: Decimal,
    /// Commission with the venue's original sign, if reported.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub commission: Option<Decimal>,
    /// Commission asset, if reported.
    #[serde(default)]
    pub commission_asset: Option<Ustr>,
    /// Trade time in milliseconds.
    pub time: i64,
    /// Whether the account was the buyer.
    pub buyer: bool,
    /// Whether the account provided liquidity.
    pub maker: bool,
    /// Venue position side, such as `BOTH`, `LONG`, or `SHORT`.
    pub position_side: Ustr,
}

/// COIN-M trade from the array returned by `GET /papi/v1/cm/userTrades`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiCmAccountTrade {
    /// Contract symbol.
    pub symbol: Ustr,
    /// Venue trade ID.
    pub id: i64,
    /// Venue order ID.
    pub order_id: i64,
    /// Underlying pair shared by contracts, such as `ETHUSD`.
    pub pair: Ustr,
    /// Account side of the trade.
    pub side: BinanceSide,
    /// Execution price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub price: Decimal,
    /// Executed quantity in contracts.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub qty: Decimal,
    /// Realized profit or loss.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub realized_pnl: Decimal,
    /// Margin asset for the contract.
    pub margin_asset: Ustr,
    /// Executed quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub base_qty: Decimal,
    /// Commission with the venue's original sign, if reported.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub commission: Option<Decimal>,
    /// Commission asset, if reported.
    #[serde(default)]
    pub commission_asset: Option<Ustr>,
    /// Trade time in milliseconds.
    pub time: i64,
    /// Whether the account was the buyer.
    pub buyer: bool,
    /// Whether the account provided liquidity.
    pub maker: bool,
    /// Venue position side, such as `BOTH`, `LONG`, or `SHORT`.
    pub position_side: Ustr,
}

/// Margin trade from the array returned by `GET /papi/v1/margin/myTrades`.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePapiMarginAccountTrade {
    /// Trading pair symbol.
    pub symbol: Ustr,
    /// Venue trade ID.
    pub id: i64,
    /// Venue order ID.
    pub order_id: i64,
    /// Execution price.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub price: Decimal,
    /// Executed quantity in the base asset.
    #[serde(deserialize_with = "deserialize_exact_decimal")]
    pub qty: Decimal,
    /// Commission with the venue's original sign, if reported.
    #[serde(default, deserialize_with = "deserialize_optional_exact_decimal")]
    pub commission: Option<Decimal>,
    /// Commission asset, if reported.
    #[serde(default)]
    pub commission_asset: Option<Ustr>,
    /// Trade time in milliseconds.
    pub time: i64,
    /// Whether the account was the buyer.
    pub is_buyer: bool,
    /// Whether the account provided liquidity.
    pub is_maker: bool,
    /// Binance's `isBestMatch` response flag.
    pub is_best_match: bool,
}

#[cfg(test)]
mod tests {
    use rstest::{fixture, rstest};
    use rust_decimal_macros::dec;
    use serde_json::{Map, Value};

    use super::*;

    #[fixture]
    fn position_risk_edge_cases() -> Map<String, Value> {
        serde_json::from_str(include_str!(
            "../../../test_data/papi/http_json/position_risk_edge_cases.json"
        ))
        .unwrap()
    }

    #[rstest]
    fn test_position_risk_preserves_zero_and_absent_values(
        mut position_risk_edge_cases: Map<String, Value>,
    ) {
        let body = position_risk_edge_cases.remove("zero_and_absent").unwrap();

        let um: Vec<BinancePapiUmPositionRisk> = serde_json::from_value(body.clone()).unwrap();
        let cm: Vec<BinancePapiCmPositionRisk> = serde_json::from_value(body).unwrap();

        assert_eq!(
            um,
            [BinancePapiUmPositionRisk {
                symbol: Ustr::from("ETHUSDT"),
                position_side: Ustr::from("BOTH"),
                position_amt: Some(Decimal::ZERO),
                entry_price: None,
                mark_price: None,
                unrealized_profit: None,
                liquidation_price: None,
                leverage: None,
                notional: None,
                max_notional_value: None,
                update_time: Some(0),
            }]
        );
        assert_eq!(
            cm,
            [BinancePapiCmPositionRisk {
                symbol: Ustr::from("ETHUSDT"),
                position_side: Ustr::from("BOTH"),
                position_amt: Some(Decimal::ZERO),
                entry_price: None,
                mark_price: None,
                unrealized_profit: None,
                liquidation_price: None,
                leverage: None,
                notional_value: None,
                max_qty: None,
                update_time: Some(0),
            }]
        );
    }

    #[rstest]
    fn test_position_risk_accepts_empty_arrays(mut position_risk_edge_cases: Map<String, Value>) {
        let body = position_risk_edge_cases.remove("empty").unwrap();

        let um: Vec<BinancePapiUmPositionRisk> = serde_json::from_value(body.clone()).unwrap();
        let cm: Vec<BinancePapiCmPositionRisk> = serde_json::from_value(body).unwrap();

        assert_eq!(um, []);
        assert_eq!(cm, []);
    }

    #[rstest]
    #[case::object("object", "expected a sequence")]
    #[case::missing_symbol("missing_symbol", "missing field `symbol`")]
    #[case::missing_side("missing_side", "missing field `positionSide`")]
    #[case::invalid_decimal("invalid_decimal", "Invalid decimal")]
    #[case::numeric_decimal("numeric_decimal", "expected a string")]
    #[case::excess_precision("excess_precision", "high precision")]
    #[case::invalid_time("invalid_time", "expected i64")]
    fn test_position_risk_rejects_malformed_response(
        mut position_risk_edge_cases: Map<String, Value>,
        #[case] name: &str,
        #[case] expected: &str,
    ) {
        let body = position_risk_edge_cases.remove(name).unwrap();

        let um_err =
            serde_json::from_value::<Vec<BinancePapiUmPositionRisk>>(body.clone()).unwrap_err();
        let cm_err = serde_json::from_value::<Vec<BinancePapiCmPositionRisk>>(body).unwrap_err();

        assert!(um_err.to_string().contains(expected), "{um_err}");
        assert!(cm_err.to_string().contains(expected), "{cm_err}");
    }

    #[fixture]
    fn account_trade_edge_cases() -> Map<String, Value> {
        serde_json::from_str(include_str!(
            "../../../test_data/papi/http_json/account_trade_edge_cases.json"
        ))
        .unwrap()
    }

    #[rstest]
    fn test_account_trades_accept_empty_arrays(mut account_trade_edge_cases: Map<String, Value>) {
        let body = account_trade_edge_cases.remove("empty").unwrap();

        let um: Vec<BinancePapiUmAccountTrade> = serde_json::from_value(body.clone()).unwrap();
        let cm: Vec<BinancePapiCmAccountTrade> = serde_json::from_value(body.clone()).unwrap();
        let margin: Vec<BinancePapiMarginAccountTrade> = serde_json::from_value(body).unwrap();

        assert_eq!(um, []);
        assert_eq!(cm, []);
        assert_eq!(margin, []);
    }

    #[rstest]
    fn test_account_trades_reject_non_array(mut account_trade_edge_cases: Map<String, Value>) {
        let body = account_trade_edge_cases.remove("object").unwrap();

        let um =
            serde_json::from_value::<Vec<BinancePapiUmAccountTrade>>(body.clone()).unwrap_err();
        let cm =
            serde_json::from_value::<Vec<BinancePapiCmAccountTrade>>(body.clone()).unwrap_err();
        let margin =
            serde_json::from_value::<Vec<BinancePapiMarginAccountTrade>>(body).unwrap_err();

        for e in [um, cm, margin] {
            assert!(e.to_string().contains("expected a sequence"), "{e}");
        }
    }

    #[rstest]
    #[case::missing_id("um_missing_id", "missing field `id`")]
    #[case::numeric_quote_qty("um_numeric_quote_qty", "expected a string")]
    fn test_um_account_trades_reject_malformed_rows(
        mut account_trade_edge_cases: Map<String, Value>,
        #[case] name: &str,
        #[case] expected: &str,
    ) {
        let body = account_trade_edge_cases.remove(name).unwrap();
        let e = serde_json::from_value::<Vec<BinancePapiUmAccountTrade>>(body).unwrap_err();

        assert!(e.to_string().contains(expected), "{e}");
    }

    #[rstest]
    fn test_cm_account_trades_reject_inexact_base_qty(
        mut account_trade_edge_cases: Map<String, Value>,
    ) {
        let body = account_trade_edge_cases
            .remove("cm_inexact_base_qty")
            .unwrap();
        let e = serde_json::from_value::<Vec<BinancePapiCmAccountTrade>>(body).unwrap_err();

        assert!(e.to_string().contains("high precision"), "{e}");
    }

    #[rstest]
    #[case::invalid_commission("margin_invalid_commission", "Invalid decimal")]
    #[case::invalid_maker("margin_invalid_maker", "expected a boolean")]
    #[case::invalid_time("margin_invalid_time", "expected i64")]
    fn test_margin_account_trades_reject_malformed_rows(
        mut account_trade_edge_cases: Map<String, Value>,
        #[case] name: &str,
        #[case] expected: &str,
    ) {
        let body = account_trade_edge_cases.remove(name).unwrap();
        let e = serde_json::from_value::<Vec<BinancePapiMarginAccountTrade>>(body).unwrap_err();

        assert!(e.to_string().contains(expected), "{e}");
    }

    #[rstest]
    fn test_balance_list_response_decodes_all_fields() {
        let response: BinancePapiBalanceResponse = serde_json::from_str(include_str!(
            "../../../test_data/papi/http_json/balance_list_response.json"
        ))
        .unwrap();

        let BinancePapiBalanceResponse::List(balances) = response else {
            panic!("expected list response");
        };

        assert_eq!(balances.len(), 2);

        let usdt = &balances[0];
        assert_eq!(usdt.asset, Ustr::from("USDT"));
        assert_eq!(
            usdt.total_wallet_balance,
            Some(dec!(250.125000000000000001))
        );
        assert_eq!(usdt.cross_margin_asset, Some(dec!(140.500000000000000002)));
        assert_eq!(usdt.cross_margin_borrowed, Some(dec!(12.25)));
        assert_eq!(usdt.cross_margin_free, Some(dec!(125.25)));
        assert_eq!(usdt.cross_margin_interest, Some(dec!(0.75)));
        assert_eq!(usdt.cross_margin_locked, Some(dec!(15.25)));
        assert_eq!(usdt.um_wallet_balance, Some(dec!(80.5)));
        assert_eq!(usdt.um_unrealized_pnl, Some(dec!(-2.5)));
        assert_eq!(usdt.cm_wallet_balance, Some(dec!(25.25)));
        assert_eq!(usdt.cm_unrealized_pnl, Some(Decimal::ZERO));
        assert_eq!(usdt.update_time, Some(1_700_000_000_123));
        assert_eq!(usdt.negative_balance, Some(Decimal::ZERO));

        let btc = &balances[1];
        assert_eq!(btc.asset, Ustr::from("BTC"));
        assert_eq!(btc.total_wallet_balance, Some(dec!(0.050000000000000001)));
        assert_eq!(btc.cross_margin_asset, Some(dec!(0.020000000000000001)));
        assert_eq!(btc.cross_margin_borrowed, Some(dec!(0.005)));
        assert_eq!(btc.cross_margin_free, Some(dec!(0.015)));
        assert_eq!(btc.cross_margin_interest, Some(dec!(0.0001)));
        assert_eq!(btc.cross_margin_locked, Some(dec!(0.005)));
        assert_eq!(btc.um_wallet_balance, Some(dec!(0.01)));
        assert_eq!(btc.um_unrealized_pnl, None);
        assert_eq!(btc.cm_wallet_balance, Some(dec!(0.02)));
        assert_eq!(btc.cm_unrealized_pnl, Some(dec!(-0.0002)));
        assert_eq!(btc.update_time, Some(1_700_000_000_456));
        assert_eq!(btc.negative_balance, Some(dec!(-0.003)));
    }

    #[rstest]
    fn test_balance_single_response_distinguishes_missing_empty_and_zero() {
        let response: BinancePapiBalanceResponse = serde_json::from_str(include_str!(
            "../../../test_data/papi/http_json/balance_single_response.json"
        ))
        .unwrap();

        let BinancePapiBalanceResponse::Single(balance) = response else {
            panic!("expected single response");
        };

        assert_eq!(balance.asset, Ustr::from("USDT"));
        assert_eq!(balance.total_wallet_balance, Some(dec!(42.00000001)));
        assert_eq!(balance.cross_margin_asset, None);
        assert_eq!(balance.cross_margin_borrowed, Some(Decimal::ZERO));
        assert_eq!(balance.cross_margin_free, Some(dec!(40.00000001)));
        assert_eq!(balance.cross_margin_interest, None);
        assert_eq!(balance.cross_margin_locked, Some(dec!(2)));
        assert_eq!(balance.um_wallet_balance, None);
        assert_eq!(balance.um_unrealized_pnl, None);
        assert_eq!(balance.cm_wallet_balance, Some(Decimal::ZERO));
        assert_eq!(balance.cm_unrealized_pnl, Some(Decimal::ZERO));
        assert_eq!(balance.update_time, Some(1_700_000_000_789));
        assert_eq!(balance.negative_balance, None);
    }

    #[rstest]
    fn test_balance_invalid_decimal_returns_error() {
        let error = serde_json::from_str::<BinancePapiBalance>(include_str!(
            "../../../test_data/papi/http_json/balance_invalid_decimal_response.json"
        ))
        .unwrap_err();

        assert!(error.to_string().contains("Invalid decimal"), "{error}");

        let error = serde_json::from_str::<BinancePapiBalanceResponse>(include_str!(
            "../../../test_data/papi/http_json/balance_invalid_decimal_response.json"
        ))
        .unwrap_err();

        assert!(
            error.to_string().contains("did not match any variant"),
            "{error}"
        );
    }

    #[rstest]
    fn test_account_information_decodes_all_fields() {
        let account: BinancePapiAccountInfo = serde_json::from_str(include_str!(
            "../../../test_data/papi/http_json/account_information_response.json"
        ))
        .unwrap();

        assert_eq!(account.uni_mmr, Some(dec!(0.123456789012345678)));
        assert_eq!(account.account_equity, Some(dec!(1000.000000000000000001)));
        assert_eq!(account.actual_equity, Some(dec!(1250.25)));
        assert_eq!(account.account_initial_margin, Some(dec!(200.5)));
        assert_eq!(account.account_maint_margin, Some(dec!(150.25)));
        assert_eq!(account.account_status, Some(Ustr::from("MARGIN_CALL")));
        assert_eq!(account.virtual_max_withdraw_amount, Some(dec!(300.75)));
        assert_eq!(account.total_available_balance, None);
        assert_eq!(account.total_margin_open_loss, Some(Decimal::ZERO));
        assert_eq!(account.update_time, Some(1_700_000_001_000));
    }

    #[rstest]
    fn test_um_account_v1_decodes_assets_and_positions() {
        let account: BinancePapiUmAccount = serde_json::from_str(include_str!(
            "../../../test_data/papi/http_json/um_account_detail_v1_response.json"
        ))
        .unwrap();
        let assets = account.assets.unwrap();
        let positions = account.positions.unwrap();
        assert_eq!(assets.len(), 1);
        assert_eq!(positions.len(), 1);

        let asset = &assets[0];
        assert_eq!(asset.asset, Ustr::from("USDT"));
        assert_eq!(
            asset.cross_wallet_balance,
            Some(dec!(500.000000000000000001))
        );
        assert_eq!(asset.cross_un_pnl, Some(dec!(-2.5)));
        assert_eq!(asset.maint_margin, Some(dec!(10.5)));
        assert_eq!(asset.initial_margin, Some(dec!(12.5)));
        assert_eq!(asset.position_initial_margin, Some(dec!(8.5)));
        assert_eq!(asset.open_order_initial_margin, Some(dec!(4)));
        assert_eq!(asset.update_time, Some(1_700_000_002_000));

        let position = &positions[0];
        assert_eq!(position.symbol, Ustr::from("BTCUSDT"));
        assert_eq!(position.initial_margin, Some(dec!(12.5)));
        assert_eq!(position.maint_margin, Some(dec!(10.5)));
        assert_eq!(position.unrealized_profit, Some(dec!(-1.25)));
        assert_eq!(position.position_initial_margin, Some(dec!(8.5)));
        assert_eq!(position.open_order_initial_margin, Some(dec!(4)));
        assert_eq!(position.leverage, Some(dec!(20)));
        assert_eq!(position.entry_price, Some(dec!(50000.5)));
        assert_eq!(position.max_notional, Some(dec!(100000)));
        assert_eq!(position.bid_notional, Some(dec!(100.5)));
        assert_eq!(position.ask_notional, Some(dec!(101.5)));
        assert_eq!(position.position_side, Ustr::from("SHORT"));
        assert_eq!(position.position_amt, Some(dec!(-0.025)));
        assert_eq!(position.update_time, Some(1_700_000_002_001));
    }

    #[rstest]
    fn test_um_account_v2_decodes_assets_and_positions() {
        let account: BinancePapiUmAccountV2 = serde_json::from_str(include_str!(
            "../../../test_data/papi/http_json/um_account_detail_v2_response.json"
        ))
        .unwrap();
        let assets = account.assets.unwrap();
        let positions = account.positions.unwrap();
        assert_eq!(assets.len(), 1);
        assert_eq!(positions.len(), 1);

        let asset = &assets[0];
        assert_eq!(asset.asset, Ustr::from("USDT"));
        assert_eq!(asset.cross_wallet_balance, Some(dec!(600.25)));
        assert_eq!(asset.cross_un_pnl, Some(dec!(2.25)));
        assert_eq!(asset.maint_margin, Some(dec!(6.5)));
        assert_eq!(asset.initial_margin, Some(dec!(7.5)));
        assert_eq!(asset.position_initial_margin, Some(dec!(5.5)));
        assert_eq!(asset.open_order_initial_margin, Some(dec!(2)));
        assert_eq!(asset.update_time, Some(1_700_000_003_000));

        let position = &positions[0];
        assert_eq!(position.symbol, Ustr::from("ETHUSDT"));
        assert_eq!(position.initial_margin, Some(dec!(7.5)));
        assert_eq!(position.maint_margin, Some(dec!(6.5)));
        assert_eq!(position.unrealized_profit, Some(dec!(2.25)));
        assert_eq!(position.position_side, Ustr::from("LONG"));
        assert_eq!(position.position_amt, Some(dec!(1.5)));
        assert_eq!(position.update_time, Some(1_700_000_003_001));
        assert_eq!(position.notional, Some(dec!(7500.25)));
    }

    #[rstest]
    fn test_um_account_v2_preserves_sparse_decimals() {
        let mut cases: Map<String, Value> = serde_json::from_str(include_str!(
            "../../../test_data/papi/http_json/account_decimal_edge_cases.json"
        ))
        .unwrap();
        let body = cases.remove("um_account_v2_sparse").unwrap();
        let account: BinancePapiUmAccountV2 = serde_json::from_value(body).unwrap();

        assert_eq!(
            account,
            BinancePapiUmAccountV2 {
                assets: Some(vec![BinancePapiFuturesAsset {
                    asset: Ustr::from("USDT"),
                    cross_wallet_balance: Some(dec!(0.0000000000000000000000000001)),
                    cross_un_pnl: Some(dec!(-0.05)),
                    maint_margin: None,
                    initial_margin: None,
                    position_initial_margin: Some(Decimal::ZERO),
                    open_order_initial_margin: None,
                    update_time: Some(1_700_000_005_678),
                }]),
                positions: Some(vec![BinancePapiUmPositionV2 {
                    symbol: Ustr::from("ETHUSDT"),
                    initial_margin: Some(Decimal::ZERO),
                    maint_margin: None,
                    unrealized_profit: None,
                    position_side: Ustr::from("LONG"),
                    position_amt: None,
                    update_time: Some(1_700_000_005_679),
                    notional: Some(dec!(42.125)),
                }]),
            }
        );
    }

    #[rstest]
    fn test_cm_account_decodes_assets_and_positions() {
        let account: BinancePapiCmAccount = serde_json::from_str(include_str!(
            "../../../test_data/papi/http_json/cm_account_detail_response.json"
        ))
        .unwrap();
        let assets = account.assets.unwrap();
        let positions = account.positions.unwrap();
        assert_eq!(assets.len(), 1);
        assert_eq!(positions.len(), 1);

        let asset = &assets[0];
        assert_eq!(asset.asset, Ustr::from("BTC"));
        assert_eq!(asset.cross_wallet_balance, Some(dec!(0.050000000000000001)));
        assert_eq!(asset.cross_un_pnl, Some(dec!(-0.0002)));
        assert_eq!(asset.maint_margin, Some(dec!(0.0004)));
        assert_eq!(asset.initial_margin, Some(dec!(0.0005)));
        assert_eq!(asset.position_initial_margin, Some(dec!(0.0003)));
        assert_eq!(asset.open_order_initial_margin, Some(dec!(0.0002)));
        assert_eq!(asset.update_time, Some(1_700_000_004_000));

        let position = &positions[0];
        assert_eq!(position.symbol, Ustr::from("BTCUSD_261225"));
        assert_eq!(position.position_amt, Some(dec!(-15)));
        assert_eq!(position.initial_margin, Some(dec!(0.0005)));
        assert_eq!(position.maint_margin, Some(dec!(0.0004)));
        assert_eq!(position.unrealized_profit, Some(dec!(-0.00001)));
        assert_eq!(position.position_initial_margin, Some(dec!(0.0003)));
        assert_eq!(position.open_order_initial_margin, Some(dec!(0.0002)));
        assert_eq!(position.leverage, Some(dec!(5)));
        assert_eq!(position.position_side, Ustr::from("SHORT"));
        assert_eq!(position.entry_price, Some(dec!(60000.5)));
        assert_eq!(position.max_qty, Some(dec!(100)));
        assert_eq!(position.update_time, Some(1_700_000_004_001));
    }
}
