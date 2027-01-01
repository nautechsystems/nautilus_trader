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

//! Python bindings from [PyO3](https://pyo3.rs).

mod config;
mod data_types;
mod factories;
mod loaders;

#[cfg(test)]
mod tests;

use nautilus_common::factories::{ClientConfig, DataClientFactory};
use nautilus_core::python::{to_pyruntime_err, to_pyvalue_err};
use nautilus_model::data::{
    CustomDataTrait, ensure_custom_data_json_registered, ensure_py_extractor_registered,
    ensure_rust_extractor_registered, get_rust_extractor,
};
use nautilus_system::get_global_pyo3_registry;
use pyo3::prelude::*;

use crate::{
    config::AperiodicDataClientConfig,
    data_types::{
        AperiodicAggregate, AperiodicDataset, AperiodicFlow, AperiodicOhlcv, AperiodicRowSource,
    },
    factories::AperiodicDataClientFactory,
};

/// Registers Aperiodic custom data codecs and Python extractors.
///
/// Safe to call multiple times (idempotent).
///
/// # Errors
///
/// Returns an error if registering any custom data codec or extractor fails.
pub fn register_custom_data() -> PyResult<()> {
    ensure_custom_data_json_registered::<AperiodicAggregate>().map_err(to_pyruntime_err)?;
    ensure_custom_data_json_registered::<AperiodicFlow>().map_err(to_pyruntime_err)?;
    ensure_custom_data_json_registered::<AperiodicOhlcv>().map_err(to_pyruntime_err)?;

    ensure_rust_extractor_registered::<AperiodicAggregate>().map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<AperiodicFlow>().map_err(to_pyruntime_err)?;
    ensure_rust_extractor_registered::<AperiodicOhlcv>().map_err(to_pyruntime_err)?;

    for type_name in [
        AperiodicAggregate::type_name_static(),
        AperiodicFlow::type_name_static(),
        AperiodicOhlcv::type_name_static(),
    ] {
        if let Some(extractor) = get_rust_extractor(type_name) {
            ensure_py_extractor_registered(type_name, extractor).map_err(to_pyruntime_err)?;
        }
    }

    Ok(())
}

/// Aperiodic Python module exposed as `nautilus_trader._libnautilus.aperiodic`.
///
/// # Errors
///
/// Returns an error if adding a class or registering an extractor fails.
#[pymodule]
pub fn aperiodic(m: &Bound<'_, PyModule>) -> PyResult<()> {
    m.add_class::<AperiodicDataClientConfig>()?;
    m.add_class::<AperiodicDataClientFactory>()?;
    loaders::register(m)?;
    m.add_class::<AperiodicDataset>()?;
    m.add_class::<AperiodicAggregate>()?;
    m.add_class::<AperiodicFlow>()?;
    m.add_class::<AperiodicOhlcv>()?;
    m.add_class::<AperiodicRowSource>()?;

    register_custom_data()?;

    let registry = get_global_pyo3_registry();
    let factory = AperiodicDataClientFactory;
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
        .extract::<AperiodicDataClientFactory>(py)
        .map_err(to_pyvalue_err)?;
    Ok(Box::new(factory))
}

#[expect(clippy::needless_pass_by_value)]
fn extract_data_config(py: Python<'_>, config: Py<PyAny>) -> PyResult<Box<dyn ClientConfig>> {
    let config = config
        .extract::<AperiodicDataClientConfig>(py)
        .map_err(to_pyvalue_err)?;
    Ok(Box::new(config))
}
