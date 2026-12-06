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

//! Hooks of the synchronous entries of Python components.
//!
//! A synchronous entry, such as a lifecycle or persistence call, applies its effect before it
//! returns. It prepares each hook under access to the component and calls it after releasing
//! that access, so the hook can use the component.

use indexmap::IndexMap;
use nautilus_core::python::to_pyruntime_err;
use nautilus_model::{
    orders::{OrderAny, OrderList},
    python::orders::order_any_to_pyobject,
};
use pyo3::{
    IntoPyObjectExt,
    prelude::*,
    types::{PyBytes, PyDict, PyList},
};

use crate::{
    actor::{Actor, DataActor, registry::ActorEntry},
    component::{DetachedHook, Lifecycle},
    python::{
        delivery::{HookCall, HookOwner},
        logging::format_exception,
    },
};

/// Returns the name of the Python hook for `operation`.
#[must_use]
pub const fn lifecycle_hook_name(operation: Lifecycle) -> &'static str {
    match operation {
        Lifecycle::Start => "on_start",
        Lifecycle::Stop => "on_stop",
        Lifecycle::Resume => "on_resume",
        Lifecycle::Degrade => "on_degrade",
        Lifecycle::Fault => "on_fault",
        Lifecycle::Reset => "on_reset",
        Lifecycle::Dispose => "on_dispose",
    }
}

/// Returns a lifecycle hook that runs `call` after `result`, the outcome of the native part of
/// the hook, succeeds.
///
/// `call` is `None` for a component with no Python instance.
pub fn lifecycle_hook(result: anyhow::Result<()>, call: Option<HookCall>) -> DetachedHook {
    Box::new(move || {
        result?;
        call.map_or(Ok(()), call_hook)
    })
}

/// Returns the error for a direct call that would run the Python hook `hook` while access to its
/// component is held.
///
/// The runtime runs the hooks of a Python component after it releases its access to the
/// component. A direct call to a trait method of the component holds that access for the whole
/// call, so the method rejects the call.
///
/// The error takes the place of the hook, so a rejected call has the effects of a call whose
/// hook fails: a lifecycle method has applied its first transition when it returns.
#[must_use]
pub fn direct_call_error(hook: &str) -> anyhow::Error {
    anyhow::anyhow!(
        "Cannot run the Python hook `{hook}` from a direct call on its component, which holds \
         access to the component; use the trader, the controller, or the component registry"
    )
}

/// Overrides the named lifecycle hooks of a Python component to reject a direct call.
///
/// `DataActor::detached_hook` supplies these hooks to the runtime. Only a direct call to a
/// lifecycle method of the component reaches the overrides, which return `direct_call_error`.
#[doc(hidden)]
#[macro_export]
macro_rules! reject_direct_hooks {
    ($($hook:ident),+ $(,)?) => {
        $(
            fn $hook(&mut self) -> anyhow::Result<()> {
                Err($crate::python::entry::direct_call_error(stringify!($hook)))
            }
        )+
    };
}

/// Calls a hook that takes no argument.
///
/// # Errors
///
/// Returns an error if the Python instance has been collected or the hook raises.
pub fn call_hook(call: HookCall) -> anyhow::Result<()> {
    try_invoke(call, |py, instance, name| {
        instance.call_method0(py, name)?;
        Ok(())
    })
}

/// Saves the state of the component as a Python dictionary of bytes.
///
/// # Errors
///
/// Returns an error if the component cannot be accessed or its `on_save` hook fails.
pub fn save_state_pydict<T>(entry: &ActorEntry<T>, py: Python<'_>) -> PyResult<Py<PyDict>>
where
    T: Actor + DataActor,
{
    let state = T::save_state(entry).map_err(to_pyruntime_err)?;
    state_to_pydict(py, &state)
}

/// Loads the state of the component from a Python dictionary of bytes.
///
/// # Errors
///
/// Returns an error if `state` is not a dictionary of bytes keyed by string, the component
/// cannot be accessed, or its `on_load` hook fails.
pub fn load_state_pydict<T>(entry: &ActorEntry<T>, state: &Bound<'_, PyDict>) -> PyResult<()>
where
    T: Actor + DataActor,
{
    let state = pydict_to_state(state)?;
    T::load_state(entry, state).map_err(to_pyruntime_err)
}

/// Calls the `on_save` hook of the component and returns the state it saves.
///
/// Prepares the call under shared access, because a save only reads the component, and runs it
/// after releasing that access. A component with no Python instance saves no state.
///
/// # Errors
///
/// Returns an error if the component cannot be accessed, the Python instance has been
/// collected, the hook raises, or the hook returns anything other than a dictionary of bytes
/// keyed by string.
pub fn save_state<T>(entry: &ActorEntry<T>) -> anyhow::Result<IndexMap<String, Vec<u8>>>
where
    T: Actor + HookOwner,
{
    let Some(call) = entry.read(|component| component.hook("on_save"))? else {
        return Ok(IndexMap::new());
    };

    try_invoke(call, |py, instance, name| {
        let state = instance.call_method0(py, name)?;
        let state = state.cast_bound::<PyDict>(py)?;
        pydict_to_state(state)
    })
}

/// Calls the `on_load` hook of the component with `state`.
///
/// Prepares the call under exclusive access and runs it after releasing that access. A
/// component with no Python instance calls no hook.
///
/// # Errors
///
/// Returns an error if the component cannot be accessed, the Python instance has been
/// collected, or the hook raises.
pub fn load_state<T>(entry: &ActorEntry<T>, state: &IndexMap<String, Vec<u8>>) -> anyhow::Result<()>
where
    T: Actor + HookOwner,
{
    let Some(call) = entry.step(|component| component.hook("on_load"))? else {
        return Ok(());
    };

    try_invoke(call, |py, instance, name| {
        let state = state_to_pydict(py, state)?;
        instance.call_method1(py, name, (state,))?;
        Ok(())
    })
}

/// Calls the hooks for the orders of a submitted list: `on_order_list` when `has_list_hook`,
/// otherwise `on_order` for each order.
///
/// # Errors
///
/// Returns an error if a hook call fails. The first failure ends the calls.
pub fn call_order_list_hooks(
    order_call: &HookCall,
    list_call: HookCall,
    order_list: OrderList,
    orders: Vec<OrderAny>,
    has_list_hook: bool,
) -> anyhow::Result<()> {
    if has_list_hook {
        return call_on_order_list(list_call, order_list, orders);
    }

    for order in orders {
        call_on_order(order_call.clone(), order)?;
    }

    Ok(())
}

/// Calls the `on_order` hook of an execution algorithm with `order`.
///
/// # Errors
///
/// Returns an error if the Python instance has been collected, `order` cannot be converted, or
/// the hook raises.
pub fn call_on_order(call: HookCall, order: OrderAny) -> anyhow::Result<()> {
    try_invoke(call, |py, instance, name| {
        let order = order_any_to_pyobject(py, order)?;
        instance.call_method1(py, name, (order,))?;
        Ok(())
    })
}

/// Calls the `on_order_list` hook of an execution algorithm with `order_list` and its `orders`.
///
/// # Errors
///
/// Returns an error if the Python instance has been collected, an argument cannot be converted,
/// or the hook raises.
pub fn call_on_order_list(
    call: HookCall,
    order_list: OrderList,
    orders: Vec<OrderAny>,
) -> anyhow::Result<()> {
    try_invoke(call, |py, instance, name| {
        let order_list = order_list.into_py_any(py)?;
        let orders: Vec<_> = orders
            .into_iter()
            .map(|order| order_any_to_pyobject(py, order))
            .collect::<PyResult<Vec<_>>>()?;
        let orders = PyList::new(py, orders)?;
        instance.call_method1(py, name, (order_list, orders))?;
        Ok(())
    })
}

// Returns the value of `invoke`, or the error for a failed call to the hook of `call`
pub(crate) fn try_invoke<R>(
    call: HookCall,
    invoke: impl FnOnce(Python<'_>, &Py<PyAny>, &'static str) -> PyResult<R>,
) -> anyhow::Result<R> {
    let name = call.name();
    call.invoke(
        |py, instance, name| invoke(py, instance, name).map(Ok),
        |e| Err(failure(name, &e)),
    )
}

/// Returns the error for a failed call to the Python hook `name`.
#[must_use]
pub fn failure(name: &str, e: &PyErr) -> anyhow::Error {
    anyhow::anyhow!("Python {name} failed:\n{}", format_exception(e))
}

/// Converts saved component state to a Python dictionary of bytes.
///
/// # Errors
///
/// Returns an error if an item cannot be set.
pub fn state_to_pydict(py: Python<'_>, state: &IndexMap<String, Vec<u8>>) -> PyResult<Py<PyDict>> {
    let py_state = PyDict::new(py);
    for (key, value) in state {
        py_state.set_item(key, PyBytes::new(py, value))?;
    }

    Ok(py_state.unbind())
}

/// Converts a Python dictionary of bytes to component state.
///
/// # Errors
///
/// Returns an error if a key is not a string or a value is not bytes.
pub fn pydict_to_state(state: &Bound<'_, PyDict>) -> PyResult<IndexMap<String, Vec<u8>>> {
    let mut rust_state = IndexMap::with_capacity(state.len());
    for (key, value) in state.iter() {
        rust_state.insert(key.extract()?, value.extract()?);
    }

    Ok(rust_state)
}
