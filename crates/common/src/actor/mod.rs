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

//! Actor system for event-driven message processing.
//!
//! This module provides the actor framework used throughout NautilusTrader for handling
//! data processing, event management, and asynchronous message handling. Actors are
//! lightweight components that process messages in isolation.

#![allow(unsafe_code)]

use std::{any::Any, fmt::Debug, marker::PhantomData, rc::Rc};

use ustr::Ustr;

#[doc(hidden)]
pub mod binding;
pub mod data_actor;
pub mod indicators;
pub mod registry;

pub(crate) mod access;

mod dispatch;
mod requests;
mod storage;
mod warmup_buffer;

#[cfg(test)]
pub(crate) mod tests;

// Re-exports
pub use data_actor::{DataActor, DataActorConfig, DataActorCore, DataActorNative};
#[doc(hidden)]
pub use dispatch::DispatchError as CallbackDispatchError;
pub(crate) use dispatch::{ChainContext, PublicationScope};
#[cfg(feature = "live")]
pub(crate) use dispatch::{SendChainContext, collect_command_contexts};
#[cfg(feature = "python")]
pub(crate) use requests::{GroupStep, ResponseScope};
#[doc(hidden)]
pub use storage::Payload as CallbackPayload;
#[cfg(feature = "python")]
pub(crate) use warmup_buffer::{BarReplay, BarWarmupBuffer};

pub use crate::component::Component;

/// Drains at most `budget` callback slots at a caller-established safe boundary.
///
/// Returns whether queued slots remain after exhausting the budget. Retained roots alone do not
/// require another drain. Callers must release component, engine, and cache borrows before entry.
///
/// # Errors
///
/// Returns an error if a fatal dispatch failure has been recorded, delivery cannot safely enter, or
/// delivery encounters an unfinished reservation. Returns the first fatal dispatch error, or an
/// active-work error for unsafe entry or unfinished reservations. A busy head latches a fatal
/// stalled-delivery error. An otherwise successful drain entered during panic unwinding latches a
/// fatal error on exit; its result remains successful, and [`callback_failure`] reports the
/// failure.
#[doc(hidden)]
pub fn drain_callbacks(budget: usize) -> Result<bool, CallbackDispatchError> {
    let result = dispatch::drain_at_boundary(budget)?;
    Ok(result.status == dispatch::DrainStatus::BudgetExhausted)
}

/// Returns whether [`drain_callbacks`] would return `Ok(false)` at this boundary without processing
/// slots or latching a failure.
///
/// Follow the caller requirements of [`drain_callbacks`] and use the result immediately.
#[doc(hidden)]
#[inline]
#[must_use]
pub fn can_skip_callback_drain() -> bool {
    dispatch::boundary_is_idle()
}

/// Drains callback slots under the same contract as [`drain_callbacks`] and observes the pass.
///
/// Calls `start` after checking for an idle dispatcher and before processing any slots. The
/// returned closure runs if the pass delivers a callback or returns an error. The closures
/// must not access the dispatcher.
///
/// # Errors
///
/// Returns an error if delivery cannot safely enter, encounters an unfinished reservation, or fails
/// as described in [`drain_callbacks`].
#[doc(hidden)]
pub fn drain_callbacks_observed<F: FnOnce()>(
    budget: usize,
    start: impl FnOnce() -> F,
) -> Result<bool, CallbackDispatchError> {
    let mut finish = None;
    let result = dispatch::drain_at_boundary_with_start(budget, || finish = Some(start()));
    if let Some(finish) = finish
        && !matches!(result, Ok(dispatch::DrainResult { delivered: 0, .. }))
    {
        finish();
    }

    Ok(result?.status == dispatch::DrainStatus::BudgetExhausted)
}

/// Selects queued delivery of canonical actor callbacks on this thread until dropped.
///
/// Synchronous delivery is the default. A runtime that selects queued delivery must drain
/// callbacks at its completed-operation boundaries. Queued delivery holds checked access to a
/// native actor for the whole handler. For a Python component, it holds checked access only to
/// prepare each hook, and releases it before the hook runs.
///
/// Enter and drop the scope only while no callbacks are pending. A synchronous delivery made
/// after the change would overtake work queued before it. Dropping the scope restores the
/// owning thread's previous selection.
#[doc(hidden)]
#[derive(Debug)]
#[must_use]
pub struct QueuedCallbackScope {
    previously_queued: bool,
    owning_thread: PhantomData<Rc<()>>,
}

impl QueuedCallbackScope {
    /// Selects queued delivery on this thread until the scope ends.
    pub fn enter() -> Self {
        let previously_queued = callbacks_queued();
        dispatch::set_queued(true);

        Self {
            previously_queued,
            owning_thread: PhantomData,
        }
    }
}

impl Drop for QueuedCallbackScope {
    fn drop(&mut self) {
        dispatch::set_queued(self.previously_queued);
    }
}

/// Returns whether queued delivery of canonical actor callbacks is selected on this thread.
#[doc(hidden)]
#[must_use]
pub fn callbacks_queued() -> bool {
    dispatch::queued()
}

/// Returns the first fatal callback dispatch error on this thread.
#[doc(hidden)]
#[must_use]
pub fn callback_failure() -> Option<CallbackDispatchError> {
    dispatch::failure()
}

/// Stops callback admission and delivery when a panic escapes a runtime operation.
/// An earlier failure stays latched until teardown releases the pending work.
#[doc(hidden)]
pub fn fail_callback_runtime() {
    dispatch::record_failure(CallbackDispatchError::RuntimeUnwound);
}

/// Releases queued callback captures and resets dispatch accounting at a safe boundary.
/// Clearing also resets the latched fatal failure.
///
/// # Errors
///
/// Returns an error if access, reservations, or externally retained roots remain. The error reports
/// active work. Callers must release queued commands and other retained work before clearing
/// callbacks.
#[doc(hidden)]
pub fn clear_callbacks() -> Result<(), CallbackDispatchError> {
    dispatch::clear()
}

pub trait Actor: Any + Debug {
    /// The unique identifier for the actor.
    fn id(&self) -> Ustr;

    /// Handles the `msg`.
    fn handle(&mut self, msg: &dyn Any);

    /// Returns a reference to `self` as `Any`, for downcasting support.
    fn as_any(&self) -> &dyn Any;

    /// Returns a mutable reference to `self` as `Any`, for downcasting support.
    ///
    /// Default implementation simply coerces `&mut Self` to `&mut dyn Any`.
    ///
    /// # Note
    ///
    /// This method is not object-safe and thus only available on sized `Self`.
    fn as_any_mut(&mut self) -> &mut dyn Any
    where
        Self: Sized,
    {
        self
    }
}
