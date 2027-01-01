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

use std::{
    cell::RefCell,
    rc::{Rc, Weak},
};

use nautilus_common::{
    actor::data_actor::{DataActorConfig, ImportableActorConfig},
    python::actor::PyDataActor,
};
use nautilus_core::python::to_pyruntime_err;
use nautilus_model::identifiers::{ActorId, StrategyId};
use nautilus_trading::ImportableStrategyConfig;
use pyo3::prelude::*;
use pyo3_stub_gen::derive::{gen_stub_pyclass, gen_stub_pymethods};

use crate::{controller::Controller, trader::Trader};

/// Provides a trading controller for managing actors and strategies at runtime.
///
/// Subclass this to author a controller in Python. The trader reference is bound when the
/// controller is registered, so control methods are only available from that point on.
#[gen_stub_pyclass(module = "nautilus_trader.trading")]
#[pyclass(
    module = "nautilus_trader.trading",
    name = "Controller",
    extends = PyDataActor,
    subclass,
    unsendable
)]
#[derive(Debug, Default)]
pub struct PyController {
    trader: Option<Weak<RefCell<Trader>>>,
}

impl PyController {
    pub(crate) fn bind_trader(&mut self, trader: &Rc<RefCell<Trader>>) {
        self.trader = Some(Rc::downgrade(trader));
    }
}

/// Returns a Rust controller carrying this controller's identity, which
/// [`Controller::remove_actor`] needs to refuse removing the controller itself.
///
/// Drops `slf` before returning so synchronous detached callbacks invoked by controller actions
/// can borrow `self` mutably in Python without hitting a PyO3 borrow error.
fn controller_for(slf: PyRef<'_, PyController>) -> PyResult<Controller> {
    let trader = slf
        .trader
        .as_ref()
        .ok_or_else(|| to_pyruntime_err("Controller is not registered with a trader"))?
        .upgrade()
        .ok_or_else(|| to_pyruntime_err("Controller trader is no longer available"))?;

    let actor_id = slf.as_super().actor_id()?;
    drop(slf);

    Ok(Controller::new(
        trader,
        Some(DataActorConfig {
            actor_id: Some(actor_id),
            ..Default::default()
        }),
    ))
}

#[gen_stub_pymethods]
#[pymethods]
#[allow(
    clippy::needless_pass_by_value,
    reason = "PyO3 and the stub generator only recognize an owned `PyRef<'_, Self>` as the receiver"
)]
impl PyController {
    #[new]
    #[gen_stub(override_return_type(type_repr = "typing.Self", imports = ("typing",)))]
    #[pyo3(signature = (config=None))]
    fn py_new(config: Option<Py<PyAny>>) -> PyClassInitializer<Self> {
        PyClassInitializer::from(PyDataActor::from_py_config(config)).add_subclass(Self::default())
    }

    #[pyo3(name = "create_actor_from_config", signature = (actor_config, start=true))]
    fn py_create_actor_from_config(
        slf: PyRef<'_, Self>,
        actor_config: ImportableActorConfig,
        start: bool,
    ) -> PyResult<ActorId> {
        controller_for(slf)?
            .create_actor_from_config(&actor_config, start)
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "create_strategy_from_config", signature = (strategy_config, start=true))]
    fn py_create_strategy_from_config(
        slf: PyRef<'_, Self>,
        strategy_config: ImportableStrategyConfig,
        start: bool,
    ) -> PyResult<StrategyId> {
        controller_for(slf)?
            .create_strategy_from_config(&strategy_config, start)
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "start_actor")]
    fn py_start_actor(slf: PyRef<'_, Self>, actor_id: ActorId) -> PyResult<()> {
        controller_for(slf)?
            .start_actor(&actor_id)
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "start_actor_from_id")]
    fn py_start_actor_from_id(slf: PyRef<'_, Self>, actor_id: ActorId) -> PyResult<()> {
        Self::py_start_actor(slf, actor_id)
    }

    #[pyo3(name = "stop_actor")]
    fn py_stop_actor(slf: PyRef<'_, Self>, actor_id: ActorId) -> PyResult<()> {
        controller_for(slf)?
            .stop_actor(&actor_id)
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "stop_actor_from_id")]
    fn py_stop_actor_from_id(slf: PyRef<'_, Self>, actor_id: ActorId) -> PyResult<()> {
        Self::py_stop_actor(slf, actor_id)
    }

    #[pyo3(name = "remove_actor")]
    fn py_remove_actor(slf: PyRef<'_, Self>, actor_id: ActorId) -> PyResult<()> {
        controller_for(slf)?
            .remove_actor(&actor_id)
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "remove_actor_from_id")]
    fn py_remove_actor_from_id(slf: PyRef<'_, Self>, actor_id: ActorId) -> PyResult<()> {
        Self::py_remove_actor(slf, actor_id)
    }

    #[pyo3(name = "start_strategy")]
    fn py_start_strategy(slf: PyRef<'_, Self>, strategy_id: StrategyId) -> PyResult<()> {
        controller_for(slf)?
            .start_strategy(&strategy_id)
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "start_strategy_from_id")]
    fn py_start_strategy_from_id(slf: PyRef<'_, Self>, strategy_id: StrategyId) -> PyResult<()> {
        Self::py_start_strategy(slf, strategy_id)
    }

    #[pyo3(name = "stop_strategy")]
    fn py_stop_strategy(slf: PyRef<'_, Self>, strategy_id: StrategyId) -> PyResult<()> {
        controller_for(slf)?
            .stop_strategy(&strategy_id)
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "stop_strategy_from_id")]
    fn py_stop_strategy_from_id(slf: PyRef<'_, Self>, strategy_id: StrategyId) -> PyResult<()> {
        Self::py_stop_strategy(slf, strategy_id)
    }

    #[pyo3(name = "market_exit_strategy")]
    fn py_market_exit_strategy(slf: PyRef<'_, Self>, strategy_id: StrategyId) -> PyResult<()> {
        controller_for(slf)?
            .exit_market(&strategy_id)
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "market_exit_strategy_from_id")]
    fn py_market_exit_strategy_from_id(
        slf: PyRef<'_, Self>,
        strategy_id: StrategyId,
    ) -> PyResult<()> {
        Self::py_market_exit_strategy(slf, strategy_id)
    }

    #[pyo3(name = "remove_strategy")]
    fn py_remove_strategy(slf: PyRef<'_, Self>, strategy_id: StrategyId) -> PyResult<()> {
        controller_for(slf)?
            .remove_strategy(&strategy_id)
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "remove_strategy_from_id")]
    fn py_remove_strategy_from_id(slf: PyRef<'_, Self>, strategy_id: StrategyId) -> PyResult<()> {
        Self::py_remove_strategy(slf, strategy_id)
    }
}

/// Binds the registered trader to a user-authored Python controller instance.
pub(crate) fn bind_controller_trader(
    python_controller: &Py<PyAny>,
    trader: &Rc<RefCell<Trader>>,
) -> anyhow::Result<()> {
    Python::attach(|py| -> anyhow::Result<()> {
        let mut controller = python_controller
            .bind(py)
            .extract::<PyRefMut<PyController>>()
            .map_err(|e| {
                anyhow::anyhow!(
                    "Controller must inherit from `nautilus_trader.trading.Controller`: {e}"
                )
            })?;

        controller.bind_trader(trader);

        Ok(())
    })
}

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, ffi::CString, rc::Rc};

    use nautilus_common::{
        actor::{
            DataActor,
            data_actor::{DataActorConfig, DataActorCore},
        },
        cache::Cache,
        clock::VirtualClock,
        component::Component,
        enums::{ComponentState, Environment},
        msgbus::{MessageBus, set_message_bus},
        nautilus_actor,
        python::actor::PyDataActor,
    };
    use nautilus_core::UUID4;
    use nautilus_model::identifiers::{ActorId, ComponentId, TraderId};
    use nautilus_portfolio::portfolio::Portfolio;
    use pyo3::{prelude::*, types::PyDict};
    use rstest::rstest;

    use super::{PyController, bind_controller_trader};
    use crate::{clock_factory::ClockFactory, trader::Trader};

    #[derive(Debug)]
    struct ManagedActor {
        core: DataActorCore,
    }

    nautilus_actor!(ManagedActor);

    impl DataActor for ManagedActor {}

    #[rstest]
    fn test_py_controller_releases_self_borrow_for_sync_component_state_callback() {
        Python::initialize();

        let trader_id = TraderId::new("TESTER-001");
        let instance_id = UUID4::new();

        let msgbus = Rc::new(RefCell::new(MessageBus::new(
            trader_id,
            instance_id,
            None,
            None,
        )));

        set_message_bus(msgbus);

        let cache = Rc::new(RefCell::new(Cache::default()));
        let clock_factory = ClockFactory::new(|| Rc::new(RefCell::new(VirtualClock::new())));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock_factory.create_component_clock(),
            cache.clone(),
            None,
        )));

        let trader = Rc::new(RefCell::new(Trader::new(
            trader_id,
            instance_id,
            Environment::Backtest,
            clock_factory,
            cache,
            portfolio,
        )));

        let managed_id = ActorId::from("ManagedActor-001");
        let managed_component_id = ComponentId::from(managed_id);

        Trader::add_actor_with_callbacks(
            &trader,
            ManagedActor {
                core: DataActorCore::new(DataActorConfig {
                    actor_id: Some(managed_id),
                    ..Default::default()
                }),
            },
        )
        .unwrap();

        let controller_id = ActorId::from("PySyncController-001");

        Python::attach(|py| {
            let globals = PyDict::new(py);
            globals
                .set_item("Controller", py.get_type::<PyController>())
                .unwrap();

            let code = CString::new(
                "
class ObservingController(Controller):
    def __init__(self, target_id):
        super().__init__()
        self.target_id = target_id
        self.states = []
        self.errors = []

    def on_component_state(self, event):
        self.states.append(event.state)
        try:
            self.unsubscribe_component_state(self.target_id)
        except Exception as exc:
            self.errors.append(repr(exc))
",
            )
            .unwrap();
            py.run(code.as_c_str(), Some(&globals), None).unwrap();

            let cls = globals.get_item("ObservingController").unwrap().unwrap();
            let instance = cls.call1((managed_component_id,)).unwrap();

            {
                let mut py_actor = instance.extract::<PyRefMut<PyDataActor>>().unwrap();
                py_actor.set_actor_id(controller_id).unwrap();
                py_actor.set_python_instance(&instance).unwrap();
            }

            let py_controller = instance.clone().unbind();
            bind_controller_trader(&py_controller, &trader).unwrap();
            Trader::add_python_actor_with_callbacks(&trader, &py_controller, controller_id)
                .unwrap();

            trader.borrow_mut().initialize().unwrap();
            trader.borrow_mut().start().unwrap();

            instance
                .call_method1("subscribe_component_state", (managed_component_id,))
                .unwrap();

            instance.call_method1("stop_actor", (managed_id,)).unwrap();

            let states: Vec<ComponentState> =
                instance.getattr("states").unwrap().extract().unwrap();
            let errors: Vec<String> = instance.getattr("errors").unwrap().extract().unwrap();

            assert!(
                errors.is_empty(),
                "unexpected Python callback errors: {errors:?}"
            );
            assert_eq!(states, vec![ComponentState::Stopping]);
        });
    }
}
