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

//! Binance Futures HTTP response models.

use std::fmt::Debug;

use anyhow::Context;
use nautilus_core::{
    UUID4, UnixNanos,
    serialization::{
        deserialize_decimal_or_zero, deserialize_optional_decimal_from_str,
        serialize_decimal_as_str, serialize_optional_decimal_as_str,
    },
    string::secret::SecretString,
};
use nautilus_model::{
    enums::{
        AccountType, LiquiditySide, OrderSide, OrderStatus, OrderType, TimeInForce,
        TrailingOffsetType, TriggerType,
    },
    events::AccountState,
    identifiers::{AccountId, InstrumentId, TradeId, VenueOrderId},
    reports::{FillReport, OrderStatusReport},
    types::{AccountBalance, Currency, MarginBalance, Money, Price, Quantity},
};
use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::{Value, value::RawValue};
use ustr::Ustr;
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{
    common::{
        consts::BINANCE_NAUTILUS_FUTURES_BROKER_ID,
        encoder::decode_client_order_id,
        enums::{
            BinanceAlgoStatus, BinanceAlgoType, BinanceContractStatus, BinanceFuturesOrderType,
            BinanceIncomeType, BinanceMarginType, BinanceOrderStatus, BinancePositionSide,
            BinancePriceMatch, BinanceSelfTradePreventionMode, BinanceSide, BinanceTimeInForce,
            BinanceTradingStatus, BinanceWorkingType,
        },
        models::BinanceRateLimit,
        parse::{parse_millis, parse_required_decimal},
    },
    futures::conversions::{normalize_futures_asset, parse_good_till_date},
};

/// Server time response from `GET /fapi/v1/time`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceServerTime {
    /// Server timestamp in milliseconds.
    pub server_time: i64,
}

/// Public trade from `GET /fapi/v1/trades` or `GET /dapi/v1/trades`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesTrade {
    /// Trade ID.
    pub id: i64,
    /// Trade price.
    pub price: String,
    /// Trade quantity.
    pub qty: String,
    /// Quote asset quantity, empty when omitted. COIN-M supplies base quantity.
    #[serde(default)]
    pub quote_qty: String,
    /// Trade timestamp in milliseconds.
    pub time: i64,
    /// Whether the buyer is the maker.
    pub is_buyer_maker: bool,
}

/// Aggregate public trade from `GET /fapi/v1/aggTrades` or `GET /dapi/v1/aggTrades`.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct BinanceFuturesAggTrade {
    /// Aggregate trade ID.
    #[serde(rename = "a")]
    pub id: i64,
    /// Trade price.
    #[serde(rename = "p")]
    pub price: String,
    /// Trade quantity.
    #[serde(rename = "q")]
    pub qty: String,
    /// First raw trade ID represented by this aggregate.
    #[serde(rename = "f")]
    pub first_trade_id: i64,
    /// Last raw trade ID represented by this aggregate.
    #[serde(rename = "l")]
    pub last_trade_id: i64,
    /// Trade timestamp in milliseconds.
    #[serde(rename = "T")]
    pub time: i64,
    /// Whether the buyer is the maker.
    #[serde(rename = "m")]
    pub is_buyer_maker: bool,
}

/// Kline/candlestick data from `GET /fapi/v1/klines`.
#[derive(Clone, Debug)]
pub struct BinanceFuturesKline {
    /// Open time in milliseconds.
    pub open_time: i64,
    /// Open price.
    pub open: String,
    /// High price.
    pub high: String,
    /// Low price.
    pub low: String,
    /// Close price.
    pub close: String,
    /// Volume.
    pub volume: String,
    /// Close time in milliseconds.
    pub close_time: i64,
    /// Quote asset volume.
    pub quote_volume: String,
    /// Number of trades.
    pub num_trades: i64,
    /// Taker buy base volume.
    pub taker_buy_base_volume: String,
    /// Taker buy quote volume.
    pub taker_buy_quote_volume: String,
}

impl<'de> Deserialize<'de> for BinanceFuturesKline {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let arr: Vec<Value> = Vec::deserialize(deserializer)?;
        if arr.len() < 11 {
            return Err(serde::de::Error::custom("Invalid kline array length"));
        }

        Ok(Self {
            open_time: required_kline_i64::<D::Error>(&arr, 0, "open_time")?,
            open: required_kline_string::<D::Error>(&arr, 1, "open")?,
            high: required_kline_string::<D::Error>(&arr, 2, "high")?,
            low: required_kline_string::<D::Error>(&arr, 3, "low")?,
            close: required_kline_string::<D::Error>(&arr, 4, "close")?,
            volume: required_kline_string::<D::Error>(&arr, 5, "volume")?,
            close_time: required_kline_i64::<D::Error>(&arr, 6, "close_time")?,
            quote_volume: required_kline_string::<D::Error>(&arr, 7, "quote_volume")?,
            num_trades: required_kline_i64::<D::Error>(&arr, 8, "num_trades")?,
            taker_buy_base_volume: required_kline_string::<D::Error>(
                &arr,
                9,
                "taker_buy_base_volume",
            )?,
            taker_buy_quote_volume: required_kline_string::<D::Error>(
                &arr,
                10,
                "taker_buy_quote_volume",
            )?,
        })
    }
}

fn required_kline_i64<E>(arr: &[Value], index: usize, field: &str) -> Result<i64, E>
where
    E: serde::de::Error,
{
    arr[index]
        .as_i64()
        .ok_or_else(|| E::custom(format!("invalid kline {field}")))
}

fn required_kline_string<E>(arr: &[Value], index: usize, field: &str) -> Result<String, E>
where
    E: serde::de::Error,
{
    arr[index]
        .as_str()
        .map(ToString::to_string)
        .ok_or_else(|| E::custom(format!("invalid kline {field}")))
}

/// USD-M Futures exchange information response from `GET /fapi/v1/exchangeInfo`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesUsdExchangeInfo {
    /// Server timezone.
    pub timezone: String,
    /// Server timestamp in milliseconds.
    pub server_time: i64,
    /// Rate limit definitions.
    pub rate_limits: Vec<BinanceRateLimit>,
    /// Exchange-level filters.
    #[serde(default)]
    pub exchange_filters: Vec<Value>,
    /// Asset definitions.
    #[serde(default)]
    pub assets: Vec<BinanceFuturesAsset>,
    /// Trading symbols.
    pub symbols: Vec<BinanceFuturesUsdSymbol>,
}

/// Futures asset definition.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesAsset {
    /// Asset name.
    pub asset: Ustr,
    /// Whether margin is available.
    pub margin_available: bool,
    /// Auto asset exchange threshold.
    #[serde(default)]
    pub auto_asset_exchange: Option<String>,
}

/// USD-M Futures symbol definition.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesUsdSymbol {
    /// Symbol name (e.g., "BTCUSDT").
    pub symbol: Ustr,
    /// Trading pair (e.g., "BTCUSDT").
    pub pair: Ustr,
    /// Contract type (PERPETUAL, `TRADIFI_PERPETUAL`, `CURRENT_MONTH`, `NEXT_MONTH`,
    /// `CURRENT_QUARTER`, `NEXT_QUARTER`).
    pub contract_type: String,
    /// Delivery date timestamp.
    pub delivery_date: i64,
    /// Onboard date timestamp.
    pub onboard_date: i64,
    /// Trading status.
    pub status: BinanceTradingStatus,
    /// Maintenance margin percent.
    pub maint_margin_percent: String,
    /// Required margin percent.
    pub required_margin_percent: String,
    /// Base asset.
    pub base_asset: Ustr,
    /// Quote asset.
    pub quote_asset: Ustr,
    /// Margin asset.
    pub margin_asset: Ustr,
    /// Price precision.
    pub price_precision: i32,
    /// Quantity precision.
    pub quantity_precision: i32,
    /// Base asset precision.
    pub base_asset_precision: i32,
    /// Quote precision.
    pub quote_precision: i32,
    /// Underlying type.
    #[serde(default)]
    pub underlying_type: Option<String>,
    /// Underlying sub type.
    #[serde(default)]
    pub underlying_sub_type: Vec<String>,
    /// Settle plan.
    #[serde(default)]
    pub settle_plan: Option<i64>,
    /// Trigger protect threshold.
    #[serde(default)]
    pub trigger_protect: Option<String>,
    /// Liquidation fee.
    #[serde(default)]
    pub liquidation_fee: Option<String>,
    /// Market take bound.
    #[serde(default)]
    pub market_take_bound: Option<String>,
    /// Allowed order types.
    pub order_types: Vec<String>,
    /// Time in force options.
    pub time_in_force: Vec<String>,
    /// Symbol filters.
    pub filters: Vec<Value>,
}

/// COIN-M Futures exchange information response from `GET /dapi/v1/exchangeInfo`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesCoinExchangeInfo {
    /// Server timezone.
    pub timezone: String,
    /// Server timestamp in milliseconds.
    pub server_time: i64,
    /// Rate limit definitions.
    pub rate_limits: Vec<BinanceRateLimit>,
    /// Exchange-level filters.
    #[serde(default)]
    pub exchange_filters: Vec<Value>,
    /// Trading symbols.
    pub symbols: Vec<BinanceFuturesCoinSymbol>,
}

/// COIN-M Futures symbol definition.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesCoinSymbol {
    /// Symbol name (e.g., `"BTCUSD_PERP"`).
    pub symbol: Ustr,
    /// Trading pair (e.g., "BTCUSD").
    pub pair: Ustr,
    /// Contract type (PERPETUAL, `CURRENT_QUARTER`, `NEXT_QUARTER`).
    pub contract_type: String,
    /// Delivery date timestamp.
    pub delivery_date: i64,
    /// Onboard date timestamp.
    pub onboard_date: i64,
    /// Trading status.
    #[serde(default)]
    pub contract_status: Option<BinanceContractStatus>,
    /// Contract size.
    pub contract_size: i64,
    /// Maintenance margin percent.
    pub maint_margin_percent: String,
    /// Required margin percent.
    pub required_margin_percent: String,
    /// Base asset.
    pub base_asset: Ustr,
    /// Quote asset.
    pub quote_asset: Ustr,
    /// Margin asset.
    pub margin_asset: Ustr,
    /// Price precision.
    pub price_precision: i32,
    /// Quantity precision.
    pub quantity_precision: i32,
    /// Base asset precision.
    pub base_asset_precision: i32,
    /// Quote precision.
    pub quote_precision: i32,
    /// Equal quantity precision.
    #[serde(default, rename = "equalQtyPrecision")]
    pub equal_qty_precision: Option<i32>,
    /// Trigger protect threshold.
    #[serde(default)]
    pub trigger_protect: Option<String>,
    /// Liquidation fee.
    #[serde(default)]
    pub liquidation_fee: Option<String>,
    /// Market take bound.
    #[serde(default)]
    pub market_take_bound: Option<String>,
    /// Allowed order types.
    pub order_types: Vec<String>,
    /// Time in force options.
    pub time_in_force: Vec<String>,
    /// Symbol filters.
    pub filters: Vec<Value>,
}

/// 24hr ticker price change statistics for futures.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesTicker24hr {
    /// Symbol name.
    pub symbol: Ustr,
    /// Price change in quote asset.
    pub price_change: String,
    /// Price change percentage.
    pub price_change_percent: String,
    /// Weighted average price.
    pub weighted_avg_price: String,
    /// Last traded price.
    pub last_price: String,
    /// Last traded quantity.
    #[serde(default)]
    pub last_qty: Option<String>,
    /// Opening price.
    pub open_price: String,
    /// Highest price.
    pub high_price: String,
    /// Lowest price.
    pub low_price: String,
    /// Total traded base asset volume.
    pub volume: String,
    /// Total traded quote asset volume.
    pub quote_volume: String,
    /// Statistics open time.
    pub open_time: i64,
    /// Statistics close time.
    pub close_time: i64,
    /// First trade ID.
    #[serde(default)]
    pub first_id: Option<i64>,
    /// Last trade ID.
    #[serde(default)]
    pub last_id: Option<i64>,
    /// Total number of trades.
    #[serde(default)]
    pub count: Option<i64>,
}

/// Mark price and funding rate for futures.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesMarkPrice {
    /// Symbol name.
    pub symbol: Ustr,
    /// Mark price.
    pub mark_price: String,
    /// Index price.
    #[serde(default)]
    pub index_price: Option<String>,
    /// Estimated settle price (only for delivery contracts).
    #[serde(default)]
    pub estimated_settle_price: Option<String>,
    /// Last funding rate.
    #[serde(default)]
    pub last_funding_rate: Option<String>,
    /// Next funding time.
    #[serde(default)]
    pub next_funding_time: Option<i64>,
    /// Interest rate.
    #[serde(default)]
    pub interest_rate: Option<String>,
    /// Timestamp.
    pub time: i64,
}

/// Order book depth snapshot.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceOrderBook {
    /// Last update ID.
    pub last_update_id: i64,
    /// Bid levels as `[price, quantity]` arrays.
    pub bids: Vec<(String, String)>,
    /// Ask levels as `[price, quantity]` arrays.
    pub asks: Vec<(String, String)>,
    /// Message output time.
    #[serde(default, rename = "E")]
    pub event_time: Option<i64>,
    /// Transaction time.
    #[serde(default, rename = "T")]
    pub transaction_time: Option<i64>,
}

/// Best bid/ask from book ticker endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceBookTicker {
    /// Symbol name.
    pub symbol: Ustr,
    /// Best bid price.
    pub bid_price: String,
    /// Best bid quantity.
    pub bid_qty: String,
    /// Best ask price.
    pub ask_price: String,
    /// Best ask quantity.
    pub ask_qty: String,
    /// Event time.
    #[serde(default)]
    pub time: Option<i64>,
}

/// Price ticker.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePriceTicker {
    /// Symbol name.
    pub symbol: Ustr,
    /// Current price.
    pub price: String,
    /// Event time.
    #[serde(default)]
    pub time: Option<i64>,
}

/// Funding rate history record.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFundingRate {
    /// Symbol name.
    pub symbol: Ustr,
    /// Funding rate value.
    pub funding_rate: String,
    /// Funding time in milliseconds.
    pub funding_time: i64,
    /// Mark price at the funding time.
    #[serde(default)]
    pub mark_price: Option<String>,
    /// Index price at the funding time.
    #[serde(default)]
    pub index_price: Option<String>,
}

pub(crate) struct BinanceFundingRateRow(pub(crate) Result<BinanceFundingRate, serde_json::Error>);

impl<'de> Deserialize<'de> for BinanceFundingRateRow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let row = <&RawValue>::deserialize(deserializer)?;
        let record = serde_json::from_str(row.get());
        Ok(Self(record))
    }
}

/// Open interest record.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceOpenInterest {
    /// Symbol name.
    pub symbol: Ustr,
    /// Total open interest.
    pub open_interest: String,
    /// Timestamp in milliseconds.
    pub time: i64,
}

/// Historical open interest record from `GET /futures/data/openInterestHist`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceOpenInterestHistRecord {
    /// Symbol name for USD-M responses.
    #[serde(default)]
    pub symbol: Option<Ustr>,
    /// Trading pair for COIN-M responses.
    #[serde(default)]
    pub pair: Option<Ustr>,
    /// Contract type for COIN-M responses.
    #[serde(default)]
    pub contract_type: Option<String>,
    /// Total open interest for the bucket.
    pub sum_open_interest: String,
    /// Total open interest notional value for the bucket.
    pub sum_open_interest_value: String,
    /// Bucket timestamp in milliseconds.
    pub timestamp: i64,
    /// USD-M-specific optional circulating supply field.
    #[serde(default, rename = "CMCCirculatingSupply")]
    pub cmc_circulating_supply: Option<String>,
}

pub(crate) struct BinanceOpenInterestHistRow(
    pub(crate) Result<BinanceOpenInterestHistRecord, serde_json::Error>,
);

impl<'de> Deserialize<'de> for BinanceOpenInterestHistRow {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let row = <&RawValue>::deserialize(deserializer)?;
        let record = serde_json::from_str(row.get());
        Ok(Self(record))
    }
}

/// Futures account balance entry.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesBalance {
    /// Account alias (only USD-M).
    #[serde(default)]
    pub account_alias: Option<String>,
    /// Asset code (e.g., "USDT").
    pub asset: Ustr,
    /// Wallet balance (v2 uses walletBalance, v1 uses balance).
    #[serde(
        alias = "balance",
        deserialize_with = "deserialize_decimal_or_zero",
        serialize_with = "serialize_decimal_as_str"
    )]
    pub wallet_balance: Decimal,
    /// Unrealized profit.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub unrealized_profit: Option<Decimal>,
    /// Margin balance.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub margin_balance: Option<Decimal>,
    /// Maintenance margin required.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub maint_margin: Option<Decimal>,
    /// Initial margin required.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub initial_margin: Option<Decimal>,
    /// Position initial margin.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub position_initial_margin: Option<Decimal>,
    /// Open order initial margin.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub open_order_initial_margin: Option<Decimal>,
    /// Cross wallet balance.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub cross_wallet_balance: Option<Decimal>,
    /// Unrealized PnL for cross positions.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub cross_un_pnl: Option<Decimal>,
    /// Available balance.
    #[serde(
        deserialize_with = "deserialize_decimal_or_zero",
        serialize_with = "serialize_decimal_as_str"
    )]
    pub available_balance: Decimal,
    /// Maximum withdrawable amount.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub max_withdraw_amount: Option<Decimal>,
    /// Whether margin trading is available.
    #[serde(default)]
    pub margin_available: Option<bool>,
    /// Timestamp of last update in milliseconds.
    pub update_time: i64,
    /// Withdrawable amount (COIN-M specific).
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub withdraw_available: Option<Decimal>,
}

/// Account position from `GET /fapi/v2/account` positions array.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceAccountPosition {
    /// Symbol name.
    pub symbol: Ustr,
    /// Initial margin.
    #[serde(default)]
    pub initial_margin: Option<String>,
    /// Maintenance margin.
    #[serde(default)]
    pub maint_margin: Option<String>,
    /// Unrealized profit.
    #[serde(default)]
    pub unrealized_profit: Option<String>,
    /// Position initial margin.
    #[serde(default)]
    pub position_initial_margin: Option<String>,
    /// Open order initial margin.
    #[serde(default)]
    pub open_order_initial_margin: Option<String>,
    /// Leverage.
    #[serde(default)]
    pub leverage: Option<String>,
    /// Isolated margin mode.
    #[serde(default)]
    pub isolated: Option<bool>,
    /// Entry price.
    #[serde(default)]
    pub entry_price: Option<String>,
    /// Max notional value.
    #[serde(default)]
    pub max_notional: Option<String>,
    /// Bid notional.
    #[serde(default)]
    pub bid_notional: Option<String>,
    /// Ask notional.
    #[serde(default)]
    pub ask_notional: Option<String>,
    /// Position side (BOTH, LONG, SHORT).
    #[serde(default)]
    pub position_side: Option<BinancePositionSide>,
    /// Position amount.
    #[serde(default)]
    pub position_amt: Option<String>,
    /// Update time.
    #[serde(default)]
    pub update_time: Option<i64>,
}

/// Position risk from `GET /fapi/v2/positionRisk`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinancePositionRisk {
    /// Symbol name.
    pub symbol: Ustr,
    /// Position quantity.
    pub position_amt: String,
    /// Entry price.
    pub entry_price: String,
    /// Mark price.
    pub mark_price: String,
    /// Unrealized profit and loss.
    #[serde(default)]
    pub un_realized_profit: Option<String>,
    /// Liquidation price.
    #[serde(default)]
    pub liquidation_price: Option<String>,
    /// Applied leverage.
    pub leverage: String,
    /// Max notional value.
    #[serde(default)]
    pub max_notional_value: Option<String>,
    /// Margin type (CROSSED or ISOLATED).
    #[serde(default)]
    pub margin_type: Option<BinanceMarginType>,
    /// Isolated margin amount.
    #[serde(default)]
    pub isolated_margin: Option<String>,
    /// Auto add margin flag (as string from API).
    #[serde(default)]
    pub is_auto_add_margin: Option<String>,
    /// Position side (BOTH, LONG, SHORT).
    #[serde(default)]
    pub position_side: Option<BinancePositionSide>,
    /// Notional position value.
    #[serde(default)]
    pub notional: Option<String>,
    /// Isolated wallet balance.
    #[serde(default)]
    pub isolated_wallet: Option<String>,
    /// ADL quantile indicator.
    #[serde(default)]
    pub adl_quantile: Option<u8>,
    /// Last update time.
    #[serde(default)]
    pub update_time: Option<i64>,
    /// Break-even price.
    #[serde(default)]
    pub break_even_price: Option<String>,
    /// Bankruptcy price.
    #[serde(default)]
    pub bust_price: Option<String>,
}

/// Income history record.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceIncomeRecord {
    /// Symbol name (may be empty for transfers).
    #[serde(default)]
    pub symbol: Option<Ustr>,
    /// Income type (e.g., `FUNDING_FEE`, COMMISSION).
    pub income_type: BinanceIncomeType,
    /// Income amount.
    pub income: String,
    /// Asset code.
    pub asset: Ustr,
    /// Event time in milliseconds.
    pub time: i64,
    /// Additional info field.
    #[serde(default)]
    pub info: Option<String>,
    /// Transaction ID.
    #[serde(default)]
    pub tran_id: Option<i64>,
    /// Related trade ID.
    #[serde(default)]
    pub trade_id: Option<i64>,
}

/// User trade record.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceUserTrade {
    /// Symbol name.
    pub symbol: Ustr,
    /// Trade ID.
    pub id: i64,
    /// Order ID.
    pub order_id: i64,
    /// Trade price.
    pub price: String,
    /// Executed quantity.
    pub qty: String,
    /// Quote quantity.
    #[serde(default)]
    pub quote_qty: Option<String>,
    /// Realized PnL for the trade.
    pub realized_pnl: String,
    /// Buy/sell side.
    pub side: BinanceSide,
    /// Position side (BOTH, LONG, SHORT).
    #[serde(default)]
    pub position_side: Option<BinancePositionSide>,
    /// Trade time in milliseconds.
    pub time: i64,
    /// Was the buyer the maker?
    pub buyer: bool,
    /// Was the trade maker liquidity?
    pub maker: bool,
    /// Commission paid.
    #[serde(default)]
    pub commission: Option<String>,
    /// Commission asset.
    #[serde(default)]
    pub commission_asset: Option<Ustr>,
    /// Margin asset (if provided).
    #[serde(default)]
    pub margin_asset: Option<Ustr>,
}

/// Futures account information from `GET /fapi/v2/account` or `GET /dapi/v1/account`.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesAccountInfo {
    /// Futures VIP fee tier.
    #[serde(default)]
    pub fee_tier: u8,
    /// Total initial margin required.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub total_initial_margin: Option<Decimal>,
    /// Total maintenance margin required.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub total_maint_margin: Option<Decimal>,
    /// Total wallet balance.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub total_wallet_balance: Option<Decimal>,
    /// Total unrealized profit.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub total_unrealized_profit: Option<Decimal>,
    /// Total margin balance.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub total_margin_balance: Option<Decimal>,
    /// Total position initial margin.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub total_position_initial_margin: Option<Decimal>,
    /// Total open order initial margin.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub total_open_order_initial_margin: Option<Decimal>,
    /// Total cross wallet balance.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub total_cross_wallet_balance: Option<Decimal>,
    /// Total cross unrealized PnL.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub total_cross_un_pnl: Option<Decimal>,
    /// Available balance.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub available_balance: Option<Decimal>,
    /// Max withdraw amount.
    #[serde(
        default,
        deserialize_with = "deserialize_optional_decimal_from_str",
        serialize_with = "serialize_optional_decimal_as_str"
    )]
    pub max_withdraw_amount: Option<Decimal>,
    /// Can deposit.
    #[serde(default)]
    pub can_deposit: Option<bool>,
    /// Can trade.
    #[serde(default)]
    pub can_trade: Option<bool>,
    /// Can withdraw.
    #[serde(default)]
    pub can_withdraw: Option<bool>,
    /// Multi-assets margin mode.
    #[serde(default)]
    pub multi_assets_margin: Option<bool>,
    /// Update time.
    #[serde(default)]
    pub update_time: Option<i64>,
    /// Account balances.
    #[serde(default)]
    pub assets: Vec<BinanceFuturesBalance>,
    /// Account positions.
    #[serde(default)]
    pub positions: Vec<BinanceAccountPosition>,
}

/// Account-specific Futures commission rates for one symbol.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesCommissionRate {
    /// Venue symbol.
    pub symbol: Ustr,
    /// Maker commission rate.
    pub maker_commission_rate: String,
    /// Taker commission rate.
    pub taker_commission_rate: String,
}

impl BinanceFuturesAccountInfo {
    /// Converts this Binance account info to a Nautilus [`AccountState`].
    ///
    /// # Errors
    ///
    /// Returns an error if balance parsing fails.
    pub fn to_account_state(
        &self,
        account_id: AccountId,
        ts_init: UnixNanos,
    ) -> anyhow::Result<AccountState> {
        let mut balances = Vec::with_capacity(self.assets.len());

        for asset in &self.assets {
            let currency = Currency::get_or_create_crypto_with_context(
                asset.asset.as_str(),
                Some("futures balance"),
            );

            let balance = AccountBalance::from_total_and_free(
                asset.wallet_balance,
                asset.available_balance,
                currency,
            )
            .context("failed to build account balance")?;
            balances.push(balance);
        }

        // Ensure at least one balance exists
        if balances.is_empty() {
            let zero_currency = Currency::USDT();
            let zero_money = Money::zero(zero_currency);
            let zero_balance = AccountBalance::new(zero_money, zero_money, zero_money);
            balances.push(zero_balance);
        }

        // Emit account-wide (cross-margin) margin balances per collateral asset.
        // Binance reports per-asset `initialMargin` / `maintMargin` which covers both
        // USDT-M (single collateral, typically USDT or BNB under multi-assets mode) and
        // COIN-M (one entry per base coin, e.g. BTC / ETH).
        let mut margins = Vec::new();

        for asset in &self.assets {
            let initial_dec = asset.initial_margin.unwrap_or_default();
            let maint_dec = asset.maint_margin.unwrap_or_default();

            if initial_dec.is_zero() && maint_dec.is_zero() {
                continue;
            }

            let currency = Currency::get_or_create_crypto_with_context(
                asset.asset.as_str(),
                Some("futures margin"),
            );
            let initial = Money::from_decimal(initial_dec, currency)
                .unwrap_or_else(|_| Money::zero(currency));
            let maintenance =
                Money::from_decimal(maint_dec, currency).unwrap_or_else(|_| Money::zero(currency));
            margins.push(MarginBalance::new(initial, maintenance, None));
        }

        let ts_event = self
            .update_time
            .map(|value| parse_millis(value, "Futures account update time"))
            .transpose()?
            .unwrap_or(ts_init);

        Ok(AccountState::new(
            account_id,
            AccountType::Margin,
            balances,
            margins,
            true, // is_reported
            UUID4::new(),
            ts_event,
            ts_init,
            None,
        ))
    }
}

/// Hedge mode (dual side position) response.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceHedgeModeResponse {
    /// Whether dual side position mode is enabled.
    pub dual_side_position: bool,
}

/// Leverage change response.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceLeverageResponse {
    /// Symbol.
    pub symbol: Ustr,
    /// New leverage value.
    pub leverage: u32,
    /// Max notional value at this leverage.
    #[serde(default)]
    pub max_notional_value: Option<String>,
}

/// Cancel all orders response.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceCancelAllOrdersResponse {
    /// Response code (200 = success).
    pub code: i32,
    /// Response message.
    pub msg: String,
}

/// Futures order information.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesOrder {
    /// Symbol name.
    pub symbol: Ustr,
    /// Order ID.
    pub order_id: i64,
    /// Client order ID.
    pub client_order_id: String,
    /// Original order quantity.
    pub orig_qty: String,
    /// Executed quantity.
    pub executed_qty: String,
    /// Cumulative quote asset transacted.
    #[serde(default = "zero_decimal_string")]
    pub cum_quote: String,
    /// Original limit price.
    pub price: String,
    /// Average execution price.
    #[serde(default)]
    pub avg_price: Option<String>,
    /// Stop price.
    #[serde(default)]
    pub stop_price: Option<String>,
    /// Order status.
    pub status: BinanceOrderStatus,
    /// Time in force.
    pub time_in_force: BinanceTimeInForce,
    /// Order type.
    #[serde(rename = "type")]
    pub order_type: BinanceFuturesOrderType,
    /// Original order type.
    #[serde(default)]
    pub orig_type: Option<BinanceFuturesOrderType>,
    /// Order side (BUY/SELL).
    pub side: BinanceSide,
    /// Position side (BOTH/LONG/SHORT).
    #[serde(default)]
    pub position_side: Option<BinancePositionSide>,
    /// Reduce-only flag.
    #[serde(default)]
    pub reduce_only: Option<bool>,
    /// Close position flag (for stop orders).
    #[serde(default)]
    pub close_position: Option<bool>,
    /// Trailing delta activation price.
    #[serde(default)]
    pub activate_price: Option<String>,
    /// Trailing callback rate.
    #[serde(default)]
    pub price_rate: Option<String>,
    /// Working type (`CONTRACT_PRICE` or `MARK_PRICE`).
    #[serde(default)]
    pub working_type: Option<BinanceWorkingType>,
    /// Whether price protection is enabled.
    #[serde(default)]
    pub price_protect: Option<bool>,
    /// Whether order uses isolated margin.
    #[serde(default)]
    pub is_isolated: Option<bool>,
    /// Good till date (for GTD orders).
    #[serde(default)]
    pub good_till_date: Option<i64>,
    /// Price match mode.
    #[serde(default)]
    pub price_match: Option<BinancePriceMatch>,
    /// Self-trade prevention mode.
    #[serde(default)]
    pub self_trade_prevention_mode: Option<BinanceSelfTradePreventionMode>,
    /// Order creation time in milliseconds.
    #[serde(default)]
    pub time: Option<i64>,
    /// Last update time.
    #[serde(default)]
    pub update_time: Option<i64>,
    /// Working order ID for tracking.
    #[serde(default)]
    pub working_type_id: Option<i64>,
}

fn zero_decimal_string() -> String {
    "0".to_string()
}

impl BinanceFuturesOrder {
    /// Converts this Binance order to a Nautilus [`OrderStatusReport`].
    ///
    /// # Errors
    ///
    /// Returns an error if client order ID, quantity, or price parsing fails.
    pub fn to_order_status_report(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        price_precision: u8,
        size_precision: u8,
        treat_expired_as_canceled: bool,
        ts_init: UnixNanos,
    ) -> anyhow::Result<OrderStatusReport> {
        let ts_event = self
            .update_time
            .map(|value| parse_millis(value, "Futures order update time"))
            .transpose()?
            .unwrap_or(ts_init);
        let ts_accepted = self
            .time
            .map(|value| parse_millis(value, "Futures order creation time"))
            .transpose()?
            .unwrap_or(ts_event);

        let client_order_id =
            decode_client_order_id(&self.client_order_id, BINANCE_NAUTILUS_FUTURES_BROKER_ID)?;
        let venue_order_id = VenueOrderId::new(self.order_id.to_string());

        let order_side = match self.side {
            BinanceSide::Buy => OrderSide::Buy,
            BinanceSide::Sell => OrderSide::Sell,
        };

        let order_type = self.order_type.to_nautilus_order_type()?;
        let time_in_force = self.time_in_force.to_nautilus_time_in_force()?;
        let order_status = self
            .status
            .to_nautilus_order_status(treat_expired_as_canceled)?;

        let quantity: Decimal = self.orig_qty.parse().context("invalid orig_qty")?;
        let filled_qty: Decimal = self.executed_qty.parse().context("invalid executed_qty")?;
        let price = if self.price.is_empty() {
            None
        } else {
            let price: Decimal = self.price.parse().context("invalid price")?;
            if price == Decimal::ZERO {
                None
            } else {
                Some(
                    Price::from_decimal_dp(price, price_precision)
                        .context("invalid price precision")?,
                )
            }
        };

        let avg_px = parse_avg_px(self.avg_price.as_deref(), filled_qty)?;

        let mut report = OrderStatusReport::new(
            account_id,
            instrument_id,
            Some(client_order_id),
            venue_order_id,
            order_side.into(),
            order_type,
            time_in_force,
            order_status,
            Quantity::from_decimal_dp(quantity, size_precision)
                .context("invalid orig_qty precision")?,
            Quantity::from_decimal_dp(filled_qty, size_precision)
                .context("invalid executed_qty precision")?,
            ts_accepted,
            ts_event,
            ts_init,
            Some(UUID4::new()),
        );

        report.post_only = self.order_type == BinanceFuturesOrderType::Limit
            && matches!(
                self.time_in_force,
                BinanceTimeInForce::Gtx | BinanceTimeInForce::Rpi
            );

        if let Some(price) = price {
            report = report.with_price(price);
        }

        if let Some(expire_time) = parse_good_till_date(self.good_till_date)? {
            report = report.with_expire_time(expire_time);
        }

        report.avg_px = avg_px;

        Ok(report)
    }
}

impl BinanceFuturesOrderType {
    /// Returns whether this order type is post-only.
    #[must_use]
    pub fn is_post_only(&self) -> bool {
        false // Binance Futures doesn't have a dedicated post-only type
    }

    pub(crate) fn is_post_only_algo(self, time_in_force: Option<BinanceTimeInForce>) -> bool {
        matches!(self, Self::Stop | Self::TakeProfit)
            && time_in_force == Some(BinanceTimeInForce::Gtx)
    }

    /// Converts to Nautilus order type.
    ///
    /// # Errors
    ///
    /// Returns an error if the order type is unknown.
    pub fn to_nautilus_order_type(&self) -> anyhow::Result<OrderType> {
        (*self).try_into()
    }
}

impl BinanceTimeInForce {
    /// Converts to Nautilus time in force.
    ///
    /// # Errors
    ///
    /// Returns an error if the time in force is unknown.
    pub fn to_nautilus_time_in_force(&self) -> anyhow::Result<TimeInForce> {
        Ok(match self {
            Self::Gtc | Self::GteGtc => TimeInForce::Gtc,
            Self::Ioc => TimeInForce::Ioc,
            Self::Fok => TimeInForce::Fok,
            Self::Gtx => TimeInForce::Gtc, // GTX is GTC with post-only
            Self::Gtd => TimeInForce::Gtd,
            Self::Rpi => TimeInForce::Gtc,
            Self::Unknown => anyhow::bail!("unknown Binance time in force"),
        })
    }
}

impl BinanceOrderStatus {
    /// Converts to Nautilus order status.
    ///
    /// # Errors
    ///
    /// Returns an error if the order status is unknown.
    pub fn to_nautilus_order_status(
        &self,
        treat_expired_as_canceled: bool,
    ) -> anyhow::Result<OrderStatus> {
        Ok(match self {
            Self::New | Self::PendingNew => OrderStatus::Accepted,
            Self::PartiallyFilled => OrderStatus::PartiallyFilled,
            Self::Filled | Self::NewAdl | Self::NewInsurance => OrderStatus::Filled,
            Self::Canceled => OrderStatus::Canceled,
            Self::PendingCancel => OrderStatus::PendingCancel,
            Self::Rejected => OrderStatus::Rejected,
            Self::Expired | Self::ExpiredInMatch => {
                if treat_expired_as_canceled {
                    OrderStatus::Canceled
                } else {
                    OrderStatus::Expired
                }
            }
            Self::Unknown => anyhow::bail!("unknown Binance order status"),
        })
    }
}

impl BinanceUserTrade {
    /// Converts this Binance trade to a Nautilus [`FillReport`].
    ///
    /// # Errors
    ///
    /// Returns an error if quantity or price parsing fails.
    pub fn to_fill_report(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        price_precision: u8,
        size_precision: u8,
        bnfcr_currency: Currency,
        ts_init: UnixNanos,
    ) -> anyhow::Result<FillReport> {
        let ts_event = parse_millis(self.time, "Futures user trade time")?;

        let venue_order_id = VenueOrderId::new(self.order_id.to_string());
        let trade_id = TradeId::new(self.id.to_string());

        let order_side = match self.side {
            BinanceSide::Buy => OrderSide::Buy,
            BinanceSide::Sell => OrderSide::Sell,
        };

        let liquidity_side = if self.maker {
            LiquiditySide::Maker
        } else {
            LiquiditySide::Taker
        };

        let commission = parse_futures_fill_commission(
            self.commission.as_deref(),
            self.commission_asset.as_deref(),
            bnfcr_currency,
        )?;
        let last_qty: Decimal = self.qty.parse().context("invalid qty")?;
        let last_px: Decimal = self.price.parse().context("invalid price")?;

        Ok(FillReport::new(
            account_id,
            instrument_id,
            venue_order_id,
            trade_id,
            order_side,
            Quantity::from_decimal_dp(last_qty, size_precision).context("invalid qty precision")?,
            Price::from_decimal_dp(last_px, price_precision).context("invalid price precision")?,
            commission,
            liquidity_side,
            None, // client_order_id
            None, // venue_position_id
            ts_event,
            ts_init,
            Some(UUID4::new()),
        ))
    }
}

#[derive(Debug, thiserror::Error)]
#[error("invalid Binance Futures fill commission: {0}")]
pub(crate) struct BinanceFuturesFillCommissionError(#[source] pub(crate) anyhow::Error);

pub(crate) fn parse_futures_fill_commission(
    amount: Option<&str>,
    asset: Option<&str>,
    bnfcr_currency: Currency,
) -> anyhow::Result<Money> {
    let currency = asset.map_or(bnfcr_currency, |asset| {
        normalize_futures_asset(asset, bnfcr_currency)
    });

    let Some(amount) = amount else {
        return Ok(Money::zero(currency));
    };

    parse_required_decimal(amount, "commission")
        .and_then(|amount| Ok(Money::from_decimal(amount, currency)?))
        .map_err(|e| BinanceFuturesFillCommissionError(e).into())
}

/// Result of a single order in a batch operation.
///
/// Each item in a batch response can be either a success or an error.
#[derive(Clone, Debug, Deserialize)]
#[serde(untagged)]
pub enum BatchOrderResult {
    /// Successful order operation.
    Success(Box<BinanceFuturesOrder>),
    /// Failed order operation.
    Error(BatchOrderError),
}

/// Error for an individual batch operation.
#[derive(Clone, Debug, Deserialize)]
pub struct BatchOrderError {
    /// Error code from Binance.
    pub code: i64,
    /// Error message.
    pub msg: String,
    /// Whether a local identity lookup prevented submitting this item.
    #[serde(skip)]
    pub not_sent: bool,
}

/// Listen key response from user data stream endpoints.
#[derive(Clone, Debug, Deserialize, Zeroize, ZeroizeOnDrop)]
#[serde(rename_all = "camelCase")]
pub struct ListenKeyResponse {
    /// The listen key for WebSocket user data stream.
    pub listen_key: SecretString,
}

impl ListenKeyResponse {
    /// Consumes the response and returns the listen key.
    #[must_use]
    pub fn into_listen_key(mut self) -> SecretString {
        std::mem::take(&mut self.listen_key)
    }
}

/// Algo order response from Binance Futures Algo Service API.
///
/// Algo orders are conditional orders (`STOP_MARKET`, `STOP_LIMIT`, `TAKE_PROFIT`,
/// `TAKE_PROFIT_MARKET`, `TRAILING_STOP_MARKET`) that are managed by Binance's
/// Algo Service rather than the traditional order matching engine.
///
/// # References
///
/// - <https://developers.binance.com/docs/derivatives/usds-margined-futures/trade/rest-api/New-Algo-Order>
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesAlgoOrder {
    /// Unique algo order ID assigned by Binance.
    pub algo_id: i64,
    /// Client-specified algo order ID for idempotency.
    pub client_algo_id: String,
    /// Algo type (currently only `Conditional` is supported).
    pub algo_type: BinanceAlgoType,
    /// Order type (`STOP_MARKET`, STOP, `TAKE_PROFIT`, `TAKE_PROFIT_MARKET`, `TRAILING_STOP_MARKET`).
    #[serde(rename = "orderType", alias = "type")]
    pub order_type: BinanceFuturesOrderType,
    /// Trading symbol.
    pub symbol: Ustr,
    /// Order side (BUY/SELL).
    pub side: BinanceSide,
    /// Position side (BOTH, LONG, SHORT).
    #[serde(default)]
    pub position_side: Option<BinancePositionSide>,
    /// Time in force.
    #[serde(default)]
    pub time_in_force: Option<BinanceTimeInForce>,
    /// Order quantity.
    #[serde(default)]
    pub quantity: Option<String>,
    /// Algo order status.
    #[serde(default)]
    pub algo_status: Option<BinanceAlgoStatus>,
    /// Trigger price for the conditional order.
    #[serde(default)]
    pub trigger_price: Option<String>,
    /// Limit price (for `STOP/TAKE_PROFIT` limit orders).
    #[serde(default)]
    pub price: Option<String>,
    /// Working type for trigger price calculation (`CONTRACT_PRICE` or `MARK_PRICE`).
    #[serde(default)]
    pub working_type: Option<BinanceWorkingType>,
    /// Close all position flag.
    #[serde(default)]
    pub close_position: Option<bool>,
    /// Price protection enabled.
    #[serde(default)]
    pub price_protect: Option<bool>,
    /// Reduce-only flag.
    #[serde(default)]
    pub reduce_only: Option<bool>,
    /// Activation price for `TRAILING_STOP_MARKET` orders.
    #[serde(default)]
    pub activate_price: Option<String>,
    /// Callback rate for `TRAILING_STOP_MARKET` orders (0.1 to 10, where 1 = 1%).
    #[serde(default)]
    pub callback_rate: Option<String>,
    /// Good till date in milliseconds.
    #[serde(default)]
    pub good_till_date: Option<i64>,
    /// Order creation time in milliseconds.
    #[serde(default)]
    pub create_time: Option<i64>,
    /// Last update time in milliseconds.
    #[serde(default)]
    pub update_time: Option<i64>,
    /// Trigger time in milliseconds (when the algo order triggered).
    #[serde(default)]
    pub trigger_time: Option<i64>,
    /// Order ID in matching engine (populated when algo order is triggered).
    #[serde(default)]
    pub actual_order_id: Option<String>,
    /// Executed quantity in matching engine (populated when algo order is triggered).
    #[serde(default, rename = "actualQty", alias = "executedQty")]
    pub executed_qty: Option<String>,
    /// Average fill price in matching engine (populated when algo order is triggered).
    #[serde(default, rename = "actualPrice", alias = "avgPrice")]
    pub avg_price: Option<String>,
}

impl BinanceFuturesAlgoOrder {
    /// Converts this Binance algo order to a Nautilus [`OrderStatusReport`].
    ///
    /// # Errors
    ///
    /// Returns an error if client order ID, quantity, price, trigger, or trailing fields cannot be
    /// parsed.
    pub fn to_order_status_report(
        &self,
        account_id: AccountId,
        instrument_id: InstrumentId,
        price_precision: u8,
        size_precision: u8,
        ts_init: UnixNanos,
    ) -> anyhow::Result<OrderStatusReport> {
        let ts_event = self
            .update_time
            .or(self.create_time)
            .map(|value| parse_millis(value, "Futures algo order time"))
            .transpose()?
            .unwrap_or(ts_init);
        let ts_accepted = self
            .create_time
            .map(|value| parse_millis(value, "Futures algo order creation time"))
            .transpose()?
            .unwrap_or(ts_event);

        let client_order_id =
            decode_client_order_id(&self.client_algo_id, BINANCE_NAUTILUS_FUTURES_BROKER_ID)?;
        let venue_order_id = self
            .actual_order_id
            .as_ref()
            .filter(|id| !id.is_empty())
            .map_or_else(
                || VenueOrderId::new(self.algo_id.to_string()),
                |id| VenueOrderId::new(id.clone()),
            );

        let order_side = match self.side {
            BinanceSide::Buy => OrderSide::Buy,
            BinanceSide::Sell => OrderSide::Sell,
        };

        let order_type = self.order_type.to_nautilus_order_type()?;
        let time_in_force = self
            .time_in_force
            .as_ref()
            .map(BinanceTimeInForce::to_nautilus_time_in_force)
            .transpose()?
            .unwrap_or(TimeInForce::Gtc);
        let order_status = self.parse_order_status()?;

        let quantity: Decimal = self
            .quantity
            .as_ref()
            .map_or(Ok(Decimal::ZERO), |q| q.parse())
            .context("invalid quantity")?;
        let filled_qty: Decimal = self
            .executed_qty
            .as_ref()
            .map_or(Ok(Decimal::ZERO), |q| q.parse())
            .context("invalid executed_qty")?;
        let price = if let Some(price) = self.price.as_ref().filter(|price| !price.is_empty()) {
            let price: Decimal = price.parse().context("invalid price")?;
            if price == Decimal::ZERO {
                None
            } else {
                Some(
                    Price::from_decimal_dp(price, price_precision)
                        .context("invalid price precision")?,
                )
            }
        } else {
            None
        };

        let avg_px = parse_avg_px(self.avg_price.as_deref(), filled_qty)?;
        let trigger_price = self.parse_trigger_price(price_precision)?;
        let trailing_offset = self.parse_trailing_offset()?;

        let mut report = OrderStatusReport::new(
            account_id,
            instrument_id,
            Some(client_order_id),
            venue_order_id,
            order_side.into(),
            order_type,
            time_in_force,
            order_status,
            Quantity::from_decimal_dp(quantity, size_precision)
                .context("invalid quantity precision")?,
            Quantity::from_decimal_dp(filled_qty, size_precision)
                .context("invalid executed_qty precision")?,
            ts_accepted,
            ts_event,
            ts_init,
            Some(UUID4::new()),
        );

        if let Some(price) = price {
            report = report.with_price(price);
        }

        report.avg_px = avg_px;
        report.post_only = self.order_type.is_post_only_algo(self.time_in_force);

        if let Some(trigger_price) = trigger_price {
            report = report
                .with_trigger_price(trigger_price)
                .with_trigger_type(parse_working_type(self.working_type));
        }

        if let Some(trailing_offset) = trailing_offset {
            report = report
                .with_trailing_offset(trailing_offset)
                .with_trailing_offset_type(TrailingOffsetType::BasisPoints);
        }

        if let Some(activation_price) = self
            .activate_price
            .as_deref()
            .map(|price| {
                parse_positive_price_at_precision(price, price_precision, "activate_price")
            })
            .transpose()?
            .flatten()
        {
            report = report.with_activation_price(activation_price);
        }

        if self.reduce_only == Some(true) || self.close_position == Some(true) {
            report = report.with_reduce_only(true);
        }

        if let Some(expire_time) = parse_good_till_date(self.good_till_date)? {
            report = report.with_expire_time(expire_time);
        }

        if let Some(trigger_time) = self.trigger_time {
            report =
                report.with_ts_triggered(parse_millis(trigger_time, "Futures algo trigger time")?);
        }

        Ok(report)
    }

    /// Converts this algo order to a report enriched with matching-engine execution details.
    ///
    /// The algo order remains the source of client identity and conditional-order metadata.
    /// The matching-engine order is authoritative for status, quantity, fills, average price,
    /// venue order identity, and the last update time.
    ///
    /// # Errors
    ///
    /// Returns an error if the matching-engine order does not match this algo order or either
    /// response contains invalid report data.
    #[expect(clippy::too_many_arguments)]
    pub fn to_order_status_report_with_actual(
        &self,
        actual: &BinanceFuturesOrder,
        account_id: AccountId,
        instrument_id: InstrumentId,
        price_precision: u8,
        size_precision: u8,
        treat_expired_as_canceled: bool,
        ts_init: UnixNanos,
    ) -> anyhow::Result<OrderStatusReport> {
        self.validate_actual_order(actual)?;

        let mut report = self.to_order_status_report(
            account_id,
            instrument_id,
            price_precision,
            size_precision,
            ts_init,
        )?;
        let actual_report = actual.to_order_status_report(
            account_id,
            instrument_id,
            price_precision,
            size_precision,
            treat_expired_as_canceled,
            ts_init,
        )?;
        report.venue_order_id = actual_report.venue_order_id;
        report.order_status = actual_report.order_status;
        report.quantity = actual_report.quantity;
        report.filled_qty = actual_report.filled_qty;
        report.avg_px = actual_report.avg_px.or(report.avg_px);
        report.expire_time = report.expire_time.or(actual_report.expire_time);
        report.ts_last = actual_report.ts_last;

        if self.time_in_force.is_none() && actual.order_type == BinanceFuturesOrderType::Limit {
            report.post_only = self
                .order_type
                .is_post_only_algo(Some(actual.time_in_force));
        }

        Ok(report)
    }

    pub(crate) fn validate_actual_order(&self, actual: &BinanceFuturesOrder) -> anyhow::Result<()> {
        anyhow::ensure!(
            actual
                .position_side
                .zip(self.position_side)
                .is_none_or(|(actual, parent)| actual == parent),
            "Binance Futures conditional order position side mismatch"
        );
        let expected_actual_order_id = self
            .actual_order_id
            .as_deref()
            .filter(|id| !id.is_empty())
            .context("algo order has no actual_order_id")?;

        if expected_actual_order_id != actual.order_id.to_string() {
            anyhow::bail!(
                "actual order ID mismatch: expected {expected_actual_order_id}, was {}",
                actual.order_id
            );
        }

        if self.symbol != actual.symbol {
            anyhow::bail!(
                "actual order symbol mismatch: expected {}, was {}",
                self.symbol,
                actual.symbol
            );
        }

        if self.side != actual.side {
            anyhow::bail!(
                "actual order side mismatch: expected {:?}, was {:?}",
                self.side,
                actual.side
            );
        }

        Ok(())
    }

    fn parse_trigger_price(&self, price_precision: u8) -> anyhow::Result<Option<Price>> {
        let raw_trigger_price = match self.order_type {
            BinanceFuturesOrderType::TrailingStopMarket => self
                .trigger_price
                .as_deref()
                .or(self.activate_price.as_deref()),
            _ => self.trigger_price.as_deref(),
        };
        let trigger_price = raw_trigger_price
            .map(|price| parse_positive_price_at_precision(price, price_precision, "trigger_price"))
            .transpose()?
            .flatten();

        if trigger_price.is_none() && requires_algo_trigger_price(self.order_type) {
            anyhow::bail!(
                "missing positive trigger_price for Binance algo order type {:?}",
                self.order_type
            );
        }

        Ok(trigger_price)
    }

    fn parse_trailing_offset(&self) -> anyhow::Result<Option<Decimal>> {
        if self.order_type != BinanceFuturesOrderType::TrailingStopMarket {
            return Ok(None);
        }

        self.callback_rate
            .as_deref()
            .map(parse_callback_rate_basis_points)
            .transpose()
            .map(Option::flatten)
    }

    fn parse_order_status(&self) -> anyhow::Result<OrderStatus> {
        Ok(match self.algo_status {
            Some(BinanceAlgoStatus::New) => OrderStatus::Accepted,
            Some(BinanceAlgoStatus::Triggering) => OrderStatus::Accepted,
            Some(BinanceAlgoStatus::Triggered) => self
                .executed_qty
                .as_deref()
                .and_then(|qty| qty.parse::<Decimal>().ok())
                .filter(|qty| *qty > Decimal::ZERO)
                .map_or(OrderStatus::Accepted, |_| OrderStatus::PartiallyFilled),
            Some(BinanceAlgoStatus::Finished) => {
                let executed_qty = self
                    .executed_qty
                    .as_deref()
                    .and_then(|qty| qty.parse::<Decimal>().ok());
                let quantity = self
                    .quantity
                    .as_deref()
                    .and_then(|qty| qty.parse::<Decimal>().ok());
                match (executed_qty, quantity) {
                    (Some(actual), Some(total)) if total > Decimal::ZERO && actual >= total => {
                        OrderStatus::Filled
                    }
                    _ => OrderStatus::Canceled,
                }
            }
            Some(BinanceAlgoStatus::Canceled) => OrderStatus::Canceled,
            Some(BinanceAlgoStatus::Expired) => OrderStatus::Expired,
            Some(BinanceAlgoStatus::Rejected) => OrderStatus::Rejected,
            Some(BinanceAlgoStatus::Unknown) => anyhow::bail!("unknown Binance algo order status"),
            None => OrderStatus::Initialized,
        })
    }
}

fn parse_avg_px(raw: Option<&str>, filled_qty: Decimal) -> anyhow::Result<Option<Decimal>> {
    if filled_qty <= Decimal::ZERO {
        return Ok(None);
    }

    raw.filter(|price| !price.is_empty())
        .map(|price| parse_required_decimal(price, "avg_price"))
        .transpose()
        .map(|price| price.filter(|price| *price > Decimal::ZERO))
}

fn parse_positive_price_at_precision(
    raw: &str,
    precision: u8,
    field: &str,
) -> anyhow::Result<Option<Price>> {
    let decimal = parse_required_decimal(raw, field)?;
    if decimal <= Decimal::ZERO {
        return Ok(None);
    }

    Price::from_decimal_dp(decimal, precision)
        .map(Some)
        .map_err(|e| anyhow::anyhow!("invalid {field} precision: {e}"))
}

fn parse_callback_rate_basis_points(raw: &str) -> anyhow::Result<Option<Decimal>> {
    let rate = parse_required_decimal(raw, "callback_rate")?;
    if rate <= Decimal::ZERO {
        return Ok(None);
    }

    rate.checked_mul(Decimal::from(100))
        .map(Some)
        .ok_or_else(|| anyhow::anyhow!("invalid callback_rate='{raw}': multiplication overflow"))
}

fn parse_working_type(working_type: Option<BinanceWorkingType>) -> TriggerType {
    match working_type {
        Some(BinanceWorkingType::ContractPrice) => TriggerType::LastPrice,
        Some(BinanceWorkingType::MarkPrice) => TriggerType::MarkPrice,
        Some(BinanceWorkingType::Unknown) | None => TriggerType::Default,
    }
}

fn requires_algo_trigger_price(order_type: BinanceFuturesOrderType) -> bool {
    matches!(
        order_type,
        BinanceFuturesOrderType::Stop
            | BinanceFuturesOrderType::StopMarket
            | BinanceFuturesOrderType::TakeProfit
            | BinanceFuturesOrderType::TakeProfitMarket
            | BinanceFuturesOrderType::TrailingStopMarket
    )
}

/// Cancel response for algo orders from Binance Futures Algo Service API.
#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BinanceFuturesAlgoOrderCancelResponse {
    /// Algo order ID that was canceled.
    pub algo_id: i64,
    /// Client algo order ID.
    pub client_algo_id: String,
    /// Response code (200 for success).
    pub code: String,
    /// Response message.
    pub msg: String,
}

#[cfg(test)]
mod tests {
    use nautilus_model::identifiers::ClientOrderId;
    use rstest::rstest;
    use rust_decimal_macros::dec;
    use zeroize::Zeroize;

    use super::*;
    use crate::common::testing::load_fixture_string;

    #[rstest]
    #[case::usdm("quoteQty", "97531.13", "97531.13")]
    #[case::coinm("baseQty", "0.123", "")]
    fn test_recent_trade_quote_quantity(
        #[case] field: &str,
        #[case] value: &str,
        #[case] quote_qty: &str,
    ) {
        let mut payload = serde_json::json!({
            "id": 51, "price": "42011.2", "qty": "2", "time": 1_700_000_000_123_i64,
            "isBuyerMaker": true,
        });
        payload[field] = value.into();
        let trade: BinanceFuturesTrade = serde_json::from_value(payload).unwrap();

        assert_eq!(trade.quote_qty, quote_qty);
        assert_eq!(trade.qty, "2");
    }

    #[rstest]
    fn test_batch_error_cannot_deserialize_local_send_provenance(
        #[values(false, true)] include_not_sent: bool,
    ) {
        let mut value = serde_json::json!({"code": -2011, "msg": "Unknown order"});
        if include_not_sent {
            value["not_sent"] = true.into();
        }

        let error: BatchOrderError = serde_json::from_value(value).unwrap();

        assert_eq!(error.code, -2011);
        assert_eq!(error.msg, "Unknown order");
        assert!(!error.not_sent);
    }

    fn assert_zeroize_on_drop<T: ZeroizeOnDrop>() {}

    #[rstest]
    fn test_unknown_order_enums_reject_conversion() {
        assert_eq!(
            BinanceFuturesOrderType::Unknown
                .to_nautilus_order_type()
                .unwrap_err()
                .to_string(),
            "unknown Binance Futures order type",
        );
        assert_eq!(
            BinanceTimeInForce::Unknown
                .to_nautilus_time_in_force()
                .unwrap_err()
                .to_string(),
            "unknown Binance time in force",
        );
        assert_eq!(
            BinanceOrderStatus::Unknown
                .to_nautilus_order_status(false)
                .unwrap_err()
                .to_string(),
            "unknown Binance order status",
        );
    }

    #[rstest]
    fn test_parse_account_info_v2() {
        let json = load_fixture_string("futures/http_json/account_info_v2.json");
        let account: BinanceFuturesAccountInfo =
            serde_json::from_str(&json).expect("Failed to parse account info");

        assert_eq!(
            account.total_wallet_balance,
            Some(Decimal::from_str_exact("23.72469206").unwrap())
        );
        assert_eq!(account.assets.len(), 1);
        assert_eq!(account.assets[0].asset.as_str(), "USDT");
        assert_eq!(
            account.assets[0].wallet_balance,
            Decimal::from_str_exact("23.72469206").unwrap()
        );
        assert_eq!(account.positions.len(), 1);
        assert_eq!(account.positions[0].symbol.as_str(), "BTCUSDT");
        assert_eq!(account.positions[0].leverage, Some("100".to_string()));
    }

    #[rstest]
    fn test_account_info_to_account_state_zero_margins() {
        let json = load_fixture_string("futures/http_json/account_info_v2.json");
        let account: BinanceFuturesAccountInfo =
            serde_json::from_str(&json).expect("Failed to parse account info");

        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let state = account.to_account_state(account_id, ts_init).unwrap();

        assert_eq!(state.account_id, account_id);
        assert_eq!(state.account_type, AccountType::Margin);
        assert!(!state.balances.is_empty());
        assert_eq!(state.margins.len(), 0);
    }

    #[rstest]
    fn test_account_info_to_account_state_with_margins() {
        let json = r#"{
            "totalInitialMargin": "500.25000000",
            "totalMaintMargin": "250.75000000",
            "totalWalletBalance": "10000.00000000",
            "assets": [{
                "asset": "USDT",
                "walletBalance": "10000.00000000",
                "availableBalance": "9500.00000000",
                "initialMargin": "500.25000000",
                "maintMargin": "250.75000000",
                "updateTime": 1617939110373
            }],
            "positions": []
        }"#;
        let account: BinanceFuturesAccountInfo =
            serde_json::from_str(json).expect("Failed to parse account info");

        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let state = account.to_account_state(account_id, ts_init).unwrap();

        assert_eq!(state.margins.len(), 1);
        let margin = &state.margins[0];
        assert!(margin.instrument_id.is_none());
        assert_eq!(margin.currency.code, "USDT");
        assert_eq!(margin.initial.as_f64(), 500.25);
        assert_eq!(margin.maintenance.as_f64(), 250.75);
    }

    #[rstest]
    fn test_account_info_to_account_state_coin_margined_per_base_coin() {
        let json = r#"{
            "totalWalletBalance": "0.00000000",
            "assets": [
                {
                    "asset": "BTC",
                    "walletBalance": "1.50000000",
                    "availableBalance": "1.40000000",
                    "initialMargin": "0.05000000",
                    "maintMargin": "0.02500000",
                    "updateTime": 1617939110373
                },
                {
                    "asset": "ETH",
                    "walletBalance": "10.00000000",
                    "availableBalance": "9.00000000",
                    "initialMargin": "0.80000000",
                    "maintMargin": "0.40000000",
                    "updateTime": 1617939110373
                }
            ],
            "positions": []
        }"#;
        let account: BinanceFuturesAccountInfo =
            serde_json::from_str(json).expect("Failed to parse account info");

        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let state = account.to_account_state(account_id, ts_init).unwrap();

        assert_eq!(state.margins.len(), 2);
        assert!(state.margins.iter().all(|m| m.instrument_id.is_none()));
        let btc = state
            .margins
            .iter()
            .find(|m| m.currency.code == "BTC")
            .expect("BTC margin missing");
        assert_eq!(btc.initial.as_f64(), 0.05);
        assert_eq!(btc.maintenance.as_f64(), 0.025);
        let eth = state
            .margins
            .iter()
            .find(|m| m.currency.code == "ETH")
            .expect("ETH margin missing");
        assert_eq!(eth.initial.as_f64(), 0.8);
        assert_eq!(eth.maintenance.as_f64(), 0.4);
    }

    // Regression for the #3867 bug class: wire values with more decimal places
    // than the currency precision (USDT=8) previously tripped the
    // `total == locked + free` invariant when Money::new rounded each side
    // independently. The `from_total_and_free` constructor must keep the invariant.
    #[rstest]
    fn test_account_info_to_account_state_precision_drift() {
        let json = r#"{
            "assets": [{
                "asset": "USDT",
                "walletBalance": "10.000000034999",
                "availableBalance": "9.999999994999",
                "updateTime": 1617939110373
            }],
            "positions": []
        }"#;
        let account: BinanceFuturesAccountInfo =
            serde_json::from_str(json).expect("Failed to parse account info");

        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let state = account.to_account_state(account_id, ts_init).unwrap();

        assert_eq!(state.balances.len(), 1);
        let balance = &state.balances[0];
        assert_eq!(balance.total, balance.locked + balance.free);
    }

    #[rstest]
    fn test_account_info_to_account_state_empty_balance() {
        // Empty strings for balance fields (inactive/zero-balance accounts)
        let json = r#"{
            "assets": [{
                "asset": "USDT",
                "walletBalance": "",
                "availableBalance": "",
                "updateTime": 0
            }],
            "positions": []
        }"#;
        let account: BinanceFuturesAccountInfo =
            serde_json::from_str(json).expect("Failed to parse account info");

        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let state = account.to_account_state(account_id, ts_init).unwrap();

        assert_eq!(state.balances.len(), 1);
        let balance = &state.balances[0];
        assert_eq!(balance.total, Money::new(0.0, Currency::USDT()));
        assert_eq!(balance.free, Money::new(0.0, Currency::USDT()));
        assert_eq!(balance.locked, Money::new(0.0, Currency::USDT()));
    }

    #[rstest]
    fn test_account_info_to_account_state_empty_assets() {
        // No assets at all (completely empty account)
        let json = r#"{
            "assets": [],
            "positions": []
        }"#;
        let account: BinanceFuturesAccountInfo =
            serde_json::from_str(json).expect("Failed to parse account info");

        let account_id = AccountId::from("BINANCE-001");
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let state = account.to_account_state(account_id, ts_init).unwrap();

        assert_eq!(state.balances.len(), 1);
        let balance = &state.balances[0];
        assert_eq!(balance.total, Money::new(0.0, Currency::USDT()));
    }

    #[rstest]
    fn test_parse_position_risk() {
        let json = load_fixture_string("futures/http_json/position_risk.json");
        let positions: Vec<BinancePositionRisk> =
            serde_json::from_str(&json).expect("Failed to parse position risk");

        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].symbol.as_str(), "BTCUSDT");
        assert_eq!(positions[0].position_amt, "0.001");
        assert_eq!(positions[0].mark_price, "51000.0");
        assert_eq!(positions[0].leverage, "20");
    }

    #[rstest]
    fn test_parse_balance_with_v1_field() {
        // V1 uses 'balance' field
        let json = load_fixture_string("futures/http_json/balance.json");
        let balances: Vec<BinanceFuturesBalance> =
            serde_json::from_str(&json).expect("Failed to parse balance");

        assert_eq!(balances.len(), 1);
        assert_eq!(balances[0].asset.as_str(), "USDT");
        // Uses alias to parse 'balance' into wallet_balance
        assert_eq!(
            balances[0].wallet_balance,
            Decimal::from_str_exact("122.12345678").unwrap()
        );
        assert_eq!(
            balances[0].available_balance,
            Decimal::from_str_exact("122.12345678").unwrap()
        );
    }

    #[rstest]
    fn test_parse_balance_with_v2_field() {
        // V2 uses 'walletBalance' field
        let json = r#"{
            "asset": "USDT",
            "walletBalance": "100.00000000",
            "availableBalance": "100.00000000",
            "updateTime": 1617939110373
        }"#;

        let balance: BinanceFuturesBalance =
            serde_json::from_str(json).expect("Failed to parse balance");

        assert_eq!(balance.asset.as_str(), "USDT");
        assert_eq!(
            balance.wallet_balance,
            Decimal::from_str_exact("100.00000000").unwrap()
        );
    }

    #[rstest]
    fn test_parse_order() {
        let json = load_fixture_string("futures/http_json/order_response.json");
        let order: BinanceFuturesOrder =
            serde_json::from_str(&json).expect("Failed to parse order");

        assert_eq!(order.order_id, 12_345_678);
        assert_eq!(order.symbol.as_str(), "BTCUSDT");
        assert_eq!(order.status, BinanceOrderStatus::New);
        assert_eq!(order.time_in_force, BinanceTimeInForce::Gtc);
        assert_eq!(order.side, BinanceSide::Buy);
        assert_eq!(order.order_type, BinanceFuturesOrderType::Limit);
        assert_eq!(order.price_match, Some(BinancePriceMatch::None));
        assert_eq!(
            order.self_trade_prevention_mode,
            Some(BinanceSelfTradePreventionMode::None)
        );
    }

    #[rstest]
    fn test_order_to_report_preserves_creation_time_before_fills() {
        let json = load_fixture_string("futures/http_json/order_partially_filled.json");
        let order: BinanceFuturesOrder = serde_json::from_str(&json).unwrap();
        let json = load_fixture_string("futures/http_json/order_partial_fills.json");
        let fills: Vec<BinanceUserTrade> = serde_json::from_str(&json).unwrap();
        let ts_init = UnixNanos::from_millis(1_790_409_080_000);

        let report = order
            .to_order_status_report(
                AccountId::from("BINANCE-FUTURES-001"),
                InstrumentId::from("ETHUSDT-PERP.BINANCE"),
                2,
                3,
                false,
                ts_init,
            )
            .unwrap();

        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(report.quantity, Quantity::from("0.010"));
        assert_eq!(report.filled_qty, Quantity::from("0.003"));
        assert_eq!(
            report.ts_accepted,
            UnixNanos::from_millis(1_790_409_068_078)
        );
        assert_eq!(report.ts_last, UnixNanos::from_millis(1_790_409_076_788));
        assert_eq!(report.ts_init, ts_init);
        assert_eq!(fills.len(), 2);

        for fill in fills {
            assert_eq!(fill.order_id, order.order_id);
            assert_eq!(fill.symbol, order.symbol);
            let ts_fill = UnixNanos::from_millis_checked(fill.time).unwrap();
            assert!(report.ts_accepted < ts_fill);
            assert!(ts_fill < report.ts_last);
        }
    }

    #[rstest]
    fn test_algo_order_to_report_preserves_creation_time() {
        let json = load_fixture_string("futures/http_json/algo_order_response.json");
        let order: BinanceFuturesAlgoOrder = serde_json::from_str(&json).unwrap();
        let ts_init = UnixNanos::from_millis(1_625_474_310_000);

        let report = order
            .to_order_status_report(
                AccountId::from("BINANCE-FUTURES-001"),
                InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                2,
                3,
                ts_init,
            )
            .unwrap();

        assert_eq!(
            report.ts_accepted,
            UnixNanos::from_millis(1_625_474_304_765)
        );
        assert_eq!(report.ts_last, UnixNanos::from_millis(1_625_474_306_000));
        assert_eq!(report.ts_init, ts_init);
    }

    #[rstest]
    #[case(Some(0), Some(2_000), 0, 2_000)]
    #[case(None, Some(2_000), 2_000, 2_000)]
    #[case(Some(1_000), None, 1_000, 9_000)]
    #[case(None, None, 9_000, 9_000)]
    fn test_order_to_report_timestamp_fallbacks(
        #[case] time: Option<i64>,
        #[case] update_time: Option<i64>,
        #[case] accepted_ms: u64,
        #[case] last_ms: u64,
    ) {
        let json = load_fixture_string("futures/http_json/order_response.json");
        let mut value: Value = serde_json::from_str(&json).unwrap();
        value.as_object_mut().unwrap().remove("time");
        if let Some(time) = time {
            value["time"] = time.into();
        }

        value["updateTime"] = serde_json::to_value(update_time).unwrap();
        let order: BinanceFuturesOrder = serde_json::from_value(value).unwrap();
        let ts_init = UnixNanos::from_millis(9_000);

        let report = order
            .to_order_status_report(
                AccountId::from("BINANCE-FUTURES-001"),
                InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                2,
                3,
                false,
                ts_init,
            )
            .unwrap();

        assert_eq!(report.ts_accepted, UnixNanos::from_millis(accepted_ms));
        assert_eq!(report.ts_last, UnixNanos::from_millis(last_ms));
        assert_eq!(report.ts_init, ts_init);
    }

    #[rstest]
    #[case(Some(0), Some(2_000), 0, 2_000)]
    #[case(None, Some(2_000), 2_000, 2_000)]
    #[case(Some(1_000), None, 1_000, 1_000)]
    #[case(None, None, 9_000, 9_000)]
    fn test_algo_order_to_report_timestamp_fallbacks(
        #[case] create_time: Option<i64>,
        #[case] update_time: Option<i64>,
        #[case] accepted_ms: u64,
        #[case] last_ms: u64,
    ) {
        let mut order = algo_order_with_price(None);
        order.create_time = create_time;
        order.update_time = update_time;
        let ts_init = UnixNanos::from_millis(9_000);

        let report = order
            .to_order_status_report(
                AccountId::from("BINANCE-FUTURES-001"),
                InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                2,
                3,
                ts_init,
            )
            .unwrap();

        assert_eq!(report.ts_accepted, UnixNanos::from_millis(accepted_ms));
        assert_eq!(report.ts_last, UnixNanos::from_millis(last_ms));
        assert_eq!(report.ts_init, ts_init);
    }

    #[rstest]
    #[case(-1, "invalid negative Binance Futures order creation time timestamp: -1")]
    #[case(
        i64::MAX,
        "Binance Futures order creation time timestamp is outside the UnixNanos range: 9223372036854775807"
    )]
    fn test_order_to_report_rejects_invalid_creation_time(
        #[case] time: i64,
        #[case] expected_error: &str,
    ) {
        let mut order = order_with_price("50000.00");
        order.time = Some(time);

        let result = order.to_order_status_report(
            AccountId::from("BINANCE-FUTURES-001"),
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            2,
            3,
            false,
            UnixNanos::from_millis(9_000),
        );

        assert_eq!(result.unwrap_err().to_string(), expected_error);
    }

    #[rstest]
    #[case(-1, "invalid negative Binance Futures algo order creation time timestamp: -1")]
    #[case(
        i64::MAX,
        "Binance Futures algo order creation time timestamp is outside the UnixNanos range: 9223372036854775807"
    )]
    fn test_algo_order_to_report_rejects_invalid_creation_time(
        #[case] create_time: i64,
        #[case] expected_error: &str,
    ) {
        let mut order = algo_order_with_price(None);
        order.create_time = Some(create_time);

        let result = order.to_order_status_report(
            AccountId::from("BINANCE-FUTURES-001"),
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            2,
            3,
            UnixNanos::from_millis(9_000),
        );

        assert_eq!(result.unwrap_err().to_string(), expected_error);
    }

    #[rstest]
    fn test_order_to_report_maps_rpi_to_gtc_post_only() {
        let mut order = order_with_price("50000.00");
        order.order_type = BinanceFuturesOrderType::Limit;
        order.time_in_force = BinanceTimeInForce::Rpi;

        let report = order
            .to_order_status_report(
                AccountId::from("BINANCE-FUTURES-001"),
                InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                2,
                3,
                false,
                UnixNanos::from(1_000_000_000_u64),
            )
            .unwrap();

        assert_eq!(report.time_in_force, TimeInForce::Gtc);
        assert!(report.post_only);
    }

    #[rstest]
    fn test_parse_order_defaults_missing_cum_quote_to_zero() {
        let json = load_fixture_string("futures/http_json/order_response.json");
        let mut value: Value = serde_json::from_str(&json).expect("Failed to parse order fixture");

        value
            .as_object_mut()
            .expect("Order fixture should be a JSON object")
            .remove("cumQuote");

        let order: BinanceFuturesOrder =
            serde_json::from_value(value).expect("Failed to parse order");

        assert_eq!(order.cum_quote, "0");
    }

    #[rstest]
    fn test_parse_kline_rejects_non_string_price() {
        let value = serde_json::json!([
            1_625_474_304_000_i64,
            50000.00,
            "51000.00",
            "49000.00",
            "50500.00",
            "12.5",
            1_625_474_364_000_i64,
            "631250.00",
            100_i64,
            "6.2",
            "313100.00"
        ]);

        let error = serde_json::from_value::<BinanceFuturesKline>(value)
            .unwrap_err()
            .to_string();

        assert!(error.contains("open"));
    }

    #[rstest]
    fn test_parse_hedge_mode_response() {
        let json = r#"{"dualSidePosition": true}"#;
        let response: BinanceHedgeModeResponse =
            serde_json::from_str(json).expect("Failed to parse hedge mode");
        assert!(response.dual_side_position);
    }

    #[rstest]
    fn test_parse_leverage_response() {
        let json = r#"{"symbol": "BTCUSDT", "leverage": 20, "maxNotionalValue": "250000"}"#;
        let response: BinanceLeverageResponse =
            serde_json::from_str(json).expect("Failed to parse leverage");
        assert_eq!(response.symbol.as_str(), "BTCUSDT");
        assert_eq!(response.leverage, 20);
    }

    #[rstest]
    fn test_parse_listen_key_response() {
        assert_zeroize_on_drop::<ListenKeyResponse>();

        let json =
            r#"{"listenKey": "pqia91ma19a5s61cv6a81va65sdf19v8a65a1a5s61cv6a81va65sdf19v8a65a1"}"#;
        let mut response: ListenKeyResponse =
            serde_json::from_str(json).expect("Failed to parse listen key");

        let debug = format!("{response:?}");
        assert_eq!(
            response.listen_key.expose_secret(),
            "pqia91ma19a5s61cv6a81va65sdf19v8a65a1a5s61cv6a81va65sdf19v8a65a1"
        );
        assert_eq!(debug, "ListenKeyResponse { listen_key: <redacted> }");
        assert!(!debug.contains(response.listen_key.expose_secret()));

        response.zeroize();
        assert!(response.listen_key.expose_secret().is_empty());
    }

    #[rstest]
    fn test_parse_account_position() {
        let json = r#"{
            "symbol": "ETHUSDT",
            "initialMargin": "100.00",
            "maintMargin": "50.00",
            "unrealizedProfit": "10.00",
            "positionInitialMargin": "100.00",
            "openOrderInitialMargin": "0",
            "leverage": "10",
            "isolated": true,
            "entryPrice": "2000.00",
            "maxNotional": "100000",
            "bidNotional": "0",
            "askNotional": "0",
            "positionSide": "LONG",
            "positionAmt": "0.5",
            "updateTime": 1625474304765
        }"#;

        let position: BinanceAccountPosition =
            serde_json::from_str(json).expect("Failed to parse account position");

        assert_eq!(position.symbol.as_str(), "ETHUSDT");
        assert_eq!(position.leverage, Some("10".to_string()));
        assert_eq!(position.isolated, Some(true));
        assert_eq!(position.position_side, Some(BinancePositionSide::Long));
    }

    #[rstest]
    fn test_parse_algo_order() {
        let json = r#"{
            "algoId": 123456789,
            "clientAlgoId": "test-algo-order-1",
            "algoType": "CONDITIONAL",
            "type": "STOP_MARKET",
            "symbol": "BTCUSDT",
            "side": "BUY",
            "positionSide": "BOTH",
            "timeInForce": "GTC",
            "quantity": "0.001",
            "algoStatus": "NEW",
            "triggerPrice": "45000.00",
            "workingType": "MARK_PRICE",
            "reduceOnly": false,
            "createTime": 1625474304765,
            "updateTime": 1625474304765
        }"#;

        let order: BinanceFuturesAlgoOrder =
            serde_json::from_str(json).expect("Failed to parse algo order");

        assert_eq!(order.algo_id, 123_456_789);
        assert_eq!(order.client_algo_id, "test-algo-order-1");
        assert_eq!(order.algo_type, BinanceAlgoType::Conditional);
        assert_eq!(order.order_type, BinanceFuturesOrderType::StopMarket);
        assert_eq!(order.symbol.as_str(), "BTCUSDT");
        assert_eq!(order.side, BinanceSide::Buy);
        assert_eq!(order.algo_status, Some(BinanceAlgoStatus::New));
        assert_eq!(order.trigger_price, Some("45000.00".to_string()));
    }

    #[rstest]
    #[case("actualQty", "actualPrice")]
    #[case("executedQty", "avgPrice")]
    fn test_parse_algo_order_finished(#[case] quantity_field: &str, #[case] price_field: &str) {
        let json = load_fixture_string("futures/http_json/algo_order_response.json")
            .replace("actualQty", quantity_field)
            .replace("actualPrice", price_field);

        let order: BinanceFuturesAlgoOrder =
            serde_json::from_str(&json).expect("Failed to parse finished algo order");

        assert_eq!(order.algo_status, Some(BinanceAlgoStatus::Finished));
        assert_eq!(order.order_type, BinanceFuturesOrderType::StopMarket);
        assert_eq!(order.actual_order_id, Some("987654321".to_string()));
        assert_eq!(order.executed_qty, Some("0.001".to_string()));
        assert_eq!(order.avg_price, Some("50000.00".to_string()));
    }

    #[rstest]
    fn test_parse_algo_order_cancel_response() {
        let json = r#"{
            "algoId": 123456789,
            "clientAlgoId": "test-algo-order-1",
            "code": "200",
            "msg": "success"
        }"#;

        let response: BinanceFuturesAlgoOrderCancelResponse =
            serde_json::from_str(json).expect("Failed to parse algo cancel response");

        assert_eq!(response.algo_id, 123_456_789);
        assert_eq!(response.client_algo_id, "test-algo-order-1");
        assert_eq!(response.code, "200");
        assert_eq!(response.msg, "success");
    }

    #[rstest]
    fn test_order_to_report_decodes_broker_id() {
        let json = r#"{
            "orderId": 12345678,
            "symbol": "BTCUSDT",
            "status": "NEW",
            "clientOrderId": "x-aHRE4BCj-T0000000000000",
            "price": "50000.00",
            "avgPrice": "0.00",
            "origQty": "0.001",
            "executedQty": "0.000",
            "cumQuote": "0.00",
            "timeInForce": "GTC",
            "type": "LIMIT",
            "reduceOnly": false,
            "closePosition": false,
            "side": "BUY",
            "positionSide": "BOTH",
            "stopPrice": "0.00",
            "workingType": "CONTRACT_PRICE",
            "priceProtect": false,
            "origType": "LIMIT",
            "priceMatch": "NONE",
            "selfTradePreventionMode": "NONE",
            "goodTillDate": 0,
            "time": 1625474304765,
            "updateTime": 1625474304765
        }"#;

        let order: BinanceFuturesOrder = serde_json::from_str(json).unwrap();
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, false, ts_init)
            .unwrap();

        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from("O-20200101-000000-000-000-0")),
        );
        assert_eq!(report.price, Some(Price::from("50000.00")));
    }

    #[rstest]
    fn test_order_to_report_rejects_invalid_client_order_id() {
        let mut order = order_with_price("50000.00");
        order.client_order_id = String::new();

        let result = order.to_order_status_report(
            AccountId::from("BINANCE-FUTURES-001"),
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            2,
            3,
            false,
            UnixNanos::from(1_000_000_000_u64),
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "invalid Binance client order ID ''"
        );
    }

    #[rstest]
    #[case("0")]
    #[case("")]
    fn test_order_to_report_omits_missing_price(#[case] price: &str) {
        let order = order_with_price(price);
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, false, ts_init)
            .unwrap();

        assert_eq!(report.price, None);
    }

    #[rstest]
    fn test_order_to_report_sets_avg_px_for_filled_market_order() {
        let mut order = order_with_price("0");
        order.status = BinanceOrderStatus::Filled;
        order.executed_qty = "0.001".to_string();
        order.cum_quote = "50.00".to_string();
        order.avg_price = Some("50000.005".to_string());
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, false, ts_init)
            .unwrap();

        assert_eq!(report.price, None);
        assert_eq!(
            report.avg_px,
            Some(Decimal::from_str_exact("50000.005").unwrap())
        );
    }

    #[rstest]
    fn test_order_to_report_omits_avg_px_without_fills() {
        let mut order = order_with_price("0");
        order.avg_price = Some("50000.005".to_string());
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, false, ts_init)
            .unwrap();

        assert_eq!(report.avg_px, None);
    }

    #[rstest]
    fn test_order_to_report_rejects_invalid_avg_px_for_filled_order() {
        let mut order = order_with_price("0");
        order.executed_qty = "0.001".to_string();
        order.avg_price = Some("not-a-number".to_string());
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = order.to_order_status_report(account_id, instrument_id, 2, 3, false, ts_init);

        let error = result.unwrap_err().to_string();
        assert!(error.contains("avg_price"));
    }

    #[rstest]
    #[case::child_only(None, BinanceTimeInForce::Gtx, true)]
    #[case::plain_child(None, BinanceTimeInForce::Gtc, false)]
    #[case::explicit_parent(Some(BinanceTimeInForce::Gtc), BinanceTimeInForce::Gtx, false)]
    #[case::maker_parent(Some(BinanceTimeInForce::Gtx), BinanceTimeInForce::Gtc, true)]
    fn test_algo_order_with_actual_preserves_post_only(
        #[case] parent_tif: Option<BinanceTimeInForce>,
        #[case] child_tif: BinanceTimeInForce,
        #[case] post_only: bool,
        #[values(BinanceFuturesOrderType::Stop, BinanceFuturesOrderType::TakeProfit)]
        order_type: BinanceFuturesOrderType,
    ) {
        let mut actual = order_with_price("45000.00");
        actual.order_type = BinanceFuturesOrderType::Limit;
        actual.side = BinanceSide::Sell;
        actual.time_in_force = child_tif;
        let mut algo = algo_order_with_price(Some("45000.00"));
        algo.order_type = order_type;
        algo.algo_status = Some(BinanceAlgoStatus::Finished);
        algo.actual_order_id = Some(actual.order_id.to_string());
        algo.time_in_force = parent_tif;

        let report = algo
            .to_order_status_report_with_actual(
                &actual,
                AccountId::from("BINANCE-FUTURES-001"),
                InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                2,
                3,
                false,
                UnixNanos::from(1_000_000_000_u64),
            )
            .unwrap();

        assert_eq!(report.time_in_force, TimeInForce::Gtc);
        assert_eq!(report.post_only, post_only);
    }

    #[rstest]
    fn test_close_all_algo_report_with_actual_uses_matching_engine_quantity() {
        let mut algo = algo_order_with_price(None);
        algo.order_type = BinanceFuturesOrderType::StopMarket;
        algo.quantity = None;
        algo.close_position = Some(true);
        algo.algo_status = Some(BinanceAlgoStatus::Finished);
        algo.actual_order_id = Some("987654321".to_string());
        algo.executed_qty = Some("0.002".to_string());
        algo.avg_price = Some("49000.00".to_string());
        algo.reduce_only = Some(true);
        algo.trigger_time = Some(1_625_474_305_000);
        algo.time_in_force = Some(BinanceTimeInForce::Gtd);
        algo.good_till_date = Some(1_700_000_601_000);
        algo.update_time = Some(1_625_474_305_500);

        let mut actual = order_with_price("0");
        actual.order_id = 987_654_321;
        actual.orig_qty = "0.002".to_string();
        actual.executed_qty = "0.001".to_string();
        actual.avg_price = Some("50000.00".to_string());
        actual.status = BinanceOrderStatus::PartiallyFilled;
        actual.order_type = BinanceFuturesOrderType::Market;
        actual.side = BinanceSide::Sell;
        actual.time = Some(1_625_474_305_000);
        actual.update_time = Some(1_625_474_306_000);

        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);
        let report = algo
            .to_order_status_report_with_actual(
                &actual,
                account_id,
                instrument_id,
                2,
                3,
                false,
                ts_init,
            )
            .unwrap();

        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from("my-algo-order-1"))
        );
        assert_eq!(report.venue_order_id, VenueOrderId::from("987654321"));
        assert_eq!(report.order_type, OrderType::StopMarket);
        assert_eq!(report.order_status, OrderStatus::PartiallyFilled);
        assert_eq!(report.quantity, Quantity::from("0.002"));
        assert_eq!(report.filled_qty, Quantity::from("0.001"));
        assert_eq!(report.avg_px, Some(Decimal::from(50000)));
        assert_eq!(report.trigger_price, Some(Price::from("45000.00")));
        assert_eq!(report.trigger_type, Some(TriggerType::MarkPrice));
        assert!(report.reduce_only);
        assert_eq!(
            report.expire_time,
            Some(UnixNanos::from_millis(1_700_000_601_000)),
        );
        assert_eq!(
            report.ts_triggered,
            Some(UnixNanos::from_millis(1_625_474_305_000))
        );
        assert_eq!(
            report.ts_accepted,
            UnixNanos::from_millis(1_625_474_304_765)
        );
        assert_eq!(report.ts_last, UnixNanos::from_millis(1_625_474_306_000));
    }

    #[rstest]
    #[case(BinanceAlgoStatus::Finished, Some("0.001"), OrderStatus::Filled)]
    #[case(BinanceAlgoStatus::Finished, Some("0.0005"), OrderStatus::Canceled)]
    #[case(
        BinanceAlgoStatus::Triggered,
        Some("0.0005"),
        OrderStatus::PartiallyFilled
    )]
    #[case(BinanceAlgoStatus::Triggered, None, OrderStatus::Accepted)]
    fn test_algo_order_status_uses_actual_quantity_conservatively(
        #[case] algo_status: BinanceAlgoStatus,
        #[case] executed_qty: Option<&str>,
        #[case] expected: OrderStatus,
    ) {
        let mut order = algo_order_with_price(None);
        order.algo_status = Some(algo_status);
        order.executed_qty = executed_qty.map(str::to_string);

        assert_eq!(order.parse_order_status().unwrap(), expected);
    }

    #[rstest]
    fn test_algo_order_to_report_sets_price() {
        let order = algo_order_with_price(Some("50000.00"));
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(report.price, Some(Price::from("50000.00")));
    }

    #[rstest]
    fn test_algo_order_to_report_sets_actual_fill_fields() {
        let json = load_fixture_string("futures/http_json/algo_order_response.json");
        let order: BinanceFuturesAlgoOrder = serde_json::from_str(&json).unwrap();
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(report.order_status, OrderStatus::Filled);
        assert_eq!(report.filled_qty.as_decimal(), dec!(0.001));
        assert_eq!(report.price, None);
        assert_eq!(report.avg_px, Some(dec!(50000.00)));
    }

    #[rstest]
    fn test_algo_order_to_report_omits_avg_price_without_fills() {
        let mut order = algo_order_with_price(None);
        order.executed_qty = Some("0".to_string());
        order.avg_price = Some("not-a-number".to_string());
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(report.filled_qty.as_decimal(), Decimal::ZERO);
        assert_eq!(report.avg_px, None);
    }

    #[rstest]
    fn test_algo_order_to_report_sets_trigger_fields() {
        let order = algo_order_with_price(Some("44000.00"));
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(report.trigger_price, Some(Price::from("45000.00")));
        assert_eq!(report.trigger_type, Some(TriggerType::MarkPrice));
    }

    #[rstest]
    fn test_algo_order_to_report_sets_trailing_fields() {
        let mut order = algo_order_with_price(None);
        order.order_type = BinanceFuturesOrderType::TrailingStopMarket;
        order.trigger_price = None;
        order.activate_price = Some("45000.00".to_string());
        order.callback_rate = Some("0.25".to_string());
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(report.trigger_price, Some(Price::from("45000.00")));
        assert_eq!(report.trigger_type, Some(TriggerType::MarkPrice));
        assert_eq!(report.trailing_offset, Some(Decimal::from(25)));
        assert_eq!(
            report.trailing_offset_type,
            Some(TrailingOffsetType::BasisPoints),
        );
    }

    #[rstest]
    #[case(None)]
    #[case(Some("0"))]
    #[case(Some(""))]
    fn test_algo_order_to_report_omits_missing_price(#[case] price: Option<&str>) {
        let order = algo_order_with_price(price);
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(report.price, None);
    }

    #[rstest]
    fn test_order_to_report_rejects_invalid_price() {
        let order = order_with_price("not-a-number");
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = order.to_order_status_report(account_id, instrument_id, 2, 3, false, ts_init);

        let error = result.unwrap_err().to_string();
        assert!(error.contains("invalid price"));
    }

    #[rstest]
    fn test_algo_order_to_report_rejects_invalid_trigger_price() {
        let mut order = algo_order_with_price(Some("50000.00"));
        order.trigger_price = Some("not-a-number".to_string());
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = order.to_order_status_report(account_id, instrument_id, 2, 3, ts_init);

        let error = result.unwrap_err().to_string();
        assert!(error.contains("trigger_price"));
    }

    #[rstest]
    fn test_algo_order_to_report_rejects_missing_trigger_price() {
        let mut order = algo_order_with_price(None);
        order.order_type = BinanceFuturesOrderType::StopMarket;
        order.trigger_price = None;
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = order.to_order_status_report(account_id, instrument_id, 2, 3, ts_init);

        let error = result.unwrap_err().to_string();
        assert!(error.contains("missing positive trigger_price"));
    }

    #[rstest]
    fn test_algo_order_to_report_rejects_invalid_callback_rate() {
        let mut order = algo_order_with_price(None);
        order.order_type = BinanceFuturesOrderType::TrailingStopMarket;
        order.trigger_price = None;
        order.activate_price = Some("45000.00".to_string());
        order.callback_rate = Some("not-a-number".to_string());
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = order.to_order_status_report(account_id, instrument_id, 2, 3, ts_init);

        let error = result.unwrap_err().to_string();
        assert!(error.contains("callback_rate"));
    }

    #[rstest]
    fn test_algo_order_to_report_rejects_invalid_price() {
        let order = algo_order_with_price(Some("not-a-number"));
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let result = order.to_order_status_report(account_id, instrument_id, 2, 3, ts_init);

        let error = result.unwrap_err().to_string();
        assert!(error.contains("invalid price"));
    }

    #[rstest]
    fn test_order_to_report_preserves_good_till_date() {
        let mut order = order_with_price("50000.00");
        order.time_in_force = BinanceTimeInForce::Gtd;
        order.good_till_date = Some(1_700_000_601_000);
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, false, ts_init)
            .unwrap();

        assert_eq!(report.time_in_force, TimeInForce::Gtd);
        assert_eq!(
            report.expire_time,
            Some(UnixNanos::from_millis(1_700_000_601_000)),
        );
    }

    #[rstest]
    fn test_algo_order_to_report_accepts_position_linked_gtc() {
        let json = load_fixture_string("futures/http_json/algo_order_response.json");
        let mut value: serde_json::Value = serde_json::from_str(&json).unwrap();
        value["timeInForce"] = "GTE_GTC".into();
        value["algoStatus"] = "CANCELED".into();
        value["quantity"] = "0.000".into();
        value["actualOrderId"] = "".into();
        value["actualQty"] = "0.000".into();
        value["closePosition"] = true.into();
        value["reduceOnly"] = true.into();
        let order: BinanceFuturesAlgoOrder = serde_json::from_value(value).unwrap();

        let report = order
            .to_order_status_report(
                AccountId::from("BINANCE-FUTURES-001"),
                InstrumentId::from("BTCUSDT-PERP.BINANCE"),
                2,
                3,
                UnixNanos::from(1_000_000_000_u64),
            )
            .unwrap();

        assert_eq!(
            serde_json::to_string(&order.time_in_force).unwrap(),
            "\"GTE_GTC\""
        );
        assert_eq!(report.time_in_force, TimeInForce::Gtc);
        assert_eq!(report.order_type, OrderType::StopMarket);
        assert_eq!(report.order_status, OrderStatus::Canceled);
        assert_eq!(report.venue_order_id, VenueOrderId::from("123456789"));
        assert_eq!(report.quantity, Quantity::from("0.000"));
        assert_eq!(report.filled_qty, Quantity::from("0.000"));
        assert_eq!(report.expire_time, None);
    }

    #[rstest]
    #[case(BinanceTimeInForce::Gtx, true)]
    #[case(BinanceTimeInForce::Gtc, false)]
    fn test_algo_order_to_report_preserves_post_only(
        #[case] time_in_force: BinanceTimeInForce,
        #[case] post_only: bool,
        #[values(BinanceFuturesOrderType::Stop, BinanceFuturesOrderType::TakeProfit)]
        order_type: BinanceFuturesOrderType,
    ) {
        let mut order = algo_order_with_price(Some("50000.00"));
        order.order_type = order_type;
        order.time_in_force = Some(time_in_force);
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(report.time_in_force, TimeInForce::Gtc);
        assert_eq!(report.post_only, post_only);
    }

    #[rstest]
    fn test_algo_order_to_report_preserves_good_till_date() {
        let mut order = algo_order_with_price(Some("50000.00"));
        order.time_in_force = Some(BinanceTimeInForce::Gtd);
        order.good_till_date = Some(1_700_000_601_000);
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(report.time_in_force, TimeInForce::Gtd);
        assert_eq!(
            report.expire_time,
            Some(UnixNanos::from_millis(1_700_000_601_000)),
        );
    }

    fn order_with_price(price: &str) -> BinanceFuturesOrder {
        BinanceFuturesOrder {
            symbol: Ustr::from("BTCUSDT"),
            order_id: 12_345_678,
            client_order_id: "external-order".to_string(),
            orig_qty: "0.001".to_string(),
            executed_qty: "0.000".to_string(),
            cum_quote: "0.00".to_string(),
            price: price.to_string(),
            avg_price: Some("0.00".to_string()),
            stop_price: Some("0.00".to_string()),
            status: BinanceOrderStatus::New,
            time_in_force: BinanceTimeInForce::Gtc,
            order_type: BinanceFuturesOrderType::Market,
            orig_type: Some(BinanceFuturesOrderType::Market),
            side: BinanceSide::Buy,
            position_side: Some(BinancePositionSide::Both),
            reduce_only: Some(false),
            close_position: Some(false),
            activate_price: None,
            price_rate: None,
            working_type: Some(BinanceWorkingType::ContractPrice),
            price_protect: Some(false),
            is_isolated: None,
            good_till_date: Some(0),
            price_match: Some(BinancePriceMatch::None),
            self_trade_prevention_mode: Some(BinanceSelfTradePreventionMode::None),
            time: Some(1_625_474_304_000),
            update_time: Some(1_625_474_304_765),
            working_type_id: None,
        }
    }

    fn algo_order_with_price(price: Option<&str>) -> BinanceFuturesAlgoOrder {
        BinanceFuturesAlgoOrder {
            algo_id: 123_456_789,
            client_algo_id: "x-aHRE4BCj-Rmy-algo-order-1".to_string(),
            algo_type: BinanceAlgoType::Conditional,
            order_type: BinanceFuturesOrderType::TakeProfit,
            symbol: Ustr::from("BTCUSDT"),
            side: BinanceSide::Sell,
            position_side: Some(BinancePositionSide::Both),
            time_in_force: Some(BinanceTimeInForce::Gtc),
            quantity: Some("0.001".to_string()),
            algo_status: Some(BinanceAlgoStatus::New),
            trigger_price: Some("45000.00".to_string()),
            price: price.map(str::to_string),
            working_type: Some(BinanceWorkingType::MarkPrice),
            close_position: Some(false),
            price_protect: None,
            reduce_only: Some(false),
            activate_price: None,
            callback_rate: None,
            good_till_date: Some(0),
            create_time: Some(1_625_474_304_765),
            update_time: Some(1_625_474_304_765),
            trigger_time: None,
            actual_order_id: None,
            executed_qty: None,
            avg_price: None,
        }
    }

    #[rstest]
    fn test_user_trade_to_fill_report_rejects_invalid_commission() {
        let trade = BinanceUserTrade {
            symbol: Ustr::from("BTCUSDT"),
            id: 100,
            order_id: 200,
            price: "50000.00".to_string(),
            qty: "0.001".to_string(),
            quote_qty: None,
            realized_pnl: "0".to_string(),
            side: BinanceSide::Buy,
            position_side: None,
            time: 1_625_474_304_000,
            buyer: true,
            maker: false,
            commission: Some("not-a-number".to_string()),
            commission_asset: Some(Ustr::from("USDT")),
            margin_asset: None,
        };

        let result = trade.to_fill_report(
            AccountId::from("BINANCE-FUTURES-001"),
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            2,
            3,
            Currency::USDT(),
            UnixNanos::from(1_000_000_000_u64),
        );

        let error = result.unwrap_err().to_string();
        assert!(error.contains("commission"));
    }

    #[rstest]
    fn test_algo_order_to_report_decodes_broker_id() {
        let json = r#"{
            "algoId": 123456789,
            "clientAlgoId": "x-aHRE4BCj-Rmy-algo-order-1",
            "algoType": "CONDITIONAL",
            "type": "STOP_MARKET",
            "symbol": "BTCUSDT",
            "side": "BUY",
            "positionSide": "BOTH",
            "timeInForce": "GTC",
            "quantity": "0.001",
            "algoStatus": "NEW",
            "triggerPrice": "45000.00",
            "workingType": "MARK_PRICE",
            "reduceOnly": false,
            "createTime": 1625474304765,
            "updateTime": 1625474304765
        }"#;

        let order: BinanceFuturesAlgoOrder = serde_json::from_str(json).unwrap();
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(
            report.client_order_id,
            Some(ClientOrderId::from("my-algo-order-1")),
        );
    }

    #[rstest]
    fn test_algo_order_to_report_rejects_invalid_client_order_id() {
        let mut order = algo_order_with_price(None);
        order.client_algo_id = "x-aHRE4BCj-R".to_string();

        let result = order.to_order_status_report(
            AccountId::from("BINANCE-FUTURES-001"),
            InstrumentId::from("BTCUSDT-PERP.BINANCE"),
            2,
            3,
            UnixNanos::from(1_000_000_000_u64),
        );

        assert_eq!(
            result.unwrap_err().to_string(),
            "missing raw broker client order ID payload"
        );
    }

    #[rstest]
    #[case(None, "123456789")]
    #[case(Some(""), "123456789")]
    #[case(Some("987654321"), "987654321")]
    fn test_algo_order_to_report_selects_valid_venue_order_id(
        #[case] actual_order_id: Option<&str>,
        #[case] expected_venue_order_id: &str,
    ) {
        let order = BinanceFuturesAlgoOrder {
            algo_id: 123_456_789,
            client_algo_id: "x-aHRE4BCj-Rmy-algo-order-1".to_string(),
            algo_type: BinanceAlgoType::Conditional,
            order_type: BinanceFuturesOrderType::StopMarket,
            symbol: Ustr::from("BTCUSDT"),
            side: BinanceSide::Buy,
            position_side: Some(BinancePositionSide::Both),
            time_in_force: Some(BinanceTimeInForce::Gtc),
            quantity: Some("0.001".to_string()),
            algo_status: Some(BinanceAlgoStatus::New),
            trigger_price: Some("45000.00".to_string()),
            price: None,
            working_type: Some(BinanceWorkingType::MarkPrice),
            close_position: Some(false),
            price_protect: None,
            reduce_only: Some(false),
            activate_price: None,
            callback_rate: None,
            good_till_date: Some(0),
            create_time: Some(1_625_474_304_765),
            update_time: Some(1_625_474_304_765),
            trigger_time: None,
            actual_order_id: actual_order_id.map(str::to_string),
            executed_qty: None,
            avg_price: None,
        };
        let account_id = AccountId::from("BINANCE-FUTURES-001");
        let instrument_id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let ts_init = UnixNanos::from(1_000_000_000_u64);

        let report = order
            .to_order_status_report(account_id, instrument_id, 2, 3, ts_init)
            .unwrap();

        assert_eq!(
            report.venue_order_id,
            VenueOrderId::new(expected_venue_order_id)
        );
    }

    #[rstest]
    #[case(BinanceOrderStatus::Expired, false, OrderStatus::Expired)]
    #[case(BinanceOrderStatus::Expired, true, OrderStatus::Canceled)]
    #[case(BinanceOrderStatus::ExpiredInMatch, false, OrderStatus::Expired)]
    #[case(BinanceOrderStatus::ExpiredInMatch, true, OrderStatus::Canceled)]
    fn test_to_nautilus_order_status_expired_respects_treat_as_canceled(
        #[case] status: BinanceOrderStatus,
        #[case] treat_expired_as_canceled: bool,
        #[case] expected: OrderStatus,
    ) {
        let result = status
            .to_nautilus_order_status(treat_expired_as_canceled)
            .unwrap();
        assert_eq!(result, expected);
    }
}
