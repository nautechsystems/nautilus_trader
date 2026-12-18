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

//! Python bindings for the Interactive Brokers historical data client.

use ibapi::contracts::Contract;
use jiff::Timestamp;
use nautilus_common::live::block_on_nautilus_with;
use nautilus_core::python::{to_pyruntime_err, to_pyvalue_err};
use nautilus_model::{
    data::{Bar, Data},
    identifiers::InstrumentId,
    instruments::any::InstrumentAny,
    python::{data::data_to_pyobject, instruments::instrument_any_to_pyobject},
};
use pyo3::{prelude::*, types::PyList};

use crate::{
    common::enums::{IbHistoricalTickType, IbHistoricalWhatToShow},
    config::InteractiveBrokersDataClientConfig,
    historical::HistoricalInteractiveBrokersClient,
    providers::instruments::InteractiveBrokersInstrumentProvider,
    python::conversion::py_list_to_contracts,
};

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl HistoricalInteractiveBrokersClient {
    #[new]
    #[gen_stub(override_return_type(type_repr = "typing.Self", imports = ("typing",)))]
    fn py_new(
        instrument_provider: InteractiveBrokersInstrumentProvider,
        config: InteractiveBrokersDataClientConfig,
    ) -> PyResult<Self> {
        block_on_nautilus_with(move || Self::connect_with_provider(instrument_provider, config))
            .map_err(to_pyruntime_err)
    }

    fn __repr__(&self) -> String {
        format!("{self:?}")
    }

    /// Request historical bars.
    ///
    /// `timeout` is in seconds and covers all pages of one instrument request.
    /// Increase it for longer requests. The default is 60 seconds.
    /// The limit applies separately to each bar specification.
    ///
    /// # Continuous futures
    ///
    /// Continuous futures (`CONTFUT`) reject an explicit end date/time with IB
    /// error 10339. With a start and no duration, the request runs from the start
    /// to the current time and keeps bars up to `end_date_time`. A duration
    /// request ends at the current time and can return later bars. The client
    /// logs a warning if `end_date_time` is more than one second in the past.
    /// `what_to_show` overrides the source for these bars. Use a `LAST` specification for
    /// volatility ratios with zero traded volume.
    #[pyo3(signature = (bar_specifications, end_date_time, start_date_time=None, duration=None, contracts=None, instrument_ids=None, use_rth=true, timeout=60, what_to_show=None))]
    #[pyo3(name = "request_bars")]
    #[allow(clippy::too_many_arguments)]
    fn py_request_bars<'py>(
        &self,
        py: Python<'py>,
        bar_specifications: Vec<String>,
        end_date_time: Timestamp,
        start_date_time: Option<Timestamp>,
        duration: Option<String>,
        contracts: Option<&Bound<'py, PyList>>,
        instrument_ids: Option<Vec<InstrumentId>>,
        use_rth: bool,
        timeout: u64,
        what_to_show: Option<IbHistoricalWhatToShow>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();
        let bar_specs = bar_specifications;
        let duration_str = duration;

        // Convert Python contracts list to Rust Contracts
        let contracts_vec: Option<Vec<Contract>> = if let Some(py_contracts) = contracts {
            match py_list_to_contracts(py_contracts) {
                Ok(contracts) => Some(contracts),
                Err(e) => {
                    return Err(to_pyvalue_err(format!("Failed to convert contracts: {e}")));
                }
            }
        } else {
            None
        };

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            // Convert Vec<String> to Vec<&str> for the request
            let bar_specs_refs: Vec<&str> = bar_specs.iter().map(|s| s.as_str()).collect();
            let bars: Vec<Bar> = client
                .request_bars_with_what_to_show(
                    bar_specs_refs,
                    end_date_time,
                    start_date_time,
                    duration_str.as_deref(),
                    contracts_vec,
                    instrument_ids,
                    use_rth,
                    timeout,
                    what_to_show,
                )
                .await
                .map_err(to_pyruntime_err)?;
            // Convert bars to Python objects
            Ok(bars)
        })
    }

    /// Request historical ticks (quotes or trades).
    ///
    /// `timeout` is in seconds and covers all pages of one instrument request.
    /// Increase it for longer requests. The default is 60 seconds.
    #[pyo3(signature = (tick_type, start_date_time, end_date_time, contracts=None, instrument_ids=None, use_rth=true, timeout=60, limit=0))]
    #[pyo3(name = "request_ticks")]
    #[allow(clippy::too_many_arguments)]
    fn py_request_ticks<'py>(
        &self,
        py: Python<'py>,
        tick_type: IbHistoricalTickType,
        start_date_time: Timestamp,
        end_date_time: Timestamp,
        contracts: Option<&Bound<'py, PyList>>,
        instrument_ids: Option<Vec<InstrumentId>>,
        use_rth: bool,
        timeout: u64,
        limit: usize,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        // Convert Python contracts list to Rust Contracts
        let contracts_vec: Option<Vec<Contract>> = if let Some(py_contracts) = contracts {
            match py_list_to_contracts(py_contracts) {
                Ok(contracts) => Some(contracts),
                Err(e) => {
                    return Err(to_pyvalue_err(format!("Failed to convert contracts: {e}")));
                }
            }
        } else {
            None
        };

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let data_vec: Vec<Data> = client
                .request_ticks(
                    tick_type,
                    start_date_time,
                    end_date_time,
                    contracts_vec,
                    instrument_ids,
                    use_rth,
                    timeout,
                    limit,
                )
                .await
                .map_err(to_pyruntime_err)?;
            // Convert Data values to native Python objects.
            Python::attach(|py| -> PyResult<Py<PyList>> {
                let py_list = PyList::empty(py);
                for data in data_vec {
                    let py_obj = data_to_pyobject(py, data)?;
                    py_list.append(py_obj)?;
                }

                Ok(py_list.into())
            })
        })
    }

    /// Request instruments.
    #[pyo3(signature = (instrument_ids=None, contracts=None))]
    #[pyo3(name = "request_instruments")]
    fn py_request_instruments<'py>(
        &self,
        py: Python<'py>,
        instrument_ids: Option<Vec<InstrumentId>>,
        contracts: Option<&Bound<'py, PyList>>,
    ) -> PyResult<Bound<'py, PyAny>> {
        let client = self.clone();

        // Convert Python contracts list to Rust Contracts
        let contracts_vec: Option<Vec<Contract>> = if let Some(py_contracts) = contracts {
            match py_list_to_contracts(py_contracts) {
                Ok(contracts) => Some(contracts),
                Err(e) => {
                    return Err(to_pyvalue_err(format!("Failed to convert contracts: {e}")));
                }
            }
        } else {
            None
        };

        pyo3_async_runtimes::tokio::future_into_py(py, async move {
            let instruments: Vec<InstrumentAny> = client
                .request_instruments(instrument_ids, contracts_vec)
                .await
                .map_err(to_pyruntime_err)?;
            // Convert instruments to Python objects
            Python::attach(|py| -> PyResult<Py<PyList>> {
                let py_list = PyList::empty(py);

                for instrument in instruments {
                    let py_obj =
                        instrument_any_to_pyobject(py, instrument).map_err(to_pyruntime_err)?;
                    py_list.append(py_obj)?;
                }

                Ok(py_list.into())
            })
        })
    }
}
