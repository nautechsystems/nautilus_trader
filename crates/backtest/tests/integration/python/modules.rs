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

use std::{cell::Cell, rc::Rc};

use ahash::AHashMap;
use indexmap::IndexMap;
use nautilus_backtest::{
    config::{BacktestEngineConfig, BacktestRunConfig, BacktestVenueConfig, SimulatedVenueConfig},
    engine::BacktestEngine,
    modules::{
        AccountAdjustmentOutcome, ExchangeContext, SimulationModule, SimulationModuleAny,
        SimulationModuleHandle, SimulationModuleResult,
    },
    node::BacktestNode,
    python::modules::{
        PySimulationModule, PythonSimulationModule, pyobject_to_simulation_module_any,
        pyobject_to_simulation_module_handle, register_simulation_module_extractor,
    },
};
use nautilus_common::cache::Cache;
use nautilus_core::UnixNanos;
use nautilus_execution::models::fee::{FeeModelAny, MakerTakerFeeModel};
use nautilus_model::{
    data::Data,
    enums::{AccountType, BookType, OmsType},
    identifiers::Venue,
    types::{Currency, Money},
};
use pyo3::{IntoPyObjectExt, exceptions::PyAttributeError, ffi::c_str, prelude::*, types::PyDict};
use rstest::rstest;

fn with_empty_context<T>(f: impl FnOnce(&ExchangeContext<'_>) -> T) -> T {
    let instruments = AHashMap::new();
    let matching_engines = IndexMap::new();
    let cache = Cache::default();
    f(&ExchangeContext {
        venue: Venue::new("SIM"),
        base_currency: Some(Currency::USD()),
        instruments: &instruments,
        matching_engines: &matching_engines,
        cache: &cache,
    })
}

#[rstest]
fn test_pure_python_simulation_module_dispatch() {
    Python::initialize();

    Python::attach(|py| {
        let locals = PyDict::new(py);
        locals
            .set_item("SimulationModule", py.get_type::<PySimulationModule>())
            .unwrap();
        let module = py
            .eval(
                c_str!(
                    "type('PurePythonSimulationModule', (SimulationModule,), {\
                        'process': lambda self, ts_now, context: \
                            (setattr(self, 'context', context), [self.adjustment])[1]\
                    })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();
        module
            .setattr(
                "adjustment",
                Money::from("1.25 USD").into_py_any(py).unwrap(),
            )
            .unwrap();

        assert!(matches!(
            pyobject_to_simulation_module_any(&module).unwrap(),
            SimulationModuleAny::Python(_)
        ));
        let handle = pyobject_to_simulation_module_handle(py, &module).unwrap();
        let result = with_empty_context(|ctx| handle.process(UnixNanos::from(10), ctx)).unwrap();
        handle
            .acknowledge(&[AccountAdjustmentOutcome::Applied])
            .unwrap();
        handle.reset().unwrap();

        let context = module.getattr("context").unwrap();

        assert_eq!(
            result,
            SimulationModuleResult::Completed(vec![Money::from("1.25 USD")])
        );
        assert_eq!(
            context
                .getattr("venue")
                .unwrap()
                .extract::<Venue>()
                .unwrap(),
            Venue::new("SIM")
        );
        assert_eq!(
            context
                .getattr("base_currency")
                .unwrap()
                .extract::<Option<Currency>>()
                .unwrap(),
            Some(Currency::USD())
        );
        assert_eq!(context.getattr("instruments").unwrap().len().unwrap(), 0);
        assert_eq!(context.getattr("order_books").unwrap().len().unwrap(), 0);
        assert_eq!(context.getattr("positions").unwrap().len().unwrap(), 0);
        let error = context.setattr("venue", Venue::new("OTHER")).unwrap_err();
        assert!(error.is_instance_of::<PyAttributeError>(py));
    });
}

#[derive(Debug)]
struct NativeRustSimulationModule {
    calls: Rc<Cell<u32>>,
}

impl SimulationModule for NativeRustSimulationModule {
    fn pre_process(&self, _data: &Data) -> anyhow::Result<()> {
        Ok(())
    }

    fn process(
        &self,
        _ts_now: UnixNanos,
        _ctx: &ExchangeContext,
    ) -> anyhow::Result<SimulationModuleResult> {
        self.calls.set(self.calls.get() + 1);
        Ok(SimulationModuleResult::NotReady)
    }

    fn acknowledge(&self, _outcomes: &[AccountAdjustmentOutcome]) -> anyhow::Result<()> {
        Ok(())
    }

    fn log_diagnostics(&self) -> anyhow::Result<()> {
        Ok(())
    }

    fn reset(&self) -> anyhow::Result<()> {
        Ok(())
    }
}

#[pyclass(
    name = "NativeSimulationModuleTest",
    module = "native_simulation_module_test.registered",
    unsendable
)]
#[derive(Debug)]
struct NativeSimulationModuleBinding {
    calls: Rc<Cell<u32>>,
}

#[pyclass(
    name = "NativeSimulationModuleTest",
    module = "native_simulation_module_test.unregistered",
    unsendable
)]
#[derive(Debug)]
struct UnregisteredNativeSimulationModuleBinding;

fn extract_native_simulation_module(
    _py: Python<'_>,
    obj: &Bound<'_, PyAny>,
) -> PyResult<SimulationModuleHandle> {
    let binding = obj.extract::<PyRef<'_, NativeSimulationModuleBinding>>()?;
    Ok(SimulationModuleHandle::new(NativeRustSimulationModule {
        calls: binding.calls.clone(),
    }))
}

fn extract_conflicting_simulation_module(
    _py: Python<'_>,
    obj: &Bound<'_, PyAny>,
) -> PyResult<SimulationModuleHandle> {
    let binding = obj.extract::<PyRef<'_, NativeSimulationModuleBinding>>()?;
    Ok(SimulationModuleHandle::new(NativeRustSimulationModule {
        calls: binding.calls.clone(),
    }))
}

#[rstest]
fn test_register_simulation_module_extractor_rejects_only_a_conflicting_extractor() {
    Python::initialize();

    Python::attach(|py| {
        register_simulation_module_extractor::<NativeSimulationModuleBinding>(
            py,
            extract_native_simulation_module,
        )
        .unwrap();

        let duplicate = register_simulation_module_extractor::<NativeSimulationModuleBinding>(
            py,
            extract_native_simulation_module,
        );
        let conflict = register_simulation_module_extractor::<NativeSimulationModuleBinding>(
            py,
            extract_conflicting_simulation_module,
        );

        assert!(duplicate.is_ok());
        assert_eq!(
            conflict.unwrap_err().to_string(),
            "A different simulation module extractor is already registered for \
             'NativeSimulationModuleTest'"
        );
    });
}

#[rstest]
fn test_registered_native_simulation_module_dispatch() {
    Python::initialize();

    Python::attach(|py| {
        register_simulation_module_extractor::<NativeSimulationModuleBinding>(
            py,
            extract_native_simulation_module,
        )
        .unwrap();
        let calls = Rc::new(Cell::new(0));

        let binding = Py::new(
            py,
            NativeSimulationModuleBinding {
                calls: calls.clone(),
            },
        )
        .unwrap();

        let handle = pyobject_to_simulation_module_handle(py, binding.bind(py).as_any()).unwrap();
        let result = with_empty_context(|ctx| handle.process(UnixNanos::from(10), ctx)).unwrap();

        assert_eq!(result, SimulationModuleResult::NotReady);
        assert_eq!(calls.get(), 1);
    });
}

#[rstest]
fn test_registered_native_simulation_module_uses_exact_python_type() {
    Python::initialize();

    Python::attach(|py| {
        register_simulation_module_extractor::<NativeSimulationModuleBinding>(
            py,
            extract_native_simulation_module,
        )
        .unwrap();
        let binding = Py::new(py, UnregisteredNativeSimulationModuleBinding).unwrap();

        let error =
            pyobject_to_simulation_module_handle(py, binding.bind(py).as_any()).unwrap_err();

        assert_eq!(
            error.to_string(),
            "TypeError: Cannot convert NativeSimulationModuleTest to SimulationModule"
        );
    });
}

fn engine_with_module(module: SimulationModuleHandle) -> BacktestEngine {
    let mut engine = BacktestEngine::new(BacktestEngineConfig::default()).unwrap();
    engine
        .add_venue(
            SimulatedVenueConfig::builder()
                .venue(Venue::new("SIM"))
                .oms_type(OmsType::Netting)
                .account_type(AccountType::Margin)
                .book_type(BookType::L1_MBP)
                .starting_balances(vec![Money::from("1000 USD")])
                .modules(vec![module])
                .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()).into())
                .build()
                .unwrap(),
        )
        .unwrap();
    engine
}

#[rstest]
fn test_python_simulation_module_exception_propagates_through_run() {
    Python::initialize();

    Python::attach(|py| {
        let locals = PyDict::new(py);
        locals
            .set_item("SimulationModule", py.get_type::<PySimulationModule>())
            .unwrap();
        let module = py
            .eval(
                c_str!(
                    "type('FailingSimulationModule', (SimulationModule,), {\
                        'process': lambda self, ts_now, context: \
                            (_ for _ in ()).throw(ValueError('module boom'))\
                    })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();
        let handle = pyobject_to_simulation_module_handle(py, &module).unwrap();
        let mut engine = engine_with_module(handle);

        let error = engine.run(None, None, None, false).unwrap_err();
        let message = error.to_string();
        assert!(message.contains("Simulation module 0 process failed"));
        assert!(message.contains("Python SimulationModule.process failed"));
        assert!(message.contains("ValueError: module boom"));

        assert_eq!(
            engine.run(None, None, None, false).unwrap_err().to_string(),
            format!("Simulation callback failure requires exchange reset: {message}")
        );
    });
}

#[rstest]
fn test_python_simulation_module_diagnostics_exception_propagates_through_run() {
    Python::initialize();

    Python::attach(|py| {
        let locals = PyDict::new(py);
        locals
            .set_item("SimulationModule", py.get_type::<PySimulationModule>())
            .unwrap();
        let module = py
            .eval(
                c_str!(
                    "type('FailingDiagnosticsSimulationModule', (SimulationModule,), {\
                        'process': lambda self, ts_now, context: None,\
                        'log_diagnostics': lambda self: \
                            (_ for _ in ()).throw(ValueError('diagnostics boom'))\
                    })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();
        let handle = pyobject_to_simulation_module_handle(py, &module).unwrap();
        let mut engine = engine_with_module(handle);

        let error = engine.run(None, None, None, false).unwrap_err();
        let message = error.to_string();

        assert!(message.contains("Simulation module 0 log_diagnostics failed"));
        assert!(message.contains("Python SimulationModule.log_diagnostics failed"));
        assert!(message.contains("ValueError: diagnostics boom"));
    });
}

#[rstest]
fn test_engine_reset_finishes_after_python_diagnostics_exception() {
    Python::initialize();

    Python::attach(|py| {
        let locals = PyDict::new(py);
        locals
            .set_item("SimulationModule", py.get_type::<PySimulationModule>())
            .unwrap();
        let module = py
            .eval(
                c_str!(
                    "type('ResetAfterDiagnosticsFailureModule', (SimulationModule,), {\
                        'process': lambda self, ts_now, context: None,\
                        'log_diagnostics': lambda self: \
                            (_ for _ in ()).throw(ValueError('diagnostics boom')) \
                            if self.fail_diagnostics else None,\
                        'reset': lambda self: \
                            setattr(self, 'resets', self.resets + 1)\
                    })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();
        module.setattr("fail_diagnostics", true).unwrap();
        module.setattr("resets", 0).unwrap();
        let handle = pyobject_to_simulation_module_handle(py, &module).unwrap();
        let mut engine = engine_with_module(handle);
        engine.run(None, None, None, true).unwrap();

        let error = engine.reset().unwrap_err();

        assert!(
            error
                .to_string()
                .contains("Simulation module 0 log_diagnostics failed")
        );
        assert_eq!(
            module.getattr("resets").unwrap().extract::<u32>().unwrap(),
            1
        );
        module.setattr("fail_diagnostics", false).unwrap();
        engine.run(None, None, None, false).unwrap();
    });
}

#[rstest]
fn test_node_runs_python_module_from_config() {
    Python::initialize();

    Python::attach(|py| {
        let locals = PyDict::new(py);
        locals
            .set_item("SimulationModule", py.get_type::<PySimulationModule>())
            .unwrap();
        let module = py
            .eval(
                c_str!(
                    "type('NodeSimulationModule', (SimulationModule,), {\
                        'process': lambda self, ts_now, context: \
                            (setattr(self, 'calls', self.calls + 1), [])[1]\
                    })()"
                ),
                None,
                Some(&locals),
            )
            .unwrap();
        module.setattr("calls", 0).unwrap();

        let venue = BacktestVenueConfig::builder()
            .name("SIM")
            .oms_type(OmsType::Netting)
            .account_type(AccountType::Margin)
            .book_type(BookType::L1_MBP)
            .starting_balances(vec!["1000 USD".to_string()])
            .fee_model(FeeModelAny::MakerTaker(MakerTakerFeeModel::zero()))
            .modules(vec![SimulationModuleAny::Python(
                PythonSimulationModule::new(module.clone().unbind()),
            )])
            .build()
            .unwrap();
        let config = BacktestRunConfig::builder()
            .venues(vec![venue])
            .data(Vec::new())
            .build()
            .unwrap();
        let mut node = BacktestNode::new(vec![config]).unwrap();

        node.run().unwrap();

        assert_eq!(
            module.getattr("calls").unwrap().extract::<u32>().unwrap(),
            1
        );
    });
}
