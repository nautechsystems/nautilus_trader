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

//! Python bindings aggregator crate for [NautilusTrader](https://nautilustrader.io).
//!
//! The `nautilus-pyo3` crate collects the Python bindings generated across the NautilusTrader workspace
//! and re-exports them through a single shared library that can be included in binary wheels.
//!
//! # NautilusTrader
//!
//! [NautilusTrader](https://nautilustrader.io) is an open-source, production-grade, Rust-native
//! engine for multi-asset, multi-venue trading systems.
//!
//! The system spans research, deterministic simulation, and live execution within a single
//! event-driven architecture, providing research-to-live semantic parity.
//!
//! # Feature Flags
//!
//! This crate is primarily intended to be built for Python via
//! [maturin](https://github.com/PyO3/maturin) and therefore provides a broad set of feature flags
//! to toggle bindings and optional dependencies:
//!
//! - `adapters` (default): Enables all adapter Python bindings except blockchain.
//! - `arrow`: Enables Apache Arrow support in dependent crates.
//! - `defi`: Enables DeFi (Decentralized Finance) support, including blockchain adapters.
//! - `extension-module`: Builds as a Python extension module and is automatically enabled by
//!   `maturin`.
//! - `high-precision`: Uses 128-bit value types throughout the workspace.
//! - `hypersync`: Enables HyperSync support for the blockchain adapter.
//! - `interactive-brokers-gateway`: Enables the Interactive Brokers gateway bindings for the stub generator.
//! - `mimalloc`: Sets [mimalloc](https://crates.io/crates/mimalloc) as Rust's global allocator.
//! - `postgres`: Enables PostgreSQL (sqlx) back-ends in dependent crates.
//! - `redis`: Enables Redis based infrastructure in dependent crates.
//! - `tracing-bridge`: Enables the `tracing` subscriber bridge for log integration.

#![warn(rustc::all)]
#![deny(unsafe_code)]
#![deny(unsafe_op_in_unsafe_fn)]
#![deny(nonstandard_style)]
#![deny(missing_debug_implementations)]
#![deny(clippy::missing_errors_doc)]
#![deny(clippy::missing_panics_doc)]
#![deny(rustdoc::broken_intra_doc_links)]

use std::time::Duration;

#[cfg(feature = "mimalloc")]
use mimalloc::MiMalloc;
use nautilus_common::live::runtime::shutdown_runtime;
use nautilus_system::python::controller::PyController;
use pyo3::{
    exceptions::{PyAttributeError, PyImportError},
    prelude::*,
    pyfunction,
    types::{PyDict, PyFrozenSet, PyList},
};

#[cfg(feature = "mimalloc")]
#[global_allocator]
static GLOBAL: MiMalloc = MiMalloc;

const MODULE_NAME: &str = "nautilus_trader._libnautilus";
const ADAPTER_PREFIX: &str = "nautilus_trader._libnautilus.";
const RUNTIME_SHUTDOWN_TIMEOUT_SECS: u64 = 10;

type AdapterModuleBuilder = fn(Python<'_>) -> Py<PyModule>;

// nautilus-import-ok: wrap_pymodule! requires fully qualified paths
const ADAPTER_MODULES: &[(&str, AdapterModuleBuilder)] = &[
    #[cfg(feature = "adapters")]
    {
        let n = "aperiodic";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_aperiodic::python::aperiodic);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "architect_ax";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_architect_ax::python::architect_ax);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "betfair";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_betfair::python::betfair);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "binance";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_binance::python::binance);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "defi")]
    {
        let n = "blockchain";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_blockchain::python::blockchain);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "bybit";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_bybit::python::bybit);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "coinapi";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_coinapi::python::coinapi);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "coinbase";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_coinbase::python::coinbase);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "databento";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_databento::python::databento);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "deribit";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_deribit::python::deribit);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "derive";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_derive::python::derive);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "dydx";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_dydx::python::dydx);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "finfeed";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_finfeed::python::finfeed);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "gridnews";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_gridnews::python::gridnews);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "hyperliquid";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_hyperliquid::python::hyperliquid);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "interactive_brokers";

        let builder: AdapterModuleBuilder = |py| {
            let submodule =
                pyo3::wrap_pymodule!(nautilus_interactive_brokers::python::interactive_brokers);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "kalshi";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_kalshi::python::kalshi);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "kraken";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_kraken::python::kraken);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "lighter";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_lighter::python::lighter);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "okx";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_okx::python::okx);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "polymarket";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_polymarket::python::polymarket);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "sandbox";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_sandbox::python::sandbox);
            submodule(py)
        };

        (n, builder)
    },
    #[cfg(feature = "adapters")]
    {
        let n = "tardis";

        let builder: AdapterModuleBuilder = |py| {
            let submodule = pyo3::wrap_pymodule!(nautilus_tardis::python::tardis);
            submodule(py)
        };

        (n, builder)
    },
];

fn find_adapter_builder(name: &str) -> Option<AdapterModuleBuilder> {
    ADAPTER_MODULES
        .iter()
        .find_map(|(adapter_name, builder)| (*adapter_name == name).then_some(*builder))
}

#[pyclass(module = "nautilus_trader._libnautilus")]
#[derive(Debug)]
struct _AdapterModuleFinder {
    parent: Py<PyModule>,
    loaded: Py<PyDict>,
}

impl _AdapterModuleFinder {
    fn load_or_get(&self, py: Python<'_>, name: &str) -> PyResult<Py<PyModule>> {
        let loaded = self.loaded.bind(py);
        if let Some(existing) = loaded.get_item(name)? {
            let module = existing.cast_into::<PyModule>()?;
            self.parent.bind(py).setattr(name, &module)?;
            return Ok(module.unbind());
        }

        let Some(builder) = find_adapter_builder(name) else {
            return Err(PyImportError::new_err(format!(
                "No adapter module named '{ADAPTER_PREFIX}{name}'"
            )));
        };

        let module = builder(py);
        loaded.set_item(name, &module)?;
        self.parent.bind(py).setattr(name, &module)?;
        Ok(module)
    }
}

#[pymethods]
impl _AdapterModuleFinder {
    #[pyo3(signature = (fullname, path=None, target=None))]
    fn find_spec<'py>(
        slf: &Bound<'py, Self>,
        py: Python<'py>,
        fullname: &str,
        path: Option<&Bound<'py, PyAny>>,
        target: Option<&Bound<'py, PyAny>>,
    ) -> PyResult<Option<Bound<'py, PyAny>>> {
        let _ = (path, target);

        let Some(name) = fullname.strip_prefix(ADAPTER_PREFIX) else {
            return Ok(None);
        };

        if find_adapter_builder(name).is_none() {
            return Ok(None);
        }

        let machinery = PyModule::import(py, "importlib.machinery")?;
        let spec = machinery.call_method1("ModuleSpec", (fullname, slf))?;
        Ok(Some(spec))
    }

    fn create_module(&self, py: Python<'_>, spec: &Bound<'_, PyAny>) -> PyResult<Py<PyModule>> {
        let fullname: String = spec.getattr("name")?.extract()?;

        let name = fullname.strip_prefix(ADAPTER_PREFIX).ok_or_else(|| {
            PyImportError::new_err(format!("Unexpected module spec name: {fullname}"))
        })?;

        self.load_or_get(py, name)
    }

    #[expect(clippy::unused_self)]
    fn exec_module(&self, _module: &Bound<'_, PyAny>) {}
}

#[pyfunction]
#[pyo3(name = "__getattr__")]
fn py_getattr(py: Python<'_>, name: &str) -> PyResult<Py<PyModule>> {
    if find_adapter_builder(name).is_none() {
        return Err(PyAttributeError::new_err(format!(
            "module '{MODULE_NAME}' has no attribute '{name}'"
        )));
    }

    let fullname = format!("{ADAPTER_PREFIX}{name}");
    let module = PyModule::import(py, fullname.as_str())?;
    let sys_modules = PyModule::import(py, "sys")?.getattr("modules")?;
    if let Ok(parent) = sys_modules.get_item(MODULE_NAME) {
        parent.setattr(name, &module)?;
    }

    Ok(module.unbind())
}

#[cfg(feature = "adapters")]
fn register_adapter_custom_data() -> PyResult<()> {
    nautilus_aperiodic::python::register_custom_data()?;
    nautilus_binance::python::register_custom_data()?;
    nautilus_bybit::python::register_custom_data()?;
    nautilus_databento::types::register_databento_custom_data();
    nautilus_deribit::python::register_custom_data()?;
    nautilus_gridnews::python::register_custom_data()?;
    nautilus_hyperliquid::python::register_custom_data()?;
    nautilus_interactive_brokers::python::register_custom_data()?;
    nautilus_polymarket::python::register_custom_data()?;
    Ok(())
}

fn install_adapter_loader(
    py: Python<'_>,
    m: &Bound<'_, PyModule>,
    sys: &Bound<'_, PyModule>,
) -> PyResult<()> {
    // Expose `_libnautilus` as a package so Python consults `sys.meta_path` for adapter submodules
    m.setattr("__path__", PyList::empty(py))?;

    let adapter_names: Vec<&str> = ADAPTER_MODULES.iter().map(|(name, _)| *name).collect();
    let lazy_adapters = PyFrozenSet::new(py, adapter_names)?;
    m.add("_lazy_adapter_modules", lazy_adapters)?;
    m.add_function(pyo3::wrap_pyfunction!(py_getattr, m)?)?;

    if ADAPTER_MODULES.is_empty() {
        return Ok(());
    }

    let meta_path = sys.getattr("meta_path")?.cast_into::<PyList>()?;
    let existing_index = meta_path
        .iter()
        .position(|item| item.is_instance_of::<_AdapterModuleFinder>());

    let finder = Py::new(
        py,
        _AdapterModuleFinder {
            parent: m.clone().unbind(),
            loaded: PyDict::new(py).unbind(),
        },
    )?;

    if let Some(idx) = existing_index {
        meta_path.set_item(idx, finder)?;
    } else {
        meta_path.append(finder)?;
    }

    Ok(())
}

#[pyfunction]
fn _shutdown_nautilus_runtime() {
    shutdown_runtime(Duration::from_secs(RUNTIME_SHUTDOWN_TIMEOUT_SECS));
}

/// Registers the NautilusTrader bindings for an embedded Python interpreter.
///
/// The embedding binary calls this function before Python initializes, then imports `_libnautilus`
/// after initialization, before importing `nautilus_trader` or any strategy module.
/// This exposes `nautilus_trader._libnautilus`. The matching Python
/// package must be on the import path. The bindings share the embedding binary's
/// NautilusTrader types and runtime.
///
/// # Panics
///
/// Panics if Python has already been initialized.
pub fn register_embedded_module() {
    pyo3::append_to_inittab!(_libnautilus);
}

/// Adds core wrapped modules to `sys.modules` eagerly and defers adapter modules until first use.
///
/// See <https://github.com/PyO3/pyo3/issues/2644>.
#[pymodule] // The name of the function must match `lib.name` in `Cargo.toml`
fn _libnautilus(py: Python<'_>, m: &Bound<'_, PyModule>) -> PyResult<()> {
    #[cfg(feature = "mimalloc")]
    nautilus_common::logging::headers::register_allocator_mimalloc();

    let sys = PyModule::import(py, "sys")?;
    let modules = sys.getattr("modules")?;
    let sys_modules: &Bound<'_, PyAny> = modules.cast()?;

    // Register `_libnautilus` under its package-qualified name
    sys_modules.set_item(MODULE_NAME, m)?;

    // nautilus-import-ok: wrap_pymodule! requires fully qualified paths
    let n = "analysis";
    let submodule = pyo3::wrap_pymodule!(nautilus_analysis::python::analysis);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "core";
    let submodule = pyo3::wrap_pymodule!(nautilus_core::python::core);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "common";
    let submodule = pyo3::wrap_pymodule!(nautilus_common::python::common);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "data";
    let submodule = pyo3::wrap_pymodule!(nautilus_data::python::data);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "execution";
    let submodule = pyo3::wrap_pymodule!(nautilus_execution::python::execution);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "indicators";
    let submodule = pyo3::wrap_pymodule!(nautilus_indicators::python::indicators);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "infrastructure";
    let submodule = pyo3::wrap_pymodule!(nautilus_infrastructure::python::infrastructure);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "live";
    let submodule = pyo3::wrap_pymodule!(nautilus_live::python::live);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "model";
    let submodule = pyo3::wrap_pymodule!(nautilus_model::python::model);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "network";
    let submodule = pyo3::wrap_pymodule!(nautilus_network::python::network);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "persistence";
    let submodule = pyo3::wrap_pymodule!(nautilus_persistence::python::persistence);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "portfolio";
    let submodule = pyo3::wrap_pymodule!(nautilus_portfolio::python::portfolio);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "risk";
    let submodule = pyo3::wrap_pymodule!(nautilus_risk::python::risk);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "serialization";
    let submodule = pyo3::wrap_pymodule!(nautilus_serialization::python::serialization);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "testkit";
    let submodule = pyo3::wrap_pymodule!(nautilus_testkit::python::testkit);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "trading";
    let submodule = pyo3::wrap_pymodule!(nautilus_trading::python::trading);
    m.add_wrapped(submodule)?;

    // `Controller` drives the trader, so it lives in nautilus-system which depends on
    // nautilus-trading and therefore cannot register itself from the trading module
    m.getattr(n)?
        .cast::<PyModule>()?
        .add_class::<PyController>()?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    let n = "backtest";
    let submodule = pyo3::wrap_pymodule!(nautilus_backtest::python::backtest);
    m.add_wrapped(submodule)?;
    sys_modules.set_item(format!("{MODULE_NAME}.{n}"), m.getattr(n)?)?;

    // Register adapter custom-data codecs eagerly so catalog reads work before adapter imports
    #[cfg(feature = "adapters")]
    register_adapter_custom_data()?;

    install_adapter_loader(py, m, &sys)?;

    // Register a lightweight shutdown hook so the interpreter waits for the Tokio
    // runtime to yield once before `Py_Finalize` tears it down.
    m.add_function(pyo3::wrap_pyfunction!(_shutdown_nautilus_runtime, m)?)?;
    let shutdown_callable = m.getattr("_shutdown_nautilus_runtime")?;
    let atexit = PyModule::import(py, "atexit")?;
    atexit.call_method1("register", (shutdown_callable,))?;

    Ok(())
}
