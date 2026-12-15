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

//! Custom data and identities for Aperiodic aggregate series.

use std::{any::Any, collections::BTreeMap, sync::Arc};

use jiff::{civil::Date, tz::TimeZone};
use nautilus_core::{DurationNanos, Params, UnixNanos};
#[cfg(feature = "python")]
use nautilus_model::data::custom::clone_pyclass_to_pyobject;
use nautilus_model::{
    data::{CustomDataTrait, DataType, HasTsInit},
    identifiers::InstrumentId,
};
#[cfg(feature = "python")]
use pyo3::prelude::*;
use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::{
    series::{AperiodicClock, AperiodicInterval, AperiodicSeries},
    symbol::AperiodicInstrument,
};

pub(crate) const INTERVAL: &str = AperiodicInterval::Minute1.as_str();
pub(crate) const TIMESTAMP_TYPE: &str = AperiodicClock::Arrival.as_str();

pub(crate) fn interval_open(
    open_micros: i64,
    interval: AperiodicInterval,
) -> anyhow::Result<UnixNanos> {
    let open = UnixNanos::from_micros_checked(open_micros)
        .ok_or_else(|| anyhow::anyhow!("Aperiodic interval open is out of range"))?;
    anyhow::ensure!(
        u64::from(open).is_multiple_of(interval.nanoseconds()),
        "Unaligned Aperiodic interval open",
    );
    Ok(open)
}

pub(crate) fn interval_close(
    open: UnixNanos,
    interval: AperiodicInterval,
) -> anyhow::Result<UnixNanos> {
    open.checked_add(DurationNanos::from_secs(interval.seconds()))
        .ok_or_else(|| anyhow::anyhow!("Aperiodic interval close is out of range"))
}

pub(crate) fn utc_date(time: UnixNanos) -> Date {
    time.to_datetime_utc().to_zoned(TimeZone::UTC).date()
}

/// A supported Aperiodic dataset.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.aperiodic")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.aperiodic",
        frozen,
        eq,
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum AperiodicDataset {
    /// Open, high, low, close, and volume.
    Ohlcv,
    /// Taker activity and order-flow aggregates.
    Flow,
    TradeSize,
    Range,
    Impact,
    Updownticks,
    RunStructure,
    Returns,
    Slippage,
    Basis,
    Funding,
    OpenInterest,
    DerivativePrice,
    Vtwap,
    L1Price,
    L1Imbalance,
    L1Liquidity,
    L2Imbalance,
    L2Liquidity,
    FlowIndices,
    Positioning,
}

impl AperiodicDataset {
    /// Returns the dataset name used by the REST API and WebSocket.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Ohlcv => "ohlcv",
            Self::Flow => "flow",
            Self::TradeSize => "trade_size",
            Self::Range => "range",
            Self::Impact => "impact",
            Self::Updownticks => "updownticks",
            Self::RunStructure => "run_structure",
            Self::Returns => "returns",
            Self::Slippage => "slippage",
            Self::Basis => "basis",
            Self::Funding => "funding",
            Self::OpenInterest => "open_interest",
            Self::DerivativePrice => "derivative_price",
            Self::Vtwap => "vtwap",
            Self::L1Price => "l1_price",
            Self::L1Imbalance => "l1_imbalance",
            Self::L1Liquidity => "l1_liquidity",
            Self::L2Imbalance => "l2_imbalance",
            Self::L2Liquidity => "l2_liquidity",
            Self::FlowIndices => "flow_indices",
            Self::Positioning => "positioning",
        }
    }

    pub(crate) const CATALOG: [Self; 21] = [
        Self::Ohlcv,
        Self::Flow,
        Self::TradeSize,
        Self::Range,
        Self::Impact,
        Self::Updownticks,
        Self::RunStructure,
        Self::Returns,
        Self::Slippage,
        Self::Basis,
        Self::Funding,
        Self::OpenInterest,
        Self::DerivativePrice,
        Self::Vtwap,
        Self::L1Price,
        Self::L1Imbalance,
        Self::L1Liquidity,
        Self::L2Imbalance,
        Self::L2Liquidity,
        Self::FlowIndices,
        Self::Positioning,
    ];

    /// Returns the custom data identity for this series.
    ///
    /// Uses the arrival clock and the shortest supported interval of 1 minute or longer.
    /// The original BTCUSDT OHLCV and flow identities retain their existing metadata.
    #[must_use]
    pub fn data_type(self, instrument: AperiodicInstrument) -> DataType {
        if instrument != AperiodicInstrument::BinanceBtcUsdt {
            return AperiodicSeries::from_instrument(self, instrument).data_type();
        }

        let type_name = match self {
            Self::Ohlcv => AperiodicOhlcv::type_name_static(),
            Self::Flow => AperiodicFlow::type_name_static(),
            _ => return AperiodicSeries::from_instrument(self, instrument).data_type(),
        };

        let metadata = Params::new(
            [
                ("interval".to_string(), Value::from(INTERVAL)),
                ("timestamp_type".to_string(), Value::from(TIMESTAMP_TYPE)),
            ]
            .into(),
        );

        DataType::new(
            type_name,
            Some(metadata),
            Some(instrument.instrument_id().to_string()),
        )
    }
}

impl std::str::FromStr for AperiodicDataset {
    type Err = anyhow::Error;

    fn from_str(name: &str) -> Result<Self, Self::Err> {
        Self::CATALOG
            .into_iter()
            .find(|dataset| dataset.name() == name)
            .ok_or_else(|| anyhow::anyhow!("Unsupported Aperiodic dataset: {name}"))
    }
}

/// Delivery source of a closed Aperiodic interval.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.adapters.aperiodic")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        module = "nautilus_trader.adapters.aperiodic",
        frozen,
        eq,
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE"
    )
)]
pub enum AperiodicRowSource {
    /// A row serialized before delivery sources were recorded.
    #[default]
    Unspecified,
    /// Explicit Parquet history request.
    History,
    /// Best-effort latest closed row sent on subscription.
    Snapshot,
    /// Retained WebSocket replay row.
    Replay,
    /// WebSocket live row, including one buffered during replay.
    Live,
    /// Parquet row retrieved during reconnect recovery.
    RestRecovery,
}

/// A closed 1-minute candle with base volume and quote notional.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.aperiodic", frozen, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.aperiodic")
)]
pub struct AperiodicOhlcv {
    pub instrument_id: InstrumentId,
    pub open: Decimal,
    pub high: Decimal,
    pub low: Decimal,
    pub close: Decimal,
    pub volume: Decimal,
    pub volume_notional: Decimal,
    /// Exclusive interval close.
    pub ts_event: UnixNanos,
    /// Receipt time for live data or interval close for history.
    pub ts_init: UnixNanos,
    /// Transport provenance for this interval.
    #[serde(default)]
    pub source: AperiodicRowSource,
}

/// Closed 1-minute taker flow with quote notionals and trade counts.
///
/// `volume_delta` is in base currency. Percentage fields are fractions.
/// Order size buckets use quote notional thresholds of 100 and 1,000 USDT.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.aperiodic", frozen, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.aperiodic")
)]
pub struct AperiodicFlow {
    pub instrument_id: InstrumentId,
    pub taker_buy_volume: Decimal,
    pub taker_sell_volume: Decimal,
    pub taker_buy_count: u32,
    pub taker_sell_count: u32,
    pub volume_delta: Decimal,
    pub volume_delta_notional: Decimal,
    pub flow_entropy: f64,
    pub flow_toxicity_score: Option<f64>,
    pub taker_buy_sell_ratio: f64,
    pub taker_buy_sell_count_ratio: f64,
    pub taker_buy_sell_percentage: f64,
    pub taker_buy_sell_count_percentage: f64,
    pub taker_buy_small_order_volume: Decimal,
    pub taker_buy_small_order_count: u32,
    pub taker_buy_medium_order_volume: Decimal,
    pub taker_buy_medium_order_count: u32,
    pub taker_buy_large_order_volume: Decimal,
    pub taker_buy_large_order_count: u32,
    pub taker_sell_small_order_volume: Decimal,
    pub taker_sell_small_order_count: u32,
    pub taker_sell_medium_order_volume: Decimal,
    pub taker_sell_medium_order_count: u32,
    pub taker_sell_large_order_volume: Decimal,
    pub taker_sell_large_order_count: u32,
    pub taker_buy_small_order_percentage: f64,
    pub taker_buy_medium_order_percentage: f64,
    pub taker_buy_large_order_percentage: f64,
    pub taker_sell_small_order_percentage: f64,
    pub taker_sell_medium_order_percentage: f64,
    pub taker_sell_large_order_percentage: f64,
    pub taker_buy_small_order_count_percentage: f64,
    pub taker_buy_medium_order_count_percentage: f64,
    pub taker_buy_large_order_count_percentage: f64,
    pub taker_sell_small_order_count_percentage: f64,
    pub taker_sell_medium_order_count_percentage: f64,
    pub taker_sell_large_order_count_percentage: f64,
    /// Exclusive interval close.
    pub ts_event: UnixNanos,
    /// Receipt time for live data or interval close for history.
    pub ts_init: UnixNanos,
    /// Transport provenance for this interval.
    #[serde(default)]
    pub source: AperiodicRowSource,
}

/// A typed value in an aggregate row.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub enum AperiodicValue {
    /// A price, quantity, or notional in provider units.
    Decimal(Decimal),
    /// A count or integer duration.
    Integer(i64),
    /// A continuous metric.
    Float(f64),
}

/// An aggregate row in provider units, with source interval and availability timestamps.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(module = "nautilus_trader.adapters.aperiodic", frozen, from_py_object)
)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.aperiodic")
)]
pub struct AperiodicAggregate {
    /// Verified native ID, when one is available for the series.
    pub instrument_id: Option<InstrumentId>,
    /// Present fields, including explicitly null observations.
    pub fields: BTreeMap<String, Option<AperiodicValue>>,
    /// Inclusive interval open.
    pub ts_open: UnixNanos,
    /// Exclusive interval close.
    pub ts_event: UnixNanos,
    /// Client receipt time for live data or modeled availability for historical data.
    pub ts_init: UnixNanos,
    /// Transport provenance for this interval.
    #[serde(default)]
    pub source: AperiodicRowSource,
}

macro_rules! impl_custom_data {
    ($($data:ident),+ $(,)?) => {
        pub(crate) fn recovered_row(
            data: &dyn CustomDataTrait,
            receipt: UnixNanos,
        ) -> anyhow::Result<Arc<dyn CustomDataTrait>> {
            $(
                if let Some(row) = data.as_any().downcast_ref::<$data>() {
                    let mut row = row.clone();
                    row.source = AperiodicRowSource::RestRecovery;
                    row.ts_init = receipt;
                    return Ok(Arc::new(row));
                }
            )+
            anyhow::bail!("Unexpected Aperiodic history payload")
        }

        $(
            impl HasTsInit for $data {
                fn ts_init(&self) -> UnixNanos {
                    self.ts_init
                }
            }

            impl CustomDataTrait for $data {
                fn type_name(&self) -> &'static str {
                    Self::type_name_static()
                }

                fn as_any(&self) -> &dyn Any {
                    self
                }

                fn ts_event(&self) -> UnixNanos {
                    self.ts_event
                }

                fn to_json(&self) -> anyhow::Result<String> {
                    Ok(serde_json::to_string(self)?)
                }

                fn clone_arc(&self) -> Arc<dyn CustomDataTrait> {
                    Arc::new(self.clone())
                }

                fn eq_arc(&self, other: &dyn CustomDataTrait) -> bool {
                    other.as_any().downcast_ref::<Self>() == Some(self)
                }

                #[cfg(feature = "python")]
                fn to_pyobject(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
                    clone_pyclass_to_pyobject(self, py)
                }

                fn type_name_static() -> &'static str {
                    stringify!($data)
                }

                fn from_json(value: Value) -> anyhow::Result<Arc<dyn CustomDataTrait>> {
                    let data: Self = serde_json::from_value(value)?;
                    Ok(Arc::new(data))
                }
            }
        )+
    };
}

impl_custom_data!(AperiodicOhlcv, AperiodicFlow, AperiodicAggregate);

#[cfg(test)]
mod tests {
    use rstest::rstest;
    use serde_json::json;

    use super::*;

    #[rstest]
    #[case(AperiodicDataset::Ohlcv, "AperiodicOhlcv")]
    #[case(AperiodicDataset::Flow, "AperiodicFlow")]
    fn test_data_type_identity(#[case] dataset: AperiodicDataset, #[case] type_name: &str) {
        let id = InstrumentId::from("BTCUSDT-PERP.BINANCE");
        let instrument = AperiodicInstrument::from_instrument_id(id).unwrap();
        let data_type = dataset.data_type(instrument);

        assert_eq!(data_type.type_name(), type_name);
        assert_eq!(data_type.identifier(), Some("BTCUSDT-PERP.BINANCE"));
        assert_eq!(
            serde_json::to_value(data_type.metadata()).unwrap(),
            json!({"interval": "1m", "timestamp_type": "true"}),
        );
        assert_eq!(
            dataset.data_type(
                AperiodicInstrument::from_provider("binance-futures", "perpetual-BTC-USDT:USDT")
                    .unwrap(),
            ),
            data_type,
        );
    }
}
