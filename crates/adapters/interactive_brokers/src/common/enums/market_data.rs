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

//! Interactive Brokers market data enumerations.

use std::str::FromStr;

/// Interactive Brokers historical tick request types.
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
pub enum IbHistoricalTickType {
    /// Historical trade ticks.
    #[strum(serialize = "TRADES")]
    Trades,
    /// Historical bid/ask ticks.
    #[strum(serialize = "BID_ASK")]
    BidAsk,
}

impl IbHistoricalTickType {
    /// Returns the IB wire string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

impl FromStr for IbHistoricalTickType {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value.to_ascii_uppercase().as_str() {
            "TRADES" => Ok(Self::Trades),
            "BID_ASK" => Ok(Self::BidAsk),
            _ => anyhow::bail!("Unknown IB historical tick type: {value}"),
        }
    }
}

/// Interactive Brokers trading hours selector.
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
pub enum IbTradingHours {
    /// Regular trading hours only.
    Regular,
    /// Include extended trading hours.
    Extended,
}

impl IbTradingHours {
    /// Returns whether IB should use regular trading hours only.
    #[must_use]
    pub const fn use_rth(self) -> bool {
        matches!(self, Self::Regular)
    }

    /// Converts to the rust-ibapi trading hours enum.
    #[must_use]
    pub const fn ibapi_trading_hours(self) -> ibapi::market_data::TradingHours {
        match self {
            Self::Regular => ibapi::market_data::TradingHours::Regular,
            Self::Extended => ibapi::market_data::TradingHours::Extended,
        }
    }
}

impl From<bool> for IbTradingHours {
    fn from(use_rth: bool) -> Self {
        if use_rth {
            Self::Regular
        } else {
            Self::Extended
        }
    }
}

/// Interactive Brokers historical data selectors.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, strum::Display, strum::EnumString, strum::IntoStaticStr,
)]
#[strum(ascii_case_insensitive)]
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
pub enum IbHistoricalWhatToShow {
    #[strum(serialize = "TRADES")]
    Trades,
    #[strum(serialize = "MIDPOINT")]
    Midpoint,
    #[strum(serialize = "BID")]
    Bid,
    #[strum(serialize = "ASK")]
    Ask,
    #[strum(serialize = "BID_ASK")]
    BidAsk,
    #[strum(serialize = "HISTORICAL_VOLATILITY")]
    HistoricalVolatility,
    #[strum(serialize = "OPTION_IMPLIED_VOLATILITY")]
    OptionImpliedVolatility,
    #[strum(serialize = "FEE_RATE")]
    FeeRate,
    #[strum(serialize = "SCHEDULE")]
    Schedule,
    #[strum(serialize = "ADJUSTED_LAST")]
    AdjustedLast,
}

impl IbHistoricalWhatToShow {
    /// Returns the IB wire string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Converts to the rust-ibapi historical data selector.
    #[must_use]
    pub const fn ibapi_what_to_show(self) -> ibapi::market_data::historical::WhatToShow {
        match self {
            Self::Trades => ibapi::market_data::historical::WhatToShow::Trades,
            Self::Midpoint => ibapi::market_data::historical::WhatToShow::MidPoint,
            Self::Bid => ibapi::market_data::historical::WhatToShow::Bid,
            Self::Ask => ibapi::market_data::historical::WhatToShow::Ask,
            Self::BidAsk => ibapi::market_data::historical::WhatToShow::BidAsk,
            Self::HistoricalVolatility => {
                ibapi::market_data::historical::WhatToShow::HistoricalVolatility
            }
            Self::OptionImpliedVolatility => {
                ibapi::market_data::historical::WhatToShow::OptionImpliedVolatility
            }
            Self::FeeRate => ibapi::market_data::historical::WhatToShow::FeeRate,
            Self::Schedule => ibapi::market_data::historical::WhatToShow::Schedule,
            Self::AdjustedLast => ibapi::market_data::historical::WhatToShow::AdjustedLast,
        }
    }
}

/// Interactive Brokers realtime bar selectors.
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
pub enum IbRealtimeWhatToShow {
    #[strum(serialize = "TRADES")]
    Trades,
    #[strum(serialize = "MIDPOINT")]
    Midpoint,
    #[strum(serialize = "BID")]
    Bid,
    #[strum(serialize = "ASK")]
    Ask,
}

impl IbRealtimeWhatToShow {
    /// Returns the IB wire string.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Converts to the rust-ibapi realtime data selector.
    #[must_use]
    pub const fn ibapi_what_to_show(self) -> ibapi::market_data::realtime::WhatToShow {
        match self {
            Self::Trades => ibapi::market_data::realtime::WhatToShow::Trades,
            Self::Midpoint => ibapi::market_data::realtime::WhatToShow::MidPoint,
            Self::Bid => ibapi::market_data::realtime::WhatToShow::Bid,
            Self::Ask => ibapi::market_data::realtime::WhatToShow::Ask,
        }
    }
}
