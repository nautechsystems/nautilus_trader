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

//! Registration of Python actors, strategies, controllers, and execution algorithms.
//!
//! Every Python component reaches the trader through a registration method in this module, so the
//! sequence each component needs (component clock, register, global registries, lifecycle tracking)
//! is expressed once. Registering in the global registries retains the component's Python wrapper,
//! so a caller of that path cannot forget the wrapper. The component and actor registries hold each
//! component's shared inner state, the same allocation its Python facade uses.

use std::{cell::RefCell, collections::HashMap, rc::Rc};

use nautilus_common::{
    actor::data_actor::{ImportableActorConfig, initialize_registered_actor_event},
    component::publish_component_state_changed,
    messages::system::ComponentStateChanged,
    python::actor::{
        PyDataActor, PyDataActorInner, prepare_python_actor,
        register_python_exec_algorithm_endpoint,
    },
};
use nautilus_model::{
    enums::OmsType,
    identifiers::{ActorId, ComponentId, ExecAlgorithmId, StrategyId, normalize_order_id_tag},
};
use nautilus_trading::{
    ImportableControllerConfig, ImportableStrategyConfig,
    python::{
        algorithm::{
            PyExecutionAlgorithm, PyExecutionAlgorithmInner, PySplitAlgorithm, PyTwapAlgorithm,
        },
        strategy::{PyStrategy, PyStrategyInner},
    },
};
use pyo3::{
    prelude::*,
    types::{PyDict, PyModule},
};

use crate::{
    registration::{ensure_unique_order_id_tag, next_order_id_tag},
    trader::Trader,
};

impl Trader {
    /// Adds an importable Python actor to the trader.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor cannot be imported, configured, registered, or tracked.
    pub fn add_actor_from_importable_config(
        &mut self,
        config: &ImportableActorConfig,
    ) -> anyhow::Result<ActorId> {
        self.validate_actor_or_strategy_registration()?;

        let (python_actor, actor_id) = create_python_actor(config)?;
        if self.actor_ids.contains(&actor_id) {
            anyhow::bail!("Actor {actor_id} is already registered");
        }

        self.add_python_actor_instance(&python_actor, actor_id)?;

        log::info!(
            "Registered Python actor {actor_id} with trader {}",
            self.trader_id
        );
        Ok(actor_id)
    }

    /// Adds an importable Python actor and transitions it to `Ready`, returning its event so the
    /// caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor cannot be imported, configured, registered, or tracked.
    pub(crate) fn register_actor_from_importable_config_ready(
        trader: &Rc<RefCell<Self>>,
        config: &ImportableActorConfig,
    ) -> anyhow::Result<(ActorId, Option<ComponentStateChanged>)> {
        trader.borrow().validate_actor_or_strategy_registration()?;

        let (python_actor, actor_id) = create_python_actor(config)?;

        let event = {
            let mut trader = trader.borrow_mut();
            trader.validate_actor_or_strategy_registration()?;

            if trader.actor_ids.contains(&actor_id) {
                anyhow::bail!("Actor {actor_id} is already registered");
            }

            let event = trader.register_python_actor_ready(&python_actor, actor_id)?;
            log::info!(
                "Registered Python actor {actor_id} with trader {}",
                trader.trader_id
            );
            event
        };

        Ok((actor_id, event))
    }

    /// Adds a constructed Python actor instance to the trader under `actor_id`.
    ///
    /// The actor must already be configured; this runs the registration sequence every Python
    /// actor needs and rolls back everything the attempt created if any step fails.
    ///
    /// # Errors
    ///
    /// Returns an error if the trader already tracks a component under the actor's ID, or if the
    /// actor cannot be registered or tracked.
    pub fn add_python_actor_instance(
        &mut self,
        actor: &Py<PyAny>,
        actor_id: ActorId,
    ) -> anyhow::Result<()> {
        let event = self.register_python_actor_ready(actor, actor_id)?;
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    /// Registers a constructed Python actor and publishes `READY` after releasing the trader
    /// borrow.
    ///
    /// # Errors
    ///
    /// Returns an error if registration or initialization fails.
    pub fn add_python_actor_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        actor: &Py<PyAny>,
        actor_id: ActorId,
    ) -> anyhow::Result<()> {
        let event = trader
            .borrow_mut()
            .register_python_actor_ready(actor, actor_id)?;

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(())
    }

    /// Registers a constructed Python actor and transitions it to `Ready`, returning its event so
    /// the caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if registration, tracking, or initialization fails.
    pub fn register_python_actor_ready(
        &mut self,
        actor: &Py<PyAny>,
        actor_id: ActorId,
    ) -> anyhow::Result<Option<ComponentStateChanged>> {
        let component_id = ComponentId::from(actor_id);
        self.ensure_component_id_available(component_id)?;
        self.register_python_data_actor(actor, component_id)?;

        match self.initialize_and_track_python_actor(actor_id) {
            Ok(event) => Ok(event),
            Err(e) => {
                // Leave no clock, registry entry, or wrapper behind from a failed attempt
                self.release_component(component_id);
                Err(e)
            }
        }
    }

    fn initialize_and_track_python_actor(
        &mut self,
        actor_id: ActorId,
    ) -> anyhow::Result<Option<ComponentStateChanged>> {
        let event = initialize_registered_actor_event::<PyDataActorInner>(&actor_id.inner())?;
        self.add_actor_id_for_lifecycle::<PyDataActorInner>(actor_id)?;
        Ok(event)
    }

    /// Adds an importable Python controller to the trader.
    ///
    /// # Errors
    ///
    /// Returns an error if the controller cannot be imported, configured, registered, or tracked.
    pub fn add_controller_from_importable_config(
        trader: &Rc<RefCell<Self>>,
        config: &ImportableControllerConfig,
    ) -> anyhow::Result<ActorId> {
        trader.borrow().validate_actor_or_strategy_registration()?;

        let actor_config = ImportableActorConfig {
            actor_path: config.controller_path.clone(),
            config_path: config.config_path.clone(),
            config: config.config.clone(),
        };
        let (python_controller, actor_id) = create_python_actor(&actor_config)?;
        if trader.borrow().actor_ids.contains(&actor_id) {
            anyhow::bail!("Actor {actor_id} is already registered");
        }

        crate::python::controller::bind_controller_trader(&python_controller, trader)?;
        Self::add_python_actor_with_callbacks(trader, &python_controller, actor_id)?;

        log::info!(
            "Registered Python controller {actor_id} with trader {}",
            trader.borrow().trader_id
        );
        Ok(actor_id)
    }

    /// Adds an importable Python strategy to the trader.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be imported, configured, registered, or tracked.
    pub fn add_strategy_from_importable_config(
        &mut self,
        config: &ImportableStrategyConfig,
    ) -> anyhow::Result<StrategyId> {
        // Checked before importing and constructing the Python class so a rejected addition never
        // runs user constructor code
        self.validate_actor_or_strategy_registration()?;

        let python_strategy = create_python_strategy(config)?;

        self.add_python_strategy_instance(&python_strategy)
    }

    /// Adds an importable Python strategy and transitions it to `Ready`, returning its event so
    /// the caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be imported, configured, registered, or tracked.
    pub(crate) fn register_strategy_from_importable_config_ready(
        trader: &Rc<RefCell<Self>>,
        config: &ImportableStrategyConfig,
    ) -> anyhow::Result<(StrategyId, Option<ComponentStateChanged>)> {
        trader.borrow().validate_actor_or_strategy_registration()?;

        let python_strategy = create_python_strategy(config)?;
        Self::prepare_python_strategy_instance_with_callbacks(trader, &python_strategy)?;

        let oms_type = Python::attach(|py| -> PyResult<_> {
            python_strategy
                .bind(py)
                .getattr_opt("config")?
                .as_ref()
                .map_or(Ok(None), extract_strategy_oms_type)
        })?;

        trader
            .borrow_mut()
            .commit_python_strategy_ready(&python_strategy, oms_type)
    }

    /// Adds a constructed Python strategy instance to the trader.
    ///
    /// This is the instance-based counterpart to [`Self::add_strategy_from_importable_config`]:
    /// the strategy is already constructed in Python, avoiding the `dict`-to-JSON round trip of
    /// the importable-config path. The strategy ID, order ID tag, and logging flags are sourced
    /// from the instance's retained `.config`.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be configured, registered, or tracked.
    pub fn add_python_strategy_instance(
        &mut self,
        strategy: &Py<PyAny>,
    ) -> anyhow::Result<StrategyId> {
        self.prepare_python_strategy_instance(strategy)?;
        self.commit_python_strategy_instance(strategy)
    }

    /// Registers a constructed Python strategy and publishes `READY` after releasing the trader
    /// borrow.
    ///
    /// # Errors
    ///
    /// Returns an error if preparation, registration, or initialization fails.
    pub fn add_python_strategy_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        strategy: &Py<PyAny>,
    ) -> anyhow::Result<StrategyId> {
        Self::prepare_python_strategy_instance_with_callbacks(trader, strategy)?;

        let oms_type = Python::attach(|py| -> PyResult<_> {
            strategy
                .bind(py)
                .getattr_opt("config")?
                .as_ref()
                .map_or(Ok(None), extract_strategy_oms_type)
        })?;

        let (strategy_id, event) = trader
            .borrow_mut()
            .commit_python_strategy_ready(strategy, oms_type)?;

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(strategy_id)
    }

    /// Prepares a constructed Python strategy without holding a trader borrow during Python
    /// attribute access.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be configured, or its ID or order ID tag is
    /// already registered.
    pub fn prepare_python_strategy_instance_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        strategy: &Py<PyAny>,
    ) -> anyhow::Result<StrategyId> {
        let (existing_strategy_ids, existing_order_id_tags): (Vec<StrategyId>, Vec<String>) = {
            let trader = trader.borrow();
            trader.validate_actor_or_strategy_registration()?;

            (
                trader.strategy_ids.clone(),
                trader
                    .strategy_ids
                    .iter()
                    .map(|id| id.get_tag().to_string())
                    .collect(),
            )
        };

        let existing_tag_refs: Vec<&str> =
            existing_order_id_tags.iter().map(String::as_str).collect();

        let strategy_id =
            prepare_python_strategy_fields(strategy, &existing_strategy_ids, &existing_tag_refs)?;

        let trader = trader.borrow();
        trader.validate_actor_or_strategy_registration()?;

        if trader.strategy_ids.contains(&strategy_id) {
            anyhow::bail!("Strategy {strategy_id} is already registered");
        }

        let current_tags: Vec<&str> = trader
            .strategy_ids
            .iter()
            .map(StrategyId::get_tag)
            .collect();
        ensure_unique_order_id_tag(&current_tags, strategy_id.get_tag())?;
        trader.ensure_component_id_available(ComponentId::from(strategy_id))?;

        Ok(strategy_id)
    }

    /// Prepares a constructed Python strategy instance for registration without committing it.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be configured, or its ID or order ID tag is
    /// already registered.
    pub fn prepare_python_strategy_instance(
        &mut self,
        strategy: &Py<PyAny>,
    ) -> anyhow::Result<StrategyId> {
        self.validate_actor_or_strategy_registration()?;

        let existing_order_id_tags: Vec<&str> =
            self.strategy_ids.iter().map(StrategyId::get_tag).collect();
        let strategy_id =
            prepare_python_strategy_fields(strategy, &self.strategy_ids, &existing_order_id_tags)?;

        // Rejected here as well as on commit so a caller which acts between the two phases, such
        // as registering external order claims, does not act on a doomed registration
        self.ensure_component_id_available(ComponentId::from(strategy_id))?;

        Ok(strategy_id)
    }

    /// Commits a previously prepared Python strategy instance.
    ///
    /// # Errors
    ///
    /// Returns an error if the trader already tracks a component under the strategy's ID, or if
    /// the strategy cannot be registered or its subscriptions cannot be installed.
    pub fn commit_python_strategy_instance(
        &mut self,
        strategy: &Py<PyAny>,
    ) -> anyhow::Result<StrategyId> {
        let oms_type = Python::attach(|py| -> PyResult<_> {
            strategy
                .bind(py)
                .getattr_opt("config")?
                .as_ref()
                .map_or(Ok(None), extract_strategy_oms_type)
        })?;

        self.commit_python_strategy_instance_with_oms_type(strategy, oms_type)
    }

    /// Commits a prepared Python strategy with an OMS type already read from its config.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be identified, registered, or tracked.
    pub fn commit_python_strategy_instance_with_oms_type(
        &mut self,
        strategy: &Py<PyAny>,
        oms_type: Option<OmsType>,
    ) -> anyhow::Result<StrategyId> {
        let (strategy_id, event) = self.commit_python_strategy_ready(strategy, oms_type)?;
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(strategy_id)
    }

    /// Commits a prepared Python strategy and transitions it to `Ready`, returning its event so
    /// the caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if the strategy cannot be identified, registered, tracked, or initialized.
    pub fn commit_python_strategy_ready(
        &mut self,
        strategy: &Py<PyAny>,
        oms_type: Option<OmsType>,
    ) -> anyhow::Result<(StrategyId, Option<ComponentStateChanged>)> {
        let strategy_id = Python::attach(|py| -> anyhow::Result<_> {
            Ok(strategy
                .bind(py)
                .extract::<PyRef<PyStrategy>>()
                .map_err(Into::<PyErr>::into)
                .map_err(|e| anyhow::anyhow!("Failed to extract PyStrategy: {e}"))?
                .strategy_id()?)
        })?;

        let component_id = ComponentId::from(strategy_id);
        self.ensure_component_id_available(component_id)?;

        let oms_type = self.prepare_strategy_oms_type(strategy_id, oms_type)?;
        self.register_python_strategy_in_registries(strategy, component_id)?;

        let event = match self.initialize_and_track_python_strategy(strategy_id, oms_type) {
            Ok(event) => event,
            Err(e) => {
                // Leave no clock, registry entry, or wrapper behind from a failed attempt
                self.release_component(component_id);
                return Err(e);
            }
        };

        log::info!(
            "Registered Python strategy {strategy_id} with trader {}",
            self.trader_id
        );
        Ok((strategy_id, event))
    }

    fn register_python_strategy_in_registries(
        &mut self,
        strategy: &Py<PyAny>,
        component_id: ComponentId,
    ) -> anyhow::Result<()> {
        let clock = self.create_component_clock(component_id);
        let trader_id = self.trader_id;
        let cache = self.cache.clone();
        let portfolio = self.portfolio.clone();

        let register_result = Python::attach(|py| -> anyhow::Result<()> {
            let py_strategy = strategy.bind(py);
            let mut py_strategy_ref = py_strategy
                .extract::<PyRefMut<PyStrategy>>()
                .map_err(Into::<PyErr>::into)
                .map_err(|e| anyhow::anyhow!("Failed to extract PyStrategy: {e}"))?;

            py_strategy_ref
                .register_without_initialize(trader_id, clock, cache, portfolio)
                .map_err(|e| anyhow::anyhow!("Failed to register PyStrategy: {e}"))?;

            log::debug!(
                "Internal PyStrategy registered: {}",
                py_strategy_ref.is_registered()?
            );

            Ok(())
        })
        .and_then(|()| {
            Python::attach(|py| -> anyhow::Result<()> {
                let py_strategy = strategy.bind(py);
                let py_strategy_ref = py_strategy
                    .cast::<PyStrategy>()
                    .map_err(|e| anyhow::anyhow!("Failed to downcast to PyStrategy: {e}"))?;
                py_strategy_ref.borrow().register_in_global_registries()?;
                Ok(())
            })
        });

        if let Err(e) = register_result {
            self.release_component_clock(component_id);
            return Err(e);
        }

        Ok(())
    }

    fn initialize_and_track_python_strategy(
        &mut self,
        strategy_id: StrategyId,
        oms_type: Option<OmsType>,
    ) -> anyhow::Result<Option<ComponentStateChanged>> {
        let event = initialize_registered_actor_event::<PyStrategyInner>(&strategy_id.inner())?;
        self.track_strategy::<PyStrategyInner>(strategy_id, oms_type)?;
        Ok(event)
    }

    /// Adds a constructed [`PyExecutionAlgorithm`] instance to the trader.
    ///
    /// Attach the live Python object with `set_python_instance` before calling. Registration
    /// retains that object for as long as the algorithm stays registered.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The trader already tracks a component under the algorithm's ID.
    /// - The trader is not `PreInitialized`, `Ready`, or `Stopped`.
    /// - The algorithm is already registered or has no live Python object attached.
    pub fn add_py_execution_algorithm_instance(
        &mut self,
        algorithm: PyExecutionAlgorithm,
    ) -> anyhow::Result<ExecAlgorithmId> {
        let (exec_algorithm_id, event) = self.register_py_execution_algorithm_ready(algorithm)?;
        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(exec_algorithm_id)
    }

    /// Registers a constructed [`PyExecutionAlgorithm`] and publishes `READY` after releasing the
    /// trader borrow.
    ///
    /// # Errors
    ///
    /// Returns an error if registration or initialization fails.
    pub fn add_py_execution_algorithm_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        algorithm: PyExecutionAlgorithm,
    ) -> anyhow::Result<ExecAlgorithmId> {
        let (exec_algorithm_id, event) = trader
            .borrow_mut()
            .register_py_execution_algorithm_ready(algorithm)?;

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(exec_algorithm_id)
    }

    /// Registers a constructed [`PyExecutionAlgorithm`] and transitions it to `Ready`, returning
    /// its event so the caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if registration, tracking, or initialization fails.
    pub fn register_py_execution_algorithm_ready(
        &mut self,
        mut algorithm: PyExecutionAlgorithm,
    ) -> anyhow::Result<(ExecAlgorithmId, Option<ComponentStateChanged>)> {
        let exec_algorithm_id = algorithm.exec_algorithm_id()?;

        // Checked before the shared guard so a same-kind duplicate keeps its own message
        if self.exec_algorithm_ids.contains(&exec_algorithm_id) {
            anyhow::bail!("Execution algorithm '{exec_algorithm_id}' is already registered");
        }

        let component_id = ComponentId::from(exec_algorithm_id);
        self.ensure_component_id_available(component_id)?;
        self.validate_exec_algorithm_registration()?;

        let clock = self.create_component_clock(component_id);

        let register_result = algorithm
            .register_without_initialize(
                self.trader_id,
                clock,
                self.cache.clone(),
                self.portfolio.clone(),
            )
            .and_then(|()| {
                algorithm
                    .register_in_global_registries()
                    .map_err(anyhow::Error::from)
            });

        if let Err(e) = register_result {
            self.release_component_clock(component_id);
            return Err(e);
        }

        let event = match self.initialize_and_track_py_execution_algorithm(exec_algorithm_id) {
            Ok(event) => event,
            Err(e) => {
                // Without this the guard sees the stranded clock and dead-ends this ID until disposal
                self.release_component(component_id);
                return Err(e);
            }
        };

        log::info!(
            "Registered Python execution algorithm {exec_algorithm_id} with trader {}",
            self.trader_id
        );
        Ok((exec_algorithm_id, event))
    }

    fn initialize_and_track_py_execution_algorithm(
        &mut self,
        exec_algorithm_id: ExecAlgorithmId,
    ) -> anyhow::Result<Option<ComponentStateChanged>> {
        let event = initialize_registered_actor_event::<PyExecutionAlgorithmInner>(
            &exec_algorithm_id.inner(),
        )?;
        self.add_exec_algorithm_id_with_wiring::<PyExecutionAlgorithmInner>(exec_algorithm_id)?;
        Ok(event)
    }

    /// Adds a constructed Python actor instance to the trader as an execution algorithm.
    ///
    /// This is the [`PyDataActor`]-backed execution algorithm path, used when the Python class
    /// derives from `DataActor` rather than `ExecutionAlgorithm`.
    ///
    /// # Errors
    ///
    /// Returns an error if the trader already tracks a component under the algorithm's ID, or if
    /// the algorithm cannot be registered or tracked.
    pub fn add_python_exec_algorithm_instance(
        &mut self,
        exec_algorithm: &Py<PyAny>,
        actor_id: ActorId,
    ) -> anyhow::Result<ExecAlgorithmId> {
        let (exec_algorithm_id, event) =
            self.register_python_exec_algorithm_ready(exec_algorithm, actor_id)?;

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(exec_algorithm_id)
    }

    /// Registers a `DataActor`-backed Python execution algorithm and publishes `READY` after
    /// releasing the trader borrow.
    ///
    /// # Errors
    ///
    /// Returns an error if registration or initialization fails.
    pub fn add_python_exec_algorithm_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        exec_algorithm: &Py<PyAny>,
        actor_id: ActorId,
    ) -> anyhow::Result<ExecAlgorithmId> {
        let (exec_algorithm_id, event) = trader
            .borrow_mut()
            .register_python_exec_algorithm_ready(exec_algorithm, actor_id)?;

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(exec_algorithm_id)
    }

    /// Registers a `DataActor`-backed Python execution algorithm and transitions it to `Ready`,
    /// returning its event so the caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if registration, tracking, or initialization fails.
    pub fn register_python_exec_algorithm_ready(
        &mut self,
        exec_algorithm: &Py<PyAny>,
        actor_id: ActorId,
    ) -> anyhow::Result<(ExecAlgorithmId, Option<ComponentStateChanged>)> {
        let exec_algorithm_id = ExecAlgorithmId::new(actor_id.inner());

        if self.exec_algorithm_ids.contains(&exec_algorithm_id) {
            anyhow::bail!("Execution algorithm '{exec_algorithm_id}' is already registered");
        }

        let component_id = ComponentId::from(exec_algorithm_id);
        self.ensure_component_id_available(component_id)?;
        self.register_python_data_actor(exec_algorithm, component_id)?;

        let event = match self.initialize_and_track_python_exec_algorithm(exec_algorithm_id) {
            Ok(event) => event,
            Err(e) => {
                // Leave no clock, registry entry, or wrapper behind from a failed attempt
                self.release_component(component_id);
                return Err(e);
            }
        };

        Ok((exec_algorithm_id, event))
    }

    fn initialize_and_track_python_exec_algorithm(
        &mut self,
        exec_algorithm_id: ExecAlgorithmId,
    ) -> anyhow::Result<Option<ComponentStateChanged>> {
        let event =
            initialize_registered_actor_event::<PyDataActorInner>(&exec_algorithm_id.inner())?;
        self.add_exec_algorithm_id_for_lifecycle(exec_algorithm_id)?;

        // Registered once tracking has succeeded, so a rolled back attempt leaves no endpoint
        register_python_exec_algorithm_endpoint(
            exec_algorithm_id,
            nautilus_trading::algorithm::deny_inactive_actor_command,
        );

        Ok(event)
    }

    /// Adds a SPLIT or TWAP execution algorithm which Python constructed.
    ///
    /// Returns `false` without registering anything when `exec_algorithm` is neither.
    ///
    /// # Errors
    ///
    /// Returns an error if the instance is already registered or [`Self::add_exec_algorithm`]
    /// rejects the algorithm.
    pub fn add_native_exec_algorithm_instance(
        &mut self,
        exec_algorithm: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        let Some((_, event)) = self.register_native_exec_algorithm_ready(exec_algorithm)? else {
            return Ok(false);
        };

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(true)
    }

    /// Registers a SPLIT or TWAP execution algorithm constructed in Python and publishes `READY`
    /// after releasing the trader borrow.
    ///
    /// # Errors
    ///
    /// Returns an error if registration or initialization fails.
    pub fn add_native_exec_algorithm_with_callbacks(
        trader: &Rc<RefCell<Self>>,
        exec_algorithm: &Bound<'_, PyAny>,
    ) -> PyResult<bool> {
        let Some((_, event)) = trader
            .borrow_mut()
            .register_native_exec_algorithm_ready(exec_algorithm)?
        else {
            return Ok(false);
        };

        if let Some(event) = event {
            publish_component_state_changed(&event);
        }

        Ok(true)
    }

    /// Registers a SPLIT or TWAP execution algorithm constructed in Python and transitions it to
    /// `Ready`, returning its event so the caller can publish it after releasing borrows.
    ///
    /// # Errors
    ///
    /// Returns an error if the instance is already registered or registration rejects it.
    pub fn register_native_exec_algorithm_ready(
        &mut self,
        exec_algorithm: &Bound<'_, PyAny>,
    ) -> PyResult<Option<(ExecAlgorithmId, Option<ComponentStateChanged>)>> {
        let mut registered = None;

        if let Ok(split) = exec_algorithm.cast::<PySplitAlgorithm>() {
            split.try_borrow_mut()?.register(|algorithm| {
                registered = Some(self.register_exec_algorithm_ready(algorithm)?);
                Ok(())
            })?;
        } else if let Ok(twap) = exec_algorithm.cast::<PyTwapAlgorithm>() {
            twap.try_borrow_mut()?.register(|algorithm| {
                registered = Some(self.register_exec_algorithm_ready(algorithm)?);
                Ok(())
            })?;
        } else {
            return Ok(None);
        }

        Ok(registered)
    }

    /// Gives `actor` its component clock and registers it in the global component, actor, and
    /// wrapper registries without transitioning it to `Ready`.
    fn register_python_data_actor(
        &mut self,
        actor: &Py<PyAny>,
        component_id: ComponentId,
    ) -> anyhow::Result<()> {
        let clock = self.create_component_clock(component_id);
        let trader_id = self.trader_id;
        let cache = self.cache.clone();

        let register_result = Python::attach(|py| -> anyhow::Result<()> {
            let py_actor = actor.bind(py);
            let mut py_data_actor_ref = py_actor
                .extract::<PyRefMut<PyDataActor>>()
                .map_err(Into::<PyErr>::into)
                .map_err(|e| anyhow::anyhow!("Failed to extract PyDataActor: {e}"))?;

            py_data_actor_ref
                .register_without_initialize(trader_id, clock, cache)
                .map_err(|e| anyhow::anyhow!("Failed to register PyDataActor: {e}"))?;

            log::debug!(
                "Internal PyDataActor registered: {}, state: {:?}",
                py_data_actor_ref.is_registered()?,
                py_data_actor_ref.state()?
            );

            Ok(())
        })
        .and_then(|()| {
            Python::attach(|py| -> anyhow::Result<()> {
                let py_actor = actor.bind(py);
                let py_data_actor_ref = py_actor
                    .cast::<PyDataActor>()
                    .map_err(|e| anyhow::anyhow!("Failed to downcast to PyDataActor: {e}"))?;
                py_data_actor_ref.borrow().register_in_global_registries()?;
                Ok(())
            })
        });

        if let Err(e) = register_result {
            self.release_component_clock(component_id);
            return Err(e);
        }

        Ok(())
    }
}

fn prepare_python_strategy_fields(
    strategy: &Py<PyAny>,
    existing_strategy_ids: &[StrategyId],
    existing_order_id_tags: &[&str],
) -> anyhow::Result<StrategyId> {
    Python::attach(|py| -> anyhow::Result<StrategyId> {
        let bound = strategy.bind(py);

        let config_instance = bound
            .getattr("config")
            .ok()
            .filter(|config| !config.is_none());

        let class_name = bound.get_type().name()?.to_string();

        let mut py_strategy_ref = bound
            .extract::<PyRefMut<PyStrategy>>()
            .map_err(Into::<PyErr>::into)
            .map_err(|e| anyhow::anyhow!("Failed to extract PyStrategy: {e}"))?;

        if let Some(config_obj) = config_instance.as_ref() {
            configure_py_strategy(&mut py_strategy_ref, config_obj)?;
        }

        // Mirrors the native path: a configured ID is kept, otherwise the runtime class name
        // takes the configured order ID tag, or the next unused numeric tag
        let runtime_order_id_tag = py_strategy_ref.order_id_tag()?;

        let strategy_id = if let Some(strategy_id) = py_strategy_ref.configured_strategy_id()? {
            strategy_id
        } else {
            let order_id_tag = normalize_order_id_tag(runtime_order_id_tag.as_deref())
                .map_or_else(|| next_order_id_tag(existing_order_id_tags), str::to_string);
            StrategyId::new_checked(format!("{class_name}-{order_id_tag}"))?
        };

        if existing_strategy_ids.contains(&strategy_id) {
            anyhow::bail!("Strategy {strategy_id} is already registered");
        }

        ensure_unique_order_id_tag(existing_order_id_tags, strategy_id.get_tag())?;

        py_strategy_ref.set_strategy_id(strategy_id)?;
        py_strategy_ref.set_python_instance(bound)?;

        Ok(py_strategy_ref.strategy_id()?)
    })
}

fn create_python_actor(config: &ImportableActorConfig) -> anyhow::Result<(Py<PyAny>, ActorId)> {
    let (module_name, class_name) = split_import_path(&config.actor_path, "actor_path")?;

    log::info!("Importing actor from module: {module_name} class: {class_name}");

    Python::attach(|py| -> anyhow::Result<(Py<PyAny>, ActorId)> {
        let actor_class = import_python_class(py, module_name, class_name)?;
        let config_instance = create_config_instance(py, &config.config_path, &config.config)?;

        let python_actor = if let Some(config_obj) = config_instance.as_ref() {
            actor_class.call1((config_obj,))?
        } else {
            actor_class.call0()?
        };

        let actor_id = prepare_python_actor(&python_actor, config_instance.as_ref())?;

        Ok((python_actor.unbind(), actor_id))
    })
}

fn create_python_strategy(config: &ImportableStrategyConfig) -> anyhow::Result<Py<PyAny>> {
    let (module_name, class_name) = split_import_path(&config.strategy_path, "strategy_path")?;

    log::info!("Importing strategy from module: {module_name} class: {class_name}");

    Python::attach(|py| -> anyhow::Result<Py<PyAny>> {
        let strategy_class = import_python_class(py, module_name, class_name)?;
        let config_instance = create_config_instance(py, &config.config_path, &config.config)?;

        let python_strategy = if let Some(config_obj) = config_instance.as_ref() {
            strategy_class.call1((config_obj,))?
        } else {
            strategy_class.call0()?
        };

        Ok(python_strategy.unbind())
    })
}

fn split_import_path<'a>(path: &'a str, field: &str) -> anyhow::Result<(&'a str, &'a str)> {
    let Some((module_name, class_name)) = path.split_once(':') else {
        anyhow::bail!("{field} must be in format 'module.path:ClassName'");
    };

    if module_name.is_empty() || class_name.is_empty() || class_name.contains(':') {
        anyhow::bail!("{field} must be in format 'module.path:ClassName'");
    }

    Ok((module_name, class_name))
}

fn import_python_class<'py>(
    py: Python<'py>,
    module_name: &str,
    class_name: &str,
) -> anyhow::Result<Bound<'py, PyAny>> {
    let module = py
        .import(module_name)
        .map_err(|e| anyhow::anyhow!("Failed to import module {module_name}: {e}"))?;

    module
        .getattr(class_name)
        .map_err(|e| anyhow::anyhow!("Failed to get class {class_name}: {e}"))
}

fn create_config_instance<'py>(
    py: Python<'py>,
    config_path: &str,
    config: &HashMap<String, serde_json::Value>,
) -> anyhow::Result<Option<Bound<'py, PyAny>>> {
    if config_path.is_empty() && config.is_empty() {
        log::debug!("No config_path or empty config, using None");
        return Ok(None);
    }

    let Some((config_module_name, config_class_name)) = config_path.split_once(':') else {
        anyhow::bail!("config_path must be in format 'module.path:ClassName', was {config_path}");
    };

    if config_module_name.is_empty()
        || config_class_name.is_empty()
        || config_class_name.contains(':')
    {
        anyhow::bail!("config_path must be in format 'module.path:ClassName', was {config_path}");
    }

    log::debug!(
        "Importing config class from module: {config_module_name} class: {config_class_name}"
    );

    let config_module = py
        .import(config_module_name)
        .map_err(|e| anyhow::anyhow!("Failed to import config module {config_module_name}: {e}"))?;
    let config_class = config_module
        .getattr(config_class_name)
        .map_err(|e| anyhow::anyhow!("Failed to get config class {config_class_name}: {e}"))?;
    let py_dict = PyDict::new(py);

    for (key, value) in config {
        let py_value = config_value_to_py(py, key, value)?;
        py_dict.set_item(key, py_value)?;
    }

    let config_instance = match config_class.call((), Some(&py_dict)) {
        Ok(instance) => instance,
        Err(kwargs_err) => match config_class.call0() {
            Ok(instance) => {
                for (key, value) in config {
                    let py_value = config_value_to_py(py, key, value)?;

                    if let Err(setattr_err) = instance.setattr(key, py_value) {
                        anyhow::bail!("Failed to set attribute {key}: {setattr_err}");
                    }
                }

                if instance.hasattr("__post_init__")? {
                    instance.call_method0("__post_init__")?;
                }

                instance
            }
            Err(default_err) => {
                anyhow::bail!(
                    "Failed to create config instance. Tried kwargs: {kwargs_err}, default: {default_err}"
                );
            }
        },
    };

    Ok(Some(config_instance))
}

fn config_value_to_py<'py>(
    py: Python<'py>,
    key: &str,
    value: &serde_json::Value,
) -> anyhow::Result<Bound<'py, PyAny>> {
    if key == "actor_id"
        && let Some(actor_id) = value.as_str()
    {
        return Ok(ActorId::new_checked(actor_id)?
            .into_pyobject(py)?
            .into_any());
    }

    if key == "strategy_id"
        && let Some(strategy_id) = value.as_str()
    {
        return Ok(StrategyId::new_checked(strategy_id)?
            .into_pyobject(py)?
            .into_any());
    }

    let json_str = serde_json::to_string(value)
        .map_err(|e| anyhow::anyhow!("Failed to serialize config value: {e}"))?;

    Ok(PyModule::import(py, "json")?
        .call_method("loads", (json_str,), None)?
        .into_any())
}

/// Reads the optional OMS mode from a Python strategy config.
///
/// # Errors
///
/// Returns an error if the property raises an exception other than `AttributeError` or the
/// value is neither an `OmsType` nor `None`.
pub fn extract_strategy_oms_type(config: &Bound<'_, PyAny>) -> PyResult<Option<OmsType>> {
    config
        .getattr_opt("oms_type")?
        .map_or(Ok(None), |value| value.extract().map_err(Into::into))
}

fn configure_py_strategy(
    strategy: &mut PyRefMut<'_, PyStrategy>,
    config_obj: &Bound<'_, PyAny>,
) -> anyhow::Result<()> {
    if let Some(strategy_id) = config_obj
        .getattr("strategy_id")
        .ok()
        .filter(|value| !value.is_none())
    {
        let strategy_id = if let Ok(strategy_id) = strategy_id.extract::<StrategyId>() {
            strategy_id
        } else if let Ok(strategy_id_str) = strategy_id.extract::<String>() {
            StrategyId::new_checked(&strategy_id_str)?
        } else {
            anyhow::bail!("Invalid `strategy_id` type");
        };
        strategy.set_strategy_id(strategy_id)?;
    }

    if let Some(order_id_tag) = config_obj
        .getattr("order_id_tag")
        .ok()
        .filter(|value| !value.is_none())
    {
        let order_id_tag = order_id_tag
            .extract::<String>()
            .map_err(|e| anyhow::anyhow!("Invalid `order_id_tag` type: {e}"))?;
        strategy.set_order_id_tag(&order_id_tag)?;
    }

    if let Some(log_events) = extract_bool_config_attr(config_obj, "log_events") {
        strategy.set_log_events(log_events)?;
    }

    if let Some(log_commands) = extract_bool_config_attr(config_obj, "log_commands") {
        strategy.set_log_commands(log_commands)?;
    }

    Ok(())
}

fn extract_bool_config_attr(config_obj: &Bound<'_, PyAny>, attr: &str) -> Option<bool> {
    config_obj
        .getattr(attr)
        .ok()
        .and_then(|value| value.extract::<bool>().ok())
}
