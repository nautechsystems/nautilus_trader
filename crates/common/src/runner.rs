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

//! Global runtime machinery and thread-local storage.
//!
//! This module provides global access to shared runtime resources including clocks,
//! message queues, and time event channels. It manages thread-local storage for
//! system-wide components that need to be accessible across threads.

use std::{
    cell::{Cell, RefCell},
    fmt::{Debug, Display},
    num::NonZeroU64,
    sync::{
        Arc, Weak,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    thread::{self, ThreadId},
    vec::Drain,
};

use ahash::AHashMap;

use crate::{
    actor::{ChainContext, callback_failure},
    messages::{data::DataCommand, execution::TradingCommand},
    msgbus::{self, Endpoint, MStr, MessagingSwitchboard},
    timer::{TimeEvent, TimeEventCallback, TimeEventHandler},
};

const CALLBACK_CLOSED: usize = 1 << (usize::BITS - 1);
const CALLBACK_LEASES: usize = CALLBACK_CLOSED - 1;
static NEXT_TIME_EVENT_CALLBACK_ID: AtomicU64 = AtomicU64::new(1);

/// A monitored message channel feeding the runner event loop.
///
/// Each variant identifies an engine-facing channel tracked by the queue monitor.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.common")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        frozen,
        eq,
        eq_int,
        module = "nautilus_trader.common",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum SystemChannel {
    TimeEvents,
    ExecEvents,
    ExecCommands,
    DataEvents,
    DataCommands,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct TimeEventCallbackId(NonZeroU64);

#[derive(Debug)]
struct TimeEventCallbackTokenInner {
    id: TimeEventCallbackId,
    owner: ThreadId,
    state: AtomicUsize,
}

struct TimeEventCallbackEntry {
    callback: TimeEventCallback,
    token: Weak<TimeEventCallbackTokenInner>,
}

/// A send-safe handle to a thread-local time event callback.
#[derive(Clone, Debug)]
pub(crate) struct TimeEventCallbackToken(Arc<TimeEventCallbackTokenInner>);

impl TimeEventCallbackToken {
    fn register(callback: TimeEventCallback) -> Self {
        debug_assert!(callback.is_local());
        purge_closed_time_event_callbacks();

        let raw_id = NEXT_TIME_EVENT_CALLBACK_ID.fetch_add(1, Ordering::Relaxed);
        let id = TimeEventCallbackId(
            NonZeroU64::new(raw_id).expect("time event callback IDs exhausted"),
        );

        let token = Self(Arc::new(TimeEventCallbackTokenInner {
            id,
            owner: thread::current().id(),
            state: AtomicUsize::new(0),
        }));

        TIME_EVENT_CALLBACKS.with(|callbacks| {
            let previous = callbacks.borrow_mut().insert(
                id,
                TimeEventCallbackEntry {
                    callback,
                    token: Arc::downgrade(&token.0),
                },
            );

            debug_assert!(previous.is_none());
        });

        token
    }

    pub(crate) fn acquire(&self) -> Option<TimeEventCallbackLease> {
        let mut state = self.0.state.load(Ordering::Acquire);
        loop {
            if state & CALLBACK_CLOSED != 0 {
                return None;
            }

            let leases = state & CALLBACK_LEASES;
            assert!(
                leases < CALLBACK_LEASES,
                "time event callback lease count overflow"
            );

            match self.0.state.compare_exchange_weak(
                state,
                state + 1,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => return Some(TimeEventCallbackLease(self.0.clone())),
                Err(actual) => state = actual,
            }
        }
    }

    #[cfg(any(feature = "live", test))]
    pub(crate) fn is_closed(&self) -> bool {
        self.0.state.load(Ordering::Acquire) & CALLBACK_CLOSED != 0
    }

    pub(crate) fn close(&self) {
        let previous = self.0.state.fetch_or(CALLBACK_CLOSED, Ordering::AcqRel);
        if previous & CALLBACK_LEASES == 0 {
            self.remove_on_owner_thread();
        }
    }

    fn remove_on_owner_thread(&self) {
        if self.0.owner == thread::current().id() {
            // Reachable from `Drop` (`LiveTimer::drop` -> `close`), which can
            // run during thread-local teardown when `TIME_EVENT_CALLBACKS` is
            // already destroyed. `try_with` returns `AccessError` rather than
            // panicking (a panic in a TLS destructor aborts the process); the
            // map is being torn down, so the removal is moot. The removed
            // entry is returned out of the closure and dropped after the
            // `RefMut` is released. Never log here: the logging TLS may also
            // be in teardown.
            let _ = TIME_EVENT_CALLBACKS
                .try_with(|callbacks| callbacks.borrow_mut().remove(&self.0.id));
        }
    }

    #[cfg(test)]
    fn is_registered(&self) -> bool {
        TIME_EVENT_CALLBACKS.with(|callbacks| callbacks.borrow().contains_key(&self.0.id))
    }
}

/// A per-message hold on a registered callback entry.
///
/// The final lease of a closed token removes the TLS entry when it drops on
/// the owner thread. A final lease dropped on another thread (failed send,
/// receiver shutdown on a foreign thread) cannot touch the owner's TLS map;
/// the closed entry is then reclaimed lazily by the next owner-thread
/// registration or [`purge_closed_time_event_callbacks`] call (`LiveClock`
/// invokes the latter from `clear_expired_timers`). That is bounded
/// retention of the callback, never a leak across registrations and never
/// a cross-thread `Rc` access.
#[derive(Debug)]
pub(crate) struct TimeEventCallbackLease(Arc<TimeEventCallbackTokenInner>);

impl Drop for TimeEventCallbackLease {
    fn drop(&mut self) {
        let previous = self.0.state.fetch_sub(1, Ordering::AcqRel);
        debug_assert!(previous & CALLBACK_LEASES > 0);

        if previous == CALLBACK_CLOSED | 1 && self.0.owner == thread::current().id() {
            // As in `remove_on_owner_thread`, this final lease can drop during
            // thread-local teardown with `TIME_EVENT_CALLBACKS` already gone;
            // `try_with` keeps the destructor from aborting the process.
            let _ = TIME_EVENT_CALLBACKS
                .try_with(|callbacks| callbacks.borrow_mut().remove(&self.0.id));
        }
    }
}

#[derive(Clone)]
enum SendTimeEventCallback {
    #[cfg(feature = "python")]
    Python(Arc<crate::timer::PythonTimeEventCallback>),
    Rust(Arc<dyn Fn(TimeEvent) + Send + Sync>),
}

impl Debug for SendTimeEventCallback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(feature = "python")]
            Self::Python(_) => f.write_str("Python callback"),
            Self::Rust(_) => f.write_str("Rust callback (thread-safe)"),
        }
    }
}

impl SendTimeEventCallback {
    fn into_callback(self) -> TimeEventCallback {
        match self {
            #[cfg(feature = "python")]
            Self::Python(callback) => TimeEventCallback::Python(callback),
            Self::Rust(callback) => TimeEventCallback::Rust(callback),
        }
    }
}

#[derive(Clone, Debug)]
#[cfg(feature = "live")]
pub(crate) struct TimeEventMessageFactory(SendTimeEventCallback);

#[cfg(feature = "live")]
impl TimeEventMessageFactory {
    pub(crate) fn new(callback: &TimeEventCallback) -> Self {
        match callback {
            #[cfg(feature = "python")]
            TimeEventCallback::Python(callback) => {
                Self(SendTimeEventCallback::Python(callback.clone()))
            }
            TimeEventCallback::Rust(callback) => {
                Self(SendTimeEventCallback::Rust(callback.clone()))
            }
            TimeEventCallback::RustLocal(_) => {
                unreachable!("RustLocal callbacks require registered dispatch")
            }
        }
    }

    pub(crate) fn message(&self, event: TimeEvent) -> TimeEventMessage {
        TimeEventMessage {
            event,
            dispatch: TimeEventDispatch::Direct(self.0.clone()),
        }
    }
}

#[derive(Debug)]
enum TimeEventDispatch {
    Direct(SendTimeEventCallback),
    Registered(TimeEventCallbackLease),
    #[cfg(any(feature = "live", test))]
    Cleanup(TimeEventCallbackLease),
}

/// A send-safe live time event channel payload.
///
/// The dispatch representation is private so local callbacks can never be
/// embedded in a cross-thread message.
#[derive(Debug)]
pub struct TimeEventMessage {
    event: TimeEvent,
    dispatch: TimeEventDispatch,
}

impl TimeEventMessage {
    /// Creates a message from a time event and callback.
    ///
    /// # Panics
    ///
    /// Panics if the process-wide callback ID or lease count is exhausted.
    #[must_use]
    pub fn new(event: TimeEvent, callback: TimeEventCallback) -> Self {
        match callback {
            #[cfg(feature = "python")]
            TimeEventCallback::Python(callback) => Self {
                event,
                dispatch: TimeEventDispatch::Direct(SendTimeEventCallback::Python(callback)),
            },
            TimeEventCallback::Rust(callback) => Self {
                event,
                dispatch: TimeEventDispatch::Direct(SendTimeEventCallback::Rust(callback)),
            },
            callback @ TimeEventCallback::RustLocal(_) => {
                let token = TimeEventCallbackToken::register(callback);
                let lease = token
                    .acquire()
                    .expect("new time event callback token should be open");
                token.close();
                Self::registered(event, lease)
            }
        }
    }

    /// Returns the time event carried by this message.
    #[must_use]
    pub const fn event(&self) -> &TimeEvent {
        &self.event
    }

    pub(crate) const fn registered(event: TimeEvent, lease: TimeEventCallbackLease) -> Self {
        Self {
            event,
            dispatch: TimeEventDispatch::Registered(lease),
        }
    }

    #[cfg(any(feature = "live", test))]
    pub(crate) const fn cleanup(event: TimeEvent, lease: TimeEventCallbackLease) -> Self {
        Self {
            event,
            dispatch: TimeEventDispatch::Cleanup(lease),
        }
    }

    /// Resolves and runs this message on the receiving thread.
    ///
    /// Messages for a `RustLocal` callback must be dispatched on the thread
    /// where the callback was registered. Dispatching them elsewhere drops
    /// the event and returns `false`.
    ///
    /// Returns `true` when a callback was dispatched. Cleanup messages and
    /// wrong-thread registered messages return `false`.
    pub fn dispatch(self) -> bool {
        let Self { event, dispatch } = self;
        match dispatch {
            TimeEventDispatch::Direct(callback) => {
                TimeEventHandler::new(event, callback.into_callback()).run();
                true
            }
            TimeEventDispatch::Registered(lease) => {
                if lease.0.owner != thread::current().id() {
                    log::error!(
                        "Dropping time event '{}' drained outside its callback owner thread",
                        event.name
                    );
                    return false;
                }

                let callback = TIME_EVENT_CALLBACKS.with(|callbacks| {
                    callbacks
                        .borrow()
                        .get(&lease.0.id)
                        .map(|entry| entry.callback.clone())
                });

                if let Some(callback) = callback {
                    TimeEventHandler::new(event, callback).run();
                    true
                } else {
                    log::error!("Dropping time event with an unregistered callback token");
                    false
                }
            }
            #[cfg(any(feature = "live", test))]
            TimeEventDispatch::Cleanup(lease) => {
                if lease.0.owner != thread::current().id() {
                    log::error!("Dropping timer cleanup message outside its callback owner thread");
                }

                false
            }
        }
    }
}

#[cfg(any(feature = "live", test))]
pub(crate) fn register_time_event_callback(callback: TimeEventCallback) -> TimeEventCallbackToken {
    TimeEventCallbackToken::register(callback)
}

pub(crate) fn purge_closed_time_event_callbacks() {
    TIME_EVENT_CALLBACKS.with(|callbacks| {
        callbacks.borrow_mut().retain(|_, entry| {
            entry
                .token
                .upgrade()
                .is_some_and(|token| token.state.load(Ordering::Acquire) != CALLBACK_CLOSED)
        });
    });
}

/// Trait for data command sending that can be implemented for both sync and async runners.
pub trait DataCommandSender {
    /// Executes a data command.
    ///
    /// - **Sync runners** send the command to a queue for synchronous execution.
    /// - **Async runners** send the command to a channel for asynchronous execution.
    fn execute(&self, command: DataCommand);
}

/// Synchronous [`DataCommandSender`] for backtest environments.
///
/// Buffers commands in a thread-local queue for deferred execution,
/// avoiding `RefCell` re-entrancy when sent from event handler callbacks.
#[derive(Debug)]
pub struct SyncDataCommandSender;

impl DataCommandSender for SyncDataCommandSender {
    fn execute(&self, command: DataCommand) {
        let command = QueuedDataCommand {
            command: Some(command),
            context: ChainContext::capture(),
        };

        DATA_CMD_QUEUE.with_borrow_mut(|queue| queue.push(command));
    }
}

/// Drains all buffered data commands, dispatching each to the data engine.
///
/// Commands enqueued by handlers stay queued for a subsequent drain. A latched callback dispatch
/// failure stops the drain before its next command; undispatched commands stay queued, ahead of
/// commands enqueued by handlers.
///
/// # Panics
///
/// Panics if a command handler panics; remaining commands in the collected batch are then dropped.
pub fn drain_data_cmd_queue() {
    let _ = drain_data_cmd_queue_with(|| {}, |()| Ok(()));
}

/// Runs both hooks around each data command under that command's callback context.
///
/// Passes the first hook's return value to the settlement hook.
///
/// # Errors
///
/// Returns an error if the settlement hook fails, leaving undispatched commands queued.
///
/// # Panics
///
/// Panics if the command handler or either hook panics.
#[doc(hidden)]
pub fn drain_data_cmd_queue_with<T>(
    mut before_dispatch: impl FnMut() -> T,
    mut after_dispatch: impl FnMut(T) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    DATA_CMD_QUEUE.with(|queue| {
        let mut result = Ok(());
        DispatchQueue::drain(queue, |mut commands| {
            let endpoint = MessagingSwitchboard::data_engine_execute();

            while let Some(mut queued) = commands.next() {
                if result.is_err() || callback_failure().is_some() {
                    requeue_cmds(queue, queued, commands);
                    return;
                }

                let command = queued.command.take().expect("queued command is present");
                result = queued.context.with_chain(|| {
                    let state = before_dispatch();
                    msgbus::send_data_command(endpoint, command);
                    after_dispatch(state)
                });
            }
        });

        result
    })
}

struct QueuedDataCommand {
    command: Option<DataCommand>,
    context: ChainContext,
}

impl Drop for QueuedDataCommand {
    fn drop(&mut self) {
        if self.command.is_some() {
            self.context.with_chain(|| drop(self.command.take()));
        }
    }
}

/// Returns `true` if the data command queue is empty.
pub fn data_cmd_queue_is_empty() -> bool {
    DATA_CMD_QUEUE.with_borrow(DispatchQueue::is_empty)
}

/// Discards the current synchronous data and trading command batches without executing them.
///
/// Queue borrows end before captures are destroyed. Commands emitted by capture destruction remain
/// queued; callers must establish a safe teardown boundary before discarding work.
pub fn clear_command_queues() {
    let data = DATA_CMD_QUEUE.replace(DispatchQueue::new());
    let trading = TRADING_CMD_QUEUE.replace(DispatchQueue::new());
    drop(data);
    drop(trading);
}

/// Gets the global data command sender.
///
/// # Panics
///
/// Panics if the sender is uninitialized.
#[must_use]
pub fn get_data_cmd_sender() -> Arc<dyn DataCommandSender> {
    DATA_CMD_SENDER.with(|sender| {
        sender
            .borrow()
            .as_ref()
            .expect("Data command sender should be initialized by runner")
            .clone()
    })
}

/// Sets the global data command sender.
///
/// This should be called by the runner when it initializes.
/// Can only be called once per thread.
///
/// # Panics
///
/// Panics if a sender has already been set.
pub fn set_data_cmd_sender(sender: Arc<dyn DataCommandSender>) {
    DATA_CMD_SENDER.with(|s| {
        let mut slot = s.borrow_mut();
        assert!(slot.is_none(), "Data command sender can only be set once");
        *slot = Some(sender);
    });
}

/// Replaces the global data command sender for the current thread.
pub fn replace_data_cmd_sender(sender: Arc<dyn DataCommandSender>) {
    DATA_CMD_SENDER.with(|s| {
        *s.borrow_mut() = Some(sender);
    });
}

/// Trait for time event sending that can be implemented for both sync and async runners.
///
/// Implementations may transfer messages across threads, but messages for
/// `RustLocal` callbacks must be dispatched on the callback's owner thread.
pub trait TimeEventSender: Debug + Send + Sync {
    /// Sends a live time event message.
    fn send(&self, message: TimeEventMessage);
}

/// Gets the global time event sender.
///
/// # Panics
///
/// Panics if the sender is uninitialized.
#[must_use]
pub fn get_time_event_sender() -> Arc<dyn TimeEventSender> {
    TIME_EVENT_SENDER.with(|sender| {
        sender
            .borrow()
            .as_ref()
            .expect("Time event sender should be initialized by runner")
            .clone()
    })
}

/// Attempts to get the global time event sender without panicking.
///
/// Returns `None` if the sender is not initialized (e.g., in test environments).
#[must_use]
pub fn try_get_time_event_sender() -> Option<Arc<dyn TimeEventSender>> {
    TIME_EVENT_SENDER.with(|sender| sender.borrow().as_ref().cloned())
}

/// Sets the global time event sender.
///
/// Can only be called once per thread.
///
/// # Panics
///
/// Panics if a sender has already been set.
pub fn set_time_event_sender(sender: Arc<dyn TimeEventSender>) {
    TIME_EVENT_SENDER.with(|s| {
        let mut slot = s.borrow_mut();
        assert!(slot.is_none(), "Time event sender can only be set once");
        *slot = Some(sender);
    });
}

/// Replaces the global time event sender for the current thread.
pub fn replace_time_event_sender(sender: Arc<dyn TimeEventSender>) {
    TIME_EVENT_SENDER.with(|s| {
        *s.borrow_mut() = Some(sender);
    });
}

/// A deferred trading command and its direct endpoint.
#[derive(Debug)]
pub struct TradingCommandMessage {
    endpoint: MStr<Endpoint>,
    command: TradingCommand,
}

impl TradingCommandMessage {
    /// Creates a deferred trading command message.
    #[must_use]
    pub const fn new(endpoint: MStr<Endpoint>, command: TradingCommand) -> Self {
        Self { endpoint, command }
    }

    /// Returns the trading command carried by this message.
    #[must_use]
    pub const fn command(&self) -> &TradingCommand {
        &self.command
    }

    /// Returns the direct endpoint carried by this message.
    #[must_use]
    pub const fn endpoint(&self) -> MStr<Endpoint> {
        self.endpoint
    }

    /// Dispatches the command and returns commands deferred by the endpoint handler.
    #[must_use]
    pub fn dispatch(self) -> Vec<Self> {
        let TradingCommandDispatch::Unscoped(messages) =
            self.dispatch_with(TradingCommandDispatch::Unscoped(Vec::new()))
        else {
            unreachable!("unscoped dispatch returns unscoped commands");
        };

        messages
    }

    fn dispatch_with(self, dispatch: TradingCommandDispatch) -> TradingCommandDispatch {
        let guard = TradingCommandDispatchGuard::new(dispatch);
        msgbus::send_trading_command(self.endpoint, self.command);
        guard.finish()
    }
}

impl Display for TradingCommandMessage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "TradingCommandMessage(endpoint={}, command={})",
            self.endpoint, self.command
        )
    }
}

enum TradingCommandDispatch {
    Unscoped(Vec<TradingCommandMessage>),
    Sync(Vec<QueuedTradingCommand>),
}

struct TradingCommandDispatchGuard {
    active: bool,
}

impl TradingCommandDispatchGuard {
    fn new(dispatch: TradingCommandDispatch) -> Self {
        TRADING_CMD_DISPATCHES.with(|dispatches| dispatches.borrow_mut().push(dispatch));
        Self { active: true }
    }

    fn finish(mut self) -> TradingCommandDispatch {
        self.active = false;
        TRADING_CMD_DISPATCHES.with(|dispatches| {
            dispatches
                .borrow_mut()
                .pop()
                .expect("trading command dispatch should be active")
        })
    }
}

impl Drop for TradingCommandDispatchGuard {
    fn drop(&mut self) {
        if self.active {
            let dispatch = TRADING_CMD_DISPATCHES.with(|dispatches| dispatches.borrow_mut().pop());
            drop(dispatch);
        }
    }
}

/// Returns `true` while a deferred trading command is being dispatched.
#[must_use]
pub fn trading_cmd_is_dispatching() -> bool {
    TRADING_CMD_DISPATCHES.with(|dispatches| !dispatches.borrow().is_empty())
}

/// Runs an inline handler and dispatches captured trading commands after it returns.
///
/// An installed sender or an enclosing dispatch retains control of command delivery.
/// If the handler panics, the commands captured by this scope are dropped.
pub fn with_deferred_trading_commands(handler: impl FnOnce()) {
    if EXEC_CMD_SENDER.with_borrow(Option::is_some) || trading_cmd_is_dispatching() {
        handler();
        return;
    }

    let guard = TradingCommandDispatchGuard::new(TradingCommandDispatch::Sync(Vec::new()));
    handler();

    let TradingCommandDispatch::Sync(pending) = guard.finish() else {
        unreachable!("synchronous dispatch returns scoped commands");
    };

    dispatch_trading_children(pending, &mut |_| {});
}

/// Captures a trading command for dispatch after the current endpoint handler returns.
///
/// # Panics
///
/// Panics if no deferred trading command is being dispatched.
pub fn capture_trading_cmd(message: TradingCommandMessage) {
    TRADING_CMD_DISPATCHES.with(|dispatches| {
        match dispatches
            .borrow_mut()
            .last_mut()
            .expect("trading command dispatch should be active")
        {
            TradingCommandDispatch::Unscoped(messages) => messages.push(message),
            TradingCommandDispatch::Sync(messages) => {
                if messages.capacity() == 0 {
                    *messages = TRADING_CMD_CHILD_BUFFER
                        .try_with(Cell::take)
                        .unwrap_or_default();
                }

                messages.push(QueuedTradingCommand::new(message));
            }
        }
    });
}

/// Trait for trading command sending that can be implemented for both sync and async runners.
pub trait TradingCommandSender {
    /// Defers a trading command message.
    ///
    /// - **Sync runners** enqueue the message for synchronous execution.
    /// - **Async runners** send the message to a channel for asynchronous execution.
    ///
    /// Runners dispatch each message to the direct endpoint it carries.
    fn execute(&self, message: TradingCommandMessage);
}

/// Synchronous [`TradingCommandSender`] for backtest environments.
///
/// Buffers commands in a thread-local queue for deferred execution,
/// avoiding `RefCell` re-entrancy when sent from event handler callbacks.
#[derive(Debug)]
pub struct SyncTradingCommandSender;

impl TradingCommandSender for SyncTradingCommandSender {
    fn execute(&self, message: TradingCommandMessage) {
        let queued = QueuedTradingCommand::new(message);
        TRADING_CMD_QUEUE.with_borrow_mut(|queue| queue.push(queued));
    }
}

/// Drains all buffered trading commands to their direct endpoints.
///
/// Deferred children run depth-first before the next command in the collected batch.
/// Commands enqueued by handlers stay queued for a subsequent drain. A latched callback dispatch
/// failure stops the drain before its next command, after the current command's children;
/// undispatched commands stay queued, ahead of commands enqueued by handlers.
///
/// # Panics
///
/// Panics if a command handler panics; pending children and the remaining batch are then dropped.
pub fn drain_trading_cmd_queue() {
    TRADING_CMD_QUEUE.with(|queue| {
        DispatchQueue::drain(queue, |mut commands| {
            while let Some(command) = commands.next() {
                if callback_failure().is_some() {
                    requeue_cmds(queue, command, commands);
                    return;
                }

                dispatch_trading_cmd(command, &mut |_| {});
            }
        });
    });
}

const DISPATCH_QUEUE_SPARE_MAX_CAPACITY: usize = 64;

/// A FIFO queue that reuses storage across detached dispatch batches.
#[derive(Debug)]
#[doc(hidden)]
pub struct DispatchQueue<T> {
    pending: Vec<T>,
    spare: Vec<T>,
}

impl<T> DispatchQueue<T> {
    /// Creates an empty queue.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            pending: Vec::new(),
            spare: Vec::new(),
        }
    }

    /// Returns whether no items are queued for the next drain.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    /// Appends an item to the queue.
    pub fn push(&mut self, item: T) {
        self.pending.push(item);
    }

    /// Discards queued items and keeps the allocated storage.
    pub fn clear(&mut self) {
        self.pending.clear();
    }

    /// Detaches queued items and passes them to `dispatch` in FIFO order.
    ///
    /// Skips `dispatch` when the queue is empty. Items added during dispatch stay in the queue
    /// for a later drain. Items that `dispatch` leaves unconsumed are dropped.
    ///
    /// # Panics
    ///
    /// Panics if a conflicting borrow of `queue` is active when this function borrows it, or if
    /// `dispatch` panics.
    pub fn drain(queue: &RefCell<Self>, dispatch: impl FnOnce(Drain<'_, T>)) {
        if queue.borrow().is_empty() {
            return;
        }

        let mut batch = {
            let mut queue = queue.borrow_mut();
            let mut spare = std::mem::take(&mut queue.spare);

            // Keep large primary allocations available for reentrant enqueues
            if queue.pending.capacity() > DISPATCH_QUEUE_SPARE_MAX_CAPACITY {
                spare.append(&mut queue.pending);
                spare
            } else {
                std::mem::replace(&mut queue.pending, spare)
            }
        };

        dispatch(batch.drain(..));

        let mut queue = queue.borrow_mut();
        if queue.pending.is_empty() && batch.capacity() > queue.pending.capacity() {
            std::mem::swap(&mut queue.pending, &mut batch);
        }

        if batch.capacity() <= DISPATCH_QUEUE_SPARE_MAX_CAPACITY
            && batch.capacity() > queue.spare.capacity()
        {
            queue.spare = batch;
        }
    }
}

impl<T> Default for DispatchQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

// Returns the undispatched batch ahead of commands that its handlers enqueued
fn requeue_cmds<T>(queue: &RefCell<DispatchQueue<T>>, next: T, rest: impl Iterator<Item = T>) {
    let mut queue = queue.borrow_mut();
    let enqueued = std::mem::take(&mut queue.pending);
    queue.pending.push(next);
    queue.pending.extend(rest);
    queue.pending.extend(enqueued);
}

#[cfg(feature = "live")]
pub(crate) fn dispatch_scoped_trading_command(
    message: TradingCommandMessage,
    context: ChainContext,
    mut before: impl FnMut(&TradingCommandMessage),
) {
    dispatch_trading_cmd(
        QueuedTradingCommand {
            message: Some(message),
            context,
        },
        &mut before,
    );
}

const TRADING_CMD_CHILD_BUFFER_MAX_CAPACITY: usize = 64;

fn dispatch_trading_cmd(
    message: QueuedTradingCommand,
    before: &mut impl FnMut(&TradingCommandMessage),
) {
    let pending = message.dispatch(before, Vec::new());
    dispatch_trading_children(pending, before);
}

fn dispatch_trading_children(
    mut pending: Vec<QueuedTradingCommand>,
    before: &mut impl FnMut(&TradingCommandMessage),
) {
    if pending.is_empty() {
        return;
    }

    pending.reverse();
    while let Some(message) = pending.pop() {
        let pending_len = pending.len();
        pending = message.dispatch(before, pending);

        // Run new children in capture order before any older siblings
        pending[pending_len..].reverse();
    }

    if pending.capacity() <= TRADING_CMD_CHILD_BUFFER_MAX_CAPACITY {
        let _ = TRADING_CMD_CHILD_BUFFER.try_with(|buffer| buffer.set(pending));
    }
}

struct QueuedTradingCommand {
    message: Option<TradingCommandMessage>,
    context: ChainContext,
}

impl QueuedTradingCommand {
    fn new(message: TradingCommandMessage) -> Self {
        Self {
            message: Some(message),
            context: ChainContext::capture(),
        }
    }

    fn dispatch(
        mut self,
        before: &mut impl FnMut(&TradingCommandMessage),
        pending: Vec<Self>,
    ) -> Vec<Self> {
        let message = self.message.take().expect("queued command is present");
        self.context.with_chain(|| {
            before(&message);

            let TradingCommandDispatch::Sync(messages) =
                message.dispatch_with(TradingCommandDispatch::Sync(pending))
            else {
                unreachable!("synchronous dispatch returns scoped commands");
            };

            messages
        })
    }
}

impl Drop for QueuedTradingCommand {
    fn drop(&mut self) {
        if self.message.is_some() {
            self.context.with_chain(|| drop(self.message.take()));
        }
    }
}

/// Returns `true` if the trading command queue is empty.
pub fn trading_cmd_queue_is_empty() -> bool {
    TRADING_CMD_QUEUE.with_borrow(DispatchQueue::is_empty)
}

/// Gets the global trading command sender.
///
/// # Panics
///
/// Panics if the sender is uninitialized.
#[must_use]
pub fn get_trading_cmd_sender() -> Arc<dyn TradingCommandSender> {
    EXEC_CMD_SENDER.with(|sender| {
        sender
            .borrow()
            .as_ref()
            .expect("Trading command sender should be initialized by runner")
            .clone()
    })
}

/// Attempts to get the global trading command sender without panicking.
///
/// Returns `None` if the sender is not initialized (e.g., in test environments).
#[must_use]
pub fn try_get_trading_cmd_sender() -> Option<Arc<dyn TradingCommandSender>> {
    EXEC_CMD_SENDER.with(|sender| sender.borrow().as_ref().cloned())
}

/// Sets the global trading command sender.
///
/// This should be called by the runner when it initializes.
/// Can only be called once per thread.
///
/// # Panics
///
/// Panics if a sender has already been set.
pub fn set_exec_cmd_sender(sender: Arc<dyn TradingCommandSender>) {
    EXEC_CMD_SENDER.with(|s| {
        let mut slot = s.borrow_mut();
        assert!(
            slot.is_none(),
            "Trading command sender can only be set once"
        );
        *slot = Some(sender);
    });
}

/// Replaces the global trading command sender for the current thread.
pub fn replace_exec_cmd_sender(sender: Arc<dyn TradingCommandSender>) {
    EXEC_CMD_SENDER.with(|s| {
        *s.borrow_mut() = Some(sender);
    });
}

thread_local! {
    static TIME_EVENT_CALLBACKS: RefCell<AHashMap<TimeEventCallbackId, TimeEventCallbackEntry>> = RefCell::new(AHashMap::new());
    static TIME_EVENT_SENDER: RefCell<Option<Arc<dyn TimeEventSender>>> = const { RefCell::new(None) };
    static DATA_CMD_SENDER: RefCell<Option<Arc<dyn DataCommandSender>>> = const { RefCell::new(None) };
    static EXEC_CMD_SENDER: RefCell<Option<Arc<dyn TradingCommandSender>>> = const { RefCell::new(None) };
    static DATA_CMD_QUEUE: RefCell<DispatchQueue<QueuedDataCommand>> = const { RefCell::new(DispatchQueue::new()) };
    static TRADING_CMD_QUEUE: RefCell<DispatchQueue<QueuedTradingCommand>> = const { RefCell::new(DispatchQueue::new()) };
    static TRADING_CMD_CHILD_BUFFER: Cell<Vec<QueuedTradingCommand>> = const { Cell::new(Vec::new()) };
    static TRADING_CMD_DISPATCHES: RefCell<Vec<TradingCommandDispatch>> = const { RefCell::new(Vec::new()) };
}

#[cfg(test)]
mod tests {
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
        sync::Arc,
    };

    use nautilus_core::{UUID4, UnixNanos};
    use nautilus_model::identifiers::{AccountId, TraderId};
    use rstest::rstest;
    use ustr::Ustr;

    use super::*;
    use crate::messages::execution::QueryAccount;

    #[derive(Debug)]
    struct NoopTimeEventSender;

    impl TimeEventSender for NoopTimeEventSender {
        fn send(&self, _message: TimeEventMessage) {}
    }

    fn event(name: &str) -> TimeEvent {
        TimeEvent::new(
            Ustr::from(name),
            UUID4::new(),
            UnixNanos::from(1),
            UnixNanos::from(2),
        )
    }

    fn local_callback(count: Rc<Cell<usize>>) -> TimeEventCallback {
        TimeEventCallback::RustLocal(Rc::new(move |_| count.set(count.get() + 1)))
    }

    #[rstest]
    #[case::small_batch(8, 0, 0, 8, 0)]
    #[case::large_batch(128, 0, 128, 128, 0)]
    #[case::small_batch_with_follow_ups(8, 4, 0, 4, 8)]
    #[case::large_batch_with_follow_ups(128, 4, 128, 128, 0)]
    #[case::large_batch_with_full_retry(128, 128, 128, 128, 0)]
    #[case::large_batch_with_larger_follow_ups(128, 256, 128, 256, 0)]
    fn test_dispatch_queue_retains_eligible_capacity(
        #[case] count: usize,
        #[case] follow_up_count: usize,
        #[case] dispatch_capacity: usize,
        #[case] pending_capacity: usize,
        #[case] spare_capacity: usize,
    ) {
        let queue = RefCell::new(DispatchQueue::new());
        let expected = (0..count).collect::<Vec<_>>();
        let follow_ups = (count..count + follow_up_count).collect::<Vec<_>>();

        let (capacity, allocation) = {
            let mut queue = queue.borrow_mut();
            queue.pending.extend_from_slice(&expected);
            (queue.pending.capacity(), queue.pending.as_ptr())
        };

        let mut received = Vec::new();
        let mut available_during_dispatch = None;
        DispatchQueue::drain(&queue, |batch| {
            received.extend(batch);

            let mut queue = queue.borrow_mut();
            available_during_dispatch = Some((
                queue.pending.capacity(),
                queue.pending.as_ptr() == allocation,
            ));
            queue.pending.extend_from_slice(&follow_ups);
        });

        assert_eq!(received, expected);
        assert_eq!(
            available_during_dispatch,
            Some((dispatch_capacity, dispatch_capacity == capacity))
        );
        let queue = queue.borrow();
        assert_eq!(queue.pending, follow_ups);
        assert_eq!(queue.pending.capacity(), pending_capacity);
        assert_eq!(queue.spare.capacity(), spare_capacity);
        assert!(queue.spare.is_empty());

        if pending_capacity == capacity {
            assert_eq!(queue.pending.as_ptr(), allocation);
        }

        assert_eq!(
            queue.spare.as_ptr() == allocation,
            spare_capacity == capacity
        );
    }

    #[rstest]
    fn test_time_event_message_is_send_and_sync() {
        fn assert_send_sync<T: Send + Sync>() {}

        assert_send_sync::<TimeEventMessage>();
    }

    #[rstest]
    fn test_trading_command_message_display() {
        let command = TradingCommand::QueryAccount(QueryAccount::new(
            TraderId::from("TRADER-001"),
            None,
            AccountId::from("SIM-001"),
            UUID4::from("00000000-0000-4000-8000-000000000001"),
            UnixNanos::from(1),
            None,
            None,
            None,
        ));
        let message =
            TradingCommandMessage::new(MessagingSwitchboard::exec_engine_execute(), command);

        assert_eq!(
            message.to_string(),
            "TradingCommandMessage(endpoint=ExecEngine.execute, command=QueryAccount(client_id=None, account_id=SIM-001))"
        );
    }

    #[rstest]
    fn test_registered_time_event_dispatches_on_owner_thread() {
        let count = Rc::new(Cell::new(0));
        let token = register_time_event_callback(local_callback(count.clone()));
        let lease = token.acquire().unwrap();
        let message = TimeEventMessage::registered(event("same-thread"), lease);

        assert!(message.dispatch());
        assert_eq!(count.get(), 1);
        assert!(token.is_registered());

        token.close();
        assert!(!token.is_registered());
    }

    #[rstest]
    fn test_registered_time_event_dropped_on_wrong_thread() {
        let count = Rc::new(Cell::new(0));
        let token = register_time_event_callback(local_callback(count.clone()));
        let lease = token.acquire().unwrap();
        let message = TimeEventMessage::registered(event("wrong-thread"), lease);
        let dispatched = std::thread::spawn(move || message.dispatch())
            .join()
            .unwrap();

        assert!(!dispatched);
        assert_eq!(count.get(), 0);
        assert!(token.is_registered());

        token.close();
        assert!(!token.is_registered());
    }

    #[rstest]
    fn test_closing_registered_callback_without_leases_removes_it_immediately() {
        let token = register_time_event_callback(local_callback(Rc::new(Cell::new(0))));
        assert!(!token.is_closed());

        token.close();

        assert!(token.is_closed());
        assert!(!token.is_registered());
    }

    #[rstest]
    fn test_closing_registered_callback_preserves_queued_leases_until_last_dispatch() {
        let count = Rc::new(Cell::new(0));
        let token = register_time_event_callback(local_callback(count.clone()));
        let first = TimeEventMessage::registered(event("first"), token.acquire().unwrap());
        let second = TimeEventMessage::registered(event("second"), token.acquire().unwrap());

        token.close();
        assert!(token.is_registered());

        assert!(first.dispatch());
        assert_eq!(count.get(), 1);
        assert!(token.is_registered());

        assert!(second.dispatch());
        assert_eq!(count.get(), 2);
        assert!(!token.is_registered());
    }

    #[rstest]
    fn test_replaced_registered_callbacks_have_distinct_lifecycles() {
        let old_count = Rc::new(Cell::new(0));
        let old = register_time_event_callback(local_callback(old_count.clone()));
        let old_message = TimeEventMessage::registered(event("same-name"), old.acquire().unwrap());
        old.close();

        let new_count = Rc::new(Cell::new(0));
        let new = register_time_event_callback(local_callback(new_count.clone()));

        assert_ne!(old.0.id, new.0.id);
        assert!(old_message.dispatch());
        assert_eq!(old_count.get(), 1);
        assert_eq!(new_count.get(), 0);
        assert!(new.is_registered());

        new.close();
        assert!(!new.is_registered());
    }

    #[rstest]
    fn test_one_shot_callback_can_rearm_same_name_without_old_lease_removing_new_callback() {
        let replacement = Rc::new(RefCell::new(None));
        let replacement_slot = replacement.clone();

        let callback = TimeEventCallback::RustLocal(Rc::new(move |_| {
            let token = register_time_event_callback(TimeEventCallback::RustLocal(Rc::new(|_| {})));
            replacement_slot.replace(Some(token));
        }));

        let old = register_time_event_callback(callback);
        let message = TimeEventMessage::registered(event("rearm"), old.acquire().unwrap());
        old.close();

        assert!(message.dispatch());
        assert!(!old.is_registered());

        let new = replacement.borrow_mut().take().unwrap();
        assert_ne!(old.0.id, new.0.id);
        assert!(new.is_registered());
        new.close();
        assert!(!new.is_registered());
    }

    #[rstest]
    fn test_wrong_thread_final_lease_is_lazily_purged_on_owner_thread() {
        let callback: Rc<dyn Fn(TimeEvent)> = Rc::new(|_| {});
        let callback_weak = Rc::downgrade(&callback);
        let token = register_time_event_callback(TimeEventCallback::RustLocal(callback));
        let message = TimeEventMessage::registered(event("lazy-purge"), token.acquire().unwrap());
        token.close();
        drop(token);

        let dispatched = std::thread::spawn(move || message.dispatch())
            .join()
            .unwrap();

        assert!(!dispatched);
        assert!(callback_weak.upgrade().is_some());

        let next = register_time_event_callback(local_callback(Rc::new(Cell::new(0))));
        assert!(callback_weak.upgrade().is_none());
        next.close();
    }

    #[rstest]
    #[cfg(any(feature = "live", test))]
    fn test_cleanup_message_removes_callback_without_dispatching() {
        let count = Rc::new(Cell::new(0));
        let token = register_time_event_callback(local_callback(count.clone()));
        let cleanup = TimeEventMessage::cleanup(event("cleanup"), token.acquire().unwrap());
        token.close();

        assert!(!cleanup.dispatch());
        assert_eq!(count.get(), 0);
        assert!(!token.is_registered());
    }

    #[rstest]
    fn test_purge_retains_closed_entry_while_final_lease_is_queued() {
        let count = Rc::new(Cell::new(0));
        let token = register_time_event_callback(local_callback(count.clone()));
        let message = TimeEventMessage::registered(event("purge-queued"), token.acquire().unwrap());
        token.close();

        purge_closed_time_event_callbacks();
        assert!(token.is_registered());

        assert!(message.dispatch());
        assert_eq!(count.get(), 1);
        assert!(!token.is_registered());
    }

    #[rstest]
    fn test_off_owner_final_lease_drop_is_reclaimed_by_owner_purge() {
        let count = Rc::new(Cell::new(0));
        let token = register_time_event_callback(local_callback(count.clone()));
        let lease = token.acquire().unwrap();
        token.close();

        std::thread::spawn(move || drop(lease)).join().unwrap();

        assert!(token.is_registered());

        purge_closed_time_event_callbacks();
        assert!(!token.is_registered());
        assert_eq!(count.get(), 0);
    }

    #[rstest]
    #[case::token_close(false)]
    #[case::final_lease(true)]
    fn test_callback_removal_releases_registry_borrow_before_entry_drop(
        #[case] via_final_lease: bool,
    ) {
        let inner = register_time_event_callback(local_callback(Rc::new(Cell::new(0))));
        let inner_lease = inner.acquire().unwrap();
        inner.close();

        // Dropping the outer callback drops this final lease and re-enters the registry
        let callback = TimeEventCallback::RustLocal(Rc::new(move |_| {
            assert_eq!(inner_lease.0.owner, std::thread::current().id());
        }));

        let outer = register_time_event_callback(callback);
        let outer_lease = via_final_lease.then(|| outer.acquire().unwrap());
        outer.close();
        drop(outer_lease);

        assert!(!outer.is_registered());
        assert!(!inner.is_registered());
    }

    // The two following tests reproduce the destructor-during-TLS-teardown
    // abort: a callback holder (a lease, or a token closed from a `Drop` as
    // `LiveTimer::drop` does) is placed in a thread-local initialized BEFORE
    // `TIME_EVENT_CALLBACKS`. Rust does not guarantee a destruction order
    // between independent TLS keys, but the affected implementation (native
    // Linux TLS) destroys keys LIFO by initialization order, so the registry
    // is torn down first and the holder's own destructor reaches the removal
    // path with the registry TLS already gone. On the unfixed `.with` code
    // that access panics inside a TLS destructor and aborts the whole process
    // (the thread never joins); the `try_with` guard makes it a no-op. This
    // mirrors the live path where `MESSAGE_BUS` outlives the callback
    // registry and drops the last clock owner during teardown.

    #[rstest]
    fn test_final_lease_drop_survives_registry_tls_teardown() {
        std::thread::spawn(|| {
            thread_local! {
                static HELD_LEASE: RefCell<Option<TimeEventCallbackLease>> =
                    const { RefCell::new(None) };
            }

            // Initialize the holder before the registry so it is destroyed last.
            HELD_LEASE.with(|_| {});

            let token = register_time_event_callback(local_callback(Rc::new(Cell::new(0))));
            let lease = token.acquire().unwrap();
            token.close();
            HELD_LEASE.with(|slot| *slot.borrow_mut() = Some(lease));
        })
        .join()
        .expect("final-lease drop after registry teardown must not abort");
    }

    #[rstest]
    fn test_owner_close_survives_registry_tls_teardown() {
        struct CloseOnDrop(TimeEventCallbackToken);

        impl Drop for CloseOnDrop {
            fn drop(&mut self) {
                self.0.close();
            }
        }

        std::thread::spawn(|| {
            thread_local! {
                static HELD_TOKEN: RefCell<Option<CloseOnDrop>> = const { RefCell::new(None) };
            }

            // Initialize the holder before the registry so it is destroyed last.
            HELD_TOKEN.with(|_| {});

            let token = register_time_event_callback(local_callback(Rc::new(Cell::new(0))));
            HELD_TOKEN.with(|slot| *slot.borrow_mut() = Some(CloseOnDrop(token)));
        })
        .join()
        .expect("owner close after registry teardown must not abort");
    }

    #[rstest]
    fn test_replace_data_cmd_sender_overwrites_previous() {
        std::thread::spawn(|| {
            replace_data_cmd_sender(Arc::new(SyncDataCommandSender));
            replace_data_cmd_sender(Arc::new(SyncDataCommandSender));
            let _sender = get_data_cmd_sender();
        })
        .join()
        .unwrap();
    }

    #[rstest]
    fn test_replace_exec_cmd_sender_overwrites_previous() {
        std::thread::spawn(|| {
            replace_exec_cmd_sender(Arc::new(SyncTradingCommandSender));
            replace_exec_cmd_sender(Arc::new(SyncTradingCommandSender));
            let _sender = get_trading_cmd_sender();
        })
        .join()
        .unwrap();
    }

    #[rstest]
    fn test_replace_time_event_sender_overwrites_previous() {
        std::thread::spawn(|| {
            replace_time_event_sender(Arc::new(NoopTimeEventSender));
            replace_time_event_sender(Arc::new(NoopTimeEventSender));
            let _sender = get_time_event_sender();
        })
        .join()
        .unwrap();
    }

    #[rstest]
    fn test_set_data_cmd_sender_panics_on_double_set() {
        let result = std::thread::spawn(|| {
            set_data_cmd_sender(Arc::new(SyncDataCommandSender));
            set_data_cmd_sender(Arc::new(SyncDataCommandSender));
        })
        .join();

        assert!(result.is_err());
    }

    #[rstest]
    fn test_set_exec_cmd_sender_panics_on_double_set() {
        let result = std::thread::spawn(|| {
            set_exec_cmd_sender(Arc::new(SyncTradingCommandSender));
            set_exec_cmd_sender(Arc::new(SyncTradingCommandSender));
        })
        .join();

        assert!(result.is_err());
    }

    #[rstest]
    fn test_set_time_event_sender_panics_on_double_set() {
        let result = std::thread::spawn(|| {
            set_time_event_sender(Arc::new(NoopTimeEventSender));
            set_time_event_sender(Arc::new(NoopTimeEventSender));
        })
        .join();

        assert!(result.is_err());
    }

    #[rstest]
    fn test_try_get_time_event_sender_returns_none_when_unset() {
        let result = std::thread::spawn(try_get_time_event_sender)
            .join()
            .unwrap();
        assert!(result.is_none());
    }

    #[rstest]
    fn test_try_get_trading_cmd_sender_returns_none_when_unset() {
        let is_none = std::thread::spawn(|| try_get_trading_cmd_sender().is_none())
            .join()
            .unwrap();
        assert!(is_none);
    }
}
