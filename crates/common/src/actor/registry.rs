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

//! Thread-local actor registry with access guards.
//!
//! # Design
//!
//! The actor registry stores actors in thread-local storage and provides access via
//! [`ActorRef<T>`] guards. This design addresses several constraints:
//!
//! - **Use-after-free prevention**: `ActorRef` holds an `Rc` clone, keeping the actor
//!   alive even if removed from the registry while the guard exists.
//! - **Scoped registry access**: Registry access stays tied to the thread-local storage
//!   access callback.
//! - **Thread-local only**: Guards must not be sent across threads.
//!
//! # Limitations
//!
//! - **Aliasing not prevented**: Two guards can exist for the same actor simultaneously,
//!   allowing aliased mutable access. This is undefined behavior if both guards create
//!   overlapping references to the same actor. The current actor dispatch model relies
//!   on same-actor re-entrant lookups, so fixing this requires a broader dispatch and
//!   ownership redesign.
//!
//! # Invariants
//!
//! These contracts must hold regardless of how the registry is implemented
//! internally. The first three are verified by tests in this module. The
//! fourth is a usage discipline enforced by convention.
//!
//! - **Thread isolation**: Each thread has its own registry instance. An actor
//!   registered on one thread is never visible from another.
//! - **Guard survival**: An [`ActorRef`] keeps its actor alive via reference
//!   counting. Removing or replacing an actor in the registry does not invalidate
//!   existing guards.
//! - **Type safety**: [`get_actor_unchecked`] and [`try_get_actor_unchecked`]
//!   verify the concrete type at runtime before casting. A type mismatch panics
//!   or returns `None`, respectively.
//! - **Short-lived guards**: Guards must be obtained, used, and dropped within a
//!   single synchronous scope. Never store an [`ActorRef`] in a struct or hold
//!   one across an `.await` point.

use std::{
    any::TypeId,
    cell::{Cell, RefCell, UnsafeCell},
    fmt::Debug,
    marker::PhantomData,
    ops::{Deref, DerefMut},
    rc::Rc,
};

use ahash::AHashMap;
use ustr::Ustr;

use super::Actor;
pub use super::access::{ActorAccessError, FacadeMut, FacadeRef};

/// A guard providing mutable access to an actor.
///
/// This guard holds an `Rc` reference to keep the actor alive.
pub struct ActorRef<T: Actor> {
    actor_rc: Rc<UnsafeCell<dyn Actor>>,
    _marker: PhantomData<T>,
}

impl<T: Actor> Debug for ActorRef<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ActorRef))
            .field("actor_id", &self.deref().id())
            .finish()
    }
}

impl<T: Actor> Deref for ActorRef<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: Type was verified at construction time.
        unsafe { &*(self.actor_rc.get() as *const T) }
    }
}

impl<T: Actor> DerefMut for ActorRef<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: Type was verified at construction time.
        unsafe { &mut *self.actor_rc.get().cast::<T>() }
    }
}

thread_local! {
    static ACTOR_REGISTRY: ActorRegistry = ActorRegistry::new();
}

/// Registry for storing actors.
pub struct ActorRegistry {
    actors: RefCell<AHashMap<Ustr, Registration>>,
}

impl Debug for ActorRegistry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let actors_ref = self.actors.borrow();
        let keys: Vec<&Ustr> = actors_ref.keys().collect();
        f.debug_struct(stringify!(ActorRegistry))
            .field("actors", &keys)
            .finish()
    }
}

impl Default for ActorRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ActorRegistry {
    pub fn new() -> Self {
        Self {
            actors: RefCell::new(AHashMap::new()),
        }
    }

    pub fn insert(&self, id: Ustr, actor: Rc<UnsafeCell<dyn Actor>>) {
        let mut actors = self.actors.borrow_mut();
        if actors.contains_key(&id) {
            log::warn!("Replacing existing actor with id: {id}");
        }

        let previous = actors.insert(
            id,
            Registration {
                actor,
                identity: Rc::new(()),
                lifecycle: Rc::default(),
            },
        );

        drop(actors);
        drop(previous);
    }

    pub fn get(&self, id: &Ustr) -> Option<Rc<UnsafeCell<dyn Actor>>> {
        self.actors
            .borrow()
            .get(id)
            .map(|entry| entry.actor.clone())
    }

    /// Returns the number of registered actors.
    pub fn len(&self) -> usize {
        self.actors.borrow().len()
    }

    /// Checks if the registry is empty.
    pub fn is_empty(&self) -> bool {
        self.actors.borrow().is_empty()
    }

    /// Removes an actor from the registry.
    pub fn remove(&self, id: &Ustr) -> Option<Rc<UnsafeCell<dyn Actor>>> {
        self.actors.borrow_mut().remove(id).map(|entry| entry.actor)
    }

    /// Checks if an actor with the `id` exists.
    pub fn contains(&self, id: &Ustr) -> bool {
        self.actors.borrow().contains_key(id)
    }
}

pub fn with_actor_registry<R>(f: impl FnOnce(&ActorRegistry) -> R) -> R {
    ACTOR_REGISTRY.with(f)
}

/// Registers an actor.
pub fn register_actor<T>(actor: T) -> Rc<UnsafeCell<T>>
where
    T: Actor + 'static,
{
    let actor_id = actor.id();
    let actor_ref = Rc::new(UnsafeCell::new(actor));

    // Register as Actor (message handling only)
    let actor_trait_ref: Rc<UnsafeCell<dyn Actor>> = actor_ref.clone();
    with_actor_registry(|registry| registry.insert(actor_id, actor_trait_ref));

    actor_ref
}

pub fn get_actor(id: &Ustr) -> Option<Rc<UnsafeCell<dyn Actor>>> {
    with_actor_registry(|registry| registry.get(id))
}

/// Returns the actor's lifecycle generation, or `None` if `id` is unregistered.
///
/// Each component state transition advances the generation.
#[doc(hidden)]
#[must_use]
pub fn actor_lifecycle_generation(id: &Ustr) -> Option<u64> {
    with_actor_registry(|registry| {
        registry
            .actors
            .borrow()
            .get(id)
            .map(|entry| entry.lifecycle.get())
    })
}

/// Removes the actor with `id` from the registry.
///
/// Only the exact ID is removed, so unrelated actors sharing the thread-local registry are
/// untouched.
pub fn deregister_actor(id: &Ustr) {
    with_actor_registry(|registry| registry.remove(id));
}

/// Returns a guard providing mutable access to the registered actor of type `T`.
///
/// The returned [`ActorRef`] holds an `Rc` to keep the actor alive, preventing
/// use-after-free if the actor is removed from the registry.
///
/// # Panics
///
/// Panics if:
/// - No actor with the specified `id` is found in the registry.
/// - The stored actor is not of type `T`.
#[must_use]
pub fn get_actor_unchecked<T: Actor>(id: &Ustr) -> ActorRef<T> {
    let actor_rc = with_actor_registry(|registry| registry.get(id))
        .unwrap_or_else(|| panic!("Actor for {id} not found"));

    match actor_ref_from_rc(actor_rc) {
        Ok(actor_ref) => actor_ref,
        Err(ActorRefError {
            expected_type,
            actual_type,
        }) => {
            panic!(
                "Actor type mismatch for '{id}': expected {expected_type:?}, found {actual_type:?}"
            )
        }
    }
}

/// Attempts to get a guard providing mutable access to the registered actor.
///
/// Returns `None` if the actor is not found or the type doesn't match.
#[must_use]
pub fn try_get_actor_unchecked<T: Actor>(id: &Ustr) -> Option<ActorRef<T>> {
    let actor_rc = with_actor_registry(|registry| registry.get(id))?;
    actor_ref_from_rc(actor_rc).ok()
}

#[derive(Debug)]
struct ActorRefError {
    expected_type: TypeId,
    actual_type: TypeId,
}

fn actor_ref_from_rc<T: Actor>(
    actor_rc: Rc<UnsafeCell<dyn Actor>>,
) -> Result<ActorRef<T>, ActorRefError> {
    // SAFETY: Get a reference to check the type before casting.
    let actor_ref = unsafe { &*actor_rc.get() };
    let actual_type = actor_ref.as_any().type_id();
    let expected_type = TypeId::of::<T>();
    if actual_type != expected_type {
        return Err(ActorRefError {
            expected_type,
            actual_type,
        });
    }

    Ok(ActorRef {
        actor_rc,
        _marker: PhantomData,
    })
}

/// A registered actor that a synchronous entry accesses one step at a time.
///
/// A synchronous entry, such as a persistence call or a strategy command, applies its effect
/// before it returns. It holds access to the actor only inside [`step`](Self::step), so a hook
/// that runs Python can run between two steps while no access is held. The entry keeps the
/// allocation it found, so every step reaches the same actor even if a hook replaces the
/// registration.
#[doc(hidden)]
pub struct ActorEntry<T: Actor> {
    actor: Rc<UnsafeCell<dyn Actor>>,
    marker: PhantomData<fn(&mut T)>,
}

impl<T: Actor> Debug for ActorEntry<T> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ActorEntry))
            .finish_non_exhaustive()
    }
}

impl<T: Actor> ActorEntry<T> {
    /// Creates an entry for `actor`, which need not be registered.
    #[must_use]
    pub fn new(actor: Rc<UnsafeCell<dyn Actor>>) -> Self {
        Self {
            actor,
            marker: PhantomData,
        }
    }

    /// Finds the actor registered under `id`.
    ///
    /// Under synchronous delivery, returns `None` for an actor of another type. Under queued
    /// delivery the type is inspected under checked access, so [`step`](Self::step) reports it.
    #[must_use]
    pub fn find(id: &Ustr) -> Option<Self> {
        let actor = get_actor(id)?;
        if !super::dispatch::queued()
            && !super::access::is_component_busy_sync(Rc::as_ptr(&actor).cast::<()>())
        {
            actor_ref_from_rc::<T>(actor.clone()).ok()?;
        }

        Some(Self::new(actor))
    }

    /// Runs `step` with access to the actor.
    ///
    /// Under queued delivery the access is checked, as for a queued callback. Under synchronous
    /// delivery it rejects busy actors (for example during `ComponentStateChanged` callbacks) and
    /// tracks active-component reentry.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has another type, or if the actor is busy.
    pub fn step<R>(&self, step: impl FnOnce(&mut T) -> R) -> Result<R, ActorAccessError> {
        if super::dispatch::queued() {
            let mut actor = super::access::ActorGuard::<T>::acquire(self.actor.clone())?;
            return Ok(step(&mut actor));
        }

        let address = Rc::as_ptr(&self.actor).cast::<()>();
        if super::access::is_component_busy_sync(address) {
            return Err(ActorAccessError::Busy);
        }

        let _lifecycle_step = crate::component::LifecycleStepGuard::enter();

        let result = {
            let mut actor = self.unchecked()?;
            let _active = crate::component::ActiveComponentGuard::enter(address);
            step(&mut actor)
        };

        Ok(result)
    }

    /// Runs `step` with shared access to the actor, for a step that only reads it.
    ///
    /// Access follows [`step`](Self::step), but creates no mutable reference. Under synchronous
    /// delivery, a caller that holds a shared reference to the actor can therefore read it when
    /// it is not busy.
    ///
    /// # Errors
    ///
    /// Returns an error if the actor has another type, or if the actor is busy.
    pub fn read<R>(&self, step: impl FnOnce(&T) -> R) -> Result<R, ActorAccessError> {
        if super::dispatch::queued() {
            let actor = super::access::ActorGuard::<T>::acquire(self.actor.clone())?;
            return Ok(step(&actor));
        }

        let address = Rc::as_ptr(&self.actor).cast::<()>();
        if super::access::is_component_busy_sync(address) {
            return Err(ActorAccessError::Busy);
        }

        let actor = self.unchecked()?;
        let _active = crate::component::ActiveComponentGuard::enter(address);
        Ok(step(&actor))
    }

    fn unchecked(&self) -> Result<ActorRef<T>, ActorAccessError> {
        actor_ref_from_rc::<T>(self.actor.clone()).map_err(|e| ActorAccessError::WrongType {
            expected_type: e.expected_type,
            actual_type: e.actual_type,
        })
    }
}

/// Checks if an actor with the `id` exists in the registry.
pub fn actor_exists(id: &Ustr) -> bool {
    with_actor_registry(|registry| registry.contains(id))
}

/// Returns the number of registered actors.
pub fn actor_count() -> usize {
    with_actor_registry(ActorRegistry::len)
}

#[derive(Clone)]
struct Registration {
    actor: Rc<UnsafeCell<dyn Actor>>,
    identity: Rc<()>,
    lifecycle: Rc<Cell<u64>>,
}

impl Registration {
    fn find(id: &Ustr) -> Option<Self> {
        ACTOR_REGISTRY
            .try_with(|registry| registry.actors.borrow().get(id).cloned())
            .ok()
            .flatten()
    }

    // Compares identities only, because the actor can be in use
    fn is_current(&self, id: &Ustr) -> bool {
        ACTOR_REGISTRY
            .try_with(|registry| {
                registry
                    .actors
                    .borrow()
                    .get(id)
                    .is_some_and(|entry| Rc::ptr_eq(&entry.identity, &self.identity))
            })
            .unwrap_or(false)
    }
}

/// Returns the opaque identity token for the currently registered actor with `id`.
///
/// Each registration has its own identity, including when the same allocation registers again.
#[must_use]
pub fn registration_identity(id: &Ustr) -> Option<Rc<()>> {
    Registration::find(id).map(|registration| registration.identity)
}

/// Returns whether the currently registered actor with `id` still matches `identity`.
#[must_use]
pub fn registration_has_identity(id: &Ustr, identity: &Rc<()>) -> bool {
    Registration::find(id).is_some_and(|registration| Rc::ptr_eq(&registration.identity, identity))
}

// Verifies the registered allocation address so a stale live instance cannot bind to a replacement
pub(super) fn registration_identity_for_address(id: &Ustr, address: *const ()) -> Option<Rc<()>> {
    Registration::find(id)
        .filter(|registration| Rc::as_ptr(&registration.actor).cast::<()>() == address)
        .map(|registration| registration.identity)
}

#[cfg(feature = "python")]
pub(crate) fn registration_snapshot(id: &Ustr) -> Option<(Rc<()>, u64)> {
    Registration::find(id).map(|registration| (registration.identity, registration.lifecycle.get()))
}

#[cfg(feature = "python")]
pub(crate) fn registration_is_current(id: &Ustr, identity: &Rc<()>, generation: u64) -> bool {
    Registration::find(id).is_some_and(|registration| {
        Rc::ptr_eq(&registration.identity, identity) && registration.lifecycle.get() == generation
    })
}

// Matches by address because an actor's ID can change after registration
pub(super) fn advance_lifecycle(address: *const ()) {
    let _ = ACTOR_REGISTRY.try_with(|registry| {
        for entry in registry.actors.borrow().values() {
            if Rc::as_ptr(&entry.actor).cast::<()>() == address {
                entry.lifecycle.set(entry.lifecycle.get() + 1);
            }
        }
    });
}

// Binds the current registration and lifecycle generation of actor `id`
pub(super) fn reserve_actor<T: Actor, E: 'static>(
    id: Ustr,
    heap_bytes: usize,
) -> Option<ActorAdmission<T, E>> {
    let registration = Registration::find(&id)?;
    let generation = registration.lifecycle.get();
    let admission = super::dispatch::reserve(heap_bytes)?;
    Some(ActorAdmission {
        id,
        registration,
        generation,
        admission,
    })
}

pub(super) struct ActorAdmission<T: Actor, E> {
    id: Ustr,
    registration: Registration,
    generation: u64,
    admission: super::dispatch::Admission<ActorDelivery<T, E>>,
}

impl<T: Actor, E: 'static> ActorAdmission<T, E> {
    // `handler` receives false when the actor changed lifecycle state after admission
    pub(super) fn commit(self, event: E, handler: fn(&mut T, &E, bool)) {
        self.admission.commit(
            ActorDelivery {
                id: self.id,
                registration: self.registration,
                generation: self.generation,
                event,
                handler,
            },
            ActorDelivery::run,
        );
    }
}

struct ActorDelivery<T: Actor, E> {
    id: Ustr,
    registration: Registration,
    generation: u64,
    event: E,
    handler: fn(&mut T, &E, bool),
}

impl<T: Actor, E> ActorDelivery<T, E> {
    fn run(&mut self) -> bool {
        if !self.registration.is_current(&self.id) {
            return true;
        }

        let current = self.registration.lifecycle.get() == self.generation;

        match super::access::ActorGuard::acquire(self.registration.actor.clone()) {
            Ok(mut actor) => {
                (self.handler)(&mut actor, &self.event, current);
                true
            }
            Err(super::access::ActorAccessError::Busy) => false,
            Err(_) => {
                super::dispatch::record_failure(super::dispatch::DispatchError::InvalidDestination);
                true
            }
        }
    }
}

/// A queued actor callback that runs Python while no actor access is held.
///
/// Delivery alternates between [`prepare`](Self::prepare), which holds checked access to the
/// actor, and [`invoke`](Self::invoke), which holds none. Before each `prepare` call, delivery
/// stops if a fatal dispatch failure is latched or the registration bound at admission has been
/// removed or replaced. A failure latched by `prepare` stops the invocation it returned. The
/// callback and each invocation are destroyed after delivery releases its access.
#[doc(hidden)]
pub trait DetachedCallback<T: Actor>: 'static {
    /// Owned work that can convert, call, and destroy Python objects.
    type Invocation;

    /// Whether an author hook follows the lifecycle generation bound at admission.
    const LIFECYCLE_BOUND: bool = true;

    /// Prepares the next invocation, or returns `None` when delivery is complete.
    ///
    /// `current` is `false` when the actor has changed lifecycle state since admission. Then
    /// skip author hooks; maintenance that applies in every state can continue. Each author hook
    /// also needs the delivery eligibility of its route.
    ///
    /// Must not run Python, attach to the Python interpreter, or destroy a value whose destructor
    /// can run Python. Attaching can run the finalizers of objects released while detached.
    /// Return such values in the invocation.
    fn prepare(&mut self, actor: &mut T, current: bool) -> Option<Self::Invocation>;

    /// Runs `invocation` while no actor access is held.
    ///
    /// Recheck `is_current` after user code that precedes the hook. It checks the fatal latch
    /// and original registration, plus the admission generation for lifecycle-bound hooks.
    fn invoke(&mut self, invocation: Self::Invocation, is_current: impl Fn() -> bool);
}

/// Reserves a queue slot for a [`DetachedCallback`] bound to the current registration and
/// lifecycle generation of actor `id`.
///
/// Returns `None`, before the caller constructs the callback, when the actor is not registered
/// or callback admission is rejected.
#[doc(hidden)]
pub fn reserve_actor_detached<T: Actor, C: DetachedCallback<T>>(
    id: Ustr,
    heap_bytes: usize,
) -> Option<ActorDetachedAdmission<T, C>> {
    let registration = Registration::find(&id)?;
    let generation = registration.lifecycle.get();
    let admission = super::dispatch::reserve(heap_bytes)?;
    Some(ActorDetachedAdmission {
        id,
        registration,
        generation,
        admission,
    })
}

/// A reserved queue slot that accepts one [`DetachedCallback`].
#[doc(hidden)]
pub struct ActorDetachedAdmission<T: Actor, C> {
    id: Ustr,
    registration: Registration,
    generation: u64,
    admission: super::dispatch::Admission<ActorDetachedDelivery<T, C>>,
}

impl<T: Actor, C> Debug for ActorDetachedAdmission<T, C> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct(stringify!(ActorDetachedAdmission))
            .field("id", &self.id)
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

impl<T: Actor, C: DetachedCallback<T>> ActorDetachedAdmission<T, C> {
    /// Queues `callback` for delivery at a later drain.
    pub fn commit(self, callback: C) {
        self.admission.commit(
            ActorDetachedDelivery {
                id: self.id,
                registration: self.registration,
                generation: self.generation,
                callback,
                marker: PhantomData,
            },
            ActorDetachedDelivery::run,
        );
    }
}

struct ActorDetachedDelivery<T: Actor, C> {
    id: Ustr,
    registration: Registration,
    generation: u64,
    callback: C,
    marker: PhantomData<fn(&mut T)>,
}

impl<T: Actor, C: DetachedCallback<T>> ActorDetachedDelivery<T, C> {
    // Returns false while the actor is busy; the next attempt resumes at the pending step
    fn run(&mut self) -> bool {
        loop {
            if super::dispatch::failure().is_some() || !self.registration.is_current(&self.id) {
                return true;
            }

            let current = self.registration.lifecycle.get() == self.generation;
            let invocation =
                match super::access::ActorGuard::acquire(self.registration.actor.clone()) {
                    Ok(mut actor) => self.callback.prepare(&mut actor, current),
                    Err(super::access::ActorAccessError::Busy) => return false,
                    Err(_) => {
                        super::dispatch::record_failure(
                            super::dispatch::DispatchError::InvalidDestination,
                        );
                        return true;
                    }
                };

            let Some(invocation) = invocation else {
                return true;
            };

            // Preparation can latch a failure, which must stop the hook it prepared
            if super::dispatch::failure().is_some() {
                return true;
            }

            self.callback.invoke(invocation, || {
                super::dispatch::failure().is_none()
                    && self.registration.is_current(&self.id)
                    && (!C::LIFECYCLE_BOUND || self.registration.lifecycle.get() == self.generation)
            });
        }
    }
}

#[cfg(test)]
/// Clears the actor registry (for test isolation).
pub fn clear_actor_registry() {
    let actors = with_actor_registry(|registry| std::mem::take(&mut *registry.actors.borrow_mut()));
    drop(actors);
}

#[cfg(test)]
mod tests {
    use std::{
        any::Any,
        panic::{AssertUnwindSafe, catch_unwind},
    };

    use rstest::rstest;

    use super::*;
    use crate::actor::{
        QueuedCallbackScope,
        access::{ActorGuard, is_active},
        dispatch::{self, DispatchError, DrainResult, DrainStatus},
    };

    #[derive(Debug)]
    struct TestActor {
        id: Ustr,
        value: i32,
    }

    impl Actor for TestActor {
        fn id(&self) -> Ustr {
            self.id
        }

        fn handle(&mut self, _msg: &dyn Any) {}

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    type Trace = Rc<RefCell<Vec<String>>>;

    fn is_free(allocation: &Rc<UnsafeCell<TestActor>>) -> bool {
        ActorGuard::<TestActor>::acquire(allocation.clone()).is_ok()
    }

    struct TracedInvocation {
        step: usize,
        allocation: Rc<UnsafeCell<TestActor>>,
        trace: Trace,
    }

    impl Drop for TracedInvocation {
        fn drop(&mut self) {
            let free = is_free(&self.allocation);
            self.trace
                .borrow_mut()
                .push(format!("drop:{} free={free}", self.step));
        }
    }

    struct TracedCallback {
        steps: usize,
        prepared: usize,
        allocation: Rc<UnsafeCell<TestActor>>,
        trace: Trace,
        on_prepare: fn(usize),
        on_invoke: Box<dyn FnMut(usize)>,
    }

    impl TracedCallback {
        fn new(steps: usize, allocation: &Rc<UnsafeCell<TestActor>>, trace: &Trace) -> Self {
            Self {
                steps,
                prepared: 0,
                allocation: allocation.clone(),
                trace: trace.clone(),
                on_prepare: |_| {},
                on_invoke: Box::new(|_| {}),
            }
        }
    }

    impl DetachedCallback<TestActor> for TracedCallback {
        type Invocation = TracedInvocation;

        fn prepare(&mut self, actor: &mut TestActor, current: bool) -> Option<TracedInvocation> {
            let free = is_free(&self.allocation);
            self.trace.borrow_mut().push(format!(
                "prepare:{} free={free} current={current}",
                self.prepared
            ));
            (self.on_prepare)(self.prepared);
            actor.value += 1;

            if self.prepared == self.steps {
                return None;
            }

            self.prepared += 1;
            Some(TracedInvocation {
                step: self.prepared,
                allocation: self.allocation.clone(),
                trace: self.trace.clone(),
            })
        }

        fn invoke(&mut self, invocation: TracedInvocation, is_current: impl Fn() -> bool) {
            let free = is_free(&self.allocation);
            self.trace
                .borrow_mut()
                .push(format!("invoke:{} free={free}", invocation.step));
            (self.on_invoke)(invocation.step);
            self.trace
                .borrow_mut()
                .push(format!("current={}", is_current()));
        }
    }

    impl Drop for TracedCallback {
        fn drop(&mut self) {
            let free = is_free(&self.allocation);
            self.trace
                .borrow_mut()
                .push(format!("drop:callback free={free}"));
        }
    }

    fn detached_fixture(name: &str) -> (Ustr, Rc<UnsafeCell<TestActor>>, Trace) {
        dispatch::clear().unwrap();
        clear_actor_registry();
        let id = Ustr::from(name);
        let allocation = register_actor(TestActor { id, value: 0 });
        (id, allocation, Trace::default())
    }

    fn commit_detached(id: Ustr, callback: TracedCallback) {
        reserve_actor_detached::<TestActor, _>(id, 0)
            .unwrap()
            .commit(callback);
    }

    #[rstest]
    fn detached_delivery_releases_access_before_each_invocation_and_destructor() {
        let (id, allocation, trace) = detached_fixture("detached-release");
        commit_detached(id, TracedCallback::new(2, &allocation, &trace));

        let result = dispatch::drain(8);

        assert_eq!(
            result,
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1,
            })
        );
        assert_eq!(
            *trace.borrow(),
            [
                "prepare:0 free=false current=true",
                "invoke:1 free=true",
                "current=true",
                "drop:1 free=true",
                "prepare:1 free=false current=true",
                "invoke:2 free=true",
                "current=true",
                "drop:2 free=true",
                "prepare:2 free=false current=true",
                "drop:callback free=true",
            ]
        );
        assert_eq!(get_actor_unchecked::<TestActor>(&id).value, 3);
        dispatch::clear().unwrap();
    }

    #[rstest]
    #[case::removal(|id: Ustr, _: &Rc<UnsafeCell<TestActor>>| deregister_actor(&id))]
    #[case::replacement(|id: Ustr, _: &Rc<UnsafeCell<TestActor>>| {
        register_actor(TestActor { id, value: 0 });
    })]
    #[case::same_allocation(|id: Ustr, allocation: &Rc<UnsafeCell<TestActor>>| {
        deregister_actor(&id);
        with_actor_registry(|registry| registry.insert(id, allocation.clone()));
    })]
    fn detached_delivery_stops_when_an_invocation_invalidates_the_registration(
        #[case] invalidate: fn(Ustr, &Rc<UnsafeCell<TestActor>>),
    ) {
        let (id, allocation, trace) = detached_fixture("detached-invalidated");
        let mut callback = TracedCallback::new(2, &allocation, &trace);
        callback.on_invoke = Box::new(move |_| invalidate(id, &allocation));
        commit_detached(id, callback);

        let result = dispatch::drain(8);

        assert_eq!(result.unwrap().delivered, 1);
        assert_eq!(dispatch::failure(), None);
        assert_eq!(
            *trace.borrow(),
            [
                "prepare:0 free=false current=true",
                "invoke:1 free=true",
                "current=false",
                "drop:1 free=true",
                "drop:callback free=true",
            ]
        );
        dispatch::clear().unwrap();
    }

    #[rstest]
    fn detached_delivery_skips_a_registration_replaced_before_drain() {
        let (id, allocation, trace) = detached_fixture("detached-stale");
        commit_detached(id, TracedCallback::new(1, &allocation, &trace));
        deregister_actor(&id);
        with_actor_registry(|registry| registry.insert(id, allocation.clone()));

        let result = dispatch::drain(8);

        assert_eq!(result.unwrap().delivered, 1);
        assert_eq!(*trace.borrow(), ["drop:callback free=true"]);
        dispatch::clear().unwrap();
    }

    #[rstest]
    #[case::registered_allocation(true, false)]
    #[case::other_allocation(false, true)]
    fn detached_delivery_reports_a_lifecycle_generation_change(
        #[case] registered: bool,
        #[case] current: bool,
    ) {
        let (id, allocation, trace) = detached_fixture("detached-lifecycle");
        let other = Rc::new(UnsafeCell::new(TestActor { id, value: 0 }));

        let address = if registered {
            Rc::as_ptr(&allocation).cast::<()>()
        } else {
            Rc::as_ptr(&other).cast::<()>()
        };

        let mut callback = TracedCallback::new(1, &allocation, &trace);
        callback.on_invoke = Box::new(move |_| advance_lifecycle(address));
        commit_detached(id, callback);

        let result = dispatch::drain(8);

        assert_eq!(result.unwrap().delivered, 1);
        assert_eq!(
            *trace.borrow(),
            [
                "prepare:0 free=false current=true".to_owned(),
                "invoke:1 free=true".to_owned(),
                format!("current={current}"),
                "drop:1 free=true".to_owned(),
                format!("prepare:1 free=false current={current}"),
                "drop:callback free=true".to_owned(),
            ]
        );
        dispatch::clear().unwrap();
    }

    #[rstest]
    fn detached_delivery_binds_the_lifecycle_generation_at_admission() {
        let (id, allocation, trace) = detached_fixture("detached-admission");
        commit_detached(id, TracedCallback::new(0, &allocation, &trace));
        advance_lifecycle(Rc::as_ptr(&allocation).cast::<()>());
        commit_detached(id, TracedCallback::new(0, &allocation, &trace));

        let result = dispatch::drain(8);

        assert_eq!(result.unwrap().delivered, 2);
        assert_eq!(
            *trace.borrow(),
            [
                "prepare:0 free=false current=false",
                "drop:callback free=true",
                "prepare:0 free=false current=true",
                "drop:callback free=true",
            ]
        );
        dispatch::clear().unwrap();
    }

    #[rstest]
    fn detached_delivery_follows_the_allocation_when_the_actor_id_changes() {
        let (id, allocation, trace) = detached_fixture("detached-renamed");
        let alias = Ustr::from("detached-renamed-alias");
        with_actor_registry(|registry| registry.insert(alias, allocation.clone()));
        commit_detached(id, TracedCallback::new(0, &allocation, &trace));
        commit_detached(alias, TracedCallback::new(0, &allocation, &trace));
        get_actor_unchecked::<TestActor>(&id).id = Ustr::from("detached-renamed-other");
        advance_lifecycle(Rc::as_ptr(&allocation).cast::<()>());

        let result = dispatch::drain(8);

        assert_eq!(result.unwrap().delivered, 2);
        assert_eq!(
            *trace.borrow(),
            [
                "prepare:0 free=false current=false",
                "drop:callback free=true",
                "prepare:0 free=false current=false",
                "drop:callback free=true",
            ]
        );
        dispatch::clear().unwrap();
    }

    #[rstest]
    fn detached_delivery_resumes_at_the_pending_step_after_busy_access() {
        let (id, allocation, trace) = detached_fixture("detached-busy");
        let held = Rc::new(RefCell::new(None));
        let mut callback = TracedCallback::new(2, &allocation, &trace);
        let holder = held.clone();
        let target = allocation.clone();

        callback.on_invoke = Box::new(move |step| {
            if step == 1 {
                let guard = ActorGuard::<TestActor>::acquire(target.clone()).unwrap();
                *holder.borrow_mut() = Some(guard);
            }
        });

        commit_detached(id, callback);
        let guard = ActorGuard::<TestActor>::acquire(allocation).unwrap();

        let deferred = dispatch::drain(8);
        drop(guard);
        let busy = dispatch::drain(8);
        let retained = held.borrow_mut().take();
        drop(retained);
        let resumed = dispatch::drain(8);

        assert_eq!(
            deferred,
            Ok(DrainResult {
                status: DrainStatus::Deferred,
                delivered: 0,
            })
        );
        assert_eq!(
            busy,
            Ok(DrainResult {
                status: DrainStatus::Busy,
                delivered: 0,
            })
        );
        assert_eq!(
            resumed,
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1,
            })
        );
        assert_eq!(dispatch::failure(), None);
        assert_eq!(
            *trace.borrow(),
            [
                "prepare:0 free=false current=true",
                "invoke:1 free=true",
                "current=true",
                "drop:1 free=false",
                "prepare:1 free=false current=true",
                "invoke:2 free=true",
                "current=true",
                "drop:2 free=true",
                "prepare:2 free=false current=true",
                "drop:callback free=true",
            ]
        );
        dispatch::clear().unwrap();
    }

    #[rstest]
    fn detached_invocation_queues_nested_delivery_behind_the_current_callback() {
        let (id, allocation, trace) = detached_fixture("detached-nested");
        let nested_trace = Trace::default();
        let mut callback = TracedCallback::new(1, &allocation, &trace);
        let nested = nested_trace.clone();
        callback.on_invoke =
            Box::new(move |_| commit_detached(id, TracedCallback::new(0, &allocation, &nested)));
        commit_detached(id, callback);

        let first = dispatch::drain(1);
        let nested_after_first = nested_trace.borrow().clone();
        let second = dispatch::drain(1);

        assert_eq!(
            first,
            Ok(DrainResult {
                status: DrainStatus::BudgetExhausted,
                delivered: 1,
            })
        );
        assert_eq!(
            *trace.borrow(),
            [
                "prepare:0 free=false current=true",
                "invoke:1 free=true",
                "current=true",
                "drop:1 free=true",
                "prepare:1 free=false current=true",
                "drop:callback free=true",
            ]
        );
        assert_eq!(nested_after_first, Vec::<String>::new());
        assert_eq!(
            second,
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1,
            })
        );
        assert_eq!(
            *nested_trace.borrow(),
            [
                "prepare:0 free=false current=true",
                "drop:callback free=true",
            ]
        );
        dispatch::clear().unwrap();
    }

    #[rstest]
    fn detached_delivery_stops_before_the_next_step_when_a_failure_is_latched() {
        let (id, allocation, trace) = detached_fixture("detached-latched");
        let mut callback = TracedCallback::new(2, &allocation, &trace);
        callback.on_invoke = Box::new(|_| dispatch::record_failure(DispatchError::Overflow));
        commit_detached(id, callback);

        let result = dispatch::drain(8);

        assert_eq!(result, Err(DispatchError::Overflow));
        assert_eq!(
            *trace.borrow(),
            [
                "prepare:0 free=false current=true",
                "invoke:1 free=true",
                "current=false",
                "drop:1 free=true",
                "drop:callback free=true",
            ]
        );
        assert!(reserve_actor_detached::<TestActor, TracedCallback>(id, 0).is_none());
        dispatch::clear().unwrap();
    }

    #[rstest]
    fn detached_delivery_destroys_an_invocation_prepared_while_a_failure_is_latched() {
        let (id, allocation, trace) = detached_fixture("detached-latched-preparation");
        let mut callback = TracedCallback::new(1, &allocation, &trace);
        callback.on_prepare = |_| dispatch::record_failure(DispatchError::Overflow);
        commit_detached(id, callback);

        let result = dispatch::drain(8);

        assert_eq!(result, Err(DispatchError::Overflow));
        assert_eq!(
            *trace.borrow(),
            [
                "prepare:0 free=false current=true",
                "drop:1 free=true",
                "drop:callback free=true",
            ]
        );
        dispatch::clear().unwrap();
    }

    #[rstest]
    fn detached_delivery_rejects_wrong_actor_type_before_preparation() {
        #[derive(Debug)]
        struct OtherActor;

        impl Actor for OtherActor {
            fn id(&self) -> Ustr {
                Ustr::from("detached-wrong-type")
            }

            fn handle(&mut self, _msg: &dyn Any) {}

            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        let (_, allocation, trace) = detached_fixture("detached-unregistered");
        let id = OtherActor.id();
        register_actor(OtherActor);
        commit_detached(id, TracedCallback::new(1, &allocation, &trace));

        let result = dispatch::drain(8);

        assert_eq!(result, Err(DispatchError::InvalidDestination));
        assert_eq!(*trace.borrow(), ["drop:callback free=true"]);
        dispatch::clear().unwrap();
    }

    #[rstest]
    #[case::preparation(true)]
    #[case::invocation(false)]
    fn detached_delivery_unwind_releases_access_before_destroying_the_callback(
        #[case] preparation: bool,
    ) {
        let (id, allocation, trace) = detached_fixture("detached-unwind");
        let mut callback = TracedCallback::new(1, &allocation, &trace);
        if preparation {
            callback.on_prepare = |_| panic!("detached preparation failed");
        } else {
            callback.on_invoke = Box::new(|_| panic!("detached invocation failed"));
        }

        commit_detached(id, callback);

        let result = catch_unwind(AssertUnwindSafe(|| dispatch::drain(8)));

        assert!(result.is_err());
        assert_eq!(dispatch::failure(), Some(DispatchError::DeliveryUnwound));

        let expected: &[&str] = if preparation {
            &[
                "prepare:0 free=false current=true",
                "drop:callback free=true",
            ]
        } else {
            &[
                "prepare:0 free=false current=true",
                "invoke:1 free=true",
                "drop:1 free=true",
                "drop:callback free=true",
            ]
        };

        assert_eq!(*trace.borrow(), expected);
        assert!(is_free(&allocation));
        dispatch::clear().unwrap();
    }

    #[rstest]
    fn detached_reservation_rejects_a_missing_actor() {
        dispatch::clear().unwrap();
        clear_actor_registry();

        let admission =
            reserve_actor_detached::<TestActor, TracedCallback>(Ustr::from("detached-missing"), 0);

        assert!(admission.is_none());
        assert!(!dispatch::has_pending());
    }

    #[rstest]
    fn owned_delivery_waits_for_access_and_cancels_same_allocation_registration() {
        super::super::dispatch::clear().unwrap();
        clear_actor_registry();
        let id = Ustr::from("owned-registration");
        let allocation = register_actor(TestActor { id, value: 11 });
        let guard =
            super::super::access::ActorGuard::<TestActor>::acquire(allocation.clone()).unwrap();
        reserve_actor::<TestActor, _>(id, 0)
            .unwrap()
            .commit(23, |actor, value, _| actor.value = *value);
        assert_eq!(super::super::dispatch::drain(1).unwrap().delivered, 0);
        drop(guard);
        assert_eq!(super::super::dispatch::drain(1).unwrap().delivered, 1);
        assert_eq!(get_actor_unchecked::<TestActor>(&id).value, 23);
        reserve_actor::<TestActor, _>(id, 0)
            .unwrap()
            .commit(37, |actor, value, _| actor.value = *value);
        deregister_actor(&id);
        with_actor_registry(|registry| registry.insert(id, allocation));
        assert_eq!(super::super::dispatch::drain(1).unwrap().delivered, 1);
        assert_eq!(get_actor_unchecked::<TestActor>(&id).value, 23);
        super::super::dispatch::clear().unwrap();
    }

    #[rstest]
    fn owned_delivery_retries_busy_allocation() {
        super::super::dispatch::clear().unwrap();
        clear_actor_registry();
        let id = Ustr::from("busy-delivery");
        let allocation = register_actor(TestActor { id, value: 11 });
        let registration = with_actor_registry(|registry| registry.actors.borrow()[&id].clone());

        let mut delivery = ActorDelivery {
            id,
            registration,
            generation: 0,
            event: 23,
            handler: |actor: &mut TestActor, value: &i32, _| actor.value = *value,
        };

        let guard = super::super::access::ActorGuard::<TestActor>::acquire(allocation).unwrap();
        let busy = delivery.run();
        assert!(!busy);
        assert_eq!(guard.value, 11);
        assert_eq!(super::super::dispatch::failure(), None);
        drop(guard);
        let delivered = delivery.run();
        assert!(delivered);
        assert_eq!(get_actor_unchecked::<TestActor>(&id).value, 23);
        assert_eq!(super::super::dispatch::failure(), None);
        clear_actor_registry();
    }

    #[rstest]
    fn owned_delivery_rejects_wrong_actor_type() {
        #[derive(Debug)]
        struct OtherActor;

        impl Actor for OtherActor {
            fn id(&self) -> Ustr {
                Ustr::from("wrong-delivery-type")
            }

            fn handle(&mut self, _msg: &dyn Any) {}

            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        super::super::dispatch::clear().unwrap();
        clear_actor_registry();
        let id = OtherActor.id();
        register_actor(OtherActor);
        reserve_actor::<TestActor, _>(id, 0)
            .unwrap()
            .commit(23, |_, _, _| panic!("wrong-type handler must not run"));
        let result = super::super::dispatch::drain(1);
        assert_eq!(
            result,
            Err(super::super::dispatch::DispatchError::InvalidDestination)
        );
        assert_eq!(
            super::super::dispatch::failure(),
            Some(super::super::dispatch::DispatchError::InvalidDestination)
        );
        super::super::dispatch::clear().unwrap();
        clear_actor_registry();
    }

    #[rstest]
    fn actor_reservation_rejects_after_registry_teardown() {
        struct Probe;

        impl Drop for Probe {
            fn drop(&mut self) {
                assert!(ACTOR_REGISTRY.try_with(|_| ()).is_err());
                assert!(reserve_actor::<TestActor, ()>(Ustr::from("teardown"), 0).is_none());
            }
        }

        thread_local! {
            static PROBE: Probe = const { Probe };
        }

        std::thread::spawn(|| {
            PROBE.with(|_| ());
            register_actor(TestActor {
                id: Ustr::from("teardown"),
                value: 11,
            });
        })
        .join()
        .unwrap();
    }

    #[rstest]
    fn test_register_and_get_actor() {
        clear_actor_registry();

        let id = Ustr::from("test-actor");
        let actor = TestActor { id, value: 42 };
        register_actor(actor);

        let actor_ref = get_actor_unchecked::<TestActor>(&id);
        assert_eq!(actor_ref.value, 42);
    }

    #[rstest]
    fn test_mutation_through_reference() {
        clear_actor_registry();

        let id = Ustr::from("test-actor-mut");
        let actor = TestActor { id, value: 0 };
        register_actor(actor);

        let mut actor_ref = get_actor_unchecked::<TestActor>(&id);
        actor_ref.value = 999;
        drop(actor_ref);

        let actor_ref2 = get_actor_unchecked::<TestActor>(&id);
        assert_eq!(actor_ref2.value, 999);
    }

    #[rstest]
    fn test_try_get_returns_none_for_missing() {
        clear_actor_registry();

        let id = Ustr::from("nonexistent");
        let result = try_get_actor_unchecked::<TestActor>(&id);
        assert!(result.is_none());
    }

    #[rstest]
    fn test_try_get_returns_none_for_wrong_type() {
        #[derive(Debug)]
        struct OtherActor {
            id: Ustr,
        }

        impl Actor for OtherActor {
            fn id(&self) -> Ustr {
                self.id
            }

            fn handle(&mut self, _msg: &dyn Any) {}

            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        clear_actor_registry();

        let id = Ustr::from("other-actor");
        let actor = OtherActor { id };
        register_actor(actor);

        let result = try_get_actor_unchecked::<TestActor>(&id);
        assert!(result.is_none());
    }

    #[rstest]
    fn test_registry_is_thread_local() {
        clear_actor_registry();

        let id = Ustr::from("thread-local-actor");
        let actor = TestActor { id, value: 42 };
        register_actor(actor);

        assert!(actor_exists(&id));
        assert_eq!(actor_count(), 1);

        let visible_on_other_thread = std::thread::spawn(move || {
            // Each thread gets its own empty registry
            (actor_exists(&id), actor_count())
        })
        .join()
        .unwrap();

        assert!(!visible_on_other_thread.0);
        assert_eq!(visible_on_other_thread.1, 0);
    }

    #[rstest]
    fn test_actor_ref_survives_registry_removal() {
        clear_actor_registry();

        let id = Ustr::from("removable-actor");
        let actor = TestActor { id, value: 7 };
        register_actor(actor);
        assert_eq!(actor_count(), 1);

        let mut guard = get_actor_unchecked::<TestActor>(&id);

        with_actor_registry(|registry| {
            registry.remove(&id);
        });

        assert!(!actor_exists(&id));
        assert_eq!(actor_count(), 0);

        assert_eq!(guard.value, 7);
        guard.value = 99;
        assert_eq!(guard.value, 99);
    }

    #[rstest]
    fn test_deregister_actor_removes_only_requested_actor_and_retains_guard() {
        clear_actor_registry();

        let removed_id = Ustr::from("removed-actor");
        let retained_id = Ustr::from("retained-actor");
        register_actor(TestActor {
            id: removed_id,
            value: 7,
        });

        register_actor(TestActor {
            id: retained_id,
            value: 11,
        });

        let removed_guard = get_actor_unchecked::<TestActor>(&removed_id);

        deregister_actor(&removed_id);

        assert!(!actor_exists(&removed_id));
        assert!(actor_exists(&retained_id));
        assert_eq!(actor_count(), 1);
        assert_eq!(removed_guard.value, 7);
        assert_eq!(get_actor_unchecked::<TestActor>(&retained_id).value, 11);
    }

    #[rstest]
    fn test_actor_ref_survives_same_id_replacement() {
        clear_actor_registry();

        let id = Ustr::from("replaceable-actor");
        let actor_a = TestActor { id, value: 1 };
        register_actor(actor_a);

        let guard_a = get_actor_unchecked::<TestActor>(&id);
        assert_eq!(guard_a.value, 1);

        let actor_b = TestActor { id, value: 2 };
        register_actor(actor_b);

        // Old guard still sees actor A
        assert_eq!(guard_a.value, 1);

        // Fresh lookup sees actor B
        let guard_b = get_actor_unchecked::<TestActor>(&id);
        assert_eq!(guard_b.value, 2);
        assert_eq!(actor_count(), 1);
    }

    #[should_panic(expected = "Actor type mismatch")]
    #[rstest]
    fn test_get_actor_unchecked_panics_on_type_mismatch() {
        #[derive(Debug)]
        struct OtherActor {
            id: Ustr,
        }

        impl Actor for OtherActor {
            fn id(&self) -> Ustr {
                self.id
            }

            fn handle(&mut self, _msg: &dyn Any) {}

            fn as_any(&self) -> &dyn Any {
                self
            }
        }

        clear_actor_registry();

        let id = Ustr::from("typed-actor");
        let actor = OtherActor { id };
        register_actor(actor);

        let _guard = get_actor_unchecked::<TestActor>(&id);
    }

    #[derive(Debug)]
    struct OtherActor {
        id: Ustr,
    }

    impl Actor for OtherActor {
        fn id(&self) -> Ustr {
            self.id
        }

        fn handle(&mut self, _msg: &dyn Any) {}

        fn as_any(&self) -> &dyn Any {
            self
        }
    }

    #[rstest]
    #[case::queued(true)]
    #[case::synchronous(false)]
    fn test_actor_entry_step_holds_checked_access_only_under_queued_delivery(#[case] queued: bool) {
        clear_actor_registry();
        let id = Ustr::from("entry-actor");
        register_actor(TestActor { id, value: 3 });
        let queued_delivery = queued.then(QueuedCallbackScope::enter);

        let entry = ActorEntry::<TestActor>::find(&id).unwrap();
        deregister_actor(&id);

        let step = entry.step(|actor| {
            actor.value += 4;
            (actor.value, is_active())
        });

        let active_after_step = is_active();
        drop(queued_delivery);

        assert_eq!(step, Ok((7, queued)));
        assert!(!active_after_step);
    }

    #[rstest]
    fn test_actor_entry_read_allows_a_live_shared_reference() {
        clear_actor_registry();
        let id = Ustr::from("read-entry-actor");
        register_actor(TestActor { id, value: 3 });

        let entry = ActorEntry::<TestActor>::find(&id).unwrap();
        let holder = get_actor_unchecked::<TestActor>(&id);
        let shared: &TestActor = &holder;
        let read = entry.read(|actor| actor.value);

        assert_eq!((read, shared.value), (Ok(3), 3));
    }

    #[rstest]
    fn test_actor_entry_read_holds_checked_access_under_queued_delivery() {
        clear_actor_registry();
        let id = Ustr::from("checked-read-entry-actor");
        let allocation = register_actor(TestActor { id, value: 3 });
        let queued_delivery = QueuedCallbackScope::enter();

        let entry = ActorEntry::<TestActor>::find(&id).unwrap();
        let free = entry.read(|actor| (actor.value, is_active()));
        let guard = ActorGuard::<TestActor>::acquire(allocation).unwrap();
        let busy = entry.read(|actor| actor.value);
        drop(guard);
        drop(queued_delivery);

        assert_eq!(free, Ok((3, true)));
        assert_eq!(busy, Err(ActorAccessError::Busy));
    }

    #[rstest]
    fn test_actor_entry_step_reports_a_busy_actor_under_queued_delivery() {
        clear_actor_registry();
        let id = Ustr::from("busy-entry-actor");
        let allocation = register_actor(TestActor { id, value: 3 });
        let queued_delivery = QueuedCallbackScope::enter();

        let entry = ActorEntry::<TestActor>::find(&id).unwrap();
        let guard = ActorGuard::<TestActor>::acquire(allocation).unwrap();
        let mut entered = false;
        let busy = entry.step(|_| entered = true);
        drop(guard);
        let free = entry.step(|actor| actor.value);
        drop(queued_delivery);

        assert_eq!(busy, Err(ActorAccessError::Busy));
        assert!(!entered);
        assert_eq!(free, Ok(3));
    }

    #[rstest]
    fn test_actor_entry_reports_busy_during_synchronous_component_state_publication() {
        use std::cell::RefCell;

        use indexmap::IndexMap;
        use nautilus_core::{UUID4, UnixNanos};
        use nautilus_model::identifiers::{ComponentId, TraderId};

        use crate::{
            component::publish_component_state_changed,
            enums::ComponentState,
            messages::system::ComponentStateChanged,
            msgbus::{self, MessageBus, MessagingSwitchboard, ShareableMessageHandler},
        };

        clear_actor_registry();
        *msgbus::get_message_bus().borrow_mut() = MessageBus::default();
        let id = Ustr::from("sync-busy-entry-actor");
        let allocation = register_actor(TestActor { id, value: 3 });

        let observed = Rc::new(RefCell::new(Vec::new()));
        let observed_cb = observed.clone();
        let target_id = ComponentId::from("SyncBusyTarget-001");
        msgbus::subscribe_any(
            MessagingSwitchboard::component_state_changed_pattern(Some(target_id)),
            ShareableMessageHandler::from_typed(move |_: &ComponentStateChanged| {
                let entry = ActorEntry::<TestActor>::find(&id).unwrap();
                observed_cb.borrow_mut().push((
                    entry.step(|actor| actor.value),
                    entry.read(|actor| actor.value),
                ));
            }),
            None,
        );

        let event = ComponentStateChanged::new(
            TraderId::from("TRADER-001"),
            target_id.inner(),
            Ustr::from("TestActor"),
            ComponentState::Ready,
            IndexMap::new(),
            UUID4::new(),
            UnixNanos::default(),
            UnixNanos::default(),
        );

        let guard = ActorGuard::<TestActor>::acquire(allocation).unwrap();
        publish_component_state_changed(&event);
        drop(guard);

        publish_component_state_changed(&event);

        assert_eq!(
            *observed.borrow(),
            vec![
                (Err(ActorAccessError::Busy), Err(ActorAccessError::Busy)),
                (Ok(3), Ok(3)),
            ]
        );

        // Synchronous step and read mark the allocation active while running
        let entry = ActorEntry::<TestActor>::find(&id).unwrap();
        let address = Rc::as_ptr(&get_actor(&id).unwrap()).cast::<()>();
        assert_eq!(
            entry.step(|_| crate::component::is_active_component(address)),
            Ok(true)
        );
        assert_eq!(
            entry.read(|_| crate::component::is_active_component(address)),
            Ok(true)
        );
        assert!(!crate::component::is_active_component(address));
    }

    #[rstest]
    #[case::queued(true)]
    #[case::synchronous(false)]
    fn test_actor_entry_rejects_missing_and_mistyped_actors(#[case] queued: bool) {
        clear_actor_registry();
        let id = Ustr::from("typed-entry-actor");
        register_actor(TestActor { id, value: 3 });
        let queued_delivery = queued.then(QueuedCallbackScope::enter);

        let missing = ActorEntry::<TestActor>::find(&Ustr::from("absent-entry-actor"));
        let mistyped = ActorEntry::<OtherActor>::find(&id);
        let mut entered = false;
        let step = mistyped
            .as_ref()
            .map(|entry| entry.step(|_| entered = true));
        drop(queued_delivery);

        assert!(missing.is_none());
        assert!(!entered);

        // Queued delivery inspects the type under checked access, at the first step
        if queued {
            assert!(matches!(
                step,
                Some(Err(ActorAccessError::WrongType { .. }))
            ));
        } else {
            assert!(step.is_none());
        }
    }
}
