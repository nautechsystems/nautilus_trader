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

//! Interactive Brokers order enumerations.

use std::{fmt::Display, str::FromStr};

use ibapi::orders::OrderStatusKind;
use nautilus_model::enums::{
    OrderSide, OrderStatus as NautilusOrderStatus, OrderType as NautilusOrderType,
    TimeInForce as NautilusTimeInForce,
};

/// Interactive Brokers execution/action side values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbAction {
    /// Buy action from order data.
    #[strum(serialize = "BUY")]
    Buy,
    /// Bought side from execution data.
    #[strum(serialize = "BOT")]
    Bought,
    /// Sell action from order data.
    #[strum(serialize = "SELL")]
    Sell,
    /// Sold side from execution data.
    #[strum(serialize = "SLD")]
    Sold,
    /// Sell short action from order data.
    #[strum(serialize = "SSHORT")]
    SellShort,
    /// Sell long action from order data.
    #[strum(serialize = "SLONG")]
    SellLong,
}

impl IbAction {
    /// Converts the IB action to a Nautilus order side.
    #[must_use]
    pub const fn order_side(self) -> OrderSide {
        match self {
            Self::Buy | Self::Bought => OrderSide::Buy,
            Self::Sell | Self::Sold | Self::SellShort | Self::SellLong => OrderSide::Sell,
        }
    }

    /// Returns `1` for buy/bought and `-1` for sell/sold.
    #[must_use]
    pub const fn signed_multiplier(self) -> i32 {
        match self {
            Self::Buy | Self::Bought => 1,
            Self::Sell | Self::Sold | Self::SellShort | Self::SellLong => -1,
        }
    }

    /// Converts to the rust-ibapi order action enum.
    #[must_use]
    pub const fn ibapi_action(self) -> ibapi::orders::Action {
        match self {
            Self::Buy | Self::Bought => ibapi::orders::Action::Buy,
            Self::Sell | Self::Sold => ibapi::orders::Action::Sell,
            Self::SellShort => ibapi::orders::Action::SellShort,
            Self::SellLong => ibapi::orders::Action::SellLong,
        }
    }
}

impl FromStr for IbAction {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "BUY" => Ok(Self::Buy),
            "BOT" => Ok(Self::Bought),
            "SELL" => Ok(Self::Sell),
            "SLD" => Ok(Self::Sold),
            "SSHORT" => Ok(Self::SellShort),
            "SLONG" => Ok(Self::SellLong),
            _ => anyhow::bail!("Unknown IB action: {value}"),
        }
    }
}

impl From<ibapi::orders::Action> for IbAction {
    fn from(value: ibapi::orders::Action) -> Self {
        match value {
            ibapi::orders::Action::Buy => Self::Buy,
            ibapi::orders::Action::Sell => Self::Sell,
            ibapi::orders::Action::SellShort => Self::SellShort,
            ibapi::orders::Action::SellLong => Self::SellLong,
        }
    }
}

impl From<ibapi::orders::ExecutionSide> for IbAction {
    fn from(value: ibapi::orders::ExecutionSide) -> Self {
        match value {
            ibapi::orders::ExecutionSide::Bought => Self::Bought,
            ibapi::orders::ExecutionSide::Sold => Self::Sold,
        }
    }
}

impl From<ibapi::contracts::LegAction> for IbAction {
    fn from(value: ibapi::contracts::LegAction) -> Self {
        match value {
            ibapi::contracts::LegAction::Buy => Self::Buy,
            ibapi::contracts::LegAction::Sell => Self::Sell,
            ibapi::contracts::LegAction::SellShort => Self::SellShort,
        }
    }
}

/// Interactive Brokers order status values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbOrderStatus {
    /// Order is pending API processing.
    #[strum(serialize = "ApiPending")]
    ApiPending,
    /// Order is pending submission.
    #[strum(serialize = "PendingSubmit")]
    PendingSubmit,
    /// Order has been pre-submitted.
    #[strum(serialize = "PreSubmitted")]
    PreSubmitted,
    /// Order has been submitted.
    #[strum(serialize = "Submitted")]
    Submitted,
    /// Order is pending cancellation.
    #[strum(serialize = "PendingCancel")]
    PendingCancel,
    /// Order was cancelled by the API.
    #[strum(serialize = "ApiCancelled")]
    ApiCancelled,
    /// Order was cancelled.
    #[strum(serialize = "Cancelled")]
    Cancelled,
    /// Order has been fully filled.
    #[strum(serialize = "Filled")]
    Filled,
    /// Order is inactive.
    #[strum(serialize = "Inactive")]
    Inactive,
}

impl IbOrderStatus {
    /// Converts the IB order status to a Nautilus order status.
    #[must_use]
    pub const fn nautilus_status(self) -> NautilusOrderStatus {
        match self {
            Self::ApiPending | Self::PendingSubmit => NautilusOrderStatus::Submitted,
            Self::PreSubmitted | Self::Submitted => NautilusOrderStatus::Accepted,
            Self::PendingCancel => NautilusOrderStatus::PendingCancel,
            Self::ApiCancelled | Self::Cancelled => NautilusOrderStatus::Canceled,
            Self::Filled => NautilusOrderStatus::Filled,
            Self::Inactive => NautilusOrderStatus::Rejected,
        }
    }

    /// Returns whether this status means an order should be treated as accepted.
    #[must_use]
    pub const fn is_accepted(self) -> bool {
        matches!(
            self.acknowledgement_status(),
            Some(NautilusOrderStatus::Accepted)
        )
    }

    pub(crate) const fn acknowledgement_status(self) -> Option<NautilusOrderStatus> {
        match self.nautilus_status() {
            status @ (NautilusOrderStatus::Accepted | NautilusOrderStatus::Filled) => Some(status),
            _ => None,
        }
    }

    /// Returns whether this status is terminal for pending spread fill handling.
    #[must_use]
    pub const fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Filled | Self::ApiCancelled | Self::Cancelled | Self::Inactive
        )
    }
}

impl TryFrom<&OrderStatusKind> for IbOrderStatus {
    type Error = anyhow::Error;

    fn try_from(value: &OrderStatusKind) -> Result<Self, Self::Error> {
        Ok(match value {
            OrderStatusKind::ApiPending => Self::ApiPending,
            OrderStatusKind::PendingSubmit => Self::PendingSubmit,
            OrderStatusKind::PreSubmitted => Self::PreSubmitted,
            OrderStatusKind::Submitted => Self::Submitted,
            OrderStatusKind::PendingCancel => Self::PendingCancel,
            OrderStatusKind::ApiCancelled => Self::ApiCancelled,
            OrderStatusKind::Cancelled => Self::Cancelled,
            OrderStatusKind::Filled => Self::Filled,
            OrderStatusKind::Inactive => Self::Inactive,
            OrderStatusKind::Unknown(value) => anyhow::bail!("Unknown IB order status: {value}"),
        })
    }
}

/// Interactive Brokers order type values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display, strum::IntoStaticStr)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbOrderType {
    /// Market order.
    #[strum(serialize = "MKT")]
    Market,
    /// Market-on-close order.
    #[strum(serialize = "MOC")]
    MarketOnClose,
    /// Limit order.
    #[strum(serialize = "LMT")]
    Limit,
    /// Limit-on-close order.
    #[strum(serialize = "LOC")]
    LimitOnClose,
    /// Stop market order.
    #[strum(serialize = "STP")]
    Stop,
    /// Stop limit order.
    #[strum(serialize = "STP LMT")]
    StopLimit,
    /// Trailing stop market order.
    #[strum(serialize = "TRAIL")]
    TrailingStop,
    /// Trailing stop limit order.
    #[strum(serialize = "TRAIL LIMIT")]
    TrailingStopLimit,
    /// Market-if-touched order.
    #[strum(serialize = "MIT")]
    MarketIfTouched,
    /// Limit-if-touched order.
    #[strum(serialize = "LIT")]
    LimitIfTouched,
    /// Market-to-limit order.
    #[strum(serialize = "MTL")]
    MarketToLimit,
    /// Market order with price protection.
    #[strum(serialize = "MKT PRT")]
    MarketWithProtection,
    /// Stop order with price protection.
    #[strum(serialize = "STP PRT")]
    StopWithProtection,
    /// Midprice order targeting the NBBO midpoint.
    #[strum(serialize = "MIDPRICE")]
    Midprice,
    /// Pegged-to-market order.
    #[strum(serialize = "PEG MKT")]
    PeggedToMarket,
    /// Pegged-to-stock order.
    #[strum(serialize = "PEG STK")]
    PeggedToStock,
    /// Pegged-to-midpoint order.
    #[strum(serialize = "PEG MID")]
    PeggedToMidpoint,
    /// Pegged-to-benchmark order.
    #[strum(serialize = "PEG BENCH")]
    PeggedToBenchmark,
    /// Peg-to-best order.
    #[strum(serialize = "PEG BEST")]
    PegBest,
    /// Relative order.
    #[strum(serialize = "REL")]
    Relative,
    /// Passive relative order.
    #[strum(serialize = "PASSV REL")]
    PassiveRelative,
    /// Volatility order.
    #[strum(serialize = "VOL")]
    Volatility,
    /// Box-top order.
    #[strum(serialize = "BOX TOP")]
    BoxTop,
    /// Relative plus limit combo order.
    #[strum(serialize = "REL + LMT")]
    RelativeLimitCombo,
    /// Relative plus market combo order.
    #[strum(serialize = "REL + MKT")]
    RelativeMarketCombo,
}

impl IbOrderType {
    /// Returns the IB wire string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Converts to the rust-ibapi order type.
    #[must_use]
    pub const fn ibapi_order_type(self) -> ibapi::orders::OrderType {
        match self {
            Self::Market => ibapi::orders::OrderType::Market,
            Self::MarketOnClose => ibapi::orders::OrderType::MarketOnClose,
            Self::Limit => ibapi::orders::OrderType::Limit,
            Self::LimitOnClose => ibapi::orders::OrderType::LimitOnClose,
            Self::Stop => ibapi::orders::OrderType::Stop,
            Self::StopLimit => ibapi::orders::OrderType::StopLimit,
            Self::TrailingStop => ibapi::orders::OrderType::TrailingStop,
            Self::TrailingStopLimit => ibapi::orders::OrderType::TrailingStopLimit,
            Self::MarketIfTouched => ibapi::orders::OrderType::MarketIfTouched,
            Self::LimitIfTouched => ibapi::orders::OrderType::LimitIfTouched,
            Self::MarketToLimit => ibapi::orders::OrderType::MarketToLimit,
            Self::MarketWithProtection => ibapi::orders::OrderType::MarketWithProtection,
            Self::StopWithProtection => ibapi::orders::OrderType::StopWithProtection,
            Self::Midprice => ibapi::orders::OrderType::Midprice,
            Self::PeggedToMarket => ibapi::orders::OrderType::PeggedToMarket,
            Self::PeggedToStock => ibapi::orders::OrderType::PeggedToStock,
            Self::PeggedToMidpoint => ibapi::orders::OrderType::PeggedToMidpoint,
            Self::PeggedToBenchmark => ibapi::orders::OrderType::PeggedToBenchmark,
            Self::PegBest => ibapi::orders::OrderType::PegBest,
            Self::Relative => ibapi::orders::OrderType::Relative,
            Self::PassiveRelative => ibapi::orders::OrderType::PassiveRelative,
            Self::Volatility => ibapi::orders::OrderType::Volatility,
            Self::BoxTop => ibapi::orders::OrderType::BoxTop,
            Self::RelativeLimitCombo => ibapi::orders::OrderType::RelativeLimitCombo,
            Self::RelativeMarketCombo => ibapi::orders::OrderType::RelativeMarketCombo,
        }
    }

    /// Converts the IB order type to a Nautilus order type.
    #[must_use]
    pub const fn nautilus_order_type(self) -> NautilusOrderType {
        match self {
            Self::Market | Self::MarketOnClose => NautilusOrderType::Market,
            Self::Limit | Self::LimitOnClose => NautilusOrderType::Limit,
            Self::Stop => NautilusOrderType::StopMarket,
            Self::StopLimit => NautilusOrderType::StopLimit,
            Self::TrailingStop => NautilusOrderType::TrailingStopMarket,
            Self::TrailingStopLimit => NautilusOrderType::TrailingStopLimit,
            Self::MarketIfTouched => NautilusOrderType::MarketIfTouched,
            Self::LimitIfTouched => NautilusOrderType::LimitIfTouched,
            Self::MarketToLimit => NautilusOrderType::MarketToLimit,
            Self::MarketWithProtection
            | Self::Midprice
            | Self::PeggedToMarket
            | Self::PeggedToStock
            | Self::PeggedToMidpoint
            | Self::PeggedToBenchmark
            | Self::PegBest
            | Self::Relative
            | Self::PassiveRelative
            | Self::Volatility
            | Self::BoxTop
            | Self::RelativeMarketCombo => NautilusOrderType::Market,
            Self::RelativeLimitCombo => NautilusOrderType::Limit,
            Self::StopWithProtection => NautilusOrderType::StopMarket,
        }
    }

    /// Converts a Nautilus order type and time-in-force pair to the IB order type.
    #[must_use]
    pub const fn from_nautilus(
        order_type: NautilusOrderType,
        time_in_force: NautilusTimeInForce,
    ) -> Self {
        match order_type {
            NautilusOrderType::Market => {
                if matches!(time_in_force, NautilusTimeInForce::AtTheClose) {
                    Self::MarketOnClose
                } else {
                    Self::Market
                }
            }
            NautilusOrderType::Limit => {
                if matches!(time_in_force, NautilusTimeInForce::AtTheClose) {
                    Self::LimitOnClose
                } else {
                    Self::Limit
                }
            }
            NautilusOrderType::StopMarket => Self::Stop,
            NautilusOrderType::StopLimit => Self::StopLimit,
            NautilusOrderType::MarketIfTouched => Self::MarketIfTouched,
            NautilusOrderType::LimitIfTouched => Self::LimitIfTouched,
            NautilusOrderType::TrailingStopMarket => Self::TrailingStop,
            NautilusOrderType::TrailingStopLimit => Self::TrailingStopLimit,
            NautilusOrderType::MarketToLimit => Self::MarketToLimit,
        }
    }
}

impl FromStr for IbOrderType {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "MKT" => Ok(Self::Market),
            "MOC" => Ok(Self::MarketOnClose),
            "LMT" => Ok(Self::Limit),
            "LOC" => Ok(Self::LimitOnClose),
            "STP" => Ok(Self::Stop),
            "STP LMT" => Ok(Self::StopLimit),
            "TRAIL" => Ok(Self::TrailingStop),
            "TRAIL LIMIT" => Ok(Self::TrailingStopLimit),
            "MIT" => Ok(Self::MarketIfTouched),
            "LIT" => Ok(Self::LimitIfTouched),
            "MTL" => Ok(Self::MarketToLimit),
            "MKT PRT" => Ok(Self::MarketWithProtection),
            "STP PRT" => Ok(Self::StopWithProtection),
            "MIDPRICE" => Ok(Self::Midprice),
            "PEG MKT" => Ok(Self::PeggedToMarket),
            "PEG STK" => Ok(Self::PeggedToStock),
            "PEG MID" | "PEGMID" => Ok(Self::PeggedToMidpoint),
            "PEG BENCH" | "PEGBENCH" => Ok(Self::PeggedToBenchmark),
            "PEG BEST" | "PEGBEST" => Ok(Self::PegBest),
            "REL" => Ok(Self::Relative),
            "PASSV REL" => Ok(Self::PassiveRelative),
            "VOL" => Ok(Self::Volatility),
            "BOX TOP" => Ok(Self::BoxTop),
            "REL + LMT" => Ok(Self::RelativeLimitCombo),
            "REL + MKT" => Ok(Self::RelativeMarketCombo),
            _ => anyhow::bail!("Unknown IB order type: {value}"),
        }
    }
}

/// Interactive Brokers time-in-force values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbTimeInForce {
    /// Day order.
    #[strum(serialize = "DAY")]
    Day,
    /// Good-till-cancelled order.
    #[strum(serialize = "GTC")]
    GoodTilCanceled,
    /// Immediate-or-cancel order.
    #[strum(serialize = "IOC")]
    ImmediateOrCancel,
    /// Good-till-date order.
    #[strum(serialize = "GTD")]
    GoodTilDate,
    /// Opening auction order.
    #[strum(serialize = "OPG")]
    OnOpen,
    /// Fill-or-kill order.
    #[strum(serialize = "FOK")]
    FillOrKill,
    /// Day-till-cancelled order.
    #[strum(serialize = "DTC")]
    DayTilCanceled,
    /// Auction order.
    #[strum(serialize = "AUC")]
    Auction,
}

impl IbTimeInForce {
    /// Converts this IB time-in-force to a Nautilus time-in-force.
    #[must_use]
    pub const fn nautilus_time_in_force(self) -> NautilusTimeInForce {
        match self {
            Self::Day | Self::DayTilCanceled | Self::Auction => NautilusTimeInForce::Day,
            Self::GoodTilCanceled => NautilusTimeInForce::Gtc,
            Self::ImmediateOrCancel => NautilusTimeInForce::Ioc,
            Self::GoodTilDate => NautilusTimeInForce::Gtd,
            Self::OnOpen => NautilusTimeInForce::AtTheOpen,
            Self::FillOrKill => NautilusTimeInForce::Fok,
        }
    }

    /// Converts a Nautilus time-in-force to the corresponding IB time-in-force.
    #[must_use]
    pub const fn from_nautilus(time_in_force: NautilusTimeInForce) -> Self {
        match time_in_force {
            NautilusTimeInForce::Day | NautilusTimeInForce::AtTheClose => Self::Day,
            NautilusTimeInForce::Gtc => Self::GoodTilCanceled,
            NautilusTimeInForce::Ioc => Self::ImmediateOrCancel,
            NautilusTimeInForce::Fok => Self::FillOrKill,
            NautilusTimeInForce::Gtd => Self::GoodTilDate,
            NautilusTimeInForce::AtTheOpen => Self::OnOpen,
        }
    }

    /// Converts this adapter enum to the rust-ibapi enum.
    #[must_use]
    pub const fn ibapi_time_in_force(self) -> ibapi::orders::TimeInForce {
        match self {
            Self::Day => ibapi::orders::TimeInForce::Day,
            Self::GoodTilCanceled => ibapi::orders::TimeInForce::GoodTillCanceled,
            Self::ImmediateOrCancel => ibapi::orders::TimeInForce::ImmediateOrCancel,
            Self::GoodTilDate => ibapi::orders::TimeInForce::GoodTillDate,
            Self::OnOpen => ibapi::orders::TimeInForce::OnOpen,
            Self::FillOrKill => ibapi::orders::TimeInForce::FillOrKill,
            Self::DayTilCanceled => ibapi::orders::TimeInForce::DayTillCanceled,
            Self::Auction => ibapi::orders::TimeInForce::Auction,
        }
    }
}

impl From<ibapi::orders::TimeInForce> for IbTimeInForce {
    fn from(value: ibapi::orders::TimeInForce) -> Self {
        match value {
            ibapi::orders::TimeInForce::Day => Self::Day,
            ibapi::orders::TimeInForce::GoodTillCanceled => Self::GoodTilCanceled,
            ibapi::orders::TimeInForce::ImmediateOrCancel => Self::ImmediateOrCancel,
            ibapi::orders::TimeInForce::GoodTillDate => Self::GoodTilDate,
            ibapi::orders::TimeInForce::OnOpen => Self::OnOpen,
            ibapi::orders::TimeInForce::FillOrKill => Self::FillOrKill,
            ibapi::orders::TimeInForce::DayTillCanceled => Self::DayTilCanceled,
            ibapi::orders::TimeInForce::Auction => Self::Auction,
            // Decoded as DAY before ibapi 4.2 modeled them
            ibapi::orders::TimeInForce::GoodTillCrossing => {
                log::warn!("Unsupported IB time in force GTX; reporting DAY");
                Self::Day
            }
            // IB's crypto limit order time in force, cancelled unfilled after 5 minutes: like
            // DAY, it rests and then expires without a cancel, and IB reports it on every
            // reconciliation of such an order
            ibapi::orders::TimeInForce::Minutes => {
                log::debug!("Reporting IB time in force Minutes as DAY");
                Self::Day
            }
            ibapi::orders::TimeInForce::Unknown(raw) => {
                log::warn!("Unknown IB time in force {raw}; reporting DAY");
                Self::Day
            }
        }
    }
}

impl FromStr for IbTimeInForce {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "DAY" => Ok(Self::Day),
            "GTC" => Ok(Self::GoodTilCanceled),
            "IOC" => Ok(Self::ImmediateOrCancel),
            "GTD" => Ok(Self::GoodTilDate),
            "OPG" => Ok(Self::OnOpen),
            "FOK" => Ok(Self::FillOrKill),
            "DTC" => Ok(Self::DayTilCanceled),
            "AUC" => Ok(Self::Auction),
            _ => anyhow::bail!("Unknown IB time in force: {value}"),
        }
    }
}

/// Interactive Brokers builder time-in-force values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display, strum::IntoStaticStr)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbBuilderTimeInForce {
    #[strum(serialize = "DAY")]
    Day,
    #[strum(serialize = "GTC")]
    GoodTillCancel,
    #[strum(serialize = "IOC")]
    ImmediateOrCancel,
    #[strum(serialize = "GTD")]
    GoodTillDate,
    #[strum(serialize = "FOK")]
    FillOrKill,
    #[strum(serialize = "GTX")]
    GoodTillCrossing,
    #[strum(serialize = "DTC")]
    DayTillCanceled,
    #[strum(serialize = "AUC")]
    Auction,
    #[strum(serialize = "OPG")]
    OpeningAuction,
}

impl IbBuilderTimeInForce {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

impl FromStr for IbBuilderTimeInForce {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "DAY" => Ok(Self::Day),
            "GTC" => Ok(Self::GoodTillCancel),
            "IOC" => Ok(Self::ImmediateOrCancel),
            "GTD" => Ok(Self::GoodTillDate),
            "FOK" => Ok(Self::FillOrKill),
            "GTX" => Ok(Self::GoodTillCrossing),
            "DTC" => Ok(Self::DayTillCanceled),
            "AUC" => Ok(Self::Auction),
            "OPG" => Ok(Self::OpeningAuction),
            _ => anyhow::bail!("Unknown IB builder time in force: {value}"),
        }
    }
}

/// Interactive Brokers combo-leg open/close values.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbComboLegOpenClose {
    Same,
    Open,
    Close,
    Unknown,
}

impl IbComboLegOpenClose {
    /// Returns the IB integer code.
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::Same => 0,
            Self::Open => 1,
            Self::Close => 2,
            Self::Unknown => 3,
        }
    }

    /// Converts to the rust-ibapi combo-leg open/close enum.
    #[must_use]
    pub const fn ibapi_combo_leg_open_close(self) -> ibapi::contracts::ComboLegOpenClose {
        match self {
            Self::Same => ibapi::contracts::ComboLegOpenClose::Same,
            Self::Open => ibapi::contracts::ComboLegOpenClose::Open,
            Self::Close => ibapi::contracts::ComboLegOpenClose::Close,
            Self::Unknown => ibapi::contracts::ComboLegOpenClose::Unknown(3),
        }
    }
}

impl From<ibapi::contracts::ComboLegOpenClose> for IbComboLegOpenClose {
    fn from(value: ibapi::contracts::ComboLegOpenClose) -> Self {
        match value {
            ibapi::contracts::ComboLegOpenClose::Same => Self::Same,
            ibapi::contracts::ComboLegOpenClose::Open => Self::Open,
            ibapi::contracts::ComboLegOpenClose::Close => Self::Close,
            ibapi::contracts::ComboLegOpenClose::Unknown(_) => Self::Unknown,
        }
    }
}

/// Interactive Brokers conditional order condition types.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display, strum::IntoStaticStr)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbConditionKind {
    /// Price condition.
    #[strum(serialize = "price")]
    Price,
    /// Time condition.
    #[strum(serialize = "time")]
    Time,
    /// Margin condition.
    #[strum(serialize = "margin")]
    Margin,
    /// Execution condition.
    #[strum(serialize = "execution")]
    Execution,
    /// Volume condition.
    #[strum(serialize = "volume")]
    Volume,
    /// Percent-change condition.
    #[strum(serialize = "percent_change")]
    PercentChange,
}

impl IbConditionKind {
    /// Returns the JSON/tag string accepted by the adapter.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

impl FromStr for IbConditionKind {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "price" => Ok(Self::Price),
            "time" => Ok(Self::Time),
            "margin" => Ok(Self::Margin),
            "execution" => Ok(Self::Execution),
            "volume" => Ok(Self::Volume),
            "percent_change" | "percentchange" => Ok(Self::PercentChange),
            _ => anyhow::bail!("Unknown IB condition kind: {value}"),
        }
    }
}

/// Interactive Brokers conditional order conjunction values.
#[derive(Debug, Clone, Copy, PartialEq, Eq, strum::Display, strum::IntoStaticStr)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbConditionConjunction {
    /// Logical AND.
    #[strum(serialize = "and")]
    And,
    /// Logical OR.
    #[strum(serialize = "or")]
    Or,
}

impl IbConditionConjunction {
    /// Returns the JSON/tag string accepted by the adapter.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Returns whether this conjunction is the rust-ibapi `is_conjunction` flag.
    #[must_use]
    pub const fn is_conjunction(self) -> bool {
        matches!(self, Self::And)
    }
}

impl FromStr for IbConditionConjunction {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_lowercase().as_str() {
            "and" | "a" => Ok(Self::And),
            "or" | "o" => Ok(Self::Or),
            _ => anyhow::bail!("Unknown IB condition conjunction: {value}"),
        }
    }
}

/// Interactive Brokers price-condition trigger methods.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbTriggerMethod {
    /// Default method.
    Default,
    /// Two consecutive bid or ask prices.
    DoubleBidAsk,
    /// Last traded price.
    Last,
    /// Two consecutive last prices.
    DoubleLast,
    /// Current bid or ask price.
    BidAsk,
    /// Last price or bid/ask if no last price is available.
    LastOrBidAsk,
    /// Midpoint between bid and ask.
    Midpoint,
}

impl IbTriggerMethod {
    /// Returns the IB integer code.
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::Default => 0,
            Self::DoubleBidAsk => 1,
            Self::Last => 2,
            Self::DoubleLast => 3,
            Self::BidAsk => 4,
            Self::LastOrBidAsk => 7,
            Self::Midpoint => 8,
        }
    }

    /// Converts to the rust-ibapi trigger method.
    #[must_use]
    pub const fn ibapi_trigger_method(self) -> ibapi::orders::conditions::TriggerMethod {
        match self {
            Self::Default => ibapi::orders::conditions::TriggerMethod::Default,
            Self::DoubleBidAsk => ibapi::orders::conditions::TriggerMethod::DoubleBidAsk,
            Self::Last => ibapi::orders::conditions::TriggerMethod::Last,
            Self::DoubleLast => ibapi::orders::conditions::TriggerMethod::DoubleLast,
            Self::BidAsk => ibapi::orders::conditions::TriggerMethod::BidAsk,
            Self::LastOrBidAsk => ibapi::orders::conditions::TriggerMethod::LastOrBidAsk,
            Self::Midpoint => ibapi::orders::conditions::TriggerMethod::Midpoint,
        }
    }
}

impl TryFrom<i32> for IbTriggerMethod {
    type Error = anyhow::Error;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::Default),
            1 => Ok(Self::DoubleBidAsk),
            2 => Ok(Self::Last),
            3 => Ok(Self::DoubleLast),
            4 => Ok(Self::BidAsk),
            7 => Ok(Self::LastOrBidAsk),
            8 => Ok(Self::Midpoint),
            _ => anyhow::bail!("Unknown IB trigger method: {value}"),
        }
    }
}

impl From<IbTriggerMethod> for i32 {
    fn from(value: IbTriggerMethod) -> Self {
        value.as_i32()
    }
}

impl From<ibapi::orders::conditions::TriggerMethod> for IbTriggerMethod {
    fn from(value: ibapi::orders::conditions::TriggerMethod) -> Self {
        match value {
            ibapi::orders::conditions::TriggerMethod::Default => Self::Default,
            ibapi::orders::conditions::TriggerMethod::DoubleBidAsk => Self::DoubleBidAsk,
            ibapi::orders::conditions::TriggerMethod::Last => Self::Last,
            ibapi::orders::conditions::TriggerMethod::DoubleLast => Self::DoubleLast,
            ibapi::orders::conditions::TriggerMethod::BidAsk => Self::BidAsk,
            ibapi::orders::conditions::TriggerMethod::LastOrBidAsk => Self::LastOrBidAsk,
            ibapi::orders::conditions::TriggerMethod::Midpoint => Self::Midpoint,
            ibapi::orders::conditions::TriggerMethod::Unknown(code) => {
                log::warn!("Unknown IB trigger method {code}; using the default");
                Self::Default
            }
        }
    }
}

impl Display for IbTriggerMethod {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_i32())
    }
}

/// Interactive Brokers one-cancels-all behavior.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(
        module = "nautilus_trader.adapters.interactive_brokers"
    )
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.interactive_brokers",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum IbOcaType {
    /// Not part of an OCA group.
    None,
    /// Cancel remaining orders with block.
    CancelWithBlock,
    /// Proportionally reduce remaining orders with block.
    ReduceWithBlock,
    /// Proportionally reduce remaining orders without block.
    ReduceWithoutBlock,
}

impl IbOcaType {
    /// Returns the IB integer code.
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::None => 0,
            Self::CancelWithBlock => 1,
            Self::ReduceWithBlock => 2,
            Self::ReduceWithoutBlock => 3,
        }
    }

    /// Converts to the rust-ibapi OCA type.
    #[must_use]
    pub const fn ibapi_oca_type(self) -> ibapi::orders::OcaType {
        match self {
            Self::None => ibapi::orders::OcaType::None,
            Self::CancelWithBlock => ibapi::orders::OcaType::CancelWithBlock,
            Self::ReduceWithBlock => ibapi::orders::OcaType::ReduceWithBlock,
            Self::ReduceWithoutBlock => ibapi::orders::OcaType::ReduceWithoutBlock,
        }
    }
}

impl TryFrom<i32> for IbOcaType {
    type Error = anyhow::Error;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(Self::None),
            1 => Ok(Self::CancelWithBlock),
            2 => Ok(Self::ReduceWithBlock),
            3 => Ok(Self::ReduceWithoutBlock),
            _ => anyhow::bail!("Unknown IB OCA type: {value}"),
        }
    }
}

impl From<IbOcaType> for i32 {
    fn from(value: IbOcaType) -> Self {
        value.as_i32()
    }
}

impl From<ibapi::orders::OcaType> for IbOcaType {
    fn from(value: ibapi::orders::OcaType) -> Self {
        match value {
            ibapi::orders::OcaType::None => Self::None,
            ibapi::orders::OcaType::CancelWithBlock => Self::CancelWithBlock,
            ibapi::orders::OcaType::ReduceWithBlock => Self::ReduceWithBlock,
            ibapi::orders::OcaType::ReduceWithoutBlock => Self::ReduceWithoutBlock,
            ibapi::orders::OcaType::Unknown(code) => {
                log::warn!("Unknown IB OCA type {code}; reporting no OCA group handling");
                Self::None
            }
        }
    }
}

impl Display for IbOcaType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_i32())
    }
}
