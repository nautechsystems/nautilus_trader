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

//! Interactive Brokers contract enumerations.

use std::str::FromStr;

use nautilus_model::enums::OptionKind;

/// Interactive Brokers security type values used by the adapter.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    Hash,
    serde::Serialize,
    serde::Deserialize,
    strum::Display,
    strum::IntoStaticStr,
)]
#[serde(try_from = "String", into = "String")]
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
pub enum IbSecurityType {
    /// Stock or ETF.
    #[strum(serialize = "STK")]
    Stock,
    /// Equity/index option.
    #[strum(serialize = "OPT")]
    Option,
    /// Future.
    #[strum(serialize = "FUT")]
    Future,
    /// Continuous future.
    #[strum(serialize = "CONTFUT")]
    ContinuousFuture,
    /// Index.
    #[strum(serialize = "IND")]
    Index,
    /// Futures option.
    #[strum(serialize = "FOP")]
    FuturesOption,
    /// Forex pair.
    #[strum(serialize = "CASH")]
    ForexPair,
    /// Combo/spread.
    #[strum(serialize = "BAG")]
    Spread,
    /// Warrant.
    #[strum(serialize = "WAR")]
    Warrant,
    /// Bond.
    #[strum(serialize = "BOND")]
    Bond,
    /// Commodity.
    #[strum(serialize = "CMDTY")]
    Commodity,
    /// News.
    #[strum(serialize = "NEWS")]
    News,
    /// Mutual fund.
    #[strum(serialize = "FUND")]
    MutualFund,
    /// Crypto currency.
    #[strum(serialize = "CRYPTO")]
    Crypto,
    /// Contract for difference.
    #[strum(serialize = "CFD")]
    Cfd,
}

impl IbSecurityType {
    /// Returns the IB wire string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Converts to the rust-ibapi security type.
    #[must_use]
    pub const fn ibapi_security_type(self) -> ibapi::contracts::SecurityType {
        match self {
            Self::Stock => ibapi::contracts::SecurityType::Stock,
            Self::Option => ibapi::contracts::SecurityType::Option,
            Self::Future => ibapi::contracts::SecurityType::Future,
            Self::ContinuousFuture => ibapi::contracts::SecurityType::ContinuousFuture,
            Self::Index => ibapi::contracts::SecurityType::Index,
            Self::FuturesOption => ibapi::contracts::SecurityType::FuturesOption,
            Self::ForexPair => ibapi::contracts::SecurityType::ForexPair,
            Self::Spread => ibapi::contracts::SecurityType::Spread,
            Self::Warrant => ibapi::contracts::SecurityType::Warrant,
            Self::Bond => ibapi::contracts::SecurityType::Bond,
            Self::Commodity => ibapi::contracts::SecurityType::Commodity,
            Self::News => ibapi::contracts::SecurityType::News,
            Self::MutualFund => ibapi::contracts::SecurityType::MutualFund,
            Self::Crypto => ibapi::contracts::SecurityType::Crypto,
            Self::Cfd => ibapi::contracts::SecurityType::CFD,
        }
    }
}

impl TryFrom<&ibapi::contracts::SecurityType> for IbSecurityType {
    type Error = anyhow::Error;

    fn try_from(value: &ibapi::contracts::SecurityType) -> Result<Self, Self::Error> {
        match value {
            ibapi::contracts::SecurityType::Stock => Ok(Self::Stock),
            ibapi::contracts::SecurityType::Option => Ok(Self::Option),
            ibapi::contracts::SecurityType::Future => Ok(Self::Future),
            ibapi::contracts::SecurityType::ContinuousFuture => Ok(Self::ContinuousFuture),
            ibapi::contracts::SecurityType::Index => Ok(Self::Index),
            ibapi::contracts::SecurityType::FuturesOption => Ok(Self::FuturesOption),
            ibapi::contracts::SecurityType::ForexPair => Ok(Self::ForexPair),
            ibapi::contracts::SecurityType::Spread => Ok(Self::Spread),
            ibapi::contracts::SecurityType::Warrant => Ok(Self::Warrant),
            ibapi::contracts::SecurityType::Bond => Ok(Self::Bond),
            ibapi::contracts::SecurityType::Commodity => Ok(Self::Commodity),
            ibapi::contracts::SecurityType::News => Ok(Self::News),
            ibapi::contracts::SecurityType::MutualFund => Ok(Self::MutualFund),
            ibapi::contracts::SecurityType::Crypto => Ok(Self::Crypto),
            ibapi::contracts::SecurityType::CFD => Ok(Self::Cfd),
            ibapi::contracts::SecurityType::StructuredProduct
            | ibapi::contracts::SecurityType::EventContract => {
                anyhow::bail!("Unsupported IB security type: {value}")
            }
            ibapi::contracts::SecurityType::Unknown(value) => {
                anyhow::bail!("Unknown IB security type: {value}")
            }
        }
    }
}

impl FromStr for IbSecurityType {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_uppercase().as_str() {
            "STK" => Ok(Self::Stock),
            "OPT" => Ok(Self::Option),
            "FUT" => Ok(Self::Future),
            "CONTFUT" => Ok(Self::ContinuousFuture),
            "IND" => Ok(Self::Index),
            "FOP" => Ok(Self::FuturesOption),
            "CASH" => Ok(Self::ForexPair),
            "BAG" => Ok(Self::Spread),
            "WAR" => Ok(Self::Warrant),
            "BOND" => Ok(Self::Bond),
            "CMDTY" => Ok(Self::Commodity),
            "NEWS" => Ok(Self::News),
            "FUND" => Ok(Self::MutualFund),
            "CRYPTO" => Ok(Self::Crypto),
            "CFD" => Ok(Self::Cfd),
            _ => anyhow::bail!("Unknown IB security type: {value}"),
        }
    }
}

impl TryFrom<String> for IbSecurityType {
    type Error = anyhow::Error;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::from_str(&value)
    }
}

impl From<IbSecurityType> for String {
    fn from(value: IbSecurityType) -> Self {
        value.as_str().to_string()
    }
}

/// Interactive Brokers option right values.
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
pub enum IbOptionRight {
    /// Call option.
    #[strum(serialize = "C")]
    Call,
    /// Put option.
    #[strum(serialize = "P")]
    Put,
}

impl IbOptionRight {
    /// Returns the IB wire string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Converts this option right to a Nautilus option kind.
    #[must_use]
    pub const fn option_kind(self) -> OptionKind {
        match self {
            Self::Call => OptionKind::Call,
            Self::Put => OptionKind::Put,
        }
    }
}

impl From<ibapi::contracts::OptionRight> for IbOptionRight {
    fn from(value: ibapi::contracts::OptionRight) -> Self {
        match value {
            ibapi::contracts::OptionRight::Call => Self::Call,
            ibapi::contracts::OptionRight::Put => Self::Put,
        }
    }
}

impl FromStr for IbOptionRight {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_uppercase().as_str() {
            "C" | "CALL" => Ok(Self::Call),
            "P" | "PUT" => Ok(Self::Put),
            _ => anyhow::bail!("Unknown IB option right: {value}"),
        }
    }
}
