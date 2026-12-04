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

//! Python bindings for Aperiodic custom data.

use std::collections::BTreeMap;

use nautilus_core::python::to_pyvalue_err;
use nautilus_model::{data::DataType, identifiers::InstrumentId};
use pyo3::{IntoPyObjectExt, prelude::*, types::PyDict};
use rust_decimal::Decimal;

use crate::{
    data_types::{
        AperiodicAggregate, AperiodicDataset, AperiodicFlow, AperiodicOhlcv, AperiodicRowSource,
        AperiodicValue,
    },
    instruments::AperiodicInstrument,
};

#[pymethods]
#[pyo3_stub_gen::derive::gen_stub_pymethods]
impl AperiodicDataset {
    /// Returns the custom data identity for this series.
    ///
    /// Uses the arrival clock and the shortest supported interval of 1 minute or longer.
    /// The original BTCUSDT OHLCV and flow identities retain their existing metadata.
    #[pyo3(name = "data_type")]
    fn py_data_type(&self, instrument_id: InstrumentId) -> PyResult<DataType> {
        let instrument =
            AperiodicInstrument::from_instrument_id(instrument_id).map_err(to_pyvalue_err)?;
        Ok(self.data_type(instrument))
    }
}

#[pymethods]
#[pyo3_stub_gen::derive::gen_stub_pymethods]
impl AperiodicOhlcv {
    #[getter]
    const fn instrument_id(&self) -> InstrumentId {
        self.instrument_id
    }

    #[getter]
    const fn open(&self) -> Decimal {
        self.open
    }

    #[getter]
    const fn high(&self) -> Decimal {
        self.high
    }

    #[getter]
    const fn low(&self) -> Decimal {
        self.low
    }

    #[getter]
    const fn close(&self) -> Decimal {
        self.close
    }

    #[getter]
    const fn volume(&self) -> Decimal {
        self.volume
    }

    #[getter]
    const fn volume_notional(&self) -> Decimal {
        self.volume_notional
    }

    /// Transport provenance for this interval.
    #[getter]
    const fn source(&self) -> AperiodicRowSource {
        self.source
    }

    /// Exclusive interval close.
    #[getter]
    #[pyo3(name = "ts_event")]
    fn py_ts_event(&self) -> u64 {
        self.ts_event.as_u64()
    }

    /// Receipt time for live data or interval close for history.
    #[getter]
    #[pyo3(name = "ts_init")]
    fn py_ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }
}

#[pymethods]
#[pyo3_stub_gen::derive::gen_stub_pymethods]
impl AperiodicFlow {
    #[getter]
    const fn instrument_id(&self) -> InstrumentId {
        self.instrument_id
    }

    #[getter]
    const fn taker_buy_volume(&self) -> Decimal {
        self.taker_buy_volume
    }

    #[getter]
    const fn taker_sell_volume(&self) -> Decimal {
        self.taker_sell_volume
    }

    #[getter]
    const fn taker_buy_count(&self) -> u32 {
        self.taker_buy_count
    }

    #[getter]
    const fn taker_sell_count(&self) -> u32 {
        self.taker_sell_count
    }

    #[getter]
    const fn volume_delta(&self) -> Decimal {
        self.volume_delta
    }

    #[getter]
    const fn volume_delta_notional(&self) -> Decimal {
        self.volume_delta_notional
    }

    #[getter]
    const fn flow_entropy(&self) -> f64 {
        self.flow_entropy
    }

    #[getter]
    const fn flow_toxicity_score(&self) -> Option<f64> {
        self.flow_toxicity_score
    }

    #[getter]
    const fn taker_buy_sell_ratio(&self) -> f64 {
        self.taker_buy_sell_ratio
    }

    #[getter]
    const fn taker_buy_sell_count_ratio(&self) -> f64 {
        self.taker_buy_sell_count_ratio
    }

    #[getter]
    const fn taker_buy_sell_percentage(&self) -> f64 {
        self.taker_buy_sell_percentage
    }

    #[getter]
    const fn taker_buy_sell_count_percentage(&self) -> f64 {
        self.taker_buy_sell_count_percentage
    }

    #[getter]
    const fn taker_buy_small_order_volume(&self) -> Decimal {
        self.taker_buy_small_order_volume
    }

    #[getter]
    const fn taker_buy_small_order_count(&self) -> u32 {
        self.taker_buy_small_order_count
    }

    #[getter]
    const fn taker_buy_medium_order_volume(&self) -> Decimal {
        self.taker_buy_medium_order_volume
    }

    #[getter]
    const fn taker_buy_medium_order_count(&self) -> u32 {
        self.taker_buy_medium_order_count
    }

    #[getter]
    const fn taker_buy_large_order_volume(&self) -> Decimal {
        self.taker_buy_large_order_volume
    }

    #[getter]
    const fn taker_buy_large_order_count(&self) -> u32 {
        self.taker_buy_large_order_count
    }

    #[getter]
    const fn taker_sell_small_order_volume(&self) -> Decimal {
        self.taker_sell_small_order_volume
    }

    #[getter]
    const fn taker_sell_small_order_count(&self) -> u32 {
        self.taker_sell_small_order_count
    }

    #[getter]
    const fn taker_sell_medium_order_volume(&self) -> Decimal {
        self.taker_sell_medium_order_volume
    }

    #[getter]
    const fn taker_sell_medium_order_count(&self) -> u32 {
        self.taker_sell_medium_order_count
    }

    #[getter]
    const fn taker_sell_large_order_volume(&self) -> Decimal {
        self.taker_sell_large_order_volume
    }

    #[getter]
    const fn taker_sell_large_order_count(&self) -> u32 {
        self.taker_sell_large_order_count
    }

    #[getter]
    const fn taker_buy_small_order_percentage(&self) -> f64 {
        self.taker_buy_small_order_percentage
    }

    #[getter]
    const fn taker_buy_medium_order_percentage(&self) -> f64 {
        self.taker_buy_medium_order_percentage
    }

    #[getter]
    const fn taker_buy_large_order_percentage(&self) -> f64 {
        self.taker_buy_large_order_percentage
    }

    #[getter]
    const fn taker_sell_small_order_percentage(&self) -> f64 {
        self.taker_sell_small_order_percentage
    }

    #[getter]
    const fn taker_sell_medium_order_percentage(&self) -> f64 {
        self.taker_sell_medium_order_percentage
    }

    #[getter]
    const fn taker_sell_large_order_percentage(&self) -> f64 {
        self.taker_sell_large_order_percentage
    }

    #[getter]
    const fn taker_buy_small_order_count_percentage(&self) -> f64 {
        self.taker_buy_small_order_count_percentage
    }

    #[getter]
    const fn taker_buy_medium_order_count_percentage(&self) -> f64 {
        self.taker_buy_medium_order_count_percentage
    }

    #[getter]
    const fn taker_buy_large_order_count_percentage(&self) -> f64 {
        self.taker_buy_large_order_count_percentage
    }

    #[getter]
    const fn taker_sell_small_order_count_percentage(&self) -> f64 {
        self.taker_sell_small_order_count_percentage
    }

    #[getter]
    const fn taker_sell_medium_order_count_percentage(&self) -> f64 {
        self.taker_sell_medium_order_count_percentage
    }

    #[getter]
    const fn taker_sell_large_order_count_percentage(&self) -> f64 {
        self.taker_sell_large_order_count_percentage
    }

    /// Transport provenance for this interval.
    #[getter]
    const fn source(&self) -> AperiodicRowSource {
        self.source
    }

    /// Exclusive interval close.
    #[getter]
    #[pyo3(name = "ts_event")]
    fn py_ts_event(&self) -> u64 {
        self.ts_event.as_u64()
    }

    /// Receipt time for live data or interval close for history.
    #[getter]
    #[pyo3(name = "ts_init")]
    fn py_ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }
}

#[pymethods]
#[pyo3_stub_gen::derive::gen_stub_pymethods]
impl AperiodicAggregate {
    #[getter]
    const fn instrument_id(&self) -> Option<InstrumentId> {
        self.instrument_id
    }

    /// Present fields, including explicitly null observations.
    #[getter]
    #[gen_stub(override_return_type(type_repr = "dict[str, decimal.Decimal | int | float | None]", imports = ("decimal",)))]
    fn fields(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        fields_to_pydict(py, &self.fields)
    }

    /// Inclusive interval open in Unix nanoseconds.
    #[getter]
    fn ts_open(&self) -> u64 {
        self.ts_open.as_u64()
    }

    /// Delivery source of the interval.
    #[getter]
    const fn source(&self) -> AperiodicRowSource {
        self.source
    }

    /// Exclusive interval close in Unix nanoseconds.
    #[getter]
    fn ts_event(&self) -> u64 {
        self.ts_event.as_u64()
    }

    /// Live receipt time or modeled historical availability in Unix nanoseconds.
    #[getter]
    fn ts_init(&self) -> u64 {
        self.ts_init.as_u64()
    }
}

pub(super) fn fields_to_pydict(
    py: Python<'_>,
    fields: &BTreeMap<String, Option<AperiodicValue>>,
) -> PyResult<Py<PyDict>> {
    let dict = PyDict::new(py);

    for (name, value) in fields {
        let value = match value {
            Some(AperiodicValue::Decimal(value)) => value.into_py_any(py)?,
            Some(AperiodicValue::Integer(value)) => value.into_py_any(py)?,
            Some(AperiodicValue::Float(value)) => value.into_py_any(py)?,
            None => py.None(),
        };

        dict.set_item(name, value)?;
    }

    Ok(dict.unbind())
}
