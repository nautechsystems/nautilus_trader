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

use std::sync::{
    Arc,
    atomic::{AtomicU16, Ordering},
};

use nautilus_model::enums::TradingState;

use super::metrics::{RunnerMetrics, RunnerMetricsSnapshot};

const CONTROL_MASK: u16 = 0x00ff;
const STOP_REQUESTED: u16 = 1 << 7;
const STATE_MASK: u16 = CONTROL_MASK & !STOP_REQUESTED;
const TRADING_STATE_APPLIED_SHIFT: u32 = 8;
const TRADING_STATE_APPLIED_MASK: u16 = 0x07 << TRADING_STATE_APPLIED_SHIFT;
const TRADING_STATE_PENDING_SHIFT: u32 = 11;
const TRADING_STATE_PENDING_MASK: u16 = 0x07 << TRADING_STATE_PENDING_SHIFT;

/// Lifecycle state of the `LiveNode` runner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[repr(u8)]
#[cfg_attr(
    feature = "python",
    pyo3_stub_gen::derive::gen_stub_pyclass_enum(module = "nautilus_trader.live")
)]
#[cfg_attr(
    feature = "python",
    pyo3::pyclass(
        frozen,
        eq,
        eq_int,
        module = "nautilus_trader.live",
        from_py_object,
        rename_all = "SCREAMING_SNAKE_CASE",
    )
)]
pub enum NodeState {
    #[default]
    Idle = 0,
    Starting = 1,
    Running = 2,
    ShuttingDown = 3,
    Stopped = 4,
}

impl NodeState {
    /// Creates a `NodeState` from its `u8` representation.
    ///
    /// # Panics
    ///
    /// Panics if the value is not a valid `NodeState` discriminant (0-4).
    #[must_use]
    pub const fn from_u8(value: u8) -> Self {
        match value {
            0 => Self::Idle,
            1 => Self::Starting,
            2 => Self::Running,
            3 => Self::ShuttingDown,
            4 => Self::Stopped,
            _ => panic!("Invalid NodeState value"),
        }
    }

    /// Returns the `u8` representation of this state.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Returns whether the state is `Running`.
    #[must_use]
    pub const fn is_running(&self) -> bool {
        matches!(self, Self::Running)
    }
}

/// Determines which lifecycle responsibilities the node owns while running.
///
/// Both modes run the same event loop. The mode only decides whether the node installs process
/// signal handlers, which a host application must own for itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum NodeRunMode {
    /// The node owns the thread it runs on and installs its own signal handlers.
    #[default]
    Owned,
    /// A host event loop drives the node, and the host owns signal handling and shutdown.
    Hosted,
}

impl NodeRunMode {
    /// Returns whether the node installs process signal handlers in this mode.
    #[must_use]
    pub const fn owns_signals(self) -> bool {
        matches!(self, Self::Owned)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum RunningTransition {
    Entered,
    StopRequested,
    Invalid(u8),
}

/// A thread-safe handle to control a `LiveNode` from other threads.
///
/// This allows stopping, updating risk-engine trading state, and querying the node's state
/// without requiring the node itself to be Send + Sync.
#[derive(Clone, Debug)]
pub struct LiveNodeHandle {
    control: Arc<AtomicU16>,
    pub(crate) metrics: Arc<RunnerMetrics>,
}

impl Default for LiveNodeHandle {
    fn default() -> Self {
        Self::new()
    }
}

impl LiveNodeHandle {
    /// Creates a new handle with default (`Idle`, `Active`) state.
    #[must_use]
    pub fn new() -> Self {
        Self::with_trading_state(TradingState::Active)
    }

    pub(crate) fn with_trading_state(initial_trading_state: TradingState) -> Self {
        let initial = u16::from(NodeState::Idle.as_u8())
            | (u16::from(initial_trading_state as u8) << TRADING_STATE_APPLIED_SHIFT);

        Self {
            control: Arc::new(AtomicU16::new(initial)),
            metrics: Arc::new(RunnerMetrics::default()),
        }
    }

    pub(crate) fn set_trading_state_observed(&self, state: TradingState) {
        let applied = u16::from(state as u8) << TRADING_STATE_APPLIED_SHIFT;
        let _ = self
            .control
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                Some((current & !TRADING_STATE_APPLIED_MASK) | applied)
            });
    }

    pub(crate) fn take_pending_trading_state(&self) -> Option<TradingState> {
        if (self.control.load(Ordering::Acquire) & TRADING_STATE_PENDING_MASK) == 0 {
            return None;
        }

        let previous = self
            .control
            .fetch_and(!TRADING_STATE_PENDING_MASK, Ordering::AcqRel);
        let pending = (previous & TRADING_STATE_PENDING_MASK) >> TRADING_STATE_PENDING_SHIFT;
        if pending == 0 {
            return None;
        }

        Some(TradingState::from_repr(usize::from(pending)).expect(
            "LiveNodeHandle pending trading_state stores a valid TradingState discriminant",
        ))
    }

    pub(crate) fn set_starting(&self) {
        self.metrics.clear_final_drain();
        self.set_state(NodeState::Starting);
    }

    pub(crate) fn set_shutting_down(&self) {
        self.set_state(NodeState::ShuttingDown);
    }

    pub(crate) fn set_stopped(&self) {
        self.set_state(NodeState::Stopped);
    }

    pub(super) fn try_set_running(&self) -> RunningTransition {
        match self
            .control
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                if (current & CONTROL_MASK) == u16::from(NodeState::Starting.as_u8()) {
                    Some((current & !STATE_MASK) | u16::from(NodeState::Running.as_u8()))
                } else {
                    None
                }
            }) {
            Ok(_) => RunningTransition::Entered,
            Err(current) => {
                let control = current & CONTROL_MASK;
                if control == (u16::from(NodeState::Starting.as_u8()) | STOP_REQUESTED) {
                    RunningTransition::StopRequested
                } else {
                    RunningTransition::Invalid(control as u8)
                }
            }
        }
    }

    fn set_state(&self, state: NodeState) {
        let _ = self
            .control
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                Some((current & !STATE_MASK) | u16::from(state.as_u8()))
            });
    }

    /// Returns the current node state.
    #[must_use]
    pub fn state(&self) -> NodeState {
        NodeState::from_u8((self.control.load(Ordering::Acquire) & STATE_MASK) as u8)
    }

    /// Returns whether the node should stop.
    #[must_use]
    pub fn should_stop(&self) -> bool {
        self.control.load(Ordering::Acquire) & STOP_REQUESTED != 0
    }

    /// Returns whether the node is currently running.
    #[must_use]
    pub fn is_running(&self) -> bool {
        self.state().is_running()
    }

    /// Returns a by-value snapshot of the runner's metrics and final drain progress.
    #[must_use]
    pub fn metrics_snapshot(&self) -> RunnerMetricsSnapshot {
        self.metrics.snapshot()
    }

    /// Returns the last applied risk-engine trading state.
    ///
    /// # Panics
    ///
    /// Panics if the internal atomic state stores an invalid [`TradingState`] discriminant.
    #[must_use]
    pub fn trading_state(&self) -> TradingState {
        let value = (self.control.load(Ordering::Acquire) & TRADING_STATE_APPLIED_MASK)
            >> TRADING_STATE_APPLIED_SHIFT;
        TradingState::from_repr(usize::from(value))
            .expect("LiveNodeHandle trading_state stores a valid TradingState discriminant")
    }

    /// Requests a risk-engine trading state change on the node's event loop.
    ///
    /// Only the latest pending request is retained (last-write-wins), so rapid calls before the
    /// node applies them can skip intermediate states. Requests pending when startup starts the
    /// trader (`run`, `run_with_mode`, or `start`) apply before strategies start. While the run
    /// loop executes, pending requests apply before each queued execution command is dispatched
    /// (commands that already cleared risk still route to execution) and on the 100 ms periodic
    /// check; `LiveNode::start` does not service that loop, so requests after startup wait until
    /// shutdown. Read [`Self::trading_state`] to observe the last applied state.
    ///
    /// # Errors
    ///
    /// Returns an error if the node is already stopped or disposed.
    pub fn set_trading_state(&self, state: TradingState) -> anyhow::Result<()> {
        let pending = u16::from(state as u8) << TRADING_STATE_PENDING_SHIFT;
        self.control
            .try_update(Ordering::AcqRel, Ordering::Acquire, |current| {
                if NodeState::from_u8((current & STATE_MASK) as u8) == NodeState::Stopped {
                    return None;
                }

                Some((current & !TRADING_STATE_PENDING_MASK) | pending)
            })
            .map(|_| ())
            .map_err(|_| anyhow::anyhow!("LiveNode is no longer accepting trading state updates"))
    }

    /// Signals the node to stop.
    pub fn stop(&self) {
        self.control.fetch_or(STOP_REQUESTED, Ordering::AcqRel);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EngineConnectionStatus {
    Connected,
    TimedOut,
    StopRequested,
    ShutdownRequested,
}

impl EngineConnectionStatus {
    pub(super) const fn abort_reason(self) -> Option<&'static str> {
        match self {
            Self::Connected | Self::TimedOut => None,
            Self::StopRequested => Some("Stop signal received during startup"),
            Self::ShutdownRequested => Some("Shutdown signal received during startup"),
        }
    }
}

#[cfg(test)]
mod tests {
    use rstest::rstest;

    use super::*;

    #[rstest]
    #[case(0, NodeState::Idle, false)]
    #[case(1, NodeState::Starting, false)]
    #[case(2, NodeState::Running, true)]
    #[case(3, NodeState::ShuttingDown, false)]
    #[case(4, NodeState::Stopped, false)]
    fn test_node_state_discriminant_and_running_status(
        #[case] value: u8,
        #[case] state: NodeState,
        #[case] running: bool,
    ) {
        assert_eq!(NodeState::from_u8(value), state);
        assert_eq!(state.as_u8(), value);
        assert_eq!(state.is_running(), running);
    }

    #[rstest]
    #[case(5)]
    #[case(255)]
    #[should_panic(expected = "Invalid NodeState value")]
    fn test_node_state_from_u8_invalid_panics(#[case] value: u8) {
        let _ = NodeState::from_u8(value);
    }

    #[rstest]
    fn test_handle_initial_state_and_stop_request() {
        let handle = LiveNodeHandle::new();

        assert_eq!(handle.state(), NodeState::Idle);
        assert!(!handle.should_stop());
        assert!(!handle.is_running());
        assert_eq!(handle.metrics_snapshot(), RunnerMetricsSnapshot::default());

        handle.stop();
        assert!(handle.should_stop());
    }

    #[rstest]
    fn test_handle_stop_blocks_running_transition() {
        let handle = LiveNodeHandle::new();
        handle.set_starting();
        handle.stop();

        let transition = handle.try_set_running();

        assert_eq!(transition, RunningTransition::StopRequested);
        assert_eq!(handle.state(), NodeState::Starting);
        assert!(handle.should_stop());
        assert!(!handle.is_running());
    }

    #[rstest]
    fn test_handle_stop_after_running_transition_remains_pending() {
        let handle = LiveNodeHandle::new();
        handle.set_starting();

        let transition = handle.try_set_running();
        handle.stop();

        assert_eq!(transition, RunningTransition::Entered);
        assert_eq!(handle.state(), NodeState::Running);
        assert!(handle.should_stop());
        assert!(handle.is_running());
    }

    #[rstest]
    fn test_handle_node_state_transitions() {
        let handle = LiveNodeHandle::new();
        assert_eq!(handle.state(), NodeState::Idle);

        handle.set_starting();
        assert_eq!(handle.state(), NodeState::Starting);
        assert!(!handle.is_running());

        assert_eq!(handle.try_set_running(), RunningTransition::Entered);
        assert_eq!(handle.state(), NodeState::Running);
        assert!(handle.is_running());

        handle.set_shutting_down();
        assert_eq!(handle.state(), NodeState::ShuttingDown);
        assert!(!handle.is_running());

        handle.set_stopped();
        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(!handle.is_running());
    }

    #[rstest]
    fn test_handle_clone_shares_state_bidirectionally() {
        let handle1 = LiveNodeHandle::new();
        let handle2 = handle1.clone();

        handle1.set_starting();
        let transition = handle2.try_set_running();
        handle1.stop();

        assert_eq!(transition, RunningTransition::Entered);
        assert_eq!(handle1.state(), NodeState::Running);
        assert!(handle2.should_stop());
    }

    #[rstest]
    fn test_handle_stop_flag_survives_non_running_state_changes() {
        let handle = LiveNodeHandle::new();

        handle.set_starting();
        handle.stop();
        handle.set_shutting_down();
        handle.set_stopped();

        assert_eq!(handle.state(), NodeState::Stopped);
        assert!(handle.should_stop());
    }

    #[rstest]
    fn test_handle_trading_state_pending_observed_and_stopped() {
        let handle = LiveNodeHandle::with_trading_state(TradingState::Halted);
        let cloned = handle.clone();

        assert_eq!(handle.trading_state(), TradingState::Halted);
        assert_eq!(handle.take_pending_trading_state(), None);

        cloned.set_trading_state(TradingState::Reducing).unwrap();
        assert_eq!(handle.trading_state(), TradingState::Halted);
        assert_eq!(
            handle.take_pending_trading_state(),
            Some(TradingState::Reducing)
        );
        assert_eq!(handle.take_pending_trading_state(), None);

        handle.set_trading_state_observed(TradingState::Reducing);
        assert_eq!(cloned.trading_state(), TradingState::Reducing);

        // Concurrent pending request survives an observed-state update
        cloned.set_trading_state(TradingState::Active).unwrap();
        handle.set_trading_state_observed(TradingState::Reducing);
        assert_eq!(
            handle.take_pending_trading_state(),
            Some(TradingState::Active)
        );

        // Accepted request before set_stopped survives into the final drain
        cloned.set_trading_state(TradingState::Halted).unwrap();
        handle.set_stopped();
        let err = cloned.set_trading_state(TradingState::Active).unwrap_err();
        assert!(err.to_string().contains("no longer accepting"));
        assert_eq!(
            handle.take_pending_trading_state(),
            Some(TradingState::Halted)
        );
        assert_eq!(handle.take_pending_trading_state(), None);
        assert!(cloned.set_trading_state(TradingState::Active).is_err());

        // Retrying startup reopens trading-state updates and try_set_running preserves pending state
        handle.set_starting();
        cloned.set_trading_state(TradingState::Reducing).unwrap();
        assert_eq!(handle.try_set_running(), RunningTransition::Entered);
        assert_eq!(handle.state(), NodeState::Running);
        assert_eq!(
            handle.take_pending_trading_state(),
            Some(TradingState::Reducing)
        );
    }
}
