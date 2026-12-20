// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2026 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  you may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Portfolio Margin user-data events.
//!
//! <https://developers.binance.com/en/docs/products/derivatives-trading-portfolio-margin/user-data-streams>

use std::borrow::Cow;

use rust_decimal::Decimal;
use serde::{Deserialize, Deserializer, de};
use ustr::Ustr;

use crate::{
    common::enums::{
        BinanceAlgoStatus, BinanceAlgoType, BinanceFuturesOrderType, BinanceOrderStatus,
        BinancePositionSide, BinancePriceMatch, BinanceProductType, BinanceSelfTradePreventionMode,
        BinanceSide, BinanceTimeInForce, BinanceWorkingType,
    },
    futures::websocket::streams::messages::{
        AccountUpdateReason, BinanceExecutionType, LeverageConfig,
    },
    spot::{enums::BinanceSpotOrderType, websocket::trading::user_data::BinanceSpotExecutionType},
};

/// Typed events on the Portfolio Margin private stream.
#[derive(Debug, Deserialize)]
#[serde(tag = "e")]
pub enum BinancePapiEvent {
    /// Futures balance and position changes.
    #[serde(rename = "ACCOUNT_UPDATE")]
    FuturesAccount(BinancePapiFuturesAccount),
    /// Futures matching-engine order update.
    #[serde(rename = "ORDER_TRADE_UPDATE")]
    FuturesOrder(Box<BinancePapiFuturesOrder>),
    /// Futures leverage or account configuration change.
    #[serde(rename = "ACCOUNT_CONFIG_UPDATE")]
    FuturesConfig(BinancePapiFuturesConfig),
    /// Legacy futures conditional-order update.
    #[serde(rename = "CONDITIONAL_ORDER_TRADE_UPDATE")]
    ConditionalOrder(Box<BinancePapiConditionalOrder>),
    /// Margin balance-delta notification.
    #[serde(rename = "balanceUpdate")]
    MarginBalance(BinancePapiMarginBalance),
    /// Margin matching-engine order update.
    #[serde(rename = "executionReport")]
    MarginOrder(Box<BinancePapiMarginOrder>),
    /// Updated Margin asset balances.
    #[serde(rename = "outboundAccountPosition")]
    MarginAccount(BinancePapiMarginAccount),
    /// Margin liability update.
    #[serde(rename = "liabilityChange")]
    Liability(BinancePapiLiability),
    /// Open-order loss update.
    #[serde(rename = "openOrderLoss")]
    OpenOrderLoss(BinancePapiOpenOrderLoss),
    /// Portfolio Margin risk warning.
    #[serde(rename = "riskLevelChange", alias = "RISK_LEVEL_CHANGE")]
    RiskLevel(BinancePapiRisk),
    /// Listen key has expired.
    #[serde(rename = "listenKeyExpired")]
    ListenKeyExpired {
        /// Expiration notification time in milliseconds.
        #[serde(rename = "E")]
        event_time: u64,
    },
    /// Futures algo-service order update.
    #[serde(rename = "ALGO_UPDATE")]
    AlgoOrder(Box<BinancePapiAlgoOrder>),
}

impl BinancePapiEvent {
    /// Returns the event generation time in milliseconds.
    #[must_use]
    pub const fn event_time(&self) -> u64 {
        match self {
            Self::FuturesAccount(event) => event.context.event_time,
            Self::FuturesOrder(event) => event.context.event_time,
            Self::FuturesConfig(event) => event.context.event_time,
            Self::ConditionalOrder(event) => event.context.event_time,
            Self::MarginBalance(event) => event.event_time,
            Self::MarginOrder(event) => event.event_time,
            Self::MarginAccount(event) => event.event_time,
            Self::Liability(event) => event.event_time,
            Self::OpenOrderLoss(event) => event.event_time,
            Self::RiskLevel(event) => event.event_time,
            Self::ListenKeyExpired { event_time } => *event_time,
            Self::AlgoOrder(event) => event.context.event_time,
        }
    }

    /// Identifies the account, execution, or session recipients of the event.
    #[must_use]
    pub fn route(&self) -> BinancePapiEventRoute {
        use BinancePapiEventRoute::{
            Account, AccountAndExecution, AccountAndExecutions, Execution, Session,
        };

        match self {
            Self::FuturesAccount(event) => AccountAndExecution(event.context.unit.into()),
            Self::FuturesOrder(event) => Execution(event.context.unit.into()),
            Self::FuturesConfig(event) => AccountAndExecution(event.context.unit.into()),
            Self::ConditionalOrder(event) => Execution(event.context.unit.into()),
            Self::MarginOrder(_) => Execution(BinanceProductType::Margin),
            Self::RiskLevel(_) => AccountAndExecutions,
            Self::ListenKeyExpired { .. } => Session,
            Self::AlgoOrder(event) => Execution(event.context.unit.into()),
            Self::MarginBalance(_)
            | Self::MarginAccount(_)
            | Self::Liability(_)
            | Self::OpenOrderLoss(_) => Account,
        }
    }

    /// Returns the matching-engine fill identity when the event identifies a trade.
    ///
    /// The order ID distinguishes fills on different orders that share a trade ID. Futures
    /// liquidation notifications require a positive trade ID and a nonzero fill quantity.
    #[must_use]
    pub fn trade_key(&self) -> Option<BinancePapiTradeKey> {
        let (product, symbol, order_id, id) = match self {
            Self::FuturesOrder(event)
                if event.order.execution_type == BinanceExecutionType::Trade
                    || (event.order.execution_type == BinanceExecutionType::Calculated
                        && event.order.trade_id > 0
                        && !event.order.last_filled_qty.is_zero()) =>
            {
                (
                    event.context.unit.into(),
                    event.order.symbol,
                    event.order.order_id,
                    event.order.trade_id,
                )
            }
            Self::MarginOrder(event) if event.execution_type == BinanceSpotExecutionType::Trade => {
                (
                    BinanceProductType::Margin,
                    event.symbol,
                    event.order_id,
                    event.trade_id,
                )
            }
            _ => return None,
        };

        (id >= 0).then_some(BinancePapiTradeKey {
            product,
            symbol,
            order_id,
            id,
        })
    }

    /// Returns the primary order identity for an ordinary, conditional, or algo order event.
    #[must_use]
    pub fn order_key(&self) -> Option<BinancePapiOrderKey> {
        use BinancePapiOrderKind::{Algo, Conditional, Order};

        let (product, kind, symbol, id) = match self {
            Self::FuturesOrder(event) => (
                event.context.unit.into(),
                Order,
                event.order.symbol,
                event.order.order_id,
            ),
            Self::ConditionalOrder(event) => (
                event.context.unit.into(),
                Conditional,
                event.order.symbol,
                event.order.strategy_id,
            ),
            Self::AlgoOrder(event) => (
                event.context.unit.into(),
                Algo,
                event.order.symbol,
                event.order.algo_id,
            ),
            Self::MarginOrder(event) => (
                BinanceProductType::Margin,
                Order,
                event.symbol,
                event.order_id,
            ),
            _ => return None,
        };

        Some(BinancePapiOrderKey {
            product,
            symbol,
            kind,
            id,
        })
    }

    /// Returns the linked parent, child, or order list when the event identifies one.
    #[must_use]
    pub fn related_order_key(&self) -> Option<BinancePapiOrderKey> {
        use BinancePapiOrderKind::{Conditional, List, Order};

        let primary = self.order_key()?;

        let (kind, id) = match self {
            Self::FuturesOrder(event) => (Conditional, event.order.strategy_id?),
            Self::ConditionalOrder(event) => (Order, event.order.order_id?),
            Self::AlgoOrder(event) => (Order, event.order.actual_order_id?),
            Self::MarginOrder(event) => (List, event.order_list_id),
            _ => return None,
        };

        (id > 0 || (id == 0 && kind == List)).then_some(BinancePapiOrderKey {
            kind,
            id,
            ..primary
        })
    }
}

/// Business unit on Portfolio Margin futures events.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
pub enum BinancePapiFuturesUnit {
    /// USD-M Futures.
    #[serde(rename = "UM")]
    UsdM,
    /// COIN-M Futures.
    #[serde(rename = "CM")]
    CoinM,
}

impl From<BinancePapiFuturesUnit> for BinanceProductType {
    fn from(value: BinancePapiFuturesUnit) -> Self {
        match value {
            BinancePapiFuturesUnit::UsdM => Self::UsdM,
            BinancePapiFuturesUnit::CoinM => Self::CoinM,
        }
    }
}

/// Product and event times shared by futures messages.
#[derive(Debug, Deserialize)]
pub struct BinancePapiFuturesContext {
    /// Futures business unit.
    #[serde(rename = "fs")]
    pub unit: BinancePapiFuturesUnit,
    /// Event generation time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: u64,
    /// Transaction time in milliseconds.
    #[serde(rename = "T")]
    pub transaction_time: u64,
}

/// Owner of a decoded Portfolio Margin stream event.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BinancePapiEventRoute {
    /// Shared account owner.
    Account,
    /// Execution owner for a single product.
    Execution(BinanceProductType),
    /// Shared account owner and execution owner for the relevant futures product.
    AccountAndExecution(BinanceProductType),
    /// Shared account owner and every execution owner.
    AccountAndExecutions,
    /// Listen-key lifecycle owner.
    Session,
}

/// Distinguishes independent order ID namespaces on the same product and symbol.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum BinancePapiOrderKind {
    /// Order placed in the matching engine.
    Order,
    /// Legacy conditional-order strategy.
    Conditional,
    /// Algo-service order before or after triggering.
    Algo,
    /// Margin order list.
    List,
}

/// Order identity within the account that owns the stream.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BinancePapiOrderKey {
    /// Binance product.
    pub product: BinanceProductType,
    /// Venue symbol.
    pub symbol: Ustr,
    /// Venue order ID namespace.
    pub kind: BinancePapiOrderKind,
    /// Raw ID in the corresponding namespace.
    pub id: i64,
}

/// Fill identity within a Portfolio Margin account, shared by stream and REST evidence.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BinancePapiTradeKey {
    /// Binance product.
    pub product: BinanceProductType,
    /// Venue symbol.
    pub symbol: Ustr,
    /// Matching-engine order ID for this fill.
    pub order_id: i64,
    /// Raw matching-engine trade ID.
    pub id: i64,
}

/// Changed futures balances and positions.
#[derive(Debug, Deserialize)]
pub struct BinancePapiFuturesAccount {
    /// Futures business unit and event times.
    #[serde(flatten)]
    pub context: BinancePapiFuturesContext,
    /// COIN-M account alias when present.
    #[serde(rename = "i")]
    pub account_alias: Option<Ustr>,
    /// Changed components. Unlisted balances and positions retain their previous values.
    #[serde(rename = "a")]
    pub account: BinancePapiFuturesAccountData,
}

/// Partial account update for one futures business unit.
#[derive(Debug, Deserialize)]
pub struct BinancePapiFuturesAccountData {
    /// Reason for the update.
    #[serde(rename = "m")]
    pub reason: AccountUpdateReason,
    /// Changed wallet balances.
    #[serde(rename = "B")]
    pub balances: Option<Vec<BinancePapiFuturesBalance>>,
    /// Changed positions.
    #[serde(rename = "P")]
    pub positions: Option<Vec<BinancePapiPosition>>,
    /// Trading pair associated with a funding payment.
    #[serde(rename = "S")]
    pub funding_fee_symbol: Option<Ustr>,
}

/// Updated futures wallet balances for one asset.
#[derive(Debug, Hash, Deserialize)]
pub struct BinancePapiFuturesBalance {
    /// Asset code.
    #[serde(rename = "a")]
    pub asset: Ustr,
    /// Wallet balance.
    #[serde(rename = "wb", deserialize_with = "deserialize_exact_decimal")]
    pub wallet_balance: Decimal,
    /// Cross wallet balance.
    #[serde(rename = "cw", deserialize_with = "deserialize_exact_decimal")]
    pub cross_wallet_balance: Decimal,
    /// Balance change excluding realized profit and commissions.
    #[serde(
        rename = "bc",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub balance_change: Option<Decimal>,
}

/// Changed futures position.
#[derive(Debug, Hash, Deserialize)]
pub struct BinancePapiPosition {
    /// Venue symbol.
    #[serde(rename = "s")]
    pub symbol: Ustr,
    /// Signed position amount in venue units.
    #[serde(rename = "pa", deserialize_with = "deserialize_exact_decimal")]
    pub position_amount: Decimal,
    /// Entry price.
    #[serde(rename = "ep", deserialize_with = "deserialize_exact_decimal")]
    pub entry_price: Decimal,
    /// Break-even price.
    #[serde(
        rename = "bep",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub break_even_price: Option<Decimal>,
    /// Accumulated realized profit before fees.
    #[serde(rename = "cr", deserialize_with = "deserialize_exact_decimal")]
    pub accumulated_realized: Decimal,
    /// Unrealized profit.
    #[serde(rename = "up", deserialize_with = "deserialize_exact_decimal")]
    pub unrealized_pnl: Decimal,
    /// Position side.
    #[serde(rename = "ps")]
    pub position_side: BinancePositionSide,
}

/// Ordinary futures order event.
#[derive(Debug, Deserialize)]
pub struct BinancePapiFuturesOrder {
    /// Futures business unit and event times.
    #[serde(flatten)]
    pub context: BinancePapiFuturesContext,
    /// COIN-M account alias when present.
    #[serde(rename = "i")]
    pub account_alias: Option<Ustr>,
    /// Matching-engine order update.
    #[serde(rename = "o")]
    pub order: BinancePapiFuturesOrderData,
}

/// Matching-engine lifecycle and fill data for a futures order.
#[derive(Debug, Deserialize)]
pub struct BinancePapiFuturesOrderData {
    /// Venue symbol.
    #[serde(rename = "s")]
    pub symbol: Ustr,
    /// Client order ID.
    #[serde(rename = "c")]
    pub client_order_id: String,
    /// Order side.
    #[serde(rename = "S")]
    pub side: BinanceSide,
    /// Order type.
    #[serde(rename = "o")]
    pub order_type: BinanceFuturesOrderType,
    /// Time in force.
    #[serde(rename = "f")]
    pub time_in_force: BinanceTimeInForce,
    /// Original quantity in venue units.
    #[serde(rename = "q", deserialize_with = "deserialize_exact_decimal")]
    pub original_qty: Decimal,
    /// Original price.
    #[serde(rename = "p", deserialize_with = "deserialize_exact_decimal")]
    pub original_price: Decimal,
    /// Average fill price.
    #[serde(rename = "ap", deserialize_with = "deserialize_exact_decimal")]
    pub average_price: Decimal,
    /// Legacy stop-price field.
    #[serde(
        rename = "sp",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub stop_price: Option<Decimal>,
    /// Execution type.
    #[serde(rename = "x")]
    pub execution_type: BinanceExecutionType,
    /// Order status.
    #[serde(rename = "X")]
    pub order_status: BinanceOrderStatus,
    /// Matching-engine order ID.
    #[serde(rename = "i")]
    pub order_id: i64,
    /// Last fill quantity in venue units.
    #[serde(rename = "l", deserialize_with = "deserialize_exact_decimal")]
    pub last_filled_qty: Decimal,
    /// Cumulative filled quantity in venue units.
    #[serde(rename = "z", deserialize_with = "deserialize_exact_decimal")]
    pub cumulative_filled_qty: Decimal,
    /// Last fill price.
    #[serde(rename = "L", deserialize_with = "deserialize_exact_decimal")]
    pub last_filled_price: Decimal,
    /// Last fill commission.
    #[serde(
        rename = "n",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub commission: Option<Decimal>,
    /// Commission asset.
    #[serde(rename = "N")]
    pub commission_asset: Option<Ustr>,
    /// Whether the last fill made liquidity.
    #[serde(rename = "m")]
    pub is_maker: bool,
    /// Matching-engine transaction time in milliseconds.
    #[serde(rename = "T")]
    pub trade_time: u64,
    /// Venue trade ID or a non-trade placeholder.
    #[serde(rename = "t")]
    pub trade_id: i64,
    /// Bid notional.
    #[serde(
        rename = "b",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub bids_notional: Option<Decimal>,
    /// Ask notional.
    #[serde(
        rename = "a",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub asks_notional: Option<Decimal>,
    /// Whether this is reduce-only.
    #[serde(rename = "R")]
    pub reduce_only: bool,
    /// Position side.
    #[serde(rename = "ps")]
    pub position_side: BinancePositionSide,
    /// Realized profit for the trade.
    #[serde(rename = "rp", deserialize_with = "deserialize_exact_decimal")]
    pub realized_profit: Decimal,
    /// Legacy strategy type for a child order.
    #[serde(rename = "st")]
    pub strategy_type: Option<Ustr>,
    /// Legacy conditional parent ID.
    #[serde(rename = "si")]
    pub strategy_id: Option<i64>,
    /// Self-trade prevention mode.
    #[serde(rename = "V")]
    pub stp_mode: Option<BinanceSelfTradePreventionMode>,
    /// Good-till-date order expiry in milliseconds.
    #[serde(rename = "gtd")]
    pub good_till_date: Option<u64>,
    /// Client modification ID from an amendment.
    #[serde(rename = "M")]
    pub modify_id: Option<String>,
}

/// Futures account configuration change.
#[derive(Debug, Deserialize)]
pub struct BinancePapiFuturesConfig {
    /// Futures business unit and event times.
    #[serde(flatten)]
    pub context: BinancePapiFuturesContext,
    /// Leverage change for a symbol, when present.
    #[serde(rename = "ac")]
    pub leverage: Option<LeverageConfig>,
}

/// Legacy futures conditional-order event.
#[derive(Debug, Deserialize)]
pub struct BinancePapiConditionalOrder {
    /// Futures business unit and event times.
    #[serde(flatten)]
    pub context: BinancePapiFuturesContext,
    /// Strategy order data.
    #[serde(rename = "so")]
    pub order: BinancePapiConditionalOrderData,
}

/// Legacy conditional strategy and its child order reference.
#[derive(Debug, Deserialize)]
pub struct BinancePapiConditionalOrderData {
    /// Venue symbol.
    #[serde(rename = "s")]
    pub symbol: Ustr,
    /// Client order ID.
    #[serde(rename = "c")]
    pub client_order_id: String,
    /// Order side.
    #[serde(rename = "S")]
    pub side: BinanceSide,
    /// Legacy strategy ID.
    #[serde(rename = "si")]
    pub strategy_id: i64,
    /// Conditional order type.
    #[serde(rename = "st")]
    pub order_type: BinanceFuturesOrderType,
    /// Time in force.
    #[serde(rename = "f")]
    pub time_in_force: BinanceTimeInForce,
    /// Original quantity in venue units.
    #[serde(rename = "q", deserialize_with = "deserialize_exact_decimal")]
    pub original_qty: Decimal,
    /// Original price.
    #[serde(rename = "p", deserialize_with = "deserialize_exact_decimal")]
    pub original_price: Decimal,
    /// Stop price, ignored by trailing stops.
    #[serde(
        rename = "sp",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub stop_price: Option<Decimal>,
    /// Strategy order status.
    #[serde(rename = "os")]
    pub status: BinanceAlgoStatus,
    /// Order book time in milliseconds.
    #[serde(rename = "T")]
    pub order_time: u64,
    /// Strategy update time in milliseconds.
    #[serde(rename = "ut")]
    pub update_time: u64,
    /// Whether this is reduce-only.
    #[serde(rename = "R")]
    pub reduce_only: bool,
    /// Stop price reference.
    #[serde(rename = "wt")]
    pub working_type: BinanceWorkingType,
    /// Position side.
    #[serde(rename = "ps")]
    pub position_side: BinancePositionSide,
    /// Whether this order closes the entire position.
    #[serde(rename = "cp")]
    pub close_position: Option<bool>,
    /// Trailing-stop activation price.
    #[serde(
        rename = "AP",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub activation_price: Option<Decimal>,
    /// Trailing-stop callback rate in percent.
    #[serde(
        rename = "cr",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub callback_rate: Option<Decimal>,
    /// Matching-engine child order ID when present.
    #[serde(rename = "i")]
    pub order_id: Option<i64>,
    /// Self-trade prevention mode.
    #[serde(rename = "V")]
    pub stp_mode: Option<BinanceSelfTradePreventionMode>,
    /// Good-till-date order expiry in milliseconds.
    #[serde(rename = "gtd")]
    pub good_till_date: Option<u64>,
}

/// Margin balance delta and update identity for an account refresh.
#[derive(Debug, Deserialize)]
pub struct BinancePapiMarginBalance {
    /// Event generation time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: u64,
    /// Updated asset.
    #[serde(rename = "a")]
    pub asset: Ustr,
    /// Reported change in balance.
    #[serde(rename = "d", deserialize_with = "deserialize_exact_decimal")]
    pub delta: Decimal,
    /// Balance event update ID.
    #[serde(rename = "U")]
    pub update_id: u64,
    /// Time the change cleared in milliseconds.
    #[serde(rename = "T")]
    pub clear_time: u64,
}

/// Margin order execution report.
#[derive(Debug, Deserialize)]
pub struct BinancePapiMarginOrder {
    /// Event generation time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: u64,
    /// Venue symbol.
    #[serde(rename = "s")]
    pub symbol: Ustr,
    /// Client order ID.
    #[serde(rename = "c")]
    pub client_order_id: String,
    /// Order side.
    #[serde(rename = "S")]
    pub side: BinanceSide,
    /// Margin order type.
    #[serde(rename = "o")]
    pub order_type: BinanceSpotOrderType,
    /// Time in force.
    #[serde(rename = "f")]
    pub time_in_force: BinanceTimeInForce,
    /// Original quantity in venue units.
    #[serde(rename = "q", deserialize_with = "deserialize_exact_decimal")]
    pub original_qty: Decimal,
    /// Original price.
    #[serde(rename = "p", deserialize_with = "deserialize_exact_decimal")]
    pub original_price: Decimal,
    /// Stop price.
    #[serde(
        rename = "P",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub stop_price: Option<Decimal>,
    /// Trailing delta.
    #[serde(rename = "d")]
    pub trailing_delta: Option<u64>,
    /// Iceberg quantity.
    #[serde(
        rename = "F",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub iceberg_qty: Option<Decimal>,
    /// Margin order list ID or the standalone-order sentinel.
    #[serde(rename = "g")]
    pub order_list_id: i64,
    /// Original client order ID on cancellation.
    #[serde(rename = "C")]
    pub original_client_order_id: Option<String>,
    /// Execution type.
    #[serde(rename = "x")]
    pub execution_type: BinanceSpotExecutionType,
    /// Order status.
    #[serde(rename = "X")]
    pub order_status: BinanceOrderStatus,
    /// Order rejection reason.
    #[serde(rename = "r")]
    pub reject_reason: Option<Ustr>,
    /// Matching-engine order ID.
    #[serde(rename = "i")]
    pub order_id: i64,
    /// Last fill quantity in venue units.
    #[serde(rename = "l", deserialize_with = "deserialize_exact_decimal")]
    pub last_filled_qty: Decimal,
    /// Cumulative filled quantity in venue units.
    #[serde(rename = "z", deserialize_with = "deserialize_exact_decimal")]
    pub cumulative_filled_qty: Decimal,
    /// Last fill price.
    #[serde(rename = "L", deserialize_with = "deserialize_exact_decimal")]
    pub last_filled_price: Decimal,
    /// Last fill commission.
    #[serde(
        rename = "n",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub commission: Option<Decimal>,
    /// Commission asset.
    #[serde(rename = "N")]
    pub commission_asset: Option<Ustr>,
    /// Whether the last fill made liquidity.
    #[serde(rename = "m")]
    pub is_maker: bool,
    /// Matching-engine transaction time in milliseconds.
    #[serde(rename = "T")]
    pub trade_time: u64,
    /// Venue trade ID or a non-trade placeholder.
    #[serde(rename = "t")]
    pub trade_id: i64,
    /// Prevented match ID from self-trade prevention.
    #[serde(rename = "v")]
    pub prevented_match_id: Option<i64>,
    /// Execution-report update ID.
    #[serde(rename = "I")]
    pub update_id: u64,
    /// Whether the order is on the order book.
    #[serde(rename = "w")]
    pub is_on_book: bool,
    /// Order creation time in milliseconds.
    #[serde(rename = "O")]
    pub creation_time: u64,
    /// Cumulative filled quote quantity.
    #[serde(rename = "Z", deserialize_with = "deserialize_exact_decimal")]
    pub cumulative_quote_qty: Decimal,
    /// Quote quantity of the last fill.
    #[serde(rename = "Y", deserialize_with = "deserialize_exact_decimal")]
    pub last_quote_qty: Decimal,
    /// Order quantity specified in quote units.
    #[serde(
        rename = "Q",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub quote_order_qty: Option<Decimal>,
    /// Trailing activation time in milliseconds.
    #[serde(rename = "D")]
    pub trailing_time: Option<u64>,
    /// Client strategy ID.
    #[serde(rename = "j")]
    pub strategy_id: Option<i64>,
    /// Client strategy type.
    #[serde(rename = "J")]
    pub strategy_type: Option<i64>,
    /// Signed working time in milliseconds when supplied.
    #[serde(rename = "W")]
    pub working_time: Option<i64>,
    /// Self-trade prevention mode.
    #[serde(rename = "V")]
    pub stp_mode: Option<BinanceSelfTradePreventionMode>,
    /// Trade group ID from self-trade prevention.
    #[serde(rename = "u")]
    pub trade_group_id: Option<i64>,
    /// Counter order ID from self-trade prevention.
    #[serde(rename = "U")]
    pub counter_order_id: Option<i64>,
    /// Cumulative prevented quantity.
    #[serde(
        rename = "A",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub prevented_qty: Option<Decimal>,
    /// Last prevented quantity.
    #[serde(
        rename = "B",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub last_prevented_qty: Option<Decimal>,
    /// Counter symbol from self-trade prevention.
    #[serde(rename = "Cs")]
    pub counter_symbol: Option<Ustr>,
    /// Prevented execution quantity.
    #[serde(
        rename = "pl",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub prevented_execution_qty: Option<Decimal>,
    /// Prevented execution price.
    #[serde(
        rename = "pL",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub prevented_execution_price: Option<Decimal>,
    /// Prevented execution quote quantity.
    #[serde(
        rename = "pY",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub prevented_execution_quote_qty: Option<Decimal>,
    /// Order expiry reason.
    #[serde(rename = "eR")]
    pub expiry_reason: Option<Ustr>,
}

/// Changed Margin asset balances.
#[derive(Debug, Deserialize)]
pub struct BinancePapiMarginAccount {
    /// Event generation time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: u64,
    /// Most recent account update time in milliseconds.
    #[serde(rename = "u")]
    pub last_update_time: u64,
    /// Account update ID.
    #[serde(rename = "U")]
    pub update_id: u64,
    /// Free and locked amounts for the changed assets.
    #[serde(rename = "B")]
    pub balances: Vec<BinancePapiMarginAsset>,
}

/// Updated free and locked amounts for a Margin asset.
#[derive(Debug, Deserialize)]
pub struct BinancePapiMarginAsset {
    /// Asset code.
    #[serde(rename = "a")]
    pub asset: Ustr,
    /// Free balance.
    #[serde(rename = "f", deserialize_with = "deserialize_exact_decimal")]
    pub free: Decimal,
    /// Locked balance.
    #[serde(rename = "l", deserialize_with = "deserialize_exact_decimal")]
    pub locked: Decimal,
}

/// Margin liability update.
#[derive(Debug, Deserialize)]
pub struct BinancePapiLiability {
    /// Event generation time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: u64,
    /// Liability asset.
    #[serde(rename = "a")]
    pub asset: Ustr,
    /// Liability change type.
    #[serde(rename = "t")]
    pub change_type: Ustr,
    /// Liability transaction ID.
    #[serde(rename = "T")]
    pub transaction_id: u64,
    /// Principal.
    #[serde(rename = "p", deserialize_with = "deserialize_exact_decimal")]
    pub principal: Decimal,
    /// Interest.
    #[serde(rename = "i", deserialize_with = "deserialize_exact_decimal")]
    pub interest: Decimal,
    /// Reported total liability.
    #[serde(rename = "l", deserialize_with = "deserialize_exact_decimal")]
    pub total: Decimal,
}

/// Account-level or legacy per-asset open-order loss update.
#[derive(Debug, Deserialize)]
pub struct BinancePapiOpenOrderLoss {
    /// Event generation time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: u64,
    /// Reported loss with its scope and units.
    #[serde(flatten)]
    pub loss: BinancePapiOrderLoss,
}

/// Scope of the reported open-order loss.
#[derive(Debug, Deserialize)]
#[serde(try_from = "OrderLossFields")]
pub enum BinancePapiOrderLoss {
    /// Signed aggregate open-order loss in USD from the `o` field.
    ///
    /// Binance evaluates the absolute loss every five seconds. It pushes an update when the
    /// change in absolute loss exceeds 5% of the last pushed absolute loss.
    AccountUsd(Decimal),
    /// Legacy per-asset open-order loss from the `O` array.
    Assets(Vec<BinancePapiAssetLoss>),
}

#[derive(Deserialize)]
struct OrderLossFields {
    #[serde(
        rename = "o",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    account_usd: Option<Decimal>,
    #[serde(rename = "O")]
    assets: Option<Vec<BinancePapiAssetLoss>>,
}

impl TryFrom<OrderLossFields> for BinancePapiOrderLoss {
    type Error = &'static str;

    fn try_from(value: OrderLossFields) -> Result<Self, Self::Error> {
        match (value.account_usd, value.assets) {
            (Some(loss), None) => Ok(Self::AccountUsd(loss)),
            (None, Some(losses)) => Ok(Self::Assets(losses)),
            _ => Err("Expected one PAPI open-order loss scope"),
        }
    }
}

/// Legacy open-order loss component.
#[derive(Debug, Deserialize)]
pub struct BinancePapiAssetLoss {
    /// Asset identifier.
    #[serde(rename = "a")]
    pub asset: Ustr,
    /// Open-order loss reported for this asset.
    #[serde(rename = "o", deserialize_with = "deserialize_exact_decimal")]
    pub loss: Decimal,
}

/// Portfolio Margin risk warning level.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub enum BinancePapiRiskLevel {
    /// Account is approaching liquidation thresholds.
    MarginCall,
    /// Binance restricts trades to position reductions.
    ReduceOnly,
    /// Binance signals forced liquidation.
    ForceLiquidation,
    /// Warning level unknown to this client.
    #[serde(other)]
    Unknown,
}

/// Account-level risk warning and reported values.
#[derive(Debug, Deserialize)]
pub struct BinancePapiRisk {
    /// Event generation time in milliseconds.
    #[serde(rename = "E")]
    pub event_time: u64,
    /// Risk warning level.
    #[serde(rename = "s")]
    pub level: BinancePapiRiskLevel,
    /// Unified maintenance margin ratio.
    #[serde(rename = "u", deserialize_with = "deserialize_exact_decimal")]
    pub uni_mmr: Decimal,
    /// Account equity in USD.
    #[serde(rename = "eq", deserialize_with = "deserialize_exact_decimal")]
    pub account_equity: Decimal,
    /// Equity in USD before collateral haircuts.
    #[serde(rename = "ae", deserialize_with = "deserialize_exact_decimal")]
    pub actual_equity: Decimal,
    /// Maintenance margin in USD.
    #[serde(rename = "m", deserialize_with = "deserialize_exact_decimal")]
    pub maintenance_margin: Decimal,
}

/// Futures algo-service order event.
#[derive(Debug, Deserialize)]
pub struct BinancePapiAlgoOrder {
    /// Futures business unit and event times.
    #[serde(flatten)]
    pub context: BinancePapiFuturesContext,
    /// Algo order lifecycle and child-order data.
    #[serde(rename = "ao")]
    pub order: BinancePapiAlgoOrderData,
}

/// Algo-service parent and matching-engine child order details.
#[derive(Debug, Deserialize)]
pub struct BinancePapiAlgoOrderData {
    /// Client algo order ID.
    #[serde(rename = "caid")]
    pub client_algo_id: String,
    /// Algo order ID.
    #[serde(rename = "aid")]
    pub algo_id: i64,
    /// Algo service order category.
    #[serde(rename = "at")]
    pub algo_type: BinanceAlgoType,
    /// Venue symbol.
    #[serde(rename = "s")]
    pub symbol: Ustr,
    /// Order type.
    #[serde(rename = "o")]
    pub order_type: BinanceFuturesOrderType,
    /// Order side.
    #[serde(rename = "S")]
    pub side: BinanceSide,
    /// Position side.
    #[serde(rename = "ps")]
    pub position_side: BinancePositionSide,
    /// Time in force.
    #[serde(rename = "f")]
    pub time_in_force: BinanceTimeInForce,
    /// Order quantity in venue units.
    #[serde(
        rename = "q",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub quantity: Option<Decimal>,
    /// Algo lifecycle status.
    #[serde(rename = "X")]
    pub status: BinanceAlgoStatus,
    /// Matching-engine order ID after triggering.
    #[serde(
        rename = "ai",
        default,
        deserialize_with = "deserialize_child_order_id"
    )]
    pub actual_order_id: Option<i64>,
    /// Average fill price of the matching-engine order.
    #[serde(
        rename = "ap",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub average_price: Option<Decimal>,
    /// Executed quantity of the matching-engine order.
    #[serde(
        rename = "aq",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub executed_qty: Option<Decimal>,
    /// Matching-engine order type.
    #[serde(rename = "act")]
    pub actual_order_type: Option<Ustr>,
    /// Trigger price.
    #[serde(
        rename = "tp",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub trigger_price: Option<Decimal>,
    /// Order price.
    #[serde(
        rename = "p",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub price: Option<Decimal>,
    /// Self-trade prevention mode.
    #[serde(rename = "V")]
    pub stp_mode: Option<BinanceSelfTradePreventionMode>,
    /// Trigger price reference.
    #[serde(rename = "wt")]
    pub working_type: BinanceWorkingType,
    /// Price match mode.
    #[serde(rename = "pm")]
    pub price_match: Option<BinancePriceMatch>,
    /// Whether this order closes the entire position.
    #[serde(rename = "cp")]
    pub close_position: Option<bool>,
    /// Whether price protection is enabled.
    #[serde(rename = "pP")]
    pub price_protect: Option<bool>,
    /// Whether this is reduce-only.
    #[serde(rename = "R")]
    pub reduce_only: Option<bool>,
    /// Trigger time in milliseconds.
    #[serde(rename = "tt")]
    pub trigger_time: Option<u64>,
    /// Good-till-date order expiry in milliseconds.
    #[serde(rename = "gtd")]
    pub good_till_date: Option<u64>,
    /// Algo failure reason.
    #[serde(rename = "rm")]
    pub reject_reason: Option<String>,
    /// Whether a trailing order has activated.
    #[serde(rename = "ia")]
    pub activated: Option<bool>,
    /// Trailing-stop callback rate in percent.
    #[serde(
        rename = "cr",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub callback_rate: Option<Decimal>,
    /// Trailing-stop activation price.
    #[serde(
        rename = "AP",
        default,
        deserialize_with = "deserialize_optional_exact_decimal"
    )]
    pub activation_price: Option<Decimal>,
}

#[derive(Deserialize)]
#[serde(transparent)]
struct DecimalToken<'a>(#[serde(borrow)] Cow<'a, str>);

fn deserialize_exact_decimal<'de, D>(deserializer: D) -> Result<Decimal, D::Error>
where
    D: Deserializer<'de>,
{
    let DecimalToken(value) = DecimalToken::deserialize(deserializer)?;
    Decimal::from_str_exact(&value).map_err(de::Error::custom)
}

fn deserialize_optional_exact_decimal<'de, D>(deserializer: D) -> Result<Option<Decimal>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<DecimalToken<'_>>::deserialize(deserializer)?;
    value
        .filter(|value| !value.0.is_empty())
        .map(|value| Decimal::from_str_exact(&value.0).map_err(de::Error::custom))
        .transpose()
}

fn deserialize_child_order_id<'de, D>(deserializer: D) -> Result<Option<i64>, D::Error>
where
    D: Deserializer<'de>,
{
    Option::<String>::deserialize(deserializer)?
        .filter(|value| !value.is_empty())
        .map(|value| {
            value
                .parse()
                .map_err(|_| de::Error::custom("Invalid PAPI child order ID"))
        })
        .transpose()
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    const FIXTURES: &str = include_str!("../../../test_data/papi/user_data_json/events.json");

    fn fixture(name: &str) -> BinancePapiEvent {
        let mut fixtures: serde_json::Value = serde_json::from_str(FIXTURES).unwrap();
        serde_json::from_value(fixtures[name].take()).unwrap()
    }

    #[rstest]
    #[case(
        "account_um",
        BinancePapiEventRoute::AccountAndExecution(BinanceProductType::UsdM),
        1
    )]
    #[case(
        "account_cm_funding",
        BinancePapiEventRoute::AccountAndExecution(BinanceProductType::CoinM),
        2
    )]
    #[case(
        "order_um",
        BinancePapiEventRoute::Execution(BinanceProductType::UsdM),
        3
    )]
    #[case(
        "order_cm",
        BinancePapiEventRoute::Execution(BinanceProductType::CoinM),
        4
    )]
    #[case(
        "config",
        BinancePapiEventRoute::AccountAndExecution(BinanceProductType::CoinM),
        5
    )]
    #[case(
        "conditional_cm",
        BinancePapiEventRoute::Execution(BinanceProductType::CoinM),
        6
    )]
    #[case(
        "conditional_um",
        BinancePapiEventRoute::Execution(BinanceProductType::UsdM),
        7
    )]
    #[case("balance", BinancePapiEventRoute::Account, 8)]
    #[case(
        "margin_order",
        BinancePapiEventRoute::Execution(BinanceProductType::Margin),
        9
    )]
    #[case(
        "margin_stp",
        BinancePapiEventRoute::Execution(BinanceProductType::Margin),
        10
    )]
    #[case("margin_account", BinancePapiEventRoute::Account, 11)]
    #[case("liability", BinancePapiEventRoute::Account, 12)]
    #[case("loss_usd", BinancePapiEventRoute::Account, 13)]
    #[case("loss_legacy", BinancePapiEventRoute::Account, 14)]
    #[case("risk", BinancePapiEventRoute::AccountAndExecutions, 15)]
    #[case(
        "algo_cm",
        BinancePapiEventRoute::Execution(BinanceProductType::CoinM),
        16
    )]
    #[case(
        "algo_um",
        BinancePapiEventRoute::Execution(BinanceProductType::UsdM),
        17
    )]
    #[case("expired", BinancePapiEventRoute::Session, 18)]
    fn test_event_route_and_time(
        #[case] name: &str,
        #[case] route: BinancePapiEventRoute,
        #[case] offset: u64,
    ) {
        let event = fixture(name);

        assert_eq!(event.route(), route);
        assert_eq!(event.event_time(), 1_800_000_000_000 + offset);
    }

    #[rstest]
    #[case("order_um", BinanceProductType::UsdM, "ETHUSDC", "autoclose-exposure")]
    #[case("order_cm", BinanceProductType::CoinM, "ETHUSD_PERP", "adl_autoclose")]
    fn test_futures_fill_and_legacy_parent_identity(
        #[case] name: &str,
        #[case] product: BinanceProductType,
        #[case] symbol: &str,
        #[case] client_id: &str,
    ) {
        let event = fixture(name);

        let BinancePapiEvent::FuturesOrder(order) = &event else {
            panic!("expected futures order");
        };

        let symbol = Ustr::from(symbol);

        let order_key = BinancePapiOrderKey {
            product,
            symbol,
            kind: BinancePapiOrderKind::Order,
            id: 531,
        };

        let parent_key = BinancePapiOrderKey {
            kind: BinancePapiOrderKind::Conditional,
            ..order_key
        };

        let trade_key = BinancePapiTradeKey {
            product,
            symbol,
            order_id: 531,
            id: 0,
        };

        assert_eq!(event.order_key(), Some(order_key));
        assert_eq!(event.related_order_key(), Some(parent_key));
        assert_eq!(event.trade_key(), Some(trade_key));
        assert_eq!(order.order.client_order_id, client_id);
        assert_eq!(
            order.order.average_price,
            Decimal::from_str_exact("12.11999999999999").unwrap()
        );
        assert_eq!(
            order.order.commission,
            Some(Decimal::from_str_exact("0.01012345678901234").unwrap())
        );
        assert_eq!(order.order.last_filled_qty, Decimal::new(1001, 3));
        assert_eq!(order.order.stop_price, None);
        assert_eq!(order.order.good_till_date, Some(0));
        assert_eq!(order.order.trade_time, 1_800_000_000_000);
    }

    #[rstest]
    fn test_conditional_and_algo_child_use_order_namespace() {
        for (name, kind) in [
            ("conditional_cm", BinancePapiOrderKind::Conditional),
            ("algo_cm", BinancePapiOrderKind::Algo),
        ] {
            let event = fixture(name);

            let order_key = BinancePapiOrderKey {
                product: BinanceProductType::CoinM,
                symbol: Ustr::from("ETHUSD_PERP"),
                kind,
                id: 531,
            };

            let child_key = BinancePapiOrderKey {
                kind: BinancePapiOrderKind::Order,
                ..order_key
            };

            assert_eq!(event.order_key(), Some(order_key));
            assert_eq!(event.related_order_key(), Some(child_key));
            assert_eq!(event.trade_key(), None);
        }

        let event = fixture("algo_um");

        let BinancePapiEvent::AlgoOrder(algo) = &event else {
            panic!("expected algo event");
        };

        assert_eq!(algo.order.activated, Some(true));
        assert_eq!(algo.order.callback_rate, Some(Decimal::new(329, 2)));
        assert_eq!(event.related_order_key(), None);
    }

    #[rstest]
    #[case("order_um", "o", "si", serde_json::json!(0))]
    #[case("conditional_cm", "so", "i", serde_json::json!(0))]
    #[case("algo_cm", "ao", "ai", serde_json::json!("0"))]
    fn test_futures_zero_link_id_is_not_an_order(
        #[case] name: &str,
        #[case] payload: &str,
        #[case] field: &str,
        #[case] value: serde_json::Value,
    ) {
        let mut fixtures: serde_json::Value = serde_json::from_str(FIXTURES).unwrap();
        fixtures[name][payload][field] = value;
        let event: BinancePapiEvent = serde_json::from_value(fixtures[name].take()).unwrap();

        assert_eq!(event.related_order_key(), None);
    }

    #[rstest]
    #[case("0", "NEW", 0, None)]
    #[case("1.001", "PARTIALLY_FILLED", 0, None)]
    #[case(
        "1.001",
        "PARTIALLY_FILLED",
        901,
        Some(BinancePapiTradeKey {
            product: BinanceProductType::UsdM,
            symbol: Ustr::from("ETHUSDC"),
            order_id: 531,
            id: 901,
        })
    )]
    fn test_calculated_liquidation_keeps_only_executed_fill_ids(
        #[case] last_qty: &str,
        #[case] status: &str,
        #[case] trade_id: i64,
        #[case] trade_key: Option<BinancePapiTradeKey>,
    ) {
        let mut fixtures: serde_json::Value = serde_json::from_str(FIXTURES).unwrap();
        let order = &mut fixtures["order_um"]["o"];
        order["x"] = serde_json::json!("CALCULATED");
        order["X"] = serde_json::json!(status);
        order["l"] = serde_json::json!(last_qty);
        order["z"] = serde_json::json!(last_qty);
        order["t"] = serde_json::json!(trade_id);
        let event: BinancePapiEvent = serde_json::from_value(fixtures["order_um"].take()).unwrap();

        assert_eq!(event.trade_key(), trade_key);
    }

    #[rstest]
    fn test_futures_account_updates_keep_partial_rows_and_explicit_zero() {
        let BinancePapiEvent::FuturesAccount(um) = fixture("account_um") else {
            panic!("expected futures account event");
        };

        let BinancePapiEvent::FuturesAccount(cm) = fixture("account_cm_funding") else {
            panic!("expected futures account event");
        };

        let balances = um.account.balances.unwrap();
        let positions = um.account.positions.unwrap();
        let funding_balances = cm.account.balances.unwrap();

        assert_eq!(um.context.transaction_time, 1_800_000_000_000);
        assert_eq!(um.account.reason, AccountUpdateReason::Order);
        assert_eq!(positions.len(), 1);
        assert_eq!(positions[0].symbol, Ustr::from("ETHUSDC"));
        assert_eq!(positions[0].position_side, BinancePositionSide::Short);
        assert_eq!(positions[0].position_amount, Decimal::new(-125_001, 5));
        assert_eq!(positions[0].entry_price, Decimal::new(3_123_125, 3));
        assert_eq!(positions[0].break_even_price, Some(Decimal::ZERO));
        assert_eq!(positions[0].accumulated_realized, Decimal::new(-43019, 3));
        assert_eq!(positions[0].unrealized_pnl, Decimal::new(5112, 3));
        assert_eq!(balances[0].balance_change, Some(Decimal::ZERO));
        assert_eq!(cm.account_alias, Some(Ustr::from("cm-account")));
        assert_eq!(
            cm.account.funding_fee_symbol,
            Some(Ustr::from("ETHUSD_PERP"))
        );
        assert!(cm.account.positions.is_none());
        assert_eq!(funding_balances[0].balance_change, None);
    }

    #[rstest]
    fn test_margin_fill_keeps_list_identity_and_exact_amounts() {
        let event = fixture("margin_order");

        let BinancePapiEvent::MarginOrder(order) = &event else {
            panic!("expected Margin order");
        };

        let trade_key = BinancePapiTradeKey {
            product: BinanceProductType::Margin,
            symbol: Ustr::from("ETHUSDC"),
            order_id: 531,
            id: 0,
        };

        let order_key = BinancePapiOrderKey {
            product: BinanceProductType::Margin,
            symbol: Ustr::from("ETHUSDC"),
            kind: BinancePapiOrderKind::Order,
            id: 531,
        };

        let list_key = BinancePapiOrderKey {
            kind: BinancePapiOrderKind::List,
            ..order_key
        };

        assert_eq!(event.order_key(), Some(order_key));
        assert_eq!(event.related_order_key(), Some(list_key));
        assert_eq!(event.trade_key(), Some(trade_key));
        assert_eq!(order.commission_asset, Some(Ustr::from("USDC")));
        assert_eq!(order.commission, Some(Decimal::new(98_765_432_111, 13)));
        assert_eq!(order.last_filled_qty, Decimal::new(215, 2));
        assert_eq!(order.last_filled_price, Decimal::new(1310, 2));
        assert_eq!(order.last_quote_qty, Decimal::new(28165, 3));
        assert_eq!(order.quote_order_qty, Some(Decimal::ZERO));
        assert_eq!(order.iceberg_qty, None);
        assert_eq!(order.update_id, 6002);
    }

    #[rstest]
    fn test_margin_preserves_signed_working_time_and_zero_list_id() {
        let mut fixtures: serde_json::Value = serde_json::from_str(FIXTURES).unwrap();
        let order = &mut fixtures["margin_order"];
        order["W"] = serde_json::json!(-1);
        order["g"] = serde_json::json!(0);
        let event: BinancePapiEvent = serde_json::from_value(order.take()).unwrap();

        let BinancePapiEvent::MarginOrder(order) = &event else {
            panic!("expected Margin order");
        };

        assert_eq!(order.working_time, Some(-1));
        assert_eq!(
            event.related_order_key(),
            Some(BinancePapiOrderKey {
                product: BinanceProductType::Margin,
                symbol: Ustr::from("ETHUSDC"),
                kind: BinancePapiOrderKind::List,
                id: 0,
            })
        );
    }

    #[rstest]
    fn test_margin_stp_is_order_evidence_without_a_fill() {
        let event = fixture("margin_stp");

        let BinancePapiEvent::MarginOrder(order) = &event else {
            panic!("expected Margin order");
        };

        assert_eq!(event.trade_key(), None);
        assert_eq!(event.related_order_key(), None);
        assert_eq!(
            order.execution_type,
            BinanceSpotExecutionType::TradePrevention
        );
        assert_eq!(order.prevented_match_id, Some(990));
        assert_eq!(order.trade_group_id, Some(71));
        assert_eq!(order.counter_order_id, Some(4301));
        assert_eq!(order.counter_symbol, Some(Ustr::from("ETHUSDC")));
        assert_eq!(order.prevented_qty, Some(Decimal::new(352, 2)));
        assert_eq!(order.last_prevented_qty, Some(Decimal::new(241, 2)));
        assert_eq!(order.prevented_execution_qty, Some(Decimal::new(1007, 3)));
        assert_eq!(
            order.prevented_execution_price,
            Some(Decimal::new(11199, 3))
        );
        assert_eq!(
            order.prevented_execution_quote_qty,
            Some(Decimal::new(11_277_393, 6))
        );
        assert_eq!(
            order.expiry_reason,
            Some(Ustr::from("SELF_TRADE_PREVENTION"))
        );
    }

    #[rstest]
    fn test_loss_scope_is_preserved() {
        let BinancePapiEvent::OpenOrderLoss(current) = fixture("loss_usd") else {
            panic!("expected loss event");
        };

        let BinancePapiEvent::OpenOrderLoss(legacy) = fixture("loss_legacy") else {
            panic!("expected legacy loss event");
        };

        let BinancePapiOrderLoss::AccountUsd(loss) = current.loss else {
            panic!("expected aggregate USD");
        };

        let BinancePapiOrderLoss::Assets(assets) = legacy.loss else {
            panic!("expected legacy asset losses");
        };

        assert_eq!(
            loss,
            Decimal::from_str_exact("-311.12234561111111").unwrap()
        );
        assert_eq!(assets.len(), 2);
        assert_eq!(assets[0].asset, Ustr::from("BTC"));
        assert_eq!(assets[0].loss, Decimal::ZERO);
        assert_eq!(assets[1].asset, Ustr::from("BNB"));
        assert_eq!(assets[1].loss, Decimal::new(-149, 8));
    }

    #[rstest]
    fn test_account_and_risk_fields() {
        let BinancePapiEvent::MarginBalance(balance) = fixture("balance") else {
            panic!("expected Margin balance");
        };

        let BinancePapiEvent::MarginAccount(account) = fixture("margin_account") else {
            panic!("expected Margin account");
        };

        let BinancePapiEvent::Liability(liability) = fixture("liability") else {
            panic!("expected liability");
        };

        let BinancePapiEvent::FuturesConfig(config) = fixture("config") else {
            panic!("expected Futures config");
        };

        let BinancePapiEvent::RiskLevel(risk) = fixture("risk") else {
            panic!("expected risk warning");
        };

        let leverage = config.leverage.unwrap();

        assert_eq!(balance.asset, Ustr::from("ETH"));
        assert_eq!(balance.delta, Decimal::new(-1143, 10));
        assert_eq!(balance.update_id, 6007);
        assert_eq!(balance.clear_time, 1_800_000_000_004);
        assert_eq!(account.last_update_time, 1_800_000_000_001);
        assert_eq!(account.update_id, 6007);
        assert_eq!(account.balances[0].asset, Ustr::from("USDC"));
        assert_eq!(account.balances[0].free, Decimal::ZERO);
        assert_eq!(
            account.balances[0].locked,
            Decimal::from_str_exact("10.000000000000012").unwrap()
        );
        assert_eq!(liability.asset, Ustr::from("USDC"));
        assert_eq!(liability.change_type, Ustr::from("REPAY"));
        assert_eq!(liability.transaction_id, 1_352_286_576_452_864_789);
        assert_eq!(liability.principal, Decimal::new(108_091, 5));
        assert_eq!(liability.interest, Decimal::new(2127, 6));
        assert_eq!(liability.total, Decimal::new(1_083_037, 6));
        assert_eq!(leverage.symbol, Ustr::from("ETHUSD_PERP"));
        assert_eq!(leverage.leverage, 17);
        assert_eq!(risk.level, BinancePapiRiskLevel::ReduceOnly);
        assert_eq!(risk.uni_mmr, Decimal::new(12_456_809, 7));
        assert_eq!(risk.account_equity, Decimal::new(24_501_234, 5));
        assert_eq!(risk.actual_equity, Decimal::new(30_002_378, 5));
        assert_eq!(risk.maintenance_margin, Decimal::new(19_668_822, 5));
    }

    #[rstest]
    #[case("riskLevelChange", "MARGIN_CALL", BinancePapiRiskLevel::MarginCall)]
    #[case("riskLevelChange", "REDUCE_ONLY", BinancePapiRiskLevel::ReduceOnly)]
    #[case(
        "RISK_LEVEL_CHANGE",
        "FORCE_LIQUIDATION",
        BinancePapiRiskLevel::ForceLiquidation
    )]
    fn test_risk_level_and_documented_event_names(
        #[case] kind: &str,
        #[case] level: &str,
        #[case] expected: BinancePapiRiskLevel,
    ) {
        let mut fixtures: serde_json::Value = serde_json::from_str(FIXTURES).unwrap();
        let mut event = fixtures["risk"].take();
        event["e"] = kind.into();
        event["s"] = level.into();
        let event = serde_json::from_value::<BinancePapiEvent>(event).unwrap();

        let BinancePapiEvent::RiskLevel(risk) = event else {
            panic!("expected risk warning");
        };

        assert_eq!(risk.level, expected);
    }

    #[rstest]
    #[case("account_um", "/a/B/0/wb")]
    #[case("margin_account", "/B/0/l")]
    #[case("order_um", "/o/n")]
    #[case("loss_usd", "/o")]
    fn test_unrepresentable_amounts_fail_before_apply(#[case] fixture: &str, #[case] field: &str) {
        let mut fixtures: serde_json::Value = serde_json::from_str(FIXTURES).unwrap();
        let mut event = fixtures[fixture].take();
        *event.pointer_mut(field).unwrap() = "0.123456789012345678901234567891".into();

        let error = serde_json::from_value::<BinancePapiEvent>(event).unwrap_err();

        assert_eq!(error.classify(), serde_json::error::Category::Data);
    }

    #[rstest]
    #[case("account_um", "fs", serde_json::json!("UNSUPPORTED"))]
    #[case("account_um", "fs", serde_json::Value::Null)]
    #[case("loss_usd", "o", serde_json::json!(0))]
    #[case("loss_usd", "O", serde_json::json!([]))]
    fn test_rejects_unknown_futures_units_and_ambiguous_loss(
        #[case] fixture_name: &str,
        #[case] field: &str,
        #[case] value: serde_json::Value,
    ) {
        let mut fixtures: serde_json::Value = serde_json::from_str(FIXTURES).unwrap();
        let mut event = fixtures[fixture_name].take();
        event[field] = value;

        assert!(serde_json::from_value::<BinancePapiEvent>(event).is_err());
    }
}
