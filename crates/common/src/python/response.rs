// -------------------------------------------------------------------------------------------------
//  Copyright (C) 2015-2027 Nautech Systems Pty Ltd. All rights reserved.
//  https://nautechsystems.io
//  Licensed under the GNU Lesser General Public License Version 3.0 (the "License");
//  You may not use this file except in compliance with the License.
//  You may obtain a copy of the License at https://www.gnu.org/licenses/lgpl-3.0.en.html
//  Unless required by applicable law or agreed to in writing, software
//  distributed under the License is distributed on an "AS IS" BASIS,
//  WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
//  See the License for the specific language governing permissions and
//  limitations under the License.
// -------------------------------------------------------------------------------------------------

//! Historical response conversion and Python callback delivery.
//!
//! A response reaches a Python component in steps: indicator updates, the typed payload hook,
//! `on_data_response` once the request state accepts the envelope, the terminal callback of the
//! request, then each completion group that became ready.
//!
//! Synchronous delivery runs the steps before the response handler returns. Its hooks run after
//! the handler releases its actor reference, but its indicator updates run under that reference.
//! Queued delivery runs the same steps from a [`DetachedCallback`] at a later drain, and every
//! step that runs Python holds no access to the component.

use std::{fmt::Debug, rc::Rc};

use nautilus_core::{
    UUID4,
    python::{
        params::params_to_pydict, to_pyruntime_err, to_pytype_err, to_pyvalue_err,
        upgrade_py_weakref,
    },
};
use nautilus_model::{
    data::CustomData,
    identifiers::ClientId,
    python::{data::PyNautilusDataType, instruments::instrument_any_to_pyobject},
};
use pyo3::{
    IntoPyObjectExt,
    prelude::*,
    sync::PyOnceLock,
    types::{PyDict, PyList, PyWeakrefReference},
};
use ustr::Ustr;

use crate::{
    actor::{
        BarWarmupBuffer, DataActor, DataActorNative, ResponseScope, callbacks_queued,
        data_actor::queue_released_bars,
        indicators::Indicators,
        registry::{ActorEntry, DetachedCallback, actor_lifecycle_generation},
    },
    component::ComponentAccessError,
    messages::data::{DataResponse, DataResponseEnvelope},
    msgbus::TypedHandler,
    python::{
        delivery::{DataDelivery, HookOwner, call_current_hook, queue},
        logging::format_exception,
    },
};

/// Historical response metadata with a lazily converted Python payload.
#[pyo3_stub_gen::derive::gen_stub_pyclass(module = "nautilus_trader.common")]
#[pyclass(name = "DataResponse", module = "nautilus_trader.common", frozen)]
pub struct PyDataResponse {
    envelope: DataResponseEnvelope,
    data: PyOnceLock<Py<PyAny>>,
}

impl PyDataResponse {
    fn new(envelope: DataResponseEnvelope) -> Self {
        Self {
            envelope,
            data: PyOnceLock::new(),
        }
    }
}

impl Debug for PyDataResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(PyDataResponse))
            .field("envelope", &self.envelope)
            .finish_non_exhaustive()
    }
}

#[pyo3_stub_gen::derive::gen_stub_pymethods]
#[pymethods]
impl PyDataResponse {
    #[getter]
    fn correlation_id(&self) -> String {
        self.envelope.correlation_id().to_string()
    }

    #[getter]
    fn completed(&self) -> bool {
        self.envelope.completed()
    }

    #[getter]
    fn sub_correlation_id(&self) -> Option<String> {
        self.envelope.sub_correlation_id().map(|id| id.to_string())
    }

    #[getter]
    fn failure_reason(&self) -> Option<&str> {
        self.envelope.failure_reason()
    }

    #[getter]
    fn kind(&self) -> Option<PyNautilusDataType> {
        self.envelope
            .response()
            .map(|r| PyNautilusDataType::new(r.data_kind()))
    }

    #[getter]
    fn client_id(&self) -> Option<ClientId> {
        self.envelope.response().map(|r| *r.client_id())
    }

    #[getter]
    fn params(&self, py: Python<'_>) -> PyResult<Option<Py<PyDict>>> {
        self.envelope
            .response()
            .and_then(DataResponse::params)
            .map(|params| params_to_pydict(py, params))
            .transpose()
    }

    #[getter]
    fn start(&self) -> Option<u64> {
        self.envelope
            .response()
            .and_then(DataResponse::start)
            .map(|v| v.as_u64())
    }

    #[getter]
    fn end(&self) -> Option<u64> {
        self.envelope
            .response()
            .and_then(DataResponse::end)
            .map(|v| v.as_u64())
    }

    #[getter]
    fn ts_init(&self) -> Option<u64> {
        self.envelope.response().map(|r| r.ts_init().as_u64())
    }

    #[getter]
    fn data(&self, py: Python<'_>) -> PyResult<Py<PyAny>> {
        self.data
            .get_or_try_init(py, || response_data(py, self.envelope.response()))
            .map(|value| value.clone_ref(py))
    }
}

/// Builds a response handler that releases actor access before invoking Python hooks.
///
/// Under queued delivery the handler queues the response, and its hooks run at a later callback
/// drain.
#[doc(hidden)]
pub fn response_handler<T>(
    actor_id: Ustr,
    callback: Option<TypedHandler<DataResponseEnvelope>>,
) -> TypedHandler<DataResponseEnvelope>
where
    T: DataActor + HookOwner + Debug + 'static,
{
    TypedHandler::from(move |envelope: &DataResponseEnvelope| {
        if callbacks_queued() {
            queue_response::<T>(actor_id, envelope, callback.as_ref());
            return;
        }

        let Some((mut scope, instance, failure)) = prepare_response::<T>(actor_id, envelope) else {
            return;
        };
        let envelope = failure.as_ref().unwrap_or(envelope);

        Python::attach(|py| {
            let wrapper = PyDataResponse::new(envelope.clone());

            if let Some(instance) = &instance
                && let Err(e) = dispatch_payload(py, instance, &wrapper, None)
            {
                log::error!(
                    "Python historical data hook failed: {}",
                    format_exception(&e)
                );
            }

            let mut overflow = None;

            let current = ActorEntry::<T>::find(&actor_id)
                .and_then(|entry| {
                    entry
                        .read(|actor| {
                            let core = actor.core();
                            overflow = core.bar_warmup().failure_after_history(envelope);
                            core.complete_request(overflow.as_ref().unwrap_or(envelope), &scope)
                        })
                        .ok()
                })
                .unwrap_or(false);

            if current {
                let envelope = overflow.as_ref().unwrap_or(envelope);
                let wrapper = if overflow.is_some() {
                    PyDataResponse::new(envelope.clone())
                } else {
                    wrapper
                };
                dispatch_completion(py, instance.as_ref(), wrapper, None);
                dispatch_callback::<T>(actor_id, &scope, envelope, callback.as_ref());
            }

            if scope.is_outermost() {
                replay_released_bars::<T>(actor_id);
            }
            scope.leave();
            let request_id = *envelope.correlation_id();
            drain_groups::<T>(py, actor_id, instance.as_ref(), scope, request_id);
        });
    })
}

/// Builds a Python historical response handler with an optional terminal callback.
///
/// # Errors
///
/// Returns an error if `callback` is not callable.
#[doc(hidden)]
pub fn request_handler<T>(
    py: Python<'_>,
    actor_id: Ustr,
    callback: Option<Py<PyAny>>,
) -> PyResult<TypedHandler<DataResponseEnvelope>>
where
    T: DataActor + HookOwner + Debug + 'static,
{
    let callback = completion_handler(py, callback)?;
    Ok(response_handler::<T>(actor_id, callback))
}

fn drain_groups<T>(
    py: Python<'_>,
    actor_id: Ustr,
    instance: Option<&Py<PyAny>>,
    origin: ResponseScope,
    request_id: UUID4,
) where
    T: DataActor + HookOwner + Debug + 'static,
{
    let mut origin = Some(origin);

    loop {
        let prepared = read_actor::<T, _>(actor_id, |actor| {
            if !actor.core().is_response_current(origin.as_ref()?) {
                return None;
            }

            if actor.core().groups_await_replay() {
                queue_groups(actor, origin.take()?, request_id);
                return None;
            }

            let (envelope, callback) = actor.core().next_group_response()?;
            let scope = actor.core().begin_response(envelope.correlation_id())?;
            actor
                .core()
                .complete_request(&envelope, &scope)
                .then_some((envelope, scope, callback))
        })
        .flatten();

        let Some((envelope, scope, callback)) = prepared else {
            return;
        };

        let wrapper = PyDataResponse::new(envelope.clone());
        dispatch_completion(py, instance, wrapper, None);
        dispatch_callback::<T>(actor_id, &scope, &envelope, callback.as_ref());
        drop(callback);

        if !callbacks_queued() && scope.is_outermost() {
            replay_released_bars::<T>(actor_id);
        }
    }
}

/// Reads the ID of the registered actor that `entry` holds, for its `request_join` method.
///
/// `resource` names the facade of the actor in the error for a busy actor.
///
/// # Errors
///
/// Returns an error if the actor is busy under queued delivery, or the error `unregistered` if
/// the actor is not registered.
#[doc(hidden)]
pub fn request_join_actor_id<T>(
    entry: &ActorEntry<T>,
    resource: &'static str,
    unregistered: &'static str,
) -> PyResult<Ustr>
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    entry
        .read(|actor| {
            actor
                .core()
                .is_registered()
                .then(|| actor.core().actor_id().inner())
        })
        .map_err(|_| {
            to_pyruntime_err(ComponentAccessError::ReadConflict {
                resource,
                operation: "request_join",
            })
        })?
        .ok_or_else(|| to_pyruntime_err(unregistered))
}

/// Extracts a request ID accepted by Python joins and pending inspection.
///
/// # Errors
///
/// Returns an error if the value is neither a UUID nor a valid UUID string.
#[doc(hidden)]
pub fn extract_request_id(value: &Bound<'_, PyAny>) -> PyResult<UUID4> {
    if let Ok(id) = value.extract::<UUID4>() {
        return Ok(id);
    }

    value.extract::<String>()?.parse().map_err(to_pyvalue_err)
}

/// Registers a Python completion join and drains ready notifications outside actor access.
///
/// # Errors
///
/// Returns an error if the actor is unavailable, its Python instance cannot be resolved,
/// the callback is not callable, or the group IDs fail native validation.
#[doc(hidden)]
pub fn request_join<T>(
    py: Python<'_>,
    actor_id: Ustr,
    request_ids: Vec<UUID4>,
    request_id: Option<UUID4>,
    callback: Option<Py<PyAny>>,
) -> PyResult<String>
where
    T: DataActor + HookOwner + Debug + 'static,
{
    let callback = completion_handler(py, callback)?;

    let find = || {
        ActorEntry::<T>::find(&actor_id).ok_or_else(|| to_pyruntime_err("Actor is not registered"))
    };

    let busy = |e| to_pyruntime_err(format!("Cannot access actor {actor_id}: {e}"));

    // The upgrade can run a Python finalizer, so it runs with access released. That finalizer
    // can retire the actor, so the registration step finds the actor again.
    let instance = find()?.read(T::instance).map_err(busy)?;
    let instance = upgrade_py_weakref(instance.as_deref(), &actor_id)?;

    // A rejected registration drops its handler, so the step takes a clone and the callback is
    // destroyed after access ends
    let registered = find()?
        .read(|actor| {
            let id = actor
                .core()
                .register_request_group(request_ids, request_id, callback.clone())
                .map_err(to_pyvalue_err)?;
            let scope = actor
                .core()
                .begin_response(&id)
                .expect("newly registered group is pending");
            PyResult::Ok((id, scope))
        })
        .map_err(busy);

    drop(callback);
    let (id, mut scope) = registered??;

    scope.leave();
    drain_groups::<T>(py, actor_id, instance.as_ref(), scope, id);
    Ok(id.to_string())
}

fn completion_handler(
    py: Python<'_>,
    callback: Option<Py<PyAny>>,
) -> PyResult<Option<TypedHandler<DataResponseEnvelope>>> {
    let Some(callback) = callback else {
        return Ok(None);
    };

    if !callback.bind(py).is_callable() {
        return Err(to_pytype_err("callback must be callable"));
    }

    Ok(Some(TypedHandler::from(
        move |envelope: &DataResponseEnvelope| {
            Python::attach(|py| {
                if let Err(e) = callback.call1(py, (envelope.correlation_id().to_string(),)) {
                    log::error!(
                        "Python historical request callback failed: {}",
                        format_exception(&e)
                    );
                }
            });
        },
    )))
}

fn dispatch_callback<T>(
    actor_id: Ustr,
    scope: &ResponseScope,
    envelope: &DataResponseEnvelope,
    callback: Option<&TypedHandler<DataResponseEnvelope>>,
) where
    T: DataActor + DataActorNative + Debug + 'static,
{
    call_current_callback(callback, envelope, || {
        envelope.completed()
            && read_actor::<T, _>(actor_id, |actor| actor.core().is_response_current(scope))
                == Some(true)
    });
}

fn call_current_callback(
    callback: Option<&TypedHandler<DataResponseEnvelope>>,
    envelope: &DataResponseEnvelope,
    is_current: impl FnOnce() -> bool,
) {
    if let Some(callback) = callback
        && is_current()
    {
        callback.0.handle(envelope);
    }
}

// Reads the actor in a step of a synchronous entry, and logs an actor that the step cannot access
fn read_actor<T, R>(actor_id: Ustr, step: impl FnOnce(&T) -> R) -> Option<R>
where
    T: DataActor + DataActorNative + Debug + 'static,
{
    match ActorEntry::<T>::find(&actor_id)?.read(step) {
        Ok(result) => Some(result),
        Err(e) => {
            log::error!("Cannot access actor {actor_id} for request completion: {e}");
            None
        }
    }
}

fn dispatch_completion(
    py: Python<'_>,
    instance: Option<&Py<PyAny>>,
    wrapper: PyDataResponse,
    is_current: Option<&dyn Fn() -> bool>,
) {
    let Some(instance) = instance else {
        return;
    };

    if is_current.is_some_and(|check| !check()) {
        return;
    }

    let result = Py::new(py, wrapper).and_then(|response| {
        call_current_hook(
            py,
            instance,
            "on_data_response",
            response.into_any(),
            is_current,
        )
    });

    if let Err(e) = result {
        log::error!("Python on_data_response failed: {}", format_exception(&e));
    }
}

// Also returns the hold failure that replaces a successful final `envelope`
fn prepare_response<T>(
    actor_id: Ustr,
    envelope: &DataResponseEnvelope,
) -> Option<(
    ResponseScope,
    Option<Py<PyAny>>,
    Option<DataResponseEnvelope>,
)>
where
    T: DataActor + HookOwner + Debug + 'static,
{
    let Some(entry) = ActorEntry::<T>::find(&actor_id) else {
        log::error!("Actor {actor_id} not found for response handling");
        return None;
    };

    let Ok(prepared) = entry.read(|actor| {
        let core = actor.core();
        let failure = core.bar_warmup().failure(envelope);
        let envelope = failure.as_ref().unwrap_or(envelope);
        let scope = core.begin_response(envelope.correlation_id())?;
        let updates = updates_indicators(envelope)
            .then(|| (core.indicators().clone(), core.bar_warmup().clone()));
        let instance = actor.instance();
        Some((scope, updates, instance, failure))
    }) else {
        return None;
    };

    let (scope, updates, instance, failure) = prepared?;
    if let Some((indicators, warmup)) = updates {
        update_indicators(&indicators, &warmup, envelope);
    }
    let instance = upgrade_instance(instance.as_deref(), actor_id);
    Some((scope, instance, failure))
}

fn replay_released_bars<T: DataActor + HookOwner + Debug + 'static>(actor_id: Ustr) {
    let Some(actor) = ActorEntry::<T>::find(&actor_id) else {
        return;
    };

    while let Ok(Some((bar, current, _replay))) =
        actor.read(|actor| actor.core().bar_warmup().next_released())
    {
        let generation = actor_lifecycle_generation(&actor_id);
        let is_current = || {
            current && generation.is_some() && actor_lifecycle_generation(&actor_id) == generation
        };
        let mut delivery = DataDelivery::new(&bar).expect("bars have a data delivery");
        while let Ok(Some(invocation)) =
            actor.step(|actor| delivery.prepare(actor, is_current(), |_, _| false))
        {
            delivery.invoke(invocation, is_current);
        }
    }
}

fn updates_indicators(envelope: &DataResponseEnvelope) -> bool {
    matches!(
        envelope.response(),
        Some(DataResponse::Quotes(_) | DataResponse::Trades(_) | DataResponse::Bars(_))
    )
}

fn update_indicators(
    indicators: &Indicators,
    warmup: &BarWarmupBuffer,
    envelope: &DataResponseEnvelope,
) {
    let result = match envelope.response() {
        Some(DataResponse::Quotes(r)) => indicators.handle_quotes(&r.data),
        Some(DataResponse::Trades(r)) => indicators.handle_trades(&r.data),
        Some(DataResponse::Bars(r)) => {
            let _history = warmup.history(*envelope.correlation_id());
            warmup.handle_history(indicators, &r.data)
        }
        _ => Ok(()),
    };

    if let Err(e) = result {
        log::error!("Historical indicator update failed: {e}");
    }
}

fn upgrade_instance(
    instance: Option<&Py<PyWeakrefReference>>,
    actor_id: Ustr,
) -> Option<Py<PyAny>> {
    upgrade_py_weakref(instance, &actor_id).unwrap_or_else(|e| {
        log::error!(
            "Python response instance lookup failed: {}",
            format_exception(&e)
        );
        None
    })
}

fn queue_response<T>(
    actor_id: Ustr,
    envelope: &DataResponseEnvelope,
    callback: Option<&TypedHandler<DataResponseEnvelope>>,
) where
    T: DataActor + HookOwner + Debug + 'static,
{
    let delivered = queue::<T, _, _>(actor_id, envelope, |envelope| {
        Some(ResponseCallback {
            actor_id,
            envelope: envelope.clone(),
            callback: callback.cloned(),
            stage: ResponseStage::Begin,
            instance: None,
            scope: None,
            wrapper: None,
            group: None,
        })
    });

    if !delivered {
        log::error!("Actor {actor_id} not found for response handling");
    }
}

// Queues the delivery of the ready groups behind the replay they wait for, unless a group step
// pending behind that replay delivers them. The terminal envelope only names the origin request
// and reaches no hook
fn queue_groups<T>(actor: &T, origin: ResponseScope, request_id: UUID4)
where
    T: DataActor + HookOwner + Debug + 'static,
{
    if !actor.core().claim_group_step() {
        return;
    }
    let actor_id = actor.core().actor_id().inner();
    let instance = actor.instance();
    let envelope = DataResponseEnvelope::terminal(request_id, None);

    queue::<T, _, _>(actor_id, &envelope, |envelope| {
        Some(ResponseCallback {
            actor_id,
            envelope: envelope.clone(),
            callback: None,
            stage: ResponseStage::Groups,
            instance,
            scope: Some(origin),
            wrapper: None,
            group: None,
        })
    });
}

// A queued envelope that reaches a Python component in the steps of the synchronous handler, or
// the group step of a response whose groups waited for a replay.
// A step never destroys a callback or a Python object during preparation.
struct ResponseCallback {
    actor_id: Ustr,
    envelope: DataResponseEnvelope,
    callback: Option<TypedHandler<DataResponseEnvelope>>,
    stage: ResponseStage,
    instance: Option<Rc<Py<PyWeakrefReference>>>,
    scope: Option<ResponseScope>,
    wrapper: Option<PyDataResponse>,
    group: Option<ResponseGroup>,
}

// `scope` is `None` for a group that its request state does not accept, which calls no hook
struct ResponseGroup {
    envelope: DataResponseEnvelope,
    callback: Option<TypedHandler<DataResponseEnvelope>>,
    // Finalizing the callback can create another ready join, which waits for this scope to end
    scope: Option<ResponseScope>,
}

enum ResponseStage {
    Begin,
    Payload,
    Completion,
    Callback,
    Groups,
    GroupCallback,
}

enum ResponseInvocation {
    Indicators(Box<Indicators>, BarWarmupBuffer),
    Payload,
    Completion,
    Callback,
    GroupCompletion,
    // Runs the terminal callback of the group when `true`, then releases the group
    GroupCallback(bool),
}

impl<T> DetachedCallback<T> for ResponseCallback
where
    T: DataActor + HookOwner + Debug + 'static,
{
    type Invocation = ResponseInvocation;

    const LIFECYCLE_BOUND: bool = false;

    // A response follows the state of its request, not the lifecycle of the component
    fn prepare(&mut self, actor: &mut T, _current: bool) -> Option<ResponseInvocation> {
        let core = actor.core();

        loop {
            match self.stage {
                ResponseStage::Begin => {
                    // A request whose hold filled completes with that failure
                    if let Some(failure) = core.bar_warmup().failure(&self.envelope) {
                        self.envelope = failure;
                    }
                    self.scope = Some(core.begin_response(self.envelope.correlation_id())?);
                    self.instance = actor.instance();
                    self.stage = ResponseStage::Payload;

                    if updates_indicators(&self.envelope) {
                        let indicators = Box::new(core.indicators().clone());
                        let warmup = core.bar_warmup().clone();
                        return Some(ResponseInvocation::Indicators(indicators, warmup));
                    }
                }
                ResponseStage::Payload => {
                    let scope = self.scope.as_ref()?;
                    self.stage = ResponseStage::Completion;

                    // An indicator update can clear the request
                    if self.instance.is_some() && core.is_response_current(scope) {
                        return Some(ResponseInvocation::Payload);
                    }
                }
                ResponseStage::Completion => {
                    if let Some(failure) = core.bar_warmup().failure(&self.envelope) {
                        self.envelope = failure;
                    }
                    let scope = self.scope.as_ref()?;
                    if core.complete_request(&self.envelope, scope) {
                        queue_released_bars(&*actor);
                        self.stage = ResponseStage::Callback;
                        return Some(ResponseInvocation::Completion);
                    }

                    self.stage = ResponseStage::Groups;
                }
                ResponseStage::Callback => {
                    let scope = self.scope.as_ref()?;
                    self.stage = ResponseStage::Groups;

                    if self.callback.is_some()
                        && self.envelope.completed()
                        && core.is_response_current(scope)
                    {
                        return Some(ResponseInvocation::Callback);
                    }
                }
                ResponseStage::Groups => {
                    let origin = self.scope.as_mut()?;
                    origin.leave();
                    if !core.is_response_current(origin) {
                        return None;
                    }

                    if core.groups_await_replay() {
                        let origin = self.scope.take()?;
                        queue_groups(&*actor, origin, *self.envelope.correlation_id());
                        return None;
                    }

                    let (envelope, callback) = core.next_group_response()?;
                    let scope = core
                        .begin_response(envelope.correlation_id())
                        .filter(|scope| core.complete_request(&envelope, scope));
                    let completed = scope.is_some();
                    self.stage = ResponseStage::GroupCallback;
                    self.group = Some(ResponseGroup {
                        envelope,
                        callback,
                        scope,
                    });

                    if completed {
                        return Some(ResponseInvocation::GroupCompletion);
                    }
                }
                ResponseStage::GroupCallback => {
                    let group = self.group.as_ref()?;
                    let run = group.scope.as_ref().is_some_and(|scope| {
                        group.callback.is_some()
                            && group.envelope.completed()
                            && core.is_response_current(scope)
                    });

                    self.stage = ResponseStage::Groups;
                    return Some(ResponseInvocation::GroupCallback(run));
                }
            }
        }
    }

    fn invoke(&mut self, invocation: ResponseInvocation, is_current: impl Fn() -> bool) {
        let request_current = || {
            is_current()
                && self.scope.as_ref().is_some_and(|scope| {
                    read_actor::<T, _>(self.actor_id, |actor| {
                        actor.core().is_response_current(scope)
                    }) == Some(true)
                })
        };

        Python::attach(|py| match invocation {
            ResponseInvocation::Indicators(indicators, warmup) => {
                if request_current() {
                    update_indicators(&indicators, &warmup, &self.envelope);
                }
            }
            ResponseInvocation::Payload => {
                let Some(instance) = upgrade_instance(self.instance.as_deref(), self.actor_id)
                else {
                    return;
                };

                let wrapper = self
                    .wrapper
                    .insert(PyDataResponse::new(self.envelope.clone()));

                if let Err(e) = dispatch_payload(py, &instance, wrapper, Some(&request_current)) {
                    log::error!(
                        "Python historical data hook failed: {}",
                        format_exception(&e)
                    );
                }
            }
            ResponseInvocation::Completion => {
                let instance = upgrade_instance(self.instance.as_deref(), self.actor_id);
                let wrapper = self
                    .wrapper
                    .take()
                    .filter(|wrapper| {
                        wrapper.envelope.failure_reason() == self.envelope.failure_reason()
                    })
                    .unwrap_or_else(|| PyDataResponse::new(self.envelope.clone()));
                dispatch_completion(py, instance.as_ref(), wrapper, Some(&request_current));
            }
            ResponseInvocation::Callback => {
                call_current_callback(self.callback.as_ref(), &self.envelope, request_current);
            }
            ResponseInvocation::GroupCompletion => {
                let Some(group) = &self.group else {
                    return;
                };

                let instance = upgrade_instance(self.instance.as_deref(), self.actor_id);
                let wrapper = PyDataResponse::new(group.envelope.clone());
                dispatch_completion(py, instance.as_ref(), wrapper, Some(&request_current));
            }
            ResponseInvocation::GroupCallback(run) => {
                if let Some(group) = self.group.take()
                    && run
                {
                    call_current_callback(
                        group.callback.as_ref(),
                        &group.envelope,
                        request_current,
                    );
                }
            }
        });
    }
}

fn dispatch_payload(
    py: Python<'_>,
    instance: &Py<PyAny>,
    wrapper: &PyDataResponse,
    mut is_current: Option<&dyn Fn() -> bool>,
) -> PyResult<()> {
    let Some(response) = wrapper.envelope.response() else {
        return Ok(());
    };

    if is_current.is_some_and(|check| !check()) {
        return Ok(());
    }

    match response {
        DataResponse::Instruments(r) => {
            for instrument in &r.data {
                let value = instrument_any_to_pyobject(py, instrument.clone())?;
                // The entire instrument list is one payload step once its first hook enters
                if !call_current_hook(py, instance, "on_instrument", value, is_current.take())? {
                    break;
                }
            }

            return Ok(());
        }
        DataResponse::OptionChainReferencePrice(_) => return Ok(()),
        _ => {}
    }

    let hook = match response {
        DataResponse::Data(_) => "on_historical_data",
        DataResponse::Instrument(_) => "on_instrument",
        DataResponse::Book(_) => "on_book",
        DataResponse::BookDeltas(_) => "on_historical_book_deltas",
        DataResponse::BookDepth(_) => "on_historical_book_depth",
        DataResponse::Quotes(_) => "on_historical_quotes",
        DataResponse::Trades(_) => "on_historical_trades",
        DataResponse::FundingRates(_) => "on_historical_funding_rates",
        DataResponse::Bars(_) => "on_historical_bars",
        DataResponse::Instruments(_) | DataResponse::OptionChainReferencePrice(_) => unreachable!(),
    };

    let data = wrapper.data(py)?;
    call_current_hook(py, instance, hook, data, is_current)?;
    Ok(())
}

fn response_data(py: Python<'_>, response: Option<&DataResponse>) -> PyResult<Py<PyAny>> {
    let Some(response) = response else {
        return Ok(py.None());
    };

    match response {
        DataResponse::Data(r) => {
            if let Some(data) = r.data.downcast_ref::<CustomData>() {
                data.clone().into_py_any(py)
            } else if let Some(data) = r.data.downcast_ref::<Vec<CustomData>>() {
                data.clone().into_py_any(py)
            } else {
                Err(to_pytype_err("Unsupported historical custom data payload"))
            }
        }
        DataResponse::Instrument(r) => instrument_any_to_pyobject(py, r.data.clone()),
        DataResponse::Instruments(r) => {
            let values = r
                .data
                .iter()
                .map(|value| instrument_any_to_pyobject(py, value.clone()))
                .collect::<PyResult<Vec<_>>>()?;
            Ok(PyList::new(py, values)?.into_any().unbind())
        }
        DataResponse::Book(r) => r.data.clone().into_py_any(py),
        DataResponse::BookDeltas(r) => r.data.to_vec().into_py_any(py),
        DataResponse::BookDepth(r) => r.data.to_vec().into_py_any(py),
        DataResponse::Quotes(r) => r.data.to_vec().into_py_any(py),
        DataResponse::Trades(r) => r.data.to_vec().into_py_any(py),
        DataResponse::FundingRates(r) => r.data.to_vec().into_py_any(py),
        DataResponse::Bars(r) => r.data.to_vec().into_py_any(py),
        DataResponse::OptionChainReferencePrice(r) => r.price.into_py_any(py),
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::{
        data::{BatchView, DataType, NautilusDataType, QuoteTick},
        identifiers::ClientId,
    };
    use rstest::rstest;

    use super::*;
    use crate::messages::data::{CustomDataResponse, QuotesResponse};

    #[rstest]
    fn test_response_metadata_is_lazy_and_terminal_can_omit_payload() {
        Python::initialize();
        Python::attach(|py| {
            let root = UUID4::new();

            let payload = CustomDataResponse::new(
                root,
                ClientId::new("HISTORY"),
                None,
                DataType::new("Opaque", None, None),
                42_u8,
                Some(UnixNanos::from(11)),
                Some(UnixNanos::from(23)),
                UnixNanos::from(37),
                None,
            );

            let wrapper = PyDataResponse {
                envelope: DataResponseEnvelope::new(DataResponse::Data(payload), false, None),
                data: PyOnceLock::new(),
            };

            assert_eq!(wrapper.correlation_id(), root.to_string());
            assert_eq!(
                wrapper.kind().unwrap().inner(),
                NautilusDataType::Custom {
                    type_name: "Opaque".to_owned()
                }
            );
            assert_eq!(wrapper.client_id(), Some(ClientId::new("HISTORY")));
            assert_eq!(
                (wrapper.start(), wrapper.end(), wrapper.ts_init()),
                (Some(11), Some(23), Some(37))
            );
            assert!(!wrapper.completed());
            assert!(wrapper.data.get(py).is_none());
            assert!(wrapper.data(py).is_err());
            assert!(wrapper.data.get(py).is_none());

            let terminal = PyDataResponse {
                envelope: DataResponseEnvelope::terminal(root, Some("source failed".to_owned())),
                data: PyOnceLock::new(),
            };

            assert!(terminal.data(py).unwrap().is_none(py));
            assert!(terminal.completed());
            assert_eq!(terminal.failure_reason(), Some("source failed"));
            assert!(terminal.kind().is_none());
            assert!(terminal.client_id().is_none());
        });
    }

    #[rstest]
    fn test_response_data_is_an_ordinary_cached_python_list() {
        Python::initialize();
        Python::attach(|py| {
            let payload = CustomDataResponse::new(
                UUID4::new(),
                ClientId::new("HISTORY"),
                None,
                DataType::new("Custom", None, None),
                Vec::<CustomData>::new(),
                None,
                None,
                UnixNanos::from(37),
                None,
            );

            let wrapper = PyDataResponse {
                envelope: DataResponseEnvelope::new(DataResponse::Data(payload), true, None),
                data: PyOnceLock::new(),
            };

            let first = wrapper.data(py).unwrap();
            let second = wrapper.data(py).unwrap();
            assert!(first.is(&second));
            assert_eq!(first.bind(py).cast::<PyList>().unwrap().len(), 0);
        });
    }

    #[rstest]
    #[case::visible(1..2)]
    #[case::empty(1..1)]
    fn test_response_data_list_contains_only_visible_rows(#[case] range: std::ops::Range<usize>) {
        Python::initialize();
        Python::attach(|py| {
            let rows = [11, 23, 37].map(|ts| QuoteTick {
                ts_init: UnixNanos::from(ts),
                ..Default::default()
            });

            let expected = rows[range.clone()].to_vec();

            let payload = QuotesResponse::new(
                UUID4::new(),
                ClientId::new("HISTORY"),
                rows[1].instrument_id,
                BatchView::new(std::sync::Arc::new(rows.to_vec()), range),
                None,
                None,
                UnixNanos::from(41),
                None,
            );

            let wrapper = PyDataResponse {
                envelope: DataResponseEnvelope::new(DataResponse::Quotes(payload), true, None),
                data: PyOnceLock::new(),
            };

            let first = wrapper.data(py).unwrap();
            let second = wrapper.data(py).unwrap();
            let list = first.bind(py).cast::<PyList>().unwrap();

            assert!(first.is(&second));
            assert_eq!(list.extract::<Vec<QuoteTick>>().unwrap(), expected);
        });
    }
}
