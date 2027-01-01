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

//! Enumerations mapping OKX concepts onto idiomatic Nautilus variants.

use nautilus_model::enums::{
    AggressorSide, GreeksConvention, LiquiditySide, OptionKind, OrderSide, OrderStatus, OrderType,
    PositionSide, TriggerType,
};
use serde::{Deserialize, Serialize};
use strum::{AsRefStr, Display, EnumIter, EnumString};

use crate::common::consts::{OKX_ADVANCE_ALGO_ORDER_TYPES, OKX_CONDITIONAL_ORDER_TYPES};

/// Represents the type of book action.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "lowercase")]
pub enum OKXBookAction {
    /// Incremental update.
    Update,
    /// Full snapshot.
    Snapshot,
}

/// Represents the possible states of an order throughout its lifecycle.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
pub enum OKXCandleConfirm {
    /// K-line is incomplete.
    #[serde(rename = "0")]
    Partial,
    /// K-line is completed.
    #[serde(rename = "1")]
    Closed,
}

/// Represents the side of an order or trade (Buy/Sell).
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXSide {
    /// Buy side of a trade or order.
    Buy,
    /// Sell side of a trade or order.
    Sell,
}

impl From<OrderSide> for OKXSide {
    fn from(value: OrderSide) -> Self {
        match value {
            OrderSide::Buy => Self::Buy,
            OrderSide::Sell => Self::Sell,
        }
    }
}

impl From<OKXSide> for AggressorSide {
    fn from(value: OKXSide) -> Self {
        match value {
            OKXSide::Buy => Self::Buy,
            OKXSide::Sell => Self::Sell,
        }
    }
}

/// Represents the available order types on OKX.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXOrderType {
    /// Market order, executed immediately at current market price.
    Market,
    /// Limit order, executed only at specified price or better.
    Limit,
    /// Retail Price Improvement order.
    #[serde(alias = "elp")]
    Rpi,
    PostOnly,        // limit only, requires "px" to be provided
    Fok,             // Market order if "px" is not provided, otherwise limit order
    Ioc,             // Market order if "px" is not provided, otherwise limit order
    OptimalLimitIoc, // Market order with immediate-or-cancel order
    Mmp,             // Market Maker Protection (only applicable to Option in Portfolio Margin mode)
    MmpAndPostOnly, // Market Maker Protection and Post-only order(only applicable to Option in Portfolio Margin mode)
    OpFok,          // Simple options FOK reported by OKX
    Trigger,        // Conditional/algo order (stop orders, etc.)
    /// Forward-compatible fallback for order types OKX adds later.
    #[serde(other)]
    Other,
}

/// Represents the possible states of an order throughout its lifecycle.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXOrderStatus {
    Canceled,
    Live,
    PartiallyFilled,
    Filled,
    MmpCanceled,
    /// Forward-compatible fallback for order states OKX adds later.
    #[serde(other)]
    Unknown,
}

impl TryFrom<OrderStatus> for OKXOrderStatus {
    type Error = OrderStatus;

    /// Converts a Nautilus [`OrderStatus`] into the matching [`OKXOrderStatus`].
    ///
    /// Returns the original [`OrderStatus`] in the error case for any variant
    /// that has no representable OKX equivalent (e.g. `Submitted`, `PendingNew`,
    /// `Triggered`, `PendingCancel`, `Expired`, `Rejected`).
    fn try_from(value: OrderStatus) -> Result<Self, Self::Error> {
        match value {
            OrderStatus::Canceled => Ok(Self::Canceled),
            OrderStatus::Accepted => Ok(Self::Live),
            OrderStatus::PartiallyFilled => Ok(Self::PartiallyFilled),
            OrderStatus::Filled => Ok(Self::Filled),
            other => Err(other),
        }
    }
}

/// Represents the type of execution that generated a trade.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
pub enum OKXExecType {
    #[serde(rename = "")]
    #[default]
    None,
    #[serde(rename = "T")]
    Taker,
    #[serde(rename = "M")]
    Maker,
}

impl From<LiquiditySide> for OKXExecType {
    fn from(value: LiquiditySide) -> Self {
        match value {
            LiquiditySide::NoLiquiditySide => Self::None,
            LiquiditySide::Taker => Self::Taker,
            LiquiditySide::Maker => Self::Maker,
        }
    }
}

/// Represents instrument types on OKX.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "UPPERCASE")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXInstrumentType {
    #[default]
    /// Any product type.
    Any,
    /// Spot products.
    Spot,
    /// Margin products.
    Margin,
    /// Swap products.
    Swap,
    /// Futures products.
    Futures,
    /// Option products.
    Option,
    /// Event contract products.
    Events,
}

/// Represents an OKX instrument category code (the `instCategory` field).
///
/// OKX also returns a deprecated `category` field that is effectively always
/// `"1"`; `instCategory` is the meaningful value that drives asset-class
/// mapping. Unknown or future codes fall back to
/// [`OKXInstrumentCategory::Unknown`] rather than failing to parse.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
pub enum OKXInstrumentCategory {
    /// Cryptocurrency (`"1"`).
    #[serde(rename = "1")]
    #[strum(serialize = "1")]
    Crypto,
    /// Equity-linked (`"3"`).
    #[serde(rename = "3")]
    #[strum(serialize = "3")]
    Equity,
    /// Commodity-linked (`"4"`).
    #[serde(rename = "4")]
    #[strum(serialize = "4")]
    Commodity,
    /// FX-linked (`"5"`).
    #[serde(rename = "5")]
    #[strum(serialize = "5")]
    Fx,
    /// Debt-linked (`"6"`).
    #[serde(rename = "6")]
    #[strum(serialize = "6")]
    Debt,
    /// Unknown or future category code.
    #[default]
    #[serde(other)]
    #[strum(serialize = "")]
    Unknown,
}

/// Represents an instrument status on OKX.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXInstrumentStatus {
    Live,
    Suspend,
    Preopen,
    Test,
    PostOnly,
    Rebase,
    Settling,
    Expired,
    /// Unknown or future status.
    #[serde(other)]
    Unknown,
}

/// Represents a spread type on OKX.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXSpreadType {
    Linear,
    Inverse,
    Hybrid,
    /// Unknown or future spread type.
    #[serde(other)]
    Unknown,
}

/// Represents a spread status on OKX.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXSpreadState {
    Live,
    Suspend,
    Expired,
    /// Unknown or future status.
    #[serde(other)]
    Unknown,
}

/// Represents the settlement state of a spread trade on OKX.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OKXSpreadTradeState {
    Filled,
    Rejected,
    /// Unknown or future state.
    #[default]
    #[serde(other)]
    Unknown,
}

/// Represents an instrument contract type on OKX.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXContractType {
    #[serde(rename = "")]
    #[default]
    None,
    Linear,
    Inverse,
}

/// Represents an option type on OKX.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
pub enum OKXOptionType {
    #[serde(rename = "")]
    None,
    #[serde(rename = "C")]
    Call,
    #[serde(rename = "P")]
    Put,
}

impl TryFrom<OKXOptionType> for OptionKind {
    type Error = OKXOptionType;

    /// Converts an OKX option type into the matching Nautilus [`OptionKind`].
    ///
    /// Returns the source variant in the error case for [`OKXOptionType::None`]
    /// (sent by OKX as an empty `optType` for non-option instruments and the
    /// occasional malformed payload). Callers should skip such instruments
    /// rather than treating the unknown variant as a default option kind.
    fn try_from(option_type: OKXOptionType) -> Result<Self, Self::Error> {
        match option_type {
            OKXOptionType::Call => Ok(Self::Call),
            OKXOptionType::Put => Ok(Self::Put),
            other => Err(other),
        }
    }
}

/// Represents the convention used for option greeks on OKX.
///
/// OKX publishes two parallel greek sets on `opt-summary` and related endpoints:
/// Black-Scholes greeks denominated in USD, and price-adjusted greeks denominated
/// in the underlying/coin units.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "UPPERCASE")]
#[strum(serialize_all = "UPPERCASE", ascii_case_insensitive)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXGreeksType {
    /// Black-Scholes greeks in USD.
    #[default]
    Bs = 0,
    /// Price-adjusted greeks in the underlying/coin units.
    Pa = 1,
}

impl From<u8> for OKXGreeksType {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Bs,
            1 => Self::Pa,
            _ => {
                log::warn!("Invalid OKXGreeksType {value}, defaulting to Bs");
                Self::Bs
            }
        }
    }
}

impl From<GreeksConvention> for OKXGreeksType {
    fn from(convention: GreeksConvention) -> Self {
        match convention {
            GreeksConvention::BlackScholes => Self::Bs,
            GreeksConvention::PriceAdjusted => Self::Pa,
        }
    }
}

impl From<OKXGreeksType> for GreeksConvention {
    fn from(greeks_type: OKXGreeksType) -> Self {
        match greeks_type {
            OKXGreeksType::Bs => Self::BlackScholes,
            OKXGreeksType::Pa => Self::PriceAdjusted,
        }
    }
}

/// Represents the trading mode for OKX orders.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[strum(ascii_case_insensitive)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXTradeMode {
    #[default]
    Cash,
    Isolated,
    Cross,
    #[strum(serialize = "spot_isolated")]
    SpotIsolated,
}

/// Represents the margin mode for OKX accounts.
///
/// # Reference
///
/// - <https://www.okx.com/en-au/help/iv-isolated-margin-mode>
/// - <https://www.okx.com/en-au/help/iii-single-currency-margin-cross-margin-trading>
/// - <https://www.okx.com/en-au/help/iv-multi-currency-margin-mode-cross-margin-trading>
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXMarginMode {
    #[serde(rename = "")]
    #[default]
    None,
    Isolated,
    Cross,
}

/// Represents the position mode for OKX accounts.
///
/// # References
///
/// <https://www.okx.com/docs-v5/en/#trading-account-rest-api-set-position-mode>
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXPositionMode {
    #[default]
    #[serde(rename = "net_mode")]
    NetMode,
    #[serde(rename = "long_short_mode")]
    LongShortMode,
}

/// Represents the account mode reported by OKX account configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OKXAccountLevel {
    /// Spot mode.
    #[serde(rename = "1")]
    Spot,
    /// Futures mode.
    #[serde(rename = "2")]
    Futures,
    /// Multi-currency margin mode.
    #[serde(rename = "3")]
    MultiCurrencyMargin,
    /// Portfolio margin mode.
    #[serde(rename = "4")]
    PortfolioMargin,
}

/// Represents the fee-charging currency configured for an OKX account.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum OKXFeeType {
    /// Fees are charged in the currency received from the trade.
    #[serde(rename = "0")]
    ReceivedCurrency,
    /// Fees are always charged in the trading pair's quote currency.
    #[serde(rename = "1")]
    QuoteCurrency,
}

/// Represents a permission of the requesting OKX API key or access token.
#[derive(Clone, Copy, Debug, PartialEq, Eq, AsRefStr, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum OKXApiKeyPermission {
    /// Read permission.
    ReadOnly,
    /// Trading permission.
    Trade,
    /// Withdrawal permission.
    Withdraw,
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXPositionSide {
    #[serde(rename = "")]
    None,
    Net,
    Long,
    Short,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXSelfTradePreventionMode {
    #[default]
    #[serde(rename = "")]
    None,
    CancelMaker,
    CancelTaker,
    CancelBoth,
}

#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case", ascii_case_insensitive)]
pub enum OKXTriggerType {
    #[default]
    #[serde(rename = "")]
    None,
    Last,
    Index,
    Mark,
}

impl From<TriggerType> for OKXTriggerType {
    fn from(value: TriggerType) -> Self {
        match value {
            TriggerType::LastPrice => Self::Last,
            TriggerType::MarkPrice => Self::Mark,
            TriggerType::IndexPrice => Self::Index,
            _ => Self::Last,
        }
    }
}

/// Represents the target currency for order quantity.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum OKXTargetCurrency {
    /// Base currency.
    BaseCcy,
    /// Quote currency.
    QuoteCcy,
}

/// Represents an OKX order book channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OKXBookChannel {
    /// Standard depth-first book channel (`books`).
    Book,
    /// Low-latency 400-depth channel (`books-l2-tbt`).
    BookL2Tbt,
    /// Low-latency 50-depth channel (`books50-l2-tbt`).
    Books50L2Tbt,
    /// Retail Price Improvement 400-depth channel (`books-rpi`).
    BooksRpi,
    /// Spread 5-depth snapshot channel (`sprd-books5`).
    SprdBooks5,
}

/// Represents an account's RPI permission for an instrument.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
pub enum OKXRpiPermission {
    /// RPI is not enabled for the instrument.
    #[serde(rename = "0")]
    Disabled,
    /// RPI is enabled, but the account cannot place RPI orders.
    #[serde(rename = "1")]
    Enabled,
    /// RPI is enabled and the account can place RPI orders.
    #[serde(rename = "2")]
    Permitted,
}

/// Represents OKX VIP level tiers for trading fee structure and API limits.
///
/// VIP levels determine:
/// - Trading fee discounts.
/// - API rate limits.
/// - Access to advanced order book channels (L2/L3 depth).
///
/// VIP4 and above get access to:
/// - "books-l2-tbt" channel (400 depth, 10ms updates).
/// - "books50-l2-tbt" channel (50 depth, 10ms updates).
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXVipLevel {
    /// VIP level 0 (default tier).
    #[serde(rename = "0")]
    #[strum(serialize = "0")]
    Vip0 = 0,
    /// VIP level 1.
    #[serde(rename = "1")]
    #[strum(serialize = "1")]
    Vip1 = 1,
    /// VIP level 2.
    #[serde(rename = "2")]
    #[strum(serialize = "2")]
    Vip2 = 2,
    /// VIP level 3.
    #[serde(rename = "3")]
    #[strum(serialize = "3")]
    Vip3 = 3,
    /// VIP level 4 (can access books-l2-tbt and books50-l2-tbt channels).
    #[serde(rename = "4")]
    #[strum(serialize = "4")]
    Vip4 = 4,
    /// VIP level 5.
    #[serde(rename = "5")]
    #[strum(serialize = "5")]
    Vip5 = 5,
    /// VIP level 6.
    #[serde(rename = "6")]
    #[strum(serialize = "6")]
    Vip6 = 6,
    /// VIP level 7.
    #[serde(rename = "7")]
    #[strum(serialize = "7")]
    Vip7 = 7,
    /// VIP level 8.
    #[serde(rename = "8")]
    #[strum(serialize = "8")]
    Vip8 = 8,
    /// VIP level 9 (highest tier).
    #[serde(rename = "9")]
    #[strum(serialize = "9")]
    Vip9 = 9,
}

impl From<u8> for OKXVipLevel {
    fn from(value: u8) -> Self {
        match value {
            0 => Self::Vip0,
            1 => Self::Vip1,
            2 => Self::Vip2,
            3 => Self::Vip3,
            4 => Self::Vip4,
            5 => Self::Vip5,
            6 => Self::Vip6,
            7 => Self::Vip7,
            8 => Self::Vip8,
            9 => Self::Vip9,
            _ => {
                log::warn!("Invalid VIP level {value}, defaulting to Vip0");
                Self::Vip0
            }
        }
    }
}

impl From<OKXSide> for OrderSide {
    fn from(side: OKXSide) -> Self {
        match side {
            OKXSide::Buy => Self::Buy,
            OKXSide::Sell => Self::Sell,
        }
    }
}

impl From<OKXExecType> for LiquiditySide {
    fn from(exec: OKXExecType) -> Self {
        match exec {
            OKXExecType::Maker => Self::Maker,
            OKXExecType::Taker => Self::Taker,
            OKXExecType::None => Self::NoLiquiditySide,
        }
    }
}

impl From<OKXPositionSide> for PositionSide {
    fn from(side: OKXPositionSide) -> Self {
        match side {
            OKXPositionSide::Long => Self::Long,
            OKXPositionSide::Short => Self::Short,
            _ => Self::Flat,
        }
    }
}

impl TryFrom<OKXOrderStatus> for OrderStatus {
    type Error = OKXOrderStatus;

    /// Converts an OKX order status into the matching Nautilus [`OrderStatus`].
    ///
    /// Returns the source variant in the error case for [`OKXOrderStatus::Unknown`],
    /// which carries any order state OKX adds after this mapping was written.
    fn try_from(value: OKXOrderStatus) -> Result<Self, Self::Error> {
        match value {
            OKXOrderStatus::Live => Ok(Self::Accepted),
            OKXOrderStatus::PartiallyFilled => Ok(Self::PartiallyFilled),
            OKXOrderStatus::Filled => Ok(Self::Filled),
            OKXOrderStatus::Canceled | OKXOrderStatus::MmpCanceled => Ok(Self::Canceled),
            OKXOrderStatus::Unknown => Err(value),
        }
    }
}

impl TryFrom<OKXAlgoOrderStatus> for OrderStatus {
    type Error = OKXAlgoOrderStatus;

    /// Converts an OKX algo order status into the matching Nautilus [`OrderStatus`].
    ///
    /// Returns the source variant in the error case for [`OKXAlgoOrderStatus::Unknown`],
    /// which carries any algo order state OKX adds after this mapping was written.
    fn try_from(value: OKXAlgoOrderStatus) -> Result<Self, Self::Error> {
        match value {
            OKXAlgoOrderStatus::Live | OKXAlgoOrderStatus::Pause => Ok(Self::Accepted),
            OKXAlgoOrderStatus::Effective
            | OKXAlgoOrderStatus::OrderPlaced
            | OKXAlgoOrderStatus::PartiallyEffective => Ok(Self::Triggered),
            OKXAlgoOrderStatus::Filled => Ok(Self::Filled),
            OKXAlgoOrderStatus::Canceled => Ok(Self::Canceled),
            OKXAlgoOrderStatus::OrderFailed | OKXAlgoOrderStatus::PartiallyFailed => {
                Ok(Self::Rejected)
            }
            OKXAlgoOrderStatus::Unknown => Err(value),
        }
    }
}

impl TryFrom<OKXOrderType> for OrderType {
    type Error = OKXOrderType;

    /// Converts an OKX order type into the matching Nautilus [`OrderType`].
    ///
    /// Returns the source variant in the error case for [`OKXOrderType::Other`],
    /// which carries any order type OKX adds after this mapping was written.
    fn try_from(value: OKXOrderType) -> Result<Self, Self::Error> {
        match value {
            OKXOrderType::Market => Ok(Self::Market),
            OKXOrderType::Limit
            | OKXOrderType::Rpi
            | OKXOrderType::PostOnly
            | OKXOrderType::OptimalLimitIoc
            | OKXOrderType::Mmp
            | OKXOrderType::MmpAndPostOnly
            | OKXOrderType::Fok
            | OKXOrderType::OpFok
            | OKXOrderType::Ioc => Ok(Self::Limit),
            OKXOrderType::Trigger => Ok(Self::StopMarket),
            OKXOrderType::Other => Err(value),
        }
    }
}

impl From<OrderType> for OKXOrderType {
    fn from(value: OrderType) -> Self {
        match value {
            OrderType::Market => Self::Market,
            OrderType::Limit => Self::Limit,
            OrderType::MarketToLimit => Self::Ioc,
            // Conditional orders will be handled separately via algo orders
            OrderType::StopMarket
            | OrderType::StopLimit
            | OrderType::MarketIfTouched
            | OrderType::LimitIfTouched
            | OrderType::TrailingStopMarket => {
                panic!("Conditional order types must use OKXAlgoOrderType")
            }
            _ => panic!("Invalid `OrderType` cannot be represented on OKX: {value:?}"),
        }
    }
}

impl From<PositionSide> for OKXPositionSide {
    fn from(value: PositionSide) -> Self {
        match value {
            PositionSide::Long => Self::Long,
            PositionSide::Short => Self::Short,
            PositionSide::Flat => Self::None,
        }
    }
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXAlgoOrderType {
    Conditional,
    Oco,
    Trigger,
    MoveOrderStop,
    Iceberg,
    SmartIceberg,
    Twap,
    Chase,
    /// Forward-compatible fallback for algo order types OKX adds later.
    #[serde(other)]
    Other,
}

/// Execution type selected by an OKX trigger order.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OKXAdvanceOrderType {
    Fok,
    Ioc,
    Chase,
    /// An unrecognized execution type, preserved as received from OKX.
    #[serde(untagged)]
    Other(String),
}

/// Unit for a chase order's distance from the best bid or ask.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OKXChaseType {
    /// Absolute price distance.
    Distance,
    /// Fractional distance, where `0.1` represents 10%.
    Ratio,
}

/// Returns whether an order type requires algo order handling.
pub fn is_conditional_order(order_type: OrderType) -> bool {
    OKX_CONDITIONAL_ORDER_TYPES.contains(&order_type)
}

/// Returns whether an order type requires the advance algo cancel endpoint.
pub fn is_advance_algo_order(order_type: OrderType) -> bool {
    OKX_ADVANCE_ALGO_ORDER_TYPES.contains(&order_type)
}

/// Converts Nautilus conditional order types to OKX algo order type.
///
/// # Errors
///
/// Returns an error if the provided `order_type` is not a conditional order type.
pub fn conditional_order_to_algo_type(order_type: OrderType) -> anyhow::Result<OKXAlgoOrderType> {
    match order_type {
        OrderType::StopMarket
        | OrderType::StopLimit
        | OrderType::MarketIfTouched
        | OrderType::LimitIfTouched => Ok(OKXAlgoOrderType::Trigger),
        OrderType::TrailingStopMarket => Ok(OKXAlgoOrderType::MoveOrderStop),
        _ => anyhow::bail!("Not a conditional order type: {order_type:?}"),
    }
}

/// Represents the state of an algo (trigger/OCO/conditional) order on OKX.
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXAlgoOrderStatus {
    Live,
    Pause,
    Effective,
    OrderPlaced,
    PartiallyEffective,
    Canceled,
    Filled,
    OrderFailed,
    PartiallyFailed,
    /// Forward-compatible fallback for algo order states OKX adds later.
    #[serde(other)]
    Unknown,
}

/// Represents the category of an order on OKX.
///
/// The category field indicates whether an order is a normal trade, liquidation,
/// auto-deleveraging (ADL) event, or algorithmic order type. This is critical for
/// risk management and proper handling of exchange-generated orders.
///
/// # References
///
/// <https://www.okx.com/docs-v5/en/#order-book-trading-ws-order-channel>
#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXOrderCategory {
    /// Normal trading order.
    Normal,
    /// Full liquidation order (position completely closed by exchange).
    FullLiquidation,
    /// Partial liquidation order (position partially closed by exchange).
    PartialLiquidation,
    /// Auto-deleveraging order (position closed to offset counterparty liquidation).
    Adl,
    /// Time-Weighted Average Price algorithmic order.
    Twap,
    /// Iceberg algorithmic order (hidden quantity).
    Iceberg,
    /// One-Cancels-the-Other algorithmic order.
    Oco,
    /// Conditional/trigger order.
    Conditional,
    /// Move order stop algorithmic order.
    MoveOrderStop,
    /// Delivery and exercise (for futures/options settlement).
    Ddh,
    /// Event contract settlement fill.
    Delivery,
    /// System-triggered asset conversion.
    AutoConversion,
    /// Unknown or future category (graceful fallback).
    #[serde(other)]
    Other,
}

#[derive(
    Clone,
    Copy,
    Debug,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
pub enum OKXBarSize {
    #[serde(rename = "1s")]
    Second1,
    #[serde(rename = "1m")]
    Minute1,
    #[serde(rename = "3m")]
    Minute3,
    #[serde(rename = "5m")]
    Minute5,
    #[serde(rename = "15m")]
    Minute15,
    #[serde(rename = "30m")]
    Minute30,
    #[serde(rename = "1H")]
    Hour1,
    #[serde(rename = "2H")]
    Hour2,
    #[serde(rename = "4H")]
    Hour4,
    #[serde(rename = "6H")]
    Hour6,
    #[serde(rename = "12H")]
    Hour12,
    #[serde(rename = "1D")]
    Day1,
    #[serde(rename = "2D")]
    Day2,
    #[serde(rename = "3D")]
    Day3,
    #[serde(rename = "5D")]
    Day5,
    #[serde(rename = "1W")]
    Week1,
    #[serde(rename = "1M")]
    Month1,
    #[serde(rename = "3M")]
    Month3,
}

/// Options price type for order pricing.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXPriceType {
    /// No price type specified.
    #[default]
    #[serde(rename = "")]
    None,
    /// Standard price.
    Px,
    /// Price in USD.
    #[serde(rename = "pxUsd")]
    Usd,
    /// Price in implied volatility.
    #[serde(rename = "pxVol")]
    Vol,
}

/// Funding rate settlement state.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXSettlementState {
    /// No settlement state.
    #[default]
    #[serde(rename = "")]
    None,
    /// Settlement in progress.
    Processing,
    /// Settlement completed.
    Settled,
}

/// Quick margin type for order margin management.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum OKXQuickMarginType {
    /// No quick margin type.
    #[default]
    #[serde(rename = "")]
    None,
    /// Manual margin management.
    Manual,
    /// Auto borrow margin.
    AutoBorrow,
    /// Auto repay margin.
    AutoRepay,
}

/// OKX API environment.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[strum(ascii_case_insensitive, serialize_all = "lowercase")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXEnvironment {
    /// Live trading environment.
    #[default]
    Live,
    /// Demo trading environment.
    Demo,
}

/// OKX API region.
///
/// Selects the regional endpoint set. OKX serves region-specific hosts and an
/// API key registered in one region is rejected by another region's endpoints
/// (returning `API key doesn't exist`).
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    Hash,
    AsRefStr,
    Display,
    EnumIter,
    EnumString,
    Serialize,
    Deserialize,
)]
#[serde(rename_all = "lowercase")]
#[strum(ascii_case_insensitive, serialize_all = "lowercase")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.okx")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        eq,
        eq_int,
        module = "nautilus_trader.adapters.okx",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum OKXRegion {
    /// Global endpoints (accounts registered on www.okx.com).
    #[default]
    Global,
    /// European Economic Area endpoints (accounts registered on my.okx.com).
    Eea,
    /// United States and Australia endpoints (accounts registered on app.okx.com).
    Us,
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use nautilus_model::enums::{GreeksConvention, OptionKind, OrderStatus, OrderType};
    use rstest::rstest;

    use super::{
        OKXAlgoOrderStatus, OKXAlgoOrderType, OKXGreeksType, OKXOptionType, OKXOrderCategory,
        OKXOrderStatus, OKXOrderType, OKXPriceType, OKXRpiPermission, OKXTriggerType,
    };

    #[rstest]
    fn test_okx_trigger_type_from_str_accepts_snake_case_values() {
        assert_eq!(
            OKXTriggerType::from_str("last").unwrap(),
            OKXTriggerType::Last
        );
        assert_eq!(
            OKXTriggerType::from_str("mark").unwrap(),
            OKXTriggerType::Mark
        );
        assert_eq!(
            OKXTriggerType::from_str("index").unwrap(),
            OKXTriggerType::Index
        );
    }

    #[rstest]
    #[case(OKXGreeksType::Bs, "\"BS\"")]
    #[case(OKXGreeksType::Pa, "\"PA\"")]
    fn test_greeks_type_serde_roundtrip(#[case] input: OKXGreeksType, #[case] expected: &str) {
        let json = serde_json::to_string(&input).unwrap();
        assert_eq!(json, expected);
        let parsed: OKXGreeksType = serde_json::from_str(expected).unwrap();
        assert_eq!(parsed, input);
    }

    #[rstest]
    fn test_greeks_type_default_is_bs() {
        assert_eq!(OKXGreeksType::default(), OKXGreeksType::Bs);
    }

    #[rstest]
    fn test_greeks_type_from_u8() {
        assert_eq!(OKXGreeksType::from(0_u8), OKXGreeksType::Bs);
        assert_eq!(OKXGreeksType::from(1_u8), OKXGreeksType::Pa);
        assert_eq!(OKXGreeksType::from(99_u8), OKXGreeksType::Bs);
    }

    #[rstest]
    #[case(GreeksConvention::BlackScholes, OKXGreeksType::Bs)]
    #[case(GreeksConvention::PriceAdjusted, OKXGreeksType::Pa)]
    fn test_greeks_type_convention_roundtrip(
        #[case] convention: GreeksConvention,
        #[case] expected: OKXGreeksType,
    ) {
        let mapped: OKXGreeksType = convention.into();
        assert_eq!(mapped, expected);
        let back: GreeksConvention = mapped.into();
        assert_eq!(back, convention);
    }

    #[rstest]
    fn test_op_fok_serializes_to_snake_case() {
        let json = serde_json::to_string(&OKXOrderType::OpFok).unwrap();
        assert_eq!(json, "\"op_fok\"");
    }

    #[rstest]
    fn test_op_fok_deserializes_from_snake_case() {
        let parsed: OKXOrderType = serde_json::from_str("\"op_fok\"").unwrap();
        assert_eq!(parsed, OKXOrderType::OpFok);
    }

    #[rstest]
    fn test_op_fok_converts_to_limit_order_type() {
        let order_type: OrderType = OKXOrderType::OpFok.try_into().unwrap();
        assert_eq!(order_type, OrderType::Limit);
    }

    #[rstest]
    fn test_rpi_order_type_serializes_current_name_and_reads_legacy_alias() {
        assert_eq!(
            serde_json::to_string(&OKXOrderType::Rpi).unwrap(),
            "\"rpi\""
        );
        assert_eq!(
            serde_json::from_str::<OKXOrderType>("\"elp\"").unwrap(),
            OKXOrderType::Rpi
        );
        assert_eq!(
            OrderType::try_from(OKXOrderType::Rpi).unwrap(),
            OrderType::Limit
        );
    }

    #[rstest]
    #[case("\"0\"", OKXRpiPermission::Disabled)]
    #[case("\"1\"", OKXRpiPermission::Enabled)]
    #[case("\"2\"", OKXRpiPermission::Permitted)]
    fn test_rpi_permission_deserializes_string_codes(
        #[case] json: &str,
        #[case] expected: OKXRpiPermission,
    ) {
        assert_eq!(
            serde_json::from_str::<OKXRpiPermission>(json).unwrap(),
            expected
        );
    }

    #[rstest]
    #[case::call(OKXOptionType::Call, Ok(OptionKind::Call))]
    #[case::put(OKXOptionType::Put, Ok(OptionKind::Put))]
    #[case::none(OKXOptionType::None, Err(OKXOptionType::None))]
    fn test_try_from_okx_option_type(
        #[case] input: OKXOptionType,
        #[case] expected: Result<OptionKind, OKXOptionType>,
    ) {
        let actual: Result<OptionKind, OKXOptionType> = input.try_into();
        assert_eq!(actual, expected);
    }

    #[rstest]
    #[case::canceled(OrderStatus::Canceled, Ok(OKXOrderStatus::Canceled))]
    #[case::accepted(OrderStatus::Accepted, Ok(OKXOrderStatus::Live))]
    #[case::partially_filled(OrderStatus::PartiallyFilled, Ok(OKXOrderStatus::PartiallyFilled))]
    #[case::filled(OrderStatus::Filled, Ok(OKXOrderStatus::Filled))]
    #[case::submitted(OrderStatus::Submitted, Err(OrderStatus::Submitted))]
    #[case::pending_update(OrderStatus::PendingUpdate, Err(OrderStatus::PendingUpdate))]
    #[case::pending_cancel(OrderStatus::PendingCancel, Err(OrderStatus::PendingCancel))]
    #[case::triggered(OrderStatus::Triggered, Err(OrderStatus::Triggered))]
    #[case::expired(OrderStatus::Expired, Err(OrderStatus::Expired))]
    #[case::rejected(OrderStatus::Rejected, Err(OrderStatus::Rejected))]
    fn test_try_from_order_status(
        #[case] input: OrderStatus,
        #[case] expected: Result<OKXOrderStatus, OrderStatus>,
    ) {
        let actual: Result<OKXOrderStatus, OrderStatus> = input.try_into();
        assert_eq!(actual, expected);
    }

    #[rstest]
    #[case::live(OKXOrderStatus::Live, Ok(OrderStatus::Accepted))]
    #[case::partially_filled(OKXOrderStatus::PartiallyFilled, Ok(OrderStatus::PartiallyFilled))]
    #[case::filled(OKXOrderStatus::Filled, Ok(OrderStatus::Filled))]
    #[case::canceled(OKXOrderStatus::Canceled, Ok(OrderStatus::Canceled))]
    #[case::mmp_canceled(OKXOrderStatus::MmpCanceled, Ok(OrderStatus::Canceled))]
    #[case::unknown(OKXOrderStatus::Unknown, Err(OKXOrderStatus::Unknown))]
    fn test_try_from_okx_order_status(
        #[case] input: OKXOrderStatus,
        #[case] expected: Result<OrderStatus, OKXOrderStatus>,
    ) {
        let actual: Result<OrderStatus, OKXOrderStatus> = input.try_into();
        assert_eq!(actual, expected);
    }

    #[rstest]
    #[case::live(OKXAlgoOrderStatus::Live, Ok(OrderStatus::Accepted))]
    #[case::pause(OKXAlgoOrderStatus::Pause, Ok(OrderStatus::Accepted))]
    #[case::effective(OKXAlgoOrderStatus::Effective, Ok(OrderStatus::Triggered))]
    #[case::order_placed(OKXAlgoOrderStatus::OrderPlaced, Ok(OrderStatus::Triggered))]
    #[case::partially_effective(OKXAlgoOrderStatus::PartiallyEffective, Ok(OrderStatus::Triggered))]
    #[case::filled(OKXAlgoOrderStatus::Filled, Ok(OrderStatus::Filled))]
    #[case::canceled(OKXAlgoOrderStatus::Canceled, Ok(OrderStatus::Canceled))]
    #[case::order_failed(OKXAlgoOrderStatus::OrderFailed, Ok(OrderStatus::Rejected))]
    #[case::partially_failed(OKXAlgoOrderStatus::PartiallyFailed, Ok(OrderStatus::Rejected))]
    #[case::unknown(OKXAlgoOrderStatus::Unknown, Err(OKXAlgoOrderStatus::Unknown))]
    fn test_try_from_okx_algo_order_status(
        #[case] input: OKXAlgoOrderStatus,
        #[case] expected: Result<OrderStatus, OKXAlgoOrderStatus>,
    ) {
        let actual: Result<OrderStatus, OKXAlgoOrderStatus> = input.try_into();
        assert_eq!(actual, expected);
    }

    #[rstest]
    fn test_okx_order_status_deserializes_unknown_state_as_unknown() {
        let parsed: OKXOrderStatus = serde_json::from_str("\"future_state\"").unwrap();
        assert_eq!(parsed, OKXOrderStatus::Unknown);

        let parsed: OKXOrderStatus = serde_json::from_str("\"mmp_canceled\"").unwrap();
        assert_eq!(parsed, OKXOrderStatus::MmpCanceled);
    }

    #[rstest]
    fn test_okx_algo_order_status_deserializes_unknown_state_as_unknown() {
        let parsed: OKXAlgoOrderStatus = serde_json::from_str("\"future_state\"").unwrap();
        assert_eq!(parsed, OKXAlgoOrderStatus::Unknown);
    }

    #[rstest]
    fn test_okx_order_type_deserializes_unknown_type_as_other() {
        let parsed: OKXOrderType = serde_json::from_str("\"future_ord_type\"").unwrap();
        assert_eq!(parsed, OKXOrderType::Other);
    }

    #[rstest]
    fn test_okx_algo_order_type_deserializes_chase_and_unknown() {
        let parsed: OKXAlgoOrderType = serde_json::from_str("\"chase\"").unwrap();
        assert_eq!(parsed, OKXAlgoOrderType::Chase);

        let parsed: OKXAlgoOrderType = serde_json::from_str("\"future_algo_type\"").unwrap();
        assert_eq!(parsed, OKXAlgoOrderType::Other);
    }

    #[rstest]
    fn test_okx_algo_order_type_deserializes_smart_iceberg() {
        let parsed: OKXAlgoOrderType = serde_json::from_str("\"smart_iceberg\"").unwrap();
        assert_eq!(parsed, OKXAlgoOrderType::SmartIceberg);

        let json = serde_json::to_string(&OKXAlgoOrderType::SmartIceberg).unwrap();
        assert_eq!(json, "\"smart_iceberg\"");
    }

    #[rstest]
    fn test_okx_order_category_deserializes_auto_conversion() {
        let parsed: OKXOrderCategory = serde_json::from_str("\"auto_conversion\"").unwrap();
        assert_eq!(parsed, OKXOrderCategory::AutoConversion);

        let json = serde_json::to_string(&OKXOrderCategory::AutoConversion).unwrap();
        assert_eq!(json, "\"auto_conversion\"");
    }

    #[rstest]
    #[case("\"\"", OKXPriceType::None)]
    #[case("\"px\"", OKXPriceType::Px)]
    #[case("\"pxUsd\"", OKXPriceType::Usd)]
    #[case("\"pxVol\"", OKXPriceType::Vol)]
    fn test_okx_price_type_deserializes_documented_values(
        #[case] json: &str,
        #[case] expected: OKXPriceType,
    ) {
        let parsed: OKXPriceType = serde_json::from_str(json).unwrap();
        assert_eq!(parsed, expected);

        let serialized = serde_json::to_string(&expected).unwrap();
        assert_eq!(serialized, json);
    }
}
