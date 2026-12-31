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

//! Python bindings from [PyO3](https://pyo3.rs).

mod config;
mod factories;
mod news;

use nautilus_common::factories::{ClientConfig, DataClientFactory};
use nautilus_core::python::{to_pyruntime_err, to_pyvalue_err};
use nautilus_model::data::{
    CustomDataTrait, ensure_custom_data_json_registered, ensure_py_extractor_registered,
    ensure_rust_extractor_registered, get_rust_extractor,
};
use nautilus_system::get_global_pyo3_registry;
use pyo3::prelude::*;

use crate::{
    config::GridNewsDataClientConfig,
    factories::GridNewsDataClientFactory,
    news::{GridNewsEvent, GridNewsSource},
};

/// Registers `GridNews` custom data codecs and Python extractors.
///
/// Safe to call multiple times (idempotent).
///
/// # Errors
///
/// Returns an error if registering any custom data codec or extractor fails.
pub fn register_custom_data() -> PyResult<()> {
    ensure_custom_data_json_registered::<GridNewsEvent>().map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<GridNewsEvent>().map_err(to_pyruntime_err)?;
    let type_name = GridNewsEvent::type_name_static();
    if let Some(extractor) = get_rust_extractor(type_name) {
        ensure_py_extractor_registered(type_name, extractor).map_err(to_pyruntime_err)?;
    }

    Ok(())
}

/// `GridNews` Python module exposed as `nautilus_trader._libnautilus.gridnews`.
///
/// # Errors
///
/// Returns an error if adding a class or registering an extractor fails.
#[pymodule]
pub fn gridnews(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<GridNewsDataClientConfig>()?;
    m.add_class::<GridNewsDataClientFactory>()?;
    m.add_class::<GridNewsEvent>()?;
    m.add_class::<GridNewsSource>()?;

    register_custom_data()?;

    let registry = get_global_pyo3_registry();
    let factory = GridNewsDataClientFactory;
    registry
        .register_factory_extractor(factory.name().to_string(), extract_data_factory)
        .map_err(to_pyruntime_err)?;
    registry
        .register_config_extractor(factory.config_type().to_string(), extract_data_config)
        .map_err(to_pyruntime_err)?;

    Ok(())
}

#[expect(clippy::needless_pass_by_value)]
fn extract_data_factory(
    py: Python<'_>,
    factory: Py<PyAny>,
) -> PyResult<Box<dyn DataClientFactory>> {
    let factory = factory
        .extract::<GridNewsDataClientFactory>(py)
        .map_err(to_pyvalue_err)?;
    Ok(Box::new(factory))
}

#[expect(clippy::needless_pass_by_value)]
fn extract_data_config(py: Python<'_>, config: Py<PyAny>) -> PyResult<Box<dyn ClientConfig>> {
    let config = config
        .extract::<GridNewsDataClientConfig>(py)
        .map_err(to_pyvalue_err)?;
    Ok(Box::new(config))
}
