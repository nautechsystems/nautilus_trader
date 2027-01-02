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

//! Python bindings for execution algorithms.

use std::{
    cell::{RefCell, UnsafeCell},
    collections::HashMap,
    fmt::Debug,
    rc::Rc,
};

use jiff::Timestamp;
use nautilus_common::{
    actor::{
        Actor, CallbackPayload, DataActor, DataActorNative,
        data_actor::{DataActorCore, publish_custom_data, register_data_actor_without_initialize},
        registry::{ActorEntry, FacadeMut, FacadeRef, with_actor_registry},
    },
    cache::Cache,
    clock::Clock,
    component::{Component, DetachedHook, Lifecycle, run_lifecycle, with_component_registry},
    enums::ComponentState,
    messages::{
        execution::TradingCommand,
        system::{ComponentStateChanged, QueueStateChanged, SocketStateChanged},
    },
    msgbus::switchboard::validate_custom_topic,
    python::{
        cache::PyCache,
        clock::PyClock,
        delivery::{HookOwner, call_data_hook, component_state_hook, queue},
        entry::{
            call_on_order, call_order_list_hooks, direct_call_error, failure, lifecycle_hook,
            lifecycle_hook_name,
        },
        logging::{PyLogger, format_exception},
        system::extract_component_id,
        wrappers::{get_python_message_bus, retain_python_wrapper},
    },
    reject_direct_hooks,
    runner::SystemChannel,
    signal::Signal,
    timer::TimeEvent,
};
use nautilus_core::{
    UnixNanos,
    python::{to_pyruntime_err, to_pyvalue_err, upgrade_py_weakref},
};
use nautilus_model::{
    data::{CustomData, DataType},
    enums::{TimeInForce, TriggerType},
    events::{
        OrderAccepted, OrderCancelDenied, OrderCancelRejected, OrderCanceled, OrderDenied,
        OrderEmulated, OrderEventAny, OrderExpired, OrderFillVoided, OrderFilled, OrderInitialized,
        OrderModifyDenied, OrderModifyRejected, OrderPendingCancel, OrderPendingUpdate,
        OrderRejected, OrderReleased, OrderSubmitted, OrderTriggered, OrderUpdated,
        PositionChanged, PositionClosed, PositionEvent, PositionOpened,
    },
    identifiers::{ActorId, ClientId, ExecAlgorithmId, PositionId, TraderId},
    orders::{LimitOrder, MarketOrder, MarketToLimitOrder, Order, OrderAny, OrderList},
    python::orders::pyobject_to_order_any,
    types::{Price, Quantity},
};
use nautilus_portfolio::{portfolio::Portfolio, python::PyPortfolio};
use pyo3::{
    prelude::*,
    types::{PyDict, PyWeakrefReference},
};
use ustr::Ustr;

use crate::{
    algorithm::{
        EmulatedOrderSubmissionError, ExecutionAlgorithm, ExecutionAlgorithmConfig,
        ExecutionAlgorithmCore, ExecutionAlgorithmNative, ImportableExecutionAlgorithmConfig,
        Primary, SplitAlgorithm, TwapAlgorithm, begin_execute, maintain_order_event,
        maintain_position_event, with_denials,
    },
    native_component_class,
    python::delivery::{Backend, Callback, Event, call_aggregate_hook, call_specific_hook},
};

native_component_class!(
    /// Execution algorithm which splits orders into quantity-capped slices and runs in Rust.
    ///
    /// The execution algorithm ID defaults to `SPLIT`.
    PySplitAlgorithm,
    "SplitAlgorithm",
    "nautilus_trader.trading",
    ExecutionAlgorithmConfig,
    SplitAlgorithm,
    |config| Ok(SplitAlgorithm::new(config)),
);

native_component_class!(
    /// Time-weighted average price (TWAP) execution algorithm, which runs in Rust.
    ///
    /// The config must set `exec_algorithm_id`.
    PyTwapAlgorithm,
    "TwapAlgorithm",
    "nautilus_trader.trading",
    ExecutionAlgorithmConfig,
    TwapAlgorithm,
    |config: ExecutionAlgorithmConfig| {
        if config.exec_algorithm_id.is_none() {
            return Err(to_pyvalue_err(
                "TwapAlgorithm config requires `exec_algorithm_id`",
            ));
        }
        Ok(TwapAlgorithm::new(config))
    },
);

/// Inner state of `PyExecutionAlgorithm`, shared by the Python and Rust registries.
pub struct PyExecutionAlgorithmInner {
    core: ExecutionAlgorithmCore,
    py_self: Option<Rc<Py<PyWeakrefReference>>>,
    config: Option<Py<PyAny>>,
    logger: PyLogger,
}

impl PyExecutionAlgorithmInner {
    // Calls the hook for `primary` after releasing access, so the hook can use the algorithm
    fn call_primary_hook(entry: &ActorEntry<Self>, primary: Primary) -> anyhow::Result<()> {
        let calls = entry.step(|algo| (algo.hook("on_order"), algo.hook("on_order_list")))?;

        let (Some(order_call), Some(list_call)) = calls else {
            return Ok(());
        };

        match primary {
            Primary::Order(order) => call_on_order(order_call, order),
            Primary::List(order_list, orders) => {
                let overridden = list_call.clone().invoke(
                    |py, instance, name| overrides(py, instance, name).map(Ok),
                    |e| Err(failure("override lookup", &e)),
                )?;

                call_order_list_hooks(&order_call, list_call, order_list, orders, overridden)
            }
        }
    }

    fn dispatch_on_order(&self, order: OrderAny) -> PyResult<()> {
        if let Some(py_self) = self.python_instance()? {
            Python::attach(|py| {
                let py_order = nautilus_model::python::orders::order_any_to_pyobject(py, order)?;
                py_self.call_method1(py, "on_order", (py_order,))
            })?;
        }

        Ok(())
    }
}

fn overrides(py: Python<'_>, instance: &Py<PyAny>, method_name: &str) -> PyResult<bool> {
    let instance_type = instance.bind(py).get_type();
    let instance_method = instance_type.getattr(method_name)?;
    let base_method = py.get_type::<PyExecutionAlgorithm>().getattr(method_name)?;

    Ok(!instance_method.is(&base_method))
}

impl Debug for PyExecutionAlgorithmInner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(PyExecutionAlgorithmInner))
            .field("core", &self.core)
            .field(
                "py_self",
                &self.py_self.as_ref().map(|_| "<Py<PyWeakrefReference>>"),
            )
            .field("config", &self.config.as_ref().map(|_| "<Py<PyAny>>"))
            .field("logger", &self.logger)
            .finish()
    }
}

/// Python-facing wrapper for execution algorithms.
#[allow(non_camel_case_types)]
#[pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.trading")]
#[pyo3::pyclass(
    module = "nautilus_trader.trading",
    name = "ExecutionAlgorithm",
    unsendable,
    subclass,
    weakref
)]
#[derive(Clone)]
pub struct PyExecutionAlgorithm {
    inner: Rc<UnsafeCell<PyExecutionAlgorithmInner>>,
}

impl Debug for PyExecutionAlgorithm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut debug = f.debug_struct(stringify!(PyExecutionAlgorithm));
        match self.inner() {
            Ok(inner) => debug.field("inner", &*inner).finish(),
            Err(_) => debug.finish_non_exhaustive(),
        }
    }
}

impl PyExecutionAlgorithm {
    /// Returns shared access to the inner algorithm state, which ends when the guard drops.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is busy under queued delivery.
    #[inline]
    #[allow(unsafe_code)]
    pub(crate) fn inner(&self) -> PyResult<FacadeRef<'_, PyExecutionAlgorithmInner>> {
        // SAFETY: `PyExecutionAlgorithm` is `unsendable` so access is single-threaded. Under synchronous
        // delivery, callers must exclude overlapping access to this inner allocation, including
        // access through registry callbacks and wrapper clones.
        unsafe { FacadeRef::acquire(&self.inner, FACADE_RESOURCE) }.map_err(to_pyruntime_err)
    }

    /// Returns exclusive access to the inner algorithm state, which ends when the guard drops.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is busy under queued delivery.
    #[inline]
    #[allow(unsafe_code)]
    pub(crate) fn inner_mut(&self) -> PyResult<FacadeMut<'_, PyExecutionAlgorithmInner>> {
        // SAFETY: `PyExecutionAlgorithm` is `unsendable` so access is single-threaded. Under synchronous
        // delivery, callers must exclude overlapping access to this inner allocation, including
        // access through registry callbacks and wrapper clones.
        unsafe { FacadeMut::acquire(&self.inner, FACADE_RESOURCE) }.map_err(to_pyruntime_err)
    }

    // Releases the PyO3 receiver first, so the lifecycle hook can use this algorithm
    #[allow(unsafe_code)]
    fn lifecycle(slf: PyRef<'_, Self>, operation: Lifecycle) -> PyResult<()> {
        let component: Rc<UnsafeCell<dyn Component>> = slf.inner.clone();
        drop(slf);

        // SAFETY: `PyExecutionAlgorithm` is `unsendable` so access is single-threaded. Callers
        // must exclude overlapping access to this inner allocation, including access through
        // registry callbacks and wrapper clones.
        unsafe { run_lifecycle(&component, operation) }.map_err(to_pyruntime_err)
    }
}

impl PyExecutionAlgorithm {
    /// Creates a new `PyExecutionAlgorithm` instance.
    #[must_use]
    pub fn new(config: Option<ExecutionAlgorithmConfig>) -> Self {
        Self::with_retained_config(config, None)
    }

    fn with_retained_config(
        config: Option<ExecutionAlgorithmConfig>,
        retained: Option<Py<PyAny>>,
    ) -> Self {
        let mut config = config.unwrap_or_default();
        if config.exec_algorithm_id.is_none() {
            config.exec_algorithm_id = Some(ExecAlgorithmId::new(stringify!(ExecutionAlgorithm)));
        }

        let mut core = ExecutionAlgorithmCore::new(config);
        core.actor
            .set_component_type(Ustr::from("ExecutionAlgorithm"));
        let logger = PyLogger::new(core.actor.actor_id.as_str());

        let inner = PyExecutionAlgorithmInner {
            core,
            py_self: None,
            config: retained,
            logger,
        };

        Self {
            inner: Rc::new(UnsafeCell::new(inner)),
        }
    }

    /// Sets the Python instance reference for method dispatch.
    ///
    /// Only a weak reference is stored, so the caller keeps ownership of `py_obj`. The trader
    /// owns registered wrappers; an unregistered execution algorithm stays collectable.
    ///
    /// # Errors
    ///
    /// Returns an error if `py_obj` cannot be weakly referenced.
    pub fn set_python_instance(&mut self, py_obj: &Bound<'_, PyAny>) -> PyResult<()> {
        let type_name = py_obj.get_type().name()?.to_string();
        let py_self = PyWeakrefReference::new(py_obj)?.unbind();
        let mut inner = self.inner_mut()?;
        inner.core.actor.set_component_type(Ustr::from(&type_name));
        inner.py_self = Some(Rc::new(py_self));
        Ok(())
    }

    /// Stores the original Python config object passed at construction.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is busy under queued delivery.
    pub fn set_config(&mut self, config: Option<Py<PyAny>>) -> PyResult<()> {
        self.inner_mut()?.config = config;
        Ok(())
    }

    /// Updates the runtime execution algorithm ID before registration.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is busy under queued delivery.
    pub fn set_exec_algorithm_id(&mut self, exec_algorithm_id: ExecAlgorithmId) -> PyResult<()> {
        let actor_id = ActorId::new(exec_algorithm_id.inner());
        let mut inner = self.inner_mut()?;

        inner.core.config.exec_algorithm_id = Some(exec_algorithm_id);
        inner.core.exec_algorithm_id = exec_algorithm_id;
        inner.core.actor.actor_id = actor_id;
        inner.core.actor.config.actor_id = Some(actor_id);
        inner.logger = PyLogger::new(inner.core.actor.actor_id.as_str());
        Ok(())
    }

    /// Updates the runtime `log_events` setting.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is busy under queued delivery.
    pub fn set_log_events(&mut self, log_events: bool) -> PyResult<()> {
        let mut inner = self.inner_mut()?;
        inner.core.config.log_events = log_events;
        inner.core.actor.config.log_events = log_events;
        Ok(())
    }

    /// Updates the runtime `log_commands` setting.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is busy under queued delivery.
    pub fn set_log_commands(&mut self, log_commands: bool) -> PyResult<()> {
        let mut inner = self.inner_mut()?;
        inner.core.config.log_commands = log_commands;
        inner.core.actor.config.log_commands = log_commands;
        Ok(())
    }

    /// Updates the runtime `use_hyphens_in_client_order_ids` setting.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is busy under queued delivery.
    pub fn set_use_hyphens_in_client_order_ids(
        &mut self,
        use_hyphens: Option<bool>,
    ) -> PyResult<()> {
        self.inner_mut()?
            .core
            .config
            .use_hyphens_in_client_order_ids = use_hyphens;
        Ok(())
    }

    /// Returns the execution algorithm ID.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is busy under queued delivery.
    pub fn exec_algorithm_id(&self) -> PyResult<ExecAlgorithmId> {
        Ok(self.inner()?.core.exec_algorithm_id)
    }

    /// Registers this execution algorithm with a trader without transitioning it to `Ready`.
    ///
    /// Registration binds the component clock, cache, and portfolio and installs the default
    /// time-event handler. Call [`Self::register_in_global_registries`] next so that registry
    /// lookups can reach the algorithm.
    ///
    /// # Errors
    ///
    /// Returns an error if the algorithm is already registered or cannot transition to `Ready`.
    pub fn register_without_initialize(
        &mut self,
        trader_id: TraderId,
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
        portfolio: Rc<RefCell<Portfolio>>,
    ) -> anyhow::Result<()> {
        let mut inner = self.inner_mut()?;
        register_data_actor_without_initialize(&mut *inner, trader_id, clock, cache)?;
        inner.core.set_portfolio(portfolio);
        Ok(())
    }

    /// Registers this execution algorithm with a trader and initializes it to `Ready`.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - The algorithm is already registered.
    /// - The algorithm cannot transition to `Ready`.
    pub fn register(
        &mut self,
        trader_id: TraderId,
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
        portfolio: Rc<RefCell<Portfolio>>,
    ) -> anyhow::Result<()> {
        self.register_without_initialize(trader_id, clock, cache, portfolio)?;
        let mut inner = self.inner_mut()?;
        Component::initialize(&mut *inner)
    }

    /// Registers this execution algorithm in the global component, actor, and wrapper registries.
    ///
    /// The component and actor registries hold the shared inner state, not this wrapper, so
    /// registry lookups and every clone of this wrapper reach one allocation. The wrapper registry
    /// retains the Python object, which the inner state only weakly references.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - No Python wrapper is attached.
    /// - The attached Python wrapper has already been collected.
    ///
    /// Nothing is registered in either case.
    pub fn register_in_global_registries(&self) -> PyResult<()> {
        let inner = self.inner()?;
        let component_id = Component::component_id(&*inner);
        let actor_id = Actor::id(&*inner);

        let Some(wrapper) = inner.python_instance()? else {
            return Err(to_pyruntime_err(format!(
                "Cannot register execution algorithm {actor_id} without a Python wrapper, call `set_python_instance` first"
            )));
        };

        let inner_ref: Rc<UnsafeCell<PyExecutionAlgorithmInner>> = self.inner.clone();

        let component_trait_ref: Rc<UnsafeCell<dyn Component>> = inner_ref.clone();
        with_component_registry(|registry| {
            registry.insert(component_id.inner(), component_trait_ref);
        });

        let actor_trait_ref: Rc<UnsafeCell<dyn Actor>> = inner_ref;
        with_actor_registry(|registry| registry.insert(actor_id, actor_trait_ref));

        retain_python_wrapper(component_id, wrapper, inner.core.actor.message_bus());

        Ok(())
    }

    fn tags_to_ustr(tags: Option<Vec<String>>) -> Option<Vec<Ustr>> {
        tags.map(|tags| tags.into_iter().map(|s| Ustr::from(&s)).collect())
    }

    fn primary_order_for_spawn(
        &self,
        py: Python<'_>,
        primary: Py<PyAny>,
        quantity: Quantity,
        reduce_primary: bool,
    ) -> PyResult<OrderAny> {
        if !self.inner()?.core.actor.is_registered() {
            return Err(to_pyruntime_err(
                "ExecutionAlgorithm must be registered before spawning orders",
            ));
        }

        let primary = pyobject_to_order_any(py, primary)?;
        let cached_primary = {
            let inner = self.inner()?;
            let cache = inner.core.actor.cache_ref();
            cache
                .order(&primary.client_order_id())
                .map(|order| order.clone())
        };

        let primary = if reduce_primary {
            cached_primary.ok_or_else(|| {
                to_pyruntime_err(format!(
                    "Cannot reduce primary order {}: order not found in cache",
                    primary.client_order_id()
                ))
            })?
        } else {
            cached_primary.unwrap_or(primary)
        };

        if reduce_primary && quantity > primary.leaves_qty() {
            return Err(to_pyvalue_err(format!(
                "Spawn quantity {quantity} exceeds primary leaves_qty {}",
                primary.leaves_qty()
            )));
        }

        if reduce_primary && primary.is_closed() {
            return Err(to_pyvalue_err(format!(
                "Cannot reduce closed primary order {}",
                primary.client_order_id()
            )));
        }

        Ok(primary)
    }
}

impl DataActorNative for PyExecutionAlgorithmInner {
    fn core(&self) -> &DataActorCore {
        DataActorNative::core(&self.core)
    }

    fn core_mut(&mut self) -> &mut DataActorCore {
        DataActorNative::core_mut(&mut self.core)
    }
}

impl ExecutionAlgorithmNative for PyExecutionAlgorithmInner {
    fn exec_algorithm_core(&self) -> &ExecutionAlgorithmCore {
        &self.core
    }

    fn exec_algorithm_core_mut(&mut self) -> &mut ExecutionAlgorithmCore {
        &mut self.core
    }
}

impl ExecutionAlgorithm for PyExecutionAlgorithmInner {
    fn on_order(&mut self, order: OrderAny) -> anyhow::Result<()> {
        self.dispatch_on_order(order)
            .map_err(|e| anyhow::anyhow!("Python on_order failed:\n{}", format_exception(&e)))
    }

    fn on_order_list(
        &mut self,
        _order_list: OrderList,
        _orders: Vec<OrderAny>,
    ) -> anyhow::Result<()> {
        Err(direct_call_error("on_order_list"))
    }

    fn run_execute(entry: &ActorEntry<Self>, command: TradingCommand) -> anyhow::Result<()> {
        match with_denials(|events| entry.step(|algo| begin_execute(algo, command, events))?)? {
            Some(primary) => Self::call_primary_hook(entry, primary),
            None => Ok(()),
        }
    }

    fn on_start(&mut self) -> anyhow::Result<()> {
        log::info!("Starting {}", self.core.exec_algorithm_id);
        Ok(())
    }

    fn on_stop(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    fn on_time_event(&mut self, _event: &TimeEvent) -> anyhow::Result<()> {
        Ok(())
    }

    fn on_order_initialized(&mut self, event: OrderInitialized) {
        call_specific_hook(self, Event::Order(OrderEventAny::Initialized(event)));
    }

    fn on_order_denied(&mut self, event: OrderDenied) {
        call_specific_hook(self, Event::Order(OrderEventAny::Denied(event)));
    }

    fn on_order_emulated(&mut self, event: OrderEmulated) {
        call_specific_hook(self, Event::Order(OrderEventAny::Emulated(event)));
    }

    fn on_order_released(&mut self, event: OrderReleased) {
        call_specific_hook(self, Event::Order(OrderEventAny::Released(event)));
    }

    fn on_order_submitted(&mut self, event: OrderSubmitted) {
        call_specific_hook(self, Event::Order(OrderEventAny::Submitted(event)));
    }

    fn on_order_rejected(&mut self, event: OrderRejected) {
        call_specific_hook(self, Event::Order(OrderEventAny::Rejected(event)));
    }

    fn on_order_accepted(&mut self, event: OrderAccepted) {
        call_specific_hook(self, Event::Order(OrderEventAny::Accepted(event)));
    }

    fn on_algo_order_canceled(&mut self, event: OrderCanceled) {
        call_specific_hook(self, Event::Order(OrderEventAny::Canceled(event)));
    }

    fn on_order_expired(&mut self, event: OrderExpired) {
        call_specific_hook(self, Event::Order(OrderEventAny::Expired(event)));
    }

    fn on_order_triggered(&mut self, event: OrderTriggered) {
        call_specific_hook(self, Event::Order(OrderEventAny::Triggered(event)));
    }

    fn on_order_pending_update(&mut self, event: OrderPendingUpdate) {
        call_specific_hook(self, Event::Order(OrderEventAny::PendingUpdate(event)));
    }

    fn on_order_pending_cancel(&mut self, event: OrderPendingCancel) {
        call_specific_hook(self, Event::Order(OrderEventAny::PendingCancel(event)));
    }

    fn on_order_modify_denied(&mut self, event: OrderModifyDenied) {
        call_specific_hook(self, Event::Order(OrderEventAny::ModifyDenied(event)));
    }

    fn on_order_modify_rejected(&mut self, event: OrderModifyRejected) {
        call_specific_hook(self, Event::Order(OrderEventAny::ModifyRejected(event)));
    }

    fn on_order_cancel_denied(&mut self, event: OrderCancelDenied) {
        call_specific_hook(self, Event::Order(OrderEventAny::CancelDenied(event)));
    }

    fn on_order_cancel_rejected(&mut self, event: OrderCancelRejected) {
        call_specific_hook(self, Event::Order(OrderEventAny::CancelRejected(event)));
    }

    fn on_order_updated(&mut self, event: OrderUpdated) {
        call_specific_hook(self, Event::Order(OrderEventAny::Updated(event)));
    }

    fn on_algo_order_filled(&mut self, event: OrderFilled) {
        call_specific_hook(self, Event::Order(OrderEventAny::Filled(event)));
    }

    fn on_order_fill_voided(&mut self, event: &OrderFillVoided) {
        call_specific_hook(self, Event::Order(OrderEventAny::FillVoided(event.clone())));
    }

    fn on_order_event(&mut self, event: OrderEventAny) {
        call_aggregate_hook(self, Event::Order(event));
    }

    fn on_position_opened(&mut self, event: PositionOpened) {
        call_specific_hook(self, Event::Position(PositionEvent::PositionOpened(event)));
    }

    fn on_position_changed(&mut self, event: PositionChanged) {
        call_specific_hook(self, Event::Position(PositionEvent::PositionChanged(event)));
    }

    fn on_position_closed(&mut self, event: PositionClosed) {
        call_specific_hook(self, Event::Position(PositionEvent::PositionClosed(event)));
    }

    fn on_position_event(&mut self, event: PositionEvent) {
        call_aggregate_hook(self, Event::Position(event));
    }
}

impl DataActor for PyExecutionAlgorithmInner {
    fn queue<E: CallbackPayload>(actor_id: Ustr, event: &E, _handler: fn(&mut Self, &E)) -> bool {
        queue::<Self, Callback, E>(actor_id, event, Callback::new)
    }

    fn detached_hook(&mut self, operation: Lifecycle) -> Option<DetachedHook> {
        let result = match operation {
            Lifecycle::Start => ExecutionAlgorithm::on_start(self),
            Lifecycle::Stop => ExecutionAlgorithm::on_stop(self),
            Lifecycle::Resume => ExecutionAlgorithm::on_resume(self),
            Lifecycle::Reset => ExecutionAlgorithm::on_reset(self),
            Lifecycle::Degrade | Lifecycle::Fault | Lifecycle::Dispose => Ok(()),
        };

        let call = self.hook(lifecycle_hook_name(operation));
        Some(lifecycle_hook(result, call))
    }

    fn detached_component_state_hook(
        &mut self,
        event: &ComponentStateChanged,
    ) -> Option<DetachedHook> {
        Some(component_state_hook(self, event))
    }

    reject_direct_hooks!(
        on_start, on_stop, on_resume, on_degrade, on_fault, on_reset, on_dispose
    );

    fn on_time_event(&mut self, event: &TimeEvent) -> anyhow::Result<()> {
        ExecutionAlgorithm::on_time_event(self, event)?;
        call_data_hook(self.python_instance(), event)
    }

    fn on_signal(&mut self, signal: &Signal) -> anyhow::Result<()> {
        call_data_hook(self.python_instance(), signal)
    }

    fn on_component_state(&mut self, event: &ComponentStateChanged) -> anyhow::Result<()> {
        call_data_hook(self.python_instance(), event)
    }

    fn on_queue_state(&mut self, event: &QueueStateChanged) -> anyhow::Result<()> {
        call_data_hook(self.python_instance(), event)
    }

    fn on_socket_state(&mut self, event: &SocketStateChanged) -> anyhow::Result<()> {
        call_data_hook(self.python_instance(), event)
    }
}

impl HookOwner for PyExecutionAlgorithmInner {
    fn instance(&self) -> Option<Rc<Py<PyWeakrefReference>>> {
        self.py_self.clone()
    }
}

impl Backend for PyExecutionAlgorithmInner {
    fn logger(&self) -> &PyLogger {
        &self.logger
    }

    // The trader owns the wrapper for as long as the algorithm stays registered, so a collected
    // wrapper propagates as an error rather than a skipped callback.
    fn python_instance(&self) -> PyResult<Option<Py<PyAny>>> {
        upgrade_py_weakref(self.py_self.as_deref(), &self.core.exec_algorithm_id)
    }

    fn maintain_order_event(&mut self, event: &OrderEventAny, current: bool) -> bool {
        maintain_order_event(self, event, current)
    }

    fn maintain_position_event(&mut self, event: &PositionEvent, current: bool) -> bool {
        maintain_position_event(self, event, current)
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pyo3::pymethods]
#[allow(
    clippy::large_types_passed_by_value,
    reason = "PyO3 callbacks accept Python-owned event values"
)]
impl PyExecutionAlgorithm {
    /// Creates a new [`PyExecutionAlgorithm`] instance.
    #[new]
    #[gen_stub(override_return_type(type_repr = "typing.Self", imports = ("typing",)))]
    #[pyo3(signature = (config=None))]
    fn py_new(config: Option<Py<PyAny>>) -> Self {
        let algorithm_config = config
            .as_ref()
            .and_then(|obj| Python::attach(|py| obj.extract::<ExecutionAlgorithmConfig>(py).ok()));
        Self::with_retained_config(algorithm_config, config)
    }

    /// Captures the Python self reference for Rust→Python event dispatch.
    #[pyo3(signature = (config=None))]
    fn __init__(slf: &Bound<'_, Self>, config: Option<Py<PyAny>>) -> PyResult<()> {
        let retained_config = if config.is_none() {
            slf.borrow()
                .inner()?
                .config
                .as_ref()
                .map(|config| config.clone_ref(slf.py()))
        } else {
            None
        };

        let has_configured_id = if let Some(config) = config.as_ref().or(retained_config.as_ref()) {
            // An access conflict stays a `RuntimeError`; any other failure is an invalid config
            Python::attach(|py| slf.borrow_mut().configure_from_py_config(config.bind(py)))
                .map_err(|e| e.downcast::<PyErr>().unwrap_or_else(to_pyvalue_err))?
        } else {
            false
        };

        if !has_configured_id {
            let py_type = slf.get_type();
            let type_name = py_type.name()?;
            let exec_algorithm_id =
                ExecAlgorithmId::new_checked(type_name.to_str()?).map_err(to_pyvalue_err)?;
            slf.borrow_mut().set_exec_algorithm_id(exec_algorithm_id)?;
        }
        let mut borrowed = slf.borrow_mut();
        borrowed.set_python_instance(slf.as_any())?;
        if config.is_some() {
            borrowed.set_config(config)?;
        }
        Ok(())
    }

    #[getter]
    #[pyo3(name = "trader_id")]
    fn py_trader_id(&self) -> PyResult<Option<TraderId>> {
        Ok(self.inner()?.core.actor.trader_id())
    }

    #[getter]
    #[pyo3(name = "exec_algorithm_id")]
    fn py_exec_algorithm_id(&self) -> PyResult<ExecAlgorithmId> {
        self.exec_algorithm_id()
    }

    #[getter]
    #[pyo3(name = "config")]
    fn py_config(&self, py: Python<'_>) -> PyResult<Option<Py<PyAny>>> {
        Ok(self
            .inner()?
            .config
            .as_ref()
            .map(|config| config.clone_ref(py)))
    }

    /// Returns an importable configuration for this execution algorithm.
    #[pyo3(name = "to_importable_config")]
    fn py_to_importable_config(
        &self,
        py: Python<'_>,
    ) -> PyResult<ImportableExecutionAlgorithmConfig> {
        let py_self = self
            .inner()?
            .python_instance()?
            .ok_or_else(|| to_pyruntime_err("Python execution algorithm instance is not set"))?;
        let exec_algorithm_path = py_type_path(py_self.bind(py))?;

        // The config is read through Python, so the access ends first
        let config = self
            .inner()?
            .config
            .as_ref()
            .map(|config| config.clone_ref(py));

        let Some(config) = config else {
            return Ok(ImportableExecutionAlgorithmConfig {
                exec_algorithm_path,
                config_path: String::new(),
                config: HashMap::new(),
            });
        };
        let config = config.bind(py);

        Ok(ImportableExecutionAlgorithmConfig {
            exec_algorithm_path,
            config_path: py_type_path(config)?,
            config: py_config_to_json(config)?,
        })
    }

    #[getter]
    #[pyo3(name = "clock")]
    fn py_clock(&self) -> PyResult<Option<PyClock>> {
        let inner = self.inner()?;
        let actor = &inner.core.actor;
        Ok(actor
            .is_registered()
            .then(|| PyClock::from_rc(actor.clock_rc())))
    }

    #[getter]
    #[pyo3(name = "cache")]
    fn py_cache(&self) -> PyResult<Option<PyCache>> {
        let inner = self.inner()?;
        let actor = &inner.core.actor;
        Ok(actor
            .is_registered()
            .then(|| PyCache::from_rc(actor.cache_rc())))
    }

    #[getter]
    #[pyo3(name = "portfolio")]
    fn py_portfolio(&self) -> PyResult<PyPortfolio> {
        if self.inner()?.core.actor.is_registered() {
            Ok(PyPortfolio::from_rc(self.inner()?.portfolio_rc()))
        } else {
            Err(to_pyruntime_err(
                "ExecutionAlgorithm must be registered with a trader before accessing portfolio",
            ))
        }
    }

    #[getter]
    #[pyo3(name = "log")]
    fn py_log(&self) -> PyResult<PyLogger> {
        Ok(self.inner()?.logger.clone())
    }

    #[getter]
    #[pyo3(name = "state")]
    fn py_state(&self) -> PyResult<ComponentState> {
        Ok(self.inner()?.core.actor.state())
    }

    #[pyo3(name = "is_registered")]
    fn py_is_registered(&self) -> PyResult<bool> {
        Ok(self.inner()?.core.actor.is_registered())
    }

    #[pyo3(name = "is_ready")]
    fn py_is_ready(&self) -> PyResult<bool> {
        Ok(Component::is_ready(&*self.inner()?))
    }

    #[pyo3(name = "is_running")]
    fn py_is_running(&self) -> PyResult<bool> {
        Ok(Component::is_running(&*self.inner()?))
    }

    #[pyo3(name = "is_stopped")]
    fn py_is_stopped(&self) -> PyResult<bool> {
        Ok(Component::is_stopped(&*self.inner()?))
    }

    #[pyo3(name = "is_disposed")]
    fn py_is_disposed(&self) -> PyResult<bool> {
        Ok(Component::is_disposed(&*self.inner()?))
    }

    #[pyo3(name = "is_degraded")]
    fn py_is_degraded(&self) -> PyResult<bool> {
        Ok(Component::is_degraded(&*self.inner()?))
    }

    #[pyo3(name = "is_faulted")]
    fn py_is_faulted(&self) -> PyResult<bool> {
        Ok(Component::is_faulted(&*self.inner()?))
    }

    #[pyo3(name = "start")]
    fn py_start(slf: PyRef<'_, Self>) -> PyResult<()> {
        Self::lifecycle(slf, Lifecycle::Start)
    }

    #[pyo3(name = "stop")]
    fn py_stop(slf: PyRef<'_, Self>) -> PyResult<()> {
        Self::lifecycle(slf, Lifecycle::Stop)
    }

    #[pyo3(name = "resume")]
    fn py_resume(slf: PyRef<'_, Self>) -> PyResult<()> {
        Self::lifecycle(slf, Lifecycle::Resume)
    }

    #[pyo3(name = "reset")]
    fn py_reset(slf: PyRef<'_, Self>) -> PyResult<()> {
        Self::lifecycle(slf, Lifecycle::Reset)
    }

    #[pyo3(name = "dispose")]
    fn py_dispose(slf: PyRef<'_, Self>) -> PyResult<()> {
        Self::lifecycle(slf, Lifecycle::Dispose)
    }

    #[pyo3(name = "degrade")]
    fn py_degrade(slf: PyRef<'_, Self>) -> PyResult<()> {
        Self::lifecycle(slf, Lifecycle::Degrade)
    }

    #[pyo3(name = "fault")]
    fn py_fault(slf: PyRef<'_, Self>) -> PyResult<()> {
        Self::lifecycle(slf, Lifecycle::Fault)
    }

    #[pyo3(name = "publish_data")]
    fn py_publish_data(&self, data_type: &DataType, data: &CustomData) -> PyResult<()> {
        self.ensure_registered_for_data()?;
        validate_custom_topic(data_type).map_err(to_pyvalue_err)?;

        // The publication runs with access released, so a synchronous subscriber can use this
        // component
        publish_custom_data(data_type, data);
        Ok(())
    }

    #[pyo3(name = "publish_signal")]
    #[pyo3(signature = (name, value, ts_event=0))]
    #[expect(
        clippy::needless_pass_by_value,
        reason = "PyO3 accepts an owned PyAny handle for Python signal values"
    )]
    fn py_publish_signal(
        &self,
        py: Python<'_>,
        name: &str,
        value: Py<PyAny>,
        ts_event: u64,
    ) -> PyResult<()> {
        self.ensure_registered_for_data()?;
        let value_str: String = value.bind(py).str()?.extract()?;
        let ts_event = UnixNanos::from(ts_event);
        let data = self.inner()?.core().signal_data(name, value_str, ts_event);
        validate_custom_topic(&data.data_type).map_err(to_pyvalue_err)?;

        // The publication runs with access released, so a synchronous subscriber can use this
        // component
        publish_custom_data(&data.data_type, &data);
        Ok(())
    }

    #[pyo3(name = "subscribe_signal")]
    #[pyo3(signature = (name="", priority=None))]
    fn py_subscribe_signal(&mut self, name: &str, priority: Option<u32>) -> PyResult<()> {
        self.ensure_registered()?;
        DataActor::subscribe_signal(&mut *self.inner_mut()?, name, priority);
        Ok(())
    }

    #[pyo3(name = "subscribe_component_state")]
    #[pyo3(signature = (component_id=None, priority=None))]
    fn py_subscribe_component_state(
        &mut self,
        #[gen_stub(override_type(
            type_repr = "model.ComponentId | model.ActorId | model.StrategyId | model.ExecAlgorithmId | None"
        ))]
        component_id: Option<&Bound<'_, PyAny>>,
        priority: Option<u32>,
    ) -> PyResult<()> {
        self.ensure_registered()?;
        let component_id = component_id.map(extract_component_id).transpose()?;
        DataActor::subscribe_component_state(&mut *self.inner_mut()?, component_id, priority);
        Ok(())
    }

    #[pyo3(name = "subscribe_queue_state")]
    #[pyo3(signature = (channel=None, priority=None))]
    fn py_subscribe_queue_state(
        &mut self,
        channel: Option<SystemChannel>,
        priority: Option<u32>,
    ) -> PyResult<()> {
        self.ensure_registered()?;
        DataActor::subscribe_queue_state(&mut *self.inner_mut()?, channel, priority);
        Ok(())
    }

    #[pyo3(name = "subscribe_socket_state")]
    #[pyo3(signature = (client_id=None, endpoint=None, priority=None))]
    fn py_subscribe_socket_state(
        &mut self,
        client_id: Option<ClientId>,
        endpoint: Option<&str>,
        priority: Option<u32>,
    ) -> PyResult<()> {
        self.ensure_registered()?;
        DataActor::subscribe_socket_state(&mut *self.inner_mut()?, client_id, endpoint, priority);
        Ok(())
    }

    #[pyo3(name = "unsubscribe_signal")]
    #[pyo3(signature = (name=""))]
    fn py_unsubscribe_signal(&mut self, name: &str) -> PyResult<()> {
        self.ensure_registered()?;
        DataActor::unsubscribe_signal(&mut *self.inner_mut()?, name);
        Ok(())
    }

    #[pyo3(name = "unsubscribe_component_state")]
    #[pyo3(signature = (component_id=None))]
    fn py_unsubscribe_component_state(
        &mut self,
        #[gen_stub(override_type(
            type_repr = "model.ComponentId | model.ActorId | model.StrategyId | model.ExecAlgorithmId | None"
        ))]
        component_id: Option<&Bound<'_, PyAny>>,
    ) -> PyResult<()> {
        self.ensure_registered()?;
        let component_id = component_id.map(extract_component_id).transpose()?;
        DataActor::unsubscribe_component_state(&mut *self.inner_mut()?, component_id);
        Ok(())
    }

    #[pyo3(name = "unsubscribe_queue_state")]
    #[pyo3(signature = (channel=None))]
    fn py_unsubscribe_queue_state(&mut self, channel: Option<SystemChannel>) -> PyResult<()> {
        self.ensure_registered()?;
        DataActor::unsubscribe_queue_state(&mut *self.inner_mut()?, channel);
        Ok(())
    }

    #[pyo3(name = "unsubscribe_socket_state")]
    #[pyo3(signature = (client_id=None, endpoint=None))]
    fn py_unsubscribe_socket_state(
        &mut self,
        client_id: Option<ClientId>,
        endpoint: Option<&str>,
    ) -> PyResult<()> {
        self.ensure_registered()?;
        DataActor::unsubscribe_socket_state(&mut *self.inner_mut()?, client_id, endpoint);
        Ok(())
    }

    #[pyo3(name = "on_start")]
    fn py_on_start(_slf: &Bound<'_, Self>) {}

    #[pyo3(name = "on_stop")]
    fn py_on_stop(_slf: &Bound<'_, Self>) {}

    #[pyo3(name = "on_resume")]
    fn py_on_resume(_slf: &Bound<'_, Self>) {}

    #[pyo3(name = "on_reset")]
    fn py_on_reset(_slf: &Bound<'_, Self>) {}

    #[pyo3(name = "on_dispose")]
    fn py_on_dispose(_slf: &Bound<'_, Self>) {}

    #[pyo3(name = "on_degrade")]
    fn py_on_degrade(_slf: &Bound<'_, Self>) {}

    #[pyo3(name = "on_fault")]
    fn py_on_fault(_slf: &Bound<'_, Self>) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_time_event")]
    fn py_on_time_event(_slf: &Bound<'_, Self>, event: TimeEvent) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_signal")]
    fn py_on_signal(_slf: &Bound<'_, Self>, signal: &Signal) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_component_state")]
    fn py_on_component_state(_slf: &Bound<'_, Self>, event: ComponentStateChanged) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_queue_state")]
    fn py_on_queue_state(_slf: &Bound<'_, Self>, event: QueueStateChanged) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_socket_state")]
    fn py_on_socket_state(_slf: &Bound<'_, Self>, event: SocketStateChanged) {}

    #[allow(clippy::needless_pass_by_value)]
    #[pyo3(name = "execute")]
    fn py_execute(_slf: &Bound<'_, Self>, command: Py<PyAny>) -> PyResult<()> {
        let _ = command;
        Err(to_pyruntime_err(
            "ExecutionAlgorithm.execute is invoked by the v2 runtime endpoint",
        ))
    }

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_order")]
    fn py_on_order(_slf: &Bound<'_, Self>, order: Py<PyAny>) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_order_list")]
    fn py_on_order_list(_slf: &Bound<'_, Self>, order_list: Py<PyAny>, orders: Py<PyAny>) {}

    #[pyo3(name = "spawn_market")]
    #[pyo3(signature = (
        primary,
        quantity,
        time_in_force = TimeInForce::Gtc,
        reduce_only = false,
        tags = None,
        reduce_primary = true
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_spawn_market(
        &mut self,
        py: Python<'_>,
        primary: Py<PyAny>,
        quantity: Quantity,
        time_in_force: TimeInForce,
        reduce_only: bool,
        tags: Option<Vec<String>>,
        reduce_primary: bool,
    ) -> PyResult<MarketOrder> {
        let mut primary = self.primary_order_for_spawn(py, primary, quantity, reduce_primary)?;
        ExecutionAlgorithm::spawn_market(
            &mut *self.inner_mut()?,
            &mut primary,
            quantity,
            time_in_force,
            reduce_only,
            Self::tags_to_ustr(tags),
            reduce_primary,
        )
        .map_err(to_pyvalue_err)
    }

    #[pyo3(name = "spawn_limit")]
    #[pyo3(signature = (
        primary,
        quantity,
        price,
        time_in_force = TimeInForce::Gtc,
        expire_time = None,
        post_only = false,
        reduce_only = false,
        display_qty = None,
        emulation_trigger = None,
        tags = None,
        reduce_primary = true
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_spawn_limit(
        &mut self,
        py: Python<'_>,
        primary: Py<PyAny>,
        quantity: Quantity,
        price: Price,
        time_in_force: TimeInForce,
        expire_time: Option<Timestamp>,
        post_only: bool,
        reduce_only: bool,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        tags: Option<Vec<String>>,
        reduce_primary: bool,
    ) -> PyResult<LimitOrder> {
        let mut primary = self.primary_order_for_spawn(py, primary, quantity, reduce_primary)?;
        ExecutionAlgorithm::spawn_limit(
            &mut *self.inner_mut()?,
            &mut primary,
            quantity,
            price,
            time_in_force,
            expire_time.map(UnixNanos::from),
            post_only,
            reduce_only,
            display_qty,
            emulation_trigger,
            Self::tags_to_ustr(tags),
            reduce_primary,
        )
        .map_err(to_pyvalue_err)
    }

    #[pyo3(name = "spawn_market_to_limit")]
    #[pyo3(signature = (
        primary,
        quantity,
        time_in_force = TimeInForce::Gtc,
        expire_time = None,
        reduce_only = false,
        display_qty = None,
        emulation_trigger = None,
        tags = None,
        reduce_primary = true
    ))]
    #[expect(clippy::too_many_arguments)]
    fn py_spawn_market_to_limit(
        &mut self,
        py: Python<'_>,
        primary: Py<PyAny>,
        quantity: Quantity,
        time_in_force: TimeInForce,
        expire_time: Option<Timestamp>,
        reduce_only: bool,
        display_qty: Option<Quantity>,
        emulation_trigger: Option<TriggerType>,
        tags: Option<Vec<String>>,
        reduce_primary: bool,
    ) -> PyResult<MarketToLimitOrder> {
        let mut primary = self.primary_order_for_spawn(py, primary, quantity, reduce_primary)?;
        ExecutionAlgorithm::spawn_market_to_limit(
            &mut *self.inner_mut()?,
            &mut primary,
            quantity,
            time_in_force,
            expire_time.map(UnixNanos::from),
            reduce_only,
            display_qty,
            emulation_trigger,
            Self::tags_to_ustr(tags),
            reduce_primary,
        )
        .map_err(to_pyvalue_err)
    }

    #[pyo3(name = "deny_order")]
    fn py_deny_order(&mut self, py: Python<'_>, order: Py<PyAny>, reason: &str) -> PyResult<()> {
        let order = pyobject_to_order_any(py, order)?;
        ExecutionAlgorithm::deny_order(&mut *self.inner_mut()?, &order, Ustr::from(reason))
            .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "submit_order")]
    #[pyo3(signature = (order, position_id=None, client_id=None))]
    fn py_submit_order(
        &mut self,
        py: Python<'_>,
        order: Py<PyAny>,
        position_id: Option<PositionId>,
        client_id: Option<ClientId>,
    ) -> PyResult<()> {
        let order = pyobject_to_order_any(py, order)?;
        let order = self.resolve_order(order)?;
        ExecutionAlgorithm::submit_order(&mut *self.inner_mut()?, order, position_id, client_id)
            .map_err(|e| {
                if e.downcast_ref::<EmulatedOrderSubmissionError>().is_some() {
                    to_pyvalue_err(e)
                } else {
                    to_pyruntime_err(e)
                }
            })
    }

    #[pyo3(name = "modify_order")]
    #[pyo3(signature = (order, quantity=None, price=None, trigger_price=None, client_id=None))]
    fn py_modify_order(
        &mut self,
        py: Python<'_>,
        order: Py<PyAny>,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
        client_id: Option<ClientId>,
    ) -> PyResult<()> {
        let order = pyobject_to_order_any(py, order)?;
        let mut order = self.resolve_order(order)?;
        ExecutionAlgorithm::modify_order(
            &mut *self.inner_mut()?,
            &mut order,
            quantity,
            price,
            trigger_price,
            client_id,
        )
        .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "modify_order_in_place")]
    #[pyo3(signature = (order, quantity=None, price=None, trigger_price=None))]
    fn py_modify_order_in_place(
        &mut self,
        py: Python<'_>,
        order: Py<PyAny>,
        quantity: Option<Quantity>,
        price: Option<Price>,
        trigger_price: Option<Price>,
    ) -> PyResult<()> {
        let order = pyobject_to_order_any(py, order)?;
        let mut order = self.resolve_order(order)?;
        ExecutionAlgorithm::modify_order_in_place(
            &mut *self.inner_mut()?,
            &mut order,
            quantity,
            price,
            trigger_price,
        )
        .map_err(to_pyruntime_err)
    }

    #[pyo3(name = "cancel_order")]
    #[pyo3(signature = (order, client_id=None))]
    fn py_cancel_order(
        &mut self,
        py: Python<'_>,
        order: Py<PyAny>,
        client_id: Option<ClientId>,
    ) -> PyResult<()> {
        let order = pyobject_to_order_any(py, order)?;
        let mut order = self.resolve_order(order)?;
        ExecutionAlgorithm::cancel_order(&mut *self.inner_mut()?, &mut order, client_id)
            .map_err(to_pyruntime_err)
    }

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_order_initialized")]
    fn py_on_order_initialized(_slf: &Bound<'_, Self>, event: OrderInitialized) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_order_event")]
    fn py_on_order_event(_slf: &Bound<'_, Self>, event: Py<PyAny>) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_denied")]
    fn py_on_order_denied(_slf: &Bound<'_, Self>, event: OrderDenied) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_emulated")]
    fn py_on_order_emulated(_slf: &Bound<'_, Self>, event: OrderEmulated) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_released")]
    fn py_on_order_released(_slf: &Bound<'_, Self>, event: OrderReleased) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_submitted")]
    fn py_on_order_submitted(_slf: &Bound<'_, Self>, event: OrderSubmitted) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_rejected")]
    fn py_on_order_rejected(_slf: &Bound<'_, Self>, event: OrderRejected) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_accepted")]
    fn py_on_order_accepted(_slf: &Bound<'_, Self>, event: OrderAccepted) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_expired")]
    fn py_on_order_expired(_slf: &Bound<'_, Self>, event: OrderExpired) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_triggered")]
    fn py_on_order_triggered(_slf: &Bound<'_, Self>, event: OrderTriggered) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_pending_update")]
    fn py_on_order_pending_update(_slf: &Bound<'_, Self>, event: OrderPendingUpdate) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_pending_cancel")]
    fn py_on_order_pending_cancel(_slf: &Bound<'_, Self>, event: OrderPendingCancel) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_modify_denied")]
    fn py_on_order_modify_denied(_slf: &Bound<'_, Self>, event: OrderModifyDenied) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_modify_rejected")]
    fn py_on_order_modify_rejected(_slf: &Bound<'_, Self>, event: OrderModifyRejected) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_cancel_denied")]
    fn py_on_order_cancel_denied(_slf: &Bound<'_, Self>, event: OrderCancelDenied) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_cancel_rejected")]
    fn py_on_order_cancel_rejected(_slf: &Bound<'_, Self>, event: OrderCancelRejected) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_updated")]
    fn py_on_order_updated(_slf: &Bound<'_, Self>, event: OrderUpdated) {}

    #[allow(unused_variables)]
    #[pyo3(name = "on_order_canceled")]
    fn py_on_order_canceled(_slf: &Bound<'_, Self>, event: OrderCanceled) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_order_filled")]
    fn py_on_order_filled(_slf: &Bound<'_, Self>, event: OrderFilled) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_order_fill_voided")]
    fn py_on_order_fill_voided(_slf: &Bound<'_, Self>, event: OrderFillVoided) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_position_opened")]
    fn py_on_position_opened(_slf: &Bound<'_, Self>, event: PositionOpened) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_position_event")]
    fn py_on_position_event(_slf: &Bound<'_, Self>, event: Py<PyAny>) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_position_changed")]
    fn py_on_position_changed(_slf: &Bound<'_, Self>, event: PositionChanged) {}

    #[allow(unused_variables, clippy::needless_pass_by_value)]
    #[pyo3(name = "on_position_closed")]
    fn py_on_position_closed(_slf: &Bound<'_, Self>, event: PositionClosed) {}
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pyo3::pymethods]
impl PyExecutionAlgorithm {
    #[pyo3(name = "publish_message", signature = (topic, message))]
    fn py_publish_message(
        slf: &Bound<'_, Self>,
        topic: &str,
        #[gen_stub(override_type(type_repr = "object"))] message: Py<PyAny>,
    ) -> PyResult<()> {
        let messages = get_python_message_bus(slf.as_any())?;
        messages.publish_message(topic, message)
    }

    #[pyo3(name = "subscribe_topic")]
    #[pyo3(signature = (topic, handler, priority=0))]
    fn py_subscribe_topic(
        slf: &Bound<'_, Self>,
        topic: &str,
        #[gen_stub(override_type(type_repr = "collections.abc.Callable[[object], None]", imports = ("collections.abc",)))]
        handler: Py<PyAny>,
        priority: u32,
    ) -> PyResult<()> {
        let messages = get_python_message_bus(slf.as_any())?;
        messages.subscribe_topic(slf.py(), topic, handler, priority)
    }

    #[pyo3(name = "unsubscribe_topic", signature = (topic, handler))]
    fn py_unsubscribe_topic(
        slf: &Bound<'_, Self>,
        topic: &str,
        #[gen_stub(override_type(type_repr = "collections.abc.Callable[[object], None]", imports = ("collections.abc",)))]
        handler: &Bound<'_, PyAny>,
    ) -> PyResult<()> {
        let messages = get_python_message_bus(slf.as_any())?;
        messages.unsubscribe_topic(topic, handler)
    }
}

impl PyExecutionAlgorithm {
    /// Applies Python configuration overrides.
    ///
    /// Returns whether the config supplied an execution algorithm ID.
    ///
    /// # Errors
    ///
    /// Returns an error if an ID has an unsupported type or invalid value, or if the algorithm
    /// is busy under queued delivery.
    pub fn configure_from_py_config(&mut self, config: &Bound<'_, PyAny>) -> anyhow::Result<bool> {
        let id = config
            .getattr("exec_algorithm_id")
            .ok()
            .filter(|id| !id.is_none())
            .or_else(|| config.getattr("actor_id").ok().filter(|id| !id.is_none()));
        let has_id = if let Some(id) = id {
            let exec_algorithm_id = if let Ok(exec_algorithm_id) = id.extract::<ExecAlgorithmId>() {
                exec_algorithm_id
            } else if let Ok(actor_id) = id.extract::<ActorId>() {
                ExecAlgorithmId::new_checked(actor_id.inner())?
            } else if let Ok(id) = id.extract::<String>() {
                ExecAlgorithmId::new_checked(&id)?
            } else {
                anyhow::bail!("Invalid `exec_algorithm_id`/`actor_id` type");
            };

            self.set_exec_algorithm_id(exec_algorithm_id)?;
            true
        } else {
            false
        };

        if let Ok(log_events) = config.getattr("log_events")
            && let Ok(log_events) = log_events.extract::<bool>()
        {
            self.set_log_events(log_events)?;
        }

        if let Ok(log_commands) = config.getattr("log_commands")
            && let Ok(log_commands) = log_commands.extract::<bool>()
        {
            self.set_log_commands(log_commands)?;
        }

        if let Ok(use_hyphens) = config.getattr("use_hyphens_in_client_order_ids")
            && let Ok(use_hyphens) = use_hyphens.extract::<Option<bool>>()
        {
            self.set_use_hyphens_in_client_order_ids(use_hyphens)?;
        }

        Ok(has_id)
    }

    fn resolve_order(&self, order: OrderAny) -> PyResult<OrderAny> {
        let cached = self
            .inner()?
            .try_cache_ref()
            .map_err(to_pyruntime_err)?
            .order_owned(&order.client_order_id());
        Ok(cached.unwrap_or(order))
    }

    fn ensure_registered_for_data(&self) -> PyResult<()> {
        if self.inner()?.core.actor.is_registered() {
            Ok(())
        } else {
            Err(to_pyruntime_err(
                "ExecutionAlgorithm must be registered before publishing data",
            ))
        }
    }

    fn ensure_registered(&self) -> PyResult<()> {
        if self.inner()?.core.actor.is_registered() {
            Ok(())
        } else {
            Err(to_pyruntime_err(
                "ExecutionAlgorithm must be registered before managing subscriptions",
            ))
        }
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pyo3::pymethods]
impl ExecutionAlgorithmConfig {
    /// Configuration for an execution algorithm.
    #[new]
    #[gen_stub(override_return_type(type_repr = "typing.Self", imports = ("typing",)))]
    #[pyo3(signature = (
        exec_algorithm_id=None,
        use_hyphens_in_client_order_ids=None,
        log_events=true,
        log_commands=true,
        **_kwargs
    ))]
    fn py_new(
        #[gen_stub(override_type(type_repr = "model.ExecAlgorithmId | str | None"))]
        exec_algorithm_id: Option<&Bound<'_, PyAny>>,
        use_hyphens_in_client_order_ids: Option<bool>,
        log_events: bool,
        log_commands: bool,
        _kwargs: Option<&Bound<'_, PyDict>>,
    ) -> PyResult<Self> {
        let exec_algorithm_id = exec_algorithm_id
            .map(|value| -> PyResult<ExecAlgorithmId> {
                if let Ok(exec_algorithm_id) = value.extract::<ExecAlgorithmId>() {
                    Ok(exec_algorithm_id)
                } else {
                    let value: String = value.extract()?;
                    ExecAlgorithmId::new_checked(&value).map_err(to_pyvalue_err)
                }
            })
            .transpose()?;

        Ok(Self {
            exec_algorithm_id,
            log_events,
            log_commands,
            use_hyphens_in_client_order_ids,
        })
    }

    #[getter]
    fn exec_algorithm_id(&self) -> Option<ExecAlgorithmId> {
        self.exec_algorithm_id
    }

    #[getter]
    fn use_hyphens_in_client_order_ids(&self) -> Option<bool> {
        self.use_hyphens_in_client_order_ids
    }

    #[getter]
    fn log_events(&self) -> bool {
        self.log_events
    }

    #[getter]
    fn log_commands(&self) -> bool {
        self.log_commands
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pyo3::pymethods]
impl ImportableExecutionAlgorithmConfig {
    /// Configuration for creating execution algorithms from importable paths.
    #[new]
    #[expect(clippy::needless_pass_by_value)]
    fn py_new(
        exec_algorithm_path: String,
        config_path: String,
        config: Py<PyDict>,
    ) -> PyResult<Self> {
        let json_config = Python::attach(|py| py_dict_to_json(config.bind(py)))?;

        Ok(Self {
            exec_algorithm_path,
            config_path,
            config: json_config,
        })
    }

    #[getter]
    fn exec_algorithm_path(&self) -> &String {
        &self.exec_algorithm_path
    }

    #[getter]
    fn config_path(&self) -> &String {
        &self.config_path
    }

    #[getter]
    fn config(&self, py: Python<'_>) -> PyResult<Py<PyDict>> {
        let py_dict = PyDict::new(py);

        for (key, value) in &self.config {
            let json_str = serde_json::to_string(value).map_err(to_pyvalue_err)?;
            let py_value = PyModule::import(py, "json")?.call_method("loads", (json_str,), None)?;
            py_dict.set_item(key, py_value)?;
        }
        Ok(py_dict.unbind())
    }
}

fn py_type_path(value: &Bound<'_, PyAny>) -> PyResult<String> {
    let value_type = value.get_type();
    let module: String = value_type.getattr("__module__")?.extract()?;
    let qualname: String = value_type.getattr("__qualname__")?.extract()?;
    Ok(format!("{module}:{qualname}"))
}

fn py_config_to_json(config: &Bound<'_, PyAny>) -> PyResult<HashMap<String, serde_json::Value>> {
    let py = config.py();
    let config_dict = PyDict::new(py);

    if let Ok(attributes) = config.getattr("__dict__")
        && let Ok(attributes) = attributes.cast::<PyDict>()
    {
        for (key, value) in attributes.iter() {
            config_dict.set_item(key, value)?;
        }
    }

    for field in [
        "exec_algorithm_id",
        "actor_id",
        "log_events",
        "log_commands",
    ] {
        if let Ok(value) = config.getattr(field) {
            config_dict.set_item(field, value)?;
        }
    }

    let field = "use_hyphens_in_client_order_ids";
    if let Ok(value) = config.getattr(field)
        && accepts_config_keyword(config, field)?
    {
        config_dict.set_item(field, value)?;
    }

    py_dict_to_json(&config_dict)
}

fn accepts_config_keyword(config: &Bound<'_, PyAny>, field: &str) -> PyResult<bool> {
    let py = config.py();
    let inspect = py.import("inspect")?;
    let config_type = config.get_type();
    let kwargs = PyDict::new(py);
    kwargs.set_item(field, py.None())?;

    for name in ["__new__", "__init__"] {
        let constructor = config_type.getattr(name)?;

        let Ok(signature) = inspect.call_method1("signature", (constructor,)) else {
            return Ok(false);
        };

        if signature
            .call_method("bind_partial", (), Some(&kwargs))
            .is_err()
        {
            return Ok(false);
        }
    }

    Ok(true)
}

fn py_dict_to_json(config: &Bound<'_, PyDict>) -> PyResult<HashMap<String, serde_json::Value>> {
    let py = config.py();
    let kwargs = PyDict::new(py);
    kwargs.set_item("default", py.eval(pyo3::ffi::c_str!("str"), None, None)?)?;
    let json_str: String = PyModule::import(py, "json")?
        .call_method("dumps", (config,), Some(&kwargs))?
        .extract()?;

    let json_value: serde_json::Value = serde_json::from_str(&json_str).map_err(to_pyvalue_err)?;

    if let serde_json::Value::Object(map) = json_value {
        Ok(map.into_iter().collect())
    } else {
        Err(to_pyvalue_err("Config must be a dictionary"))
    }
}

const FACADE_RESOURCE: &str = "Python execution algorithm";

#[cfg(test)]
mod tests {
    use std::{cell::RefCell, rc::Rc};

    use indexmap::IndexMap;
    use nautilus_common::{
        actor::{
            QueuedCallbackScope, callback_failure, clear_callbacks,
            data_actor::deliver,
            drain_callbacks,
            registry::{deregister_actor, get_actor},
        },
        cache::Cache,
        clock::{Clock, VirtualClock},
        component::{component_state, get_component},
        logging::{
            arm_shutdown_on_error, disarm_shutdown_on_error, init_logging, logger::LoggerConfig,
            take_shutdown_on_error_trigger, writer::FileWriterConfig,
        },
        messages::{
            execution::TradingCommand,
            system::{
                ComponentStateChanged, QueueCondition, QueueState, QueueStateChanged, SocketState,
                SocketStateChanged,
            },
        },
        msgbus::{
            self, MessageBus, MessagingSwitchboard, ShareableMessageHandler, get_message_bus,
            stubs::{TypedIntoMessageSavingHandler, get_typed_into_message_saving_handler},
            switchboard::get_signal_topic,
        },
        runner::SystemChannel,
    };
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        data::{CustomData, stubs::stub_custom_data},
        enums::{OrderSide, OrderStatus, OrderType, TriggerType},
        events::order::spec::{OrderFillVoidedSpec, OrderFilledSpec},
        identifiers::{
            AccountId, ClientId, ClientOrderId, ComponentId, InstrumentId, OrderListId, PositionId,
            StrategyId, TraderId, Venue, VenueOrderId,
        },
        instruments::{InstrumentAny, stubs::audusd_sim},
        orders::{OrderList, OrderTestBuilder, stubs::TestOrderEventStubs},
        position::Position,
        types::{Price, Quantity},
    };
    use pyo3::{
        IntoPyObjectExt,
        ffi::c_str,
        types::{PyCFunction, PyList, PyWeakrefMethods, PyWeakrefReference},
    };
    use rstest::{fixture, rstest};
    use ustr::Ustr;

    use super::*;

    #[rstest]
    fn test_python_submit_order_maps_emulation_refusal_to_value_error() {
        Python::initialize();

        Python::attach(|py| {
            *get_message_bus().borrow_mut() = MessageBus::default();

            let mut algorithm = PyExecutionAlgorithm::new(None);
            let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
            let cache = Rc::new(RefCell::new(Cache::default()));
            Component::register(
                &mut *algorithm.inner_mut().unwrap(),
                TraderId::from("TRADER-001"),
                clock,
                cache,
            )
            .unwrap();

            let client_order_id = ClientOrderId::from("O-EMULATED-SUBMISSION");
            let emulated_order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(InstrumentId::from("AUDUSD.SIM"))
                .client_order_id(client_order_id)
                .side(OrderSide::Buy)
                .price(Price::from("1.00000"))
                .quantity(Quantity::from("100"))
                .emulation_trigger(TriggerType::BidAsk)
                .build();
            let emulated_order =
                nautilus_model::python::orders::order_any_to_pyobject(py, emulated_order).unwrap();

            let e = algorithm
                .py_submit_order(py, emulated_order, None, None)
                .unwrap_err();
            assert!(e.is_instance_of::<pyo3::exceptions::PyValueError>(py));
            let message = e.to_string();
            assert!(message.contains(client_order_id.as_str()), "{message}");
            assert!(message.contains("live emulation trigger"), "{message}");

            let mut unregistered_algorithm = PyExecutionAlgorithm::new(None);
            let order = OrderTestBuilder::new(OrderType::Market)
                .instrument_id(InstrumentId::from("AUDUSD.SIM"))
                .side(OrderSide::Buy)
                .quantity(Quantity::from("100"))
                .build();
            let order = nautilus_model::python::orders::order_any_to_pyobject(py, order).unwrap();
            let e = unregistered_algorithm
                .py_submit_order(py, order, None, None)
                .unwrap_err();
            assert!(e.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py));
        });
    }

    fn sample_component_state_changed() -> ComponentStateChanged {
        ComponentStateChanged::new(
            TraderId::from("TRADER-001"),
            Ustr::from("Strategy-001"),
            Ustr::from("Strategy"),
            ComponentState::Running,
            IndexMap::new(),
            UUID4::from("00000000-0000-4000-8000-000000000001"),
            UnixNanos::from(1_700_000_000_000_000_001),
            UnixNanos::from(1_700_000_000_000_000_002),
        )
    }

    fn sample_queue_state_changed() -> QueueStateChanged {
        QueueStateChanged::new(
            TraderId::from("TRADER-001"),
            SystemChannel::ExecCommands,
            QueueCondition::Backlogged,
            QueueState::Triggered,
            17,
            23,
            UUID4::from("00000000-0000-4000-8000-000000000001"),
            UnixNanos::from(1_700_000_000_000_000_001),
            UnixNanos::from(1_700_000_000_000_000_002),
        )
    }

    fn sample_socket_state_changed() -> SocketStateChanged {
        SocketStateChanged::new(
            TraderId::from("TRADER-001"),
            ClientId::from("BINANCE"),
            Some(Venue::from("BINANCE")),
            Ustr::from("binance-futures-market-streams"),
            SocketState::Connected,
            UUID4::from("00000000-0000-4000-8000-000000000001"),
            UnixNanos::from(1_700_000_000_000_000_001),
            UnixNanos::from(1_700_000_000_000_000_002),
        )
    }

    #[rstest]
    fn test_python_component_state_dispatches_exact_event() {
        Python::initialize();

        let tracker = Python::attach(|py| {
            py.run(
                c_str!(
                    r#"
class ComponentStateTracker:
    def __init__(self):
        self.event = None

    def on_component_state(self, event):
        self.event = event
"#
                ),
                None,
                None,
            )
            .unwrap();
            py.eval(c_str!("ComponentStateTracker()"), None, None)
                .unwrap()
                .unbind()
        });

        let mut algorithm = PyExecutionAlgorithm::new(None);
        Python::attach(|py| algorithm.set_python_instance(tracker.bind(py))).unwrap();
        let event = sample_component_state_changed();

        DataActor::on_component_state(&mut *algorithm.inner_mut().unwrap(), &event).unwrap();

        let received = Python::attach(|py| {
            tracker
                .getattr(py, "event")
                .unwrap()
                .extract::<ComponentStateChanged>(py)
                .unwrap()
        });

        assert_eq!(received, event);
    }

    #[rstest]
    fn test_python_queue_state_dispatches_exact_event() {
        Python::initialize();

        let tracker = Python::attach(|py| {
            py.run(
                c_str!(
                    r#"
class QueueStateTracker:
    def __init__(self):
        self.event = None

    def on_queue_state(self, event):
        self.event = event
"#
                ),
                None,
                None,
            )
            .unwrap();
            py.eval(c_str!("QueueStateTracker()"), None, None)
                .unwrap()
                .unbind()
        });
        let mut algorithm = PyExecutionAlgorithm::new(None);
        Python::attach(|py| algorithm.set_python_instance(tracker.bind(py))).unwrap();
        let event = sample_queue_state_changed();

        DataActor::on_queue_state(&mut *algorithm.inner_mut().unwrap(), &event).unwrap();

        let received = Python::attach(|py| {
            tracker
                .getattr(py, "event")
                .unwrap()
                .extract::<QueueStateChanged>(py)
                .unwrap()
        });
        assert_eq!(received, event);
    }

    #[rstest]
    fn test_python_socket_state_dispatches_exact_event() {
        Python::initialize();

        let tracker = Python::attach(|py| {
            py.run(
                c_str!(
                    r#"
class SocketStateTracker:
    def __init__(self):
        self.event = None

    def on_socket_state(self, event):
        self.event = event
"#
                ),
                None,
                None,
            )
            .unwrap();
            py.eval(c_str!("SocketStateTracker()"), None, None)
                .unwrap()
                .unbind()
        });
        let mut algorithm = PyExecutionAlgorithm::new(None);
        Python::attach(|py| algorithm.set_python_instance(tracker.bind(py))).unwrap();
        let event = sample_socket_state_changed();

        DataActor::on_socket_state(&mut *algorithm.inner_mut().unwrap(), &event).unwrap();

        let received = Python::attach(|py| {
            tracker
                .getattr(py, "event")
                .unwrap()
                .extract::<SocketStateChanged>(py)
                .unwrap()
        });
        assert_eq!(received, event);
    }

    #[rstest]
    fn test_python_subscribe_and_unsubscribe_signal_update_msgbus() {
        *get_message_bus().borrow_mut() = MessageBus::default();

        let mut algorithm = PyExecutionAlgorithm::new(None);
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        Component::register(
            &mut *algorithm.inner_mut().unwrap(),
            TraderId::from("TRADER-001"),
            clock,
            cache,
        )
        .unwrap();

        algorithm.py_subscribe_signal("risk", Some(50)).unwrap();

        let topic = get_signal_topic("risk");
        let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
        assert_eq!(subscriptions.len(), 1);
        assert_eq!(subscriptions[0].priority, 50);

        algorithm.py_unsubscribe_signal("risk").unwrap();

        let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
        assert!(subscriptions.is_empty());
    }

    #[rstest]
    #[case(None)]
    #[case(Some("Strategy-001"))]
    fn test_python_subscribe_and_unsubscribe_component_state_update_msgbus(
        #[case] component_id: Option<&str>,
    ) {
        Python::initialize();
        *get_message_bus().borrow_mut() = MessageBus::default();

        let mut algorithm = PyExecutionAlgorithm::new(None);
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        Component::register(
            &mut *algorithm.inner_mut().unwrap(),
            TraderId::from("TRADER-001"),
            clock,
            cache,
        )
        .unwrap();

        Python::attach(|py| {
            let filter =
                component_id.map(|id| Py::new(py, StrategyId::from(id)).unwrap().into_any());
            let filter_bound = filter.as_ref().map(|obj| obj.bind(py));

            algorithm
                .py_subscribe_component_state(filter_bound, Some(50))
                .unwrap();

            let topic = MessagingSwitchboard::component_state_changed_topic(ComponentId::from(
                "Strategy-001",
            ));
            let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
            assert_eq!(subscriptions.len(), 1);
            assert_eq!(subscriptions[0].priority, 50);
            let unrelated = MessagingSwitchboard::component_state_changed_topic(ComponentId::from(
                "Strategy-002",
            ));
            assert_eq!(
                get_message_bus()
                    .borrow_mut()
                    .matching_subscriptions(unrelated)
                    .len(),
                usize::from(component_id.is_none())
            );

            algorithm
                .py_unsubscribe_component_state(filter_bound)
                .unwrap();

            let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
            assert!(subscriptions.is_empty());
        });
    }

    #[rstest]
    #[case(None)]
    #[case(Some(SystemChannel::ExecCommands))]
    fn test_python_subscribe_and_unsubscribe_queue_state_update_msgbus(
        #[case] channel: Option<SystemChannel>,
    ) {
        *get_message_bus().borrow_mut() = MessageBus::default();

        let mut algorithm = PyExecutionAlgorithm::new(None);
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        Component::register(
            &mut *algorithm.inner_mut().unwrap(),
            TraderId::from("TRADER-001"),
            clock,
            cache,
        )
        .unwrap();

        algorithm
            .py_subscribe_queue_state(channel, Some(50))
            .unwrap();

        let topic = MessagingSwitchboard::queue_state_changed_topic(SystemChannel::ExecCommands);
        let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
        assert_eq!(subscriptions.len(), 1);
        assert_eq!(subscriptions[0].priority, 50);
        let unrelated = MessagingSwitchboard::queue_state_changed_topic(SystemChannel::DataEvents);
        assert_eq!(
            get_message_bus()
                .borrow_mut()
                .matching_subscriptions(unrelated)
                .len(),
            usize::from(channel.is_none())
        );

        algorithm.py_unsubscribe_queue_state(channel).unwrap();

        let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
        assert!(subscriptions.is_empty());
    }

    #[rstest]
    #[case(None, None)]
    #[case(Some(ClientId::from("BINANCE")), None)]
    #[case(None, Some("binance-futures-market-streams"))]
    #[case(
        Some(ClientId::from("BINANCE")),
        Some("binance-futures-market-streams")
    )]
    fn test_python_subscribe_and_unsubscribe_socket_state_update_msgbus(
        #[case] client_id: Option<ClientId>,
        #[case] endpoint: Option<&str>,
    ) {
        *get_message_bus().borrow_mut() = MessageBus::default();

        let mut algorithm = PyExecutionAlgorithm::new(None);
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        Component::register(
            &mut *algorithm.inner_mut().unwrap(),
            TraderId::from("TRADER-001"),
            clock,
            cache,
        )
        .unwrap();

        algorithm
            .py_subscribe_socket_state(client_id, endpoint, Some(50))
            .unwrap();

        let topic = MessagingSwitchboard::socket_state_changed_topic(
            ClientId::from("BINANCE"),
            "binance-futures-market-streams",
        );
        let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
        assert_eq!(subscriptions.len(), 1);
        assert_eq!(subscriptions[0].priority, 50);
        let unrelated =
            MessagingSwitchboard::socket_state_changed_topic(ClientId::from("BYBIT"), "orders");
        assert_eq!(
            get_message_bus()
                .borrow_mut()
                .matching_subscriptions(unrelated)
                .len(),
            usize::from(client_id.is_none() && endpoint.is_none())
        );

        algorithm
            .py_unsubscribe_socket_state(client_id, endpoint)
            .unwrap();

        let subscriptions = get_message_bus().borrow_mut().matching_subscriptions(topic);
        assert!(subscriptions.is_empty());
    }

    #[rstest]
    fn test_python_order_list_override_receives_resolved_orders_without_fanout() {
        Python::initialize();

        let tracker = Python::attach(|py| {
            py.run(
                c_str!(
                    r#"
class OrderListTracker:
    def __init__(self):
        self.list_calls = 0
        self.list_ids = []
        self.resolved_ids = []
        self.order_ids = []

    def on_order_list(self, order_list, orders):
        self.list_calls += 1
        self.list_ids = [str(value) for value in order_list.client_order_ids()]
        self.resolved_ids = [str(order.client_order_id) for order in orders]

    def on_order(self, order):
        self.order_ids.append(str(order.client_order_id))

    def observations(self):
        return self.list_calls, self.list_ids, self.resolved_ids, self.order_ids
"#
                ),
                None,
                None,
            )
            .unwrap();
            py.eval(c_str!("OrderListTracker()"), None, None)
                .unwrap()
                .unbind()
        });
        let mut algorithm = PyExecutionAlgorithm::new(None);
        Python::attach(|py| algorithm.set_python_instance(tracker.bind(py))).unwrap();

        let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
        let strategy_id = StrategyId::from("STRAT-LIST-OVERRIDE");
        let first = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-LIST-OVERRIDE-001"))
            .quantity(Quantity::from("1.0"))
            .build();
        let second = OrderTestBuilder::new(OrderType::Market)
            .strategy_id(strategy_id)
            .instrument_id(instrument_id)
            .client_order_id(ClientOrderId::from("O-LIST-OVERRIDE-002"))
            .quantity(Quantity::from("2.0"))
            .build();
        let order_list = OrderList::new(
            OrderListId::from("OL-OVERRIDE-001"),
            instrument_id,
            strategy_id,
            vec![first.client_order_id(), second.client_order_id()],
            0.into(),
        );

        let entry = ActorEntry::new(algorithm.inner);
        let primary = Primary::List(order_list, vec![first, second]);
        PyExecutionAlgorithmInner::call_primary_hook(&entry, primary).unwrap();

        let observations = Python::attach(|py| {
            tracker
                .call_method0(py, "observations")
                .unwrap()
                .extract::<(usize, Vec<String>, Vec<String>, Vec<String>)>(py)
                .unwrap()
        });
        assert_eq!(
            observations,
            (
                1,
                vec![
                    "O-LIST-OVERRIDE-001".to_string(),
                    "O-LIST-OVERRIDE-002".to_string(),
                ],
                vec![
                    "O-LIST-OVERRIDE-001".to_string(),
                    "O-LIST-OVERRIDE-002".to_string(),
                ],
                Vec::new(),
            ),
        );
    }

    #[rstest]
    fn test_python_self_is_weak() {
        Python::initialize();

        Python::attach(|py| {
            let instance = py
                .get_type::<PyExecutionAlgorithm>()
                .call0()
                .expect("ExecutionAlgorithm should construct");
            let weakref = PyWeakrefReference::new(&instance)
                .expect("ExecutionAlgorithm should be weak-referenceable");
            assert!(weakref.upgrade().is_some());

            drop(instance);

            // A strong `py_self` would form an untraceable Rust-Python cycle and keep this alive
            assert!(
                weakref.upgrade().is_none(),
                "an unregistered ExecutionAlgorithm must be collected once its last Python owner is dropped",
            );
        });
    }

    #[rstest]
    #[case("on_order_initialized")]
    #[case("on_order_denied")]
    #[case("on_order_emulated")]
    #[case("on_order_released")]
    #[case("on_order_submitted")]
    #[case("on_order_rejected")]
    #[case("on_order_accepted")]
    #[case("on_order_canceled")]
    #[case("on_order_expired")]
    #[case("on_order_triggered")]
    #[case("on_order_pending_update")]
    #[case("on_order_pending_cancel")]
    #[case("on_order_modify_denied")]
    #[case("on_order_modify_rejected")]
    #[case("on_order_cancel_denied")]
    #[case("on_order_cancel_rejected")]
    #[case("on_order_updated")]
    #[case("on_order_filled")]
    #[case("on_order_fill_voided")]
    #[case("on_order_event")]
    #[case("on_position_opened")]
    #[case("on_position_changed")]
    #[case("on_position_closed")]
    #[case("on_position_event")]
    fn test_python_callback_errors(
        #[case] method: &str,
        #[values(false, true)] raises: bool,
        #[values(false, true)] shutdown: bool,
    ) {
        Python::initialize();
        let _guard = init_logging(
            TraderId::from("TRADER-001"),
            UUID4::new(),
            LoggerConfig::default(),
            FileWriterConfig::default(),
        )
        .unwrap();
        Python::attach(|py| {
            let fill = OrderFilledSpec::builder()
                .position_id(PositionId::from("P-001"))
                .build();
            let position = Position::new(&InstrumentAny::CurrencyPair(audusd_sim()), fill.clone());
            let tracker = create_callback_algorithm(py, raises);
            let mut algorithm = PyExecutionAlgorithm::new(None);
            algorithm.set_python_instance(tracker.bind(py)).unwrap();
            arm_shutdown_on_error(shutdown);

            match method {
                "on_order_initialized" => ExecutionAlgorithm::on_order_initialized(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderInitialized::default(),
                ),
                "on_order_denied" => {
                    ExecutionAlgorithm::on_order_denied(
                        &mut *algorithm.inner_mut().unwrap(),
                        OrderDenied::default(),
                    );
                }
                "on_order_emulated" => {
                    ExecutionAlgorithm::on_order_emulated(
                        &mut *algorithm.inner_mut().unwrap(),
                        OrderEmulated::default(),
                    );
                }
                "on_order_released" => {
                    ExecutionAlgorithm::on_order_released(
                        &mut *algorithm.inner_mut().unwrap(),
                        OrderReleased::default(),
                    );
                }
                "on_order_submitted" => ExecutionAlgorithm::on_order_submitted(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderSubmitted::default(),
                ),
                "on_order_rejected" => {
                    ExecutionAlgorithm::on_order_rejected(
                        &mut *algorithm.inner_mut().unwrap(),
                        OrderRejected::default(),
                    );
                }
                "on_order_accepted" => {
                    ExecutionAlgorithm::on_order_accepted(
                        &mut *algorithm.inner_mut().unwrap(),
                        OrderAccepted::default(),
                    );
                }
                "on_order_canceled" => ExecutionAlgorithm::on_algo_order_canceled(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderCanceled::default(),
                ),
                "on_order_expired" => {
                    ExecutionAlgorithm::on_order_expired(
                        &mut *algorithm.inner_mut().unwrap(),
                        OrderExpired::default(),
                    );
                }
                "on_order_triggered" => ExecutionAlgorithm::on_order_triggered(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderTriggered::default(),
                ),
                "on_order_pending_update" => ExecutionAlgorithm::on_order_pending_update(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderPendingUpdate::default(),
                ),
                "on_order_pending_cancel" => ExecutionAlgorithm::on_order_pending_cancel(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderPendingCancel::default(),
                ),
                "on_order_modify_denied" => ExecutionAlgorithm::on_order_modify_denied(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderModifyDenied::default(),
                ),
                "on_order_modify_rejected" => ExecutionAlgorithm::on_order_modify_rejected(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderModifyRejected::default(),
                ),
                "on_order_cancel_denied" => ExecutionAlgorithm::on_order_cancel_denied(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderCancelDenied::default(),
                ),
                "on_order_cancel_rejected" => ExecutionAlgorithm::on_order_cancel_rejected(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderCancelRejected::default(),
                ),
                "on_order_updated" => {
                    ExecutionAlgorithm::on_order_updated(
                        &mut *algorithm.inner_mut().unwrap(),
                        OrderUpdated::default(),
                    );
                }
                "on_order_filled" => ExecutionAlgorithm::on_algo_order_filled(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderFilledSpec::builder().build(),
                ),
                "on_order_fill_voided" => ExecutionAlgorithm::on_order_fill_voided(
                    &mut *algorithm.inner_mut().unwrap(),
                    &OrderFillVoidedSpec::builder().build(),
                ),
                "on_order_event" => ExecutionAlgorithm::on_order_event(
                    &mut *algorithm.inner_mut().unwrap(),
                    OrderEventAny::Accepted(OrderAccepted::default()),
                ),
                "on_position_opened" => ExecutionAlgorithm::on_position_opened(
                    &mut *algorithm.inner_mut().unwrap(),
                    PositionOpened::create(&position, &fill, UUID4::new(), UnixNanos::default()),
                ),
                "on_position_changed" => ExecutionAlgorithm::on_position_changed(
                    &mut *algorithm.inner_mut().unwrap(),
                    PositionChanged::create(&position, &fill, UUID4::new(), UnixNanos::default()),
                ),
                "on_position_closed" => ExecutionAlgorithm::on_position_closed(
                    &mut *algorithm.inner_mut().unwrap(),
                    PositionClosed::create(&position, &fill, UUID4::new(), UnixNanos::default()),
                ),
                "on_position_event" => ExecutionAlgorithm::on_position_event(
                    &mut *algorithm.inner_mut().unwrap(),
                    PositionEvent::PositionOpened(PositionOpened::create(
                        &position,
                        &fill,
                        UUID4::new(),
                        UnixNanos::default(),
                    )),
                ),
                _ => unreachable!(),
            }

            let trigger = take_shutdown_on_error_trigger();
            disarm_shutdown_on_error();
            let calls = tracker
                .getattr(py, "calls")
                .unwrap()
                .extract::<Vec<String>>(py)
                .unwrap();

            assert_eq!(calls, [method]);

            if raises && shutdown {
                let trigger = trigger.expect("Python callback failure must request shutdown");
                assert_eq!(
                    trigger.component.as_str(),
                    algorithm.inner().unwrap().core.actor.actor_id.as_str()
                );
                assert!(
                    trigger
                        .message
                        .contains(&format!("Python {method} failed:"))
                );
                assert!(trigger.message.contains("in callback"));
                assert!(
                    trigger
                        .message
                        .contains("RuntimeError: algorithm callback failure")
                );
            } else {
                assert_eq!(trigger, None);
            }
        });
    }

    #[rstest]
    fn test_python_algorithm_callback_exception_preserves_traceback() {
        Python::initialize();
        Python::attach(|py| {
            let tracker = create_callback_algorithm(py, true);
            let mut algorithm = PyExecutionAlgorithm::new(None);
            algorithm.set_python_instance(tracker.bind(py)).unwrap();

            let event = TimeEvent::new(
                "ALERT".into(),
                UUID4::new(),
                UnixNanos::from(10),
                UnixNanos::from(11),
            );

            let error =
                DataActor::on_time_event(&mut *algorithm.inner_mut().unwrap(), &event).unwrap_err();
            let message = error.to_string();
            let calls = tracker
                .getattr(py, "calls")
                .unwrap()
                .extract::<Vec<String>>(py)
                .unwrap();

            assert_eq!(calls, ["on_time_event"]);
            assert!(message.contains("Python on_time_event failed:"));
            assert!(message.contains("in callback"));
            assert!(message.contains("RuntimeError: algorithm callback failure"));
        });
    }

    #[rstest]
    #[case::current(false, &["on_order_rejected", "on_order_event"])]
    #[case::after_stop_and_resume(true, &[])]
    fn test_detached_order_event_runs_spawn_accounting_in_every_lifecycle(
        #[case] stale: bool,
        #[case] expected: &[&str],
    ) {
        Python::initialize();
        Python::attach(|py| {
            clear_callbacks().unwrap();
            *get_message_bus().borrow_mut() = MessageBus::default();
            let recorder = py
                .eval(
                    c_str!(
                        "type('Recorder', (), {'__getattr__': lambda self, name: \
                         (lambda *args: self.calls.append(name))})()"
                    ),
                    None,
                    None,
                )
                .unwrap();
            let calls = PyList::empty(py);
            recorder.setattr("calls", &calls).unwrap();
            let mut algorithm = PyExecutionAlgorithm::new(None);
            algorithm.set_python_instance(&recorder).unwrap();
            let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
            let cache = Rc::new(RefCell::new(Cache::default()));
            Component::register(
                &mut *algorithm.inner_mut().unwrap(),
                TraderId::from("TRADER-001"),
                clock,
                cache.clone(),
            )
            .unwrap();
            algorithm.register_in_global_registries().unwrap();
            let facade = Bound::new(py, algorithm.clone()).unwrap();
            facade.call_method0("start").unwrap();
            let child_id = ClientOrderId::from("O-CHILD-001");
            let primary_id = ClientOrderId::from("O-PRIMARY-001");
            let child = OrderTestBuilder::new(OrderType::Market)
                .client_order_id(child_id)
                .instrument_id(InstrumentId::from("AUD/USD.SIM"))
                .quantity(Quantity::from(1))
                .exec_algorithm_id(algorithm.exec_algorithm_id().unwrap())
                .exec_spawn_id(primary_id)
                .build();
            cache
                .borrow_mut()
                .add_order(child, None, None, false)
                .unwrap();
            algorithm
                .inner_mut()
                .unwrap()
                .core
                .track_pending_spawn_reduction(child_id, primary_id, Quantity::from(1), false);

            let rejected = OrderEventAny::Rejected(OrderRejected {
                client_order_id: child_id,
                ..Default::default()
            });

            let queued_delivery = QueuedCallbackScope::enter();

            let delivered = deliver(
                algorithm.exec_algorithm_id().unwrap().inner(),
                &rejected,
                |algo: &mut PyExecutionAlgorithmInner, event| {
                    algo.handle_order_event(event.clone());
                },
            );

            if stale {
                facade.call_method0("stop").unwrap();
                facade.call_method0("resume").unwrap();
            }

            let admitted = algorithm.inner().unwrap().core.spawn_reduction(child_id);
            let pending = drain_callbacks(8);
            drop(queued_delivery);

            let order_calls: Vec<String> = calls
                .extract::<Vec<String>>()
                .unwrap()
                .into_iter()
                .filter(|name| name.starts_with("on_order"))
                .collect();
            let admitted = admitted.expect("the reduction stays tracked until the drain");
            assert!(delivered);
            assert_eq!(admitted.primary_id, primary_id);
            assert_eq!(admitted.deducted_qty, Quantity::from(1));
            assert!(!admitted.spawn_was_quote_quantity);
            assert_eq!(admitted.restored_qty, None);
            assert_eq!(pending, Ok(false));
            assert_eq!(callback_failure(), None);
            assert!(
                algorithm
                    .inner()
                    .unwrap()
                    .core
                    .spawn_reduction(child_id)
                    .is_none()
            );
            assert_eq!(order_calls, expected);
            clear_callbacks().unwrap();
        });
    }

    fn create_callback_algorithm(py: Python<'_>, raises: bool) -> Py<PyAny> {
        let module = PyModule::from_code(
            py,
            c_str!(
                r#"
class CallbackAlgorithm:
    def __init__(self, raises):
        self.raises = raises
        self.calls = []

    def __getattr__(self, name):
        def callback(event):
            self.calls.append(name)
            if self.raises:
                raise RuntimeError("algorithm callback failure")
        return callback
"#
            ),
            c_str!("algorithm_callback.py"),
            c_str!("algorithm_callback"),
        )
        .unwrap();
        module
            .getattr("CallbackAlgorithm")
            .unwrap()
            .call1((raises,))
            .unwrap()
            .unbind()
    }

    #[rstest::rstest]
    #[case("on_start")]
    #[case("on_stop")]
    #[case("on_resume")]
    #[case("on_reset")]
    #[case("on_dispose")]
    #[case("on_degrade")]
    #[case("on_fault")]
    #[case("on_time_event")]
    #[case("on_signal")]
    #[case("on_component_state")]
    #[case("on_queue_state")]
    #[case("on_socket_state")]
    #[case("on_order")]
    #[case("on_order_list")]
    #[case("on_order_initialized")]
    #[case("on_order_event")]
    #[case("on_order_denied")]
    #[case("on_order_emulated")]
    #[case("on_order_released")]
    #[case("on_order_submitted")]
    #[case("on_order_rejected")]
    #[case("on_order_accepted")]
    #[case("on_order_canceled")]
    #[case("on_order_expired")]
    #[case("on_order_triggered")]
    #[case("on_order_pending_update")]
    #[case("on_order_pending_cancel")]
    #[case("on_order_modify_denied")]
    #[case("on_order_modify_rejected")]
    #[case("on_order_cancel_denied")]
    #[case("on_order_cancel_rejected")]
    #[case("on_order_updated")]
    #[case("on_order_filled")]
    #[case("on_order_fill_voided")]
    #[case("on_position_opened")]
    #[case("on_position_event")]
    #[case("on_position_changed")]
    #[case("on_position_closed")]
    fn test_default_callback_during_exclusive_borrow(#[case] method: &str) {
        Python::initialize();
        Python::attach(|py| {
            let instrument = audusd_sim();
            let fill = OrderFilledSpec::builder()
                .instrument_id(instrument.id)
                .position_id(PositionId::from("P-001"))
                .build();
            let position = Position::new(&InstrumentAny::CurrencyPair(instrument), fill.clone());

            let argument = match method {
                "on_start" | "on_stop" | "on_resume" | "on_reset" | "on_dispose" | "on_degrade"
                | "on_fault" => None,
                "on_time_event" => Some(
                    TimeEvent::new(
                        Ustr::from("CALLBACK"),
                        UUID4::new(),
                        UnixNanos::default(),
                        UnixNanos::default(),
                    )
                    .into_py_any(py)
                    .unwrap(),
                ),
                "on_signal" => Some(
                    Signal::new(
                        Ustr::from("SIGNAL"),
                        "1.0".to_string(),
                        UnixNanos::default(),
                        UnixNanos::default(),
                    )
                    .into_py_any(py)
                    .unwrap(),
                ),
                "on_component_state" => {
                    Some(sample_component_state_changed().into_py_any(py).unwrap())
                }
                "on_queue_state" => Some(sample_queue_state_changed().into_py_any(py).unwrap()),
                "on_socket_state" => Some(sample_socket_state_changed().into_py_any(py).unwrap()),
                "on_order" | "on_order_list" | "on_order_event" | "on_position_event" => {
                    Some(py.None())
                }
                "on_order_initialized" => {
                    Some(OrderInitialized::default().into_py_any(py).unwrap())
                }
                "on_order_denied" => Some(OrderDenied::default().into_py_any(py).unwrap()),
                "on_order_emulated" => Some(OrderEmulated::default().into_py_any(py).unwrap()),
                "on_order_released" => Some(OrderReleased::default().into_py_any(py).unwrap()),
                "on_order_submitted" => Some(OrderSubmitted::default().into_py_any(py).unwrap()),
                "on_order_rejected" => Some(OrderRejected::default().into_py_any(py).unwrap()),
                "on_order_accepted" => Some(OrderAccepted::default().into_py_any(py).unwrap()),
                "on_order_canceled" => Some(OrderCanceled::default().into_py_any(py).unwrap()),
                "on_order_expired" => Some(OrderExpired::default().into_py_any(py).unwrap()),
                "on_order_triggered" => Some(OrderTriggered::default().into_py_any(py).unwrap()),
                "on_order_pending_update" => {
                    Some(OrderPendingUpdate::default().into_py_any(py).unwrap())
                }
                "on_order_pending_cancel" => {
                    Some(OrderPendingCancel::default().into_py_any(py).unwrap())
                }
                "on_order_modify_denied" => {
                    Some(OrderModifyDenied::default().into_py_any(py).unwrap())
                }
                "on_order_modify_rejected" => {
                    Some(OrderModifyRejected::default().into_py_any(py).unwrap())
                }
                "on_order_cancel_denied" => {
                    Some(OrderCancelDenied::default().into_py_any(py).unwrap())
                }
                "on_order_cancel_rejected" => {
                    Some(OrderCancelRejected::default().into_py_any(py).unwrap())
                }
                "on_order_updated" => Some(OrderUpdated::default().into_py_any(py).unwrap()),
                "on_order_filled" => {
                    Some(OrderFilledSpec::builder().build().into_py_any(py).unwrap())
                }
                "on_order_fill_voided" => Some(
                    OrderFillVoidedSpec::builder()
                        .build()
                        .into_py_any(py)
                        .unwrap(),
                ),
                "on_position_opened" => Some(
                    PositionOpened::create(&position, &fill, UUID4::new(), UnixNanos::default())
                        .into_py_any(py)
                        .unwrap(),
                ),
                "on_position_changed" => Some(
                    PositionChanged::create(&position, &fill, UUID4::new(), UnixNanos::default())
                        .into_py_any(py)
                        .unwrap(),
                ),
                "on_position_closed" => Some(
                    PositionClosed::create(&position, &fill, UUID4::new(), UnixNanos::default())
                        .into_py_any(py)
                        .unwrap(),
                ),
                _ => unreachable!(),
            };

            let instance = py.get_type::<PyExecutionAlgorithm>().call0().unwrap();
            let _borrow = instance
                .extract::<pyo3::PyRefMut<'_, PyExecutionAlgorithm>>()
                .unwrap();

            let result = match argument {
                Some(argument) if method == "on_order_list" => {
                    instance.call_method1(method, (argument, PyList::empty(py)))
                }
                Some(argument) => instance.call_method1(method, (argument,)),
                None => instance.call_method0(method),
            }
            .unwrap();

            assert!(result.is_none());
        });
    }

    #[rstest]
    #[case("modify_order", true)]
    #[case("modify_order", false)]
    #[case("modify_order_in_place", true)]
    #[case("cancel_order", true)]
    #[case("cancel_order", false)]
    fn test_order_commands_refresh_python_snapshot(
        registered_algorithm: PyExecutionAlgorithm,
        #[case] method: &str,
        #[case] in_cache: bool,
    ) {
        Python::initialize();
        Python::attach(|py| {
            let cache = registered_algorithm.inner().unwrap().cache_rc();
            let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
                get_typed_into_message_saving_handler(None);
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::risk_engine_queue_execute(),
                handler.clone(),
            );
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::exec_engine_queue_execute(),
                handler,
            );
            let order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("S-REFRESH-001"))
                .instrument_id(InstrumentId::from("AUD/USD.SIM"))
                .client_order_id(ClientOrderId::from("O-REFRESH-001"))
                .quantity(Quantity::from(123))
                .price(Price::from("1.23456"))
                .build();
            let argument =
                nautilus_model::python::orders::order_any_to_pyobject(py, order.clone()).unwrap();
            let account_id = AccountId::from("SIM-009");
            let venue_order_id = VenueOrderId::from("V-REFRESH-009");

            let before = if in_cache {
                let mut cache = cache.borrow_mut();
                cache.add_order(order.clone(), None, None, true).unwrap();
                let submitted = TestOrderEventStubs::submitted(&order, account_id);
                cache.update_order(&submitted).unwrap();
                let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
                cache.update_order(&accepted).unwrap()
            } else {
                order.clone()
            };

            let instance = Py::new(py, registered_algorithm).unwrap();
            let new_qty = Quantity::from(234);

            let result = if method == "cancel_order" {
                instance.call_method1(py, method, (argument.clone_ref(py),))
            } else {
                instance.call_method1(py, method, (argument.clone_ref(py), new_qty))
            };

            let cached = cache.borrow().order_owned(&order.client_order_id());
            let commands = messages.get_messages();

            if method == "modify_order_in_place" {
                let e = result.unwrap_err();
                assert!(e.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py));
                assert_eq!(
                    e.to_string(),
                    "RuntimeError: Cannot modify order in place: status is Accepted, expected INITIALIZED or RELEASED"
                );
                assert_eq!(
                    serde_json::to_value(&cached).unwrap(),
                    serde_json::to_value(&before).unwrap()
                );
                assert!(commands.is_empty());
            } else {
                result.unwrap();
                assert_eq!(commands.len(), 1);

                match &commands[0] {
                    TradingCommand::ModifyOrder(command) if method == "modify_order" => {
                        assert_eq!(command.trader_id, order.trader_id());
                        assert_eq!(command.strategy_id, order.strategy_id());
                        assert_eq!(command.instrument_id, order.instrument_id());
                        assert_eq!(command.client_order_id, order.client_order_id());
                        assert_eq!(command.venue_order_id, in_cache.then_some(venue_order_id));
                        assert_eq!(command.quantity, Some(new_qty));
                        assert_eq!(command.price, None);
                        assert_eq!(command.trigger_price, None);
                        assert_eq!(command.client_id, None);
                        assert_eq!(command.params, None);
                        assert_eq!(command.correlation_id, None);
                        assert_eq!(command.causation_id, None);
                        assert_eq!(command.ts_init, UnixNanos::default());
                        assert_eq!(
                            cached.as_ref().map(Order::status),
                            in_cache.then_some(OrderStatus::PendingUpdate)
                        );
                    }
                    TradingCommand::CancelOrder(command) if method == "cancel_order" => {
                        assert_eq!(command.trader_id, order.trader_id());
                        assert_eq!(command.strategy_id, order.strategy_id());
                        assert_eq!(command.instrument_id, order.instrument_id());
                        assert_eq!(command.client_order_id, order.client_order_id());
                        assert_eq!(command.venue_order_id, in_cache.then_some(venue_order_id));
                        assert_eq!(command.client_id, None);
                        assert_eq!(command.params, None);
                        assert_eq!(command.correlation_id, None);
                        assert_eq!(command.causation_id, None);
                        assert_eq!(command.ts_init, UnixNanos::default());
                        assert_eq!(
                            cached.as_ref().map(Order::status),
                            in_cache.then_some(OrderStatus::PendingCancel)
                        );
                    }
                    command => panic!("Unexpected command: {command:?}"),
                }

                if let Some(cached) = cached {
                    assert_eq!(cached.quantity(), order.quantity());
                    assert_eq!(cached.price(), order.price());
                    assert_eq!(cached.venue_order_id(), Some(venue_order_id));
                    assert_eq!(cached.account_id(), Some(account_id));
                    assert_eq!(cached.events().len(), before.events().len() + 1);
                }
            }

            let retained = pyobject_to_order_any(py, argument).unwrap();
            assert_eq!(
                serde_json::to_value(&retained).unwrap(),
                serde_json::to_value(&order).unwrap()
            );
        });
    }

    #[rstest]
    fn test_order_commands_respect_cached_status(
        registered_algorithm: PyExecutionAlgorithm,
        #[values("modify_order", "cancel_order")] method: &str,
        #[values(OrderStatus::Canceled, OrderStatus::PendingCancel)] status: OrderStatus,
    ) {
        Python::attach(|py| {
            let cache = registered_algorithm.inner().unwrap().cache_rc();
            let order = OrderTestBuilder::new(OrderType::Limit)
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("S-STATUS-001"))
                .instrument_id(InstrumentId::from("AUD/USD.SIM"))
                .client_order_id(ClientOrderId::from("O-STATUS-001"))
                .quantity(Quantity::from(123))
                .price(Price::from("1.23456"))
                .build();
            let argument =
                nautilus_model::python::orders::order_any_to_pyobject(py, order.clone()).unwrap();
            let account_id = AccountId::from("SIM-009");
            let venue_order_id = VenueOrderId::from("V-STATUS-009");

            let before = {
                let mut cache = cache.borrow_mut();
                cache.add_order(order.clone(), None, None, true).unwrap();
                let submitted = TestOrderEventStubs::submitted(&order, account_id);
                cache.update_order(&submitted).unwrap();
                let accepted = TestOrderEventStubs::accepted(&order, account_id, venue_order_id);
                cache.update_order(&accepted).unwrap();

                let event = if status == OrderStatus::Canceled {
                    TestOrderEventStubs::canceled(&order, account_id, Some(venue_order_id))
                } else {
                    OrderEventAny::PendingCancel(OrderPendingCancel::new(
                        order.trader_id(),
                        order.strategy_id(),
                        order.instrument_id(),
                        order.client_order_id(),
                        Some(account_id),
                        UUID4::new(),
                        UnixNanos::default(),
                        UnixNanos::default(),
                        false,
                        Some(venue_order_id),
                        None,
                    ))
                };

                cache.update_order(&event).unwrap()
            };

            let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
                get_typed_into_message_saving_handler(None);
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::risk_engine_queue_execute(),
                handler.clone(),
            );
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::exec_engine_queue_execute(),
                handler,
            );
            let instance = Py::new(py, registered_algorithm).unwrap();
            let result = if method == "cancel_order" {
                instance.call_method1(py, method, (argument,))
            } else {
                instance.call_method1(py, method, (argument, Quantity::from(234)))
            };

            let after = cache
                .borrow()
                .order_owned(&order.client_order_id())
                .unwrap();

            result.unwrap();
            assert_eq!(after.status(), status);
            assert_eq!(
                serde_json::to_value(&after).unwrap(),
                serde_json::to_value(&before).unwrap()
            );
            assert!(messages.get_messages().is_empty());
        });
    }

    #[rstest]
    fn test_submit_order_after_modify_in_place_submits_current_values(
        registered_algorithm: PyExecutionAlgorithm,
        #[values(true, false)] in_cache: bool,
    ) {
        Python::attach(|py| {
            let cache = registered_algorithm.inner().unwrap().cache_rc();
            let (handler, messages): (_, TypedIntoMessageSavingHandler<TradingCommand>) =
                get_typed_into_message_saving_handler(None);
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::risk_engine_queue_execute(),
                handler,
            );
            let order = OrderTestBuilder::new(OrderType::StopLimit)
                .trader_id(TraderId::from("TRADER-001"))
                .strategy_id(StrategyId::from("S-SUBMIT-001"))
                .instrument_id(InstrumentId::from("AUD/USD.SIM"))
                .client_order_id(ClientOrderId::from("O-SUBMIT-001"))
                .quantity(Quantity::from(123))
                .price(Price::from("1.23456"))
                .trigger_price(Price::from("1.23400"))
                .build();
            let argument =
                nautilus_model::python::orders::order_any_to_pyobject(py, order.clone()).unwrap();
            let new_qty = Quantity::from(100);
            let new_price = Price::from("1.23500");
            let new_trigger_price = Price::from("1.23450");

            if in_cache {
                cache
                    .borrow_mut()
                    .add_order(order.clone(), None, None, false)
                    .unwrap();
            }

            let instance = Py::new(py, registered_algorithm).unwrap();

            if in_cache {
                instance
                    .call_method1(
                        py,
                        "modify_order_in_place",
                        (
                            argument.clone_ref(py),
                            new_qty,
                            new_price,
                            new_trigger_price,
                        ),
                    )
                    .unwrap();
            }

            instance
                .call_method1(py, "submit_order", (argument.clone_ref(py),))
                .unwrap();

            let cached = cache
                .borrow()
                .order_owned(&order.client_order_id())
                .unwrap();
            let commands = messages.get_messages();
            let [TradingCommand::SubmitOrder(command)] = commands.as_slice() else {
                panic!("Expected exactly one SubmitOrder command, was {commands:?}");
            };
            let (expected_qty, expected_price, expected_trigger_price) = if in_cache {
                (new_qty, new_price, new_trigger_price)
            } else {
                (
                    Quantity::from(123),
                    Price::from("1.23456"),
                    Price::from("1.23400"),
                )
            };

            assert_eq!(command.client_order_id, order.client_order_id());
            assert_eq!(command.order_init.order_type, OrderType::StopLimit);
            assert_eq!(command.order_init.quantity, expected_qty);
            assert_eq!(command.order_init.price, Some(expected_price));
            assert_eq!(
                command.order_init.trigger_price,
                Some(expected_trigger_price)
            );
            assert_eq!(cached.status(), OrderStatus::Initialized);
            assert_eq!(cached.quantity(), expected_qty);
            assert_eq!(cached.price(), Some(expected_price));
            assert_eq!(cached.trigger_price(), Some(expected_trigger_price));

            if in_cache {
                assert_eq!(cached.events().len(), 2);
            } else {
                assert_eq!(
                    serde_json::to_value(&cached).unwrap(),
                    serde_json::to_value(&order).unwrap()
                );
            }

            let retained = pyobject_to_order_any(py, argument).unwrap();
            assert_eq!(retained.quantity(), order.quantity());
            assert_eq!(retained.price(), order.price());
            assert_eq!(retained.trigger_price(), order.trigger_price());
        });
    }

    #[rstest]
    #[case("on_start")]
    #[case("on_stop")]
    #[case("on_resume")]
    #[case("on_degrade")]
    #[case("on_fault")]
    #[case("on_reset")]
    #[case("on_dispose")]
    #[case("on_order_list")]
    fn test_direct_trait_call_rejects_its_python_hook(
        mut registered_algorithm: PyExecutionAlgorithm,
        #[case] hook: &str,
    ) {
        Python::attach(|py| {
            py.run(
                c_str!(
                    r"
class HookTracker:
    def __init__(self):
        self.calls = []

    def __getattr__(self, name):
        def hook(*args):
            self.calls.append(name)
        return hook
"
                ),
                None,
                None,
            )
            .unwrap();
            let tracker = py.eval(c_str!("HookTracker()"), None, None).unwrap();
            registered_algorithm.set_python_instance(&tracker).unwrap();

            let mut inner = registered_algorithm.inner_mut().unwrap();
            let result = match hook {
                "on_start" => DataActor::on_start(&mut *inner),
                "on_stop" => DataActor::on_stop(&mut *inner),
                "on_resume" => DataActor::on_resume(&mut *inner),
                "on_degrade" => DataActor::on_degrade(&mut *inner),
                "on_fault" => DataActor::on_fault(&mut *inner),
                "on_reset" => DataActor::on_reset(&mut *inner),
                "on_dispose" => DataActor::on_dispose(&mut *inner),
                "on_order_list" => {
                    let order = OrderTestBuilder::new(OrderType::Market)
                        .instrument_id(InstrumentId::from("BTC/USDT.BINANCE"))
                        .quantity(Quantity::from("1.0"))
                        .build();

                    let order_list = OrderList::new(
                        OrderListId::from("OL-DIRECT-001"),
                        order.instrument_id(),
                        order.strategy_id(),
                        vec![order.client_order_id()],
                        0.into(),
                    );

                    ExecutionAlgorithm::on_order_list(&mut *inner, order_list, vec![order])
                }
                _ => unreachable!("unhandled hook: {hook}"),
            };

            drop(inner);
            let calls = tracker.getattr("calls").unwrap();

            assert_eq!(
                result.unwrap_err().to_string(),
                direct_call_error(hook).to_string()
            );
            assert_eq!(
                calls.extract::<Vec<String>>().unwrap(),
                Vec::<String>::new()
            );
        });
    }

    #[fixture]
    fn registered_algorithm() -> PyExecutionAlgorithm {
        Python::initialize();
        *get_message_bus().borrow_mut() = MessageBus::default();
        let algorithm = PyExecutionAlgorithm::new(None);
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));
        Component::register(
            &mut *algorithm.inner_mut().unwrap(),
            TraderId::from("TRADER-001"),
            clock,
            cache,
        )
        .unwrap();
        algorithm
    }

    #[rstest::rstest]
    #[case(false)]
    #[case(true)]
    fn test_modify_order_no_changes_returns_error_without_logging(#[case] same_values: bool) {
        Python::initialize();
        let _guard = init_logging(
            TraderId::from("TRADER-001"),
            UUID4::new(),
            LoggerConfig::default(),
            FileWriterConfig::default(),
        )
        .unwrap();
        Python::attach(|py| {
            let algorithm = PyExecutionAlgorithm::new(None);
            let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
            let cache = Rc::new(RefCell::new(Cache::default()));
            Component::register(
                &mut *algorithm.inner_mut().unwrap(),
                TraderId::from("TRADER-001"),
                clock,
                cache.clone(),
            )
            .unwrap();
            let strategy_id = StrategyId::from("S-001");
            let instance = Py::new(py, algorithm).unwrap();
            let client_order_id = ClientOrderId::from("O-NO-CHANGE-001");
            let order = OrderTestBuilder::new(OrderType::Limit)
                .instrument_id(InstrumentId::from("AUD/USD.SIM"))
                .strategy_id(strategy_id)
                .client_order_id(client_order_id)
                .price(Price::from("1.23456"))
                .quantity(Quantity::from(123))
                .submit(true)
                .build();
            cache
                .borrow_mut()
                .add_order(order.clone(), None, None, true)
                .unwrap();
            let argument =
                nautilus_model::python::orders::order_any_to_pyobject(py, order.clone()).unwrap();
            let quantity = same_values.then_some(order.quantity());
            let price = same_values.then_some(order.price().unwrap());
            arm_shutdown_on_error(true);
            let result = instance.call_method1(py, "modify_order", (argument, quantity, price));
            let trigger = take_shutdown_on_error_trigger();
            disarm_shutdown_on_error();

            let e = result.unwrap_err();
            assert!(e.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py));
            assert_eq!(
                e.to_string(),
                "RuntimeError: Cannot create command ModifyOrder: quantity, price, and trigger were either None or the same as existing values"
            );
            assert_eq!(trigger, None);
            assert_eq!(cache.borrow().order(&client_order_id).unwrap(), &order);
        });
    }

    #[rstest]
    fn test_execute_refusal_during_exclusive_borrow() {
        Python::initialize();
        Python::attach(|py| {
            let instance = py.get_type::<PyExecutionAlgorithm>().call0().unwrap();
            let _borrow = instance
                .extract::<PyRefMut<'_, PyExecutionAlgorithm>>()
                .unwrap();
            let e = instance.call_method1("execute", (py.None(),)).unwrap_err();
            assert!(e.is_instance_of::<pyo3::exceptions::PyRuntimeError>(py));
            assert_eq!(
                e.to_string(),
                "RuntimeError: ExecutionAlgorithm.execute is invoked by the v2 runtime endpoint"
            );
        });
    }

    #[rstest]
    fn test_register_in_global_registries_shares_facade_allocation_across_wrapper_clones() {
        Python::initialize();
        Python::attach(|py| {
            let instance = py.get_type::<PyExecutionAlgorithm>().call0().unwrap();
            let facade = instance
                .extract::<PyRef<'_, PyExecutionAlgorithm>>()
                .unwrap();
            let mut registered = facade.clone();

            // The trader registers a clone of the Python object's wrapper
            register_with_trader(&mut registered);
            registered.register_in_global_registries().unwrap();

            let id = registered.exec_algorithm_id().unwrap().inner();
            let facade_address = Rc::as_ptr(&facade.inner).cast::<()>();
            assert_eq!(
                Rc::as_ptr(&get_actor(&id).unwrap()).cast::<()>(),
                facade_address
            );
            assert_eq!(
                Rc::as_ptr(&get_component(&id).unwrap()).cast::<()>(),
                facade_address
            );
        });
    }

    #[rstest]
    #[case::queued(true)]
    #[case::synchronous(false)]
    fn test_wrapper_clone_entries_reject_a_held_allocation_under_queued_delivery(
        #[case] queued: bool,
    ) {
        Python::initialize();
        Python::attach(|py| {
            let (registered, id) = create_registered_wrapper(py);

            // The trader holds a clone of the wrapper, which shares the registered allocation
            let clone = Bound::new(py, registered).unwrap();
            let entry = ActorEntry::<PyExecutionAlgorithmInner>::find(&id).unwrap();
            let config = PyDict::new(py);
            config.set_item("exec_algorithm_id", id.as_str()).unwrap();
            let config = py
                .import("types")
                .unwrap()
                .getattr("SimpleNamespace")
                .unwrap()
                .call((), Some(&config))
                .unwrap();

            let queued_delivery = queued.then(QueuedCallbackScope::enter);

            let call = || {
                let read = clone
                    .call_method0("is_ready")
                    .map(|value| value.extract::<bool>().unwrap())
                    .map_err(|e| e.to_string());
                let write = clone
                    .borrow_mut()
                    .set_log_events(false)
                    .map_err(|e| e.to_string());
                let result = clone
                    .call_method0("start")
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                let init = clone
                    .call_method1("__init__", (&config,))
                    .map(|_| ())
                    .map_err(|e| e.to_string());
                (read, write, result, init)
            };

            // Only a checked step can be held across the calls without aliasing its reference
            let (read, write, result, init) = if queued {
                entry.step(|_| call()).unwrap()
            } else {
                call()
            };

            drop(queued_delivery);

            let state = component_state(&id).unwrap();
            let log_events = clone.borrow().inner().unwrap().core.config.log_events;

            // A rejected write leaves the flag at its default
            assert_eq!(log_events, queued);

            if queued {
                let subject = "Python execution algorithm";
                let read_error = read_conflict(subject, "a method call");
                let write_error = write_conflict(subject, "a method call");
                let start_error = write_conflict("component", "start");
                assert_eq!(result, Err(format!("RuntimeError: {start_error}")));
                assert_eq!(read, Err(format!("RuntimeError: {read_error}")));
                assert_eq!(state, ComponentState::Ready);
                assert_eq!(write, Err(format!("RuntimeError: {write_error}")));
                assert_eq!(init, Err(format!("RuntimeError: {write_error}")));
            } else {
                assert_eq!(read, Ok(true));
                assert_eq!(write, Ok(()));
                assert_eq!(result, Ok(()));
                assert_eq!(init, Ok(()));
                assert_eq!(state, ComponentState::Running);
            }
        });
    }

    #[rstest]
    fn test_publications_run_with_algorithm_access_released() {
        Python::initialize();
        Python::attach(|py| {
            *get_message_bus().borrow_mut() = MessageBus::default();
            let (registered, id) = create_registered_wrapper(py);
            let clone = Bound::new(py, registered.clone()).unwrap();
            let entry = ActorEntry::<PyExecutionAlgorithmInner>::find(&id).unwrap();
            let data = stub_custom_data(1, 42, None, None);

            // A synchronous subscriber runs inside the publication
            let access = Rc::new(RefCell::new(Vec::new()));
            let seen = access.clone();

            let handler = ShareableMessageHandler::from_typed(move |_: &CustomData| {
                let access = if entry.read(|_| ()).is_ok() {
                    "free"
                } else {
                    "busy"
                };

                seen.borrow_mut().push(access);
            });

            msgbus::subscribe_any("data.*".into(), handler, None);

            let queued_delivery = QueuedCallbackScope::enter();
            let published = registered.py_publish_data(&data.data_type, &data);
            let signalled = clone.call_method1("publish_signal", ("alpha", 1));
            drop(queued_delivery);

            published.unwrap();
            signalled.unwrap();
            assert_eq!(*access.borrow(), ["free", "free"]);
        });
    }

    // Registers a Python execution algorithm wrapper as the trader does
    fn create_registered_wrapper(py: Python<'_>) -> (PyExecutionAlgorithm, Ustr) {
        let instance = py.get_type::<PyExecutionAlgorithm>().call0().unwrap();
        let mut registered = instance
            .extract::<PyRef<'_, PyExecutionAlgorithm>>()
            .unwrap()
            .clone();
        register_with_trader(&mut registered);
        registered.register_in_global_registries().unwrap();
        let id = registered.exec_algorithm_id().unwrap().inner();

        (registered, id)
    }

    fn read_conflict(subject: &str, operation: &str) -> String {
        format!(
            "Cannot read {subject} during {operation}: it is already mutably borrowed. Release \
             the existing borrow before accessing it again; callback reentry can cause this \
             conflict"
        )
    }

    fn write_conflict(subject: &str, operation: &str) -> String {
        format!(
            "Cannot modify {subject} during {operation}: it is already borrowed. Release \
             existing borrows before accessing it mutably; callback reentry can cause this conflict"
        )
    }

    #[rstest]
    fn test_register_in_global_registries_rejects_missing_python_wrapper() {
        Python::initialize();
        Python::attach(|_py| {
            let mut algorithm = PyExecutionAlgorithm::new(Some(ExecutionAlgorithmConfig {
                exec_algorithm_id: Some(ExecAlgorithmId::from("UNWRAPPED-ALGO")),
                ..Default::default()
            }));

            register_with_trader(&mut algorithm);

            let error = algorithm
                .register_in_global_registries()
                .expect_err("registering without a Python wrapper must fail");

            assert_eq!(
                error.to_string(),
                "RuntimeError: Cannot register execution algorithm UNWRAPPED-ALGO without a Python wrapper, call `set_python_instance` first"
            );
            assert!(get_component(&Ustr::from("UNWRAPPED-ALGO")).is_none());
            assert!(get_actor(&Ustr::from("UNWRAPPED-ALGO")).is_none());
        });
    }

    #[rstest]
    #[case::order("OrderAlgorithm", false, &["on_order O-PRIMARY-001 access=free"], None)]
    #[case::list_fanout("OrderAlgorithm", true, &[
        "on_order O-PRIMARY-001 access=free",
        "on_order O-PRIMARY-002 access=free",
    ], None)]
    #[case::list_override("ListAlgorithm", true, &["on_order_list 2 access=free"], None)]
    #[case::order_hook_fails(
        "FailingOrderAlgorithm",
        false,
        &[],
        Some(
            "Python on_order failed:\n\
             Traceback (most recent call last):\n  \
             File \"<string>\", line 12, in on_order\n\
             RuntimeError: order hook failure\n"
        ),
    )]
    fn test_primary_hooks_run_without_algorithm_access(
        #[case] class: &str,
        #[case] list: bool,
        #[case] expected: &[&str],
        #[case] failure: Option<&str>,
    ) {
        Python::initialize();
        Python::attach(|py| {
            let namespace = PyDict::new(py);
            namespace
                .set_item("ExecutionAlgorithm", py.get_type::<PyExecutionAlgorithm>())
                .unwrap();
            py.run(
                c_str!(
                    r#"
class OrderAlgorithm(ExecutionAlgorithm):
    def on_order(self, order):
        self.events.append(f"on_order {order.client_order_id} access={self.probe()}")

class ListAlgorithm(OrderAlgorithm):
    def on_order_list(self, order_list, orders):
        self.events.append(f"on_order_list {len(orders)} access={self.probe()}")

class FailingOrderAlgorithm(ExecutionAlgorithm):
    def on_order(self, order):
        raise RuntimeError("order hook failure")
"#
                ),
                Some(&namespace),
                None,
            )
            .unwrap();
            let class = namespace.get_item(class).unwrap().unwrap();
            let instance = class.call0().unwrap();

            let id = Ustr::from("PRIMARY-HOOK-ALGO");
            let allocation: Rc<UnsafeCell<dyn Actor>> = instance
                .cast::<PyExecutionAlgorithm>()
                .unwrap()
                .borrow()
                .inner
                .clone();
            with_actor_registry(|registry| registry.insert(id, allocation));

            // Reports whether a step of a synchronous entry can access the algorithm
            let probe = PyCFunction::new_closure(py, None, None, move |_, _| {
                let entry = ActorEntry::<PyExecutionAlgorithmInner>::find(&id);
                match entry.map(|entry| entry.step(|_| ())) {
                    Some(Ok(())) => "free",
                    _ => "busy",
                }
            })
            .unwrap();

            instance.setattr("events", PyList::empty(py)).unwrap();
            instance.setattr("probe", probe).unwrap();

            let instrument_id = InstrumentId::from("BTC/USDT.BINANCE");
            let strategy_id = StrategyId::from("STRAT-PRIMARY");
            let first = OrderTestBuilder::new(OrderType::Market)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(ClientOrderId::from("O-PRIMARY-001"))
                .quantity(Quantity::from("1.0"))
                .build();
            let second = OrderTestBuilder::new(OrderType::Market)
                .strategy_id(strategy_id)
                .instrument_id(instrument_id)
                .client_order_id(ClientOrderId::from("O-PRIMARY-002"))
                .quantity(Quantity::from("2.0"))
                .build();

            let primary = if list {
                let order_list = OrderList::new(
                    OrderListId::from("OL-PRIMARY-001"),
                    instrument_id,
                    strategy_id,
                    vec![first.client_order_id(), second.client_order_id()],
                    0.into(),
                );

                Primary::List(order_list, vec![first, second])
            } else {
                Primary::Order(first)
            };

            let queued_delivery = QueuedCallbackScope::enter();
            let entry = ActorEntry::<PyExecutionAlgorithmInner>::find(&id).unwrap();
            let result = PyExecutionAlgorithmInner::call_primary_hook(&entry, primary);
            drop(queued_delivery);
            deregister_actor(&id);

            let events = instance.getattr("events").unwrap();
            let error = result.err().map(|e| e.to_string());
            assert_eq!(events.extract::<Vec<String>>().unwrap(), expected);
            assert_eq!(error.as_deref(), failure);
        });
    }

    #[rstest]
    fn test_facade_lifecycle_releases_its_receiver_before_the_hook_runs() {
        Python::initialize();
        Python::attach(|py| {
            let namespace = PyDict::new(py);
            namespace
                .set_item("ExecutionAlgorithm", py.get_type::<PyExecutionAlgorithm>())
                .unwrap();
            py.run(
                c_str!(
                    r#"
class ReceiverAlgorithm(ExecutionAlgorithm):
    def on_start(self):
        self.receivers.append(f"on_start {self.receiver(self)}")

    def on_stop(self):
        self.receivers.append(f"on_stop {self.receiver(self)}")
"#
                ),
                Some(&namespace),
                None,
            )
            .unwrap();
            let class = namespace.get_item("ReceiverAlgorithm").unwrap().unwrap();
            let instance = class.call0().unwrap();
            register_with_trader(
                &mut instance
                    .cast::<PyExecutionAlgorithm>()
                    .unwrap()
                    .borrow_mut(),
            );

            // Reports whether a call on the Python algorithm still holds its PyO3 receiver
            let receiver = PyCFunction::new_closure(py, None, None, |args, _| {
                let algorithm = args.get_item(0).unwrap();
                match algorithm
                    .cast::<PyExecutionAlgorithm>()
                    .unwrap()
                    .try_borrow_mut()
                {
                    Ok(_) => "free",
                    Err(_) => "held",
                }
            })
            .unwrap();

            instance.setattr("receivers", PyList::empty(py)).unwrap();
            instance.setattr("receiver", receiver).unwrap();

            instance.call_method0("start").unwrap();
            instance.call_method0("stop").unwrap();

            let receivers = instance.getattr("receivers").unwrap();
            assert_eq!(
                receivers.extract::<Vec<String>>().unwrap(),
                ["on_start free", "on_stop free"]
            );
        });
    }

    fn register_with_trader(algorithm: &mut PyExecutionAlgorithm) {
        let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
        let cache = Rc::new(RefCell::new(Cache::default()));

        let portfolio = Rc::new(RefCell::new(Portfolio::new(
            clock.clone(),
            cache.clone(),
            None,
        )));

        algorithm
            .register(TraderId::from("TRADER-001"), clock, cache, portfolio)
            .unwrap();
    }
}
