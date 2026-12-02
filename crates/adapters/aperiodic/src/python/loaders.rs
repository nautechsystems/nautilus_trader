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

//! Python bindings for Aperiodic history.

use std::{num::NonZeroUsize, sync::Arc};

use jiff::civil::Date;
use nautilus_core::python::{to_pyruntime_err, to_pyvalue_err};
use nautilus_model::{data::DataType, identifiers::InstrumentId};
use pyo3::{IntoPyObjectExt, prelude::*, types::PyDict};
use serde::Serialize;

use super::data_types::fields_to_pydict;
use crate::{
    config::AperiodicDataClientConfig,
    data_types::AperiodicDataset,
    instruments::AperiodicInstrument,
    loaders::AperiodicDataLoader,
    series::{AperiodicChannel, AperiodicSeries},
};

#[derive(Debug)]
#[pyclass(
    name = "AperiodicDataLoader",
    module = "nautilus_trader.adapters.aperiodic",
    frozen
)]
#[pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.adapters.aperiodic")]
struct PyAperiodicDataLoader {
    inner: Arc<AperiodicDataLoader>,
}

#[pymethods]
#[pyo3_stub_gen::derive::gen_stub_pymethods]
impl PyAperiodicDataLoader {
    /// Discovers aggregate series and loads typed Aperiodic history.
    ///
    /// The loader reads `APERIODIC_API_KEY` at construction if the config omits the key.
    #[new]
    fn py_new(config: &AperiodicDataClientConfig) -> PyResult<Self> {
        let inner = AperiodicDataLoader::new(config).map_err(to_pyvalue_err)?;
        Ok(Self {
            inner: Arc::new(inner),
        })
    }

    /// Returns the provider catalog of datasets, fields, and live intervals.
    ///
    /// # Errors
    ///
    /// Returns an error if the request fails or exceeds the request deadline.
    #[pyo3(name = "catalog")]
    #[gen_stub(override_return_type(type_repr = "typing.Awaitable[dict[str, typing.Any]]", imports = ("typing",)))]
    fn py_catalog<'py>(&self, py: Python<'py>) -> PyResult<Bound<'py, PyAny>> {
        let loader = Arc::clone(&self.inner);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let value = loader.catalog().await.map_err(to_pyruntime_err)?;
            Python::attach(|py| value_to_pydict(py, &value))
        })
    }

    /// Returns Atlas symbols and asset classes for the specified provider exchange.
    ///
    /// # Errors
    ///
    /// Returns an error if the exchange is invalid or the request fails.
    #[pyo3(name = "symbols")]
    #[gen_stub(override_return_type(type_repr = "typing.Awaitable[dict[str, typing.Any]]", imports = ("typing",)))]
    fn py_symbols<'py>(&self, py: Python<'py>, exchange: String) -> PyResult<Bound<'py, PyAny>> {
        let loader = Arc::clone(&self.inner);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let value = loader.symbols(&exchange).await.map_err(to_pyruntime_err)?;
            Python::attach(|py| value_to_pydict(py, &value))
        })
    }

    /// Inspects the partitions and schema of an aggregate listing by inclusive UTC open dates.
    ///
    /// The response includes description fields when the provider supplies them.
    ///
    /// # Errors
    ///
    /// Returns an error if the dates are reversed or the listing request fails.
    #[pyo3(name = "describe")]
    #[gen_stub(override_return_type(type_repr = "typing.Awaitable[dict[str, typing.Any]]", imports = ("typing",)))]
    fn py_describe<'py>(
        &self,
        py: Python<'py>,
        series: &AperiodicSeries,
        start_date: &str,
        end_date: &str,
    ) -> PyResult<Bound<'py, PyAny>> {
        let start = start_date.parse::<Date>().map_err(to_pyvalue_err)?;
        let end = end_date.parse::<Date>().map_err(to_pyvalue_err)?;
        let loader = Arc::clone(&self.inner);
        let series = series.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let value = loader
                .describe(&series, start, end)
                .await
                .map_err(to_pyruntime_err)?;
            Python::attach(|py| value_to_pydict(py, &value))
        })
    }

    /// Loads a series in provider units across inclusive interval-close bounds in Unix nanoseconds.
    ///
    /// Rows become available at the modeled interval close. Fields without verified replay
    /// availability are available through `request_archive_fields`.
    ///
    /// # Errors
    ///
    /// Returns an error if the bounds, listing, or file contents are invalid, or retrieval fails.
    #[pyo3(name = "request_series", signature = (series, start, end, limit=None))]
    #[gen_stub(override_return_type(type_repr = "typing.Awaitable[list[nautilus_trader.model.CustomData]]", imports = ("typing", "nautilus_trader.model")))]
    fn py_request_series<'py>(
        &self,
        py: Python<'py>,
        series: &AperiodicSeries,
        start: u64,
        end: u64,
        limit: Option<usize>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let limit = limit
            .map(NonZeroUsize::try_from)
            .transpose()
            .map_err(to_pyvalue_err)?;
        let loader = Arc::clone(&self.inner);
        let series = series.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let rows = loader
                .request_series(&series, start.into(), end.into(), limit)
                .await
                .map_err(|e| to_pyruntime_err(format_args!("{e:#}")))?;
            Python::attach(|py| rows.into_py_any(py))
        })
    }

    /// Reads fields whose point-in-time availability is unverified.
    ///
    /// Bounds select inclusive interval closes in Unix nanoseconds. These observations support
    /// archive inspection and carry no replay availability timestamp.
    ///
    /// # Errors
    ///
    /// Returns an error if the bounds, listing, or file contents are invalid, or retrieval fails.
    #[pyo3(name = "request_archive_fields")]
    #[gen_stub(override_return_type(type_repr = "typing.Awaitable[list[tuple[int, dict[str, decimal.Decimal | int | float | None]]]]", imports = ("typing", "decimal")))]
    fn py_request_archive_fields<'py>(
        &self,
        py: Python<'py>,
        series: &AperiodicSeries,
        start: u64,
        end: u64,
    ) -> PyResult<Bound<'py, PyAny>> {
        let loader = Arc::clone(&self.inner);
        let series = series.clone();
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let rows = loader
                .request_archive_fields(&series, start.into(), end.into())
                .await
                .map_err(|e| to_pyruntime_err(format_args!("{e:#}")))?;
            Python::attach(|py| {
                let values = rows
                    .into_iter()
                    .map(|row| Ok((row.ts_event.as_u64(), fields_to_pydict(py, &row.fields)?)))
                    .collect::<PyResult<Vec<_>>>()?;
                values.into_py_any(py)
            })
        })
    }

    /// Returns rows ordered by their exclusive interval close, with both timestamps set to that close.
    ///
    /// `start` and `end` are inclusive interval-close bounds in Unix nanoseconds, at most
    /// 31 days apart. The listing uses UTC dates of the corresponding interval opens.
    /// The optional limit keeps the earliest matching rows after downloading and decoding
    /// all matching listed files.
    ///
    /// # Errors
    ///
    /// Returns an error if bounds are invalid, retrieval or conversion fails,
    /// or the 60-second deadline expires.
    #[pyo3(name = "request_history", signature = (dataset, instrument_id, start, end, limit=None))]
    #[gen_stub(override_return_type(type_repr = "typing.Awaitable[list[nautilus_trader.model.CustomData]]", imports = ("typing", "nautilus_trader.model")))]
    fn py_request_history<'py>(
        &self,
        py: Python<'py>,
        dataset: AperiodicDataset,
        instrument_id: InstrumentId,
        start: u64,
        end: u64,
        limit: Option<usize>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let instrument =
            AperiodicInstrument::from_instrument_id(instrument_id).map_err(to_pyvalue_err)?;
        let limit = limit
            .map(NonZeroUsize::try_from)
            .transpose()
            .map_err(to_pyvalue_err)?;
        let loader = Arc::clone(&self.inner);
        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let rows = loader
                .request_history(dataset, instrument, start.into(), end.into(), limit)
                .await
                .map_err(|e| to_pyruntime_err(format_args!("{e:#}")))?;
            Python::attach(|py| rows.into_py_any(py))
        })
    }
}

#[pymethods]
#[pyo3_stub_gen::derive::gen_stub_pymethods]
impl AperiodicChannel {
    /// Selects all symbols for an arrival-clock WebSocket channel.
    #[new]
    fn py_new(dataset: AperiodicDataset, exchange: &str, interval: &str) -> PyResult<Self> {
        let interval = interval.parse().map_err(to_pyvalue_err)?;
        Self::new(dataset, exchange, interval).map_err(to_pyvalue_err)
    }

    /// Returns the live subscription identity. Rows retain their exact-series data types.
    #[pyo3(name = "data_type")]
    fn py_data_type(&self) -> DataType {
        self.data_type()
    }
}

#[pymethods]
#[pyo3_stub_gen::derive::gen_stub_pymethods]
impl AperiodicSeries {
    /// A provider series identified by its dataset, venue, Atlas symbol, interval, and clock.
    #[new]
    fn py_new(
        dataset: AperiodicDataset,
        exchange: &str,
        symbol: &str,
        interval: &str,
        clock: &str,
    ) -> PyResult<Self> {
        let interval = interval.parse().map_err(to_pyvalue_err)?;
        let clock = clock.parse().map_err(to_pyvalue_err)?;
        Self::new(dataset, exchange, symbol, interval, clock).map_err(to_pyvalue_err)
    }

    /// Returns the custom data identity for history and live subscriptions.
    #[pyo3(name = "data_type")]
    fn py_data_type(&self) -> DataType {
        self.data_type()
    }
}

fn value_to_pydict(py: Python<'_>, value: &impl Serialize) -> PyResult<Py<PyDict>> {
    let value = serde_json::to_string(value).map_err(to_pyvalue_err)?;
    let kwargs = PyDict::new(py);
    kwargs.set_item("parse_float", py.import("decimal")?.getattr("Decimal")?)?;
    py.import("json")?
        .call_method("loads", (value,), Some(&kwargs))?
        .extract()
        .map_err(Into::into)
}

pub(super) fn register(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<PyAperiodicDataLoader>()?;
    m.add_class::<AperiodicChannel>()?;
    m.add_class::<AperiodicSeries>()
}
