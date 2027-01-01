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

//! Checked allocation access for ordered callback dispatch.
//!
//! Under queued delivery, queued callbacks, synchronous entries, component lifecycle operations,
//! and Python facade methods acquire these guards. The lifecycle functions of the component
//! registry also keep their ID-based tracking. Unchecked actor references, raw handles, and
//! every access under synchronous delivery do not acquire them. Callers must prevent overlapping
//! access through those paths; allocation-level exclusion applies only between these checked
//! guards.
//!
//! Backtests select queued delivery during replay and finalization. See
//! `docs/developer_guide/callback_dispatch.md` for the runtime boundaries.

use std::{
    any::{Any, TypeId},
    cell::{RefCell, UnsafeCell},
    marker::PhantomData,
    ops::{Deref, DerefMut},
    rc::Rc,
};

use ahash::AHashSet;
#[cfg(test)]
use ustr::Ustr;

#[cfg(test)]
use super::registry::get_actor;
use super::{Actor, callbacks_queued};
use crate::component::{
    ActiveComponentGuard, ComponentAccessError, is_active_component, is_publishing_component_state,
};

thread_local! {
    static BORROWED: Rc<RefCell<BorrowedAllocations>> = Rc::default();
}

#[derive(Debug, Default)]
struct BorrowedAllocations {
    first: Option<*const ()>,
    others: AHashSet<*const ()>,
}

impl BorrowedAllocations {
    fn is_empty(&self) -> bool {
        self.first.is_none() && self.others.is_empty()
    }

    fn contains(&self, address: *const ()) -> bool {
        self.first == Some(address) || self.others.contains(&address)
    }

    fn insert(&mut self, address: *const ()) -> bool {
        if self.first == Some(address) {
            return false;
        }

        if self.is_empty() {
            self.first = Some(address);
            return true;
        }

        self.others.insert(address)
    }

    fn remove(&mut self, address: *const ()) {
        if self.first == Some(address) {
            self.first = None;
        } else {
            self.others.remove(&address);
        }
    }
}

pub(super) fn is_active() -> bool {
    BORROWED
        .try_with(|borrowed| !borrowed.borrow().is_empty())
        .unwrap_or(true)
}

pub(crate) fn is_allocation_borrowed(address: *const ()) -> bool {
    BORROWED
        .try_with(|borrowed| borrowed.borrow().contains(address))
        .unwrap_or(true)
}

pub(crate) fn is_component_busy_sync(address: *const ()) -> bool {
    is_publishing_component_state()
        && (is_allocation_borrowed(address) || is_active_component(address))
}

/// Marks an already-borrowed allocation address in `BORROWED` for the duration of a synchronous
/// publication so checked and guarded access paths reject aliasing reentry.
pub(crate) struct BorrowAddressGuard {
    address: *const (),
    inserted: bool,
    borrowed: Option<Rc<RefCell<BorrowedAllocations>>>,
}

impl BorrowAddressGuard {
    pub(crate) fn enter(address: *const ()) -> Self {
        match BORROWED.try_with(|borrowed| {
            let inserted = borrowed.borrow_mut().insert(address);
            (inserted, Rc::clone(borrowed))
        }) {
            Ok((inserted, borrowed)) => Self {
                address,
                inserted,
                borrowed: Some(borrowed),
            },
            Err(_) => Self {
                address,
                inserted: false,
                borrowed: None,
            },
        }
    }
}

impl Drop for BorrowAddressGuard {
    fn drop(&mut self) {
        if self.inserted
            && let Some(borrowed) = &self.borrowed
        {
            borrowed.borrow_mut().remove(self.address);
        }
    }
}

/// Owns an allocation and excludes other checked accesses to that allocation until it drops.
///
/// Retaining the `Rc` prevents address reuse while access is held.
#[derive(Debug)]
pub(crate) struct AllocationGuard<T: ?Sized> {
    allocation: Rc<UnsafeCell<T>>,
    borrowed: Rc<RefCell<BorrowedAllocations>>,
}

impl<T: ?Sized> AllocationGuard<T> {
    /// Returns a guard, or `None` when the allocation is busy or thread-local tracking has ended.
    pub(crate) fn acquire(allocation: Rc<UnsafeCell<T>>) -> Option<Self> {
        let address = Rc::as_ptr(&allocation).cast::<()>();
        BORROWED
            .try_with(|borrowed| {
                if !borrowed.borrow_mut().insert(address) {
                    return None;
                }

                Some(Self {
                    allocation,
                    borrowed: Rc::clone(borrowed),
                })
            })
            .ok()
            .flatten()
    }
}

impl<T: ?Sized> Deref for AllocationGuard<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: The guard retains the allocation and excludes competing checked access.
        // Callers must exclude overlapping access through paths that do not acquire these guards.
        unsafe { &*self.allocation.get() }
    }
}

impl<T: ?Sized> DerefMut for AllocationGuard<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: The guard retains the allocation and excludes competing checked access.
        // Callers must exclude overlapping access through paths that do not acquire these guards.
        unsafe { &mut *self.allocation.get() }
    }
}

impl<T: ?Sized> Drop for AllocationGuard<T> {
    fn drop(&mut self) {
        // Release before dropping the allocation, whose destructor may acquire other guards
        self.borrowed
            .borrow_mut()
            .remove(Rc::as_ptr(&self.allocation).cast::<()>());
    }
}

/// Owns checked access to an actor whose concrete type is verified under the allocation guard.
///
/// Verification uses `Any` directly because an actor can override `as_any`.
#[derive(Debug)]
pub(crate) struct ActorGuard<T: Actor> {
    allocation: AllocationGuard<dyn Actor>,
    marker: PhantomData<T>,
}

impl<T: Actor> ActorGuard<T> {
    /// Acquires access before type inspection, so busy access takes precedence over a wrong type.
    pub(crate) fn acquire(actor: Rc<UnsafeCell<dyn Actor>>) -> Result<Self, ActorAccessError> {
        let allocation = AllocationGuard::acquire(actor).ok_or(ActorAccessError::Busy)?;
        let actual_type = Any::type_id(&*allocation);
        let expected_type = TypeId::of::<T>();
        if actual_type != expected_type {
            return Err(ActorAccessError::WrongType {
                expected_type,
                actual_type,
            });
        }

        Ok(Self {
            allocation,
            marker: PhantomData,
        })
    }
}

impl<T: Actor> Deref for ActorGuard<T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: The allocation guard is held and the concrete type was verified on acquisition.
        // Callers must exclude overlapping access through paths that do not acquire these guards.
        unsafe { &*self.allocation.allocation.get().cast::<T>() }
    }
}

impl<T: Actor> DerefMut for ActorGuard<T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: The allocation guard is held and the concrete type was verified on acquisition.
        // Callers must exclude overlapping access through paths that do not acquire these guards.
        unsafe { &mut *self.allocation.allocation.get().cast::<T>() }
    }
}

/// Holds shared access to the state of a Python facade until it drops.
///
/// Under queued delivery the access holds the allocation guard, which excludes other checked
/// access to the allocation, including another facade access. Under synchronous delivery it
/// rejects access while the component is busy (for example during `ComponentStateChanged`
/// callbacks) and records active-component reentry; callers must still exclude other overlapping
/// access.
#[doc(hidden)]
#[derive(Debug)]
pub struct FacadeRef<'a, T> {
    allocation: &'a UnsafeCell<T>,
    _guard: Option<AllocationGuard<T>>,
    _active: Option<ActiveComponentGuard>,
}

impl<'a, T> FacadeRef<'a, T> {
    /// Acquires access to `allocation` for the facade that `resource` names.
    ///
    /// # Errors
    ///
    /// Returns an error if the allocation is busy under queued delivery or synchronous reentry.
    ///
    /// # Safety
    ///
    /// While this access is live, the caller must exclude overlapping access through paths that
    /// do not check allocation or synchronous active-component guards.
    pub unsafe fn acquire(
        allocation: &'a Rc<UnsafeCell<T>>,
        resource: &'static str,
    ) -> Result<Self, ComponentAccessError> {
        Self::checked(allocation).ok_or(ComponentAccessError::ReadConflict {
            resource,
            operation: FACADE_OPERATION,
        })
    }

    fn checked(allocation: &'a Rc<UnsafeCell<T>>) -> Option<Self> {
        let address = Rc::as_ptr(allocation).cast::<()>();

        let (guard, active) = if callbacks_queued() {
            (Some(AllocationGuard::acquire(Rc::clone(allocation))?), None)
        } else {
            if is_publishing_component_state() && is_allocation_borrowed(address) {
                return None;
            }

            (None, Some(ActiveComponentGuard::enter(address)))
        };

        Some(Self {
            allocation,
            _guard: guard,
            _active: active,
        })
    }
}

impl<T> Deref for FacadeRef<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        // SAFETY: The caller of `acquire` excludes conflicting access while this access is live,
        // and under queued delivery the allocation guard excludes competing checked access
        unsafe { &*self.allocation.get() }
    }
}

/// Holds exclusive access to the state of a Python facade until it drops.
///
/// Access follows [`FacadeRef`].
#[doc(hidden)]
#[derive(Debug)]
pub struct FacadeMut<'a, T>(FacadeRef<'a, T>);

impl<'a, T> FacadeMut<'a, T> {
    /// Acquires access to `allocation` for the facade that `resource` names.
    ///
    /// # Errors
    ///
    /// Returns an error if the allocation is busy under queued delivery or synchronous reentry.
    ///
    /// # Safety
    ///
    /// While this access is live, the caller must exclude overlapping access through paths that
    /// do not check allocation or synchronous active-component guards.
    pub unsafe fn acquire(
        allocation: &'a Rc<UnsafeCell<T>>,
        resource: &'static str,
    ) -> Result<Self, ComponentAccessError> {
        FacadeRef::checked(allocation)
            .map(Self)
            .ok_or(ComponentAccessError::WriteConflict {
                resource,
                operation: FACADE_OPERATION,
            })
    }
}

impl<T> Deref for FacadeMut<'_, T> {
    type Target = T;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl<T> DerefMut for FacadeMut<'_, T> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        // SAFETY: The caller of `acquire` excludes conflicting access while this access is live,
        // and under queued delivery the allocation guard excludes competing checked access
        unsafe { &mut *self.0.allocation.get() }
    }
}

const FACADE_OPERATION: &str = "a method call";

#[cfg(test)]
pub(crate) fn try_get_actor<T: Actor>(id: &Ustr) -> Result<ActorGuard<T>, ActorAccessError> {
    ActorGuard::acquire(get_actor(id).ok_or(ActorAccessError::Missing)?)
}

/// Failure to acquire checked access to a registered actor.
#[doc(hidden)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum ActorAccessError {
    /// No actor is registered under the ID.
    #[error("the actor is not registered")]
    Missing,
    /// Another access to the actor is active, or thread-local tracking has ended.
    #[error("the actor is busy")]
    Busy,
    /// The registered actor has another concrete type.
    #[error("the actor has another type: expected {expected_type:?}, found {actual_type:?}")]
    WrongType {
        /// The requested type.
        expected_type: TypeId,
        /// The type of the registered actor.
        actual_type: TypeId,
    },
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, panic::AssertUnwindSafe};

    use nautilus_model::identifiers::{ComponentId, TraderId};
    use rstest::rstest;

    use super::*;
    #[cfg(feature = "python")]
    use crate::{
        actor::DataActorConfig,
        clock::VirtualClock,
        component::get_component,
        python::actor::{PyDataActor, PyDataActorInner},
    };
    use crate::{
        actor::{
            QueuedCallbackScope,
            registry::{
                clear_actor_registry, deregister_actor, register_actor, with_actor_registry,
            },
        },
        cache::Cache,
        clock::Clock,
        component::{Component, register_component_actor},
        enums::{ComponentState, ComponentTrigger},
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

    impl Component for TestActor {
        fn component_id(&self) -> ComponentId {
            ComponentId::new(self.id.as_str())
        }

        fn state(&self) -> ComponentState {
            ComponentState::Ready
        }

        fn transition_state(&mut self, _trigger: ComponentTrigger) -> anyhow::Result<()> {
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
    }

    #[derive(Debug)]
    struct OtherActor;

    impl Actor for OtherActor {
        fn id(&self) -> Ustr {
            Ustr::from("other")
        }

        fn handle(&mut self, _msg: &dyn Any) {}

        fn as_any(&self) -> &dyn Any {
            &0_u8
        }
    }

    #[rstest]
    fn test_actor_type_uses_allocation_identity() {
        register_actor(OtherActor);
        let actor = try_get_actor::<OtherActor>(&Ustr::from("other")).unwrap();
        assert_eq!(actor.id(), Ustr::from("other"));
    }

    #[rstest]
    fn test_actor_access_distinguishes_missing_wrong_type_and_busy() {
        clear_actor_registry();
        let id = Ustr::from("checked-errors");
        assert_eq!(
            try_get_actor::<TestActor>(&id).unwrap_err(),
            ActorAccessError::Missing
        );
        register_actor(TestActor { id, value: 11 });
        assert_eq!(
            try_get_actor::<OtherActor>(&id).unwrap_err(),
            ActorAccessError::WrongType {
                expected_type: TypeId::of::<OtherActor>(),
                actual_type: TypeId::of::<TestActor>(),
            }
        );
        let mut actor = try_get_actor::<TestActor>(&id).unwrap();
        reject_nested_access(&mut actor);
        assert_eq!(actor.value, 29);
    }

    fn reject_nested_access(actor: &mut TestActor) {
        actor.value = 17;
        assert_eq!(
            try_get_actor::<TestActor>(&actor.id).unwrap_err(),
            ActorAccessError::Busy
        );
        assert_eq!(
            try_get_actor::<OtherActor>(&actor.id).unwrap_err(),
            ActorAccessError::Busy
        );
        actor.value = 29;
    }

    #[rstest]
    fn test_actor_and_component_views_share_access() {
        let id = Ustr::from("checked-component");
        let allocation = register_component_actor(TestActor { id, value: 31 });
        let component: Rc<UnsafeCell<dyn Component>> = allocation;
        let actor = try_get_actor::<TestActor>(&id).unwrap();
        assert!(AllocationGuard::acquire(component.clone()).is_none());
        drop(actor);
        let mut component_guard = AllocationGuard::acquire(component).unwrap();
        reject_nested_component_access(&mut *component_guard, id);
        assert_eq!(component_guard.state(), ComponentState::Ready);
        drop(component_guard);
        assert_eq!(try_get_actor::<TestActor>(&id).unwrap().value, 31);
    }

    #[allow(
        clippy::needless_pass_by_ref_mut,
        reason = "the protected mutable reference must remain live across the rejected lookup"
    )]
    fn reject_nested_component_access(component: &mut dyn Component, id: Ustr) {
        assert_eq!(component.component_id().inner(), id);
        assert_eq!(
            try_get_actor::<TestActor>(&id).unwrap_err(),
            ActorAccessError::Busy
        );
        assert_eq!(component.component_id().inner(), id);
    }

    #[rstest]
    fn test_removal_replacement_and_reregistration_preserve_access() {
        let id = Ustr::from("checked-registration");
        let alias = Ustr::from("checked-alias");
        let allocation = register_actor(TestActor { id, value: 37 });
        let mut actor = try_get_actor::<TestActor>(&id).unwrap();
        deregister_actor(&id);
        assert_eq!(
            try_get_actor::<TestActor>(&id).unwrap_err(),
            ActorAccessError::Missing
        );
        register_actor(TestActor { id, value: 41 });
        assert_eq!(try_get_actor::<TestActor>(&id).unwrap().value, 41);
        with_actor_registry(|registry| {
            registry.insert(id, allocation.clone());
            registry.insert(alias, allocation.clone());
        });

        assert_eq!(
            try_get_actor::<TestActor>(&id).unwrap_err(),
            ActorAccessError::Busy
        );
        assert_eq!(
            try_get_actor::<TestActor>(&alias).unwrap_err(),
            ActorAccessError::Busy
        );
        actor.value = 43;
        drop(actor);
        assert_eq!(try_get_actor::<TestActor>(&id).unwrap().value, 43);
    }

    #[rstest]
    fn test_guard_retains_allocation_after_registry_clear() {
        let id = Ustr::from("checked-lifetime");
        let allocation = register_actor(TestActor { id, value: 47 });
        let weak = Rc::downgrade(&allocation);
        let actor = try_get_actor::<TestActor>(&id).unwrap();
        drop(allocation);
        clear_actor_registry();
        assert_eq!(weak.strong_count(), 1);
        assert_eq!(actor.value, 47);
        drop(actor);
        assert_eq!(weak.strong_count(), 0);
    }

    #[rstest]
    fn test_unwind_releases_access() {
        let id = Ustr::from("checked-unwind");
        register_actor(TestActor { id, value: 53 });

        let result = std::panic::catch_unwind(|| {
            let mut actor = try_get_actor::<TestActor>(&id).unwrap();
            actor.value = 59;
            panic!("unwind checked access");
        });

        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"unwind checked access")
        );
        assert_eq!(try_get_actor::<TestActor>(&id).unwrap().value, 59);
    }

    #[rstest]
    fn test_allocation_guard_mutation_and_unwind() {
        let allocation = Rc::new(UnsafeCell::new(61));
        let result = std::panic::catch_unwind(AssertUnwindSafe(|| {
            let mut guard = AllocationGuard::acquire(allocation.clone()).unwrap();
            *guard = 67;
            assert!(AllocationGuard::acquire(allocation.clone()).is_none());
            panic!("unwind allocation access");
        }));

        assert_eq!(
            result.unwrap_err().downcast_ref::<&str>(),
            Some(&"unwind allocation access")
        );
        assert_eq!(*AllocationGuard::acquire(allocation).unwrap(), 67);
    }

    #[rstest]
    fn test_checked_access_can_drop_out_of_order() {
        let first = Rc::new(UnsafeCell::new(1));
        let second = Rc::new(UnsafeCell::new(2));
        let first_guard = AllocationGuard::acquire(first.clone()).unwrap();
        let second_guard = AllocationGuard::acquire(second.clone()).unwrap();

        assert!(AllocationGuard::acquire(second.clone()).is_none());
        drop(first_guard);
        assert!(is_active());
        assert!(AllocationGuard::acquire(second.clone()).is_none());

        let first_guard = AllocationGuard::acquire(first.clone()).unwrap();
        drop(second_guard);
        assert!(is_active());
        assert!(AllocationGuard::acquire(first).is_none());
        assert_eq!(*AllocationGuard::acquire(second).unwrap(), 2);
        drop(first_guard);
        assert!(!is_active());
    }

    #[derive(Debug)]
    struct ReentrantDrop {
        allocation: Rc<UnsafeCell<i32>>,
        observed: Rc<Cell<i32>>,
    }

    impl Drop for ReentrantDrop {
        fn drop(&mut self) {
            let guard = AllocationGuard::acquire(self.allocation.clone()).unwrap();
            self.observed.set(*guard);
        }
    }

    #[rstest]
    fn test_allocation_destructor_can_acquire_access() {
        let observed = Rc::new(Cell::new(0));

        let allocation = Rc::new(UnsafeCell::new(ReentrantDrop {
            allocation: Rc::new(UnsafeCell::new(71)),
            observed: observed.clone(),
        }));

        let guard = AllocationGuard::acquire(allocation).unwrap();
        drop(guard);
        assert_eq!(observed.get(), 71);
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn test_python_actor_registration_shares_facade_allocation_and_access() {
        pyo3::Python::initialize();
        pyo3::Python::attach(|py| {
            let id = Ustr::from("CHECKED-PY-ACTOR");

            let instance = pyo3::Bound::new(
                py,
                PyDataActor::new(Some(DataActorConfig {
                    actor_id: Some(id.as_str().into()),
                    ..Default::default()
                })),
            )
            .unwrap();

            {
                let mut facade = instance.borrow_mut();
                facade.set_python_instance(instance.as_any()).unwrap();
                let clock: Rc<RefCell<dyn Clock>> = Rc::new(RefCell::new(VirtualClock::new()));
                let cache = Rc::new(RefCell::new(Cache::default()));
                facade
                    .register(TraderId::from("TRADER-001"), clock, cache)
                    .unwrap();
            }

            instance.borrow().register_in_global_registries().unwrap();

            let facade_address =
                std::ptr::from_ref(&*instance.borrow().inner().unwrap()).cast::<()>();
            let actor = get_actor(&id).unwrap();
            let component = get_component(&id).unwrap();
            assert_eq!(Rc::as_ptr(&actor).cast::<()>(), facade_address);
            assert_eq!(Rc::as_ptr(&component).cast::<()>(), facade_address);

            let actor_guard = ActorGuard::<PyDataActorInner>::acquire(actor).unwrap();
            assert!(AllocationGuard::acquire(component.clone()).is_none());
            drop(actor_guard);
            let _component_guard = AllocationGuard::acquire(component).unwrap();
            assert_eq!(
                try_get_actor::<PyDataActorInner>(&id).unwrap_err(),
                ActorAccessError::Busy
            );
        });
    }

    #[rstest]
    #[case::queued(true)]
    #[case::synchronous(false)]
    fn test_facade_access_excludes_checked_access_under_queued_delivery(#[case] queued: bool) {
        let allocation = Rc::new(UnsafeCell::new(7_u32));

        let read_conflict = ComponentAccessError::ReadConflict {
            resource: "facade",
            operation: "a method call",
        };

        let write_conflict = ComponentAccessError::WriteConflict {
            resource: "facade",
            operation: "a method call",
        };

        let queued_delivery = queued.then(QueuedCallbackScope::enter);

        // SAFETY: No access is dereferenced while another is live
        let acquire_ref = || unsafe { FacadeRef::acquire(&allocation, "facade") };
        // SAFETY: No access is dereferenced while another is live
        let acquire_mut = || unsafe { FacadeMut::acquire(&allocation, "facade") };

        let compete = || {
            let read = acquire_ref().map(drop);
            let write = acquire_mut().map(drop);
            let guard = AllocationGuard::acquire(Rc::clone(&allocation)).is_some();
            (read, write, guard)
        };

        let held = acquire_ref().unwrap();
        let under_read = compete();
        drop(held);

        let mut access = acquire_mut().unwrap();
        let active_under_write =
            crate::component::is_active_component(Rc::as_ptr(&allocation).cast::<()>());
        *access += 1;
        let written = *access;
        let under_write = compete();
        drop(access);
        let active_after_drop =
            crate::component::is_active_component(Rc::as_ptr(&allocation).cast::<()>());
        let released = acquire_ref().map(|access| *access);

        drop(queued_delivery);

        let expected = if queued {
            (Err(read_conflict), Err(write_conflict), false)
        } else {
            (Ok(()), Ok(()), true)
        };

        assert_eq!(active_under_write, !queued);
        assert!(!active_after_drop);
        assert_eq!(under_read, expected);
        assert_eq!(under_write, expected);
        assert_eq!(written, 8);
        assert_eq!(released, Ok(8));
    }
}
