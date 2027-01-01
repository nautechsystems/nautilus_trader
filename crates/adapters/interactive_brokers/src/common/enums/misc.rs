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

//! Interactive Brokers account, condition, and routing enumerations.

use std::fmt::Display;

/// Interactive Brokers order origin values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
pub enum IbOrderOrigin {
    #[default]
    Customer,
    Firm,
}

impl IbOrderOrigin {
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::Customer => 0,
            Self::Firm => 1,
        }
    }
}

impl From<i32> for IbOrderOrigin {
    fn from(value: i32) -> Self {
        match value {
            0 => Self::Customer,
            1 => Self::Firm,
            _ => {
                log::warn!("Unknown IB order origin code {value}; using the default");
                Self::default()
            }
        }
    }
}

impl Display for IbOrderOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_i32())
    }
}

impl IbOrderOrigin {
    #[must_use]
    pub fn ibapi_order_origin(self) -> ibapi::orders::OrderOrigin {
        ibapi::orders::OrderOrigin::from(self.as_i32())
    }
}

/// Interactive Brokers institutional short-sale slot values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
pub enum IbShortSaleSlot {
    #[default]
    None,
    Broker,
    ThirdParty,
}

impl IbShortSaleSlot {
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::None => 0,
            Self::Broker => 1,
            Self::ThirdParty => 2,
        }
    }
}

impl From<i32> for IbShortSaleSlot {
    fn from(value: i32) -> Self {
        match value {
            0 => Self::None,
            1 => Self::Broker,
            2 => Self::ThirdParty,
            _ => {
                log::warn!("Unknown IB short-sale slot code {value}; using the default");
                Self::default()
            }
        }
    }
}

impl Display for IbShortSaleSlot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_i32())
    }
}

impl IbShortSaleSlot {
    #[must_use]
    pub fn ibapi_short_sale_slot(self) -> ibapi::orders::ShortSaleSlot {
        match self {
            Self::None => ibapi::orders::ShortSaleSlot::None,
            Self::Broker => ibapi::orders::ShortSaleSlot::Broker,
            Self::ThirdParty => ibapi::orders::ShortSaleSlot::ThirdParty {
                designated_location: String::new(),
            },
        }
    }
}

/// Interactive Brokers volatility type values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
pub enum IbVolatilityType {
    #[default]
    Daily,
    Annual,
}

impl IbVolatilityType {
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::Daily => 1,
            Self::Annual => 2,
        }
    }
}

impl From<i32> for IbVolatilityType {
    fn from(value: i32) -> Self {
        match value {
            1 => Self::Daily,
            2 => Self::Annual,
            _ => {
                log::warn!("Unknown IB volatility type code {value}; using the default");
                Self::default()
            }
        }
    }
}

impl Display for IbVolatilityType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_i32())
    }
}

impl IbVolatilityType {
    #[must_use]
    pub fn ibapi_volatility_type(self) -> ibapi::orders::VolatilityType {
        ibapi::orders::VolatilityType::from(self.as_i32())
    }
}

/// Interactive Brokers VOL order reference price type values.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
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
pub enum IbReferencePriceType {
    #[default]
    AverageOfNbbo,
    Nbbo,
}

impl IbReferencePriceType {
    #[must_use]
    pub const fn as_i32(self) -> i32 {
        match self {
            Self::AverageOfNbbo => 1,
            Self::Nbbo => 2,
        }
    }
}

impl From<i32> for IbReferencePriceType {
    fn from(value: i32) -> Self {
        match value {
            1 => Self::AverageOfNbbo,
            2 => Self::Nbbo,
            _ => {
                log::warn!("Unknown IB reference price type code {value}; using the default");
                Self::default()
            }
        }
    }
}

impl Display for IbReferencePriceType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.as_i32())
    }
}

impl IbReferencePriceType {
    #[must_use]
    pub fn ibapi_reference_price_type(self) -> ibapi::orders::ReferencePriceType {
        ibapi::orders::ReferencePriceType::from(self.as_i32())
    }
}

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
pub enum IbRule80A {
    #[strum(serialize = "I")]
    Individual,
    #[strum(serialize = "A")]
    Agency,
    #[strum(serialize = "W")]
    AgentOtherMember,
    #[strum(serialize = "J")]
    IndividualPtia,
    #[strum(serialize = "U")]
    AgencyPtia,
    #[strum(serialize = "M")]
    AgentOtherMemberPtia,
    #[strum(serialize = "K")]
    IndividualPt,
    #[strum(serialize = "Y")]
    AgencyPt,
    #[strum(serialize = "N")]
    AgentOtherMemberPt,
}

impl IbRule80A {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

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
pub enum IbOrderOpenClose {
    #[strum(serialize = "O")]
    Open,
    #[strum(serialize = "C")]
    Close,
}

impl IbOrderOpenClose {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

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
pub enum IbTwapStrategyType {
    #[strum(serialize = "Marketable")]
    Marketable,
    #[strum(serialize = "Matching Midpoint")]
    MatchingMidpoint,
    #[strum(serialize = "Matching Same Side")]
    MatchingSameSide,
    #[strum(serialize = "Matching Last")]
    MatchingLast,
}

impl IbTwapStrategyType {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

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
pub enum IbRiskAversion {
    #[strum(serialize = "Get Done")]
    GetDone,
    #[strum(serialize = "Aggressive")]
    Aggressive,
    #[strum(serialize = "Neutral")]
    Neutral,
    #[strum(serialize = "Passive")]
    Passive,
}

impl IbRiskAversion {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}
