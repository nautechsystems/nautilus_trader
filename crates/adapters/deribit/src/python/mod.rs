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

//! Python bindings from `pyo3`.

#![expect(
    clippy::missing_errors_doc,
    reason = "errors documented on underlying Rust methods"
)]

pub mod config;
pub mod enums;
pub mod factories;
pub mod http;
pub mod urls;

use nautilus_common::factories::{ClientConfig, DataClientFactory, ExecutionClientFactory};
use nautilus_core::{
    python::{to_pyruntime_err, to_pyvalue_err},
    register_pyo3_constants,
};
use nautilus_model::data::ensure_rust_extractor_registered;
use nautilus_system::get_global_pyo3_registry;
use pyo3::prelude::*;

use crate::{
    common::consts::{DERIBIT, DERIBIT_CLIENT_ID, DERIBIT_VENUE},
    config::{DeribitDataClientConfig, DeribitExecutionClientConfig},
    data_types::{DeribitBookSummary, DeribitVolatilityIndex, register_deribit_custom_data},
    factories::{DeribitDataClientFactory, DeribitExecutionClientFactory},
};

#[expect(clippy::needless_pass_by_value)]
fn extract_deribit_data_factory(
    py: Python<'_>,
    factory: Py<PyAny>,
) -> PyResult<Box<dyn DataClientFactory>> {
    match factory.extract::<DeribitDataClientFactory>(py) {
        Ok(f) => Ok(Box::new(f)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract DeribitDataClientFactory: {e}"
        ))),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn extract_deribit_exec_factory(
    py: Python<'_>,
    factory: Py<PyAny>,
) -> PyResult<Box<dyn ExecutionClientFactory>> {
    match factory.extract::<DeribitExecutionClientFactory>(py) {
        Ok(f) => Ok(Box::new(f)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract DeribitExecutionClientFactory: {e}"
        ))),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn extract_deribit_data_config(
    py: Python<'_>,
    config: Py<PyAny>,
) -> PyResult<Box<dyn ClientConfig>> {
    match config.extract::<DeribitDataClientConfig>(py) {
        Ok(c) => Ok(Box::new(c)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract DeribitDataClientConfig: {e}"
        ))),
    }
}

#[expect(clippy::needless_pass_by_value)]
fn extract_deribit_exec_config(
    py: Python<'_>,
    config: Py<PyAny>,
) -> PyResult<Box<dyn ClientConfig>> {
    match config.extract::<DeribitExecutionClientConfig>(py) {
        Ok(c) => Ok(Box::new(c)),
        Err(e) => Err(to_pyvalue_err(format!(
            "Failed to extract DeribitExecutionClientConfig: {e}"
        ))),
    }
}

/// Registers Deribit custom data codecs and Python extractors.
///
/// Safe to call multiple times (idempotent).
///
/// # Errors
///
/// Returns an error if registering any Python extractor fails.
pub fn register_custom_data() -> PyResult<()> {
    register_deribit_custom_data();
    ensure_rust_extractor_registered::<DeribitVolatilityIndex>().map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<DeribitBookSummary>().map_err(to_pyruntime_err)?;
    Ok(())
}

/// Exposed through `nautilus_trader.adapters.deribit`.
///
/// # Errors
///
/// Returns an error if any bindings fail to register with the Python module.
#[pymodule]
pub fn deribit(_: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    register_pyo3_constants!(
        "nautilus_trader.adapters.deribit",
        m,
        DERIBIT,
        DERIBIT_CLIENT_ID = *DERIBIT_CLIENT_ID,
        DERIBIT_VENUE = *DERIBIT_VENUE,
    );
    m.add_class::<super::http::client::DeribitHttpClient>()?;
    m.add_class::<crate::common::enums::DeribitCurrency>()?;
    m.add_class::<crate::common::enums::DeribitProductType>()?;
    m.add_class::<crate::common::enums::DeribitEnvironment>()?;
    m.add_class::<DeribitVolatilityIndex>()?;
    m.add_class::<DeribitBookSummary>()?;
    m.add_class::<DeribitDataClientConfig>()?;
    m.add_class::<DeribitDataClientFactory>()?;
    m.add_class::<DeribitExecutionClientConfig>()?;
    m.add_class::<DeribitExecutionClientFactory>()?;
    m.add_function(wrap_pyfunction!(urls::py_get_deribit_http_base_url, m)?)?;
    m.add_function(wrap_pyfunction!(urls::py_get_deribit_ws_url, m)?)?;

    let registry = get_global_pyo3_registry();

    if let Err(e) =
        registry.register_factory_extractor(DERIBIT.to_string(), extract_deribit_data_factory)
    {
        return Err(to_pyruntime_err(format!(
            "Failed to register Deribit data factory extractor: {e}"
        )));
    }

    if let Err(e) =
        registry.register_exec_factory_extractor(DERIBIT.to_string(), extract_deribit_exec_factory)
    {
        return Err(to_pyruntime_err(format!(
            "Failed to register Deribit exec factory extractor: {e}"
        )));
    }

    if let Err(e) = registry.register_config_extractor(
        "DeribitDataClientConfig".to_string(),
        extract_deribit_data_config,
    ) {
        return Err(to_pyruntime_err(format!(
            "Failed to register Deribit data config extractor: {e}"
        )));
    }

    if let Err(e) = registry.register_config_extractor(
        "DeribitExecutionClientConfig".to_string(),
        extract_deribit_exec_config,
    ) {
        return Err(to_pyruntime_err(format!(
            "Failed to register Deribit exec config extractor: {e}"
        )));
    }

    register_custom_data()?;

    Ok(())
}
