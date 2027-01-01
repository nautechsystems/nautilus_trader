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

//! Component system for managing stateful system entities.
//!
//! This module provides the component framework for managing the lifecycle and state
//! of system entities. Components have defined states (pre-initialized, ready, running,
//! stopped, etc.) and provide a consistent interface for state management and transitions.

#![allow(unsafe_code)]

use std::{
    any::Any,
    cell::{Cell, RefCell, UnsafeCell},
    collections::VecDeque,
    fmt::Debug,
    rc::Rc,
};

use ahash::{AHashMap, AHashSet};
use nautilus_model::identifiers::{ComponentId, TraderId};
use smallvec::SmallVec;
use thiserror::Error;
use ustr::Ustr;

use crate::{
    actor::{
        Actor,
        access::{AllocationGuard, is_component_busy_sync},
        callbacks_queued,
        registry::with_actor_registry,
    },
    cache::Cache,
    clock::Clock,
    enums::{ComponentState, ComponentTrigger},
    messages::{data::DataResponseEnvelope, system::ComponentStateChanged},
    msgbus::{self, MessagingSwitchboard},
};

/// Failure to acquire access to component state.
///
/// A conflict identifies the requested access, not the holder or its call stack.
/// Callback reentry can cause a conflict, but is not the only possible cause.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Error)]
pub enum ComponentAccessError {
    /// Registration has not supplied the requested resource.
    #[error("Cannot access {resource} during {operation}: the actor is not registered")]
    NotRegistered {
        /// The resource being accessed.
        resource: &'static str,
        /// The attempted operation.
        operation: &'static str,
    },
    /// Shared access conflicts with an existing exclusive borrow.
    #[error(
        "Cannot read {resource} during {operation}: it is already mutably borrowed. Release the existing borrow before accessing it again; callback reentry can cause this conflict"
    )]
    ReadConflict {
        /// The resource being accessed.
        resource: &'static str,
        /// The attempted operation.
        operation: &'static str,
    },
    /// Exclusive access conflicts with an existing shared or exclusive borrow.
    #[error(
        "Cannot modify {resource} during {operation}: it is already borrowed. Release existing borrows before accessing it mutably; callback reentry can cause this conflict"
    )]
    WriteConflict {
        /// The resource being accessed.
        resource: &'static str,
        /// The attempted operation.
        operation: &'static str,
    },
}

/// Components have state and lifecycle management capabilities.
pub trait Component {
    /// Returns the unique identifier for this component.
    fn component_id(&self) -> ComponentId;

    /// Returns the current state of the component.
    fn state(&self) -> ComponentState;

    /// Transition the component with the state trigger.
    ///
    /// # Errors
    ///
    /// Returns an error if the `trigger` is an invalid transition from the current state.
    fn transition_state(&mut self, trigger: ComponentTrigger) -> anyhow::Result<()>;

    /// Returns whether the component is ready.
    fn is_ready(&self) -> bool {
        self.state() == ComponentState::Ready
    }

    /// Returns whether the component is *not* running.
    fn not_running(&self) -> bool {
        !self.is_running()
    }

    /// Returns whether the component is running.
    fn is_running(&self) -> bool {
        self.state() == ComponentState::Running
    }

    /// Returns whether the component is stopped.
    fn is_stopped(&self) -> bool {
        self.state() == ComponentState::Stopped
    }

    /// Returns whether the component has been degraded.
    fn is_degraded(&self) -> bool {
        self.state() == ComponentState::Degraded
    }

    /// Returns whether the component has been faulted.
    fn is_faulted(&self) -> bool {
        self.state() == ComponentState::Faulted
    }

    /// Returns whether the component has been disposed.
    fn is_disposed(&self) -> bool {
        self.state() == ComponentState::Disposed
    }

    /// Registers the component with a system.
    ///
    /// # Errors
    ///
    /// Returns an error if the component fails to register.
    fn register(
        &mut self,
        trader_id: TraderId,
        clock: Rc<RefCell<dyn Clock>>,
        cache: Rc<RefCell<Cache>>,
    ) -> anyhow::Result<()>;

    /// Initializes the component.
    ///
    /// # Errors
    ///
    /// Returns an error if the initialization state transition fails.
    fn initialize(&mut self) -> anyhow::Result<()> {
        self.transition_state(ComponentTrigger::Initialize)
    }

    /// Starts the component.
    ///
    /// # Errors
    ///
    /// Returns an error if the component fails to start.
    fn start(&mut self) -> anyhow::Result<()> {
        Lifecycle::Start.run(self)
    }

    /// Stops the component.
    ///
    /// # Errors
    ///
    /// Returns an error if the component fails to stop.
    fn stop(&mut self) -> anyhow::Result<()> {
        Lifecycle::Stop.run(self)
    }

    /// Resumes the component.
    ///
    /// # Errors
    ///
    /// Returns an error if the component fails to resume.
    fn resume(&mut self) -> anyhow::Result<()> {
        Lifecycle::Resume.run(self)
    }

    /// Degrades the component.
    ///
    /// # Errors
    ///
    /// Returns an error if the component fails to degrade.
    fn degrade(&mut self) -> anyhow::Result<()> {
        Lifecycle::Degrade.run(self)
    }

    /// Faults the component.
    ///
    /// # Errors
    ///
    /// Returns an error if the component fails to fault.
    ///
    /// # Notes
    ///
    /// Subscriptions are released whether or not `on_fault` succeeds. This applies to faults
    /// initiated through this method; a failed `on_dispose` reaches `Faulted` without invoking
    /// `on_fault` and retains subscriptions until a later retirement.
    fn fault(&mut self) -> anyhow::Result<()> {
        Lifecycle::Fault.run(self)
    }

    /// Resets the component to its initial state.
    ///
    /// # Errors
    ///
    /// Returns an error if the component fails to reset.
    ///
    /// # Notes
    ///
    /// A successful reset releases retained subscriptions so the component can acquire fresh
    /// subscriptions when it next starts. A failing `on_reset` retains subscriptions and leaves
    /// the component in `Resetting`.
    fn reset(&mut self) -> anyhow::Result<()> {
        Lifecycle::Reset.run(self)
    }

    /// Disposes of the component, releasing any resources.
    ///
    /// # Errors
    ///
    /// Returns an error if the component fails to dispose.
    ///
    /// # Notes
    ///
    /// A failing `on_dispose` moves the component to `Faulted` and returns the error without
    /// releasing subscriptions. The trader keeps its registry entries, clock, bookkeeping, and
    /// retained Python wrapper, if any, so the failed retirement leaves the component reachable
    /// and can be retried without a partially dismantled registration.
    ///
    /// `on_fault` does not run, since invoking a second user hook immediately after `on_dispose`
    /// failed can fail again.
    fn dispose(&mut self) -> anyhow::Result<()> {
        Lifecycle::Dispose.run(self)
    }

    /// Begins `operation` and returns its author hook, for a component whose hooks must run
    /// while no access to it is held.
    ///
    /// Returns `None`, without beginning the operation, when the lifecycle methods run their
    /// hooks under access. This is the default. [`run_lifecycle`] calls a returned hook after it
    /// releases its reference to the component, then completes the operation with the result.
    #[doc(hidden)]
    fn detach(&mut self, _operation: Lifecycle) -> Option<anyhow::Result<DetachedHook>> {
        None
    }

    /// Releases the message bus registrations this component installed.
    ///
    /// Runs after successful `on_reset` and `on_dispose` hooks, after `on_fault` returns, and during
    /// explicit retirement cleanup. An override must handle every route and be idempotent so a
    /// failed disposal can release its subscriptions during a later retirement.
    fn release_subscriptions(&mut self) {}

    /// Releases the registrations as [`release_subscriptions`](Self::release_subscriptions)
    /// does, and returns the values whose destruction can run author code.
    ///
    /// [`release_component_subscriptions`] destroys the returned values after it ends its access
    /// to the component. [`run_lifecycle`] does the same for a component that detaches its hooks
    /// ([`detach`](Self::detach)); for any other component it destroys them inside the step. The
    /// default retires nothing.
    #[doc(hidden)]
    fn retire_subscriptions(&mut self) -> Retired {
        self.release_subscriptions();
        None
    }

    /// Actions to be performed on start.
    ///
    /// # Errors
    ///
    /// Returns an error if starting the actor fails.
    fn on_start(&mut self) -> anyhow::Result<()> {
        log::warn!(
            "The `on_start` handler was called when not overridden, \
            it's expected that any actions required when stopping the component \
            occur here, such as unsubscribing from data",
        );
        Ok(())
    }

    /// Actions to be performed on stop.
    ///
    /// # Errors
    ///
    /// Returns an error if stopping the actor fails.
    fn on_stop(&mut self) -> anyhow::Result<()> {
        log::warn!(
            "The `on_stop` handler was called when not overridden, \
            it's expected that any actions required when stopping the component \
            occur here, such as unsubscribing from data",
        );
        Ok(())
    }

    /// Actions to be performed on resume.
    ///
    /// # Errors
    ///
    /// Returns an error if resuming the actor fails.
    fn on_resume(&mut self) -> anyhow::Result<()> {
        log::warn!(
            "The `on_resume` handler was called when not overridden, \
            it's expected that any actions required when resuming the component \
            following a stop occur here"
        );
        Ok(())
    }

    /// Actions to be performed on reset.
    ///
    /// # Errors
    ///
    /// Returns an error if resetting the actor fails.
    fn on_reset(&mut self) -> anyhow::Result<()> {
        log::warn!(
            "The `on_reset` handler was called when not overridden, \
            it's expected that any actions required when resetting the component \
            occur here, such as resetting indicators and other state"
        );
        Ok(())
    }

    /// Actions to be performed on dispose.
    ///
    /// # Errors
    ///
    /// Returns an error if disposing the actor fails.
    fn on_dispose(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed on degrade.
    ///
    /// # Errors
    ///
    /// Returns an error if degrading the actor fails.
    fn on_degrade(&mut self) -> anyhow::Result<()> {
        Ok(())
    }

    /// Actions to be performed on fault.
    ///
    /// # Errors
    ///
    /// Returns an error if faulting the actor fails.
    fn on_fault(&mut self) -> anyhow::Result<()> {
        Ok(())
    }
}

/// The author hook of a lifecycle operation, prepared to run while no access to its component is
/// held.
#[doc(hidden)]
pub type DetachedHook = Box<dyn FnOnce() -> anyhow::Result<()>>;

/// Values that a component removes while it releases its subscriptions, held for destruction
/// after access to the component ends.
#[doc(hidden)]
pub type Retired = Option<Box<dyn Any>>;

/// A lifecycle operation of a [`Component`], which runs in three steps.
///
/// The operation applies the transition that starts it, calls the author hook, then applies the
/// outcome of the hook. A component whose hooks run Python releases its access between the
/// steps; see [`Component::detach`].
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Lifecycle {
    Start,
    Stop,
    Resume,
    Degrade,
    Fault,
    Reset,
    Dispose,
}

impl Lifecycle {
    // Applies the transition that starts the operation
    pub(crate) fn begin<C: Component + ?Sized>(self, component: &mut C) -> anyhow::Result<()> {
        let trigger = match self {
            Self::Start => ComponentTrigger::Start,
            Self::Stop => ComponentTrigger::Stop,
            Self::Resume => ComponentTrigger::Resume,
            Self::Degrade => ComponentTrigger::Degrade,
            Self::Fault => ComponentTrigger::Fault,
            Self::Reset => ComponentTrigger::Reset,
            Self::Dispose => ComponentTrigger::Dispose,
        };

        component.transition_state(trigger)
    }

    // Calls the author hook of the operation
    pub(crate) fn hook<C: Component + ?Sized>(self, component: &mut C) -> anyhow::Result<()> {
        match self {
            Self::Start => component.on_start(),
            Self::Stop => component.on_stop(),
            Self::Resume => component.on_resume(),
            Self::Degrade => component.on_degrade(),
            Self::Fault => component.on_fault(),
            Self::Reset => component.on_reset(),
            Self::Dispose => component.on_dispose(),
        }
    }

    // Completes the operation after its hook returned `result`, and returns the hook error.
    // The caller destroys `retired` after it ends its access to the component.
    pub(crate) fn complete<C: Component + ?Sized>(
        self,
        component: &mut C,
        result: anyhow::Result<()>,
        retired: &mut Retired,
    ) -> anyhow::Result<()> {
        let trigger = match self {
            Self::Start => ComponentTrigger::StartCompleted,
            Self::Stop => ComponentTrigger::StopCompleted,
            Self::Resume => ComponentTrigger::ResumeCompleted,
            Self::Degrade => ComponentTrigger::DegradeCompleted,
            Self::Fault => {
                *retired = component.retire_subscriptions();
                ComponentTrigger::FaultCompleted
            }
            Self::Reset => {
                result?;
                *retired = component.retire_subscriptions();
                return component.transition_state(ComponentTrigger::ResetCompleted);
            }
            Self::Dispose => {
                if let Err(e) = result {
                    component.transition_state(ComponentTrigger::Fault)?; // -> Faulting
                    component.transition_state(ComponentTrigger::FaultCompleted)?; // -> Faulted

                    return Err(e);
                }

                *retired = component.retire_subscriptions();
                return component.transition_state(ComponentTrigger::DisposeCompleted);
            }
        };

        result?;
        component.transition_state(trigger)
    }

    fn run<C: Component + ?Sized>(self, component: &mut C) -> anyhow::Result<()> {
        let _active = ActiveComponentGuard::enter(std::ptr::from_ref(component).cast::<()>());
        self.begin(component)?;
        let result = self.hook(component);
        let mut retired = None;
        self.complete(component, result, &mut retired)
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Stop => "stop",
            Self::Resume => "resume",
            Self::Degrade => "degrade",
            Self::Fault => "fault",
            Self::Reset => "reset",
            Self::Dispose => "dispose",
        }
    }

    // Dispatches to the trait method, which a component can override
    fn call(self, component: &mut dyn Component) -> anyhow::Result<()> {
        match self {
            Self::Start => component.start(),
            Self::Stop => component.stop(),
            Self::Resume => component.resume(),
            Self::Degrade => component.degrade(),
            Self::Fault => component.fault(),
            Self::Reset => component.reset(),
            Self::Dispose => component.dispose(),
        }
    }
}

#[rustfmt::skip]
impl ComponentState {
    /// Transition the state machine with the component `trigger`.
    ///
    /// # Errors
    ///
    /// Returns an error if `trigger` is invalid for the current state.
    pub fn transition(&mut self, trigger: &ComponentTrigger) -> anyhow::Result<Self> {
        let new_state = match (&self, trigger) {
            (Self::PreInitialized, ComponentTrigger::Initialize) => Self::Ready,
            (Self::Ready, ComponentTrigger::Reset) => Self::Resetting,
            (Self::Ready, ComponentTrigger::Start) => Self::Starting,
            (Self::Ready, ComponentTrigger::Dispose) => Self::Disposing,
            (Self::Resetting, ComponentTrigger::ResetCompleted) => Self::Ready,
            (Self::Starting, ComponentTrigger::StartCompleted) => Self::Running,
            (Self::Starting, ComponentTrigger::Stop) => Self::Stopping,
            (Self::Starting, ComponentTrigger::Fault) => Self::Faulting,
            (Self::Running, ComponentTrigger::Stop) => Self::Stopping,
            (Self::Running, ComponentTrigger::Degrade) => Self::Degrading,
            (Self::Running, ComponentTrigger::Fault) => Self::Faulting,
            (Self::Resuming, ComponentTrigger::Stop) => Self::Stopping,
            (Self::Resuming, ComponentTrigger::ResumeCompleted) => Self::Running,
            (Self::Resuming, ComponentTrigger::Fault) => Self::Faulting,
            (Self::Stopping, ComponentTrigger::StopCompleted) => Self::Stopped,
            (Self::Stopping, ComponentTrigger::Dispose) => Self::Disposing,
            (Self::Stopping, ComponentTrigger::Fault) => Self::Faulting,
            (Self::Stopped, ComponentTrigger::Reset) => Self::Resetting,
            (Self::Stopped, ComponentTrigger::Resume) => Self::Resuming,
            (Self::Stopped, ComponentTrigger::Dispose) => Self::Disposing,
            (Self::Stopped, ComponentTrigger::Fault) => Self::Faulting,
            (Self::Degrading, ComponentTrigger::DegradeCompleted) => Self::Degraded,
            (Self::Degraded, ComponentTrigger::Resume) => Self::Resuming,
            (Self::Degraded, ComponentTrigger::Stop) => Self::Stopping,
            (Self::Degraded, ComponentTrigger::Fault) => Self::Faulting,
            (Self::Disposing, ComponentTrigger::DisposeCompleted) => Self::Disposed,
            (Self::Disposing, ComponentTrigger::Fault) => Self::Faulting,
            (Self::Faulting, ComponentTrigger::Dispose) => Self::Disposing,
            (Self::Faulting, ComponentTrigger::FaultCompleted) => Self::Faulted,
            _ => anyhow::bail!("Invalid state trigger {self} -> {trigger}"),
        };
        Ok(new_state)
    }
}

thread_local! {
    static COMPONENT_REGISTRY: ComponentRegistry = ComponentRegistry::new();
    static ACTIVE_COMPONENTS: RefCell<SmallVec<[*const (); 4]>> = RefCell::new(SmallVec::new());
    static COMPONENT_STATE_DISPATCH: RefCell<ComponentStateDispatch> =
        RefCell::new(ComponentStateDispatch::default());
    static LIFECYCLE_STEP_DEPTH: Cell<usize> = const { Cell::new(0) };
    static PENDING_SYNC_RESPONSES: RefCell<VecDeque<DataResponseEnvelope>> =
        const { RefCell::new(VecDeque::new()) };
}

#[derive(Default)]
struct ComponentStateDispatch {
    active: bool,
    pending: VecDeque<ComponentStateChanged>,
}

struct ComponentStateDispatchGuard;

impl Drop for ComponentStateDispatchGuard {
    fn drop(&mut self) {
        COMPONENT_STATE_DISPATCH.with(|dispatch| {
            let mut dispatch = dispatch.borrow_mut();
            dispatch.active = false;
            dispatch.pending.clear();
        });
    }
}

struct DrainStepGuard;

impl Drop for DrainStepGuard {
    fn drop(&mut self) {
        let _ = LIFECYCLE_STEP_DEPTH.try_with(|depth| depth.set(depth.get().saturating_sub(1)));

        if std::thread::panicking() {
            let _ = PENDING_SYNC_RESPONSES.try_with(|pending| pending.borrow_mut().clear());
        }
    }
}

pub(crate) struct LifecycleStepGuard;

impl LifecycleStepGuard {
    pub(crate) fn enter() -> Self {
        LIFECYCLE_STEP_DEPTH.with(|depth| depth.set(depth.get() + 1));
        Self
    }
}

impl Drop for LifecycleStepGuard {
    fn drop(&mut self) {
        let exited = LIFECYCLE_STEP_DEPTH
            .try_with(|depth| {
                let remaining = depth.get().saturating_sub(1);
                depth.set(remaining);
                remaining == 0
            })
            .unwrap_or(false);

        if !exited {
            return;
        }

        if std::thread::panicking() {
            let _ = PENDING_SYNC_RESPONSES.try_with(|pending| pending.borrow_mut().clear());
            return;
        }

        while let Some(envelope) = PENDING_SYNC_RESPONSES
            .try_with(|pending| pending.borrow_mut().pop_front())
            .ok()
            .flatten()
        {
            LIFECYCLE_STEP_DEPTH.with(|depth| depth.set(depth.get() + 1));
            let _drain_step = DrainStepGuard;
            msgbus::send_response_envelope_direct(&envelope);
        }
    }
}

pub(crate) fn defer_sync_response_if_publishing(envelope: &DataResponseEnvelope) -> bool {
    if callbacks_queued() || !is_publishing_component_state() {
        return false;
    }

    LIFECYCLE_STEP_DEPTH.with(|depth| {
        if depth.get() == 0 {
            return false;
        }

        PENDING_SYNC_RESPONSES.with(|pending| pending.borrow_mut().push_back(envelope.clone()));
        true
    })
}

#[derive(Debug)]
pub(crate) struct ActiveComponentGuard {
    address: *const (),
}

impl ActiveComponentGuard {
    pub(crate) fn enter(address: *const ()) -> Self {
        ACTIVE_COMPONENTS.with(|active| active.borrow_mut().push(address));
        Self { address }
    }
}

impl Drop for ActiveComponentGuard {
    fn drop(&mut self) {
        let _ = ACTIVE_COMPONENTS.try_with(|active| {
            let mut active = active.borrow_mut();
            if let Some(pos) = active.iter().rposition(|addr| *addr == self.address) {
                active.remove(pos);
            }
        });
    }
}

pub(crate) fn is_active_component(address: *const ()) -> bool {
    ACTIVE_COMPONENTS.with(|active| active.borrow().contains(&address))
}

pub(crate) fn is_publishing_component_state() -> bool {
    COMPONENT_STATE_DISPATCH.with(|dispatch| dispatch.borrow().active)
}

// Strips module paths and generic arguments from the type name
pub(crate) fn short_type_name<T: ?Sized>() -> Ustr {
    let full = std::any::type_name::<T>();
    let base = full.split('<').next().unwrap_or(full);
    let short = base.rsplit("::").next().unwrap_or(base);
    Ustr::from(short)
}

/// Ensures that any message bus registered on the current thread can accept a component state
/// publication.
///
/// Succeeds when no message bus is registered on the current thread.
///
/// # Errors
///
/// Returns an error if the registered message bus is already borrowed.
pub fn ensure_component_state_bus_available() -> anyhow::Result<()> {
    if let Some(bus_rc) = msgbus::try_get_message_bus()
        && bus_rc.try_borrow_mut().is_err()
    {
        anyhow::bail!("MessageBus is already borrowed");
    }

    Ok(())
}

/// Publishes a [`ComponentStateChanged`] event on the current thread's message bus.
///
/// Nested synchronous publications are queued FIFO and drained after the active publication
/// finishes so all subscribers observe transitions in order. Does nothing when no message bus
/// is registered on the current thread or when the bus is already borrowed.
pub fn publish_component_state_changed(event: &ComponentStateChanged) {
    let queued = COMPONENT_STATE_DISPATCH.with(|dispatch| {
        let mut dispatch = dispatch.borrow_mut();
        if dispatch.active {
            dispatch.pending.push_back(event.clone());
            true
        } else {
            dispatch.active = true;
            false
        }
    });

    if queued {
        return;
    }

    let _guard = ComponentStateDispatchGuard;
    publish_component_state_changed_now(event);

    while let Some(next) =
        COMPONENT_STATE_DISPATCH.with(|dispatch| dispatch.borrow_mut().pending.pop_front())
    {
        publish_component_state_changed_now(&next);
    }
}

fn publish_component_state_changed_now(event: &ComponentStateChanged) {
    let topic = MessagingSwitchboard::component_state_changed_topic(ComponentId::from(
        event.component_id.as_str(),
    ));
    let _ = msgbus::try_publish_any(topic, event.as_any());
}

/// Registry for storing components with runtime borrow tracking.
///
/// The registry tracks which components are currently mutably borrowed to prevent
/// multiple simultaneous mutable borrows (which would be undefined behavior).
pub struct ComponentRegistry {
    components: RefCell<AHashMap<Ustr, Rc<UnsafeCell<dyn Component>>>>,
    borrows: RefCell<AHashSet<Ustr>>,
}

impl Debug for ComponentRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let components_ref = self.components.borrow();
        let keys: Vec<&Ustr> = components_ref.keys().collect();
        f.debug_struct(stringify!(ComponentRegistry))
            .field("components", &keys)
            .field("active_borrows", &self.borrows.borrow().len())
            .finish()
    }
}

impl Default for ComponentRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ComponentRegistry {
    pub fn new() -> Self {
        Self {
            components: RefCell::new(AHashMap::new()),
            borrows: RefCell::new(AHashSet::new()),
        }
    }

    pub fn insert(&self, id: Ustr, component: Rc<UnsafeCell<dyn Component>>) {
        self.components.borrow_mut().insert(id, component);
    }

    pub fn get(&self, id: &Ustr) -> Option<Rc<UnsafeCell<dyn Component>>> {
        self.components.borrow().get(id).cloned()
    }

    /// Removes the component with `id`, returning it when it was registered.
    pub fn remove(&self, id: &Ustr) -> Option<Rc<UnsafeCell<dyn Component>>> {
        self.components.borrow_mut().remove(id)
    }

    /// Checks if a component is currently borrowed.
    pub fn is_borrowed(&self, id: &Ustr) -> bool {
        self.borrows.borrow().contains(id)
    }

    /// Marks a component as borrowed. Returns false if already borrowed.
    fn try_borrow(&self, id: Ustr) -> bool {
        self.borrows.borrow_mut().insert(id)
    }

    /// Releases a borrow on a component.
    fn release_borrow(&self, id: &Ustr) {
        self.borrows.borrow_mut().remove(id);
    }
}

/// Guard that releases a component borrow when dropped.
///
/// This ensures borrows are released even if the code panics during
/// a lifecycle method call.
struct BorrowGuard {
    id: Ustr,
}

impl Drop for BorrowGuard {
    fn drop(&mut self) {
        with_component_registry(|registry| registry.release_borrow(&self.id));
    }
}

pub fn with_component_registry<R>(f: impl FnOnce(&ComponentRegistry) -> R) -> R {
    COMPONENT_REGISTRY.with(f)
}

/// Runs `f` with the component ID marked as borrowed on the current thread.
///
/// The callback receives `true` if this call acquired the borrow. If an outer call
/// already holds it, the callback receives `false` and the outer borrow stays in place.
#[doc(hidden)]
pub fn with_component_borrow<R>(id: Ustr, f: impl FnOnce(bool) -> R) -> R {
    let guard =
        with_component_registry(|registry| registry.try_borrow(id)).then(|| BorrowGuard { id });
    f(guard.is_some())
}

/// Registers a component.
pub fn register_component<T>(component: T) -> Rc<UnsafeCell<T>>
where
    T: Component + 'static,
{
    let component_id = component.component_id().inner();
    let component_ref = Rc::new(UnsafeCell::new(component));

    // Register in component registry
    let component_trait_ref: Rc<UnsafeCell<dyn Component>> = component_ref.clone();
    with_component_registry(|registry| registry.insert(component_id, component_trait_ref));

    component_ref
}

/// Registers a component that also implements Actor.
pub fn register_component_actor<T>(component: T) -> Rc<UnsafeCell<T>>
where
    T: Component + Actor + 'static,
{
    let component_id = component.component_id().inner();
    let actor_id = component.id();
    let component_ref = Rc::new(UnsafeCell::new(component));

    // Register in component registry
    let component_trait_ref: Rc<UnsafeCell<dyn Component>> = component_ref.clone();
    with_component_registry(|registry| registry.insert(component_id, component_trait_ref));

    // Register in actor registry
    let actor_trait_ref: Rc<UnsafeCell<dyn Actor>> = component_ref.clone();
    with_actor_registry(|registry| registry.insert(actor_id, actor_trait_ref));

    component_ref
}

/// Safely calls `start()` on a component in the global registry.
///
/// # Errors
///
/// Returns an error if:
/// - The component is not found.
/// - The component is already borrowed.
/// - `start()` fails.
pub fn start_component(id: &Ustr) -> anyhow::Result<()> {
    run_registered_lifecycle(id, Lifecycle::Start)
}

/// Returns the state of a component in the global registry.
///
/// # Errors
///
/// Returns an error if:
/// - The component is not found.
/// - The component is already borrowed.
pub fn component_state(id: &Ustr) -> anyhow::Result<ComponentState> {
    with_registered_component(id, |component| {
        // SAFETY: Borrow tracking ensures there is no concurrent mutable lifecycle access.
        let state = unsafe { read(component, |component| component.state()) }.ok_or(
            ComponentAccessError::ReadConflict {
                resource: "component",
                operation: "component_state",
            },
        )?;

        Ok(state)
    })
}

/// Safely calls `stop()` on a component in the global registry.
///
/// # Errors
///
/// Returns an error if:
/// - The component is not found.
/// - The component is already borrowed.
/// - `stop()` fails.
pub fn stop_component(id: &Ustr) -> anyhow::Result<()> {
    run_registered_lifecycle(id, Lifecycle::Stop)
}

/// Safely calls `reset()` on a component in the global registry.
///
/// # Errors
///
/// Returns an error if:
/// - The component is not found.
/// - The component is already borrowed.
/// - `reset()` fails.
pub fn reset_component(id: &Ustr) -> anyhow::Result<()> {
    run_registered_lifecycle(id, Lifecycle::Reset)
}

/// Safely calls `dispose()` on a component in the global registry.
///
/// # Errors
///
/// Returns an error if:
/// - The component is not found.
/// - The component is already borrowed.
/// - `dispose()` fails.
pub fn dispose_component(id: &Ustr) -> anyhow::Result<()> {
    run_registered_lifecycle(id, Lifecycle::Dispose)
}

fn run_registered_lifecycle(id: &Ustr, operation: Lifecycle) -> anyhow::Result<()> {
    with_registered_component(id, |component| {
        // SAFETY: Borrow tracking ensures exclusive access
        unsafe { run_lifecycle(component, operation) }
    })
}

fn with_registered_component<R>(
    id: &Ustr,
    f: impl FnOnce(&Rc<UnsafeCell<dyn Component>>) -> anyhow::Result<R>,
) -> anyhow::Result<R> {
    let _lifecycle_step = LifecycleStepGuard::enter();
    let component = get_component(id)
        .ok_or_else(|| anyhow::anyhow!("Component '{id}' not found in global registry"))?;
    with_component_borrow(*id, |acquired| {
        if !acquired {
            anyhow::bail!(
                "Component '{id}' is already mutably borrowed. \
                 This would create aliasing mutable references (undefined behavior)."
            );
        }

        f(&component)
    })
}

/// Runs `operation` on `component` in steps, holding no access to it while a detached hook runs.
///
/// A component that detaches its hooks ([`Component::detach`]) runs a step that applies the first
/// transition and prepares the hook, then the hook with no access held, then a step that
/// completes the operation. The values that the completing step retires are destroyed after its
/// access ends. For any other component, the whole operation is one step.
///
/// Under queued delivery each step holds checked access to the allocation, which excludes other
/// checked access. Under synchronous delivery it still rejects busy components (for example during
/// `ComponentStateChanged` callbacks) and tracks active-component reentry.
///
/// # Errors
///
/// Returns an error if a transition is invalid, the hook fails, or the component is busy.
///
/// # Safety
///
/// No reference to the component that a checked or synchronous reentry guard does not cover may
/// be live while a step runs.
#[doc(hidden)]
#[allow(unsafe_code)]
pub unsafe fn run_lifecycle(
    component: &Rc<UnsafeCell<dyn Component>>,
    operation: Lifecycle,
) -> anyhow::Result<()> {
    let busy = ComponentAccessError::WriteConflict {
        resource: "component",
        operation: operation.name(),
    };

    // SAFETY: The caller excludes overlapping access, and this access ends with the step
    let detached =
        unsafe { step(component, |component| component.detach(operation)) }.ok_or(busy)?;

    let Some(hook) = detached else {
        // SAFETY: The caller excludes overlapping access for the whole operation
        return unsafe { step(component, |component| operation.call(component)) }.ok_or(busy)?;
    };

    let result = hook?();
    let mut retired = None;

    // SAFETY: The caller excludes overlapping access, and the hook has returned
    unsafe {
        step(component, |component| {
            operation.complete(component, result, &mut retired)
        })
    }
    .ok_or(busy)?
}

/// Releases subscriptions for a component in the global registry.
///
/// This is used when retiring a component whose earlier `on_dispose` failed after the framework
/// left its registration intact.
///
/// # Errors
///
/// Returns an error if:
/// - The component is not found.
/// - The component is already borrowed.
pub fn release_component_subscriptions(id: &Ustr) -> anyhow::Result<()> {
    with_registered_component(id, |component| {
        // SAFETY: Borrow tracking ensures exclusive access. The retired values are destroyed after
        // the access of the step ends.
        unsafe { step(component, |component| component.retire_subscriptions()) }.ok_or(
            ComponentAccessError::WriteConflict {
                resource: "component",
                operation: "release_subscriptions",
            },
        )?;

        Ok(())
    })
}

/// Returns a component from the global registry by ID.
pub fn get_component(id: &Ustr) -> Option<Rc<UnsafeCell<dyn Component>>> {
    with_component_registry(|registry| registry.get(id))
}

/// Removes the component with `id` from the global registry.
///
/// Only the exact ID is removed, so unrelated components sharing the thread-local registry
/// are untouched.
pub fn deregister_component(id: &Ustr) {
    with_component_registry(|registry| registry.remove(id));
}

// Runs `step` with access to `component`. Under queued delivery the access is checked and `None`
// reports a busy component. Under synchronous delivery it rejects busy components via
// `is_component_busy_sync` and tracks active reentry, while callers must still exclude other
// overlapping access that those guards do not cover.
unsafe fn step<R>(
    component: &Rc<UnsafeCell<dyn Component>>,
    step: impl FnOnce(&mut dyn Component) -> R,
) -> Option<R> {
    if callbacks_queued() {
        let mut guard = AllocationGuard::acquire(Rc::clone(component))?;
        return Some(step(&mut *guard));
    }

    let address = Rc::as_ptr(component).cast::<()>();
    if is_component_busy_sync(address) {
        return None;
    }

    let _lifecycle_step = LifecycleStepGuard::enter();

    let result = {
        let _active = ActiveComponentGuard::enter(address);
        // SAFETY: The caller excludes overlapping access to this allocation
        step(unsafe { &mut *component.get() })
    };

    Some(result)
}

// As `step`, with shared access for a step that only reads the component. Callers must exclude
// mutable access that a checked guard does not cover.
unsafe fn read<R>(
    component: &Rc<UnsafeCell<dyn Component>>,
    step: impl FnOnce(&dyn Component) -> R,
) -> Option<R> {
    if callbacks_queued() {
        let guard = AllocationGuard::acquire(Rc::clone(component))?;
        return Some(step(&*guard));
    }

    let address = Rc::as_ptr(component).cast::<()>();
    if is_component_busy_sync(address) {
        return None;
    }

    let _active = ActiveComponentGuard::enter(address);
    // SAFETY: The caller excludes mutable access to this allocation
    Some(step(unsafe { &*component.get() }))
}

#[cfg(test)]
/// Clears the component registry (for test isolation).
pub fn clear_component_registry() {
    with_component_registry(|registry| {
        registry.components.borrow_mut().clear();
        registry.borrows.borrow_mut().clear();
    });
}

#[cfg(test)]
mod tests {
    use std::{
        any::Any,
        sync::atomic::{AtomicBool, Ordering},
    };

    use nautilus_core::UUID4;
    use rstest::rstest;

    use super::*;
    use crate::{
        actor::QueuedCallbackScope,
        logging::{
            arm_shutdown_on_error, disarm_shutdown_on_error, init_logging, logger::LoggerConfig,
            take_shutdown_on_error_trigger, writer::FileWriterConfig,
        },
    };

    #[derive(Debug)]
    struct TestComponent {
        id: ComponentId,
        state: ComponentState,
        should_panic: &'static AtomicBool,
        hooks_fail: bool,
        releases: usize,
    }

    impl TestComponent {
        fn new(name: &str, should_panic: &'static AtomicBool) -> Self {
            Self {
                id: ComponentId::new(name),
                state: ComponentState::Ready,
                should_panic,
                hooks_fail: false,
                releases: 0,
            }
        }

        fn register_in_global_registry(self) -> Ustr {
            let id = self.id.inner();
            let component_ref: Rc<UnsafeCell<dyn Component>> = Rc::new(UnsafeCell::new(self));
            with_component_registry(|registry| registry.insert(id, component_ref));
            id
        }
    }

    impl Actor for TestComponent {
        fn id(&self) -> Ustr {
            self.id.inner()
        }

        fn handle(&mut self, _msg: &dyn Any) {}

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    impl Component for TestComponent {
        fn component_id(&self) -> ComponentId {
            self.id
        }

        fn state(&self) -> ComponentState {
            self.state
        }

        fn transition_state(&mut self, trigger: ComponentTrigger) -> anyhow::Result<()> {
            self.state = self.state.transition(&trigger)?;
            Ok(())
        }

        fn register(
            &mut self,
            _trader_id: TraderId,
            _clock: Rc<RefCell<dyn Clock>>,
            _cache: Rc<RefCell<Cache>>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        #[expect(clippy::panic_in_result_fn)] // Intentional panic for testing
        fn on_start(&mut self) -> anyhow::Result<()> {
            assert!(
                !self.should_panic.load(Ordering::SeqCst),
                "Intentional panic for testing"
            );

            if self.hooks_fail {
                anyhow::bail!("on_start failed");
            }

            Ok(())
        }

        fn on_stop(&mut self) -> anyhow::Result<()> {
            if self.hooks_fail {
                anyhow::bail!("on_stop failed");
            }

            Ok(())
        }

        fn on_resume(&mut self) -> anyhow::Result<()> {
            if self.hooks_fail {
                anyhow::bail!("on_resume failed");
            }

            Ok(())
        }

        fn on_reset(&mut self) -> anyhow::Result<()> {
            if self.hooks_fail {
                anyhow::bail!("on_reset failed");
            }

            Ok(())
        }

        fn on_dispose(&mut self) -> anyhow::Result<()> {
            if self.hooks_fail {
                anyhow::bail!("on_dispose failed");
            }

            Ok(())
        }

        fn on_fault(&mut self) -> anyhow::Result<()> {
            if self.hooks_fail {
                anyhow::bail!("on_fault failed");
            }

            Ok(())
        }

        fn on_degrade(&mut self) -> anyhow::Result<()> {
            if self.hooks_fail {
                anyhow::bail!("on_degrade failed");
            }

            Ok(())
        }

        fn release_subscriptions(&mut self) {
            self.releases += 1;
        }
    }

    static NO_PANIC: AtomicBool = AtomicBool::new(false);
    static DO_PANIC: AtomicBool = AtomicBool::new(true);

    #[rstest]
    fn test_component_borrow_tracking_prevents_double_borrow() {
        clear_component_registry();

        let id = Ustr::from("test-component-1");
        let component = TestComponent::new("test-component-1", &NO_PANIC);
        let component_id = component.id.inner();

        let component_ref = Rc::new(UnsafeCell::new(component));
        with_component_registry(|registry| registry.insert(component_id, component_ref));

        // First borrow via start_component should succeed
        start_component(&id).unwrap();
        assert_eq!(component_state(&id).unwrap(), ComponentState::Running);

        // Component should now be borrowable again (guard released)
        stop_component(&id).unwrap();
        assert_eq!(component_state(&id).unwrap(), ComponentState::Stopped);
    }

    #[rstest]
    fn test_component_borrow_released_after_lifecycle_call() {
        clear_component_registry();

        let id = Ustr::from("test-component-2");
        let component = TestComponent::new("test-component-2", &NO_PANIC);
        let component_id = component.id.inner();

        let component_ref = Rc::new(UnsafeCell::new(component));
        with_component_registry(|registry| registry.insert(component_id, component_ref));

        // Call start - borrow should be released after
        let _ = start_component(&id);

        // Verify not marked as borrowed
        assert!(!with_component_registry(
            |registry| registry.is_borrowed(&id)
        ));
    }

    #[rstest]
    fn test_component_borrow_released_on_panic() {
        clear_component_registry();

        let id = Ustr::from("test-component-panic");
        let component = TestComponent::new("test-component-panic", &DO_PANIC);
        let component_id = component.id.inner();

        let component_ref = Rc::new(UnsafeCell::new(component));
        with_component_registry(|registry| registry.insert(component_id, component_ref));

        // Call start which will panic - catch the panic
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = start_component(&id);
        }));

        assert!(result.is_err(), "Expected panic from on_start");

        // Borrow should still be released due to BorrowGuard drop
        assert!(
            !with_component_registry(|registry| registry.is_borrowed(&id)),
            "Borrow was not released after panic"
        );
    }

    #[rstest]
    #[case(ComponentState::PreInitialized, ComponentTrigger::Start)]
    #[case(ComponentState::Ready, ComponentTrigger::Resume)]
    #[case(ComponentState::Running, ComponentTrigger::Start)]
    #[case(ComponentState::Stopped, ComponentTrigger::Stop)]
    #[case(ComponentState::Disposed, ComponentTrigger::Dispose)]
    #[case(ComponentState::Faulted, ComponentTrigger::Fault)]
    fn test_transition_rejects_invalid_trigger(
        #[case] state: ComponentState,
        #[case] trigger: ComponentTrigger,
    ) {
        let mut current = state;

        let error = current.transition(&trigger).unwrap_err();

        assert_eq!(
            error.to_string(),
            format!("Invalid state trigger {state} -> {trigger}")
        );
        assert_eq!(current, state, "Rejected trigger must not mutate the state");
    }

    /// Covers every arm of the transition table, so deleting one is a failing test.
    #[rstest]
    #[case(
        ComponentState::PreInitialized,
        ComponentTrigger::Initialize,
        ComponentState::Ready
    )]
    #[case(
        ComponentState::Ready,
        ComponentTrigger::Reset,
        ComponentState::Resetting
    )]
    #[case(
        ComponentState::Ready,
        ComponentTrigger::Start,
        ComponentState::Starting
    )]
    #[case(
        ComponentState::Ready,
        ComponentTrigger::Dispose,
        ComponentState::Disposing
    )]
    #[case(
        ComponentState::Resetting,
        ComponentTrigger::ResetCompleted,
        ComponentState::Ready
    )]
    #[case(
        ComponentState::Starting,
        ComponentTrigger::StartCompleted,
        ComponentState::Running
    )]
    #[case(
        ComponentState::Starting,
        ComponentTrigger::Stop,
        ComponentState::Stopping
    )]
    #[case(
        ComponentState::Starting,
        ComponentTrigger::Fault,
        ComponentState::Faulting
    )]
    #[case(
        ComponentState::Running,
        ComponentTrigger::Stop,
        ComponentState::Stopping
    )]
    #[case(
        ComponentState::Running,
        ComponentTrigger::Degrade,
        ComponentState::Degrading
    )]
    #[case(
        ComponentState::Running,
        ComponentTrigger::Fault,
        ComponentState::Faulting
    )]
    #[case(
        ComponentState::Resuming,
        ComponentTrigger::Stop,
        ComponentState::Stopping
    )]
    #[case(
        ComponentState::Resuming,
        ComponentTrigger::ResumeCompleted,
        ComponentState::Running
    )]
    #[case(
        ComponentState::Resuming,
        ComponentTrigger::Fault,
        ComponentState::Faulting
    )]
    #[case(
        ComponentState::Stopping,
        ComponentTrigger::StopCompleted,
        ComponentState::Stopped
    )]
    #[case(
        ComponentState::Stopping,
        ComponentTrigger::Dispose,
        ComponentState::Disposing
    )]
    #[case(
        ComponentState::Stopping,
        ComponentTrigger::Fault,
        ComponentState::Faulting
    )]
    #[case(
        ComponentState::Stopped,
        ComponentTrigger::Reset,
        ComponentState::Resetting
    )]
    #[case(
        ComponentState::Stopped,
        ComponentTrigger::Resume,
        ComponentState::Resuming
    )]
    #[case(
        ComponentState::Stopped,
        ComponentTrigger::Dispose,
        ComponentState::Disposing
    )]
    #[case(
        ComponentState::Stopped,
        ComponentTrigger::Fault,
        ComponentState::Faulting
    )]
    #[case(
        ComponentState::Degrading,
        ComponentTrigger::DegradeCompleted,
        ComponentState::Degraded
    )]
    #[case(
        ComponentState::Degraded,
        ComponentTrigger::Resume,
        ComponentState::Resuming
    )]
    #[case(
        ComponentState::Degraded,
        ComponentTrigger::Stop,
        ComponentState::Stopping
    )]
    #[case(
        ComponentState::Degraded,
        ComponentTrigger::Fault,
        ComponentState::Faulting
    )]
    #[case(
        ComponentState::Disposing,
        ComponentTrigger::DisposeCompleted,
        ComponentState::Disposed
    )]
    #[case(
        ComponentState::Disposing,
        ComponentTrigger::Fault,
        ComponentState::Faulting
    )]
    #[case(
        ComponentState::Faulting,
        ComponentTrigger::Dispose,
        ComponentState::Disposing
    )]
    #[case(
        ComponentState::Faulting,
        ComponentTrigger::FaultCompleted,
        ComponentState::Faulted
    )]
    fn test_transition_accepts_valid_trigger(
        #[case] state: ComponentState,
        #[case] trigger: ComponentTrigger,
        #[case] expected: ComponentState,
    ) {
        let mut current = state;

        assert_eq!(current.transition(&trigger).unwrap(), expected);
    }

    #[rstest]
    fn test_state_predicates_match_the_current_state() {
        let mut component = TestComponent::new("predicates", &NO_PANIC);

        assert!(component.is_ready());
        assert!(component.not_running());

        component.start().unwrap();
        assert!(component.is_running());
        assert!(!component.not_running());
        assert!(!component.is_ready());

        component.stop().unwrap();
        assert!(component.is_stopped());
        assert!(!component.is_running());

        component.resume().unwrap();
        component.degrade().unwrap();
        assert!(component.is_degraded());
        assert!(!component.is_stopped());

        component.fault().unwrap();
        assert!(component.is_faulted());
        assert!(!component.is_degraded());
        assert!(!component.is_disposed());
    }

    #[rstest]
    fn test_is_disposed_only_after_disposal() {
        let mut component = TestComponent::new("disposable", &NO_PANIC);

        assert!(!component.is_disposed());

        component.dispose().unwrap();

        assert!(component.is_disposed());
        assert!(!component.is_ready());
        assert!(!component.is_faulted());
    }

    #[rstest]
    fn test_degrade_halts_transition_when_on_degrade_fails() {
        let mut component = TestComponent::new("failing-degrade", &NO_PANIC);
        component.start().unwrap();
        component.hooks_fail = true;

        let error = component.degrade().unwrap_err();

        assert_eq!(error.to_string(), "on_degrade failed");
        assert_eq!(component.state(), ComponentState::Degrading);
    }

    #[rstest]
    fn test_initialize_advances_from_pre_initialized() {
        let mut component = TestComponent::new("initializing", &NO_PANIC);
        component.state = ComponentState::PreInitialized;

        component.initialize().unwrap();

        assert_eq!(component.state(), ComponentState::Ready);
    }

    #[rstest]
    fn test_start_halts_transition_when_on_start_fails() {
        let mut component = TestComponent::new("failing-start", &NO_PANIC);
        component.hooks_fail = true;

        let error = component.start().unwrap_err();

        assert_eq!(error.to_string(), "on_start failed");
        assert_eq!(component.state(), ComponentState::Starting);
    }

    #[rstest]
    fn test_stop_halts_transition_when_on_stop_fails() {
        let mut component = TestComponent::new("failing-stop", &NO_PANIC);
        component.start().unwrap();
        component.hooks_fail = true;

        let error = component.stop().unwrap_err();

        assert_eq!(error.to_string(), "on_stop failed");
        assert_eq!(component.state(), ComponentState::Stopping);
    }

    #[rstest]
    fn test_resume_halts_transition_when_on_resume_fails() {
        let mut component = TestComponent::new("failing-resume", &NO_PANIC);
        component.start().unwrap();
        component.stop().unwrap();
        component.hooks_fail = true;

        let error = component.resume().unwrap_err();

        assert_eq!(error.to_string(), "on_resume failed");
        assert_eq!(component.state(), ComponentState::Resuming);
    }

    #[rstest]
    fn test_reset_retains_subscriptions_when_on_reset_fails() {
        let mut component = TestComponent::new("failing-reset", &NO_PANIC);
        component.hooks_fail = true;

        let error = component.reset().unwrap_err();

        assert_eq!(error.to_string(), "on_reset failed");
        assert_eq!(component.state(), ComponentState::Resetting);
        assert_eq!(component.releases, 0);
    }

    #[rstest]
    fn test_reset_releases_subscriptions_on_success() {
        let mut component = TestComponent::new("resetting", &NO_PANIC);

        component.reset().unwrap();

        assert_eq!(component.state(), ComponentState::Ready);
        assert_eq!(component.releases, 1);
    }

    #[rstest]
    fn test_dispose_faults_and_retains_subscriptions_when_on_dispose_fails() {
        let mut component = TestComponent::new("failing-dispose", &NO_PANIC);
        component.hooks_fail = true;

        let error = component.dispose().unwrap_err();

        assert_eq!(error.to_string(), "on_dispose failed");
        assert_eq!(component.state(), ComponentState::Faulted);
        assert_eq!(component.releases, 0);
    }

    #[rstest]
    fn test_dispose_releases_subscriptions_on_success() {
        let mut component = TestComponent::new("disposing", &NO_PANIC);

        component.dispose().unwrap();

        assert_eq!(component.state(), ComponentState::Disposed);
        assert_eq!(component.releases, 1);
    }

    #[rstest]
    fn test_fault_releases_subscriptions_even_when_on_fault_fails() {
        let mut component = TestComponent::new("failing-fault", &NO_PANIC);
        component.start().unwrap();
        component.hooks_fail = true;

        let error = component.fault().unwrap_err();

        assert_eq!(error.to_string(), "on_fault failed");
        assert_eq!(component.state(), ComponentState::Faulting);
        assert_eq!(component.releases, 1);
    }

    #[rstest]
    fn test_fault_releases_subscriptions_on_success() {
        let mut component = TestComponent::new("faulting", &NO_PANIC);
        component.start().unwrap();

        component.fault().unwrap();

        assert_eq!(component.state(), ComponentState::Faulted);
        assert_eq!(component.releases, 1);
    }

    #[rstest]
    fn test_registry_entry_points_reject_unknown_component() {
        clear_component_registry();

        let id = Ustr::from("absent-component");
        for (name, entry_point) in registry_entry_points() {
            let error = entry_point(&id).unwrap_err();
            assert_eq!(
                error.to_string(),
                "Component 'absent-component' not found in global registry",
                "unexpected error from {name}"
            );
        }

        let error = component_state(&id).unwrap_err();
        assert_eq!(
            error.to_string(),
            "Component 'absent-component' not found in global registry"
        );
    }

    #[rstest]
    fn test_registry_entry_points_reject_borrowed_component() {
        clear_component_registry();

        let id = TestComponent::new("borrowed-component", &NO_PANIC).register_in_global_registry();
        assert!(with_component_registry(|registry| registry.try_borrow(id)));

        for (name, entry_point) in registry_entry_points() {
            let error = entry_point(&id).unwrap_err();
            assert!(
                error
                    .to_string()
                    .starts_with("Component 'borrowed-component' is already mutably borrowed."),
                "unexpected error from {name}: {error}"
            );
        }

        let error = component_state(&id).unwrap_err();
        assert!(
            error
                .to_string()
                .starts_with("Component 'borrowed-component' is already mutably borrowed.")
        );

        // The rejected calls must leave the original borrow in place
        assert!(with_component_registry(|registry| registry.is_borrowed(&id)));
    }

    fn write_conflict(operation: &str) -> String {
        format!(
            "Cannot modify component during {operation}: it is already borrowed. Release \
             existing borrows before accessing it mutably; callback reentry can cause this conflict"
        )
    }

    #[rstest]
    #[case::queued(true)]
    #[case::synchronous(false)]
    fn test_registry_entry_points_reject_a_held_allocation_under_queued_delivery(
        #[case] queued: bool,
    ) {
        clear_component_registry();
        let id = TestComponent::new("held-component", &NO_PANIC).register_in_global_registry();
        let held = AllocationGuard::acquire(get_component(&id).unwrap()).unwrap();

        let queued_delivery = queued.then(QueuedCallbackScope::enter);
        let state = component_state(&id).map_err(|e| e.to_string());
        let results = registry_entry_points()
            .map(|(_, entry_point)| entry_point(&id).map_err(|e| e.to_string()));
        drop(queued_delivery);
        drop(held);

        let borrowed = with_component_registry(|registry| registry.is_borrowed(&id));
        let final_state = component_state(&id).unwrap();

        if queued {
            assert_eq!(
                state,
                Err(
                    "Cannot read component during component_state: it is already mutably \
                     borrowed. Release the existing borrow before accessing it again; callback \
                     reentry can cause this conflict"
                        .to_string()
                )
            );
            assert_eq!(
                results,
                ["start", "stop", "reset", "dispose", "release_subscriptions"]
                    .map(|operation| Err(write_conflict(operation)))
            );
            assert_eq!(final_state, ComponentState::Ready);
        } else {
            assert_eq!(state, Ok(ComponentState::Ready));
            assert_eq!(results, [Ok(()), Ok(()), Ok(()), Ok(()), Ok(())]);
            assert_eq!(final_state, ComponentState::Disposed);
        }

        assert!(!borrowed);
    }

    type RegistryEntryPoint = (&'static str, fn(&Ustr) -> anyhow::Result<()>);

    /// Lifecycle entry points that resolve a component from the global registry.
    fn registry_entry_points() -> [RegistryEntryPoint; 5] {
        [
            ("start", start_component),
            ("stop", stop_component),
            ("reset", reset_component),
            ("dispose", dispose_component),
            ("release", release_component_subscriptions),
        ]
    }

    #[rstest]
    fn test_registry_entry_points_drive_the_full_lifecycle() {
        clear_component_registry();

        let id = TestComponent::new("lifecycle-component", &NO_PANIC).register_in_global_registry();

        assert_eq!(component_state(&id).unwrap(), ComponentState::Ready);

        start_component(&id).unwrap();
        assert_eq!(component_state(&id).unwrap(), ComponentState::Running);

        stop_component(&id).unwrap();
        assert_eq!(component_state(&id).unwrap(), ComponentState::Stopped);

        reset_component(&id).unwrap();
        assert_eq!(component_state(&id).unwrap(), ComponentState::Ready);

        dispose_component(&id).unwrap();
        assert_eq!(component_state(&id).unwrap(), ComponentState::Disposed);

        assert!(!with_component_registry(
            |registry| registry.is_borrowed(&id)
        ));
    }

    #[rstest]
    fn test_release_component_subscriptions_invokes_the_component_hook() {
        clear_component_registry();

        let component = TestComponent::new("releasing-component", &NO_PANIC);
        let id = component.id.inner();
        let component_ref = Rc::new(UnsafeCell::new(component));
        let observed = component_ref.clone();
        with_component_registry(|registry| {
            registry.insert(id, component_ref as Rc<UnsafeCell<dyn Component>>);
        });

        release_component_subscriptions(&id).unwrap();
        release_component_subscriptions(&id).unwrap();

        // SAFETY: no lifecycle call is in flight, so no other reference exists
        assert_eq!(unsafe { (*observed.get()).releases }, 2);
    }

    #[rstest]
    fn test_deregister_component_removes_only_the_named_component() {
        clear_component_registry();

        let kept = TestComponent::new("kept-component", &NO_PANIC).register_in_global_registry();
        let removed =
            TestComponent::new("removed-component", &NO_PANIC).register_in_global_registry();

        deregister_component(&removed);

        assert!(get_component(&removed).is_none());
        assert!(get_component(&kept).is_some());
        assert_eq!(component_state(&kept).unwrap(), ComponentState::Ready);
    }

    #[rstest]
    fn test_component_registry_debug_reports_components_and_borrows() {
        clear_component_registry();

        let id = TestComponent::new("debug-component", &NO_PANIC).register_in_global_registry();
        assert!(with_component_registry(|registry| registry.try_borrow(id)));

        let debug = with_component_registry(|registry| format!("{registry:?}"));

        assert!(debug.contains("debug-component"), "{debug}");
        assert!(debug.contains("active_borrows: 1"), "{debug}");
    }

    #[rstest]
    fn test_registry_remove_returns_the_registered_component() {
        clear_component_registry();

        let id = TestComponent::new("removable", &NO_PANIC).register_in_global_registry();

        assert!(with_component_registry(|registry| registry.remove(&id)).is_some());
        assert!(with_component_registry(|registry| registry.remove(&id)).is_none());
    }

    #[rstest]
    #[case("start", ComponentState::Ready, ComponentState::Starting, 0)]
    #[case("stop", ComponentState::Running, ComponentState::Stopping, 0)]
    #[case("resume", ComponentState::Stopped, ComponentState::Resuming, 0)]
    #[case("degrade", ComponentState::Running, ComponentState::Degrading, 0)]
    #[case("fault", ComponentState::Running, ComponentState::Faulting, 1)]
    #[case("reset", ComponentState::Ready, ComponentState::Resetting, 0)]
    #[case("dispose", ComponentState::Ready, ComponentState::Faulted, 0)]
    fn test_lifecycle_error_returns_without_logging(
        #[case] method: &str,
        #[case] initial: ComponentState,
        #[case] expected: ComponentState,
        #[case] releases: usize,
    ) {
        let _guard = init_logging(
            TraderId::from("TRADER-001"),
            UUID4::new(),
            LoggerConfig::default(),
            FileWriterConfig::default(),
        )
        .unwrap();
        let mut component = TestComponent::new("failing-hook", &NO_PANIC);
        component.state = initial;
        component.hooks_fail = true;
        arm_shutdown_on_error(true);

        let result = match method {
            "start" => component.start(),
            "stop" => component.stop(),
            "resume" => component.resume(),
            "degrade" => component.degrade(),
            "fault" => component.fault(),
            "reset" => component.reset(),
            "dispose" => component.dispose(),
            _ => unreachable!(),
        };

        let trigger = take_shutdown_on_error_trigger();
        disarm_shutdown_on_error();

        assert_eq!(
            result.unwrap_err().to_string(),
            format!("on_{method} failed")
        );
        assert_eq!(component.state(), expected);
        assert_eq!(component.releases, releases);
        assert_eq!(trigger, None);
    }

    type Trace = Rc<RefCell<Vec<String>>>;

    // Runs its hooks detached, and records what each hook observes through the registry
    struct DetachedComponent {
        id: ComponentId,
        state: ComponentState,
        fail: bool,
        probed: bool,
        releases: usize,
        trace: Trace,
    }

    impl DetachedComponent {
        fn register(name: &str, fail: bool) -> (Ustr, Trace) {
            Self::register_with(name, fail, false)
        }

        // Also records the allocation access at each transition and when a retired value drops
        fn register_probed(name: &str) -> (Ustr, Trace) {
            Self::register_with(name, false, true)
        }

        fn register_with(name: &str, fail: bool, probed: bool) -> (Ustr, Trace) {
            let trace = Trace::default();

            let component = Self {
                id: ComponentId::new(name),
                state: ComponentState::Ready,
                fail,
                probed,
                releases: 0,
                trace: trace.clone(),
            };

            let id = component.id.inner();
            let component_ref: Rc<UnsafeCell<dyn Component>> = Rc::new(UnsafeCell::new(component));
            with_component_registry(|registry| registry.insert(id, component_ref));
            (id, trace)
        }
    }

    fn allocation_access(id: &Ustr) -> &'static str {
        match AllocationGuard::acquire(get_component(id).unwrap()) {
            Some(_) => "free",
            None => "busy",
        }
    }

    struct Retiree {
        id: Ustr,
        trace: Trace,
    }

    impl Drop for Retiree {
        fn drop(&mut self) {
            let access = allocation_access(&self.id);
            let component = get_component(&self.id).unwrap();
            // SAFETY: The lifecycle call holds no reference to the component when it drops this
            let state = unsafe { (*component.get()).state() };
            self.trace
                .borrow_mut()
                .push(format!("retired state={state:?} access={access}"));
        }
    }

    impl Component for DetachedComponent {
        fn component_id(&self) -> ComponentId {
            self.id
        }

        fn state(&self) -> ComponentState {
            self.state
        }

        fn transition_state(&mut self, trigger: ComponentTrigger) -> anyhow::Result<()> {
            self.state = self.state.transition(&trigger)?;

            if self.probed {
                let access = allocation_access(&self.id.inner());
                self.trace
                    .borrow_mut()
                    .push(format!("{:?} access={access}", self.state));
            }

            Ok(())
        }

        fn register(
            &mut self,
            _trader_id: TraderId,
            _clock: Rc<RefCell<dyn Clock>>,
            _cache: Rc<RefCell<Cache>>,
        ) -> anyhow::Result<()> {
            Ok(())
        }

        fn retire_subscriptions(&mut self) -> Retired {
            self.release_subscriptions();
            self.probed.then(|| {
                Box::new(Retiree {
                    id: self.id.inner(),
                    trace: self.trace.clone(),
                }) as Box<dyn Any>
            })
        }

        fn detach(&mut self, operation: Lifecycle) -> Option<anyhow::Result<DetachedHook>> {
            if let Err(e) = operation.begin(self) {
                return Some(Err(e));
            }

            let id = self.id.inner();
            let fail = self.fail;
            let probed = self.probed;
            let trace = self.trace.clone();

            let hook: DetachedHook = Box::new(move || {
                let component = get_component(&id).unwrap();
                // SAFETY: The lifecycle call holds no reference to the component during the hook
                let state = unsafe { (*component.get()).state() };
                let borrowed = with_component_registry(|registry| registry.is_borrowed(&id));

                let access = if probed {
                    format!(" access={}", allocation_access(&id))
                } else {
                    String::new()
                };

                trace.borrow_mut().push(format!(
                    "{operation:?} state={state:?} borrowed={borrowed}{access}"
                ));

                if fail {
                    anyhow::bail!("hook failed");
                }

                Ok(())
            });

            Some(Ok(hook))
        }

        fn release_subscriptions(&mut self) {
            self.releases += 1;
        }
    }

    #[rstest]
    fn test_lifecycle_runs_a_detached_hook_between_its_transitions() {
        clear_component_registry();
        let (id, trace) = DetachedComponent::register("detached-component-1", false);

        start_component(&id).unwrap();
        stop_component(&id).unwrap();
        reset_component(&id).unwrap();

        assert_eq!(
            *trace.borrow(),
            [
                "Start state=Starting borrowed=true",
                "Stop state=Stopping borrowed=true",
                "Reset state=Resetting borrowed=true",
            ]
        );
        assert_eq!(component_state(&id).unwrap(), ComponentState::Ready);
    }

    #[rstest]
    fn test_lifecycle_completes_a_failed_detached_hook() {
        clear_component_registry();
        let (id, trace) = DetachedComponent::register("detached-component-2", true);

        let error = dispose_component(&id).unwrap_err();

        assert_eq!(error.to_string(), "hook failed");
        assert_eq!(*trace.borrow(), ["Dispose state=Disposing borrowed=true"]);
        assert_eq!(component_state(&id).unwrap(), ComponentState::Faulted);
    }

    #[rstest]
    fn test_lifecycle_prepares_no_detached_hook_for_an_invalid_transition() {
        clear_component_registry();
        let (id, trace) = DetachedComponent::register("detached-component-3", false);

        let error = stop_component(&id).unwrap_err();

        assert_eq!(error.to_string(), "Invalid state trigger READY -> STOP");
        assert_eq!(*trace.borrow(), Vec::<String>::new());
        assert_eq!(component_state(&id).unwrap(), ComponentState::Ready);
    }

    #[rstest]
    #[case::queued(true, "busy")]
    #[case::synchronous(false, "free")]
    fn test_lifecycle_steps_hold_the_allocation_under_queued_delivery(
        #[case] queued: bool,
        #[case] step: &str,
    ) {
        clear_component_registry();
        let (id, trace) = DetachedComponent::register_probed("detached-component-4");

        let queued_delivery = queued.then(QueuedCallbackScope::enter);

        let results = [
            start_component(&id),
            stop_component(&id),
            reset_component(&id),
            release_component_subscriptions(&id),
            dispose_component(&id),
        ];

        drop(queued_delivery);

        assert!(results.iter().all(Result::is_ok), "{results:?}");
        assert_eq!(
            *trace.borrow(),
            [
                format!("Starting access={step}"),
                "Start state=Starting borrowed=true access=free".to_string(),
                format!("Running access={step}"),
                format!("Stopping access={step}"),
                "Stop state=Stopping borrowed=true access=free".to_string(),
                format!("Stopped access={step}"),
                format!("Resetting access={step}"),
                "Reset state=Resetting borrowed=true access=free".to_string(),
                format!("Ready access={step}"),
                "retired state=Ready access=free".to_string(),
                "retired state=Ready access=free".to_string(),
                format!("Disposing access={step}"),
                "Dispose state=Disposing borrowed=true access=free".to_string(),
                format!("Disposed access={step}"),
                "retired state=Disposed access=free".to_string(),
            ]
        );
    }

    #[rstest]
    #[case::queued(true, "busy")]
    #[case::synchronous(false, "free")]
    fn test_fault_drops_its_retired_values_after_the_last_step(
        #[case] queued: bool,
        #[case] step: &str,
    ) {
        clear_component_registry();
        let (id, trace) = DetachedComponent::register_probed("detached-component-5");
        let component = get_component(&id).unwrap();
        start_component(&id).unwrap();
        trace.borrow_mut().clear();

        let queued_delivery = queued.then(QueuedCallbackScope::enter);
        // SAFETY: The test holds no reference to the component
        let result = unsafe { run_lifecycle(&component, Lifecycle::Fault) };
        drop(queued_delivery);

        result.unwrap();
        assert_eq!(
            *trace.borrow(),
            [
                format!("Faulting access={step}"),
                "Fault state=Faulting borrowed=false access=free".to_string(),
                format!("Faulted access={step}"),
                "retired state=Faulted access=free".to_string(),
            ]
        );
    }

    #[rstest]
    fn test_short_type_name_strips_module_path_and_generics() {
        struct GenericComponent<T>(std::marker::PhantomData<T>);

        assert_eq!(
            short_type_name::<TestComponent>(),
            Ustr::from("TestComponent")
        );
        assert_eq!(
            short_type_name::<GenericComponent<String>>(),
            Ustr::from("GenericComponent")
        );
    }
}
