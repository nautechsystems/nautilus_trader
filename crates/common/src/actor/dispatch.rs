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

//! Callback accounting, publication order, and causal context for queued delivery.

#![cfg_attr(
    not(feature = "live"),
    allow(
        dead_code,
        reason = "only the live runner transfers command contexts between threads"
    )
)]

use std::{
    any::{Any, TypeId},
    cell::{Cell, RefCell},
    collections::VecDeque,
    ptr::NonNull,
    rc::Rc,
    sync::mpsc,
    thread::{self, ThreadId},
};

use ahash::AHashMap;
use nautilus_model::data::CustomData;

use crate::signal::Signal;

const MAX_PENDING: usize = 65_536;
const MAX_KNOWN_BYTES: usize = 128 * 1024 * 1024;
const MAX_CHAIN: usize = 1_048_576;
const CHAIN_BYTES: usize = size_of::<Chain>() + 2 * size_of::<usize>();
const SLOT_BYTES: usize = size_of::<Slot>() + 2 * size_of::<usize>();

thread_local! {
    static COMMAND_CONTEXTS: RefCell<Option<CommandContexts>> = const { RefCell::new(None) };
    static DISPATCH: RefCell<Dispatcher> = RefCell::new(Dispatcher::default());
    static QUEUED: Cell<bool> = const { Cell::new(false) };
    static SHARED_ACTIVE: Cell<bool> = const { Cell::new(false) };
    static SHARED: RefCell<SharedState> = const { RefCell::new(SharedState::new()) };
}

struct SharedState {
    shared: Option<SharedPublication>,
    saved_shared: Vec<SharedPublication>,
}

impl SharedState {
    const fn new() -> Self {
        Self {
            shared: None,
            saved_shared: Vec::new(),
        }
    }
}

#[inline]
pub(super) fn has_shared_publication() -> bool {
    SHARED_ACTIVE.try_with(Cell::get).unwrap_or(false)
}

#[inline]
fn set_shared_active(active: bool) {
    let _ = SHARED_ACTIVE.try_with(|flag| flag.set(active));
}

/// A callback admission, delivery, or boundary failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum DispatchError {
    #[error("Callback storage limit exceeded")]
    Overflow,
    #[error("Invalid callback destination")]
    InvalidDestination,
    #[error("Callback publication sequence exhausted")]
    SequenceExhausted,
    #[error("Callback publication unwound")]
    PublicationUnwound,
    #[error("Callback delivery unwound")]
    DeliveryUnwound,
    #[error("Callback runtime unwound")]
    RuntimeUnwound,
    #[error("Callback chain delivery limit exceeded")]
    Runaway,
    #[error("Callback delivery stalled at a safe boundary")]
    Stalled,
    #[error("Callback work or access is still active")]
    Active,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct DrainResult {
    pub(super) status: DrainStatus,
    pub(super) delivered: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DrainStatus {
    Empty,
    BudgetExhausted,
    Deferred,
    Reserved,
    Busy,
}

pub(crate) struct PublicationScope {
    active: bool,
    saved_shared: bool,
    previous: Option<u64>,
    previous_chain: Option<Rc<Chain>>,
    marker: std::marker::PhantomData<Rc<()>>,
}

#[must_use]
pub(crate) struct SharedGuard<'a> {
    scope: Option<&'a mut PublicationScope>,
    marker: std::marker::PhantomData<(&'a (), Rc<()>)>,
}

impl SharedGuard<'_> {
    const fn inactive() -> Self {
        Self {
            scope: None,
            marker: std::marker::PhantomData,
        }
    }
}

impl Drop for SharedGuard<'_> {
    #[inline]
    fn drop(&mut self) {
        if self.scope.is_some() {
            clear_shared_slot();
        }
    }
}

#[inline(never)]
fn clear_shared_slot() {
    set_shared_active(false);
    let dropped = SHARED
        .try_with(|state| {
            let mut state = state.borrow_mut();
            state.shared.take().and_then(|shared| shared.payload)
        })
        .ok()
        .flatten();
    drop(dropped);
}

#[cold]
fn save_shared() -> bool {
    set_shared_active(false);
    SHARED
        .try_with(|state| {
            let mut state = state.borrow_mut();
            if let Some(shared) = state.shared.take() {
                state.saved_shared.push(shared);
                true
            } else {
                false
            }
        })
        .unwrap_or(false)
}

#[cold]
fn restore_shared(saved_shared: bool) {
    let (active, dropped) = SHARED
        .try_with(|state| {
            let mut state = state.borrow_mut();
            let previous = if saved_shared {
                state.saved_shared.pop()
            } else {
                None
            };
            let active = previous.is_some();
            let old = std::mem::replace(&mut state.shared, previous);
            (active, old.and_then(|shared| shared.payload))
        })
        .unwrap_or((false, None));
    set_shared_active(active);
    drop(dropped);
}

impl PublicationScope {
    pub(crate) fn enter() -> Self {
        let previous = DISPATCH.try_with(|state| {
            let mut state = state.borrow_mut();
            let ordinal = state.sequence();
            state.depth += 1;
            let previous_chain = state.current.clone();

            (
                std::mem::replace(&mut state.publication, ordinal),
                previous_chain,
            )
        });

        let active = previous.is_ok();
        let (previous, previous_chain) = previous.unwrap_or_default();
        let saved_shared = if active && has_shared_publication() {
            save_shared()
        } else {
            false
        };

        Self {
            active,
            saved_shared,
            previous,
            previous_chain,
            marker: std::marker::PhantomData,
        }
    }

    #[cfg(test)]
    fn share<'a, T: 'static>(&'a mut self, payload: &'a T) -> SharedGuard<'a> {
        self.set_shared(NonNull::from(payload).cast::<()>(), TypeId::of::<T>())
    }

    #[inline]
    pub(crate) fn share_if<'a, T: 'static>(
        &'a mut self,
        payload: &'a T,
        predicate: impl FnOnce(&T) -> bool,
    ) -> SharedGuard<'a> {
        if !self.active || !queued() || !predicate(payload) {
            return SharedGuard::inactive();
        }

        self.set_shared(NonNull::from(payload).cast::<()>(), TypeId::of::<T>())
    }

    #[inline]
    pub(crate) fn share_any<'a>(&'a mut self, payload: &'a dyn Any) -> SharedGuard<'a> {
        if !self.active || !queued() {
            return SharedGuard::inactive();
        }

        let type_id = payload.type_id();

        if type_id == TypeId::of::<CustomData>() {
            if let Some(data) = payload.downcast_ref::<CustomData>() {
                // Signals are published inside CustomData and unwrapped by signal subscribers
                if let Some(signal) = data.data.as_any().downcast_ref::<Signal>()
                    && signal.value.capacity() > 0
                {
                    return self
                        .set_shared(NonNull::from(signal).cast::<()>(), TypeId::of::<Signal>());
                }

                return self.set_shared(NonNull::from(data).cast::<()>(), type_id);
            }
        } else if type_id == TypeId::of::<Signal>()
            && let Some(signal) = payload.downcast_ref::<Signal>()
            && signal.value.capacity() > 0
        {
            return self.set_shared(NonNull::from(signal).cast::<()>(), type_id);
        }

        SharedGuard::inactive()
    }

    fn set_shared(&mut self, ptr: NonNull<()>, type_id: TypeId) -> SharedGuard<'_> {
        if !self.active || !queued() {
            return SharedGuard::inactive();
        }

        let replaced = SHARED
            .try_with(|state| {
                let mut state = state.borrow_mut();
                debug_assert!(state.shared.is_none());
                set_shared_active(true);
                state
                    .shared
                    .replace(SharedPublication {
                        ptr,
                        type_id,
                        payload: None,
                    })
                    .and_then(|shared| shared.payload)
            })
            .ok();
        let active = replaced.is_some();
        drop(replaced);

        SharedGuard {
            scope: active.then_some(self),
            marker: std::marker::PhantomData,
        }
    }
}

impl Drop for PublicationScope {
    fn drop(&mut self) {
        if self.active {
            let _ = DISPATCH.try_with(|state| {
                let mut state = state.borrow_mut();
                state.publication = self.previous;
                state.depth -= 1;
                if (state.depth == 0 && state.chain_depth == 0) || self.previous_chain.is_some() {
                    state.current = self.previous_chain.take();
                }

                if std::thread::panicking() {
                    state.fail(DispatchError::PublicationUnwound);
                }
            });

            if self.saved_shared || has_shared_publication() {
                restore_shared(self.saved_shared);
            }
        }
    }
}

// Reserve before constructing owned captures; committing never rejects transferred ownership
pub(super) fn reserve<T: 'static>(heap_bytes: usize) -> Option<Admission<T>> {
    DISPATCH
        .try_with(|state| admit_slot(&mut state.borrow_mut(), heap_bytes, Some(0)))
        .ok()
        .flatten()
}

fn admit_slot<T: 'static>(
    state: &mut Dispatcher,
    heap_bytes: usize,
    extra_bytes: Option<usize>,
) -> Option<Admission<T>> {
    if state.error.is_some() || state.clearing {
        return None;
    }

    let reusable = state.can_reuse_storage();

    let chain = state.chain_with_storage(reusable)?;
    let idle_slot = if reusable {
        state.idle_slot.take()
    } else {
        None
    };

    let slot_bytes = heap_bytes
        .checked_add(size_of::<Delivery<T>>())
        .and_then(|bytes| bytes.checked_add(SLOT_BYTES));
    let total_bytes = slot_bytes.and_then(|bytes| bytes.checked_add(extra_bytes?));
    let (total_bytes, capacity) = state.plan_admission(total_bytes)?;
    let slot_bytes = slot_bytes?;
    let publication = match state.publication {
        Some(value) => value,
        None => state.sequence()?,
    };

    let key = (publication, state.sequence()?);
    state.reserve_pending(total_bytes, capacity)?;

    let accounting = state.accounting.clone();
    accounting.count.set(accounting.count.get() + 1);
    accounting.bytes.set(accounting.bytes.get() + total_bytes);
    accounting
        .reservations
        .set(accounting.reservations.get() + 1);

    let slot = if let Some(mut idle_slot) = idle_slot {
        let idle = Rc::get_mut(&mut idle_slot).expect("idle slot is uniquely owned");
        idle.chain = Some(chain);
        idle.bytes = slot_bytes;
        idle.accounting = accounting;
        idle_slot
    } else {
        Rc::new(Slot {
            chain: Some(chain),
            accounting,
            state: RefCell::new(SlotState::Reserved),
            repeat: Cell::new(false),
            bytes: slot_bytes,
        })
    };

    state.insert_pending(key, slot.clone());
    Some(Admission {
        slot,
        marker: std::marker::PhantomData,
    })
}

pub(super) enum SharedAdmission<T, E> {
    Admitted(Admission<T>, SharedSlot<E>),
    FallbackOwned(Option<usize>),
    Rejected,
}

pub(super) enum SharedSlot<E> {
    Cached(Rc<SharedPayload<E>>),
    Reserved(SharedReservation<E>),
}

struct SharedCharge {
    accounting: Rc<Accounting>,
    bytes: usize,
}

impl Drop for SharedCharge {
    fn drop(&mut self) {
        self.accounting
            .bytes
            .set(self.accounting.bytes.get() - self.bytes);
    }
}

pub(super) struct SharedPayload<E> {
    // Field drop order destroys `payload` before `_charge` returns its bytes
    payload: E,
    _charge: SharedCharge,
}

impl<E> SharedPayload<E> {
    pub(super) fn get(&self) -> &E {
        &self.payload
    }
}

pub(super) struct SharedReservation<E> {
    ptr: NonNull<()>,
    charge: SharedCharge,
    marker: std::marker::PhantomData<E>,
}

impl<E: 'static> SharedReservation<E> {
    pub(super) fn commit(self, payload: E) -> Rc<SharedPayload<E>> {
        let shared = Rc::new(SharedPayload {
            payload,
            _charge: self.charge,
        });

        let _ = SHARED.try_with(|state| {
            let mut state = state.borrow_mut();
            if let Some(active) = state.shared.as_mut()
                && active.ptr == self.ptr
                && active.type_id == TypeId::of::<E>()
                && active.payload.is_none()
            {
                active.payload = Some(Rc::clone(&shared) as Rc<dyn Any>);
            }
        });

        shared
    }
}

pub(super) fn reserve_shared<SharedT: 'static, E: 'static>(
    event: &E,
    heap_bytes: impl FnOnce() -> usize,
) -> SharedAdmission<SharedT, E> {
    let ptr = NonNull::from(event).cast::<()>();
    let type_id = TypeId::of::<E>();

    DISPATCH
        .try_with(|state| {
            let mut state = state.borrow_mut();
            if state.error.is_some() || state.clearing {
                return SharedAdmission::Rejected;
            }

            SHARED
                .try_with(|shared| {
                    let mut shared = shared.borrow_mut();
                    let Some(active) = shared.shared.as_ref() else {
                        return SharedAdmission::FallbackOwned(None);
                    };

                    if active.ptr != ptr || active.type_id != type_id {
                        return SharedAdmission::FallbackOwned(None);
                    }

                    let cached = active.payload.is_some();
                    let extra_bytes = if cached {
                        Some(0)
                    } else {
                        let heap_bytes = heap_bytes();
                        if heap_bytes == 0 {
                            shared.shared = None;
                            set_shared_active(false);
                            return SharedAdmission::FallbackOwned(Some(0));
                        }

                        heap_bytes
                            .checked_add(size_of::<SharedPayload<E>>())
                            .and_then(|bytes| bytes.checked_add(2 * size_of::<usize>()))
                    };

                    let Some(admission) = admit_slot::<SharedT>(&mut state, 0, extra_bytes) else {
                        return SharedAdmission::Rejected;
                    };

                    let slot = if cached {
                        let payload = shared
                            .shared
                            .as_ref()
                            .and_then(|active| active.payload.as_ref())
                            .expect("shared publication payload exists");
                        let payload = Rc::clone(payload)
                            .downcast::<SharedPayload<E>>()
                            .expect("shared publication payload matches TypeId");
                        SharedSlot::Cached(payload)
                    } else {
                        SharedSlot::Reserved(SharedReservation {
                            ptr,
                            charge: SharedCharge {
                                accounting: Rc::clone(&state.accounting),
                                bytes: extra_bytes.expect("admitted shared bytes"),
                            },
                            marker: std::marker::PhantomData,
                        })
                    };

                    SharedAdmission::Admitted(admission, slot)
                })
                .unwrap_or(SharedAdmission::FallbackOwned(None))
        })
        .unwrap_or(SharedAdmission::Rejected)
}

pub(super) struct Admission<T> {
    slot: Rc<Slot>,
    marker: std::marker::PhantomData<T>,
}

impl<T: 'static> Admission<T> {
    pub(super) fn commit(self, value: T, run: fn(&mut T) -> bool) {
        let delivery = Box::new(Delivery { value, run });
        *self.slot.state.borrow_mut() = SlotState::Ready(delivery);
    }
}

impl<T> Drop for Admission<T> {
    fn drop(&mut self) {
        let mut state = self.slot.state.borrow_mut();
        if matches!(*state, SlotState::Reserved) {
            *state = SlotState::Cancelled;
        }

        self.slot
            .accounting
            .reservations
            .set(self.slot.accounting.reservations.get() - 1);
    }
}

// Callers must release enclosing component, engine, and cache borrows before entering
pub(super) fn drain_at_boundary(budget: usize) -> Result<DrainResult, DispatchError> {
    drain_at_boundary_with_start(budget, || {})
}

#[inline]
pub(super) fn boundary_is_idle() -> bool {
    DISPATCH
        .try_with(|state| {
            state
                .try_borrow_mut()
                .is_ok_and(|state| matches!(state.drain_entry(), Ok(Some(DrainStatus::Empty))))
        })
        .unwrap_or(false)
}

pub(super) fn drain_at_boundary_with_start(
    budget: usize,
    start: impl FnOnce(),
) -> Result<DrainResult, DispatchError> {
    let result = drain_with_start(budget, start)?;
    match result.status {
        DrainStatus::Deferred | DrainStatus::Reserved => Err(DispatchError::Active),
        DrainStatus::Busy => {
            record_failure(DispatchError::Stalled);
            Err(DispatchError::Stalled)
        }
        DrainStatus::Empty | DrainStatus::BudgetExhausted => Ok(result),
    }
}

#[cfg(test)]
pub(super) fn drain(budget: usize) -> Result<DrainResult, DispatchError> {
    drain_with_start(budget, || {})
}

fn drain_with_start(budget: usize, start: impl FnOnce()) -> Result<DrainResult, DispatchError> {
    let status = DISPATCH
        .try_with(|state| {
            let mut state = state.borrow_mut();
            let status = state.drain_entry()?;
            if status.is_none() {
                state.draining = true;
            }

            Ok(status)
        })
        .unwrap_or(Ok(Some(DrainStatus::Deferred)));

    match status {
        Ok(None) => drain_pending(budget, start),
        Ok(Some(status)) => {
            if status != DrainStatus::Empty {
                start();
            }

            Ok(DrainResult {
                status,
                delivered: 0,
            })
        }
        Err(e) => {
            start();
            Err(e)
        }
    }
}

// Keep the delivery loop's stack frame off the idle path
#[inline(never)]
fn drain_pending(budget: usize, start: impl FnOnce()) -> Result<DrainResult, DispatchError> {
    let _scope = DrainScope;
    start();

    let mut delivered = 0;
    let mut processed = 0;
    let mut status = DrainStatus::BudgetExhausted;

    while processed < budget {
        let slot = DISPATCH.with_borrow_mut(|state| {
            state.check_failure()?;

            Ok(state.pending.front().map(|(_, slot)| slot.clone()))
        })?;

        let Some(slot) = slot else {
            break;
        };

        let _chain = ChainScope::enter(Some(slot.chain().clone()));
        let pending = std::mem::replace(&mut *slot.state.borrow_mut(), SlotState::Reserved);
        let mut retire = true;

        match pending {
            SlotState::Reserved => {
                status = DrainStatus::Reserved;
                break;
            }
            SlotState::Cancelled => {}
            SlotState::Ready(mut delivery) => {
                if slot.chain().delivered.get() >= MAX_CHAIN {
                    *slot.state.borrow_mut() = SlotState::Ready(delivery);
                    record_failure(DispatchError::Runaway);
                    return Err(DispatchError::Runaway);
                }

                if !delivery.run() {
                    *slot.state.borrow_mut() = SlotState::Ready(delivery);
                    status = DrainStatus::Busy;
                    break;
                }

                if slot.repeat.replace(false) {
                    *slot.state.borrow_mut() = SlotState::Ready(delivery);
                    retire = false;
                } else {
                    // Callback-local guards end before the owned capture is destroyed
                    drop(delivery);
                }
                delivered += 1;
                slot.chain().delivered.set(slot.chain().delivered.get() + 1);
            }
        }

        processed += 1;
        drop(slot);

        if retire {
            let removed = DISPATCH.with_borrow_mut(Dispatcher::retire);
            drop(removed);
        }
    }

    DISPATCH.with_borrow_mut(|state| {
        state.check_failure()?;

        Ok(DrainResult {
            status: if state.pending.is_empty() {
                DrainStatus::Empty
            } else {
                status
            },
            delivered,
        })
    })
}

// Keeps the running callback at the head of the queue for another budgeted delivery
pub(super) fn repeat_current() {
    DISPATCH.with_borrow(|state| {
        debug_assert!(state.draining);
        let (_, slot) = state.pending.front().expect("callback is running");
        debug_assert!(matches!(*slot.state.borrow(), SlotState::Reserved));
        slot.repeat.set(true);
    });
}

pub(super) fn record_failure(error: DispatchError) {
    let _ = DISPATCH.try_with(|state| state.borrow_mut().fail(error));
}

pub(super) fn failure() -> Option<DispatchError> {
    DISPATCH
        .try_with(|state| state.borrow().error)
        .ok()
        .flatten()
}

/// Returns the ordinal of the publication being delivered, the order of the callbacks it queues.
pub(super) fn publication() -> Option<u64> {
    DISPATCH
        .try_with(|state| state.try_borrow().ok().and_then(|state| state.publication))
        .ok()
        .flatten()
}

pub(super) fn queued() -> bool {
    QUEUED.try_with(Cell::get).unwrap_or(false)
}

pub(super) fn set_queued(queued: bool) {
    let _ = QUEUED.try_with(|state| state.set(queued));
}

#[cfg(test)]
pub(super) fn has_pending() -> bool {
    collect_command_contexts();

    DISPATCH
        .try_with(|state| {
            let state = state.borrow();
            state.accounting.count.get() != 0
                || state.accounting.contexts.get() != 0
                || state.error.is_some()
        })
        .unwrap_or(false)
}

pub(super) fn clear() -> Result<(), DispatchError> {
    collect_command_contexts();

    let previous = DISPATCH
        .try_with(|state| {
            let mut state = state.borrow_mut();
            if state.clearing {
                return Ok(None);
            }

            if state.current.is_some()
                || state.draining
                || state.depth != 0
                || state.chain_depth != 0
                || state.accounting.contexts.get() != 0
                || state.accounting.reservations.get() != 0
                || state.accounting.count.get() != state.pending.len()
                || super::access::is_active()
            {
                return Err(DispatchError::Active);
            }

            let previous = std::mem::take(&mut *state);
            state.clearing = true;
            debug_assert!(!has_shared_publication());
            Ok(Some(previous))
        })
        .unwrap_or(Ok(None))?;

    if let Some(mut previous) = previous {
        let _scope = ClearScope;

        let pending = if previous.pending.capacity() >= MAX_PENDING {
            let mut pending = std::mem::take(&mut previous.pending);
            pending.clear();
            Some(pending)
        } else {
            None
        };

        drop(previous);

        if let Some(pending) = pending {
            DISPATCH.with_borrow_mut(|state| state.pending = pending);
        }
    }

    Ok(())
}

trait Callback {
    fn run(&mut self) -> bool;
}

struct Delivery<T> {
    value: T,
    run: fn(&mut T) -> bool,
}

impl<T> Callback for Delivery<T> {
    fn run(&mut self) -> bool {
        (self.run)(&mut self.value)
    }
}

enum SlotState {
    Reserved,
    Cancelled,
    Ready(Box<dyn Callback>),
}

struct Slot {
    chain: Option<Rc<Chain>>,
    accounting: Rc<Accounting>,
    state: RefCell<SlotState>,
    repeat: Cell<bool>,
    bytes: usize,
}

impl Slot {
    fn chain(&self) -> &Rc<Chain> {
        self.chain.as_ref().expect("active slot has a root")
    }

    fn release(&mut self) {
        let Some(chain) = self.chain.take() else {
            return;
        };

        // Drop captures before returning their charge
        let pending = std::mem::replace(self.state.get_mut(), SlotState::Reserved);
        drop(pending);
        self.accounting.count.set(self.accounting.count.get() - 1);
        self.accounting
            .bytes
            .set(self.accounting.bytes.get() - self.bytes);
        drop(chain);
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.release();
    }
}

#[derive(Default)]
struct Accounting {
    count: Cell<usize>,
    bytes: Cell<usize>,
    reservations: Cell<usize>,
    contexts: Cell<usize>,
}

struct SharedPublication {
    ptr: NonNull<()>,
    type_id: TypeId,
    payload: Option<Rc<dyn Any>>,
}

#[derive(Default)]
struct Dispatcher {
    pending: VecDeque<((u64, u64), Rc<Slot>)>,
    idle_slot: Option<Rc<Slot>>,
    idle_root: Option<Rc<Chain>>,
    accounting: Rc<Accounting>,
    sequence: u64,
    publication: Option<u64>,
    depth: usize,
    chain_depth: usize,
    draining: bool,
    clearing: bool,
    current: Option<Rc<Chain>>,
    error: Option<DispatchError>,
}

impl Dispatcher {
    fn can_reuse_storage(&mut self) -> bool {
        !self.draining
            && self.pending.is_empty()
            && self.current.is_none()
            && self
                .idle_root
                .as_mut()
                .is_none_or(|root| Rc::get_mut(root).is_some())
    }

    fn chain(&mut self) -> Option<Rc<Chain>> {
        self.chain_with_storage(false)
    }

    fn chain_with_storage(&mut self, reusable: bool) -> Option<Rc<Chain>> {
        if self.error.is_some() || self.clearing {
            return None;
        }

        if let Some(chain) = &self.current {
            return Some(chain.clone());
        }

        if reusable
            && self.accounting.count.get() < MAX_PENDING
            && let Some(root) = self.idle_root.as_mut()
            && let Some(unique) = Rc::get_mut(root)
        {
            unique.delivered.set(0);
            let root = root.clone();
            if self.depth != 0 || self.chain_depth != 0 {
                self.current = Some(root.clone());
            }

            return Some(root);
        }

        if !self.fits(CHAIN_BYTES, self.pending.capacity()) {
            self.fail(DispatchError::Overflow);
            return None;
        }

        self.accounting
            .bytes
            .set(self.accounting.bytes.get() + CHAIN_BYTES);

        let chain = Rc::new(Chain {
            delivered: Cell::new(0),
            accounting: self.accounting.clone(),
        });

        if reusable && self.idle_root.is_none() {
            self.idle_root = Some(chain.clone());
        }

        if self.depth != 0 || self.chain_depth != 0 {
            self.current = Some(chain.clone());
        }

        Some(chain)
    }

    fn insert_pending(&mut self, key: (u64, u64), slot: Rc<Slot>) {
        match self.pending.back() {
            // Keep the ring position stable across an empty-queue insert and pop
            None => self.pending.push_front((key, slot)),
            Some((last, _)) if last < &key => self.pending.push_back((key, slot)),
            Some(_) => {
                let position = self.pending.partition_point(|(queued, _)| queued < &key);
                self.pending.insert(position, (key, slot));
            }
        }
    }

    fn retire(&mut self) -> Option<((u64, u64), Rc<Slot>)> {
        let mut removed = self.pending.pop_front()?;

        if self.idle_slot.is_none()
            && let Some(slot) = Rc::get_mut(&mut removed.1)
        {
            debug_assert!(matches!(*slot.state.borrow(), SlotState::Reserved));
            slot.release();
            self.idle_slot = Some(removed.1);
            return None;
        }

        Some(removed)
    }

    fn plan_admission(&mut self, bytes: Option<usize>) -> Option<(usize, usize)> {
        let capacity = self.pending.capacity();
        let capacity = if capacity >= MAX_PENDING {
            capacity
        } else if queued() {
            MAX_PENDING
        } else {
            capacity.max(self.pending.len() + 1)
        };

        if let Some(bytes) = bytes.filter(|bytes| self.fits(*bytes, capacity)) {
            Some((bytes, capacity))
        } else {
            self.fail(DispatchError::Overflow);
            None
        }
    }

    fn reserve_pending(&mut self, bytes: usize, capacity: usize) -> Option<()> {
        if capacity > self.pending.capacity()
            && (self
                .pending
                .try_reserve_exact(capacity - self.pending.len())
                .is_err()
                || !self.fits(bytes, self.pending.capacity()))
        {
            self.fail(DispatchError::Overflow);
            return None;
        }

        Some(())
    }

    fn sequence(&mut self) -> Option<u64> {
        if let Some(value) = self.sequence.checked_add(1) {
            self.sequence = value;
            Some(value)
        } else {
            self.fail(DispatchError::SequenceExhausted);
            None
        }
    }

    fn fits(&mut self, bytes: usize, capacity: usize) -> bool {
        if self.has_capacity(bytes, capacity) {
            return true;
        }

        if self.accounting.count.get() >= MAX_PENDING {
            return false;
        }

        self.idle_slot = None;

        if self
            .idle_root
            .as_ref()
            .is_some_and(|root| Rc::strong_count(root) == 1)
        {
            self.idle_root = None;
        }

        self.has_capacity(bytes, capacity)
    }

    fn has_capacity(&self, bytes: usize, capacity: usize) -> bool {
        self.accounting.count.get() < MAX_PENDING
            && bytes
                <= MAX_KNOWN_BYTES.saturating_sub(
                    self.accounting
                        .bytes
                        .get()
                        .saturating_add(
                            capacity.saturating_mul(size_of::<((u64, u64), Rc<Slot>)>()),
                        )
                        .saturating_add(usize::from(self.idle_slot.is_some()) * SLOT_BYTES),
                )
    }

    fn drain_entry(&self) -> Result<Option<DrainStatus>, DispatchError> {
        self.check_failure()?;

        if self.draining || self.clearing || self.depth != 0 || super::access::is_active() {
            return Ok(Some(DrainStatus::Deferred));
        }

        // Keep the guard's failure tracking when called during unwinding
        if self.pending.is_empty() && !std::thread::panicking() {
            return Ok(Some(DrainStatus::Empty));
        }

        Ok(None)
    }

    fn check_failure(&self) -> Result<(), DispatchError> {
        self.error.map_or(Ok(()), Err)
    }

    fn fail(&mut self, error: DispatchError) {
        if self.error.is_none() {
            self.error = Some(error);
        }
    }
}

struct Chain {
    delivered: Cell<usize>,
    accounting: Rc<Accounting>,
}

impl Drop for Chain {
    fn drop(&mut self) {
        self.accounting
            .bytes
            .set(self.accounting.bytes.get() - CHAIN_BYTES);
    }
}

pub(crate) struct ChainContext {
    chain: Option<Rc<Chain>>,
}

impl ChainContext {
    pub(crate) const fn independent() -> Self {
        Self { chain: None }
    }

    pub(crate) fn capture() -> Self {
        let chain = DISPATCH
            .try_with(|state| {
                let mut state = state.borrow_mut();
                let chain = state.current.clone().or_else(|| {
                    if state.depth != 0 || state.chain_depth != 0 {
                        state.chain()
                    } else {
                        None
                    }
                });

                if let Some(chain) = &chain {
                    chain
                        .accounting
                        .contexts
                        .set(chain.accounting.contexts.get() + 1);
                }

                chain
            })
            .ok()
            .flatten();

        Self { chain }
    }

    pub(crate) fn with_chain<T>(&self, run: impl FnOnce() -> T) -> T {
        let _scope = ChainScope::enter(self.chain.clone());
        run()
    }
}

impl Drop for ChainContext {
    fn drop(&mut self) {
        if let Some(chain) = &self.chain {
            chain
                .accounting
                .contexts
                .set(chain.accounting.contexts.get() - 1);
        }
    }
}

#[derive(Debug)]
pub(crate) struct SendChainContext {
    id: u64,
    owner: ThreadId,
    released: mpsc::Sender<u64>,
}

impl SendChainContext {
    pub(crate) fn capture() -> Option<Self> {
        collect_command_contexts();
        let context = ChainContext::capture();
        context.chain.as_ref()?;

        COMMAND_CONTEXTS
            .try_with(|contexts| {
                let mut contexts = contexts.borrow_mut();
                let contexts = contexts.get_or_insert_with(CommandContexts::default);
                contexts.next = contexts
                    .next
                    .checked_add(1)
                    .expect("command context IDs exhausted");
                let id = contexts.next;
                contexts.pending.insert(id, context);

                Self {
                    id,
                    owner: thread::current().id(),
                    released: contexts.released.clone(),
                }
            })
            .ok()
    }

    pub(crate) fn take(&self) -> Option<ChainContext> {
        assert_eq!(
            self.owner,
            thread::current().id(),
            "command context dispatched outside its owner thread"
        );
        COMMAND_CONTEXTS
            .try_with(|contexts| {
                contexts
                    .borrow_mut()
                    .as_mut()
                    .and_then(|contexts| contexts.pending.remove(&self.id))
            })
            .ok()
            .flatten()
    }

    pub(crate) fn is_owner(&self) -> bool {
        self.owner == thread::current().id()
    }
}

impl Drop for SendChainContext {
    fn drop(&mut self) {
        if self.is_owner() {
            drop(self.take());
        } else {
            // Foreign receivers release only an ID; the owner retains every Rc access
            let _ = self.released.send(self.id);
        }
    }
}

struct CommandContexts {
    next: u64,
    pending: AHashMap<u64, ChainContext>,
    released: mpsc::Sender<u64>,
    releases: mpsc::Receiver<u64>,
}

impl Default for CommandContexts {
    fn default() -> Self {
        let (released, releases) = mpsc::channel();

        Self {
            next: 0,
            pending: AHashMap::new(),
            released,
            releases,
        }
    }
}

pub(crate) fn collect_command_contexts() {
    let _ = COMMAND_CONTEXTS.try_with(|contexts| {
        let mut contexts = contexts.borrow_mut();

        let Some(contexts) = contexts.as_mut() else {
            return;
        };

        while let Ok(id) = contexts.releases.try_recv() {
            contexts.pending.remove(&id);
        }
    });
}

struct ChainScope {
    active: bool,
    previous: Option<Rc<Chain>>,
}

impl ChainScope {
    fn enter(chain: Option<Rc<Chain>>) -> Self {
        let previous = DISPATCH.try_with(|state| {
            let mut state = state.borrow_mut();
            state.chain_depth += 1;
            std::mem::replace(&mut state.current, chain)
        });

        Self {
            active: previous.is_ok(),
            previous: previous.unwrap_or_default(),
        }
    }
}

impl Drop for ChainScope {
    fn drop(&mut self) {
        if self.active {
            let _ = DISPATCH.try_with(|state| {
                let mut state = state.borrow_mut();
                state.current = self.previous.take();
                state.chain_depth -= 1;
            });
        }
    }
}

struct DrainScope;

impl Drop for DrainScope {
    fn drop(&mut self) {
        let _ = DISPATCH.try_with(|state| {
            let mut state = state.borrow_mut();
            state.draining = false;
            if std::thread::panicking() {
                state.fail(DispatchError::DeliveryUnwound);
            }
        });
    }
}

struct ClearScope;

impl Drop for ClearScope {
    fn drop(&mut self) {
        let _ = DISPATCH.try_with(|state| state.borrow_mut().clearing = false);
    }
}

#[cfg(test)]
mod tests {
    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::identifiers::InstrumentId;
    use proptest::prelude::*;
    use rstest::rstest;

    use super::*;
    use crate::{
        actor::{
            QueuedCallbackScope, callback_failure, clear_callbacks, drain_callbacks,
            fail_callback_runtime,
        },
        messages::{
            data::{DataCommand, DataResponseEnvelope, SubscribeCommand, SubscribeQuotes},
            execution::{QueryAccount, TradingCommand},
        },
        msgbus::{self, MessagingSwitchboard, TypedHandler, TypedIntoHandler},
        runner::{
            DataCommandSender, SyncDataCommandSender, SyncTradingCommandSender,
            TradingCommandMessage, TradingCommandSender, capture_trading_cmd, clear_command_queues,
            data_cmd_queue_is_empty, drain_data_cmd_queue, drain_data_cmd_queue_with,
            drain_trading_cmd_queue, trading_cmd_is_dispatching, trading_cmd_queue_is_empty,
        },
        timer::{TimeEvent, TimeEventHandler},
    };

    impl ChainContext {
        fn chain(&self) -> &Rc<Chain> {
            self.chain.as_ref().expect("test context has a root")
        }
    }

    #[rstest]
    fn boxed_callback_recycles_slot_and_root_after_delivery() {
        clear().unwrap();
        let first = reserve::<u32>(0).unwrap();
        let slot = Rc::as_ptr(&first.slot);
        let root = Rc::as_ptr(first.slot.chain());
        first.slot.chain().delivered.set(MAX_CHAIN - 1);
        first.commit(42, |value| {
            assert_eq!(*value, 42);
            true
        });

        assert_eq!(drain(1).unwrap().delivered, 1);

        let publication = PublicationScope::enter();
        let second = reserve::<u64>(0).unwrap();
        assert_eq!(Rc::as_ptr(&second.slot), slot);
        assert_eq!(Rc::as_ptr(second.slot.chain()), root);
        assert_eq!(second.slot.chain().delivered.get(), 0);
        let sibling = reserve::<()>(0).unwrap();
        assert!(Rc::ptr_eq(second.slot.chain(), sibling.slot.chain()));

        second.commit(84, |value| {
            assert_eq!(*value, 84);
            true
        });

        sibling.commit((), |()| true);
        drop(publication);
        assert_eq!(drain(2).unwrap().delivered, 2);
        clear().unwrap();
        assert_eq!(known_bytes(), 0);
    }

    #[rstest]
    fn retirement_pools_a_later_slot_when_the_first_is_still_owned() {
        clear().unwrap();
        let first = reserve(0).unwrap();
        let retained_slot = first.slot.clone();
        first.commit((), |()| true);
        let second = reserve(0).unwrap();
        let second_slot = Rc::as_ptr(&second.slot);
        second.commit((), |()| true);

        assert_eq!(drain(1).unwrap().delivered, 1);
        assert!(DISPATCH.with_borrow(|state| state.idle_slot.is_none()));
        assert_eq!(drain(1).unwrap().delivered, 1);
        let idle_slot = DISPATCH.with_borrow(|state| state.idle_slot.as_ref().map(Rc::as_ptr));
        assert_eq!(idle_slot, Some(second_slot));

        drop(retained_slot);
        clear().unwrap();
        assert_eq!(known_bytes(), 0);
    }

    #[rstest]
    fn pooled_storage_waits_for_retained_root() {
        clear().unwrap();
        let first = reserve::<()>(0).unwrap();
        let slot = Rc::as_ptr(&first.slot);
        let root = Rc::as_ptr(first.slot.chain());
        first.slot.chain().delivered.set(MAX_CHAIN);

        let old_root = {
            let _scope = ChainScope::enter(Some(first.slot.chain().clone()));
            ChainContext::capture()
        };

        drop(first);
        assert_eq!(drain(1).unwrap().delivered, 0);

        let second = reserve(0).unwrap();
        assert_ne!(Rc::as_ptr(&second.slot), slot);
        assert_ne!(Rc::as_ptr(second.slot.chain()), root);
        second.commit((), |()| true);
        assert_eq!(drain(1).unwrap().delivered, 1);
        assert_eq!(old_root.chain().delivered.get(), MAX_CHAIN);
        drop(old_root);

        let third = reserve::<()>(0).unwrap();
        assert_eq!(Rc::as_ptr(&third.slot), slot);
        assert_eq!(Rc::as_ptr(third.slot.chain()), root);
        assert_eq!(third.slot.chain().delivered.get(), 0);
        drop(third);
        assert_eq!(drain(1).unwrap().delivered, 0);
        clear().unwrap();
        assert_eq!(known_bytes(), 0);
    }

    #[rstest]
    fn idle_storage_yields_to_admission() {
        clear().unwrap();
        drop(reserve::<()>(0).unwrap());
        assert_eq!(drain(1).unwrap().delivered, 0);
        let capacity = DISPATCH.with_borrow(|state| state.pending.capacity());
        let queue_bytes = capacity * size_of::<((u64, u64), Rc<Slot>)>();
        assert_eq!(known_bytes(), queue_bytes + CHAIN_BYTES + SLOT_BYTES);
        let context = rooted_context();
        context.with_chain(|| {
            let heap_bytes = MAX_KNOWN_BYTES
                - queue_bytes
                - CHAIN_BYTES
                - SLOT_BYTES
                - size_of::<Delivery<()>>();
            let admission = reserve::<()>(heap_bytes).unwrap();
            assert_eq!(known_bytes(), MAX_KNOWN_BYTES);
            assert!(
                DISPATCH.with_borrow(|state| {
                    state.idle_slot.is_none() && state.idle_root.is_none()
                })
            );
            drop(admission);
        });

        drop(context);
        clear().unwrap();
    }

    #[rstest]
    fn retained_root_stays_charged_when_admission_evicts_idle_storage() {
        clear().unwrap();
        let reservation = reserve::<()>(0).unwrap();

        let retained = {
            let _scope = ChainScope::enter(Some(reservation.slot.chain().clone()));
            ChainContext::capture()
        };

        drop(reservation);
        assert_eq!(drain(1).unwrap().delivered, 0);

        let queue_bytes = known_bytes() - CHAIN_BYTES - SLOT_BYTES;
        let independent = rooted_context();
        independent.with_chain(|| {
            let heap_bytes = MAX_KNOWN_BYTES
                - queue_bytes
                - CHAIN_BYTES
                - SLOT_BYTES
                - size_of::<Delivery<()>>();
            let admission = reserve::<()>(heap_bytes);
            assert!(admission.is_none());
            assert_eq!(failure(), Some(DispatchError::Overflow));
            assert_eq!(known_bytes(), queue_bytes + 2 * CHAIN_BYTES);
            assert!(DISPATCH.with_borrow(|state| {
                state.idle_slot.is_none()
                    && state
                        .idle_root
                        .as_ref()
                        .is_some_and(|root| Rc::ptr_eq(root, retained.chain()))
            }));
        });

        drop((independent, retained));
        clear().unwrap();
        assert_eq!(known_bytes(), 0);
    }

    #[rstest]
    fn queued_admission_preallocates_even_with_spare_capacity() {
        reserve(0).unwrap().commit((), |()| true);
        assert_eq!(drain(1).unwrap().delivered, 1);
        let capacity = DISPATCH.with_borrow(|state| state.pending.capacity());
        assert!((1..MAX_PENDING).contains(&capacity));

        let _scope = QueuedCallbackScope::enter();
        reserve(0).unwrap().commit((), |()| true);
        assert!(DISPATCH.with_borrow(|state| state.pending.capacity() >= MAX_PENDING));
    }

    #[rstest]
    fn preallocated_queue_retains_storage_after_clearing_captures() {
        struct Capture(Rc<Cell<Option<bool>>>);

        impl Drop for Capture {
            fn drop(&mut self) {
                self.0.set(Some(reserve::<()>(0).is_none()));
            }
        }

        let scope = QueuedCallbackScope::enter();
        let dropped = Rc::new(Cell::new(None));
        reserve(0).unwrap().commit(Capture(dropped.clone()), |_| {
            unreachable!("clearing must not deliver captured work")
        });

        let (capacity, position) = DISPATCH.with_borrow(|state| {
            let pending = &state.pending;
            assert_eq!(pending.len(), 1);
            assert!(pending.capacity() >= MAX_PENDING);
            (pending.capacity(), pending.as_slices().0.as_ptr())
        });

        drop(scope);
        clear().unwrap();
        assert_eq!(dropped.get(), Some(true));
        let retained = capacity * size_of::<((u64, u64), Rc<Slot>)>();
        assert_eq!(known_bytes(), retained);

        let _scope = QueuedCallbackScope::enter();
        reserve(0).unwrap().commit((), |()| true);
        DISPATCH.with_borrow(|state| {
            assert_eq!(state.pending.capacity(), capacity);
            assert_eq!(state.pending.as_slices().0.as_ptr(), position);
        });

        reserve(0).unwrap().commit((), |()| true);
        assert_eq!(drain(1).unwrap().delivered, 1);
        let singleton_position = DISPATCH.with_borrow(|state| state.pending.as_slices().0.as_ptr());

        // Retire a singleton with the idle slot occupied, then with it empty
        for _ in 0..2 {
            assert_eq!(drain(1).unwrap().delivered, 1);
            reserve(0).unwrap().commit((), |()| true);
            assert_eq!(
                DISPATCH.with_borrow(|state| state.pending.as_slices().0.as_ptr()),
                singleton_position
            );
        }

        assert_eq!(drain(1).unwrap().delivered, 1);
        clear().unwrap();
        assert_eq!(known_bytes(), retained);
    }

    fn rooted_context() -> ChainContext {
        let _publication = PublicationScope::enter();
        ChainContext::capture()
    }

    fn known_bytes() -> usize {
        DISPATCH.with_borrow(|state| {
            state.accounting.bytes.get()
                + state.pending.capacity() * size_of::<((u64, u64), Rc<Slot>)>()
                + usize::from(state.idle_slot.is_some()) * SLOT_BYTES
        })
    }

    fn reserve_to_byte_limit(remaining: usize) -> Admission<()> {
        let probe = reserve::<()>(0).unwrap();
        let heap_bytes = MAX_KNOWN_BYTES - known_bytes() - remaining;
        drop(probe);
        assert_eq!(drain(1).unwrap().status, DrainStatus::Empty);
        let admission = reserve(heap_bytes).unwrap();
        assert_eq!(known_bytes(), MAX_KNOWN_BYTES - remaining);
        admission
    }

    fn record(value: &mut (Rc<RefCell<Vec<u32>>>, u32)) -> bool {
        value.0.borrow_mut().push(value.1);
        true
    }

    #[rstest]
    #[case::publish(false)]
    #[case::try_publish(true)]
    fn any_publication_orders_admissions_before_nested_raw_delivery(#[case] try_publish: bool) {
        clear().unwrap();
        *msgbus::get_message_bus().borrow_mut() = msgbus::MessageBus::default();
        let received = Rc::new(RefCell::new(Vec::new()));
        let synchronous = Rc::new(RefCell::new(Vec::new()));

        let publish = move |value: u32| {
            if try_publish {
                assert!(msgbus::try_publish_any("dispatch.outer".into(), &value));
            } else {
                msgbus::publish_any("dispatch.outer".into(), &value);
            }
        };

        let observed = synchronous.clone();
        msgbus::subscribe_any(
            "dispatch.*".into(),
            msgbus::ShareableMessageHandler::from_typed(move |value: &u32| {
                observed.borrow_mut().push(*value);
                if *value == 1 {
                    publish(2);
                    observed.borrow_mut().push(3);
                }

                assert_eq!(drain_callbacks(1), Err(DispatchError::Active));
            }),
            Some(100),
        );

        for recipient in [10, 20] {
            let received = received.clone();
            msgbus::subscribe_any(
                "dispatch.*".into(),
                msgbus::ShareableMessageHandler::from_typed(move |value: &u32| {
                    reserve(0)
                        .unwrap()
                        .commit((received.clone(), recipient + value), record);
                }),
                Some(30 - recipient),
            );
        }

        publish(1);

        assert_eq!(*synchronous.borrow(), [1, 2, 3]);
        assert!(received.borrow().is_empty());
        assert_eq!(drain_callbacks(1), Ok(true));
        assert_eq!(*received.borrow(), [11]);
        assert_eq!(drain_callbacks(2), Ok(true));
        assert_eq!(*received.borrow(), [11, 21, 12]);
        assert_eq!(drain_callbacks(1), Ok(false));
        assert_eq!(*received.borrow(), [11, 21, 12, 22]);
        assert_eq!(failure(), None);
        clear().unwrap();
    }

    #[rstest]
    #[case::publish(false)]
    #[case::try_publish(true)]
    fn any_publication_roots_cover_tap_and_generated_commands(
        #[case] try_publish: bool,
        #[values(false, true)] with_tap: bool,
    ) {
        use std::any::Any;

        use crate::msgbus::{BusTap, Endpoint, MStr, Topic};

        struct RootTap(Rc<RefCell<Vec<ChainContext>>>);

        impl BusTap for RootTap {
            fn on_publish(&self, _: MStr<Topic>, _: &dyn Any) {
                self.0.borrow_mut().push(ChainContext::capture());
            }

            fn on_send(&self, _: MStr<Endpoint>, _: &dyn Any) {}
        }

        clear().unwrap();
        clear_command_queues();
        *msgbus::get_message_bus().borrow_mut() = msgbus::MessageBus::default();
        let tapped = Rc::new(RefCell::new(Vec::new()));
        if with_tap {
            msgbus::set_bus_tap(Rc::new(RootTap(tapped.clone())));
        }

        let publish = move |value: u8| {
            if try_publish {
                assert!(msgbus::try_publish_any("dispatch.roots".into(), &value));
            } else {
                msgbus::publish_any("dispatch.roots".into(), &value);
            }
        };

        msgbus::subscribe_any(
            "dispatch.roots".into(),
            msgbus::ShareableMessageHandler::from_typed(move |value: &u8| {
                SyncDataCommandSender.execute(data_command(*value));
                if *value == 1 {
                    publish(2);
                }
            }),
            None,
        );

        let commands = Rc::new(RefCell::new(Vec::new()));
        let received = commands.clone();
        msgbus::register_data_command_endpoint(
            MessagingSwitchboard::data_engine_execute(),
            TypedIntoHandler::from(move |command| {
                received
                    .borrow_mut()
                    .push((command, ChainContext::capture()));
            }),
        );

        publish(1);
        publish(3);
        assert!(commands.borrow().is_empty());
        assert!(ChainContext::capture().chain.is_none());
        drain_data_cmd_queue();
        msgbus::clear_bus_tap();

        {
            let tapped = tapped.borrow();
            let commands = commands.borrow();
            assert_eq!(tapped.len(), if with_tap { 3 } else { 0 });
            assert_eq!(commands.len(), 3);
            let outer = commands[0]
                .1
                .chain
                .as_ref()
                .expect("command has a publication root");
            let nested = commands[1].1.chain.as_ref().unwrap();
            let independent = commands[2].1.chain.as_ref().unwrap();
            assert!(Rc::ptr_eq(outer, nested));
            assert!(!Rc::ptr_eq(outer, independent));

            for (index, (command, context)) in commands.iter().enumerate() {
                assert_eq!(*command, data_command((index + 1) as u8));

                if with_tap {
                    assert!(Rc::ptr_eq(
                        context.chain.as_ref().unwrap(),
                        tapped[index].chain.as_ref().unwrap(),
                    ));
                }
            }
        }

        assert!(data_cmd_queue_is_empty());
        assert_eq!(clear(), Err(DispatchError::Active));
        tapped.borrow_mut().clear();
        commands.borrow_mut().clear();
        assert_eq!(clear(), Ok(()));
    }

    #[rstest]
    #[case::publish(false)]
    #[case::try_publish(true)]
    fn any_publication_unwind_retains_work_until_safe_cleanup(
        #[case] try_publish: bool,
        #[values(false, true)] queued: bool,
    ) {
        clear().unwrap();
        *msgbus::get_message_bus().borrow_mut() = msgbus::MessageBus::default();
        let received = Rc::new(RefCell::new(Vec::new()));
        let captured = received.clone();
        msgbus::subscribe_any(
            "dispatch.unwind".into(),
            msgbus::ShareableMessageHandler::from_typed(move |value: &u32| {
                if queued {
                    reserve(0)
                        .unwrap()
                        .commit((captured.clone(), *value), record);
                }

                panic!("subscriber failed");
            }),
            None,
        );

        let result = std::panic::catch_unwind(|| {
            if try_publish {
                msgbus::try_publish_any("dispatch.unwind".into(), &17_u32);
            } else {
                msgbus::publish_any("dispatch.unwind".into(), &17_u32);
            }
        });

        assert!(result.is_err());
        assert_eq!(failure(), Some(DispatchError::PublicationUnwound));
        assert_eq!(drain_callbacks(1), Err(DispatchError::PublicationUnwound));
        assert!(received.borrow().is_empty());
        assert!(has_pending());
        DISPATCH.with_borrow(|state| assert_eq!(state.pending.len(), usize::from(queued)));
        clear().unwrap();
        assert!(!has_pending());
        assert_eq!(failure(), None);
    }

    #[rstest]
    #[case::missing(false)]
    #[case::borrowed(true)]
    fn rejected_any_publication_preserves_dispatch_state(#[case] borrowed: bool) {
        std::thread::spawn(move || {
            let bus = borrowed.then(msgbus::get_message_bus);
            let _borrow = bus.as_ref().map(|bus| bus.borrow_mut());
            let _publication = PublicationScope::enter();
            let root = ChainContext::capture();
            let before =
                DISPATCH.with_borrow(|state| (state.sequence, state.publication, state.depth));

            assert!(!msgbus::try_publish_any(
                "dispatch.rejected".into(),
                &17_u32
            ));

            DISPATCH.with_borrow(|state| {
                assert_eq!((state.sequence, state.publication, state.depth), before);
                assert!(Rc::ptr_eq(
                    state.current.as_ref().unwrap(),
                    root.chain.as_ref().unwrap()
                ));
                assert_eq!(state.error, None);
                assert!(state.pending.is_empty());
            });
        })
        .join()
        .unwrap();
    }

    #[rstest]
    #[case::typed_outer(true)]
    #[case::any_outer(false)]
    fn mixed_publications_preserve_outer_recipient_order(#[case] typed_outer: bool) {
        use std::any::Any;

        use nautilus_model::data::QuoteTick;

        use crate::msgbus::{BusTap, Endpoint, MStr, Topic, TypedHandler};

        struct PublicationTap(Rc<RefCell<Vec<u64>>>);

        impl BusTap for PublicationTap {
            fn on_publish(&self, _: MStr<Topic>, _: &dyn Any) {
                self.0.borrow_mut().push(DISPATCH.with_borrow(|state| {
                    state
                        .publication
                        .expect("tap runs within publication scope")
                }));

                assert_eq!(drain_callbacks(1), Err(DispatchError::Active));
            }

            fn on_send(&self, _: MStr<Endpoint>, _: &dyn Any) {}
        }

        clear().unwrap();
        *msgbus::get_message_bus().borrow_mut() = msgbus::MessageBus::default();
        let publications = Rc::new(RefCell::new(Vec::new()));
        msgbus::set_bus_tap(Rc::new(PublicationTap(publications.clone())));
        let received = Rc::new(RefCell::new(Vec::new()));
        let synchronous = Rc::new(RefCell::new(Vec::new()));
        let observed = synchronous.clone();
        msgbus::subscribe_quotes(
            "dispatch.typed".into(),
            TypedHandler::from(move |_: &QuoteTick| {
                observed.borrow_mut().push(1);

                if typed_outer {
                    msgbus::publish_any("dispatch.any".into(), &2_u32);
                    observed.borrow_mut().push(3);
                }
            }),
            Some(100),
        );

        let observed = synchronous.clone();
        msgbus::subscribe_any(
            "dispatch.any".into(),
            msgbus::ShareableMessageHandler::from_typed(move |_: &u32| {
                observed.borrow_mut().push(2);

                if !typed_outer {
                    msgbus::publish_quote("dispatch.typed".into(), &QuoteTick::default());
                    observed.borrow_mut().push(3);
                }
            }),
            Some(100),
        );

        for recipient in [10, 20] {
            let captured = received.clone();
            msgbus::subscribe_quotes(
                "dispatch.typed".into(),
                TypedHandler::from(move |_: &QuoteTick| {
                    reserve(0)
                        .unwrap()
                        .commit((captured.clone(), recipient + 1), record);
                }),
                Some(30 - recipient),
            );

            let captured = received.clone();
            msgbus::subscribe_any(
                "dispatch.any".into(),
                msgbus::ShareableMessageHandler::from_typed(move |value: &u32| {
                    reserve(0)
                        .unwrap()
                        .commit((captured.clone(), recipient + value), record);
                }),
                Some(30 - recipient),
            );
        }

        let sequence = DISPATCH.with_borrow(|state| state.sequence);

        if typed_outer {
            msgbus::publish_quote("dispatch.typed".into(), &QuoteTick::default());
        } else {
            msgbus::publish_any("dispatch.any".into(), &2_u32);
        }

        msgbus::clear_bus_tap();

        assert!(received.borrow().is_empty());
        assert_eq!(*publications.borrow(), [sequence + 1, sequence + 2]);
        assert_eq!(
            *synchronous.borrow(),
            if typed_outer { [1, 2, 3] } else { [2, 1, 3] }
        );
        assert_eq!(drain_callbacks(4), Ok(false));
        assert_eq!(
            *received.borrow(),
            if typed_outer {
                [11, 21, 12, 22]
            } else {
                [12, 22, 11, 21]
            }
        );
        assert_eq!(failure(), None);
        clear().unwrap();
    }

    #[rstest]
    fn response_and_timer_admissions_follow_the_enclosing_publication() {
        clear().unwrap();
        *msgbus::get_message_bus().borrow_mut() = msgbus::MessageBus::default();
        let received = Rc::new(RefCell::new(Vec::new()));
        let request = UUID4::new();
        let captured = received.clone();
        msgbus::register_response_handler(
            &request,
            TypedHandler::from(move |_: &DataResponseEnvelope| {
                reserve(0).unwrap().commit((captured.clone(), 2), record);
            }),
        );

        let captured = received.clone();
        let timer: Rc<dyn Fn(TimeEvent)> = Rc::new(move |_| {
            reserve(0).unwrap().commit((captured.clone(), 3), record);
        });

        let event = TimeEvent::new(
            "alert".into(),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(1),
        );

        {
            let _publication = PublicationScope::enter();
            msgbus::send_response_envelope(&DataResponseEnvelope::terminal(request, None));
            TimeEventHandler::new(event, timer.into()).run();
            reserve(0).unwrap().commit((received.clone(), 1), record);
        }

        assert!(received.borrow().is_empty());
        assert_eq!(drain_callbacks(4), Ok(false));
        assert_eq!(*received.borrow(), [1, 2, 3]);
        assert_eq!(failure(), None);
        clear().unwrap();
    }

    #[rstest]
    fn any_publication_failure_preserves_synchronous_fanout() {
        clear().unwrap();
        *msgbus::get_message_bus().borrow_mut() = msgbus::MessageBus::default();
        let received = Rc::new(RefCell::new(Vec::new()));
        let captured = received.clone();
        msgbus::subscribe_any(
            "dispatch.failure".into(),
            msgbus::ShareableMessageHandler::from_typed(|_: &u32| {
                assert!(reserve::<u32>(usize::MAX).is_none());
            }),
            Some(100),
        );

        msgbus::subscribe_any(
            "dispatch.failure".into(),
            msgbus::ShareableMessageHandler::from_typed(move |value: &u32| {
                captured.borrow_mut().push(*value);
            }),
            None,
        );

        msgbus::publish_any("dispatch.failure".into(), &17_u32);
        msgbus::publish_any("dispatch.failure".into(), &23_u32);

        assert_eq!(*received.borrow(), [17, 23]);
        assert_eq!(failure(), Some(DispatchError::Overflow));
        assert_eq!(drain_callbacks(1), Err(DispatchError::Overflow));
        clear().unwrap();
    }

    #[cfg(feature = "python")]
    #[rstest]
    fn python_publication_orders_admissions_after_raw_republication() {
        use nautilus_model::identifiers::TraderId;
        use pyo3::{ffi::c_str, prelude::*, types::PyDict};

        use crate::python::msgbus::{PyMessage, PyMessageBus};

        clear().unwrap();
        Python::initialize();
        Python::attach(|py| {
            let bus = py
                .get_type::<PyMessageBus>()
                .call1((TraderId::from("TRADER-001"),))
                .unwrap();
            let globals = PyDict::new(py);
            globals.set_item("bus", &bus).unwrap();
            py.run(
                c_str!(
                    r#"
trace = []
def raw(value):
    trace.append(value)
    if value == 1:
        bus.publish('dispatch.inner', 2, external_pub=False)
        trace.append(3)
bus.subscribe('dispatch.*', raw, priority=100)
"#
                ),
                Some(&globals),
                None,
            )
            .unwrap();
            let received = Rc::new(RefCell::new(Vec::new()));
            let captured = received.clone();
            msgbus::subscribe_any(
                "dispatch.*".into(),
                msgbus::ShareableMessageHandler::from_typed(move |message: &PyMessage| {
                    let value = Python::attach(|py| message.0.extract::<u32>(py).unwrap());
                    reserve(0)
                        .unwrap()
                        .commit((captured.clone(), value), record);
                }),
                None,
            );

            py.run(
                c_str!("bus.publish('dispatch.outer', 1, external_pub=False)"),
                Some(&globals),
                None,
            )
            .unwrap();

            assert_eq!(
                globals
                    .get_item("trace")
                    .unwrap()
                    .unwrap()
                    .extract::<Vec<u32>>()
                    .unwrap(),
                [1, 2, 3]
            );
            assert!(received.borrow().is_empty());
            assert_eq!(drain_callbacks(1), Ok(true));
            assert_eq!(*received.borrow(), [1]);
            assert_eq!(drain_callbacks(1), Ok(false));
            assert_eq!(*received.borrow(), [1, 2]);
        });

        clear().unwrap();
    }

    #[rstest]
    fn runtime_drain_reports_queued_slots_without_counting_retained_roots() {
        clear_callbacks().unwrap();
        let retained = rooted_context();
        let received = Rc::new(RefCell::new(Vec::new()));
        drop(reserve::<()>(0).unwrap());
        reserve(0).unwrap().commit((received.clone(), 23), record);

        assert_eq!(drain_callbacks(0), Ok(true));
        assert_eq!(drain_callbacks(1), Ok(true));
        assert!(received.borrow().is_empty());
        assert_eq!(drain_callbacks(1), Ok(false));
        assert_eq!(*received.borrow(), [23]);
        assert!(has_pending());
        assert_eq!(drain_callbacks(1), Ok(false));
        assert_eq!(clear_callbacks(), Err(DispatchError::Active));
        drop(retained);
        assert_eq!(clear_callbacks(), Ok(()));
    }

    #[rstest]
    fn runtime_unwind_blocks_delivery_while_a_root_delays_cleanup() {
        clear_callbacks().unwrap();
        let retained = rooted_context();
        let received = Rc::new(RefCell::new(Vec::new()));
        reserve(0).unwrap().commit((received.clone(), 23), record);

        fail_callback_runtime();

        assert_eq!(clear_callbacks(), Err(DispatchError::Active));
        assert_eq!(drain_callbacks(1), Err(DispatchError::RuntimeUnwound));
        drop(retained);
        assert_eq!(clear_callbacks(), Ok(()));
        assert_eq!(drain_callbacks(1), Ok(false));
        assert!(received.borrow().is_empty());
    }

    #[rstest]
    fn runtime_cleanup_releases_command_roots_before_clearing_failure() {
        clear_callbacks().unwrap();
        let context = rooted_context();
        let chain = Rc::downgrade(context.chain());
        context.with_chain(|| {
            SyncDataCommandSender.execute(data_command(1));
            SyncTradingCommandSender.execute(trading_message(2));
        });

        drop(context);
        reserve(0).unwrap().commit((), |()| false);

        assert_eq!(drain_callbacks(1), Err(DispatchError::Stalled));
        assert_eq!(callback_failure(), Some(DispatchError::Stalled));
        assert_eq!(clear_callbacks(), Err(DispatchError::Active));
        assert!(!data_cmd_queue_is_empty());
        assert!(!trading_cmd_queue_is_empty());
        assert_eq!(chain.strong_count(), 2);
        clear_command_queues();
        assert!(data_cmd_queue_is_empty());
        assert!(trading_cmd_queue_is_empty());
        assert_eq!(chain.strong_count(), 0);
        assert_eq!(callback_failure(), Some(DispatchError::Stalled));
        assert_eq!(clear_callbacks(), Ok(()));
        assert_eq!(callback_failure(), None);
        assert_eq!(drain_callbacks(1), Ok(false));
    }

    #[rstest]
    fn nested_publication_reserves_all_outer_recipients() {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));

        {
            let _outer = PublicationScope::enter();
            reserve(0).unwrap().commit((received.clone(), 11), record);

            {
                let _nested = PublicationScope::enter();
                reserve(0).unwrap().commit((received.clone(), 21), record);
            }

            reserve(0).unwrap().commit((received.clone(), 12), record);
            assert_eq!(drain_at_boundary(10), Err(DispatchError::Active));
            assert_eq!(failure(), None);
            assert_eq!(
                drain(10),
                Ok(DrainResult {
                    status: DrainStatus::Deferred,
                    delivered: 0
                })
            );
        }

        assert_eq!(
            drain(10),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 3
            })
        );
        assert_eq!(*received.borrow(), [11, 12, 21]);
    }

    #[rstest]
    #[case(false, false)]
    #[case(false, true)]
    #[case(true, false)]
    #[case(true, true)]
    fn reserved_head_blocks_delivery_and_teardown(
        #[case] preceding_delivery: bool,
        #[case] at_boundary: bool,
    ) {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        if preceding_delivery {
            reserve(0).unwrap().commit((received.clone(), 7), record);
        }

        let head = reserve(0).unwrap();
        reserve(0).unwrap().commit((received.clone(), 22), record);

        let result = if at_boundary {
            drain_at_boundary(3)
        } else {
            drain(3)
        };

        let expected = if at_boundary {
            Err(DispatchError::Active)
        } else {
            Ok(DrainResult {
                status: DrainStatus::Reserved,
                delivered: usize::from(preceding_delivery),
            })
        };

        assert_eq!(result, expected);
        assert_eq!(
            *received.borrow(),
            if preceding_delivery { vec![7] } else { vec![] }
        );
        assert_eq!(drain_at_boundary(2), Err(DispatchError::Active));
        assert_eq!(failure(), None);
        assert_eq!(clear(), Err(DispatchError::Active));
        head.commit((received.clone(), 11), record);
        assert_eq!(
            drain(2),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 2
            })
        );
        assert_eq!(
            *received.borrow(),
            if preceding_delivery {
                vec![7, 11, 22]
            } else {
                vec![11, 22]
            }
        );
    }

    #[rstest]
    fn successful_reservation_commits_after_fatal_latch() {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let admission = reserve(0).unwrap();
        assert!(reserve::<u8>(MAX_KNOWN_BYTES).is_none());
        admission.commit((received.clone(), 11), record);
        assert_eq!(drain(1), Err(DispatchError::Overflow));
        assert!(received.borrow().is_empty());
        assert_eq!(
            DISPATCH.with_borrow(|state| state.accounting.count.get()),
            1
        );
        clear().unwrap();
        assert!(!has_pending());
    }

    #[rstest]
    #[case("outer")]
    #[case("nested")]
    fn bus_fanout_preserves_same_and_cross_topic_order(#[case] nested_topic: &'static str) {
        use crate::msgbus::{self, MessageBus, ShareableMessageHandler};
        clear().unwrap();
        msgbus::set_message_bus(Rc::new(RefCell::new(MessageBus::default())));
        let received = Rc::new(RefCell::new(Vec::new()));
        for recipient in [1, 2] {
            let received = received.clone();
            msgbus::subscribe_any(
                "*".into(),
                ShareableMessageHandler::from_typed(move |value: &u32| {
                    reserve(0)
                        .unwrap()
                        .commit((received.clone(), value * 10 + recipient), record);
                    if *value == 1 && recipient == 1 {
                        msgbus::publish_any(nested_topic.into(), &2_u32);
                    }
                }),
                Some(3 - recipient),
            );
        }

        msgbus::publish_any("outer".into(), &1_u32);

        assert_eq!(
            drain(10),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 4
            })
        );
        assert_eq!(*received.borrow(), [11, 12, 21, 22]);
        msgbus::set_message_bus(Rc::new(RefCell::new(MessageBus::default())));
    }

    proptest! {
        #[rstest]
        fn prop_delivery_follows_publication_order_for_every_drain_budget(
            nodes in prop::collection::vec((any::<u8>(), any::<bool>(), 1_u8..=3), 1..24),
        ) {
            std::thread::spawn(move || {
                let publications: Vec<_> = nodes.iter().enumerate()
                    .map(|(index, (parent, scoped, recipients))| {
                        (usize::from(*parent) % (index + 1), *scoped, *recipients)
                    })
                    .collect();
                let total: usize = publications.iter().map(|(_, _, recipients)| usize::from(*recipients)).sum();
                let mut sequences = Vec::new();

                for budget in [1, 2, 7, total] {
                    clear().unwrap();
                    let plan = Rc::new(PublicationPlan {
                        publications: publications.clone(),
                        entered: RefCell::new(Vec::new()),
                        delivered: RefCell::new(Vec::new()),
                    });

                    for (index, (parent, _, _)) in publications.iter().enumerate() {
                        if *parent == index {
                            publish_planned(&plan, index);
                        }
                    }

                    let mut remaining = total;
                    while remaining > 0 {
                        let result = drain(budget).unwrap();
                        assert_eq!(result.delivered, budget.min(remaining));
                        remaining -= result.delivered;
                        assert_eq!(plan.delivered.borrow().len(), total - remaining);
                    }
                    assert_eq!(
                        drain(budget),
                        Ok(DrainResult { status: DrainStatus::Empty, delivered: 0 })
                    );

                    let expected: Vec<_> = plan.entered.borrow().iter()
                        .flat_map(|publication| {
                            (0..publications[*publication].2).map(|recipient| (*publication, recipient))
                        })
                        .collect();
                    assert_eq!(plan.entered.borrow().len(), publications.len());
                    assert_eq!(*plan.delivered.borrow(), expected);
                    assert_eq!(failure(), None);
                    sequences.push(plan.delivered.take());
                }

                for sequence in &sequences[1..] {
                    assert_eq!(sequence, &sequences[0]);
                }
                clear().unwrap();
            }).join().unwrap();
        }
    }

    // A publication tree: each entry is its parent, whether it nests in the parent's scope, and
    // its recipient count
    struct PublicationPlan {
        publications: Vec<(usize, bool, u8)>,
        entered: RefCell<Vec<usize>>,
        delivered: RefCell<Vec<(usize, u8)>>,
    }

    fn publish_planned(plan: &Rc<PublicationPlan>, publication: usize) {
        let _publication = PublicationScope::enter();
        plan.entered.borrow_mut().push(publication);
        for recipient in 0..plan.publications[publication].2 {
            reserve(0)
                .unwrap()
                .commit((plan.clone(), publication, recipient), deliver_planned);
            if recipient == 0 {
                publish_planned_children(plan, publication, true);
            }
        }
    }

    fn deliver_planned(value: &mut (Rc<PublicationPlan>, usize, u8)) -> bool {
        let (plan, publication, recipient) = value;
        plan.delivered.borrow_mut().push((*publication, *recipient));
        if *recipient == 0 {
            publish_planned_children(plan, *publication, false);
        }

        true
    }

    fn publish_planned_children(plan: &Rc<PublicationPlan>, parent: usize, scoped: bool) {
        for (child, (child_parent, child_scoped, _)) in plan.publications.iter().enumerate() {
            if *child_parent == parent && child != parent && *child_scoped == scoped {
                publish_planned(plan, child);
            }
        }
    }

    #[rstest]
    fn cancelled_reservation_releases_storage_at_explicit_drain() {
        clear().unwrap();
        let admission = reserve::<u64>(113).unwrap();
        drop(admission);
        assert!(has_pending());
        assert!(!boundary_is_idle());
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 0
            })
        );
        assert!(!has_pending());

        let (accounting, queue_bytes) = DISPATCH.with_borrow(|state| {
            (
                state.accounting.clone(),
                state.pending.capacity() * size_of::<((u64, u64), Rc<Slot>)>(),
            )
        });

        assert_eq!(known_bytes(), queue_bytes + CHAIN_BYTES + SLOT_BYTES);
        assert_eq!(accounting.bytes.get(), CHAIN_BYTES);
        clear().unwrap();
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    #[case::on_demand(false)]
    #[case::preallocated(true)]
    fn event_count_limit_latches_after_exact_capacity(#[case] queued: bool) {
        clear().unwrap();
        let _scope = queued.then(QueuedCallbackScope::enter);

        for _ in 0..MAX_PENDING {
            reserve(0).unwrap().commit((), |()| true);
        }

        drop(PublicationScope::enter());
        assert_eq!(failure(), None);
        assert!(reserve::<()>(0).is_none());
        assert_eq!(
            DISPATCH.with_borrow(|state| state.accounting.count.get()),
            MAX_PENDING
        );
        assert_eq!(drain(1), Err(DispatchError::Overflow));
        clear().unwrap();
    }

    #[rstest]
    fn busy_head_and_recursive_drain_do_not_overtake() {
        clear().unwrap();
        let busy = Rc::new(Cell::new(true));
        reserve(0).unwrap().commit(busy.clone(), |busy| {
            assert_eq!(drain_at_boundary(1), Err(DispatchError::Active));
            assert_eq!(failure(), None);
            assert_eq!(
                drain(1),
                Ok(DrainResult {
                    status: DrainStatus::Deferred,
                    delivered: 0
                })
            );
            !busy.get()
        });

        let received = Rc::new(RefCell::new(Vec::new()));
        reserve(0).unwrap().commit((received.clone(), 22), record);
        assert_eq!(
            drain(2),
            Ok(DrainResult {
                status: DrainStatus::Busy,
                delivered: 0
            })
        );
        assert!(received.borrow().is_empty());
        busy.set(false);
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::BudgetExhausted,
                delivered: 1
            })
        );
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
        assert_eq!(*received.borrow(), [22]);
    }

    #[rstest]
    fn empty_drain_preserves_unwind_failure() {
        struct DrainOnDrop(Rc<Cell<bool>>);

        impl Drop for DrainOnDrop {
            fn drop(&mut self) {
                assert!(!boundary_is_idle());
                assert_eq!(
                    drain_at_boundary(1),
                    Ok(DrainResult {
                        status: DrainStatus::Empty,
                        delivered: 0,
                    })
                );
                assert_eq!(failure(), Some(DispatchError::DeliveryUnwound));
                self.0.set(true);
            }
        }

        clear().unwrap();
        let dropped = Rc::new(Cell::new(false));
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _probe = DrainOnDrop(dropped.clone());
            panic!("outer callback failed");
        }));

        assert!(result.is_err());
        assert!(dropped.get());
        assert_eq!(failure(), Some(DispatchError::DeliveryUnwound));
        clear().unwrap();
    }

    #[rstest]
    #[case(false, false, 0)]
    #[case(true, false, 0)]
    #[case(false, true, 0)]
    #[case(false, false, 1)]
    fn empty_drain_preserves_failure_and_boundary_checks(
        #[case] draining: bool,
        #[case] clearing: bool,
        #[case] depth: usize,
        #[values(None, Some(DispatchError::InvalidDestination))] error: Option<DispatchError>,
        #[values(0, 1)] budget: usize,
    ) {
        clear().unwrap();
        DISPATCH.with_borrow_mut(|state| {
            state.draining = draining;
            state.clearing = clearing;
            state.depth = depth;
            state.error = error;
        });

        let idle = boundary_is_idle();
        let result = drain(budget);
        let boundary = drain_at_boundary(budget);
        let observed_error = failure();
        let observed_state =
            DISPATCH.with_borrow(|state| (state.draining, state.clearing, state.depth));
        DISPATCH.with_borrow_mut(|state| {
            state.draining = false;
            state.clearing = false;
            state.depth = 0;
        });

        clear().unwrap();

        let expected_status = if draining || clearing || depth != 0 {
            DrainStatus::Deferred
        } else {
            DrainStatus::Empty
        };

        let expected = error.map_or(
            Ok(DrainResult {
                status: expected_status,
                delivered: 0,
            }),
            Err,
        );

        assert_eq!(
            idle,
            expected_status == DrainStatus::Empty && error.is_none()
        );
        assert_eq!(result, expected);
        assert_eq!(
            boundary,
            if expected_status == DrainStatus::Deferred {
                Err(error.unwrap_or(DispatchError::Active))
            } else {
                expected
            }
        );
        assert_eq!(observed_error, error);
        assert_eq!(observed_state, (draining, clearing, depth));
    }

    #[rstest]
    #[case(0)]
    #[case(1)]
    fn boundary_drain_ignores_retained_ownership_without_slots(#[case] budget: usize) {
        clear().unwrap();
        let context = rooted_context();

        let expected = Ok(DrainResult {
            status: DrainStatus::Empty,
            delivered: 0,
        });

        assert!(has_pending());
        assert!(boundary_is_idle());
        assert_eq!(drain_at_boundary(budget), expected);
        drop(context);
        assert!(!has_pending());
        assert_eq!(failure(), None);
        clear().unwrap();
    }

    #[rstest]
    #[case(0, 0, DrainStatus::BudgetExhausted)]
    #[case(1, 0, DrainStatus::BudgetExhausted)]
    #[case(2, 1, DrainStatus::Empty)]
    fn boundary_drain_counts_cancelled_slots_toward_budget(
        #[case] budget: usize,
        #[case] delivered: usize,
        #[case] status: DrainStatus,
    ) {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        drop(reserve::<()>(0).unwrap());
        reserve(0).unwrap().commit((received.clone(), 17), record);
        assert!(!boundary_is_idle());
        assert_eq!(
            drain_at_boundary(budget),
            Ok(DrainResult { status, delivered })
        );
        assert_eq!(
            drain_at_boundary(2),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1 - delivered,
            })
        );
        assert_eq!(*received.borrow(), [17]);
        assert_eq!(failure(), None);
        clear().unwrap();
    }

    #[rstest]
    fn boundary_drain_leaves_busy_head_beyond_budget_unattempted() {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let attempts = Rc::new(Cell::new(0));
        reserve(0).unwrap().commit((received.clone(), 11), record);
        reserve(0).unwrap().commit(attempts.clone(), |attempts| {
            attempts.set(attempts.get() + 1);
            false
        });

        assert_eq!(
            drain_at_boundary(1),
            Ok(DrainResult {
                status: DrainStatus::BudgetExhausted,
                delivered: 1,
            })
        );
        assert_eq!(*received.borrow(), [11]);
        assert_eq!(attempts.get(), 0);
        assert_eq!(failure(), None);
        assert_eq!(drain_at_boundary(1), Err(DispatchError::Stalled));
        assert_eq!(attempts.get(), 1);
        assert_eq!(failure(), Some(DispatchError::Stalled));
        clear().unwrap();
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn boundary_drain_rejects_active_access_without_latching_failure(#[case] queued: bool) {
        clear().unwrap();
        let allocation = Rc::new(std::cell::UnsafeCell::new(()));
        let guard = super::super::access::AllocationGuard::acquire(allocation).unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        if queued {
            reserve(0).unwrap().commit((received.clone(), 23), record);
        }

        assert!(!boundary_is_idle());
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Deferred,
                delivered: 0
            })
        );
        assert_eq!(drain_at_boundary(1), Err(DispatchError::Active));
        assert_eq!(failure(), None);
        assert!(received.borrow().is_empty());
        drop(guard);
        assert_eq!(
            drain_at_boundary(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: usize::from(queued)
            })
        );
        assert_eq!(*received.borrow(), if queued { vec![23] } else { vec![] });
        clear().unwrap();
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn boundary_drain_latches_busy_head_after_progress(#[case] preceding_delivery: bool) {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        if preceding_delivery {
            reserve(0).unwrap().commit((received.clone(), 11), record);
        }

        let busy = reserve(0).unwrap();
        let chain = Rc::downgrade(busy.slot.chain());
        busy.commit((), |()| false);
        reserve(0).unwrap().commit((received.clone(), 23), record);

        assert_eq!(drain_at_boundary(3), Err(DispatchError::Stalled));
        assert_eq!(failure(), Some(DispatchError::Stalled));
        assert_eq!(drain_at_boundary(3), Err(DispatchError::Stalled));
        assert_eq!(drain(3), Err(DispatchError::Stalled));
        assert!(reserve::<()>(0).is_none());
        assert_eq!(chain.upgrade().unwrap().delivered.get(), 0);
        assert_eq!(
            *received.borrow(),
            if preceding_delivery { vec![11] } else { vec![] }
        );
        assert_eq!(DISPATCH.with_borrow(|state| state.pending.len()), 2);
        clear().unwrap();
        assert_eq!(chain.strong_count(), 0);
        assert!(!has_pending());
        assert_eq!(failure(), None);
    }

    #[rstest]
    fn boundary_drain_preserves_first_delivery_failure() {
        clear().unwrap();
        reserve(0).unwrap().commit((), |()| {
            record_failure(DispatchError::InvalidDestination);
            false
        });

        assert_eq!(drain_at_boundary(1), Err(DispatchError::InvalidDestination));
        assert_eq!(failure(), Some(DispatchError::InvalidDestination));
        clear().unwrap();
    }

    struct DropProbe {
        allocation: Rc<std::cell::UnsafeCell<()>>,
        dropped: Rc<Cell<usize>>,
    }

    impl Drop for DropProbe {
        fn drop(&mut self) {
            let _guard =
                super::super::access::AllocationGuard::acquire(self.allocation.clone()).unwrap();
            self.dropped.set(self.dropped.get() + 1);
            assert_eq!(
                drain(1),
                Ok(DrainResult {
                    status: DrainStatus::Deferred,
                    delivered: 0,
                })
            );
        }
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn delivery_and_unwind_release_capture_outside_access(#[case] unwind: bool) {
        clear().unwrap();
        let allocation = Rc::new(std::cell::UnsafeCell::new(()));
        let dropped = Rc::new(Cell::new(0));
        reserve(0).unwrap().commit(
            (
                DropProbe {
                    allocation,
                    dropped: dropped.clone(),
                },
                unwind,
            ),
            |value| {
                let _guard =
                    super::super::access::AllocationGuard::acquire(value.0.allocation.clone())
                        .unwrap();
                assert!(!value.1, "delivery failed");
                true
            },
        );

        let result = std::panic::catch_unwind(|| drain(1));
        assert_eq!(result.is_err(), unwind);
        assert_eq!(dropped.get(), 1);
        assert_eq!(failure(), unwind.then_some(DispatchError::DeliveryUnwound));
        clear().unwrap();
    }

    #[rstest]
    fn teardown_and_rejected_capture_construction_are_safe() {
        clear().unwrap();
        let allocation = Rc::new(std::cell::UnsafeCell::new(()));
        let dropped = Rc::new(Cell::new(0));
        reserve(0).unwrap().commit(
            DropProbe {
                allocation: allocation.clone(),
                dropped: dropped.clone(),
            },
            |_| true,
        );

        {
            let _guard = super::super::access::AllocationGuard::acquire(allocation).unwrap();
            let rejected = reserve::<DropProbe>(usize::MAX);
            assert!(rejected.is_none());
            assert_eq!(clear(), Err(DispatchError::Active));
            assert_eq!(dropped.get(), 0);
        }

        clear().unwrap();
        assert_eq!(dropped.get(), 1);
        assert_eq!(failure(), None);
    }

    #[rstest]
    fn nested_publication_unwind_restores_frames() {
        clear().unwrap();

        let result = std::panic::catch_unwind(|| {
            let _outer = PublicationScope::enter();
            let _inner = PublicationScope::enter();
            reserve(0).unwrap().commit((), |()| true);
            panic!("publication failed");
        });

        assert!(result.is_err());
        assert_eq!(failure(), Some(DispatchError::PublicationUnwound));
        assert_eq!(
            DISPATCH.with_borrow(|state| (state.depth, state.publication)),
            (0, None)
        );
        clear().unwrap();
    }

    #[rstest]
    fn progress_limit_persists_between_bounded_drains() {
        clear().unwrap();

        {
            let _publication = PublicationScope::enter();

            {
                let _nested = PublicationScope::enter();
                ChainContext::capture().chain().delivered.set(MAX_CHAIN - 1);
            }

            reserve(0).unwrap().commit((), |()| true);
            reserve(0)
                .unwrap()
                .commit((), |()| panic!("runaway callback must not run"));
        }

        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::BudgetExhausted,
                delivered: 1
            })
        );
        assert_eq!(drain(1), Err(DispatchError::Runaway));
        clear().unwrap();
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn independent_roots_have_separate_budgets(#[case] publication: bool) {
        clear().unwrap();
        let scope = publication.then(PublicationScope::enter);
        let first = reserve(0).unwrap();
        let first_chain = Rc::downgrade(first.slot.chain());
        first.slot.chain().delivered.set(MAX_CHAIN - 1);
        first.commit((), |()| true);
        drop(scope);
        let scope = publication.then(PublicationScope::enter);
        let second = reserve(0).unwrap();
        let second_chain = second.slot.chain().clone();
        second.commit((), |()| true);
        drop(scope);
        assert_eq!(
            drain(2),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 2
            })
        );
        assert_eq!(second_chain.delivered.get(), 1);
        assert_eq!(first_chain.strong_count(), 1);
        assert_eq!(failure(), None);
        drop(second_chain);
        let accounting = DISPATCH.with_borrow(|state| state.accounting.clone());
        assert_eq!(accounting.bytes.get(), CHAIN_BYTES);
        clear().unwrap();
        assert_eq!(accounting.bytes.get(), 0);
        assert_eq!(first_chain.strong_count(), 0);
    }

    #[rstest]
    fn nested_callback_publication_inherits_root() {
        clear().unwrap();
        let root = reserve(0).unwrap();
        let chain = root.slot.chain().clone();
        chain.delivered.set(MAX_CHAIN - 1);
        root.commit((), |()| {
            let _publication = PublicationScope::enter();
            reserve(0)
                .unwrap()
                .commit((), |()| panic!("exhausted child must not run"));
            true
        });

        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::BudgetExhausted,
                delivered: 1
            })
        );
        assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(state.pending[0].1.chain(), &chain)));
        assert_eq!(chain.delivered.get(), MAX_CHAIN);
        assert_eq!(drain(1), Err(DispatchError::Runaway));
        drop(chain);
        clear().unwrap();
        assert!(!has_pending());
    }

    #[rstest]
    #[case(MAX_CHAIN - 2, false)]
    #[case(MAX_CHAIN - 1, true)]
    fn retained_continuation_preserves_root_across_empty_queue(
        #[case] delivered: usize,
        #[case] exhausted: bool,
    ) {
        clear().unwrap();
        let continuation = Rc::new(RefCell::new(None));
        let root = reserve(0).unwrap();
        root.slot.chain().delivered.set(delivered);
        root.commit(continuation.clone(), |continuation| {
            *continuation.borrow_mut() = Some(ChainContext::capture());
            true
        });

        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
        assert!(has_pending());
        assert_eq!(clear(), Err(DispatchError::Active));
        reserve(0).unwrap().commit((), |()| true);
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
        let continuation = continuation.borrow_mut().take().unwrap();
        let chain = Rc::downgrade(continuation.chain());
        assert_eq!(continuation.chain().delivered.get(), delivered + 1);
        assert_eq!(
            DISPATCH.with_borrow(|state| state.accounting.bytes.get()),
            CHAIN_BYTES
        );
        let received = Rc::new(RefCell::new(Vec::new()));
        continuation.with_chain(|| {
            reserve(0).unwrap().commit((received.clone(), 23), record);
        });

        drop(continuation);
        assert_eq!(chain.strong_count(), 2);
        let result = drain(1);

        let expected = if exhausted {
            Err(DispatchError::Runaway)
        } else {
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1,
            })
        };

        assert_eq!(result, expected);
        assert_eq!(
            *received.borrow(),
            if exhausted { vec![] } else { vec![23] }
        );
        clear().unwrap();
        assert_eq!(chain.strong_count(), 0);
        assert!(!has_pending());
    }

    #[rstest]
    fn cancelled_and_busy_slots_do_not_charge_chain() {
        clear().unwrap();
        let cancelled = reserve::<()>(0).unwrap();
        let cancelled_chain = Rc::downgrade(cancelled.slot.chain());
        cancelled.slot.chain().delivered.set(MAX_CHAIN);
        drop(cancelled);
        let busy = Rc::new(Cell::new(true));
        let admission = reserve(0).unwrap();
        let chain = admission.slot.chain().clone();
        admission.commit(busy.clone(), |busy| !busy.get());
        assert_eq!(
            drain(2),
            Ok(DrainResult {
                status: DrainStatus::Busy,
                delivered: 0
            })
        );
        assert_eq!(cancelled_chain.strong_count(), 1);
        assert_eq!(chain.delivered.get(), 0);
        busy.set(false);
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
        assert_eq!(chain.delivered.get(), 1);
        drop(chain);
        clear().unwrap();
        assert_eq!(cancelled_chain.strong_count(), 0);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn retained_scope_restores_parent_and_releases_after_failure(#[case] unwind: bool) {
        clear().unwrap();
        let retained = rooted_context();
        let chain = Rc::downgrade(retained.chain());
        let accounting = retained.chain().accounting.clone();

        let result =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let _publication = PublicationScope::enter();
                let parent = ChainContext::capture();
                retained.with_chain(|| {
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        retained.chain()
                    )));
                    reserve(0).unwrap().commit((), |()| true);
                });

                assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                    state.current.as_ref().unwrap(),
                    parent.chain()
                )));
                retained.with_chain(|| {
                    assert!(!unwind, "retained continuation failed");
                    record_failure(DispatchError::InvalidDestination);
                });
            }));

        assert_eq!(result.is_err(), unwind);
        assert_eq!(
            failure(),
            Some(if unwind {
                DispatchError::PublicationUnwound
            } else {
                DispatchError::InvalidDestination
            })
        );
        assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
        assert_eq!(clear(), Err(DispatchError::Active));
        drop(retained);
        assert_eq!(chain.strong_count(), 1);
        clear().unwrap();
        assert_eq!(chain.strong_count(), 0);
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn capture_destruction_preserves_root_until_cleanup(#[case] unwind: bool) {
        struct Capture(std::rc::Weak<Chain>);

        impl Drop for Capture {
            fn drop(&mut self) {
                let chain = self.0.upgrade().unwrap();
                assert!(
                    DISPATCH
                        .with_borrow(|state| Rc::ptr_eq(state.current.as_ref().unwrap(), &chain))
                );
                reserve(0).unwrap().commit((), |()| true);
            }
        }

        clear().unwrap();
        let admission = reserve(0).unwrap();
        let chain = Rc::downgrade(admission.slot.chain());
        admission.commit((Capture(chain.clone()), unwind), |value| {
            assert!(!value.1, "callback failed");
            true
        });

        let result = std::panic::catch_unwind(|| drain(1));
        assert_eq!(result.is_err(), unwind);
        assert_eq!(failure(), unwind.then_some(DispatchError::DeliveryUnwound));
        assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
        assert_eq!(chain.strong_count(), 2 + usize::from(unwind));
        clear().unwrap();
        assert_eq!(chain.strong_count(), 0);
        assert!(!has_pending());
    }

    #[rstest]
    fn cancelled_slots_consume_the_drain_budget() {
        clear().unwrap();
        drop(reserve::<()>(0).unwrap());
        reserve(0).unwrap().commit((), |()| true);
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::BudgetExhausted,
                delivered: 0
            })
        );
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
    }

    #[rstest]
    #[case::on_demand(false)]
    #[case::preallocated(true)]
    fn byte_boundary_includes_inflight_and_variable_payload_storage(#[case] queued: bool) {
        clear().unwrap();
        let _scope = queued.then(QueuedCallbackScope::enter);
        let admission = reserve_to_byte_limit(0);
        drop(PublicationScope::enter());
        assert_eq!(failure(), None);
        assert!(reserve::<Vec<u8>>(0).is_none());
        assert_eq!(failure(), Some(DispatchError::Overflow));
        drop(admission);
        clear().unwrap();
        let payload = Vec::<u8>::with_capacity(137);
        let capacity = payload.capacity();
        let admission = reserve(capacity).unwrap();
        admission.commit(payload, |payload| {
            assert_eq!(
                DISPATCH.with_borrow(|state| state.accounting.bytes.get()),
                CHAIN_BYTES + SLOT_BYTES + payload.capacity() + size_of::<Delivery<Vec<u8>>>()
            );
            true
        });

        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
        let accounting = DISPATCH.with_borrow(|state| state.accounting.clone());
        assert_eq!(accounting.bytes.get(), CHAIN_BYTES);
        clear().unwrap();
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    fn sequence_exhaustion_preserves_previously_reserved_work() {
        clear().unwrap();
        let _scope = PublicationScope::enter();
        DISPATCH.with_borrow_mut(|state| state.sequence = u64::MAX - 1);
        reserve(0).unwrap().commit((), |()| true);
        assert!(reserve::<()>(0).is_none());
        assert_eq!(failure(), Some(DispatchError::SequenceExhausted));
        assert_eq!(DISPATCH.with_borrow(|state| state.pending.len()), 1);
        drop(_scope);
        clear().unwrap();
    }

    #[rstest]
    #[case(MAX_CHAIN - 2, false)]
    #[case(MAX_CHAIN - 1, true)]
    fn data_command_preserves_callback_root_across_empty_queue(
        #[case] delivered: usize,
        #[case] exhausted: bool,
    ) {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let values = received.clone();
        msgbus::register_data_command_endpoint(
            msgbus::MessagingSwitchboard::data_engine_execute(),
            msgbus::TypedIntoHandler::from(move |command| {
                assert_eq!(command, data_command(1));
                reserve(0).unwrap().commit((values.clone(), 23), record);
            }),
        );

        let root = reserve(0).unwrap();
        root.slot.chain().delivered.set(delivered);
        let chain = Rc::downgrade(root.slot.chain());
        let accounting = root.slot.accounting.clone();
        root.commit((), |()| {
            SyncDataCommandSender.execute(data_command(1));
            true
        });

        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
        assert_eq!(accounting.contexts.get(), 1);
        assert_eq!(accounting.bytes.get(), CHAIN_BYTES);
        assert!(has_pending());
        assert_eq!(clear(), Err(DispatchError::Active));
        reserve(0).unwrap().commit((), |()| true);
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
        drain_data_cmd_queue();
        assert_eq!(accounting.contexts.get(), 0);
        assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
        assert_eq!(chain.upgrade().unwrap().delivered.get(), delivered + 1);
        assert_eq!(
            drain(1),
            if exhausted {
                Err(DispatchError::Runaway)
            } else {
                Ok(DrainResult {
                    status: DrainStatus::Empty,
                    delivered: 1,
                })
            },
        );
        assert_eq!(
            *received.borrow(),
            if exhausted { vec![] } else { vec![23] }
        );
        clear().unwrap();
        assert_eq!(chain.strong_count(), 0);
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    fn independent_data_command_blocks_dispatcher_clear() {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_data_command_endpoint(
            msgbus::MessagingSwitchboard::data_engine_execute(),
            msgbus::TypedIntoHandler::from(move |command| {
                assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
                assert_eq!(clear(), Err(DispatchError::Active));
                observed.borrow_mut().push(command);
            }),
        );

        SyncDataCommandSender.execute(data_command(1));
        drain_data_cmd_queue();

        assert_eq!(*received.borrow(), vec![data_command(1)]);
        assert!(data_cmd_queue_is_empty());
        assert_eq!(clear(), Ok(()));
        assert_eq!(failure(), None);
    }

    #[rstest]
    fn independent_data_commands_restore_enclosing_root() {
        clear().unwrap();
        SyncDataCommandSender.execute(data_command(1));
        SyncDataCommandSender.execute(data_command(2));
        assert!(!has_pending());
        assert_eq!(
            DISPATCH.with_borrow(|state| state.accounting.bytes.get()),
            0
        );
        let roots = Rc::new(RefCell::new(Vec::new()));
        let observed = roots.clone();
        msgbus::register_data_command_endpoint(
            msgbus::MessagingSwitchboard::data_engine_execute(),
            msgbus::TypedIntoHandler::from(move |command| {
                assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
                let callback = reserve(0).unwrap();
                if command == data_command(1) {
                    callback.slot.chain().delivered.set(MAX_CHAIN - 1);
                } else {
                    assert_eq!(command, data_command(2));
                }

                observed.borrow_mut().push(callback.slot.chain().clone());
                callback.commit((), |()| true);
            }),
        );

        let parent = rooted_context();
        parent.with_chain(|| {
            drain_data_cmd_queue();
            assert!(
                DISPATCH.with_borrow(|state| Rc::ptr_eq(
                    state.current.as_ref().unwrap(),
                    parent.chain()
                ))
            );
        });

        assert_eq!(
            drain(2),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 2
            })
        );
        let roots = roots.borrow();
        assert_eq!(roots.len(), 2);
        assert!(!Rc::ptr_eq(&roots[0], &roots[1]));
        assert!(!Rc::ptr_eq(&roots[0], parent.chain()));
        assert!(!Rc::ptr_eq(&roots[1], parent.chain()));
        assert_eq!(roots[0].delivered.get(), MAX_CHAIN);
        assert_eq!(roots[1].delivered.get(), 1);
        assert_eq!(parent.chain().delivered.get(), 0);
        assert_eq!(failure(), None);
    }

    #[rstest]
    #[case::success(false)]
    #[case::settlement_error(true)]
    fn data_command_hooks_preserve_settlement_order_and_context(#[case] reject: bool) {
        clear().unwrap();
        let first = rooted_context();
        let second = rooted_context();
        let trace = Rc::new(RefCell::new(Vec::new()));
        let commands = Rc::clone(&trace);
        let current_root = || DISPATCH.with_borrow(|state| state.current.as_ref().map(Rc::as_ptr));
        let record = |tag| trace.borrow_mut().push((tag, current_root()));

        msgbus::register_data_command_endpoint(
            MessagingSwitchboard::data_engine_execute(),
            TypedIntoHandler::from(move |command| {
                let tag = if command == data_command(1) {
                    "first command"
                } else {
                    assert_eq!(command, data_command(2));
                    "second command"
                };

                commands.borrow_mut().push((tag, current_root()));
            }),
        );

        first.with_chain(|| SyncDataCommandSender.execute(data_command(1)));
        second.with_chain(|| SyncDataCommandSender.execute(data_command(2)));

        let first_root = Some(Rc::as_ptr(first.chain()));
        let second_root = Some(Rc::as_ptr(second.chain()));
        assert_ne!(first_root, second_root);

        let result = drain_data_cmd_queue_with(
            || {
                record("armed");
                current_root()
            },
            |root| {
                assert_eq!(root, current_root());
                record("settled");
                anyhow::ensure!(!reject, "Settlement failed");
                Ok(())
            },
        );

        if reject {
            assert_eq!(result.unwrap_err().to_string(), "Settlement failed");
            assert_eq!(
                trace.borrow().as_slice(),
                [
                    ("armed", first_root),
                    ("first command", first_root),
                    ("settled", first_root),
                ]
            );
            assert_eq!(current_root(), None);
            drain_data_cmd_queue_with(
                || record("armed"),
                |()| {
                    record("settled");
                    Ok(())
                },
            )
            .unwrap();
        } else {
            result.unwrap();
        }

        assert_eq!(
            trace.borrow().as_slice(),
            [
                ("armed", first_root),
                ("first command", first_root),
                ("settled", first_root),
                ("armed", second_root),
                ("second command", second_root),
                ("settled", second_root),
            ]
        );
        assert_eq!(current_root(), None);
    }

    #[rstest]
    fn data_command_batch_preserves_order_and_nested_root() {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        let roots = Rc::new(RefCell::new(Vec::new()));
        let chains = roots.clone();
        msgbus::register_data_command_endpoint(
            msgbus::MessagingSwitchboard::data_engine_execute(),
            msgbus::TypedIntoHandler::from(move |command| {
                if command == data_command(1) {
                    // The nested command creates the root before any callback is admitted
                    SyncDataCommandSender.execute(data_command(3));
                }

                {
                    let _publication = PublicationScope::enter();
                    reserve(0).unwrap().commit((), |()| true);
                }

                chains
                    .borrow_mut()
                    .push(DISPATCH.with_borrow(|state| state.current.clone().unwrap()));
                observed.borrow_mut().push(command);
            }),
        );

        SyncDataCommandSender.execute(data_command(1));
        SyncDataCommandSender.execute(data_command(2));
        drain_data_cmd_queue();
        assert_eq!(*received.borrow(), vec![data_command(1), data_command(2)]);
        assert!(!data_cmd_queue_is_empty());
        drain_data_cmd_queue();
        assert_eq!(
            *received.borrow(),
            vec![data_command(1), data_command(2), data_command(3)]
        );
        assert!(data_cmd_queue_is_empty());
        assert_eq!(
            drain(3),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 3
            })
        );
        let roots = roots.borrow();
        assert_eq!(roots.len(), 3);
        assert!(Rc::ptr_eq(&roots[0], &roots[2]));
        assert!(!Rc::ptr_eq(&roots[0], &roots[1]));
        assert_eq!(roots[0].delivered.get(), 2);
        assert_eq!(roots[1].delivered.get(), 1);
        assert_eq!(failure(), None);
    }

    #[rstest]
    fn data_command_batch_stops_at_latched_failure() {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_data_command_endpoint(
            msgbus::MessagingSwitchboard::data_engine_execute(),
            msgbus::TypedIntoHandler::from(move |command| {
                if command == data_command(1) {
                    SyncDataCommandSender.execute(data_command(4));
                    record_failure(DispatchError::Stalled);
                }

                observed.borrow_mut().push(command);
            }),
        );

        for id in [1, 2, 3] {
            SyncDataCommandSender.execute(data_command(id));
        }

        drain_data_cmd_queue();
        let stopped = received.borrow().clone();
        drain_data_cmd_queue();
        let latched = received.borrow().clone();

        // Releasing the latch shows the undispatched batch ahead of the command its handler sent
        DISPATCH.with_borrow_mut(|state| state.error = None);
        drain_data_cmd_queue();

        assert_eq!(stopped, vec![data_command(1)]);
        assert_eq!(latched, vec![data_command(1)]);
        assert_eq!(
            *received.borrow(),
            vec![
                data_command(1),
                data_command(2),
                data_command(3),
                data_command(4)
            ]
        );
        assert!(data_cmd_queue_is_empty());
        clear().unwrap();
    }

    #[rstest]
    #[case(1)]
    #[case(2)]
    #[case(3)]
    fn data_command_unwind_releases_batch_and_preserves_new_commands(#[case] failing: u8) {
        clear().unwrap();
        let mut roots = Vec::new();

        for id in [1, 2, 3] {
            let _publication = PublicationScope::enter();
            SyncDataCommandSender.execute(data_command(id));
            roots
                .push(DISPATCH.with_borrow(|state| Rc::downgrade(state.current.as_ref().unwrap())));
        }

        let failed = usize::from(failing - 1);
        roots[failed].upgrade().unwrap().delivered.set(MAX_CHAIN);
        let accounting = DISPATCH.with_borrow(|state| state.accounting.clone());
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_data_command_endpoint(
            msgbus::MessagingSwitchboard::data_engine_execute(),
            msgbus::TypedIntoHandler::from(move |command: DataCommand| {
                observed.borrow_mut().push(command.clone());
                if command == data_command(failing) {
                    SyncDataCommandSender.execute(data_command(4));
                    panic!("command handler failed");
                }

                if command == data_command(4) {
                    reserve(0)
                        .unwrap()
                        .commit((), |()| panic!("exhausted callback must not run"));
                }
            }),
        );

        let parent = rooted_context();
        parent.with_chain(|| {
            let result = std::panic::catch_unwind(drain_data_cmd_queue);
            assert!(result.is_err());
            assert!(
                DISPATCH.with_borrow(|state| Rc::ptr_eq(
                    state.current.as_ref().unwrap(),
                    parent.chain()
                ))
            );
        });

        drop(parent);

        let mut expected: Vec<_> = (1..=failing).map(data_command).collect();
        assert_eq!(*received.borrow(), expected);

        for (index, root) in roots.iter().enumerate() {
            assert_eq!(root.strong_count(), usize::from(index == failed));
        }

        assert_eq!(accounting.contexts.get(), 1);
        assert_eq!(accounting.bytes.get(), CHAIN_BYTES);
        assert_eq!(failure(), None);
        assert!(!data_cmd_queue_is_empty());
        assert_eq!(clear(), Err(DispatchError::Active));
        drain_data_cmd_queue();
        expected.push(data_command(4));
        assert_eq!(*received.borrow(), expected);
        assert!(data_cmd_queue_is_empty());
        assert_eq!(accounting.contexts.get(), 0);
        assert_eq!(drain(1), Err(DispatchError::Runaway));
        clear().unwrap();
        assert!(roots.iter().all(|root| root.strong_count() == 0));
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn data_command_context_does_not_reserve_callback_storage(#[case] admit_callback: bool) {
        clear().unwrap();
        let admission = reserve_to_byte_limit(0);
        let accounting = admission.slot.accounting.clone();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_data_command_endpoint(
            msgbus::MessagingSwitchboard::data_engine_execute(),
            msgbus::TypedIntoHandler::from(move |command| {
                if admit_callback && command == data_command(1) {
                    assert!(reserve::<()>(0).is_none());
                }

                observed.borrow_mut().push(command);
            }),
        );

        {
            let _scope = ChainScope::enter(Some(admission.slot.chain().clone()));
            SyncDataCommandSender.execute(data_command(1));
        }

        SyncDataCommandSender.execute(data_command(2));
        assert_eq!(accounting.contexts.get(), 1);
        assert_eq!(accounting.count.get(), 1);
        assert_eq!(known_bytes(), MAX_KNOWN_BYTES);
        drain_data_cmd_queue();

        // The overflow latched by the first command leaves the second queued
        let mut dispatched = vec![data_command(1)];
        if !admit_callback {
            dispatched.push(data_command(2));
        }

        assert_eq!(*received.borrow(), dispatched);
        assert_eq!(data_cmd_queue_is_empty(), !admit_callback);
        clear_command_queues();
        assert_eq!(accounting.contexts.get(), 0);
        assert_eq!(accounting.count.get(), 1);
        assert_eq!(known_bytes(), MAX_KNOWN_BYTES);
        assert_eq!(failure(), admit_callback.then_some(DispatchError::Overflow));
        drop(admission);
        clear().unwrap();
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    #[case(CHAIN_BYTES - 1, true)]
    #[case(CHAIN_BYTES, false)]
    #[case(CHAIN_BYTES + 1, false)]
    fn data_command_root_allocation_boundary(#[case] remaining: usize, #[case] overflow: bool) {
        clear().unwrap();
        let admission = reserve_to_byte_limit(remaining);
        let accounting = admission.slot.accounting.clone();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_data_command_endpoint(
            msgbus::MessagingSwitchboard::data_engine_execute(),
            msgbus::TypedIntoHandler::from(move |command| observed.borrow_mut().push(command)),
        );

        {
            let _publication = PublicationScope::enter();
            SyncDataCommandSender.execute(data_command(1));
        }

        assert_eq!(failure(), overflow.then_some(DispatchError::Overflow));
        assert_eq!(accounting.contexts.get(), usize::from(!overflow));
        assert_eq!(
            known_bytes(),
            MAX_KNOWN_BYTES - remaining + if overflow { 0 } else { CHAIN_BYTES }
        );
        drain_data_cmd_queue();

        // An overflow latched by the send leaves the command queued
        let dispatched = if overflow {
            Vec::new()
        } else {
            vec![data_command(1)]
        };

        assert_eq!(*received.borrow(), dispatched);
        assert_eq!(data_cmd_queue_is_empty(), !overflow);
        clear_command_queues();
        assert_eq!(accounting.contexts.get(), 0);
        assert_eq!(known_bytes(), MAX_KNOWN_BYTES - remaining);
        assert_eq!(failure(), overflow.then_some(DispatchError::Overflow));
        drop(admission);
        clear().unwrap();
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn recursive_data_command_drain_restores_root(#[case] unwind: bool) {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        let outer = rooted_context();
        let inner = rooted_context();
        let outer_chain = outer.chain().clone();
        let inner_chain = inner.chain().clone();
        msgbus::register_data_command_endpoint(
            msgbus::MessagingSwitchboard::data_engine_execute(),
            msgbus::TypedIntoHandler::from(move |command| {
                let id = (1..=3).find(|id| command == data_command(*id)).unwrap();
                observed.borrow_mut().push(id);
                if id == 1 {
                    inner.with_chain(|| SyncDataCommandSender.execute(data_command(3)));
                    let result = std::panic::catch_unwind(drain_data_cmd_queue);
                    assert_eq!(
                        result.err().map(|e| *e.downcast::<&str>().unwrap()),
                        unwind.then_some("nested command failed")
                    );
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &outer_chain
                    )));
                    observed.borrow_mut().push(4);
                } else if id == 3 {
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &inner_chain
                    )));

                    assert!(!unwind, "nested command failed");
                }
            }),
        );

        outer.with_chain(|| SyncDataCommandSender.execute(data_command(1)));
        SyncDataCommandSender.execute(data_command(2));
        drain_data_cmd_queue();

        assert_eq!(*received.borrow(), vec![1, 3, 4, 2]);
        assert!(data_cmd_queue_is_empty());
        assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
        assert_eq!(failure(), None);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn queued_data_commands_release_at_thread_exit(#[case] queue_first: bool) {
        struct Observe {
            accounting: Rc<Accounting>,
            root: std::rc::Weak<Chain>,
            result: std::sync::Arc<std::sync::Mutex<Option<(usize, usize, usize)>>>,
        }

        impl Drop for Observe {
            fn drop(&mut self) {
                *self.result.lock().unwrap() = Some((
                    self.accounting.contexts.get(),
                    self.accounting.bytes.get(),
                    self.root.strong_count(),
                ));
            }
        }

        thread_local! {
            static OBSERVE: RefCell<Option<Observe>> = const { RefCell::new(None) };
        }

        let result = std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed = result.clone();

        std::thread::spawn(move || {
            OBSERVE.with_borrow_mut(|observer| {
                if queue_first {
                    assert!(data_cmd_queue_is_empty());
                }

                let context = rooted_context();
                context.with_chain(|| {
                    SyncDataCommandSender.execute(data_command(1));
                    SyncDataCommandSender.execute(data_command(2));
                });

                assert_eq!(context.chain().accounting.contexts.get(), 3);
                *observer = Some(Observe {
                    accounting: context.chain().accounting.clone(),
                    root: Rc::downgrade(context.chain()),
                    result: observed,
                });
            });
        })
        .join()
        .unwrap();

        assert_eq!(*result.lock().unwrap(), Some((0, 0, 0)));
    }

    proptest! {
        #[rstest]
        fn prop_data_command_ancestry(
            nodes in prop::collection::vec((any::<u8>(), any::<bool>()), 1..24),
        ) {
            std::thread::spawn(move || {
                let parents: Vec<_> = nodes.iter().enumerate()
                    .map(|(index, (parent, _))| usize::from(*parent) % (index + 1))
                    .collect();
                let mut ancestors = Vec::new();
                for (index, parent) in parents.iter().copied().enumerate() {
                    ancestors.push(if parent == index { index } else { ancestors[parent] });
                }
                let commands: Vec<_> = (1..=nodes.len() as u8).map(data_command).collect();
                let received = Rc::new(RefCell::new(vec![None; nodes.len()]));
                let observed = received.clone();
                let inputs = commands.clone();
                let links = parents.clone();
                msgbus::register_data_command_endpoint(
                    msgbus::MessagingSwitchboard::data_engine_execute(),
                    msgbus::TypedIntoHandler::from(move |command| {
                        let index = inputs.iter().position(|input| *input == command).unwrap();
                        let scope = nodes[index].1.then(PublicationScope::enter);
                        for (child, parent) in links.iter().enumerate() {
                            if *parent == index && child != index {
                                SyncDataCommandSender.execute(inputs[child].clone());
                            }
                        }
                        let callback = reserve(0).unwrap();
                        assert!(observed.borrow_mut()[index].replace(callback.slot.chain().clone()).is_none());
                        callback.commit((), |()| true);
                        drop(scope);
                    }),
                );

                for (index, parent) in parents.iter().enumerate() {
                    if *parent == index {
                        SyncDataCommandSender.execute(commands[index].clone());
                    }
                }

                for _ in 0..commands.len() {
                    drain_data_cmd_queue();
                }
                assert!(data_cmd_queue_is_empty());
                assert_eq!(drain(commands.len()).unwrap().delivered, commands.len());
                let roots = received.borrow();
                for (index, root) in roots.iter().enumerate() {
                    let root = root.as_ref().unwrap();
                    for (other, other_root) in roots.iter().enumerate() {
                        assert_eq!(Rc::ptr_eq(root, other_root.as_ref().unwrap()), ancestors[index] == ancestors[other]);
                    }
                    assert_eq!(root.delivered.get(), ancestors.iter().filter(|ancestor| **ancestor == ancestors[index]).count());
                }
                assert_eq!(failure(), None);
                assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
                let accounting = DISPATCH.with_borrow(|state| state.accounting.clone());
                drop(roots);
                received.borrow_mut().clear();
                clear().unwrap();
                assert_eq!(accounting.contexts.get(), 0);
                assert_eq!(accounting.count.get(), 0);
                assert_eq!(accounting.bytes.get(), 0);
            }).join().unwrap();
        }

        #[rstest]
        fn prop_data_command_drain_scheduling(
            counts in prop::collection::vec(1_usize..5, 1..9),
            budgets in prop::collection::vec(0_usize..8, 1..17),
        ) {
            std::thread::spawn(move || {
                let commands: Vec<_> = (1..=counts.len() as u8 * 2).map(data_command).collect();
                let received = Rc::new(RefCell::new(Vec::new()));
                let observed = received.clone();
                let delivered = Rc::new(RefCell::new(Vec::new()));
                let values = delivered.clone();
                let inputs = commands.clone();
                let amounts = counts.clone();
                let roots = Rc::new(RefCell::new(Vec::new()));
                let chains = roots.clone();
                msgbus::register_data_command_endpoint(
                    msgbus::MessagingSwitchboard::data_engine_execute(),
                    msgbus::TypedIntoHandler::from(move |command| {
                        let index = inputs.iter().position(|input| *input == command).unwrap();
                        let root = index % amounts.len();
                        if index < amounts.len() {
                            SyncDataCommandSender.execute(inputs[index + amounts.len()].clone());
                        }

                        for _ in 0..amounts[root] {
                            let admission = reserve(0).unwrap();
                            chains.borrow_mut().push(admission.slot.chain().clone());
                            admission.commit((values.clone(), index as u32), record);
                        }
                        observed.borrow_mut().push(command);
                    }),
                );

                for command in &commands[..counts.len()] {
                    SyncDataCommandSender.execute(command.clone());
                }
                drain_data_cmd_queue();
                assert_eq!(*received.borrow(), commands[..counts.len()]);

                for budget in &budgets {
                    drain(*budget).unwrap();
                }
                drain_data_cmd_queue();

                for budget in &budgets {
                    drain(*budget).unwrap();
                }
                drain(usize::MAX).unwrap();
                let expected: Vec<_> = (0..commands.len())
                    .flat_map(|index| std::iter::repeat_n(index as u32, counts[index % counts.len()]))
                    .collect();
                assert_eq!(*received.borrow(), commands);
                assert_eq!(*delivered.borrow(), expected);
                for (root, index) in roots.borrow().iter().zip(&expected) {
                    assert_eq!(root.delivered.get(), counts[*index as usize % counts.len()] * 2);
                }
                assert!(data_cmd_queue_is_empty());
                assert_eq!(failure(), None);
                assert_eq!(DISPATCH.with_borrow(|state| state.accounting.contexts.get()), 0);
                let accounting = DISPATCH.with_borrow(|state| state.accounting.clone());
                roots.borrow_mut().clear();
                clear().unwrap();
                assert_eq!(accounting.count.get(), 0);
                assert_eq!(accounting.bytes.get(), 0);
            }).join().unwrap();
        }
    }

    fn data_command(id: u8) -> DataCommand {
        DataCommand::Subscribe(SubscribeCommand::Quotes(SubscribeQuotes::new(
            InstrumentId::from("AUD/USD.SIM"),
            Some("SIM".into()),
            None,
            nautilus_core::UUID4::from(format!("00000000-0000-4000-8000-{id:012}").as_str()),
            u64::from(id).into(),
            None,
            None,
        )))
    }

    #[rstest]
    fn captured_context_releases_after_dispatcher_teardown() {
        struct Context(Option<(ChainContext, Rc<Accounting>)>);

        impl Drop for Context {
            fn drop(&mut self) {
                let (context, accounting) = self.0.take().unwrap();
                assert!(DISPATCH.try_with(|_| ()).is_err());
                context.with_chain(|| assert!(ChainContext::capture().chain.is_none()));
                drop(context);
                assert_eq!(accounting.contexts.get(), 0);
                assert_eq!(accounting.bytes.get(), 0);
            }
        }

        thread_local! {
            static CONTEXT: RefCell<Context> = const { RefCell::new(Context(None)) };
        }

        std::thread::spawn(|| {
            CONTEXT.with_borrow_mut(|holder| {
                let context = rooted_context();
                let accounting = context.chain().accounting.clone();
                holder.0 = Some((context, accounting));
            });
        })
        .join()
        .unwrap();
    }

    #[rstest]
    fn thread_teardown_rejects_reentry_into_destroyed_dispatcher() {
        struct Teardown(std::sync::Arc<std::sync::atomic::AtomicBool>);

        impl Drop for Teardown {
            fn drop(&mut self) {
                assert!(reserve::<()>(0).is_none());
                assert_eq!(
                    drain(1),
                    Ok(DrainResult {
                        status: DrainStatus::Deferred,
                        delivered: 0
                    })
                );
                self.0.store(true, std::sync::atomic::Ordering::SeqCst);
            }
        }
        let dropped = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let observed = dropped.clone();
        std::thread::spawn(move || {
            reserve(0).unwrap().commit(Teardown(observed), |_| true);
        })
        .join()
        .unwrap();

        assert!(dropped.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[rstest]
    #[case(MAX_CHAIN - 2, false)]
    #[case(MAX_CHAIN - 1, true)]
    fn trading_command_preserves_callback_budget(
        #[case] delivered: usize,
        #[case] exhausted: bool,
    ) {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let values = received.clone();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from(move |command| {
                assert_eq!(command, trading_command(1));
                capture_trading_cmd(trading_message(2));
            }),
        );

        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_execute(),
            TypedIntoHandler::from(move |command| {
                assert_eq!(command, trading_command(2));
                reserve(0).unwrap().commit((values.clone(), 23), record);
            }),
        );

        let root = reserve(0).unwrap();
        root.slot.chain().delivered.set(delivered);
        let chain = Rc::downgrade(root.slot.chain());
        let accounting = root.slot.accounting.clone();
        root.commit((), |()| {
            SyncTradingCommandSender.execute(trading_message(1));
            true
        });

        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
        assert_eq!(accounting.contexts.get(), 1);
        assert_eq!(accounting.bytes.get(), CHAIN_BYTES);
        assert_eq!(clear(), Err(DispatchError::Active));
        reserve(0).unwrap().commit((), |()| true);
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );

        drain_trading_cmd_queue();

        assert!(trading_cmd_queue_is_empty());
        assert!(!trading_cmd_is_dispatching());
        assert_eq!(accounting.contexts.get(), 0);
        assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
        assert_eq!(chain.upgrade().unwrap().delivered.get(), delivered + 1);
        assert_eq!(
            drain(1),
            if exhausted {
                Err(DispatchError::Runaway)
            } else {
                Ok(DrainResult {
                    status: DrainStatus::Empty,
                    delivered: 1,
                })
            }
        );
        assert_eq!(
            *received.borrow(),
            if exhausted { vec![] } else { vec![23] }
        );
        clear().unwrap();
        assert_eq!(chain.strong_count(), 0);
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    fn trading_children_capture_nested_context_and_preserve_depth_first_order() {
        clear().unwrap();
        let nested = rooted_context();
        let nested_chain = nested.chain().clone();
        let received = Rc::new(RefCell::new(Vec::new()));
        let roots = Rc::new(RefCell::new(Vec::new()));

        for endpoint in [
            MessagingSwitchboard::exec_engine_execute(),
            MessagingSwitchboard::risk_engine_execute(),
        ] {
            let observed = received.clone();
            let chains = roots.clone();
            let context = nested.with_chain(ChainContext::capture);
            msgbus::register_trading_command_endpoint(
                endpoint,
                TypedIntoHandler::from(move |command| {
                    let id = command_id(&command);
                    assert_eq!(trading_message(id).endpoint(), endpoint);
                    assert_eq!(clear(), Err(DispatchError::Active));
                    observed.borrow_mut().push(id);
                    if id == 1 {
                        assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
                        capture_trading_cmd(trading_message(3));
                        context.with_chain(|| capture_trading_cmd(trading_message(4)));
                        capture_trading_cmd(trading_message(5));
                        SyncTradingCommandSender.execute(trading_message(7));
                    } else if id == 3 {
                        capture_trading_cmd(trading_message(6));
                    }

                    let callback = reserve(0).unwrap();
                    chains
                        .borrow_mut()
                        .push((id, callback.slot.chain().clone()));
                    callback.commit((), |()| true);
                }),
            );
        }

        SyncTradingCommandSender.execute(trading_message(1));
        SyncTradingCommandSender.execute(trading_message(2));
        nested.with_chain(|| {
            drain_trading_cmd_queue();
            assert!(
                DISPATCH.with_borrow(|state| Rc::ptr_eq(
                    state.current.as_ref().unwrap(),
                    nested.chain()
                ))
            );
        });

        assert_eq!(*received.borrow(), [1, 3, 6, 4, 5, 2]);
        assert!(!trading_cmd_queue_is_empty());
        drain_trading_cmd_queue();
        assert_eq!(*received.borrow(), [1, 3, 6, 4, 5, 2, 7]);
        assert_eq!(
            drain(7),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 7
            })
        );
        let roots = roots.borrow();
        for (id, root) in roots.iter() {
            let expected = match id {
                2 => 1,
                4 => 1,
                _ => 5,
            };

            assert_eq!(root.delivered.get(), expected);
            assert_eq!(Rc::ptr_eq(root, &nested_chain), *id == 4);

            for (other, other_root) in roots.iter() {
                assert_eq!(
                    Rc::ptr_eq(root, other_root),
                    id == other || (!matches!(id, 2 | 4) && !matches!(other, 2 | 4))
                );
            }
        }

        assert!(trading_cmd_queue_is_empty());
        assert!(!trading_cmd_is_dispatching());
        assert_eq!(failure(), None);
    }

    #[rstest]
    #[case(1)]
    #[case(3)]
    fn trading_command_unwind_releases_children_and_batch(#[case] failing: u8) {
        clear().unwrap();
        let parent = rooted_context();
        let abandoned = rooted_context();
        let accounting = parent.chain().accounting.clone();
        let root = Rc::downgrade(parent.chain());
        let abandoned_root = Rc::downgrade(abandoned.chain());
        let child_root = Rc::new(RefCell::new(None::<std::rc::Weak<Chain>>));
        parent.with_chain(|| SyncTradingCommandSender.execute(trading_message(1)));
        abandoned.with_chain(|| SyncTradingCommandSender.execute(trading_message(2)));
        let received = Rc::new(RefCell::new(Vec::new()));
        for endpoint in [
            MessagingSwitchboard::exec_engine_execute(),
            MessagingSwitchboard::risk_engine_execute(),
        ] {
            let observed = received.clone();
            let expected_root = root.clone();
            let child_chain = child_root.clone();
            msgbus::register_trading_command_endpoint(
                endpoint,
                TypedIntoHandler::from(move |command| {
                    let id = command_id(&command);
                    assert_eq!(trading_message(id).endpoint(), endpoint);
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &expected_root.upgrade().unwrap()
                    )));
                    observed.borrow_mut().push(id);
                    if id == 1 {
                        capture_trading_cmd(trading_message(3));
                        let _scope = ChainScope::enter(None);
                        let child = rooted_context();
                        *child_chain.borrow_mut() = Some(Rc::downgrade(child.chain()));
                        child.with_chain(|| capture_trading_cmd(trading_message(4)));
                    }

                    if id == failing {
                        capture_trading_cmd(trading_message(5));
                        SyncTradingCommandSender.execute(trading_message(7));
                        panic!("trading handler failed");
                    }
                }),
            );
        }

        drop(parent);
        drop(abandoned);
        let enclosing = rooted_context();
        enclosing.with_chain(|| {
            let error = std::panic::catch_unwind(drain_trading_cmd_queue).unwrap_err();
            assert_eq!(*error.downcast::<&str>().unwrap(), "trading handler failed");
            assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                state.current.as_ref().unwrap(),
                enclosing.chain()
            )));
        });

        assert_eq!(
            *received.borrow(),
            if failing == 1 { vec![1] } else { vec![1, 3] }
        );
        assert_eq!(abandoned_root.strong_count(), 0);
        assert_eq!(child_root.borrow().as_ref().unwrap().strong_count(), 0);
        assert_eq!(root.strong_count(), 1);
        assert_eq!(accounting.contexts.get(), 2);
        assert_eq!(accounting.bytes.get(), 2 * CHAIN_BYTES);
        assert!(!trading_cmd_is_dispatching());
        assert!(!trading_cmd_queue_is_empty());
        drain_trading_cmd_queue();
        assert_eq!(
            *received.borrow(),
            if failing == 1 {
                vec![1, 7]
            } else {
                vec![1, 3, 7]
            }
        );
        assert!(trading_cmd_queue_is_empty());
        assert_eq!(root.strong_count(), 0);
        assert_eq!(accounting.contexts.get(), 1);
        assert_eq!(failure(), None);
        drop(enclosing);
        clear().unwrap();
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn recursive_trading_drain_restores_context_and_capture_frame(#[case] unwind: bool) {
        clear().unwrap();
        let outer = rooted_context();
        let inner = rooted_context();
        let outer_chain = outer.chain().clone();
        let inner_chain = inner.chain().clone();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from(move |command| {
                let id = command_id(&command);
                observed.borrow_mut().push(id);
                if id == 1 {
                    inner.with_chain(|| SyncTradingCommandSender.execute(trading_message(3)));
                    let result = std::panic::catch_unwind(drain_trading_cmd_queue);
                    assert_eq!(
                        result.err().map(|e| *e.downcast::<&str>().unwrap()),
                        unwind.then_some("inner failed")
                    );
                    assert!(trading_cmd_is_dispatching());
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &outer_chain
                    )));
                    capture_trading_cmd(trading_message(5));
                } else if id == 3 {
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &inner_chain
                    )));
                    assert!(!unwind, "inner failed");
                } else {
                    assert_eq!(id, 5);
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &outer_chain
                    )));
                }
            }),
        );

        outer.with_chain(|| SyncTradingCommandSender.execute(trading_message(1)));
        drain_trading_cmd_queue();
        assert_eq!(*received.borrow(), [1, 3, 5]);
        assert!(!trading_cmd_is_dispatching());
        assert!(trading_cmd_queue_is_empty());
        assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
        assert_eq!(failure(), None);
    }

    #[rstest]
    fn trading_command_batch_stops_at_latched_failure() {
        clear().unwrap();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from(move |command| {
                let id = command_id(&command);
                observed.borrow_mut().push(id);
                if id == 1 {
                    capture_trading_cmd(trading_message(3));
                    record_failure(DispatchError::Stalled);
                    SyncTradingCommandSender.execute(trading_message(7));
                }
            }),
        );

        SyncTradingCommandSender.execute(trading_message(1));
        SyncTradingCommandSender.execute(trading_message(9));
        drain_trading_cmd_queue();
        let stopped = received.borrow().clone();
        drain_trading_cmd_queue();
        let latched = received.borrow().clone();

        // Releasing the latch shows the undispatched batch ahead of the command its handler sent
        DISPATCH.with_borrow_mut(|state| state.error = None);
        drain_trading_cmd_queue();

        // The deferred child completes its parent command after the failure is latched
        assert_eq!(stopped, [1, 3]);
        assert_eq!(latched, [1, 3]);
        assert_eq!(*received.borrow(), [1, 3, 9, 7]);
        assert!(trading_cmd_queue_is_empty());
        clear().unwrap();
    }

    #[rstest]
    #[case(CHAIN_BYTES - 1, true)]
    #[case(CHAIN_BYTES, false)]
    #[case(CHAIN_BYTES + 1, false)]
    fn trading_command_root_allocation_boundary(#[case] remaining: usize, #[case] overflow: bool) {
        clear().unwrap();
        let admission = reserve_to_byte_limit(remaining);
        let accounting = admission.slot.accounting.clone();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from(move |command| {
                let id = command_id(&command);
                observed.borrow_mut().push(id);
                if id == 1 {
                    capture_trading_cmd(trading_message(3));
                    capture_trading_cmd(trading_message(5));
                }
            }),
        );

        {
            let _publication = PublicationScope::enter();
            SyncTradingCommandSender.execute(trading_message(1));
        }

        assert_eq!(failure(), overflow.then_some(DispatchError::Overflow));
        assert_eq!(accounting.contexts.get(), usize::from(!overflow));
        assert_eq!(accounting.count.get(), 1);
        assert_eq!(
            known_bytes(),
            MAX_KNOWN_BYTES - remaining + if overflow { 0 } else { CHAIN_BYTES }
        );
        drain_trading_cmd_queue();

        // An overflow latched by the send leaves the command queued
        let dispatched = if overflow { Vec::new() } else { vec![1, 3, 5] };
        assert_eq!(*received.borrow(), dispatched);
        assert_eq!(trading_cmd_queue_is_empty(), !overflow);
        clear_command_queues();
        assert_eq!(accounting.contexts.get(), 0);
        assert_eq!(accounting.count.get(), 1);
        assert_eq!(known_bytes(), MAX_KNOWN_BYTES - remaining);
        assert_eq!(failure(), overflow.then_some(DispatchError::Overflow));
        drop(admission);
        clear().unwrap();
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn trading_command_admission_ignores_callback_limits(#[case] limit_count: bool) {
        clear().unwrap();

        let admission = if limit_count {
            reserve::<()>(0).unwrap()
        } else {
            reserve_to_byte_limit(0)
        };

        if limit_count {
            let _scope = ChainScope::enter(Some(admission.slot.chain().clone()));

            for _ in 1..MAX_PENDING {
                drop(reserve::<()>(0).unwrap());
            }
        }

        let accounting = admission.slot.accounting.clone();

        let count = if limit_count { MAX_PENDING } else { 1 };
        assert_eq!(accounting.count.get(), count);
        let bytes = accounting.bytes.get();
        let root = Rc::downgrade(admission.slot.chain());
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from(move |command| {
                let id = command_id(&command);
                observed.borrow_mut().push(id);
                assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                    state.current.as_ref().unwrap(),
                    &root.upgrade().unwrap()
                )));

                if id == 1 {
                    capture_trading_cmd(trading_message(3));
                    assert!(reserve::<()>(0).is_none());
                    capture_trading_cmd(trading_message(5));
                    SyncTradingCommandSender.execute(trading_message(7));
                }
            }),
        );

        {
            let _scope = ChainScope::enter(Some(admission.slot.chain().clone()));
            SyncTradingCommandSender.execute(trading_message(1));
        }

        drain_trading_cmd_queue();
        assert_eq!(*received.borrow(), [1, 3, 5]);
        assert_eq!(accounting.contexts.get(), 1);

        // The overflow latched by the first command leaves the command it sent queued
        drain_trading_cmd_queue();
        assert_eq!(*received.borrow(), [1, 3, 5]);
        assert!(!trading_cmd_queue_is_empty());
        clear_command_queues();
        assert_eq!(accounting.contexts.get(), 0);
        assert_eq!(accounting.count.get(), count);
        assert_eq!(accounting.bytes.get(), bytes);
        assert_eq!(failure(), Some(DispatchError::Overflow));
        drop(admission);
        clear().unwrap();
        assert_eq!(accounting.count.get(), 0);
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    fn trading_command_only_ingress_allocates_no_root() {
        clear().unwrap();
        let accounting = DISPATCH.with_borrow(|state| state.accounting.clone());
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from(move |command| {
                assert_eq!(command, trading_command(1));
                assert_eq!(clear(), Err(DispatchError::Active));
                assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
            }),
        );

        SyncTradingCommandSender.execute(trading_message(1));
        assert_eq!(accounting.contexts.get(), 0);
        assert_eq!(accounting.bytes.get(), 0);
        drain_trading_cmd_queue();
        assert_eq!(accounting.contexts.get(), 0);
        assert_eq!(accounting.bytes.get(), 0);
        assert_eq!(failure(), None);
        clear().unwrap();
    }

    #[rstest]
    fn trading_and_data_commands_share_originating_root() {
        clear().unwrap();
        let context = rooted_context();
        let root = context.chain().clone();
        let expected = root.clone();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from(move |command| {
                assert_eq!(command, trading_command(1));
                assert!(
                    DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &expected
                    ))
                );
                SyncDataCommandSender.execute(data_command(1));
            }),
        );

        let expected = root.clone();
        msgbus::register_data_command_endpoint(
            MessagingSwitchboard::data_engine_execute(),
            TypedIntoHandler::from(move |command| {
                assert_eq!(command, data_command(1));
                assert!(
                    DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &expected
                    ))
                );
                SyncTradingCommandSender.execute(trading_message(2));
            }),
        );

        let expected = root.clone();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_execute(),
            TypedIntoHandler::from(move |command| {
                assert_eq!(command, trading_command(2));
                let callback = reserve(0).unwrap();
                assert!(Rc::ptr_eq(callback.slot.chain(), &expected));
                callback.commit((), |()| true);
            }),
        );

        context.with_chain(|| SyncTradingCommandSender.execute(trading_message(1)));
        drop(context);
        drain_trading_cmd_queue();
        drain_data_cmd_queue();
        drain_trading_cmd_queue();
        assert_eq!(
            drain(1),
            Ok(DrainResult {
                status: DrainStatus::Empty,
                delivered: 1
            })
        );
        assert_eq!(root.delivered.get(), 1);
        assert_eq!(root.accounting.contexts.get(), 0);
        assert_eq!(root.accounting.bytes.get(), CHAIN_BYTES);
        assert_eq!(failure(), None);
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn queued_trading_commands_release_at_thread_exit(#[case] queue_first: bool) {
        struct Observe {
            accounting: Rc<Accounting>,
            root: std::rc::Weak<Chain>,
            result: std::sync::Arc<std::sync::Mutex<Option<(usize, usize, usize)>>>,
        }

        impl Drop for Observe {
            fn drop(&mut self) {
                *self.result.lock().unwrap() = Some((
                    self.accounting.contexts.get(),
                    self.accounting.bytes.get(),
                    self.root.strong_count(),
                ));
            }
        }
        thread_local! {
            static OBSERVE: RefCell<Option<Observe>> = const { RefCell::new(None) };
        }
        let result = std::sync::Arc::new(std::sync::Mutex::new(None));
        let observed = result.clone();

        std::thread::spawn(move || {
            OBSERVE.with_borrow_mut(|observer| {
                if queue_first {
                    assert!(trading_cmd_queue_is_empty());
                }

                let context = rooted_context();
                context.with_chain(|| {
                    SyncTradingCommandSender.execute(trading_message(1));
                    SyncTradingCommandSender.execute(trading_message(2));
                });

                assert_eq!(context.chain().accounting.contexts.get(), 3);
                *observer = Some(Observe {
                    accounting: context.chain().accounting.clone(),
                    root: Rc::downgrade(context.chain()),
                    result: observed,
                });
            });
        })
        .join()
        .unwrap();

        assert_eq!(*result.lock().unwrap(), Some((0, 0, 0)));
    }

    proptest! {
        #[rstest]
        fn prop_trading_command_ancestry_and_order(
            nodes in prop::collection::vec((any::<u8>(), any::<bool>(), any::<bool>(), any::<bool>()), 1..24),
            budgets in prop::collection::vec(0_usize..8, 1..12),
            panic_at in prop::option::of(any::<u8>()),
        ) {
            std::thread::spawn(move || {
                let failing = panic_at.map(|index| usize::from(index) % nodes.len());
                let parents: Vec<_> = nodes.iter().enumerate().map(|(i, (parent, _, _, _))| usize::from(*parent) % (i + 1)).collect();
                let mut ancestors = Vec::new();
                for (i, parent) in parents.iter().copied().enumerate() {
                    ancestors.push(if parent == i || nodes[i].3 { i } else { ancestors[parent] });
                }
                let mut pending: VecDeque<_> = parents.iter().enumerate().filter_map(|(i, parent)| (i == *parent).then_some(i)).collect();
                let mut expected = Vec::new();
                let mut drains = Vec::new();
                while !pending.is_empty() {
                    let batch: Vec<_> = pending.drain(..).collect();
                    let mut panicked = false;

                    for index in batch {
                        if !visit_commands(index, &parents, &nodes, &mut expected, &mut pending, failing) {
                            panicked = true;
                            break;
                        }
                    }
                    drains.push((expected.clone(), pending.len(), panicked));
                }
                let received = Rc::new(RefCell::new(Vec::new()));
                let roots = Rc::new(RefCell::new(vec![None; nodes.len()]));

                for endpoint in [MessagingSwitchboard::exec_engine_execute(), MessagingSwitchboard::risk_engine_execute()] {
                    let observed = received.clone();
                    let chains = roots.clone();
                    let links = parents.clone();
                    let inputs = nodes.clone();
                    msgbus::register_trading_command_endpoint(endpoint, TypedIntoHandler::from(move |command| {
                        let id = command_id(&command);
                        assert_eq!(trading_message(id).endpoint(), endpoint);
                        let index = usize::from(id - 1);
                        let scope = inputs[index].2.then(PublicationScope::enter);
                        for (child, parent) in links.iter().enumerate() {
                            if *parent == index && child != index {
                                let _scope = inputs[child].3.then(|| ChainScope::enter(None));
                                let message = trading_message(child as u8 + 1);
                                if inputs[child].1 { capture_trading_cmd(message); } else { SyncTradingCommandSender.execute(message); }
                            }
                        }
                        let callback = reserve(0).unwrap();
                        assert!(chains.borrow_mut()[index].replace(callback.slot.chain().clone()).is_none());
                        observed.borrow_mut().push(index);
                        callback.commit((), |()| true);
                        drop(scope);

                        assert!(Some(index) != failing, "trading handler failed");
                    }));
                }

                for (i, parent) in parents.iter().enumerate() {
                    if i == *parent { SyncTradingCommandSender.execute(trading_message(i as u8 + 1)); }
                }
                assert_eq!(DISPATCH.with_borrow(|state| state.accounting.bytes.get()), 0);
                let enclosing = rooted_context();
                let accounting = enclosing.chain().accounting.clone();
                let mut delivered = 0;

                for (i, (visited, queued, panicked)) in drains.iter().enumerate() {
                    enclosing.with_chain(|| {
                        let result = std::panic::catch_unwind(drain_trading_cmd_queue);
                        assert_eq!(result.err().map(|e| *e.downcast::<&str>().unwrap()), panicked.then_some("trading handler failed"));
                        assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(state.current.as_ref().unwrap(), enclosing.chain())));
                    });
                    assert_eq!(*received.borrow(), *visited);
                    assert_eq!(trading_cmd_queue_is_empty(), *queued == 0);
                    assert!(!trading_cmd_is_dispatching());
                    assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
                    assert_eq!(accounting.contexts.get(), *queued + 1);
                    let remaining = visited.len() - delivered;
                    let count = remaining.min(budgets[i % budgets.len()]);
                    assert_eq!(drain(budgets[i % budgets.len()]), Ok(DrainResult { status: if remaining > count { DrainStatus::BudgetExhausted } else { DrainStatus::Empty }, delivered: count }));
                    delivered += count;
                    assert_eq!(accounting.count.get(), visited.len() - delivered);
                }
                assert_eq!(drain(usize::MAX), Ok(DrainResult { status: DrainStatus::Empty, delivered: expected.len() - delivered }));
                let chains = roots.borrow();
                for (i, root) in chains.iter().enumerate() {
                    assert_eq!(root.is_some(), expected.contains(&i));
                    if let Some(root) = root {
                        assert_eq!(root.delivered.get(), expected.iter().filter(|index| ancestors[**index] == ancestors[i]).count());
                        for (j, other) in chains.iter().enumerate() {
                            if let Some(other) = other {
                                assert_eq!(Rc::ptr_eq(root, other), ancestors[i] == ancestors[j]);
                            }
                        }
                    }
                }
                assert_eq!(enclosing.chain().delivered.get(), 0);
                assert_eq!(failure(), None);
                drop(chains);
                roots.borrow_mut().clear();
                drop(enclosing);
                clear().unwrap();
                assert_eq!((accounting.contexts.get(), accounting.count.get(), accounting.bytes.get()), (0, 0, 0));
            }).join().unwrap_or_else(|e| std::panic::resume_unwind(e));
        }
    }

    #[rstest]
    #[case(false)]
    #[case(true)]
    fn public_trading_dispatch_restores_synchronous_capture_frame(#[case] unwind: bool) {
        clear().unwrap();
        let context = rooted_context();
        let expected = context.chain().clone();
        let received = Rc::new(RefCell::new(Vec::new()));
        let observed = received.clone();
        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::exec_engine_execute(),
            TypedIntoHandler::from(move |command| {
                let id = command_id(&command);
                observed.borrow_mut().push(id);
                assert!(
                    DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &expected
                    ))
                );

                if id == 1 {
                    let contexts = expected.accounting.contexts.get();
                    let result = std::panic::catch_unwind(|| trading_message(2).dispatch());

                    if unwind {
                        assert_eq!(
                            *result.unwrap_err().downcast::<&str>().unwrap(),
                            "unscoped handler failed"
                        );
                    } else {
                        let children = result.unwrap();
                        assert_eq!(children.len(), 1);
                        assert_eq!(children[0].command(), &trading_command(4));
                        assert_eq!(children[0].endpoint(), trading_message(4).endpoint());
                        drop(children);
                    }

                    assert_eq!(expected.accounting.contexts.get(), contexts);
                    assert!(trading_cmd_is_dispatching());
                    capture_trading_cmd(trading_message(3));
                }
            }),
        );

        msgbus::register_trading_command_endpoint(
            MessagingSwitchboard::risk_engine_execute(),
            TypedIntoHandler::from(move |command| {
                assert_eq!(command, trading_command(2));
                capture_trading_cmd(trading_message(4));
                assert!(!unwind, "unscoped handler failed");
            }),
        );

        context.with_chain(|| SyncTradingCommandSender.execute(trading_message(1)));
        drain_trading_cmd_queue();
        assert_eq!(*received.borrow(), [1, 3]);
        assert!(trading_cmd_queue_is_empty());
        assert!(!trading_cmd_is_dispatching());
        assert_eq!(context.chain().accounting.contexts.get(), 1);
        assert_eq!(failure(), None);
    }

    #[rstest]
    fn public_trading_dispatch_children_remain_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}
        assert_send_sync::<TradingCommandMessage>();
        let input = trading_message(1);

        let children = std::thread::spawn(move || {
            msgbus::register_trading_command_endpoint(
                input.endpoint(),
                TypedIntoHandler::from(|command| {
                    assert_eq!(command, trading_command(1));
                    capture_trading_cmd(trading_message(2));
                }),
            );

            let children = input.dispatch();
            assert!(!trading_cmd_is_dispatching());
            assert_eq!(
                DISPATCH.with_borrow(|state| state.accounting.contexts.get()),
                0
            );
            assert_eq!(
                DISPATCH.with_borrow(|state| state.accounting.bytes.get()),
                0
            );
            children
        })
        .join()
        .unwrap();

        assert_eq!(children.len(), 1);
        let child = children.into_iter().next().unwrap();
        assert_eq!(child.command(), &trading_command(2));
        assert_eq!(child.endpoint(), trading_message(2).endpoint());

        std::thread::spawn(move || {
            let received = Rc::new(RefCell::new(Vec::new()));
            let observed = received.clone();
            msgbus::register_trading_command_endpoint(
                child.endpoint(),
                TypedIntoHandler::from(move |command| {
                    observed.borrow_mut().push(command);
                }),
            );

            assert!(child.dispatch().is_empty());
            assert_eq!(*received.borrow(), [trading_command(2)]);
            assert!(!trading_cmd_is_dispatching());
        })
        .join()
        .unwrap();
    }

    fn visit_commands(
        index: usize,
        parents: &[usize],
        nodes: &[(u8, bool, bool, bool)],
        visited: &mut Vec<usize>,
        pending: &mut VecDeque<usize>,
        failing: Option<usize>,
    ) -> bool {
        visited.push(index);
        let children: Vec<_> = parents
            .iter()
            .enumerate()
            .filter_map(|(i, parent)| (*parent == index && i != index).then_some(i))
            .collect();
        pending.extend(children.iter().copied().filter(|child| !nodes[*child].1));

        if failing == Some(index) {
            return false;
        }

        for child in children {
            if nodes[child].1 && !visit_commands(child, parents, nodes, visited, pending, failing) {
                return false;
            }
        }

        true
    }

    fn trading_message(id: u8) -> TradingCommandMessage {
        let endpoint = if id % 2 == 1 {
            MessagingSwitchboard::exec_engine_execute()
        } else {
            MessagingSwitchboard::risk_engine_execute()
        };

        TradingCommandMessage::new(endpoint, trading_command(id))
    }

    fn trading_command(id: u8) -> TradingCommand {
        TradingCommand::QueryAccount(QueryAccount::new(
            "TRADER-001".into(),
            Some("SIM".into()),
            "SIM-002".into(),
            UUID4::from(format!("00000000-0000-4000-8000-{id:012}").as_str()),
            u64::from(id).into(),
            None,
            None,
        ))
    }

    fn command_id(command: &TradingCommand) -> u8 {
        let TradingCommand::QueryAccount(command) = command else {
            panic!("expected account query")
        };

        let id = command.ts_init.as_u64() as u8;
        assert_eq!(
            TradingCommand::QueryAccount(command.clone()),
            trading_command(id)
        );
        id
    }

    #[rstest]
    fn shared_publication_reuses_allocation_and_releases_accounting_on_last_drop() {
        #[derive(Clone)]
        struct DropTracker {
            bytes_at_drop: Rc<Cell<Option<usize>>>,
            accounting: Rc<Accounting>,
            access_dispatch: bool,
        }

        impl Drop for DropTracker {
            fn drop(&mut self) {
                if self.access_dispatch {
                    DISPATCH.with_borrow(|_| {});
                    SHARED.with_borrow(|state| {
                        assert!(state.shared.is_none());
                    });
                }
                self.bytes_at_drop.set(Some(self.accounting.bytes.get()));
            }
        }

        clear().unwrap();
        let _queued = QueuedCallbackScope::enter();
        let accounting = DISPATCH.with_borrow(|state| Rc::clone(&state.accounting));
        let bytes_at_drop = Rc::new(Cell::new(None));
        let event = DropTracker {
            bytes_at_drop: Rc::clone(&bytes_at_drop),
            accounting: Rc::clone(&accounting),
            access_dispatch: false,
        };
        let other = DropTracker {
            bytes_at_drop: Rc::new(Cell::new(None)),
            accounting: Rc::clone(&accounting),
            access_dispatch: false,
        };
        let heap_bytes = 64;
        let shared_bytes =
            heap_bytes + size_of::<SharedPayload<DropTracker>>() + 2 * size_of::<usize>();
        let slot_bytes = size_of::<Delivery<Rc<SharedPayload<DropTracker>>>>() + SLOT_BYTES;

        // Outside a shared scope, reserve_shared falls back to owned storage without measuring
        assert!(matches!(
            reserve_shared::<Rc<SharedPayload<DropTracker>>, DropTracker>(&event, || {
                panic!("fallback must not invoke heap_bytes")
            }),
            SharedAdmission::FallbackOwned(None)
        ));

        let ptr_first;
        let ptr_second;

        {
            let mut scope = PublicationScope::enter();
            let _shared = scope.share(&event);

            let SharedAdmission::Admitted(first, SharedSlot::Reserved(reservation)) =
                reserve_shared::<Rc<SharedPayload<DropTracker>>, DropTracker>(&event, || {
                    heap_bytes
                })
            else {
                panic!("expected initial shared reservation");
            };
            let first_shared = reservation.commit(event.clone());
            ptr_first = Rc::as_ptr(&first_shared);
            assert_eq!(
                accounting.bytes.get(),
                CHAIN_BYTES + slot_bytes + shared_bytes
            );
            first.commit(first_shared, |_| true);

            // Cached hit must not recompute heap_bytes
            let SharedAdmission::Admitted(second, SharedSlot::Cached(second_shared)) =
                reserve_shared::<Rc<SharedPayload<DropTracker>>, DropTracker>(&event, || {
                    panic!("cached hit must not recompute heap_bytes")
                })
            else {
                panic!("expected cached shared payload");
            };
            ptr_second = Rc::as_ptr(&second_shared);
            assert_eq!(ptr_first, ptr_second);
            assert_eq!(
                accounting.bytes.get(),
                CHAIN_BYTES + 2 * slot_bytes + shared_bytes
            );
            second.commit(second_shared, |_| true);

            // A distinct local address inside the same scope does not hit the shared slot
            assert!(matches!(
                reserve_shared::<Rc<SharedPayload<DropTracker>>, DropTracker>(&other, || {
                    panic!("mismatched address must not invoke heap_bytes")
                }),
                SharedAdmission::FallbackOwned(None)
            ));
        }

        // Dropping PublicationScope keeps shared bytes charged while slots remain pending
        assert_eq!(bytes_at_drop.get(), None);
        assert_eq!(drain(1).unwrap().delivered, 1);
        assert_eq!(bytes_at_drop.get(), None);
        assert_eq!(
            accounting.bytes.get(),
            CHAIN_BYTES + slot_bytes + shared_bytes
        );

        // Last shared slot drops payload before returning its storage charge
        assert_eq!(drain(1).unwrap().delivered, 1);
        assert!(
            bytes_at_drop
                .get()
                .is_some_and(|bytes| bytes >= shared_bytes)
        );
        assert_eq!(drain(1).unwrap().status, DrainStatus::Empty);

        // Equal address with distinct TypeId falls back to owned storage
        {
            #[repr(C)]
            struct Wrapper(Vec<u8>);
            let wrapped = Wrapper(vec![7_u8; 16]);
            let mut scope = PublicationScope::enter();
            let _shared = scope.share(&wrapped);
            assert_eq!(
                NonNull::from(&wrapped).cast::<()>(),
                NonNull::from(&wrapped.0).cast::<()>()
            );
            assert!(matches!(
                reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&wrapped.0, || {
                    panic!("mismatched TypeId must not invoke heap_bytes")
                }),
                SharedAdmission::FallbackOwned(None)
            ));
        }

        // Guard drop releases the last shared payload outside DISPATCH borrow
        let guard_drop_bytes = Rc::new(Cell::new(None));
        let guard_event = DropTracker {
            bytes_at_drop: Rc::clone(&guard_drop_bytes),
            accounting: Rc::clone(&accounting),
            access_dispatch: true,
        };
        {
            let mut scope = PublicationScope::enter();
            let _shared = scope.share(&guard_event);
            let SharedAdmission::Admitted(slot, SharedSlot::Reserved(reservation)) =
                reserve_shared::<Rc<SharedPayload<DropTracker>>, DropTracker>(&guard_event, || {
                    heap_bytes
                })
            else {
                panic!("expected shared reservation");
            };
            let shared = reservation.commit(guard_event.clone());
            drop(slot);
            drop(shared);
        }
        assert!(
            guard_drop_bytes
                .get()
                .is_some_and(|bytes| bytes >= shared_bytes)
        );
        assert_eq!(drain(1).unwrap().status, DrainStatus::Empty);

        drop(_queued);
        clear().unwrap();
        assert_eq!(accounting.bytes.get(), 0);
    }

    #[rstest]
    fn shared_publication_handles_nesting_cancellation_overflow_unwind_and_clear() {
        clear().unwrap();
        let _queued = QueuedCallbackScope::enter();
        let accounting = DISPATCH.with_borrow(|state| Rc::clone(&state.accounting));
        let outer = vec![1_u8; 32];
        let inner = vec![2_u8; 32];
        let slot_bytes = size_of::<Delivery<Rc<SharedPayload<Vec<u8>>>>>() + SLOT_BYTES;

        {
            let mut outer_scope = PublicationScope::enter();
            let _outer_shared = outer_scope.share(&outer);

            // Uncommitted reservation immediately refunds shared bytes and leaves cache empty
            let cancelled = reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&outer, || 32);
            assert!(matches!(
                cancelled,
                SharedAdmission::Admitted(_, SharedSlot::Reserved(_))
            ));
            drop(cancelled);
            assert_eq!(accounting.bytes.get(), CHAIN_BYTES + slot_bytes);

            let SharedAdmission::Admitted(first, SharedSlot::Reserved(reservation)) =
                reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&outer, || 32)
            else {
                panic!("expected fresh shared reservation after cancellation");
            };
            let outer_rc = reservation.commit(outer.clone());
            first.commit(Rc::clone(&outer_rc), |_| true);

            // Nested unshared scope isolates outer shared payload
            {
                let _unshared = PublicationScope::enter();
                assert!(matches!(
                    reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&outer, || {
                        panic!("unshared scope must not invoke heap_bytes")
                    }),
                    SharedAdmission::FallbackOwned(None)
                ));
            }

            // Nested shared scope caches inner payload and restores outer on drop
            {
                let mut inner_scope = PublicationScope::enter();
                let _inner_shared = inner_scope.share(&inner);
                let SharedAdmission::Admitted(inner_first, SharedSlot::Reserved(res)) =
                    reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&inner, || 32)
                else {
                    panic!("expected inner shared reservation");
                };
                let inner_rc = res.commit(inner.clone());
                inner_first.commit(Rc::clone(&inner_rc), |_| true);

                let SharedAdmission::Admitted(inner_second, SharedSlot::Cached(cached)) =
                    reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&inner, || {
                        panic!("cached hit must not recompute heap_bytes")
                    })
                else {
                    panic!("expected inner cached payload");
                };
                assert!(Rc::ptr_eq(&inner_rc, &cached));
                inner_second.commit(cached, |_| true);
            }

            // Outer shared payload is restored for later subscribers
            let SharedAdmission::Admitted(second, SharedSlot::Cached(cached)) =
                reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&outer, || {
                    panic!("cached hit must not recompute heap_bytes")
                })
            else {
                panic!("expected restored outer cached payload");
            };
            assert!(Rc::ptr_eq(&outer_rc, &cached));
            second.commit(cached, |_| true);
        }

        drop(_queued);
        clear().unwrap();
        assert_eq!(accounting.bytes.get(), 0);

        // Overflow on first shared admission rejects without caching
        for overflow_bytes in [MAX_KNOWN_BYTES, usize::MAX] {
            let _queued = QueuedCallbackScope::enter();
            let accounting = DISPATCH.with_borrow(|state| Rc::clone(&state.accounting));
            {
                let mut scope = PublicationScope::enter();
                let _shared = scope.share(&outer);
                assert!(matches!(
                    reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&outer, || {
                        overflow_bytes
                    }),
                    SharedAdmission::Rejected
                ));
                assert_eq!(failure(), Some(DispatchError::Overflow));
                assert!(SHARED.with_borrow(|state| {
                    state
                        .shared
                        .as_ref()
                        .is_some_and(|shared| shared.payload.is_none())
                }));
            }
            drop(_queued);
            clear().unwrap();
            assert_eq!(accounting.bytes.get(), 0);
        }

        // Overflow on cached second subscriber leaves first committed slot intact
        {
            let _queued = QueuedCallbackScope::enter();
            let accounting = DISPATCH.with_borrow(|state| Rc::clone(&state.accounting));
            let shared_header = size_of::<SharedPayload<Vec<u8>>>() + 2 * size_of::<usize>();
            let probe = reserve::<()>(0).unwrap();
            let queue_bytes = DISPATCH.with_borrow(|state| {
                state.pending.capacity() * size_of::<((u64, u64), Rc<Slot>)>()
            });
            drop(probe);
            assert_eq!(drain(1).unwrap().status, DrainStatus::Empty);

            let first_heap =
                MAX_KNOWN_BYTES - queue_bytes - CHAIN_BYTES - slot_bytes - shared_header;
            {
                let mut scope = PublicationScope::enter();
                let _shared = scope.share(&outer);
                let SharedAdmission::Admitted(first, SharedSlot::Reserved(res)) =
                    reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&outer, || first_heap)
                else {
                    panic!("expected first shared reservation at byte limit");
                };
                first.commit(res.commit(outer.clone()), |_| true);
                assert!(matches!(
                    reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&outer, || {
                        panic!("cached hit must not recompute heap_bytes")
                    }),
                    SharedAdmission::Rejected
                ));
                assert_eq!(failure(), Some(DispatchError::Overflow));
            }
            drop(_queued);
            clear().unwrap();
            assert_eq!(accounting.bytes.get(), 0);
        }

        // Caught inner unwind restores outer saved slot, and full unwind clears both scopes
        {
            let _queued = QueuedCallbackScope::enter();
            let accounting = DISPATCH.with_borrow(|state| Rc::clone(&state.accounting));
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut outer_scope = PublicationScope::enter();
                let _outer_shared = outer_scope.share(&outer);
                let SharedAdmission::Admitted(first, SharedSlot::Reserved(res)) =
                    reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&outer, || 32)
                else {
                    panic!("expected outer shared reservation");
                };
                let outer_rc = res.commit(outer.clone());
                first.commit(Rc::clone(&outer_rc), |_| true);

                // A failing nested enter must not move the outer shared slot onto saved_shared
                DISPATCH.with_borrow_mut(|_| {
                    assert!(std::panic::catch_unwind(PublicationScope::enter).is_err());
                });
                assert!(has_shared_publication());

                let inner_err = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    let mut inner_scope = PublicationScope::enter();
                    let _inner_shared = inner_scope.share(&inner);
                    panic!("injected inner publication unwind");
                }));
                assert!(inner_err.is_err());
                assert!(SHARED.with_borrow(|state| {
                    state.saved_shared.is_empty()
                        && state
                            .shared
                            .as_ref()
                            .and_then(|shared| shared.payload.as_ref())
                            .is_some_and(|cached| {
                                Rc::ptr_eq(
                                    &Rc::clone(cached)
                                        .downcast::<SharedPayload<Vec<u8>>>()
                                        .unwrap(),
                                    &outer_rc,
                                )
                            })
                }));

                let mut inner_scope = PublicationScope::enter();
                let _inner_shared = inner_scope.share(&inner);
                panic!("injected propagating nested unwind");
            }));
            assert!(result.is_err());
            assert_eq!(failure(), Some(DispatchError::PublicationUnwound));
            assert!(
                SHARED.with_borrow(|state| {
                    state.shared.is_none() && state.saved_shared.is_empty()
                })
            );
            drop(_queued);
            clear().unwrap();
            assert_eq!(accounting.bytes.get(), 0);
        }

        // Payload destructor panic still refunds SharedCharge bytes
        {
            struct PanicDrop(bool);

            impl Drop for PanicDrop {
                fn drop(&mut self) {
                    assert!(!self.0, "injected payload drop panic");
                }
            }

            let _queued = QueuedCallbackScope::enter();
            let accounting = DISPATCH.with_borrow(|state| Rc::clone(&state.accounting));
            let sentinel = PanicDrop(false);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                let mut scope = PublicationScope::enter();
                let _shared = scope.share(&sentinel);
                let SharedAdmission::Admitted(slot, SharedSlot::Reserved(res)) =
                    reserve_shared::<Rc<SharedPayload<PanicDrop>>, PanicDrop>(&sentinel, || 64)
                else {
                    panic!("expected shared reservation");
                };
                let shared = res.commit(PanicDrop(true));
                drop(slot);
                drop(shared);
            }));
            assert!(result.is_err());
            drop(_queued);
            clear().unwrap();
            assert_eq!(accounting.bytes.get(), 0);
        }
    }

    #[rstest]
    fn shared_publication_skips_non_shareable_and_zero_heap_payloads() {
        use nautilus_model::data::{
            DataType, OrderBookDelta, OrderBookDeltas, stubs::stub_custom_data,
        };

        use crate::signal::Signal;

        clear().unwrap();
        *msgbus::get_message_bus().borrow_mut() = msgbus::MessageBus::default();

        // Single-subscriber heap publication skips shared-slot setup; two subscribers arm it
        let instrument_id = InstrumentId::from("AUD/USD.SIM");
        let topic = msgbus::switchboard::get_book_deltas_topic(instrument_id);
        let deltas = OrderBookDeltas::new(
            instrument_id,
            vec![OrderBookDelta::clear(
                instrument_id,
                1,
                UnixNanos::from(1),
                UnixNanos::from(1),
            )],
        );
        let seen_shared = Rc::new(RefCell::new(Vec::new()));
        let seen_first = Rc::clone(&seen_shared);
        msgbus::subscribe_book_deltas(
            topic.into(),
            TypedHandler::from(move |_: &OrderBookDeltas| {
                seen_first
                    .borrow_mut()
                    .push(SHARED.with_borrow(|state| state.shared.is_some()));
            }),
            None,
        );
        {
            let _queued = QueuedCallbackScope::enter();
            msgbus::publish_deltas(topic, &deltas);
            assert_eq!(*seen_shared.borrow(), vec![false]);

            let seen_second = Rc::clone(&seen_shared);
            msgbus::subscribe_book_deltas(
                topic.into(),
                TypedHandler::from(move |_: &OrderBookDeltas| {
                    seen_second
                        .borrow_mut()
                        .push(SHARED.with_borrow(|state| state.shared.is_some()));
                }),
                None,
            );
            seen_shared.borrow_mut().clear();
            msgbus::publish_deltas(topic, &deltas);
            assert_eq!(*seen_shared.borrow(), vec![true, true]);
        }

        // share_if skips when synchronous or predicate is false
        let payload = vec![1_u8; 16];
        {
            let mut scope = PublicationScope::enter();
            let _g = scope.share_if(&payload, |_| true);
            assert!(SHARED.with_borrow(|state| state.shared.is_none()));
        }
        {
            let _queued = QueuedCallbackScope::enter();
            let mut scope = PublicationScope::enter();
            let _g = scope.share_if(&payload, |_| false);
            assert!(SHARED.with_borrow(|state| state.shared.is_none()));
        }

        // share_any handles bare Signal, empty Signal (bare/wrapped), CustomData, and other types
        {
            let _queued = QueuedCallbackScope::enter();
            let non_empty_signal = Signal::new(
                ustr::Ustr::from("s"),
                "val".to_owned(),
                UnixNanos::from(1),
                UnixNanos::from(1),
            );
            let empty_signal = Signal::new(
                ustr::Ustr::from("s"),
                String::new(),
                UnixNanos::from(1),
                UnixNanos::from(1),
            );
            let wrapped_empty = CustomData::new(
                std::sync::Arc::new(empty_signal.clone()),
                DataType::new("Signal", None, Some("s".to_owned())),
            );
            let custom = stub_custom_data(1, 2, None, Some("id".to_owned()));
            let non_payload = 42_u32;

            let mut scope = PublicationScope::enter();
            {
                let _g = scope.share_any(&non_empty_signal);
                assert!(SHARED.with_borrow(|state| {
                    state
                        .shared
                        .as_ref()
                        .is_some_and(|s| s.type_id == TypeId::of::<Signal>())
                }));
            }
            {
                let _g = scope.share_any(&empty_signal);
                assert!(SHARED.with_borrow(|state| state.shared.is_none()));
            }
            {
                let _g = scope.share_any(&wrapped_empty);
                assert!(SHARED.with_borrow(|state| {
                    state
                        .shared
                        .as_ref()
                        .is_some_and(|s| s.type_id == TypeId::of::<CustomData>())
                }));
            }
            {
                let _g = scope.share_any(&custom);
                assert!(SHARED.with_borrow(|state| {
                    state
                        .shared
                        .as_ref()
                        .is_some_and(|s| s.type_id == TypeId::of::<CustomData>())
                }));
            }
            {
                let _g = scope.share_any(&non_payload);
                assert!(SHARED.with_borrow(|state| state.shared.is_none()));
            }
        }

        // Zero heap_bytes inside an active matching shared slot falls back to Owned and clears slot
        {
            let _queued = QueuedCallbackScope::enter();
            let mut scope = PublicationScope::enter();
            let _g = scope.share(&payload);
            assert!(has_shared_publication());
            assert!(matches!(
                reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&payload, || 0),
                SharedAdmission::FallbackOwned(Some(0))
            ));
            assert!(!has_shared_publication());
            assert!(SHARED.with_borrow(|state| state.shared.is_none()));
        }

        // Latched failure rejects reserve_shared without invoking heap_bytes
        {
            let _queued = QueuedCallbackScope::enter();
            record_failure(DispatchError::Overflow);
            assert!(matches!(
                reserve_shared::<Rc<SharedPayload<Vec<u8>>>, Vec<u8>>(&payload, || {
                    panic!("latched failure must not invoke heap_bytes")
                }),
                SharedAdmission::Rejected
            ));
        }
        clear().unwrap();
    }

    #[cfg(feature = "live")]
    mod live_commands {
        use super::*;
        use crate::{
            live::{
                dispatch::DispatchMessage,
                sender::{DispatchSender, EventSender},
            },
            runner::{TimeEventMessage, register_time_event_callback},
            timer::{TimeEvent, TimeEventCallback},
        };

        #[rstest]
        fn independent_trading_leaf_allocates_no_root() {
            clear().unwrap();
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::exec_engine_execute(),
                TypedIntoHandler::from(|command| {
                    assert_eq!(command, trading_command(1));
                    assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
                    assert_eq!(
                        DISPATCH.with_borrow(|state| state.accounting.bytes.get()),
                        0
                    );
                }),
            );

            DispatchMessage::new(trading_message(1), thread::current().id())
                .dispatch_trading(|_| {});
            assert!(!has_pending());
            clear().unwrap();
        }

        #[rstest]
        #[case(false)]
        #[case(true)]
        fn channel_command_keeps_budget_through_children(#[case] exhausted: bool) {
            clear().unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let root = reserve(0).unwrap();
            root.slot
                .chain()
                .delivered
                .set(MAX_CHAIN - if exhausted { 1 } else { 2 });
            let chain = Rc::downgrade(root.slot.chain());
            let accounting = root.slot.accounting.clone();
            root.commit(tx, |tx| {
                tx.send(DispatchMessage::new(
                    trading_message(1),
                    thread::current().id(),
                ))
                .unwrap();
                true
            });

            drain(1).unwrap();
            assert_eq!(accounting.contexts.get(), 1);
            assert_eq!(clear(), Err(DispatchError::Active));
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::exec_engine_execute(),
                TypedIntoHandler::from(|command| {
                    assert_eq!(command, trading_command(1));
                    capture_trading_cmd(trading_message(2));
                }),
            );

            let observed = Rc::new(Cell::new(false));
            let value = observed.clone();
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::risk_engine_execute(),
                TypedIntoHandler::from(move |command| {
                    assert_eq!(command, trading_command(2));
                    reserve(0).unwrap().commit(value.clone(), |value| {
                        value.set(true);
                        true
                    });
                }),
            );

            rx.try_recv().unwrap().dispatch_trading(|_| {});
            let result = drain(1);
            assert_eq!(
                result,
                if exhausted {
                    Err(DispatchError::Runaway)
                } else {
                    Ok(DrainResult {
                        status: DrainStatus::Empty,
                        delivered: 1,
                    })
                }
            );
            assert_eq!(observed.get(), !exhausted);
            assert_eq!(accounting.contexts.get(), 0);
            clear().unwrap();
            assert_eq!(chain.strong_count(), 0);
        }

        #[rstest]
        #[case(false)]
        #[case(true)]
        fn foreign_receiver_drop_releases_on_owner(#[case] closed: bool) {
            clear().unwrap();
            let context = rooted_context();
            let accounting = context.chain().accounting.clone();
            let chain = Rc::downgrade(context.chain());
            let (tx, rx) = std::sync::mpsc::channel();
            if closed {
                drop(rx);
                context.with_chain(|| {
                    drop(tx.send(DispatchMessage::new(17_u32, thread::current().id())));
                });
            } else {
                context.with_chain(|| {
                    tx.send(DispatchMessage::new(17_u32, thread::current().id()))
                        .unwrap();
                });

                thread::spawn(move || drop(rx)).join().unwrap();
            }

            drop(context);
            assert!(!has_pending());
            assert_eq!(accounting.contexts.get(), 0);
            assert_eq!(accounting.bytes.get(), 0);
            assert_eq!(chain.strong_count(), 0);
            clear().unwrap();
        }

        #[rstest]
        fn external_sender_does_not_capture_foreign_root() {
            clear().unwrap();
            let owner = thread::current().id();

            let message = thread::spawn(move || {
                let context = rooted_context();
                let message = context.with_chain(|| DispatchMessage::new(23_u32, owner));
                assert_eq!(context.chain().accounting.contexts.get(), 1);
                message
            })
            .join()
            .unwrap();

            let enclosing = rooted_context();
            enclosing.with_chain(|| {
                message.dispatch(|command| {
                    assert_eq!(command, 23);
                    assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
                    let next = reserve::<()>(0).unwrap();
                    assert!(!Rc::ptr_eq(next.slot.chain(), enclosing.chain()));
                });
            });

            drop(enclosing);
            clear().unwrap();
        }

        #[rstest]
        fn foreign_dispatch_panics_and_releases_context() {
            clear().unwrap();
            let context = rooted_context();
            let accounting = context.chain().accounting.clone();
            let message =
                context.with_chain(|| DispatchMessage::new(31_u32, thread::current().id()));
            let called = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
            let observed = called.clone();
            let result = thread::spawn(move || {
                message.dispatch(|_| observed.store(true, std::sync::atomic::Ordering::SeqCst));
            })
            .join();

            assert!(result.is_err());
            drop(context);
            assert!(!has_pending());
            assert!(!called.load(std::sync::atomic::Ordering::SeqCst));
            assert_eq!(accounting.contexts.get(), 0);
            clear().unwrap();
        }

        #[rstest]
        fn data_channel_resumes_root_and_nested_send() {
            clear().unwrap();
            let owner = thread::current().id();
            let root = rooted_context();
            let chain = root.chain().clone();
            let accounting = root.chain().accounting.clone();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            root.with_chain(|| {
                tx.send(DispatchMessage::new(data_command(3), owner))
                    .unwrap();
            });

            msgbus::register_data_command_endpoint(
                MessagingSwitchboard::data_engine_execute(),
                TypedIntoHandler::from(move |command| {
                    assert!(
                        DISPATCH.with_borrow(|state| Rc::ptr_eq(
                            state.current.as_ref().unwrap(),
                            &chain
                        ))
                    );

                    if command == data_command(3) {
                        tx.send(DispatchMessage::new(data_command(5), owner))
                            .unwrap();
                    } else {
                        assert_eq!(command, data_command(5));
                    }
                }),
            );

            drop(root);

            for remaining in [1, 0] {
                rx.try_recv().unwrap().dispatch(|command| {
                    msgbus::send_data_command(MessagingSwitchboard::data_engine_execute(), command);
                });

                assert_eq!(rx.len(), remaining);
                assert_eq!(accounting.contexts.get(), remaining);
            }

            msgbus::register_data_command_endpoint(
                MessagingSwitchboard::data_engine_execute(),
                TypedIntoHandler::from(|_: DataCommand| {}),
            );
            assert_eq!(accounting.bytes.get(), 0);
            clear().unwrap();
        }

        #[rstest]
        #[case(false)]
        #[case(true)]
        fn payload_drop_resumes_root_outside_registry_borrow(#[case] unwind: bool) {
            struct Payload {
                chain: Rc<Chain>,
                dropped: Rc<Cell<bool>>,
            }

            impl Drop for Payload {
                fn drop(&mut self) {
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        &self.chain
                    )));
                    let nested = DispatchMessage::new(17_u32, thread::current().id());
                    drop(nested);
                    self.dropped.set(true);
                }
            }
            clear().unwrap();
            let root = rooted_context();
            let accounting = root.chain().accounting.clone();
            let dropped = Rc::new(Cell::new(false));

            let message = root.with_chain(|| {
                DispatchMessage::new(
                    Payload {
                        chain: root.chain().clone(),
                        dropped: dropped.clone(),
                    },
                    thread::current().id(),
                )
            });

            drop(root);

            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                if unwind {
                    message.dispatch(|_payload| panic!("injected handler panic"));
                } else {
                    drop(message);
                }
            }));

            assert_eq!(result.is_err(), unwind);
            assert!(dropped.get());
            assert_eq!(accounting.contexts.get(), 0);
            assert_eq!(accounting.bytes.get(), 0);
            clear().unwrap();
        }

        #[rstest]
        #[case(false)]
        #[case(true)]
        fn message_outlives_owner_thread(#[case] registry_first: bool) {
            let message = thread::spawn(move || {
                if registry_first {
                    collect_command_contexts();
                }

                let root = rooted_context();
                root.with_chain(|| DispatchMessage::new(29_u32, thread::current().id()))
            })
            .join()
            .unwrap();

            drop(message);
        }

        #[rstest]
        fn thread_teardown_can_capture_after_command_registry_drops() {
            struct Retained(Option<ChainContext>);

            impl Drop for Retained {
                fn drop(&mut self) {
                    self.0.as_ref().unwrap().with_chain(|| {
                        drop(DispatchMessage::new(41_u32, thread::current().id()));
                    });
                }
            }
            thread_local! {
                static RETAINED: RefCell<Retained> = const { RefCell::new(Retained(None)) };
            }

            thread::spawn(|| {
                let context = rooted_context();
                RETAINED.with_borrow_mut(|retained| retained.0 = Some(context));
                RETAINED.with_borrow(|retained| {
                    retained
                        .0
                        .as_ref()
                        .unwrap()
                        .with_chain(|| drop(DispatchMessage::new(43_u32, thread::current().id())));
                });
            })
            .join()
            .unwrap();
        }

        #[rstest]
        fn time_event_dispatch_preserves_root_and_budget() {
            clear().unwrap();
            let root = rooted_context();
            let chain = root.chain().clone();
            chain.delivered.set(37);
            let expected = chain.clone();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let sender = DispatchSender::new(tx);
            let event = TimeEvent::new("rooted-time".into(), UUID4::new(), 17.into(), 19.into());
            let expected_event = event.clone();

            let callback = TimeEventCallback::RustLocal(Rc::new(move |received| {
                assert_eq!(received, expected_event);
                DISPATCH.with_borrow(|state| {
                    assert!(Rc::ptr_eq(state.current.as_ref().unwrap(), &expected));
                    assert_eq!(expected.delivered.get(), 37);
                });
            }));

            root.with_chain(|| sender.send(TimeEventMessage::new(event, callback)).unwrap());
            let enclosing = rooted_context();
            enclosing.with_chain(|| {
                assert!(rx.try_recv().unwrap().dispatch(TimeEventMessage::dispatch));
                DISPATCH.with_borrow(|state| {
                    assert!(Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        enclosing.chain()
                    ));
                });
            });

            assert_eq!(chain.delivered.get(), 37);
            assert_eq!(root.chain().accounting.contexts.get(), 2);
            drop(enclosing);
            drop(root);
            drop(chain);
            clear().unwrap();
        }

        #[rstest]
        fn repeated_time_events_start_independent_roots() {
            clear().unwrap();
            let enclosing = rooted_context();
            enclosing.chain().delivered.set(MAX_CHAIN);
            let roots = Rc::new(RefCell::new(Vec::new()));
            let observed = roots.clone();
            let received = Rc::new(RefCell::new(Vec::new()));
            let delivered = received.clone();

            let callback = TimeEventCallback::RustLocal(Rc::new(move |event| {
                let context = rooted_context();
                observed.borrow_mut().push(context.chain().clone());
                reserve(0)
                    .unwrap()
                    .commit((delivered.clone(), event), |(received, event)| {
                        received.borrow_mut().push(event.clone());
                        true
                    });
            }));

            let token = enclosing.with_chain(|| register_time_event_callback(callback));
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let sender = DispatchSender::new(tx);
            let mut expected = Vec::new();

            for timestamp in [17, 23] {
                let event = TimeEvent::new(
                    "repeated-time".into(),
                    UUID4::new(),
                    timestamp.into(),
                    29.into(),
                );

                expected.push(event.clone());
                sender
                    .send(TimeEventMessage::registered(
                        event,
                        token.acquire().unwrap(),
                    ))
                    .unwrap();
                enclosing.with_chain(|| {
                    let message = rx.try_recv().unwrap();
                    assert!(!message.is_rooted());
                    assert!(message.dispatch(TimeEventMessage::dispatch));
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        enclosing.chain(),
                    )));
                });

                assert_eq!(
                    drain(1),
                    Ok(DrainResult {
                        status: DrainStatus::Empty,
                        delivered: 1
                    })
                );
            }

            token.close();

            let captured = roots.borrow();
            assert_eq!(captured.len(), 2);
            assert!(!Rc::ptr_eq(&captured[0], &captured[1]));

            for root in captured.iter() {
                assert!(!Rc::ptr_eq(root, enclosing.chain()));
                assert_eq!(root.delivered.get(), 1);
            }

            assert_eq!(*received.borrow(), expected);
            assert_eq!(enclosing.chain().delivered.get(), MAX_CHAIN);
            assert!(rx.is_empty());
            drop(captured);
            roots.borrow_mut().clear();
            drop(enclosing);
            assert!(!has_pending());
            clear().unwrap();
        }

        #[rstest]
        #[case(false)]
        #[case(true)]
        fn event_sender_keeps_command_budget(#[case] exhausted: bool) {
            clear().unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let sender = EventSender::new(tx);
            let root = reserve(0).unwrap();
            root.slot
                .chain()
                .delivered
                .set(MAX_CHAIN - if exhausted { 1 } else { 2 });
            let chain = Rc::downgrade(root.slot.chain());
            let accounting = root.slot.accounting.clone();
            msgbus::register_trading_command_endpoint(
                MessagingSwitchboard::exec_engine_execute(),
                TypedIntoHandler::from(move |command| {
                    assert_eq!(command, trading_command(1));
                    sender.send(17_u32).unwrap();
                }),
            );

            root.commit((), |()| {
                SyncTradingCommandSender.execute(trading_message(1));
                true
            });

            drain(1).unwrap();
            drain_trading_cmd_queue();
            assert_eq!(clear(), Err(DispatchError::Active));

            let observed = Rc::new(Cell::new(0));
            let value = observed.clone();
            rx.try_recv().unwrap().dispatch(|event| {
                reserve(0)
                    .unwrap()
                    .commit((value, event), |(value, event)| {
                        value.set(*event);
                        true
                    });
            });

            let result = drain(1);

            assert_eq!(observed.get(), if exhausted { 0 } else { 17 });
            assert_eq!(
                result,
                if exhausted {
                    Err(DispatchError::Runaway)
                } else {
                    Ok(DrainResult {
                        status: DrainStatus::Empty,
                        delivered: 1,
                    })
                }
            );
            assert_eq!(accounting.contexts.get(), 0);
            clear().unwrap();
            assert_eq!(chain.strong_count(), 0);
        }

        #[rstest]
        fn event_sender_foreign_ingress_is_independent() {
            clear().unwrap();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            let sender = EventSender::new(tx);

            thread::spawn(move || {
                let foreign = rooted_context();
                foreign.with_chain(|| sender.send(23_u32).unwrap());
                drop(foreign);
                clear().unwrap();
            })
            .join()
            .unwrap();

            let enclosing = rooted_context();
            enclosing.with_chain(|| {
                rx.try_recv().unwrap().dispatch(|event| {
                    assert_eq!(event, 23);
                    assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
                });
            });

            drop(enclosing);
            clear().unwrap();
        }

        #[rstest]
        #[case(false)]
        #[case(true)]
        fn event_sender_releases_abandoned_roots(#[case] closed: bool) {
            clear().unwrap();
            let root = rooted_context();
            let accounting = root.chain().accounting.clone();
            let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
            let sender = EventSender::new(tx);

            if closed {
                drop(rx);
                let error = root.with_chain(|| sender.send(29_u32).unwrap_err());
                assert!(error.0.is_rooted());
                assert_eq!(accounting.contexts.get(), 2);
                error.0.dispatch(|event| {
                    assert_eq!(event, 29);
                    assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                        state.current.as_ref().unwrap(),
                        root.chain()
                    )));
                });
            } else {
                root.with_chain(|| sender.send(29_u32).unwrap());
                assert_eq!(accounting.contexts.get(), 2);

                thread::spawn(move || drop(rx)).join().unwrap();
            }

            drop(root);
            assert!(!has_pending());
            assert_eq!(accounting.contexts.get(), 0);
            assert_eq!(accounting.bytes.get(), 0);
            clear().unwrap();
        }

        proptest::proptest! {
            #[rstest]
            fn prop_mixed_channel_hops_preserve_root(kinds in proptest::collection::vec(proptest::bool::ANY, 1..32)) {
                clear().unwrap();
                let root = rooted_context();
                let chain = Rc::downgrade(root.chain());
                let accounting = root.chain().accounting.clone();
                let (event_tx, mut event_rx) = tokio::sync::mpsc::unbounded_channel();
                let sender = EventSender::new(event_tx);
                let owner = thread::current().id();
                let mut message = root.with_chain(|| DispatchMessage::new(0_usize, owner));
                drop(root);

                for (index, event) in kinds.iter().enumerate() {
                    message = message.dispatch(|value| {
                        assert_eq!(value, index);
                        assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(state.current.as_ref().unwrap(), &chain.upgrade().unwrap())));
                        if *event {
                            sender.send(index + 1).unwrap();
                            event_rx.try_recv().unwrap()
                        } else {
                            DispatchMessage::new(index + 1, owner)
                        }
                    });
                    assert!(DISPATCH.with_borrow(|state| state.current.is_none()));
                    assert_eq!(accounting.contexts.get(), 1);
                    assert_eq!(clear(), Err(DispatchError::Active));
                }
                assert_eq!(message.dispatch(|value| value), kinds.len());
                assert_eq!(chain.strong_count(), 0);
                assert_eq!(accounting.contexts.get(), 0);
                assert_eq!(accounting.bytes.get(), 0);
                clear().unwrap();
            }
        }

        proptest::proptest! {
            #[rstest]
            fn channel_contexts_restore_and_release(actions in proptest::collection::vec(0_usize..3, 0..64)) {
                clear().unwrap();
                let owner = thread::current().id();
                let roots = [rooted_context(), rooted_context()];
                let accounting = roots[0].chain().accounting.clone();
                let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

                for (i, &root) in actions.iter().enumerate() {
                    let message = if root < 2 {
                        roots[root].with_chain(|| DispatchMessage::new(i, owner))
                    } else { DispatchMessage::from(i) };
                    tx.send(message).unwrap();
                }

                for (i, &root) in actions.iter().enumerate() {
                    let message = rx.try_recv().unwrap();
                    roots[1].with_chain(|| {
                        message.dispatch(|value| {
                            assert_eq!(value, i);
                            let current = DISPATCH.with_borrow(|state| state.current.clone());
                            if root < 2 { assert!(Rc::ptr_eq(current.as_ref().unwrap(), roots[root].chain())); }
                            else { assert!(current.is_none()); }
                        });
                        assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(state.current.as_ref().unwrap(), roots[1].chain())));
                    });
                }
                assert_eq!(accounting.contexts.get(), 2);
                drop(roots);
                assert_eq!(accounting.bytes.get(), 0);
                clear().unwrap();
            }
        }

        #[rstest]
        #[case(0, false)]
        #[case(0, true)]
        #[case(1, false)]
        #[case(1, true)]
        #[case(2, false)]
        #[case(2, true)]
        fn channel_contexts_restore_and_release_after_handler(
            #[case] root: usize,
            #[case] unwind: bool,
        ) {
            clear().unwrap();
            let owner = thread::current().id();
            let roots = [rooted_context(), rooted_context()];
            let accounting = roots[0].chain().accounting.clone();
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();

            let message = if root < roots.len() {
                roots[root].with_chain(|| DispatchMessage::new(17_u32, owner))
            } else {
                DispatchMessage::from(17_u32)
            };

            tx.send(message).unwrap();

            roots[1].with_chain(|| {
                let mut received = None;
                let mut current = None;
                let panic_message = "injected handler panic";
                let message = rx.try_recv().unwrap();
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    message.dispatch(|value| {
                        received = Some(value);
                        current = DISPATCH.with_borrow(|state| state.current.clone());

                        if unwind {
                            std::panic::panic_any(panic_message);
                        }
                    });
                }));

                assert_eq!(received, Some(17));

                if root < roots.len() {
                    assert!(Rc::ptr_eq(current.as_ref().unwrap(), roots[root].chain()));
                } else {
                    assert!(current.is_none());
                }

                if unwind {
                    let e = result.unwrap_err();
                    assert_eq!(e.downcast_ref::<&str>(), Some(&panic_message));
                } else {
                    result.unwrap();
                }

                assert!(DISPATCH.with_borrow(|state| Rc::ptr_eq(
                    state.current.as_ref().unwrap(),
                    roots[1].chain()
                )));
                assert_eq!(accounting.contexts.get(), 2);
            });

            drop(roots);

            assert_eq!(accounting.bytes.get(), 0);
            clear().unwrap();
        }
    }
}
