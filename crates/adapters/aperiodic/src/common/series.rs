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

//! Selectors for Aperiodic aggregate series.

use std::{borrow::Cow, str::FromStr};

use nautilus_core::{Params, datetime::NANOSECONDS_IN_SECOND};
use nautilus_model::{
    data::{CustomDataTrait, DataType},
    identifiers::InstrumentId,
};
use serde_json::Value;

use super::{
    data_types::{AperiodicAggregate, AperiodicDataset},
    symbol::AperiodicInstrument,
};

const EXCHANGES: [(u16, &str); 3] = [
    (11, "binance-futures"),
    (21, "okx-perps"),
    (31, "hyperliquid-perps"),
];

/// Selects all symbols for an arrival-clock WebSocket channel.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.aperiodic", frozen, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.aperiodic")
)]
pub struct AperiodicChannel {
    pub(crate) dataset: AperiodicDataset,
    pub(crate) exchange: &'static str,
    pub(crate) interval: AperiodicInterval,
}

impl AperiodicChannel {
    pub(crate) const TYPE_NAME: &str = "AperiodicChannel";

    /// Selects a dataset, provider exchange, and interval for live subscriptions.
    ///
    /// # Errors
    ///
    /// Returns an error if the exchange is invalid or the dataset excludes the interval.
    pub fn new(
        dataset: AperiodicDataset,
        exchange: &str,
        interval: AperiodicInterval,
    ) -> anyhow::Result<Self> {
        let exchange = exchange_name(exchange)?;
        anyhow::ensure!(
            interval >= minimum_interval(dataset),
            "Aperiodic {} does not support {}",
            dataset.name(),
            interval.as_str(),
        );
        Ok(Self {
            dataset,
            exchange,
            interval,
        })
    }

    /// Returns the live subscription identity. Rows retain their exact-series data types.
    #[must_use]
    pub fn data_type(&self) -> DataType {
        let metadata = Params::new(
            [
                ("dataset".to_string(), Value::from(self.dataset.name())),
                ("exchange".to_string(), Value::from(self.exchange)),
                ("interval".to_string(), Value::from(self.interval.as_str())),
            ]
            .into(),
        );

        DataType::new(Self::TYPE_NAME, Some(metadata), None)
    }

    pub(crate) fn name(self) -> String {
        format!(
            "{}.{}.{}",
            self.dataset.name(),
            self.exchange,
            self.interval.as_str()
        )
    }
}

/// A provider series identified by its dataset, venue, Atlas symbol, interval, and clock.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.aperiodic", frozen, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.aperiodic")
)]
pub struct AperiodicSeries {
    pub(crate) dataset: AperiodicDataset,
    pub(crate) exchange: &'static str,
    pub(crate) symbol: Cow<'static, str>,
    pub(crate) interval: AperiodicInterval,
    pub(crate) clock: AperiodicClock,
}

impl AperiodicSeries {
    /// Selects a series using the exchange and symbol returned by Aperiodic symbol discovery.
    ///
    /// # Errors
    ///
    /// Returns an error if the exchange or symbol is invalid or the dataset excludes the interval.
    pub fn new(
        dataset: AperiodicDataset,
        exchange: &str,
        symbol: &str,
        interval: AperiodicInterval,
        clock: AperiodicClock,
    ) -> anyhow::Result<Self> {
        let channel = AperiodicChannel::new(dataset, exchange, interval)?;
        let symbol = provider_symbol(channel.exchange, symbol)?;

        Ok(Self {
            dataset,
            exchange: channel.exchange,
            symbol,
            interval,
            clock,
        })
    }

    pub(crate) fn from_instrument(
        dataset: AperiodicDataset,
        instrument: AperiodicInstrument,
    ) -> Self {
        let (exchange, symbol) = instrument.provider_symbol();

        Self {
            dataset,
            exchange,
            symbol: Cow::Borrowed(symbol),
            interval: AperiodicInterval::Minute1.max(minimum_interval(dataset)),
            clock: AperiodicClock::Arrival,
        }
    }

    /// Returns the verified native instrument ID, if available.
    #[must_use]
    pub fn instrument_id(&self) -> Option<InstrumentId> {
        AperiodicInstrument::find_provider(self.exchange, &self.symbol)
            .map(AperiodicInstrument::instrument_id)
    }

    /// Returns the custom data identity for history and live subscriptions.
    #[must_use]
    pub fn data_type(&self) -> DataType {
        if let Some(instrument) = self.legacy_instrument() {
            return self.dataset.data_type(instrument);
        }

        let metadata = Params::new(
            [
                ("dataset".to_string(), Value::from(self.dataset.name())),
                ("exchange".to_string(), Value::from(self.exchange)),
                ("symbol".to_string(), Value::from(self.symbol.as_ref())),
                ("interval".to_string(), Value::from(self.interval.as_str())),
                (
                    "timestamp_type".to_string(),
                    Value::from(self.clock.as_str()),
                ),
            ]
            .into(),
        );

        DataType::new(
            AperiodicAggregate::type_name_static(),
            Some(metadata),
            self.instrument_id().map(|id| id.to_string()),
        )
    }

    pub(crate) fn channel(&self) -> String {
        self.live_channel().name()
    }

    pub(crate) const fn live_channel(&self) -> AperiodicChannel {
        AperiodicChannel {
            dataset: self.dataset,
            exchange: self.exchange,
            interval: self.interval,
        }
    }

    pub(crate) fn legacy_instrument(&self) -> Option<AperiodicInstrument> {
        let instrument = AperiodicInstrument::BinanceBtcUsdt;
        (instrument.provider_symbol() == (self.exchange, self.symbol.as_ref())
            && self.interval == AperiodicInterval::Minute1
            && self.clock == AperiodicClock::Arrival
            && matches!(
                self.dataset,
                AperiodicDataset::Ohlcv | AperiodicDataset::Flow
            ))
        .then_some(instrument)
    }
}

/// The clock used to group source events into intervals.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AperiodicClock {
    /// Exchange-reported event time.
    Exchange,
    /// Arrival time at Aperiodic's servers.
    Arrival,
}

impl AperiodicClock {
    /// Returns the REST query and WebSocket row value for this clock.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Exchange => "exchange",
            Self::Arrival => "true",
        }
    }
}

impl FromStr for AperiodicClock {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "exchange" => Ok(Self::Exchange),
            "true" => Ok(Self::Arrival),
            _ => anyhow::bail!("Unsupported Aperiodic clock: {value}"),
        }
    }
}

/// Fixed aggregation interval.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum AperiodicInterval {
    Seconds15,
    Seconds30,
    Minute1,
    Minutes5,
    Minutes15,
    Minutes30,
    Hour1,
    Hours4,
    Day1,
}

impl AperiodicInterval {
    /// Returns the interval name used by the REST API and WebSocket.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Seconds15 => "15s",
            Self::Seconds30 => "30s",
            Self::Minute1 => "1m",
            Self::Minutes5 => "5m",
            Self::Minutes15 => "15m",
            Self::Minutes30 => "30m",
            Self::Hour1 => "1h",
            Self::Hours4 => "4h",
            Self::Day1 => "1d",
        }
    }

    /// Returns the length of the interval in seconds.
    #[must_use]
    pub const fn seconds(self) -> u64 {
        match self {
            Self::Seconds15 => 15,
            Self::Seconds30 => 30,
            Self::Minute1 => 60,
            Self::Minutes5 => 300,
            Self::Minutes15 => 900,
            Self::Minutes30 => 1_800,
            Self::Hour1 => 3_600,
            Self::Hours4 => 14_400,
            Self::Day1 => 86_400,
        }
    }

    pub(crate) const fn nanoseconds(self) -> u64 {
        self.seconds() * NANOSECONDS_IN_SECOND
    }
}

impl FromStr for AperiodicInterval {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "15s" => Ok(Self::Seconds15),
            "30s" => Ok(Self::Seconds30),
            "1m" => Ok(Self::Minute1),
            "5m" => Ok(Self::Minutes5),
            "15m" => Ok(Self::Minutes15),
            "30m" => Ok(Self::Minutes30),
            "1h" => Ok(Self::Hour1),
            "4h" => Ok(Self::Hours4),
            "1d" => Ok(Self::Day1),
            _ => anyhow::bail!("Unsupported Aperiodic interval: {value}"),
        }
    }
}

fn provider_symbol(exchange: &str, symbol: &str) -> anyhow::Result<Cow<'static, str>> {
    if let Some(instrument) = AperiodicInstrument::find_provider(exchange, symbol) {
        return Ok(Cow::Borrowed(instrument.provider_symbol().1));
    }

    anyhow::ensure!(
        !symbol.is_empty()
            && symbol.chars().enumerate().all(|(index, ch)| {
                index < 64
                    && (ch.is_ascii_alphanumeric()
                        || !ch.is_ascii()
                        || (index > 0 && matches!(ch, ':' | '_' | '-' | '/' | '.')))
            }),
        "Invalid Aperiodic Atlas symbol",
    );
    Ok(Cow::Owned(symbol.to_string()))
}

const fn minimum_interval(dataset: AperiodicDataset) -> AperiodicInterval {
    match dataset {
        AperiodicDataset::Basis
        | AperiodicDataset::Funding
        | AperiodicDataset::OpenInterest
        | AperiodicDataset::DerivativePrice => AperiodicInterval::Minute1,
        AperiodicDataset::FlowIndices | AperiodicDataset::Positioning => {
            AperiodicInterval::Minutes15
        }
        _ => AperiodicInterval::Seconds15,
    }
}

pub(crate) fn exchange_name(value: &str) -> anyhow::Result<&'static str> {
    EXCHANGES
        .iter()
        .find_map(|&(_, name)| (name == value).then_some(name))
        .ok_or_else(|| anyhow::anyhow!("Unsupported Aperiodic exchange: {value}"))
}

pub(crate) fn exchange_by_id(id: u16) -> Option<&'static str> {
    EXCHANGES
        .iter()
        .find_map(|&(wire, name)| (wire == id).then_some(name))
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case::provider_symbol("perpetual-\u{5e01}\u{5b89}\u{4eba}\u{751f}-USDT:USDT")]
    #[case::punctuation("A:_.-/B")]
    #[case::minimum_length("A")]
    #[case::maximum_length(&"\u{5e01}".repeat(64))]
    fn test_preserves_valid_atlas_symbol(#[case] symbol: &str) {
        assert_eq!(provider_symbol("binance-futures", symbol).unwrap(), symbol);
    }

    #[rstest]
    #[case::empty("")]
    #[case::leading_separator(".BTC")]
    #[case::whitespace("BTC USDT")]
    #[case::unsupported_ascii("BTC*USDT")]
    #[case::over_limit(&"\u{5e01}".repeat(65))]
    fn test_rejects_invalid_atlas_symbol(#[case] symbol: &str) {
        assert_eq!(
            provider_symbol("binance-futures", symbol)
                .unwrap_err()
                .to_string(),
            "Invalid Aperiodic Atlas symbol",
        );
    }
}
